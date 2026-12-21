//! Win32 plate HWND management, Z-order anchoring, and grow-only DirectComposition swap chain.

use anyhow::{Context, Result};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, DXGI_STATUS_OCCLUDED, HANDLE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM,
        },
        Graphics::{
            Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            Direct3D11::{
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE,
                D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE, D3D11_USAGE_DYNAMIC,
                D3D11_VIEWPORT, ID3D11RenderTargetView, ID3D11ShaderResourceView, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{
                    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
                },
                CreateDXGIFactory1, DXGI_PRESENT, DXGI_SCALING_STRETCH,
                DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory2,
                IDXGISwapChain1, IDXGISwapChain2,
            },
        },
        System::{LibraryLoader::GetModuleHandleW, Threading::WaitForSingleObjectEx},
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, GW_HWNDPREV, GetWindow, HWND_TOPMOST, IsWindow,
            IsWindowVisible, RegisterClassW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
            SWP_SHOWWINDOW, SetWindowPos, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
            WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
            WS_POPUP, WS_VISIBLE,
        },
    },
    core::{Interface, w},
};

use crate::diag;
use crate::glass::d3d::{D3DGlassRenderer, GlassParamsCb};
use crate::layout::PhysRect;

use super::{
    GlassPlate,
    logic::PresentOutcome,
    motion::MotionFrame,
    overlay::OverlayCb,
};

/// Self-contained DXGI composition swap chain slot with its own waitable latency handle.
///
/// Keeping two grow-only slots lets [`GlassPlate`] ping-pong onto an idle swap chain
/// whenever the plate window rect changes so `SetContent` + `SetWindowPos` + `Commit`
/// land atomically on the exact same VBlank as frame 0, without racing behind an older
/// queued `Present(1, 0)` on a `SetMaximumFrameLatency(2)` swap chain.
pub(super) struct PlateSwapChain {
    pub(super) swap_chain: IDXGISwapChain1,
    pub(super) waitable_obj: HANDLE,
    pub(super) rtv: ID3D11RenderTargetView,
    pub(super) backing_size: (u32, u32),
    pub(super) last_present_at: Option<std::time::Instant>,
}

impl Drop for PlateSwapChain {
    fn drop(&mut self) {
        if !self.waitable_obj.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.waitable_obj);
            }
            self.waitable_obj = HANDLE::default();
        }
    }
}

impl PlateSwapChain {
    pub(super) fn create(
        factory: &IDXGIFactory2,
        renderer: &D3DGlassRenderer,
        width: u32,
        height: u32,
        clear_immediately: bool,
    ) -> Result<Self> {
        let device = &renderer.device;
        unsafe {
            let desc = windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                // Triple-buffered waitable DirectComposition FlipSequential swap chain paired with
                // `SetMaximumFrameLatency(2)` (matching `D3DGlassRenderer`) so DWM composition
                // phase jitter during concurrent Dock/bar updates never stalls `wait_for_frame()`
                // for 2 VBlanks (33ms).
                BufferCount: 3,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
            };
            let swap_chain = factory
                .CreateSwapChainForComposition(device, &desc, None)
                .context("menu plate swap chain")?;
            let waitable_obj = match swap_chain.cast::<IDXGISwapChain2>() {
                Ok(sc2) => {
                    let _ = sc2.SetMaximumFrameLatency(2);
                    sc2.GetFrameLatencyWaitableObject()
                }
                Err(_) => HANDLE::default(),
            };
            let back: ID3D11Texture2D = match swap_chain.GetBuffer(0) {
                Ok(buf) => buf,
                Err(err) => {
                    if !waitable_obj.is_invalid() {
                        let _ = CloseHandle(waitable_obj);
                    }
                    return Err(err).context("plate back buffer");
                }
            };
            let mut rtv = None;
            if let Err(err) = device.CreateRenderTargetView(&back, None, Some(&mut rtv)) {
                if !waitable_obj.is_invalid() {
                    let _ = CloseHandle(waitable_obj);
                }
                return Err(err).context("plate RTV");
            }
            let Some(rtv) = rtv else {
                if !waitable_obj.is_invalid() {
                    let _ = CloseHandle(waitable_obj);
                }
                anyhow::bail!("plate RTV is null");
            };
            if clear_immediately {
                if !waitable_obj.is_invalid() {
                    let _ = WaitForSingleObjectEx(waitable_obj, 0, false);
                }
                renderer
                    .context
                    .ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 0.0]);
                let _ = swap_chain.Present(0, DXGI_PRESENT(0));
            }
            Ok(Self {
                swap_chain,
                waitable_obj,
                rtv,
                backing_size: (width, height),
                last_present_at: None,
            })
        }
    }

    pub(super) fn fits(&self, width: u32, height: u32) -> bool {
        width <= self.backing_size.0 && height <= self.backing_size.1
    }

    pub(super) fn has_waitable(&self) -> bool {
        !self.waitable_obj.is_invalid()
    }

    pub(super) fn wait_for_frame(&self, timeout_ms: u32) -> bool {
        if self.waitable_obj.is_invalid() {
            return true;
        }
        unsafe { WaitForSingleObjectEx(self.waitable_obj, timeout_ms, false) == WAIT_OBJECT_0 }
    }

    pub(super) fn note_presented(&mut self) {
        self.last_present_at = Some(std::time::Instant::now());
    }

    pub(super) fn presented_within(&self, window_sec: f32) -> bool {
        self.last_present_at
            .is_some_and(|t| t.elapsed().as_secs_f32() < window_sec)
    }
}

/// Returns true when a geometry change should ping-pong to the standby swap chain so
/// `SetWindowPos` + `DComp::Commit` cannot race ahead of an undisplayed `Present(1, 0)`
/// still queued on the currently bound swap chain.
pub(super) fn should_ping_pong_swap_chain(
    rect_changed: bool,
    active_has_presented: bool,
    already_pending_bind: bool,
) -> bool {
    rect_changed && active_has_presented && !already_pending_bind
}

unsafe extern "system" fn plate_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}


fn insert_after(content: isize) -> HWND {
    if content == 0 {
        return HWND_TOPMOST;
    }
    let hwnd = HWND(content as *mut core::ffi::c_void);
    if unsafe { IsWindow(Some(hwnd)).as_bool() && IsWindowVisible(hwnd).as_bool() }
        && crate::win32::window::has_topmost_style(hwnd)
    {
        hwnd
    } else {
        HWND_TOPMOST
    }
}


impl GlassPlate {
    pub(super) fn active_chain(&self) -> Option<&PlateSwapChain> {
        self.swap_chains[self.active_swap_chain].as_ref()
    }

    pub(super) fn active_chain_mut(&mut self) -> Option<&mut PlateSwapChain> {
        self.swap_chains[self.active_swap_chain].as_mut()
    }

    pub(super) fn wait_for_frame(&self, timeout_ms: u32) -> bool {
        self.active_chain()
            .is_none_or(|chain| chain.wait_for_frame(timeout_ms))
    }

    pub(super) fn clear_nonblocking(&self, renderer: &D3DGlassRenderer, wait_ms: u32) -> PresentOutcome {
        let Some(chain) = self.active_chain() else {
            return PresentOutcome::Presented;
        };
        if !chain.wait_for_frame(wait_ms) {
            return PresentOutcome::Busy;
        }
        unsafe {
            renderer
                .context
                .ClearRenderTargetView(&chain.rtv, &[0.0, 0.0, 0.0, 0.0]);
            let _ = chain.swap_chain.Present(0, DXGI_PRESENT(0));
            let _ = renderer._comp_device.Commit();
            PresentOutcome::Presented
        }
    }

    pub(super) fn place_under_menu(&self) {
        // Never alter Z-order while fading out: if the popup's content/hit carrier hides
        // before the fade completes, falling back to `HWND_TOPMOST` would yank the glass
        // plate above fading DWM thumbnails and cause a mid-fade flicker.
        if self.logic.phase.is_closing() {
            return;
        }
        let Some(plate) = self.hwnd else {
            return;
        };
        let Some(request) = self.logic.phase.request() else {
            return;
        };
        unsafe {
            let need_topmost = !crate::win32::window::has_topmost_style(plate);
            if need_topmost {
                let _ = SetWindowPos(
                    plate,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
            let target = insert_after(request.content_hwnd);
            if !need_topmost && target == HWND_TOPMOST {
                return;
            }
            // Skip redundant cross-thread Z-order calls when the plate already sits
            // immediately beneath `content_hwnd`.
            if !need_topmost && target != HWND_TOPMOST {
                if GetWindow(plate, GW_HWNDPREV).ok() == Some(target) {
                    return;
                }
            }
            let _ = SetWindowPos(
                plate,
                Some(target),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    pub(super) fn apply_window_rect(&mut self, plate: PhysRect, content: isize) {
        let Some(hwnd) = self.hwnd else {
            return;
        };
        let width = plate.width().max(1);
        let height = plate.height().max(1);
        unsafe {
            if !crate::win32::window::has_topmost_style(hwnd) {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
            let mut flags = SWP_NOACTIVATE;
            if !IsWindowVisible(hwnd).as_bool() {
                flags |= SWP_SHOWWINDOW;
            }
            if let Err(err) = SetWindowPos(
                hwnd,
                Some(insert_after(content)),
                plate.left,
                plate.top,
                width,
                height,
                flags,
            ) {
                diag::trace("plate", || format!("SetWindowPos failed: {err:?}"));
            }
        }
        self.current_window_rect = Some(plate);
    }

    pub(super) fn ensure(
        &mut self,
        renderer: &D3DGlassRenderer,
        plate: PhysRect,
        content: isize,
    ) -> Result<()> {
        let width = plate.width().max(1) as u32;
        let height = plate.height().max(1) as u32;
        if self.hwnd.is_none() {
            let hwnd = create_plate_window(plate)?;
            crate::bar_windows::register_bar_hwnd(hwnd.0 as isize);
            self.hwnd = Some(hwnd);
            self.current_window_rect = Some(plate);
        }
        let hwnd = self.hwnd.context("plate hwnd missing")?;
        // Reuse the grow-only backing swap chains whenever the requested plate fits inside
        // `backing_size`, eliminating DXGI/DComp swap chain churn across rapid switches.
        // Whenever the window rect changes after a prior present, ping-pong to the standby
        // slot (empty FIFO queue) and defer `SetContent` + `SetWindowPos` + `Commit` until
        // frame 0 presents so an undisplayed frame on the old slot never flashes at the new rect.
        let size_changed = self.size != (width, height);
        let rect_changed = self.current_window_rect != Some(plate);
        let active_has_presented = self
            .active_chain()
            .is_some_and(|chain| chain.last_present_at.is_some());
        if should_ping_pong_swap_chain(
            rect_changed,
            active_has_presented,
            self.pending_visual_bind,
        ) {
            self.active_swap_chain ^= 1;
            self.pending_visual_bind = true;
        }

        let needs_rebuild = self
            .active_chain()
            .is_none_or(|chain| !chain.fits(width, height))
            || self._comp_target.is_none()
            || self._comp_visual.is_none();
        self.size = (width, height);
        if needs_rebuild {
            let cur_backing = self
                .active_chain()
                .map_or((0, 0), |chain| chain.backing_size);
            let (bw, bh) = grow_backing_size(cur_backing, (width, height));
            self.rebuild_active_swapchain(renderer, hwnd, bw, bh, false)?;
            self.pending_window_rect = Some((plate, content));
        } else if rect_changed || size_changed || self.pending_visual_bind {
            self.pending_window_rect = Some((plate, content));
            self.needs_comp_commit = true;
        } else {
            self.needs_comp_commit = true;
        }
        Ok(())
    }

    pub(super) fn rebuild_active_swapchain(
        &mut self,
        renderer: &D3DGlassRenderer,
        hwnd: HWND,
        width: u32,
        height: u32,
        clear_immediately: bool,
    ) -> Result<()> {
        let device = &renderer.device;
        let comp = &renderer._comp_device;
        unsafe {
            // Only detach `_comp_visual` when replacing the currently bound slot; when
            // rebuilding a standby ping-pong slot, keep the previous slot live on screen
            // until frame 0 presents and binds atomically.
            if !self.pending_visual_bind {
                if let Some(visual) = self._comp_visual.as_ref() {
                    let _ = visual.SetContent(None);
                    if clear_immediately {
                        let _ = comp.Commit();
                    }
                }
            }
            self.swap_chains[self.active_swap_chain] = None;

            let factory = if let Some(factory) = self.dxgi_factory.clone() {
                factory
            } else {
                let factory: IDXGIFactory2 =
                    CreateDXGIFactory1().context("CreateDXGIFactory1 for menu plate")?;
                self.dxgi_factory = Some(factory.clone());
                factory
            };

            let chain = PlateSwapChain::create(&factory, renderer, width, height, clear_immediately)?;

            // Share `renderer._comp_device` with `glass_hwnd` (which stays alive and
            // composited continuously) and reuse the target/visual so DWM keeps WGC
            // exclusion bound to this HWND.
            if self._comp_target.is_none() || self._comp_visual.is_none() {
                let target = comp
                    .CreateTargetForHwnd(hwnd, true)
                    .context("plate DComp target")?;
                let visual = comp.CreateVisual().context("plate visual")?;
                target.SetRoot(&visual).context("plate SetRoot")?;
                if clear_immediately {
                    visual
                        .SetContent(&chain.swap_chain)
                        .context("plate SetContent")?;
                    comp.Commit().context("plate Commit")?;
                    self.pending_visual_bind = false;
                    self.needs_comp_commit = false;
                } else {
                    self.pending_visual_bind = true;
                    self.needs_comp_commit = true;
                }
                self._comp_target = Some(target);
                self._comp_visual = Some(visual);
            } else if clear_immediately {
                if let Some(visual) = self._comp_visual.as_ref() {
                    visual
                        .SetContent(&chain.swap_chain)
                        .context("plate SetContent")?;
                }
                comp.Commit().context("plate Commit")?;
                self.pending_visual_bind = false;
                self.needs_comp_commit = false;
            } else {
                self.pending_visual_bind = true;
                self.needs_comp_commit = true;
            }

            if self.cb.is_none() {
                let cb_desc = D3D11_BUFFER_DESC {
                    ByteWidth: std::mem::size_of::<GlassParamsCb>() as u32,
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                };
                let mut cb = None;
                device
                    .CreateBuffer(&cb_desc, None, Some(&mut cb))
                    .context("plate constant buffer")?;
                self.cb = cb;
            }

            self.swap_chains[self.active_swap_chain] = Some(chain);
        }
        Ok(())
    }

    pub(super) fn present(
        &mut self,
        renderer: &D3DGlassRenderer,
        sharp: &ID3D11ShaderResourceView,
        blur: &ID3D11ShaderResourceView,
        params: &GlassParamsCb,
        frame: &MotionFrame,
        clip_center_px: [f32; 2],
    ) -> Result<PresentOutcome> {
        let Some(chain) = self.active_chain() else {
            return Ok(PresentOutcome::Busy);
        };
        let swap_chain = chain.swap_chain.clone();
        let rtv = chain.rtv.clone();
        let Some(cb) = self.cb.as_ref() else {
            return Ok(PresentOutcome::Busy);
        };
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            renderer
                .context
                .Map(cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .context("map plate cb")?;
            std::ptr::copy_nonoverlapping(
                params as *const GlassParamsCb,
                mapped.pData as *mut GlassParamsCb,
                1,
            );
            renderer.context.Unmap(cb, 0);

            renderer
                .context
                .ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 0.0]);
            renderer
                .context
                .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            renderer
                .context
                .OMSetBlendState(&renderer.blend_state, None, 0xFFFF_FFFF);
            let viewport = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: self.size.0 as f32,
                Height: self.size.1 as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            renderer.context.RSSetViewports(Some(&[viewport]));
            renderer
                .context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            renderer.context.IASetInputLayout(None);
            renderer.context.VSSetShader(&renderer.vs, None);
            renderer.context.PSSetShader(&renderer.ps, None);
            renderer
                .context
                .PSSetConstantBuffers(0, Some(&[Some(cb.clone())]));
            renderer
                .context
                .PSSetShaderResources(0, Some(&[Some(sharp.clone()), Some(blur.clone())]));
            renderer
                .context
                .PSSetSamplers(0, Some(&[Some(renderer.sampler_clamp.clone())]));
            renderer.context.Draw(3, 0);
            renderer
                .context
                .PSSetShaderResources(0, Some(&[None, None]));

            // Pass 2: composite borderless flowing hover light + SDF-clipped dual-layer UI overlay.
            if let (Some(pipe), Some(srv)) =
                (self.overlay_pipeline.as_ref(), self.overlay_srv.as_ref())
            {
                let theme_mode = if params.legibility_mode > 0.25 {
                    1.0
                } else if params.legibility_mode < -0.25 {
                    -1.0
                } else {
                    0.0
                };
                let prev_srv = self.prev_overlay_srv.as_ref().unwrap_or(srv);
                let old_opacity = if self.prev_overlay_srv.is_some() {
                    frame.old_opacity
                } else {
                    0.0
                };
                let refract_bevel_px = params
                    .half_size[0]
                    .min(params.half_size[1])
                    .mul_add(0.78, 0.0)
                    .min(52.0 * params.dpi_scale.max(1.0))
                    .max(1.0);
                let overlay_cb = OverlayCb {
                    new_offset_px: frame.new_offset_px,
                    new_size_px: [self.overlay_size.0 as f32, self.overlay_size.1 as f32],
                    old_offset_px: frame.old_offset_px,
                    old_size_px: [
                        self.prev_overlay_size.0 as f32,
                        self.prev_overlay_size.1 as f32,
                    ],
                    clip_center_px,
                    clip_half_px: params.half_size,
                    clip_radius_px: params.corner_radius,
                    clip_power: params.corner_power,
                    new_opacity: frame.new_opacity,
                    old_opacity,
                    new_blur_px: frame.new_blur_px,
                    old_blur_px: frame.old_blur_px,
                    glow_strength: self.hover_glow.strength,
                    glow_opacity: frame.plate_opacity,
                    glow_box: [
                        self.hover_glow.center[0],
                        self.hover_glow.center[1],
                        self.hover_glow.half_size[0],
                        self.hover_glow.half_size[1],
                    ],
                    glow_cursor_time: [
                        self.hover_glow.cursor[0],
                        self.hover_glow.cursor[1],
                        self.hover_glow.phase_sec,
                        theme_mode,
                    ],
                    refract_zoom: [
                        frame.new_scale,
                        frame.old_scale,
                        frame.refract_px,
                        refract_bevel_px,
                    ],
                };
                let mut omap = D3D11_MAPPED_SUBRESOURCE::default();
                renderer
                    .context
                    .Map(&pipe.cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut omap))
                    .context("map overlay cb")?;
                std::ptr::copy_nonoverlapping(
                    &overlay_cb as *const OverlayCb,
                    omap.pData as *mut OverlayCb,
                    1,
                );
                renderer.context.Unmap(&pipe.cb, 0);

                renderer
                    .context
                    .OMSetBlendState(&pipe.blend, None, 0xFFFF_FFFF);
                renderer.context.VSSetShader(&pipe.vs, None);
                renderer.context.PSSetShader(&pipe.ps, None);
                renderer
                    .context
                    .PSSetConstantBuffers(0, Some(&[Some(pipe.cb.clone())]));
                renderer
                    .context
                    .PSSetShaderResources(0, Some(&[Some(srv.clone()), Some(prev_srv.clone())]));
                renderer
                    .context
                    .PSSetSamplers(0, Some(&[Some(renderer.sampler_clamp.clone())]));
                renderer.context.Draw(3, 0);
                renderer
                    .context
                    .PSSetShaderResources(0, Some(&[None, None]));
            }

            // Always use `SyncInterval = 1` paired 1:1 with `wait_for_frame()` — including
            // frame 0 — so `FLIP_SEQUENTIAL` never queues a `Present(0)` + `Present(1)` pair
            // inside the same VBlank (which stalls frame 2/3 for 22–33ms waiting to drain).
            let hr = swap_chain.Present(1, DXGI_PRESENT(0));
            let outcome = if hr == DXGI_STATUS_OCCLUDED {
                PresentOutcome::Occluded
            } else {
                hr.ok().context("plate Present")?;
                PresentOutcome::Presented
            };
            if self.pending_visual_bind {
                if let Some(visual) = self._comp_visual.as_ref() {
                    let _ = visual.SetContent(&swap_chain);
                }
                self.pending_visual_bind = false;
                self.needs_comp_commit = true;
            }
            if let Some((rect, content_hwnd)) = self.pending_window_rect.take() {
                self.apply_window_rect(rect, content_hwnd);
                self.needs_comp_commit = true;
            }
            if self.needs_comp_commit {
                let _ = renderer._comp_device.Commit();
                self.needs_comp_commit = false;
            }
            Ok(outcome)
        }
    }
}

/// Computes the grow-only DirectComposition swap chain surface dimensions aligned up
/// to a 128px quantum, preserving the high-water mark so rapid cross-tab menu switches
/// avoid tearing down and recreating swap chains.
pub(super) fn grow_backing_size(current: (u32, u32), requested: (u32, u32)) -> (u32, u32) {
    const QUANTUM: u32 = 128;
    let align_up = |v: u32| -> u32 {
        let v = v.max(1);
        v.saturating_add(QUANTUM - 1) / QUANTUM * QUANTUM
    };
    let bw = if requested.0 > current.0 {
        align_up(requested.0)
    } else {
        current.0
    };
    let bh = if requested.1 > current.1 {
        align_up(requested.1)
    } else {
        current.1
    };
    (bw, bh)
}

/// Sculpted Apple Liquid Glass: lush convex rim refraction, subtle chromatic
/// dispersion, silky diagonal specular catchlights, and rich inner volume glow.
pub(super) fn apply_menu_material(params: &mut GlassParamsCb, material: &crate::theme::Material, scale: f32) {
    let scale = scale.max(1.0);
    params.bezel = (material.refraction_px * scale).max(1.0);
    params.bezel_height = (material.bezel_height * scale).max(1.0);
    params.ior = material.lens_ior;
    params.thickness = material.lens_depth * scale;
    params.lens_sign = 1.0;
    params.ca = material.ca;
    params.sharp_mix = material.sharp_mix;
    params.saturation = material.saturation;
    params.brightness = material.brightness;
    params.tint = material.tint;
    params.light_dir = material.light_dir;
    params.rim_width = (material.rim_width * scale).max(1.0);
    params.spec_power = material.spec_power;
    params.rim_intensity = material.rim_intensity;
    params.inner_glow = material.inner_glow;
    params.shadow_sigma = material.shadow_sigma * scale;
    params.shadow_alpha = material.shadow_alpha;
    params.shadow_offset_y = material.shadow_offset_y * scale;
    params.sheen_alpha = material.sheen;
    params.style_clear = material.style_clear;
    params.noise = material.noise;
    params.legibility_mode = material.legibility_mode;
}

pub(super) fn create_plate_window(rect: PhysRect) -> Result<HWND> {
    unsafe {
        let h_inst = GetModuleHandleW(None).context("GetModuleHandleW")?;
        let class_name = w!("LiquidGlassMenuPlate");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(plate_wndproc),
            hInstance: h_inst.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE
                | WS_EX_NOREDIRECTIONBITMAP
                | WS_EX_LAYERED
                | WS_EX_TRANSPARENT,
            class_name,
            w!("LiquidGlassMenuPlate"),
            WS_POPUP | WS_VISIBLE,
            rect.left,
            rect.top,
            rect.width(),
            rect.height(),
            None,
            None,
            Some(h_inst.into()),
            None,
        )
        .context("CreateWindowExW menu plate")?;
        crate::win32::dwm::disable_dwm_frame(hwnd);
        Ok(hwnd)
    }
}


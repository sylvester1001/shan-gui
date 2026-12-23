//! Single-HWND 4-pass D3D11 + DirectComposition renderer for the Settings window.
//!
//! Renders directly onto the Settings window's own `HWND` with a DXGI waitable swap chain
//! (`DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT`, `SetMaximumFrameLatency(2)`):
//! - Pass 1:  Pure solid Apple canvas (`kind=4` Obsidian Dark / Alabaster Light + 1px rim + shadow) -> `window_rt`
//! - Pass 2a: Static typography & 1px hairlines (`bg_overlay`, rasterized once on open/theme) -> `window_rt`
//! - Pass 2b: GPU Toggle tracks (`kind=3`) -> `window_rt`
//! - Pass 3:  Real GPU Liquid Glass Buttons (`kind=0`) & Toggle droplets (`kind=1`) reading `window_rt` -> `swap_chain`
//! - Pass 4:  GPU-scaled DirectWrite button labels (`fg_overlay`) -> `swap_chain`
//!
//! Zero WGC desktop capture dependency and zero Kawase blur overhead -> 0ms instant open and
//! zero drag latency while keeping true 144Hz Liquid Glass interactive controls.

use std::time::Instant;

use anyhow::{Context, Result};
use windows::{
    Win32::{
        Foundation::{CloseHandle, DXGI_STATUS_OCCLUDED, HANDLE, HWND, WAIT_OBJECT_0},
        Graphics::{
            Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D11_SRV_DIMENSION_BUFFER},
            Direct3D11::{
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
                D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD,
                D3D11_BUFFER_DESC, D3D11_BUFFER_SRV, D3D11_BUFFER_SRV_0, D3D11_BUFFER_SRV_1,
                D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE_DISCARD,
                D3D11_MAPPED_SUBRESOURCE, D3D11_RESOURCE_MISC_BUFFER_STRUCTURED,
                D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0,
                D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
                D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT, ID3D11BlendState, ID3D11Buffer, ID3D11Device,
                ID3D11PixelShader, ID3D11RenderTargetView, ID3D11ShaderResourceView,
                ID3D11Texture2D, ID3D11VertexShader,
            },
            DirectComposition::{IDCompositionTarget, IDCompositionVisual},
            Dxgi::{
                Common::{
                    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
                },
                CreateDXGIFactory1, DXGI_PRESENT, DXGI_SCALING_STRETCH,
                DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory2,
                IDXGISwapChain1, IDXGISwapChain2,
            },
        },
        System::Threading::WaitForSingleObjectEx,
        UI::WindowsAndMessaging::{IsIconic, IsWindow, IsWindowVisible},
    },
    core::Interface,
};

use crate::{
    fs_watch::FileMtimeWatcher,
    glass::{
        bridge::SettingsOverlayBitmap,
        d3d::{D3DGlassRenderer, PresentStatus},
        shaders,
    },
    glass_ui::primitive::GlassControlGpu,
    layout::PhysRect,
    theme::GlassThemeKind,
    ui::settings::{SettingsMeta, clear_settings_if_dead, peek_settings_meta, step_settings_for_glass},
};

/// Shadow pad (logical px) inflated around the Settings window content rect.
pub const SETTINGS_SHADOW_PAD_LOGICAL: f32 = 36.0;
const MAX_GPU_CONTROLS: usize = 64;
const CONTROLS_SHADER_PATH: &str = "shaders/glass_controls.hlsl";
const CONTROLS_BUNDLED_HLSL: &str = include_str!("../../shaders/glass_controls.hlsl");

#[repr(C)]
#[derive(Clone, Copy)]
struct ControlsGlobalCb {
    win_size: [f32; 2],
    cursor_px: [f32; 2],
    dpi_scale: f32,
    control_count: u32,
    is_light_surface: f32,
    _pad0: f32,
    uv_rect: [f32; 4],
}

struct ControlsPipeline {
    ctrl_vs: ID3D11VertexShader,
    ctrl_ps: ID3D11PixelShader,
    blit_vs: ID3D11VertexShader,
    blit_ps: ID3D11PixelShader,
    global_cb: ID3D11Buffer,
    controls_buf: ID3D11Buffer,
    controls_srv: ID3D11ShaderResourceView,
    premul_blend: ID3D11BlendState,
    shader_watcher: FileMtimeWatcher,
}

impl ControlsPipeline {
    fn new(device: &ID3D11Device) -> Result<Self> {
        let (ctrl_vs, ctrl_ps) = shaders::load_or_compile_vs_ps(
            device,
            CONTROLS_SHADER_PATH,
            CONTROLS_BUNDLED_HLSL,
            shaders::GLASS_CONTROLS_VS_DXBC,
            shaders::GLASS_CONTROLS_PS_DXBC,
            "VSMain",
            "PSMain",
            "glass_controls",
        )?;
        let (blit_vs, blit_ps) = shaders::load_or_compile_vs_ps(
            device,
            CONTROLS_SHADER_PATH,
            CONTROLS_BUNDLED_HLSL,
            shaders::UI_BLIT_VS_DXBC,
            shaders::UI_BLIT_PS_DXBC,
            "VSBlit",
            "PSBlit",
            "ui_blit",
        )?;

        unsafe {
            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<ControlsGlobalCb>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut global_cb = None;
            device
                .CreateBuffer(&cb_desc, None, Some(&mut global_cb))
                .context("controls global cb")?;

            let stride = std::mem::size_of::<GlassControlGpu>() as u32;
            let sb_desc = D3D11_BUFFER_DESC {
                ByteWidth: stride * MAX_GPU_CONTROLS as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32,
                StructureByteStride: stride,
            };
            let mut controls_buf = None;
            device
                .CreateBuffer(&sb_desc, None, Some(&mut controls_buf))
                .context("controls structured buffer")?;
            let controls_buf = controls_buf.context("controls buffer missing")?;

            let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_UNKNOWN,
                ViewDimension: D3D11_SRV_DIMENSION_BUFFER,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D11_BUFFER_SRV {
                        Anonymous1: D3D11_BUFFER_SRV_0 { FirstElement: 0 },
                        Anonymous2: D3D11_BUFFER_SRV_1 {
                            NumElements: MAX_GPU_CONTROLS as u32,
                        },
                    },
                },
            };
            let mut controls_srv = None;
            device
                .CreateShaderResourceView(&controls_buf, Some(&srv_desc), Some(&mut controls_srv))
                .context("controls SRV")?;

            let mut blend_desc = D3D11_BLEND_DESC::default();
            blend_desc.RenderTarget[0].BlendEnable = true.into();
            blend_desc.RenderTarget[0].SrcBlend = D3D11_BLEND_ONE;
            blend_desc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
            blend_desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
            blend_desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
            blend_desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
            blend_desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
            blend_desc.RenderTarget[0].RenderTargetWriteMask =
                D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
            let mut premul_blend = None;
            device
                .CreateBlendState(&blend_desc, Some(&mut premul_blend))
                .context("controls premul blend")?;

            Ok(Self {
                ctrl_vs,
                ctrl_ps,
                blit_vs,
                blit_ps,
                global_cb: global_cb.context("global cb missing")?,
                controls_buf,
                controls_srv: controls_srv.context("controls srv missing")?,
                premul_blend: premul_blend.context("premul blend missing")?,
                shader_watcher: FileMtimeWatcher::new(CONTROLS_SHADER_PATH, true),
            })
        }
    }

    fn poll_hot_reload(&mut self, device: &ID3D11Device) -> bool {
        let Some(src) = self.shader_watcher.poll_changed() else {
            return false;
        };
        match shaders::compile_vs_ps_dynamic(
            device,
            CONTROLS_SHADER_PATH,
            &src,
            "VSMain",
            "PSMain",
            "glass_controls",
        ) {
            Ok((vs, ps)) => {
                self.ctrl_vs = vs;
                self.ctrl_ps = ps;
                if let Ok((bvs, bps)) = shaders::compile_vs_ps_dynamic(
                    device,
                    CONTROLS_SHADER_PATH,
                    &src,
                    "VSBlit",
                    "PSBlit",
                    "ui_blit",
                ) {
                    self.blit_vs = bvs;
                    self.blit_ps = bps;
                }
                log::info!("[settings_glass] hot-reloaded {CONTROLS_SHADER_PATH}");
                true
            }
            Err(err) => {
                log::warn!("[settings_glass] hot-reload failed: {err:#}");
                false
            }
        }
    }
}

struct OverlayTex {
    rev: u64,
    size: (u32, u32),
    tex: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
}

pub struct SettingsGlass {
    active_meta: Option<SettingsMeta>,
    last_plate: Option<PhysRect>,
    bound_hwnd: isize,
    dxgi_factory: Option<IDXGIFactory2>,
    swap_chain: Option<IDXGISwapChain1>,
    swap_back: Option<ID3D11Texture2D>,
    swap_rtv: Option<ID3D11RenderTargetView>,
    waitable_obj: HANDLE,
    window_rt_tex: Option<ID3D11Texture2D>,
    window_rt_rtv: Option<ID3D11RenderTargetView>,
    window_rt_srv: Option<ID3D11ShaderResourceView>,
    _comp_target: Option<IDCompositionTarget>,
    _comp_visual: Option<IDCompositionVisual>,
    pipeline: Option<ControlsPipeline>,
    bg_overlay: Option<OverlayTex>,
    fg_overlay: Option<OverlayTex>,
    size: (u32, u32),
    dirty: bool,
    hidden_for_minimize: bool,
    last_step: Option<Instant>,
    last_present_at: Option<Instant>,
}

impl Drop for SettingsGlass {
    fn drop(&mut self) {
        self.close_waitable();
    }
}

impl SettingsGlass {
    pub fn new() -> Self {
        Self {
            active_meta: None,
            last_plate: None,
            bound_hwnd: 0,
            dxgi_factory: None,
            swap_chain: None,
            swap_back: None,
            swap_rtv: None,
            waitable_obj: HANDLE::default(),
            window_rt_tex: None,
            window_rt_rtv: None,
            window_rt_srv: None,
            _comp_target: None,
            _comp_visual: None,
            pipeline: None,
            bg_overlay: None,
            fg_overlay: None,
            size: (0, 0),
            dirty: false,
            hidden_for_minimize: false,
            last_step: None,
            last_present_at: None,
        }
    }

    /// Pre-loads the Settings GPU shaders & constant buffers at startup (matching
    /// `GlassPlate::precreate`) so the first open never stalls the shared glass thread.
    pub fn precreate(&mut self, renderer: &D3DGlassRenderer) -> Result<()> {
        if self.pipeline.is_none() {
            self.pipeline = Some(ControlsPipeline::new(&renderer.device)?);
        }
        Ok(())
    }

    fn close_waitable(&mut self) {
        if !self.waitable_obj.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.waitable_obj);
            }
            self.waitable_obj = HANDLE::default();
        }
    }

    fn wait_for_frame(&self, timeout_ms: u32) -> bool {
        if self.waitable_obj.is_invalid() {
            return true;
        }
        unsafe { WaitForSingleObjectEx(self.waitable_obj, timeout_ms, false) == WAIT_OBJECT_0 }
    }

    pub fn has_waitable_object(&self) -> bool {
        !self.waitable_obj.is_invalid()
    }

    pub fn visible(&self) -> bool {
        self.active_meta.is_some() && self.bound_hwnd != 0 && !self.hidden_for_minimize
    }

    pub fn is_animating(&self) -> bool {
        self.visible() && self.active_meta.is_some_and(|m| m.animating)
    }

    pub fn needs_redraw(&self) -> bool {
        self.visible() && (self.dirty || self.is_animating())
    }

    fn ready_to_draw(&self) -> bool {
        self.visible()
            && self.swap_chain.is_some()
            && self.swap_rtv.is_some()
            && self.window_rt_rtv.is_some()
            && self.window_rt_srv.is_some()
            && self.pipeline.is_some()
    }

    pub fn can_pace_vsync(&self) -> bool {
        self.is_animating() && self.ready_to_draw()
    }

    pub fn has_ready_render(&self) -> bool {
        self.needs_redraw() && self.ready_to_draw()
    }

    pub fn poll_hot_reload(&mut self, renderer: &D3DGlassRenderer) -> bool {
        let Some(pipe) = self.pipeline.as_mut() else {
            return false;
        };
        if pipe.poll_hot_reload(&renderer.device) {
            self.dirty = true;
            true
        } else {
            false
        }
    }

    pub fn begin_frame(&mut self, renderer: &D3DGlassRenderer) {
        let Some(meta) = peek_settings_meta() else {
            self.teardown(renderer);
            return;
        };

        let hwnd = HWND(meta.hwnd_raw as *mut core::ffi::c_void);
        let alive = meta.hwnd_raw != 0 && unsafe { IsWindow(Some(hwnd)).as_bool() };
        if !alive {
            clear_settings_if_dead(meta.hwnd_raw);
            self.teardown(renderer);
            return;
        }

        let width = meta.plate.width().max(1) as u32;
        let height = meta.plate.height().max(1) as u32;
        let hwnd_changed = self.bound_hwnd != meta.hwnd_raw;

        if hwnd_changed {
            self.bound_hwnd = meta.hwnd_raw;
            self._comp_target = None;
            self._comp_visual = None;
            self.bg_overlay = None;
            self.fg_overlay = None;
        }

        if self.pipeline.is_none() {
            match ControlsPipeline::new(&renderer.device) {
                Ok(p) => self.pipeline = Some(p),
                Err(err) => {
                    log::warn!("[settings_glass] pipeline init failed: {err:#}");
                    self.teardown(renderer);
                    return;
                }
            }
        }

        if hwnd_changed || self.size != (width, height) || self.swap_chain.is_none() {
            if let Err(err) = self.rebuild_surfaces(renderer, hwnd, width, height) {
                log::warn!("[settings_glass] rebuild_surfaces failed: {err:#}");
                self.teardown(renderer);
                return;
            }
            self.size = (width, height);
            self.dirty = true;
        }

        let minimized = unsafe { IsIconic(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() };
        if minimized != self.hidden_for_minimize {
            self.hidden_for_minimize = minimized;
            if !minimized {
                self.dirty = true;
            }
        }

        if !self.hidden_for_minimize && self.last_plate != Some(meta.plate) {
            self.last_plate = Some(meta.plate);
            self.dirty = true;
        }

        if meta.dirty || meta.animating {
            self.dirty = true;
        }
        if !meta.animating {
            self.last_step = None;
        }
        self.active_meta = Some(meta);
    }

    pub fn teardown(&mut self, renderer: &D3DGlassRenderer) {
        if self.bound_hwnd == 0 && self.active_meta.is_none() {
            return;
        }
        if let Some(visual) = self._comp_visual.as_ref() {
            unsafe {
                let _ = visual.SetContent(None);
                let _ = renderer._comp_device.Commit();
            }
        }
        self._comp_visual = None;
        self._comp_target = None;
        self.close_waitable();
        self.swap_rtv = None;
        self.swap_back = None;
        self.swap_chain = None;
        self.window_rt_srv = None;
        self.window_rt_rtv = None;
        self.window_rt_tex = None;
        self.bg_overlay = None;
        self.fg_overlay = None;
        self.size = (0, 0);
        self.active_meta = None;
        self.last_plate = None;
        self.bound_hwnd = 0;
        self.dirty = false;
        self.hidden_for_minimize = false;
        self.last_step = None;
        self.last_present_at = None;
        renderer.flush_unbound();
    }

    fn rebuild_surfaces(
        &mut self,
        renderer: &D3DGlassRenderer,
        hwnd: HWND,
        width: u32,
        height: u32,
    ) -> Result<()> {
        let device = &renderer.device;
        let comp = &renderer._comp_device;
        unsafe {
            if let Some(visual) = self._comp_visual.as_ref() {
                let _ = visual.SetContent(None);
                let _ = comp.Commit();
            }
            self.close_waitable();
            self.swap_rtv = None;
            self.swap_back = None;
            self.swap_chain = None;
            self.window_rt_srv = None;
            self.window_rt_rtv = None;
            self.window_rt_tex = None;

            let factory = if let Some(f) = self.dxgi_factory.clone() {
                f
            } else {
                let f: IDXGIFactory2 =
                    CreateDXGIFactory1().context("CreateDXGIFactory1 for settings")?;
                self.dxgi_factory = Some(f.clone());
                f
            };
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
                // Triple-buffered waitable FlipSequential swap chain paired with
                // `SetMaximumFrameLatency(2)` (matching `D3DGlassRenderer` and `GlassPlate`)
                // so DWM composition phase jitter never stalls animations for 2 VBlanks.
                BufferCount: 3,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
            };
            let swap_chain = factory
                .CreateSwapChainForComposition(device, &desc, None)
                .context("settings swap chain")?;
            let waitable_obj = if let Ok(sc2) = swap_chain.cast::<IDXGISwapChain2>() {
                let _ = sc2.SetMaximumFrameLatency(2);
                sc2.GetFrameLatencyWaitableObject()
            } else {
                HANDLE::default()
            };
            let swap_back: ID3D11Texture2D = swap_chain.GetBuffer(0).context("settings back buf")?;
            let mut swap_rtv = None;
            device
                .CreateRenderTargetView(&swap_back, None, Some(&mut swap_rtv))
                .context("settings swap RTV")?;

            let rt_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                ..Default::default()
            };
            let mut window_rt_tex = None;
            device
                .CreateTexture2D(&rt_desc, None, Some(&mut window_rt_tex))
                .context("settings window_rt tex")?;
            let window_rt_tex = window_rt_tex.context("window_rt tex missing")?;
            let mut window_rt_rtv = None;
            device
                .CreateRenderTargetView(&window_rt_tex, None, Some(&mut window_rt_rtv))
                .context("settings window_rt RTV")?;
            let mut window_rt_srv = None;
            device
                .CreateShaderResourceView(&window_rt_tex, None, Some(&mut window_rt_srv))
                .context("settings window_rt SRV")?;

            if self._comp_target.is_none() || self._comp_visual.is_none() {
                let target = comp
                    .CreateTargetForHwnd(hwnd, true)
                    .context("settings DComp target")?;
                let visual = comp.CreateVisual().context("settings visual")?;
                visual.SetContent(&swap_chain)?;
                target.SetRoot(&visual)?;
                comp.Commit()?;
                self._comp_target = Some(target);
                self._comp_visual = Some(visual);
            } else if let Some(visual) = self._comp_visual.as_ref() {
                visual.SetContent(&swap_chain)?;
                comp.Commit()?;
            }

            self.swap_chain = Some(swap_chain);
            self.swap_back = Some(swap_back);
            self.swap_rtv = swap_rtv;
            self.waitable_obj = waitable_obj;
            self.window_rt_tex = Some(window_rt_tex);
            self.window_rt_rtv = window_rt_rtv;
            self.window_rt_srv = window_rt_srv;
        }
        Ok(())
    }

    pub fn draw(
        &mut self,
        renderer: &D3DGlassRenderer,
        theme_kind: GlassThemeKind,
        pace_vsync: bool,
    ) -> Option<PresentStatus> {
        if !self.ready_to_draw() {
            return None;
        }

        // Preserve the glass loop's single-VSync-owner invariant: only block on our
        // waitable semaphore and use `Present(1, 0)` when no popup `GlassPlate` already
        // paced VSync on this iteration. Otherwise stay non-blocking (`wait = 0`,
        // `Present(0, 0)`) so menu open/close never pays a double 33ms VBlank wait.
        let wait_ms = if pace_vsync {
            renderer.frame_wait_timeout_ms()
        } else {
            0
        };
        if !self.wait_for_frame(wait_ms) {
            return None;
        }

        // Step springs right after hardware VSync so every presented frame has exact dt.
        // When waking from idle on a latency-2 swap chain, advance the immediate slot-2
        // pre-fill frame by one hardware refresh period so VBlank 2 never duplicates frame 0.
        let now = Instant::now();
        let refresh_sec = renderer.refresh_period_sec();
        let is_prefill = pace_vsync
            && self.is_animating()
            && self
                .last_present_at
                .is_some_and(|t| now.saturating_duration_since(t).as_secs_f32() < refresh_sec * 0.5);
        let raw_dt = self
            .last_step
            .map(|prev| now.duration_since(prev).as_secs_f32().clamp(0.001, 0.033))
            .unwrap_or(refresh_sec.clamp(0.004, 0.017));
        let dt = if is_prefill {
            raw_dt.max(refresh_sec)
        } else {
            raw_dt
        };
        let Some((frame, bg_bmp, fg_bmp)) = step_settings_for_glass(dt, theme_kind) else {
            self.teardown(renderer);
            return None;
        };
        self.last_step = if frame.animating { Some(now) } else { None };
        if let Some(meta) = self.active_meta.as_mut() {
            meta.animating = frame.animating;
            meta.dirty = false;
        }
        let sync_interval = if pace_vsync { 1 } else { 0 };

        if let Some(bg) = bg_bmp {
            if let Err(err) =
                upload_overlay_tex(&renderer.device, &renderer.context, &mut self.bg_overlay, &bg)
            {
                log::warn!("[settings_glass] bg upload failed: {err:#}");
            }
        }
        if let Some(fg) = fg_bmp {
            if let Err(err) =
                upload_overlay_tex(&renderer.device, &renderer.context, &mut self.fg_overlay, &fg)
            {
                log::warn!("[settings_glass] fg upload failed: {err:#}");
            }
        }

        let (plate_w, plate_h) = self.size;
        let scale = frame.scale.max(1.0);
        let is_light = theme_kind.uses_dark_ink();
        let is_light_surface = if is_light { 1.0 } else { 0.0 };

        let content_cx =
            (frame.content.left + frame.content.right) as f32 * 0.5 - frame.plate.left as f32;
        let content_cy =
            (frame.content.top + frame.content.bottom) as f32 * 0.5 - frame.plate.top as f32;
        let content_hw = (frame.content.width() as f32 * 0.5).max(1.0);
        let content_hh = (frame.content.height() as f32 * 0.5).max(1.0);
        let corner_px = (frame.corner_logical * scale)
            .min(content_hw)
            .min(content_hh)
            .max(1.0);

        // Pure solid Apple surface (Obsidian Dark `#161618` / Alabaster Light `#F8F8FA`)
        // with crisp 1px outer border and soft floating shadow.
        let (canvas_rgb, border_rgba, shadow_alpha, shadow_off_y) = if is_light {
            ([0.973, 0.973, 0.980, 1.0], [0.0, 0.0, 0.0, 0.08], 0.16, 6.0)
        } else {
            ([0.086, 0.086, 0.094, 1.0], [1.0, 1.0, 1.0, 0.10], 0.34, 8.0)
        };
        let canvas_item = [GlassControlGpu {
            rect: [content_cx, content_cy, content_hw, content_hh],
            tint: canvas_rgb,
            frost_color: border_rgba,
            optics: [corner_px, 2.45, 16.0 * scale, 0.0],
            highlights: [0.0, 0.0, shadow_alpha, shadow_off_y * scale],
            meta: [4.0, 0.0, 0.0, 0.0],
        }];

        let (swap_chain, swap_back, swap_rtv) = (
            self.swap_chain.as_ref()?,
            self.swap_back.as_ref()?,
            self.swap_rtv.as_ref()?,
        );
        let (window_rt_tex, window_rt_rtv, window_rt_srv) = (
            self.window_rt_tex.as_ref()?,
            self.window_rt_rtv.as_ref()?,
            self.window_rt_srv.as_ref()?,
        );
        let pipe = self.pipeline.as_ref()?;
        let ctx = &renderer.context;

        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: plate_w as f32,
            Height: plate_h as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let content_origin = [
            (frame.content.left - frame.plate.left) as f32,
            (frame.content.top - frame.plate.top) as f32,
        ];

        unsafe {
            // === PASS 1: Pure solid Apple squircle canvas + outer shadow -> `window_rt` ===
            ctx.ClearRenderTargetView(window_rt_rtv, &[0.0, 0.0, 0.0, 0.0]);
            ctx.OMSetRenderTargets(Some(&[Some(window_rt_rtv.clone())]), None);
            ctx.RSSetViewports(Some(&[viewport]));
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            draw_controls_batch(
                ctx,
                pipe,
                &renderer.sampler_clamp,
                None,
                plate_w as f32,
                plate_h as f32,
                frame.cursor_px,
                scale,
                is_light_surface,
                &canvas_item,
            );

            // === PASS 2a: Static typography & 1px hairlines -> `window_rt` ===
            if let Some(bg) = self.bg_overlay.as_ref() {
                blit_overlay(
                    ctx,
                    pipe,
                    &renderer.sampler_clamp,
                    plate_w as f32,
                    plate_h as f32,
                    content_origin,
                    [bg.size.0 as f32, bg.size.1 as f32],
                    [0.0, 0.0, 1.0, 1.0],
                    bg,
                );
            }

            // === PASS 2b: GPU Toggle tracks -> `window_rt` (refracted by Pass 3!) ===
            if !frame.tracks.is_empty() {
                draw_controls_batch(
                    ctx,
                    pipe,
                    &renderer.sampler_clamp,
                    None,
                    plate_w as f32,
                    plate_h as f32,
                    frame.cursor_px,
                    scale,
                    is_light_surface,
                    &frame.tracks,
                );
            }

            // Copy `window_rt` to swap chain back buffer before Pass 3 reads `window_rt` as SRV.
            ctx.OMSetRenderTargets(None, None);
            ctx.CopyResource(swap_back, window_rt_tex);
            ctx.OMSetRenderTargets(Some(&[Some(swap_rtv.clone())]), None);

            // === PASS 3: Liquid Glass Buttons & Toggle droplets -> `swap_chain` ===
            if !frame.controls.is_empty() {
                draw_controls_batch(
                    ctx,
                    pipe,
                    &renderer.sampler_clamp,
                    Some(window_rt_srv),
                    plate_w as f32,
                    plate_h as f32,
                    frame.cursor_px,
                    scale,
                    is_light_surface,
                    &frame.controls,
                );
            }

            // === PASS 4: GPU-scaled button text quads -> `swap_chain` ===
            if let Some(fg) = self.fg_overlay.as_ref() {
                for quad in &frame.fg_quads {
                    blit_overlay(
                        ctx,
                        pipe,
                        &renderer.sampler_clamp,
                        plate_w as f32,
                        plate_h as f32,
                        quad.dest_origin,
                        quad.dest_size,
                        quad.uv_rect,
                        fg,
                    );
                }
            }

            let hr = swap_chain.Present(sync_interval, DXGI_PRESENT(0));
            self.last_present_at = Some(Instant::now());
            self.dirty = false;
            Some(if hr == DXGI_STATUS_OCCLUDED {
                PresentStatus::Occluded
            } else {
                PresentStatus::Presented
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_controls_batch(
    ctx: &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    pipe: &ControlsPipeline,
    sampler: &windows::Win32::Graphics::Direct3D11::ID3D11SamplerState,
    window_rt_srv: Option<&ID3D11ShaderResourceView>,
    plate_w: f32,
    plate_h: f32,
    cursor_px: [f32; 2],
    scale: f32,
    is_light_surface: f32,
    items: &[GlassControlGpu],
) {
    let count = items.len().min(MAX_GPU_CONTROLS);
    if count == 0 {
        return;
    }
    unsafe {
        let mut sb_map = D3D11_MAPPED_SUBRESOURCE::default();
        if ctx
            .Map(
                &pipe.controls_buf,
                0,
                D3D11_MAP_WRITE_DISCARD,
                0,
                Some(&mut sb_map),
            )
            .is_ok()
        {
            std::ptr::copy_nonoverlapping(
                items.as_ptr(),
                sb_map.pData as *mut GlassControlGpu,
                count,
            );
            ctx.Unmap(&pipe.controls_buf, 0);
        }

        let gcb = ControlsGlobalCb {
            win_size: [plate_w, plate_h],
            cursor_px,
            dpi_scale: scale,
            control_count: count as u32,
            is_light_surface,
            _pad0: 0.0,
            uv_rect: [0.0, 0.0, 1.0, 1.0],
        };
        let mut cb_map = D3D11_MAPPED_SUBRESOURCE::default();
        if ctx
            .Map(&pipe.global_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut cb_map))
            .is_ok()
        {
            std::ptr::copy_nonoverlapping(
                &gcb as *const ControlsGlobalCb,
                cb_map.pData as *mut ControlsGlobalCb,
                1,
            );
            ctx.Unmap(&pipe.global_cb, 0);
        }

        ctx.OMSetBlendState(&pipe.premul_blend, None, 0xFFFF_FFFF);
        ctx.VSSetShader(&pipe.ctrl_vs, None);
        ctx.PSSetShader(&pipe.ctrl_ps, None);
        ctx.VSSetConstantBuffers(0, Some(&[Some(pipe.global_cb.clone())]));
        ctx.PSSetConstantBuffers(0, Some(&[Some(pipe.global_cb.clone())]));
        ctx.VSSetShaderResources(1, Some(&[Some(pipe.controls_srv.clone())]));
        ctx.PSSetShaderResources(
            0,
            Some(&[window_rt_srv.cloned(), Some(pipe.controls_srv.clone())]),
        );
        ctx.PSSetSamplers(0, Some(&[Some(sampler.clone())]));
        ctx.DrawInstanced(6, count as u32, 0, 0);
        ctx.VSSetShaderResources(1, Some(&[None]));
        ctx.PSSetShaderResources(0, Some(&[None, None]));
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn blit_overlay(
    ctx: &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    pipe: &ControlsPipeline,
    sampler: &windows::Win32::Graphics::Direct3D11::ID3D11SamplerState,
    plate_w: f32,
    plate_h: f32,
    dest_origin: [f32; 2],
    dest_size: [f32; 2],
    uv_rect: [f32; 4],
    overlay: &OverlayTex,
) {
    let cb = ControlsGlobalCb {
        win_size: [plate_w, plate_h],
        cursor_px: dest_origin,
        dpi_scale: dest_size[0],
        control_count: 0,
        is_light_surface: dest_size[1],
        _pad0: 0.0,
        uv_rect,
    };
    unsafe {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        if ctx
            .Map(&pipe.global_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
            .is_err()
        {
            return;
        }
        std::ptr::copy_nonoverlapping(
            &cb as *const ControlsGlobalCb,
            mapped.pData as *mut ControlsGlobalCb,
            1,
        );
        ctx.Unmap(&pipe.global_cb, 0);

        ctx.OMSetBlendState(&pipe.premul_blend, None, 0xFFFF_FFFF);
        ctx.VSSetShader(&pipe.blit_vs, None);
        ctx.PSSetShader(&pipe.blit_ps, None);
        ctx.VSSetConstantBuffers(0, Some(&[Some(pipe.global_cb.clone())]));
        ctx.PSSetShaderResources(0, Some(&[Some(overlay.srv.clone())]));
        ctx.PSSetSamplers(0, Some(&[Some(sampler.clone())]));
        ctx.Draw(6, 0);
        ctx.PSSetShaderResources(0, Some(&[None]));
    }
}

fn upload_overlay_tex(
    device: &ID3D11Device,
    context: &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    slot: &mut Option<OverlayTex>,
    bmp: &SettingsOverlayBitmap,
) -> Result<()> {
    if bmp.width == 0 || bmp.height == 0 || bmp.pixels.len() < (bmp.width * bmp.height) as usize {
        return Ok(());
    }
    let reuse = slot
        .as_ref()
        .is_some_and(|cur| cur.size == (bmp.width, bmp.height));
    if reuse {
        if let Some(cur) = slot.as_mut() {
            unsafe {
                context.UpdateSubresource(
                    &cur.tex,
                    0,
                    None,
                    bmp.pixels.as_ptr() as *const _,
                    bmp.width * 4,
                    0,
                );
            }
            cur.rev = bmp.rev;
            return Ok(());
        }
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: bmp.width,
        Height: bmp.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: bmp.pixels.as_ptr() as *const _,
        SysMemPitch: bmp.width * 4,
        SysMemSlicePitch: 0,
    };
    unsafe {
        let mut tex = None;
        device
            .CreateTexture2D(&desc, Some(&init), Some(&mut tex))
            .context("settings overlay tex")?;
        let tex = tex.context("settings overlay tex missing")?;
        let mut srv = None;
        device
            .CreateShaderResourceView(&tex, None, Some(&mut srv))
            .context("settings overlay SRV")?;
        *slot = Some(OverlayTex {
            rev: bmp.rev,
            size: (bmp.width, bmp.height),
            tex,
            srv: srv.context("settings overlay srv missing")?,
        });
    }
    Ok(())
}

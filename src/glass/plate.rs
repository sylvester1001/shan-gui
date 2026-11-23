//! A second composition swap chain on the bar's D3D device.
//!
//! The plate rect and the rounded shape inside it are both parameters.
//! The interactive menu is a different HWND, so a later SDF merge can grow
//! this plate over the bar without turning the menu window into the glass.

use anyhow::{Context, Result};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        Graphics::{
            Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            Direct3D11::{
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE,
                D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE, D3D11_USAGE_DYNAMIC,
                D3D11_VIEWPORT, ID3D11Buffer, ID3D11Device, ID3D11RenderTargetView,
                ID3D11ShaderResourceView, ID3D11Texture2D,
            },
            DirectComposition::{
                DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget,
                IDCompositionVisual,
            },
            Dxgi::{
                Common::{
                    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
                },
                CreateDXGIFactory1, DXGI_PRESENT, DXGI_SCALING_STRETCH,
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice,
                IDXGIFactory2, IDXGISwapChain1,
            },
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, HWND_TOPMOST, RegisterClassW, SW_HIDE, SWP_NOACTIVATE,
            SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetWindowPos, ShowWindow, WNDCLASSW,
            WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW,
            WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
        },
    },
    core::{Interface, w},
};

use crate::{
    glass::{
        anim::{DEFAULT_FADE, FadeClock},
        blur::DualKawaseBlur,
        bridge::{self, PlateRequest},
        capture::DesktopCapture,
        d3d::{D3DGlassRenderer, GlassParamsCb},
    },
    layout::PhysRect,
};

unsafe extern "system" fn plate_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

pub struct GlassPlate {
    hwnd: Option<HWND>,
    swap_chain: Option<IDXGISwapChain1>,
    rtv: Option<ID3D11RenderTargetView>,
    cb: Option<ID3D11Buffer>,
    _comp_device: Option<IDCompositionDevice>,
    _comp_target: Option<IDCompositionTarget>,
    _comp_visual: Option<IDCompositionVisual>,
    size: (u32, u32),
    request: Option<PlateRequest>,
    seen_generation: u64,
    closing: bool,
    clock: FadeClock,
    blur: Option<DualKawaseBlur>,
}

impl GlassPlate {
    pub fn new() -> Self {
        Self {
            hwnd: None,
            swap_chain: None,
            rtv: None,
            cb: None,
            _comp_device: None,
            _comp_target: None,
            _comp_visual: None,
            size: (0, 0),
            request: None,
            seen_generation: 0,
            closing: false,
            clock: FadeClock::idle(),
            blur: None,
        }
    }

    pub fn is_fading(&self) -> bool {
        self.clock.running()
    }

    pub fn visible(&self) -> bool {
        self.request.is_some() && (self.clock.value() > 0.01 || self.clock.target() > 0.0)
    }

    /// Apply a new open/close from the menu thread and keep the fade clock moving.
    pub fn begin_frame(&mut self, renderer: &D3DGlassRenderer, capture: &mut DesktopCapture) {
        let snap = bridge::snapshot();
        if snap.generation != self.seen_generation {
            self.seen_generation = snap.generation;
            self.closing = false;
            if let Some(request) = snap.show {
                if let Err(err) = self.ensure(renderer, request.plate, request.content_hwnd) {
                    log::warn!("glass menu plate failed: {err:#}");
                    self.request = None;
                    capture.set_plate_region(None);
                } else {
                    if let Some(hwnd) = self.hwnd {
                        crate::win32::register_bar_hwnd(hwnd.0 as isize);
                        capture.refresh_popup_exclusion();
                    }
                    capture.set_plate_region(Some(request.plate));
                    self.request = Some(request);
                    self.clock.retarget(1.0, DEFAULT_FADE);
                }
            }
        } else if snap.closing && !self.closing && self.request.is_some() {
            self.closing = true;
            self.clock.retarget(0.0, DEFAULT_FADE);
        }

        bridge::set_opacity(self.clock.value());
        if self.clock.target() <= 0.0 && !self.clock.running() && self.closing {
            self.conceal(capture);
        }
    }

    /// Drop the plate immediately. Used when the desktop goes fullscreen.
    pub fn conceal(&mut self, capture: &mut DesktopCapture) {
        if self.request.is_none() && self.hwnd.is_none() {
            return;
        }
        self.clock.retarget(0.0, std::time::Duration::ZERO);
        self.request = None;
        self.closing = false;
        bridge::set_opacity(0.0);
        capture.set_plate_region(None);
        if let Some(hwnd) = self.hwnd {
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
    }

    pub fn draw(
        &mut self,
        renderer: &D3DGlassRenderer,
        capture: &DesktopCapture,
        base: &GlassParamsCb,
    ) {
        if !self.visible() {
            return;
        }
        let Some(request) = self.request else {
            return;
        };
        let (sharp_tex, sharp_srv) = {
            let Some((tex, srv)) = capture.plate_sources() else {
                return;
            };
            (tex.clone(), srv.clone())
        };
        let opacity = self.clock.value();
        if opacity <= 0.001 {
            return;
        }
        let (plate_w, plate_h) = self.size;
        if self
            .blur
            .as_ref()
            .is_none_or(|blur| !blur.matches(plate_w, plate_h))
        {
            match DualKawaseBlur::new(
                renderer.device.clone(),
                renderer.context.clone(),
                plate_w,
                plate_h,
                capture.tex_format(),
            ) {
                Ok(blur) => self.blur = Some(blur),
                Err(err) => {
                    log::warn!("menu plate blur failed: {err:?}");
                    return;
                }
            }
        }
        let blur_srv = {
            let Some(blur) = self.blur.as_mut() else {
                return;
            };
            let radius = (request.material.blur_radius * request.scale.max(1.0)).max(1.0);
            if let Err(err) = blur.run(
                &sharp_tex,
                &sharp_srv,
                capture.tex_format(),
                &renderer.sampler_clamp,
                &renderer.blend_state,
                radius,
            ) {
                log::warn!("menu plate blur pass failed: {err:?}");
            }
            blur.output_srv().clone()
        };
        let mut params = *base;
        params.opacity = opacity;
        params.win_size = [plate_w as f32, plate_h as f32];
        params.cap_origin = [0.0, 0.0];
        params.cap_size = [plate_w as f32, plate_h as f32];
        params.has_capture = 1.0;
        params.debug_view = 0;
        let content_w = request.content.width().max(1) as f32;
        let content_h = request.content.height().max(1) as f32;
        params.half_size = [content_w * 0.5, content_h * 0.5];
        params.corner_radius = request
            .corner_px
            .min(params.half_size[0])
            .min(params.half_size[1]);
        params.dpi_scale = request.scale;
        apply_menu_material(&mut params, &request.material, request.scale);
        params.corner_power = request.corner_power.max(2.0);
        self.place_under_menu();
        if let Err(err) = self.present(renderer, &sharp_srv, &blur_srv, &params) {
            log::warn!("menu plate present failed: {err:?}");
        }
    }
}

fn insert_after(content: isize) -> HWND {
    if content == 0 {
        HWND_TOPMOST
    } else {
        HWND(content as *mut core::ffi::c_void)
    }
}

impl GlassPlate {
    fn place_under_menu(&self) {
        let Some(plate) = self.hwnd else {
            return;
        };
        let Some(request) = self.request else {
            return;
        };
        unsafe {
            let _ = SetWindowPos(
                plate,
                Some(insert_after(request.content_hwnd)),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    fn ensure(
        &mut self,
        renderer: &D3DGlassRenderer,
        plate: PhysRect,
        content: isize,
    ) -> Result<()> {
        let width = plate.width().max(1) as u32;
        let height = plate.height().max(1) as u32;
        if self.hwnd.is_none() {
            self.hwnd = Some(create_plate_window(plate)?);
        }
        let hwnd = self.hwnd.context("plate hwnd missing")?;
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(insert_after(content)),
                plate.left,
                plate.top,
                width as i32,
                height as i32,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        if self.size != (width, height) || self.swap_chain.is_none() {
            self.rebuild_swapchain(&renderer.device, hwnd, width, height)?;
            self.size = (width, height);
            self.blur = None;
        }
        Ok(())
    }

    fn rebuild_swapchain(
        &mut self,
        device: &ID3D11Device,
        hwnd: HWND,
        width: u32,
        height: u32,
    ) -> Result<()> {
        unsafe {
            let factory: IDXGIFactory2 =
                CreateDXGIFactory1().context("CreateDXGIFactory1 for menu plate")?;
            let dxgi: IDXGIDevice = device.cast().context("IDXGIDevice")?;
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
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: 0,
            };
            let swap_chain = factory
                .CreateSwapChainForComposition(device, &desc, None)
                .context("menu plate swap chain")?;
            let back: ID3D11Texture2D = swap_chain.GetBuffer(0).context("plate back buffer")?;
            let mut rtv = None;
            device
                .CreateRenderTargetView(&back, None, Some(&mut rtv))
                .context("plate RTV")?;
            let comp: IDCompositionDevice =
                DCompositionCreateDevice(&dxgi).context("plate DComp")?;
            let target = comp
                .CreateTargetForHwnd(hwnd, true)
                .context("plate DComp target")?;
            let visual = comp.CreateVisual().context("plate visual")?;
            visual.SetContent(&swap_chain).context("plate SetContent")?;
            target.SetRoot(&visual).context("plate SetRoot")?;
            comp.Commit().context("plate Commit")?;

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

            self.swap_chain = Some(swap_chain);
            self.rtv = rtv;
            self._comp_device = Some(comp);
            self._comp_target = Some(target);
            self._comp_visual = Some(visual);
        }
        Ok(())
    }

    fn present(
        &self,
        renderer: &D3DGlassRenderer,
        sharp: &ID3D11ShaderResourceView,
        blur: &ID3D11ShaderResourceView,
        params: &GlassParamsCb,
    ) -> Result<()> {
        let Some(swap_chain) = self.swap_chain.as_ref() else {
            return Ok(());
        };
        let Some(rtv) = self.rtv.as_ref() else {
            return Ok(());
        };
        let Some(cb) = self.cb.as_ref() else {
            return Ok(());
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
                .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 0.0]);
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
            swap_chain
                .Present(0, DXGI_PRESENT(0))
                .ok()
                .context("plate Present")?;
            renderer
                .context
                .PSSetShaderResources(0, Some(&[None, None]));
        }
        Ok(())
    }
}

/// Clear liquid glass: a light blur, a bent rim, and a flat center.
/// The bar's thick lens stays on the bar's own constant buffer.
fn apply_menu_material(params: &mut GlassParamsCb, material: &crate::theme::Material, scale: f32) {
    let scale = scale.max(1.0);
    let band = material.refraction_px * scale;
    params.bezel = band.max(1.0);
    params.bezel_height = band * 0.7;
    params.ior = material.lens_ior;
    params.thickness = material.lens_depth * scale;
    params.lens_sign = 1.0;
    params.ca = 0.0;
    params.sharp_mix = 0.0;
    params.saturation = material.saturation;
    params.brightness = 0.0;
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
    params.style_clear = 1.0;
    params.noise = material.noise;
}

fn create_plate_window(rect: PhysRect) -> Result<HWND> {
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
            WS_POPUP,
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
        Ok(hwnd)
    }
}

//! Single-HWND 3-pass D3D11 + DirectComposition Liquid Glass renderer for the Settings window.
//!
//! Renders directly onto the Settings window's own `HWND` with a DXGI waitable swap chain
//! (`DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT`, `SetMaximumFrameLatency(1)`):
//! - Pass 1:  `shaders/glass.hlsl` + `DualKawaseBlur` -> offscreen `window_rt`
//! - Pass 2a: static `bg_overlay` (rasterized ONCE on open/theme change) -> `window_rt`
//! - Pass 2b: GPU pill tracks (`shaders/glass_controls.hlsl`, `kind=3`) -> `window_rt`
//! - Pass 3:  real 3D convex-dome Snell-refracting Liquid Glass controls (`kind=1`) reading
//!            `window_rt` 1:1 razor-sharp -> `swap_chain`
//!
//! Allocates GPU resources strictly on demand when opened and tears everything down on close.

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
        blur::DualKawaseBlur,
        bridge::{PlateSlot, SettingsOverlayBitmap},
        capture::DesktopCapture,
        d3d::{D3DGlassRenderer, GlassParamsCb, PresentStatus},
        params::GlassParams,
        shaders,
    },
    glass_ui::primitive::GlassControlGpu,
    layout::PhysRect,
    theme::{GlassThemeKind, Material},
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
    glass_cb: Option<ID3D11Buffer>,
    _comp_target: Option<IDCompositionTarget>,
    _comp_visual: Option<IDCompositionVisual>,
    pipeline: Option<ControlsPipeline>,
    blur: Option<DualKawaseBlur>,
    bg_overlay: Option<OverlayTex>,
    fg_overlay: Option<OverlayTex>,
    size: (u32, u32),
    dirty: bool,
    blur_dirty: bool,
    last_blur_radius: f32,
    hidden_for_minimize: bool,
    last_step: Option<Instant>,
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
            glass_cb: None,
            _comp_target: None,
            _comp_visual: None,
            pipeline: None,
            blur: None,
            bg_overlay: None,
            fg_overlay: None,
            size: (0, 0),
            dirty: false,
            blur_dirty: true,
            last_blur_radius: -1.0,
            hidden_for_minimize: false,
            last_step: None,
        }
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

    fn ready_to_draw(&self, capture: &DesktopCapture) -> bool {
        self.visible()
            && self.swap_chain.is_some()
            && self.swap_rtv.is_some()
            && self.window_rt_rtv.is_some()
            && self.window_rt_srv.is_some()
            && self.pipeline.is_some()
            && capture.plate_sources_for(PlateSlot::Settings).is_some()
    }

    pub fn can_pace_vsync(&self, capture: &DesktopCapture) -> bool {
        self.is_animating() && self.ready_to_draw(capture)
    }

    pub fn has_ready_render(&self, capture: &DesktopCapture) -> bool {
        self.needs_redraw() && self.ready_to_draw(capture)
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

    pub fn begin_frame(&mut self, renderer: &D3DGlassRenderer, capture: &mut DesktopCapture) {
        let meta = peek_settings_meta();
        let Some(meta) = meta else {
            self.teardown(renderer, capture);
            return;
        };

        let hwnd = HWND(meta.hwnd_raw as *mut core::ffi::c_void);
        let alive = meta.hwnd_raw != 0 && unsafe { IsWindow(Some(hwnd)).as_bool() };
        if !alive {
            clear_settings_if_dead(meta.hwnd_raw);
            self.teardown(renderer, capture);
            return;
        }

        let width = meta.plate.width().max(1) as u32;
        let height = meta.plate.height().max(1) as u32;
        let hwnd_changed = self.bound_hwnd != meta.hwnd_raw;

        if hwnd_changed {
            if self.bound_hwnd != 0 {
                crate::bar_windows::unregister_bar_hwnd(self.bound_hwnd);
            }
            crate::bar_windows::register_bar_hwnd(meta.hwnd_raw);
            self.bound_hwnd = meta.hwnd_raw;
            self._comp_target = None;
            self._comp_visual = None;
            self.bg_overlay = None;
            self.fg_overlay = None;
            capture.refresh_popup_exclusion();
        }

        if self.pipeline.is_none() {
            match ControlsPipeline::new(&renderer.device) {
                Ok(p) => self.pipeline = Some(p),
                Err(err) => {
                    log::warn!("[settings_glass] pipeline init failed: {err:#}");
                    self.teardown(renderer, capture);
                    return;
                }
            }
        }

        if hwnd_changed || self.size != (width, height) || self.swap_chain.is_none() {
            if let Err(err) = self.rebuild_surfaces(renderer, hwnd, width, height) {
                log::warn!("[settings_glass] rebuild_surfaces failed: {err:#}");
                self.teardown(renderer, capture);
                return;
            }
            self.size = (width, height);
            self.blur_dirty = true;
            self.dirty = true;
        }

        let minimized = unsafe { IsIconic(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() };
        if minimized != self.hidden_for_minimize {
            self.hidden_for_minimize = minimized;
            if minimized {
                capture.set_plate_region_for(PlateSlot::Settings, None);
            } else {
                capture.set_plate_region_for(PlateSlot::Settings, Some(meta.plate));
                self.dirty = true;
                self.blur_dirty = true;
            }
        }

        if !self.hidden_for_minimize && self.last_plate != Some(meta.plate) {
            self.last_plate = Some(meta.plate);
            capture.set_plate_region_for(PlateSlot::Settings, Some(meta.plate));
            self.blur_dirty = true;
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

    pub fn teardown(&mut self, renderer: &D3DGlassRenderer, capture: &mut DesktopCapture) {
        if self.bound_hwnd == 0 && self.active_meta.is_none() {
            return;
        }
        capture.set_plate_region_for(PlateSlot::Settings, None);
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
        self.glass_cb = None;
        self.blur = None;
        self.bg_overlay = None;
        self.fg_overlay = None;
        self.size = (0, 0);
        self.active_meta = None;
        self.last_plate = None;
        self.dirty = false;
        self.blur_dirty = true;
        self.last_blur_radius = -1.0;
        self.hidden_for_minimize = false;
        self.last_step = None;

        if self.bound_hwnd != 0 {
            crate::bar_windows::unregister_bar_hwnd(self.bound_hwnd);
            self.bound_hwnd = 0;
            capture.refresh_popup_exclusion();
        }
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
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
            };
            let swap_chain = factory
                .CreateSwapChainForComposition(device, &desc, None)
                .context("settings swap chain")?;
            let waitable_obj = if let Ok(sc2) = swap_chain.cast::<IDXGISwapChain2>() {
                let _ = sc2.SetMaximumFrameLatency(1);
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

            if self.glass_cb.is_none() {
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
                    .context("settings glass cb")?;
                self.glass_cb = cb;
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
        capture: &mut DesktopCapture,
        base: &GlassParamsCb,
        glass_params: &GlassParams,
        theme_kind: GlassThemeKind,
        backdrop_updated: bool,
    ) -> Option<PresentStatus> {
        if !self.ready_to_draw(capture) {
            return None;
        }

        // Lock 1:1 to hardware VBlank via the swap chain's waitable frame-latency object.
        let wait_ms = renderer.frame_wait_timeout_ms();
        if !self.wait_for_frame(wait_ms) {
            return None;
        }

        // Step Toggle springs right after hardware VSync so every presented frame has exact dt.
        let now = Instant::now();
        let dt = self
            .last_step
            .map(|prev| now.duration_since(prev).as_secs_f32().clamp(0.001, 0.033))
            .unwrap_or(1.0 / 144.0);
        let Some((frame, bg_bmp, fg_bmp)) = step_settings_for_glass(dt, theme_kind) else {
            self.teardown(renderer, capture);
            return None;
        };
        let was_animating = self.active_meta.is_some_and(|m| m.animating);
        self.last_step = if frame.animating { Some(now) } else { None };
        if let Some(meta) = self.active_meta.as_mut() {
            meta.animating = frame.animating;
            meta.dirty = false;
        }
        let sync_interval = if was_animating || frame.animating { 1 } else { 0 };

        if let Some(bg) = bg_bmp {
            if let Err(err) = upload_overlay_tex(&renderer.device, &renderer.context, &mut self.bg_overlay, &bg) {
                log::warn!("[settings_glass] bg upload failed: {err:#}");
            }
        }
        if let Some(fg) = fg_bmp {
            if let Err(err) = upload_overlay_tex(&renderer.device, &renderer.context, &mut self.fg_overlay, &fg) {
                log::warn!("[settings_glass] fg upload failed: {err:#}");
            }
        }

        let (sharp_tex, sharp_srv, cap_rect) = {
            let (tex, srv, r) = capture.plate_sources_for(PlateSlot::Settings)?;
            (tex.clone(), srv.clone(), r)
        };
        let (plate_w, plate_h) = self.size;
        let cap_w = cap_rect.width().max(1) as u32;
        let cap_h = cap_rect.height().max(1) as u32;

        if let Some(blur) = self.blur.as_mut() {
            if !blur.matches(cap_w, cap_h) {
                if blur.resize(cap_w, cap_h, capture.tex_format()).is_err() {
                    return None;
                }
                self.blur_dirty = true;
            }
        } else {
            match DualKawaseBlur::new(
                renderer.device.clone(),
                renderer.context.clone(),
                cap_w,
                cap_h,
                capture.tex_format(),
            ) {
                Ok(b) => {
                    self.blur = Some(b);
                    self.blur_dirty = true;
                }
                Err(err) => {
                    log::warn!("[settings_glass] blur init failed: {err:?}");
                    return None;
                }
            }
        }

        let material = settings_window_material(glass_params, theme_kind, frame.blur_logical);
        let radius = (material.blur_radius * frame.scale.max(1.0)).max(2.0);
        if backdrop_updated || (radius - self.last_blur_radius).abs() > 0.05 {
            self.blur_dirty = true;
        }
        let blur_srv = {
            let blur = self.blur.as_mut()?;
            if self.blur_dirty {
                if let Err(err) = blur.run(
                    &sharp_tex,
                    &sharp_srv,
                    capture.tex_format(),
                    &renderer.sampler_clamp,
                    &renderer.blend_state,
                    radius,
                ) {
                    log::warn!("[settings_glass] blur run failed: {err:?}");
                } else {
                    self.blur_dirty = false;
                    self.last_blur_radius = radius;
                }
            }
            blur.output_srv().clone()
        };

        let scale = frame.scale.max(1.0);
        let content_cx =
            (frame.content.left + frame.content.right) as f32 * 0.5 - frame.plate.left as f32;
        let content_cy =
            (frame.content.top + frame.content.bottom) as f32 * 0.5 - frame.plate.top as f32;

        let mut params = *base;
        params.opacity = 1.0;
        params.win_size = [plate_w as f32, plate_h as f32];
        params.cap_origin = [
            (frame.plate.left - cap_rect.left) as f32,
            (frame.plate.top - cap_rect.top) as f32,
        ];
        params.cap_size = [cap_w as f32, cap_h as f32];
        params.has_capture = 1.0;
        params.debug_view = 0;
        params.half_size = [
            frame.content.width() as f32 * 0.5,
            frame.content.height() as f32 * 0.5,
        ];
        params.corner_radius = (frame.corner_logical * scale)
            .min(params.half_size[0])
            .min(params.half_size[1])
            .max(1.0);
        params.corner_power = 2.45;
        params.center_offset = [
            content_cx - plate_w as f32 * 0.5,
            content_cy - plate_h as f32 * 0.5,
        ];
        params._pad0 = [0.0, 0.0];
        params.dpi_scale = scale;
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
        let glass_cb = self.glass_cb.as_ref()?;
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
        let is_light_surface = if theme_kind.uses_dark_ink() { 1.0 } else { 0.0 };

        unsafe {
            // === PASS 1: Frosted Liquid Glass window backdrop -> `window_rt` ===
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            if ctx
                .Map(glass_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .is_err()
            {
                return None;
            }
            std::ptr::copy_nonoverlapping(
                &params as *const GlassParamsCb,
                mapped.pData as *mut GlassParamsCb,
                1,
            );
            ctx.Unmap(glass_cb, 0);

            ctx.ClearRenderTargetView(window_rt_rtv, &[0.0, 0.0, 0.0, 0.0]);
            ctx.OMSetRenderTargets(Some(&[Some(window_rt_rtv.clone())]), None);
            ctx.OMSetBlendState(&renderer.blend_state, None, 0xFFFF_FFFF);
            ctx.RSSetViewports(Some(&[viewport]));
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&renderer.vs, None);
            ctx.PSSetShader(&renderer.ps, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(glass_cb.clone())]));
            ctx.PSSetShaderResources(0, Some(&[Some(sharp_srv), Some(blur_srv)]));
            ctx.PSSetSamplers(0, Some(&[Some(renderer.sampler_clamp.clone())]));
            ctx.Draw(3, 0);
            ctx.PSSetShaderResources(0, Some(&[None, None]));

            // === PASS 2a: Static background card & labels -> `window_rt` ===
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

            // === PASS 2b: GPU pill tracks -> `window_rt` (0ms CPU, refracted by Pass 3!) ===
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

            // === PASS 3: Real 3D convex-dome Snell-refracting Liquid Glass controls -> `swap_chain` ===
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

            // === PASS 4: GPU-scaled button text quads sampled from static `fg_overlay` -> `swap_chain` ===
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
            let _ = renderer._comp_device.Commit();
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

fn settings_window_material(
    glass_params: &GlassParams,
    theme_kind: GlassThemeKind,
    blur_logical: f32,
) -> Material {
    let base = crate::theme::menu_material(theme_kind);
    let mut m = glass_params.resolve_menu_material(theme_kind, &base);
    m.blur_radius = blur_logical.clamp(6.0, 32.0);
    m.refraction_px = 14.0;
    m.bezel_height = 14.0;
    m.lens_depth = 34.0;
    m.sharp_mix = 0.14;
    m.ca = 0.03;
    m.shadow_sigma = 14.0;
    m.shadow_alpha = 0.24;
    m.shadow_offset_y = 6.0;
    match theme_kind {
        GlassThemeKind::DarkSmoked => {
            m.tint = [0.03, 0.04, 0.06, 0.38];
            m.rim_intensity = 0.56;
            m.sheen = 0.05;
            m.saturation = 1.38;
        }
        GlassThemeKind::Frost => {
            m.tint = [0.95, 0.97, 1.0, 0.52];
            m.rim_intensity = 0.60;
            m.sheen = 0.14;
            m.saturation = 1.25;
        }
        GlassThemeKind::Clear => {
            m.tint = [0.08, 0.11, 0.16, 0.28];
            m.rim_intensity = 0.58;
            m.sheen = 0.10;
            m.saturation = 1.35;
        }
    }
    m
}

//! A second composition swap chain on the bar's D3D device.
//!
//! The plate window is pre-created hidden before WGC starts capture so it sits
//! in the initial `SetWindowExclusionList` and never feeds back into its own blur.
//! The menu UI (hover pill, separators, and crisp text) is composited directly on
//! top of the glass in this same swap chain so text and glass fade atomically with
//! zero capture feedback.

use anyhow::{Context, Result, anyhow};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        Graphics::{
            Direct3D::{
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D11_SRV_DIMENSION_TEXTURE2D,
                Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile},
                ID3DBlob,
            },
            Direct3D11::{
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC,
                D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BUFFER_DESC,
                D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE,
                D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0,
                D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC,
                D3D11_VIEWPORT, ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11PixelShader,
                ID3D11RenderTargetView, ID3D11ShaderResourceView, ID3D11Texture2D,
                ID3D11VertexShader,
            },
            DirectComposition::{IDCompositionTarget, IDCompositionVisual},
            Dwm::{
                DWMNCRP_DISABLED, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_NCRENDERING_POLICY,
                DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DwmFlush, DwmSetWindowAttribute,
            },
            Dxgi::{
                Common::{
                    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
                },
                CreateDXGIFactory1, DXGI_ERROR_WAS_STILL_DRAWING, DXGI_PRESENT,
                DXGI_PRESENT_DO_NOT_WAIT, DXGI_SCALING_STRETCH, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory2, IDXGISwapChain1,
            },
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, GW_HWNDPREV, GetWindow, HWND_TOPMOST, IsWindow,
            IsWindowVisible, RegisterClassW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
            SWP_SHOWWINDOW, SetWindowPos, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
            WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
            WS_POPUP, WS_VISIBLE,
        },
    },
    core::{PCSTR, s, w},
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
    taskbar::menu::diag,
};

const OVERLAY_HLSL: &str = r#"
Texture2D<float4> overlay_tex : register(t0);

cbuffer OverlayCB : register(b0) {
    float2 offset_px;
    float2 size_px;
    float opacity;
    float corner_radius;
    float corner_power;
    float glow_strength;
    float4 glow_box;          // xy = center (content-local px), zw = half-size (px)
    float4 glow_cursor_time;  // xy = cursor (content-local px), z = time_sec, w = theme_mode (-1 dark, 0 clear, +1 frost)
};

struct VSOut {
    float4 pos : SV_Position;
};

VSOut vs_overlay(uint vid : SV_VertexID) {
    VSOut o;
    float2 uv = float2((vid << 1) & 2, vid & 2);
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return o;
}

float sd_squircle_raw(float2 p, float2 b, float r, float n) {
    float2 q = abs(p) - b + r;
    float2 qp = max(q, 0.0);
    float pe = clamp(n, 2.0, 6.0);
    float s = pow(qp.x, pe) + pow(qp.y, pe);
    float corner = (s > 0.0) ? pow(s, 1.0 / pe) : 0.0;
    return min(max(q.x, q.y), 0.0) + corner - r;
}

float sd_squircle_box(float2 p, float2 b, float r, float n) {
    float d = sd_squircle_raw(p, b, r, n);
    float eps = 0.5;
    float gx = sd_squircle_raw(p + float2(eps, 0.0), b, r, n) - sd_squircle_raw(p - float2(eps, 0.0), b, r, n);
    float gy = sd_squircle_raw(p + float2(0.0, eps), b, r, n) - sd_squircle_raw(p - float2(0.0, eps), b, r, n);
    float gl = sqrt(gx * gx + gy * gy);
    return (gl > 1e-4) ? (d / max(gl, 0.5)) : d;
}

float4 ps_overlay(VSOut inp) : SV_Target {
    float2 local = inp.pos.xy - offset_px;
    int2 local_i = int2(floor(local));
    if (local_i.x < 0 || local_i.y < 0 || local_i.x >= int(size_px.x) || local_i.y >= int(size_px.y)) {
        discard;
    }

    float op = saturate(opacity);
    float4 glow_premul = float4(0.0, 0.0, 0.0, 0.0);

    if (glow_strength > 0.001) {
        float2 half_plate = size_px * 0.5;
        float r = min(corner_radius, min(half_plate.x, half_plate.y));
        float d_outer = sd_squircle_box(local - half_plate, half_plate, r, corner_power);
        float outer_mask = saturate(0.5 - d_outer);

        if (outer_mask > 0.001) {
            float2 half_card = max(glow_box.zw, float2(16.0, 16.0));
            float2 rel = (local - glow_box.xy) / half_card;
            float t = glow_cursor_time.z;

            // Soft borderless card-region containment:
            // - Horizontal: fades smoothly to 0 before neighboring cards.
            // - Vertical: stays open along the bottom & side margins around the thumbnail,
            //   while tapering gently upward into the title band (~15-20% max at title text)
            //   so bright-backdrop Clear titles stay completely crisp and legible.
            float ex = smoothstep(1.08, 0.50, abs(rel.x));
            float ey_top = smoothstep(-1.18, -0.45, rel.y);
            float ey_bot = smoothstep(1.22, 0.78, rel.y);
            float card_env = ex * ey_top * ey_bot * outer_mask;

            if (card_env > 0.001) {
                // Restrained, water-damped pointer micro-influence (~10-12% bend, never chases cursor).
                float2 mouse_n = clamp((glow_cursor_time.xy - glow_box.xy) / half_card, -1.0, 1.0);
                float2 bend = mouse_n * float2(0.12, 0.10);

                // Gently tilted ribbon coordinates (~22 deg) so the flowing silk band sweeps
                // gracefully across the title area, side margins, and bottom edge alike.
                float2 q = float2(
                    rel.x * 0.927 - rel.y * 0.375,
                    rel.x * 0.375 + rel.y * 0.927
                );

                // Primary autonomous flowing light ribbon: wide sweep (±0.62) & plush cross-section
                // so the silk band clearly emerges around the opaque center thumbnail.
                float spine1 = sin(q.x * 1.85 - t * 1.05 + bend.x * 1.40) * 0.60
                             + sin(q.x * 3.10 + t * 0.68) * 0.16
                             + bend.y;
                float d1 = q.y - spine1;
                float band1 = exp(-(d1 * d1) / (0.56 * 0.56));
                float silk1 = 0.84 + 0.16 * sin(q.x * 2.80 - t * 1.35 + q.y * 1.60);

                // Companion half-cycle wave so one crest glides across the top/sides while the
                // other rolls beneath the bottom margin — continuous flow with no dead gaps.
                float spine2 = sin(q.x * 1.60 + t * 0.84 + 2.60 - bend.x * 0.95) * 0.66
                             - 0.12 - bend.y * 0.75;
                float d2 = q.y - spine2;
                float band2 = exp(-(d2 * d2) / (0.62 * 0.62)) * 0.74;

                // Soft screen union prevents bright hot-spot spikes where waves cross.
                float ribbon = 1.0 - (1.0 - band1 * silk1) * (1.0 - band2);

                // Clean two-tone liquid glass palette (restrained, zero muddiness).
                float mode = glow_cursor_time.w;
                float3 col_a;
                float3 col_b;
                float peak_alpha;
                if (mode > 0.25) {
                    // Frost: clean cool sky-blue <-> airy ice-blue.
                    col_a = float3(0.28, 0.58, 0.98);
                    col_b = float3(0.56, 0.80, 1.00);
                    peak_alpha = 0.38;
                } else if (mode < -0.25) {
                    // DarkSmoked: soft moon-white <-> glacier ice-blue.
                    col_a = float3(0.88, 0.94, 1.00);
                    col_b = float3(0.46, 0.76, 1.00);
                    peak_alpha = 0.46;
                } else {
                    // Clear: pure snow-white <-> whisper-light sky glass.
                    col_a = float3(1.00, 1.00, 1.00);
                    col_b = float3(0.74, 0.89, 1.00);
                    peak_alpha = 0.44;
                }

                float tone_t = 0.5 + 0.5 * sin(q.x * 1.45 - t * 0.78 + q.y * 0.85);
                float3 glow_rgb = lerp(col_a, col_b, tone_t);

                float ga = ribbon * card_env * peak_alpha * saturate(glow_strength) * op;
                glow_premul = float4(glow_rgb * ga, ga);
            }
        }
    }

    float4 tex_premul = overlay_tex.Load(int3(local_i, 0)) * op;
    // Composite crisp text, icons, and close button cleanly OVER the diffused light field.
    return tex_premul + glow_premul * (1.0 - tex_premul.a);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct OverlayCb {
    offset_px: [f32; 2],
    size_px: [f32; 2],
    opacity: f32,
    corner_radius: f32,
    corner_power: f32,
    glow_strength: f32,
    glow_box: [f32; 4],
    glow_cursor_time: [f32; 4],
}

struct OverlayPipeline {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cb: ID3D11Buffer,
    blend: ID3D11BlendState,
}

impl OverlayPipeline {
    fn new(device: &ID3D11Device) -> Result<Self> {
        let vs_blob = compile_shader(OVERLAY_HLSL, s!("vs_overlay"), s!("vs_5_0"))?;
        let ps_blob = compile_shader(OVERLAY_HLSL, s!("ps_overlay"), s!("ps_5_0"))?;
        unsafe {
            let mut vs = None;
            device
                .CreateVertexShader(
                    std::slice::from_raw_parts(
                        vs_blob.GetBufferPointer() as *const u8,
                        vs_blob.GetBufferSize(),
                    ),
                    None,
                    Some(&mut vs),
                )
                .context("CreateVertexShader menu overlay")?;
            let vs = vs.context("overlay VS null")?;

            let mut ps = None;
            device
                .CreatePixelShader(
                    std::slice::from_raw_parts(
                        ps_blob.GetBufferPointer() as *const u8,
                        ps_blob.GetBufferSize(),
                    ),
                    None,
                    Some(&mut ps),
                )
                .context("CreatePixelShader menu overlay")?;
            let ps = ps.context("overlay PS null")?;

            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<OverlayCb>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut cb = None;
            device
                .CreateBuffer(&cb_desc, None, Some(&mut cb))
                .context("CreateBuffer menu overlay cb")?;
            let cb = cb.context("overlay cb null")?;

            let mut blend_desc = D3D11_BLEND_DESC::default();
            let rt = &mut blend_desc.RenderTarget[0];
            rt.BlendEnable = true.into();
            rt.SrcBlend = D3D11_BLEND_ONE;
            rt.DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
            rt.BlendOp = D3D11_BLEND_OP_ADD;
            rt.SrcBlendAlpha = D3D11_BLEND_ONE;
            rt.DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
            rt.BlendOpAlpha = D3D11_BLEND_OP_ADD;
            rt.RenderTargetWriteMask = 0x0F;
            let mut blend = None;
            device
                .CreateBlendState(&blend_desc, Some(&mut blend))
                .context("CreateBlendState menu overlay")?;
            let blend = blend.context("overlay blend state null")?;

            Ok(Self { vs, ps, cb, blend })
        }
    }
}

fn compile_shader(src: &str, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let mut code = None;
    let mut errors = None;
    let hr = unsafe {
        D3DCompile(
            src.as_ptr().cast(),
            src.len(),
            None,
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(err) = hr {
        let msg = errors
            .map(|blob| unsafe {
                let bytes = std::slice::from_raw_parts(
                    blob.GetBufferPointer() as *const u8,
                    blob.GetBufferSize(),
                );
                String::from_utf8_lossy(bytes).into_owned()
            })
            .unwrap_or_default();
        return Err(anyhow!("menu overlay shader compile failed ({err:?}): {msg}"));
    }
    code.context("menu overlay shader bytecode missing")
}

unsafe extern "system" fn plate_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Explicit lifecycle for the menu glass plate.
///
/// Invariants preserved across every state:
/// 1. `plate_hwnd` stays `WS_VISIBLE` and is never shrunk to `1x1` on conceal
///    (shrinking an idle DirectComposition HWND to `1x1` can cause DWM to stop
///    compositing later presents, and `SW_HIDE` breaks WGC exclusion).
/// 2. `PlateSurface` shares `renderer._comp_device` with `glass_hwnd`.
/// 3. Swap-chain rebuild always detaches `visual.SetContent(None)` + `Commit()`
///    before releasing the previous swap chain.
/// 4. Presents use `DXGI_PRESENT_DO_NOT_WAIT`; a busy clear transitions to
///    `PendingClear` and retries on the next 8ms tick instead of blocking.
#[derive(Clone, Copy, Debug)]
enum PlatePhase {
    Concealed,
    Active {
        request: PlateRequest,
        last_drawn_opacity: f32,
    },
    Closing {
        request: PlateRequest,
        last_drawn_opacity: f32,
    },
    PendingClear,
}

impl PlatePhase {
    fn request(self) -> Option<PlateRequest> {
        match self {
            Self::Active { request, .. } | Self::Closing { request, .. } => Some(request),
            Self::Concealed | Self::PendingClear => None,
        }
    }

    fn last_drawn_opacity(self) -> Option<f32> {
        match self {
            Self::Active {
                last_drawn_opacity, ..
            }
            | Self::Closing {
                last_drawn_opacity, ..
            } => Some(last_drawn_opacity),
            Self::Concealed | Self::PendingClear => None,
        }
    }

    fn is_closing(self) -> bool {
        matches!(self, Self::Closing { .. })
    }

    fn is_pending_clear(self) -> bool {
        matches!(self, Self::PendingClear)
    }

    fn set_last_drawn_opacity(&mut self, opacity: f32) {
        match self {
            Self::Active {
                last_drawn_opacity, ..
            }
            | Self::Closing {
                last_drawn_opacity, ..
            } => *last_drawn_opacity = opacity,
            Self::Concealed | Self::PendingClear => {}
        }
    }
}

/// Pure, D3D-free state machine controlling open/close/fade/clear transitions.
struct PlateLogic {
    phase: PlatePhase,
    seen_generation: u64,
    seen_overlay_rev: u64,
    overlay_dirty: bool,
    clock: FadeClock,
}

impl PlateLogic {
    fn new() -> Self {
        Self {
            phase: PlatePhase::Concealed,
            seen_generation: 0,
            seen_overlay_rev: 0,
            overlay_dirty: false,
            clock: FadeClock::idle(),
        }
    }

    fn is_fading(&self) -> bool {
        self.clock.running() || self.phase.is_pending_clear()
    }

    fn visible(&self) -> bool {
        self.phase.request().is_some() && (self.clock.value() > 0.01 || self.clock.target() > 0.0)
    }

    fn needs_redraw(&self) -> bool {
        if self.phase.is_pending_clear() {
            return true;
        }
        let Some(last) = self.phase.last_drawn_opacity() else {
            return false;
        };
        self.visible() && (self.overlay_dirty || (self.clock.value() - last).abs() > 0.001)
    }

    fn start_open(&mut self, request: PlateRequest) {
        let switched_popup = self
            .phase
            .request()
            .is_some_and(|prev| prev.content_hwnd != request.content_hwnd);
        self.phase = PlatePhase::Active {
            request,
            last_drawn_opacity: -1.0,
        };
        self.overlay_dirty = true;
        if switched_popup {
            // Switching between distinct popups (e.g. hover preview -> context menu)
            // starts a clean 0 -> 1 fade-in instead of snapping at the prior plate's opacity.
            self.clock = FadeClock::idle();
        }
        self.clock.retarget(1.0, DEFAULT_FADE);
    }

    fn start_close(&mut self) {
        if let PlatePhase::Active {
            request,
            last_drawn_opacity,
        } = self.phase
        {
            self.phase = PlatePhase::Closing {
                request,
                last_drawn_opacity,
            };
            self.clock.retarget(0.0, DEFAULT_FADE);
        }
    }

    fn fail_open(&mut self) {
        self.phase = PlatePhase::Concealed;
        self.overlay_dirty = false;
        self.clock.retarget(0.0, std::time::Duration::ZERO);
    }

    fn should_conceal(&self) -> bool {
        self.phase.is_closing() && self.clock.target() <= 0.0 && !self.clock.running()
    }

    fn finish_conceal(&mut self, clear_busy: bool) {
        self.clock.retarget(0.0, std::time::Duration::ZERO);
        self.overlay_dirty = false;
        self.phase = if clear_busy {
            PlatePhase::PendingClear
        } else {
            PlatePhase::Concealed
        };
    }

    fn finish_pending_clear(&mut self, clear_busy: bool) {
        if self.phase.is_pending_clear() && !clear_busy {
            self.phase = PlatePhase::Concealed;
        }
    }

    fn mark_presented(&mut self, opacity: f32) {
        self.phase.set_last_drawn_opacity(opacity);
        self.overlay_dirty = false;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PresentOutcome {
    Presented,
    Busy,
}

/// Pure exponentially damped animator for the borderless flowing hover light.
struct HoverGlowAnim {
    center: [f32; 2],
    half_size: [f32; 2],
    cursor: [f32; 2],
    strength: f32,
    phase_sec: f32,
    last_tick: std::time::Instant,
}

impl HoverGlowAnim {
    fn new() -> Self {
        Self {
            center: [0.0, 0.0],
            half_size: [64.0, 64.0],
            cursor: [0.0, 0.0],
            strength: 0.0,
            phase_sec: 0.0,
            last_tick: std::time::Instant::now(),
        }
    }

    fn reset(&mut self) {
        self.strength = 0.0;
        self.last_tick = std::time::Instant::now();
    }

    fn is_active(&self) -> bool {
        self.strength > 0.004
    }

    fn step_dt(&mut self, target: Option<bridge::HoverGlowTarget>, dt: f32) {
        let dt = dt.clamp(0.0, 0.05);
        if let Some(t) = target {
            if self.strength <= 0.01 {
                self.center = t.center;
                self.half_size = t.half_size;
                self.cursor = t.cursor;
            } else {
                // Smooth card-to-card glide (~160ms) + slow watery drag on pointer micro-influence.
                let k_pos = 1.0 - (-dt * 12.0).exp();
                let k_cursor = 1.0 - (-dt * 4.5).exp();
                for i in 0..2 {
                    self.center[i] += (t.center[i] - self.center[i]) * k_pos;
                    self.half_size[i] += (t.half_size[i] - self.half_size[i]) * k_pos;
                    self.cursor[i] += (t.cursor[i] - self.cursor[i]) * k_cursor;
                }
            }
            // Gentle, unhurried fade-in (~260ms).
            let k_in = 1.0 - (-dt * 8.5).exp();
            self.strength = (self.strength + (1.0 - self.strength) * k_in).min(1.0);
            self.phase_sec = (self.phase_sec + dt) % 628.3185;
        } else if self.strength > 0.0 {
            // Gentle, unhurried fade-out (~240ms).
            let k_out = 1.0 - (-dt * 9.0).exp();
            self.strength *= 1.0 - k_out;
            self.phase_sec = (self.phase_sec + dt) % 628.3185;
            if self.strength < 0.004 {
                self.strength = 0.0;
            }
        }
    }

    fn step(&mut self, target: Option<bridge::HoverGlowTarget>) {
        let now = std::time::Instant::now();
        let dt = now.saturating_duration_since(self.last_tick).as_secs_f32();
        self.last_tick = now;
        self.step_dt(target, dt);
    }
}

pub struct GlassPlate {
    logic: PlateLogic,
    hover_glow: HoverGlowAnim,
    hwnd: Option<HWND>,
    swap_chain: Option<IDXGISwapChain1>,
    rtv: Option<ID3D11RenderTargetView>,
    cb: Option<ID3D11Buffer>,
    _comp_target: Option<IDCompositionTarget>,
    _comp_visual: Option<IDCompositionVisual>,
    size: (u32, u32),
    overlay_pipeline: Option<OverlayPipeline>,
    overlay_tex: Option<ID3D11Texture2D>,
    overlay_srv: Option<ID3D11ShaderResourceView>,
    overlay_size: (u32, u32),
    logged_present_gen: u64,
    logged_no_src_gen: u64,
    presents_in_gen: u32,
    blur: Option<DualKawaseBlur>,
}

impl GlassPlate {
    pub fn new() -> Self {
        Self {
            logic: PlateLogic::new(),
            hover_glow: HoverGlowAnim::new(),
            hwnd: None,
            swap_chain: None,
            rtv: None,
            cb: None,
            _comp_target: None,
            _comp_visual: None,
            size: (0, 0),
            overlay_pipeline: None,
            overlay_tex: None,
            overlay_srv: None,
            overlay_size: (0, 0),
            logged_present_gen: 0,
            logged_no_src_gen: 0,
            presents_in_gen: 0,
            blur: None,
        }
    }

    /// Creates the menu plate HWND as `WS_VISIBLE` with a live, transparent
    /// DirectComposition target and registers it in `BAR_HWNDS` *before*
    /// `WgcSession::start()`, matching `glass_hwnd` so DWM binds WGC exclusion
    /// to its active visual tree from the very first frame.
    pub fn precreate(&mut self, renderer: &D3DGlassRenderer) -> Result<()> {
        if self.hwnd.is_some() {
            return Ok(());
        }
        let init_rect = PhysRect {
            left: 0,
            top: 0,
            right: 16,
            bottom: 16,
        };
        let hwnd = create_plate_window(init_rect)?;
        self.hwnd = Some(hwnd);
        self.rebuild_swapchain(renderer, hwnd, 16, 16)?;
        self.size = (16, 16);
        unsafe {
            let _ = DwmFlush();
        }
        crate::win32::register_bar_hwnd(hwnd.0 as isize);
        Ok(())
    }

    pub fn is_fading(&self) -> bool {
        self.logic.is_fading() || (self.logic.visible() && self.hover_glow.is_active())
    }

    pub fn visible(&self) -> bool {
        self.logic.visible()
    }

    pub fn needs_redraw(&self) -> bool {
        self.logic.needs_redraw() || (self.logic.visible() && self.hover_glow.is_active())
    }

    /// Apply a new open/close from the menu thread and keep the fade clock moving.
    pub fn begin_frame(&mut self, renderer: &D3DGlassRenderer, capture: &mut DesktopCapture) {
        let snap = bridge::snapshot();
        if snap.generation != self.logic.seen_generation {
            self.logic.seen_generation = snap.generation;
            self.hover_glow.reset();
            if snap.closing {
                self.logic.start_close();
            } else if let Some(request) = snap.show {
                let was_new = self.hwnd.is_none();
                if let Err(err) = self.ensure(renderer, request.plate, request.content_hwnd) {
                    diag::trace("plate", || {
                        format!("gen={} ensure failed: {err:#}", snap.generation)
                    });
                    log::warn!("glass menu plate failed: {err:#}");
                    self.logic.fail_open();
                    capture.set_plate_region(None);
                } else {
                    if was_new {
                        if let Some(hwnd) = self.hwnd {
                            crate::win32::register_bar_hwnd(hwnd.0 as isize);
                        }
                        capture.refresh_popup_exclusion();
                    }
                    capture.set_plate_region(Some(request.plate));
                    self.logic.start_open(request);
                    self.presents_in_gen = 0;
                    diag::trace("plate", || {
                        format!(
                            "open gen={} plate=({},{},{},{}) has_src={}",
                            snap.generation,
                            request.plate.left,
                            request.plate.top,
                            request.plate.right,
                            request.plate.bottom,
                            capture.plate_sources().is_some()
                        )
                    });
                }
            }
        } else if snap.closing {
            self.logic.start_close();
        }

        self.hover_glow.step(if snap.closing { None } else { snap.hover_glow });

        if snap.overlay_revision != self.logic.seen_overlay_rev
            || (self.logic.phase.request().is_some() && self.overlay_tex.is_none())
        {
            if let Some(bmp) = bridge::overlay() {
                self.logic.seen_overlay_rev = bmp.revision;
                if let Err(err) = self.upload_overlay(renderer, &bmp) {
                    diag::trace("plate", || format!("overlay upload failed: {err:#}"));
                    log::warn!("menu overlay upload failed: {err:#}");
                } else {
                    self.logic.overlay_dirty = true;
                }
            }
        }

        bridge::set_opacity(self.logic.clock.value());
        if self.logic.should_conceal() {
            self.conceal(renderer, capture);
        } else if self.logic.phase.is_pending_clear() {
            let busy = self.clear_nonblocking(renderer) == PresentOutcome::Busy;
            self.logic.finish_pending_clear(busy);
        }
    }

    /// Clear the plate to fully transparent without `SW_HIDE` or `1x1` shrink so
    /// DWM keeps both WGC exclusion and DirectComposition active across idle periods.
    pub fn conceal(&mut self, renderer: &D3DGlassRenderer, capture: &mut DesktopCapture) {
        if self.logic.phase.request().is_none() && self.hwnd.is_none() {
            return;
        }
        self.hover_glow.reset();
        bridge::set_opacity(0.0);
        capture.set_plate_region(None);
        let busy = self.clear_nonblocking(renderer) == PresentOutcome::Busy;
        self.logic.finish_conceal(busy);
        diag::trace("plate", || {
            format!(
                "concealed gen={} presents={} pending_clear={busy}",
                self.logic.seen_generation, self.presents_in_gen
            )
        });
    }

    fn clear_nonblocking(&self, renderer: &D3DGlassRenderer) -> PresentOutcome {
        let (Some(rtv), Some(swap_chain)) = (self.rtv.as_ref(), self.swap_chain.as_ref()) else {
            return PresentOutcome::Presented;
        };
        unsafe {
            renderer
                .context
                .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 0.0]);
            let hr = swap_chain.Present(0, DXGI_PRESENT_DO_NOT_WAIT);
            if hr == DXGI_ERROR_WAS_STILL_DRAWING {
                return PresentOutcome::Busy;
            }
            let _ = renderer._comp_device.Commit();
            PresentOutcome::Presented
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
        let Some(request) = self.logic.phase.request() else {
            return;
        };
        let (sharp_tex, sharp_srv) = {
            let Some((tex, srv)) = capture.plate_sources() else {
                if self.logged_no_src_gen != self.logic.seen_generation {
                    self.logged_no_src_gen = self.logic.seen_generation;
                    diag::trace("plate", || {
                        format!(
                            "gen={} draw skipped: plate_sources=None",
                            self.logic.seen_generation
                        )
                    });
                }
                return;
            };
            (tex.clone(), srv.clone())
        };
        let opacity = self.logic.clock.value();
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
        let overlay_offset = [
            (request.content.left - request.plate.left) as f32,
            (request.content.top - request.plate.top) as f32,
        ];
        self.place_under_menu();
        match self.present(renderer, &sharp_srv, &blur_srv, &params, overlay_offset) {
            Err(err) => {
                diag::trace("plate", || {
                    format!("gen={} present failed: {err:?}", self.logic.seen_generation)
                });
                log::warn!("menu plate present failed: {err:?}");
            }
            Ok(PresentOutcome::Busy) => {
                // Swap chain busy (`DXGI_ERROR_WAS_STILL_DRAWING`); retry on next tick.
            }
            Ok(PresentOutcome::Presented) => {
                self.presents_in_gen = self.presents_in_gen.saturating_add(1);
                if self.logged_present_gen != self.logic.seen_generation {
                    self.logged_present_gen = self.logic.seen_generation;
                    diag::trace("plate", || {
                        format!(
                            "presented gen={} opacity={opacity:.2} size={}x{} overlay={}",
                            self.logic.seen_generation,
                            plate_w,
                            plate_h,
                            self.overlay_srv.is_some()
                        )
                    });
                }
                self.logic.mark_presented(opacity);
            }
        }
    }
}

fn insert_after(content: isize) -> HWND {
    if content == 0 {
        return HWND_TOPMOST;
    }
    let hwnd = HWND(content as *mut core::ffi::c_void);
    if unsafe { IsWindow(Some(hwnd)).as_bool() && IsWindowVisible(hwnd).as_bool() }
        && crate::win32::has_topmost_style(hwnd)
    {
        hwnd
    } else {
        HWND_TOPMOST
    }
}

impl GlassPlate {
    fn upload_overlay(
        &mut self,
        renderer: &D3DGlassRenderer,
        bmp: &bridge::OverlayBitmap,
    ) -> Result<()> {
        if bmp.width == 0 || bmp.height == 0 {
            return Ok(());
        }
        if self.overlay_pipeline.is_none() {
            self.overlay_pipeline = Some(OverlayPipeline::new(&renderer.device)?);
        }
        if self.overlay_size != (bmp.width, bmp.height) || self.overlay_tex.is_none() {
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
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            unsafe {
                renderer
                    .device
                    .CreateTexture2D(&desc, None, Some(&mut tex))
                    .context("CreateTexture2D menu overlay")?;
            }
            let tex = tex.context("overlay texture null")?;
            let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            };
            let mut srv = None;
            unsafe {
                renderer
                    .device
                    .CreateShaderResourceView(&tex, Some(&srv_desc), Some(&mut srv))
                    .context("CreateShaderResourceView menu overlay")?;
            }
            self.overlay_tex = Some(tex);
            self.overlay_srv = srv;
            self.overlay_size = (bmp.width, bmp.height);
        }
        if let Some(tex) = self.overlay_tex.as_ref() {
            let expected = (bmp.width as usize).saturating_mul(bmp.height as usize);
            if bmp.pixels.len() >= expected {
                unsafe {
                    renderer.context.UpdateSubresource(
                        tex,
                        0,
                        None,
                        bmp.pixels.as_ptr().cast(),
                        bmp.width * 4,
                        0,
                    );
                }
            }
        }
        Ok(())
    }

    fn place_under_menu(&self) {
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
            let need_topmost = !crate::win32::has_topmost_style(plate);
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

    fn ensure(
        &mut self,
        renderer: &D3DGlassRenderer,
        plate: PhysRect,
        content: isize,
    ) -> Result<()> {
        let width = plate.width().max(1) as u32;
        let height = plate.height().max(1) as u32;
        if self.hwnd.is_none() {
            let hwnd = create_plate_window(plate)?;
            crate::win32::register_bar_hwnd(hwnd.0 as isize);
            self.hwnd = Some(hwnd);
        }
        let hwnd = self.hwnd.context("plate hwnd missing")?;
        // Position the HWND before committing DirectComposition so DWM binds the
        // visual tree to the requested menu rect.
        unsafe {
            if !crate::win32::has_topmost_style(hwnd) {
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
                width as i32,
                height as i32,
                flags,
            ) {
                diag::trace("plate", || format!("SetWindowPos failed: {err:?}"));
            }
        }
        // Reuse the swap chain when dimensions match; rebuild only on size change
        // or initial creation, and always commit the shared DirectComposition device.
        let size_changed = self.size != (width, height);
        if size_changed || self.swap_chain.is_none() || self._comp_target.is_none() {
            self.rebuild_swapchain(renderer, hwnd, width, height)?;
            self.size = (width, height);
            if size_changed {
                self.blur = None;
            }
        } else {
            unsafe {
                let _ = renderer._comp_device.Commit();
            }
        }
        Ok(())
    }

    fn rebuild_swapchain(
        &mut self,
        renderer: &D3DGlassRenderer,
        hwnd: HWND,
        width: u32,
        height: u32,
    ) -> Result<()> {
        let device = &renderer.device;
        let comp = &renderer._comp_device;
        unsafe {
            // Detach and release any previous composition swap chain before allocating a
            // replacement so DComp/DXGI never retain a torn-down visual binding.
            if let Some(visual) = self._comp_visual.as_ref() {
                let _ = visual.SetContent(None);
                let _ = comp.Commit();
            }
            self.rtv = None;
            self.swap_chain = None;

            let factory: IDXGIFactory2 =
                CreateDXGIFactory1().context("CreateDXGIFactory1 for menu plate")?;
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
            if let Some(rtv_ref) = rtv.as_ref() {
                renderer
                    .context
                    .ClearRenderTargetView(rtv_ref, &[0.0, 0.0, 0.0, 0.0]);
                let _ = swap_chain.Present(0, DXGI_PRESENT(0));
            }

            // Share `renderer._comp_device` with `glass_hwnd` (which stays alive and
            // composited continuously) and reuse the target/visual so DWM keeps WGC
            // exclusion bound to this HWND.
            if self._comp_target.is_none() || self._comp_visual.is_none() {
                let target = comp
                    .CreateTargetForHwnd(hwnd, true)
                    .context("plate DComp target")?;
                let visual = comp.CreateVisual().context("plate visual")?;
                visual.SetContent(&swap_chain).context("plate SetContent")?;
                target.SetRoot(&visual).context("plate SetRoot")?;
                comp.Commit().context("plate Commit")?;
                self._comp_target = Some(target);
                self._comp_visual = Some(visual);
            } else if let Some(visual) = self._comp_visual.as_ref() {
                visual.SetContent(&swap_chain).context("plate SetContent")?;
                comp.Commit().context("plate Commit")?;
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

            self.swap_chain = Some(swap_chain);
            self.rtv = rtv;
        }
        Ok(())
    }

    fn present(
        &mut self,
        renderer: &D3DGlassRenderer,
        sharp: &ID3D11ShaderResourceView,
        blur: &ID3D11ShaderResourceView,
        params: &GlassParamsCb,
        overlay_offset: [f32; 2],
    ) -> Result<PresentOutcome> {
        let Some(swap_chain) = self.swap_chain.clone() else {
            return Ok(PresentOutcome::Busy);
        };
        let Some(rtv) = self.rtv.as_ref() else {
            return Ok(PresentOutcome::Busy);
        };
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
            renderer
                .context
                .PSSetShaderResources(0, Some(&[None, None]));

            // Pass 2: composite borderless flowing hover light + crisp UI overlay onto the glass.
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
                let overlay_cb = OverlayCb {
                    offset_px: overlay_offset,
                    size_px: [self.overlay_size.0 as f32, self.overlay_size.1 as f32],
                    opacity: params.opacity,
                    corner_radius: params.corner_radius,
                    corner_power: params.corner_power,
                    glow_strength: self.hover_glow.strength,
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
                    .PSSetShaderResources(0, Some(&[Some(srv.clone())]));
                renderer.context.Draw(3, 0);
                renderer.context.PSSetShaderResources(0, Some(&[None]));
            }

            let hr = swap_chain.Present(0, DXGI_PRESENT_DO_NOT_WAIT);
            if hr == DXGI_ERROR_WAS_STILL_DRAWING {
                return Ok(PresentOutcome::Busy);
            }
            hr.ok().context("plate Present")?;
            Ok(PresentOutcome::Presented)
        }
    }
}

/// Sculpted Apple Liquid Glass: lush convex rim refraction, subtle chromatic
/// dispersion, silky diagonal specular catchlights, and rich inner volume glow.
fn apply_menu_material(params: &mut GlassParamsCb, material: &crate::theme::Material, scale: f32) {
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
        let policy = DWMNCRP_DISABLED;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY,
            &policy as *const _ as *const _,
            std::mem::size_of_val(&policy) as u32,
        );
        let border_none = DWMWA_COLOR_NONE;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &border_none as *const _ as *const _,
            std::mem::size_of_val(&border_none) as u32,
        );
        let no_round = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &no_round as *const _ as *const _,
            std::mem::size_of_val(&no_round) as u32,
        );
        Ok(hwnd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_request() -> PlateRequest {
        let rect = PhysRect {
            left: 100,
            top: 200,
            right: 400,
            bottom: 500,
        };
        PlateRequest {
            plate: rect,
            content: rect,
            corner_px: 24.0,
            corner_power: 2.8,
            scale: 1.5,
            material: crate::theme::light(),
            content_hwnd: 0,
        }
    }

    #[test]
    fn plate_logic_transitions_cover_open_close_busy_clear_and_reopen() {
        let mut logic = PlateLogic::new();
        assert!(!logic.visible());
        assert!(!logic.needs_redraw());

        // Open enters Active and requests redraw.
        logic.start_open(dummy_request());
        assert!(logic.visible());
        assert!(logic.needs_redraw());
        assert!(logic.phase.request().is_some());

        // Close transitions Active -> Closing.
        logic.start_close();
        assert!(logic.phase.is_closing());

        // Busy clear keeps PendingClear so the next tick retries without blocking.
        logic.finish_conceal(true);
        assert!(logic.phase.is_pending_clear());
        assert!(logic.is_fading());
        assert!(logic.needs_redraw());

        // Once clear succeeds, returns cleanly to Concealed.
        logic.finish_pending_clear(false);
        assert!(matches!(logic.phase, PlatePhase::Concealed));
        assert!(!logic.needs_redraw());

        // Re-opening from PendingClear immediately supersedes pending clear.
        logic.finish_conceal(true);
        logic.start_open(dummy_request());
        assert!(matches!(logic.phase, PlatePhase::Active { .. }));
        assert!(logic.visible());
    }

    #[test]
    fn overlay_hlsl_compiles_cleanly() {
        assert!(compile_shader(OVERLAY_HLSL, s!("vs_overlay"), s!("vs_5_0")).is_ok());
        assert!(compile_shader(OVERLAY_HLSL, s!("ps_overlay"), s!("ps_5_0")).is_ok());
    }

    #[test]
    fn hover_glow_anim_glides_and_returns_to_idle() {
        let mut anim = HoverGlowAnim::new();
        assert!(!anim.is_active());

        let card0 = bridge::HoverGlowTarget {
            center: [120.0, 90.0],
            half_size: [110.0, 80.0],
            cursor: [100.0, 85.0],
        };
        anim.step_dt(Some(card0), 0.016);
        assert!(anim.is_active());
        // First activation snaps cleanly onto card0 instead of flying in from (0, 0).
        assert!((anim.center[0] - 120.0).abs() < 1e-3);

        // Moving to card1 smoothly glides instead of teleporting.
        let card1 = bridge::HoverGlowTarget {
            center: [360.0, 90.0],
            half_size: [110.0, 80.0],
            cursor: [340.0, 85.0],
        };
        anim.step_dt(Some(card1), 0.016);
        assert!(anim.center[0] > 120.0 && anim.center[0] < 360.0);

        // Leaving hover decays smoothly back to fully dormant (`is_active == false`).
        for _ in 0..80 {
            anim.step_dt(None, 0.016);
        }
        assert!(!anim.is_active());
        assert_eq!(anim.strength, 0.0);
    }
}

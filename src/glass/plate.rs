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
        Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM},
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
    core::{Interface, PCSTR, s, w},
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
Texture2D<float4> overlay_tex      : register(t0);
Texture2D<float4> prev_overlay_tex : register(t1);
SamplerState linear_clamp          : register(s0);

cbuffer OverlayCB : register(b0) {
    float2 new_offset_px;
    float2 new_size_px;
    float2 old_offset_px;
    float2 old_size_px;
    float2 clip_center_px;
    float2 clip_half_px;
    float  clip_radius_px;
    float  clip_power;
    float  new_opacity;
    float  old_opacity;
    float  new_blur_px;
    float  old_blur_px;
    float  glow_strength;
    float  glow_opacity;
    float4 glow_box;          // xy = center (content-local px), zw = half-size (px)
    float4 glow_cursor_time;  // xy = cursor (content-local px), z = time_sec, w = theme_mode (-1 dark, 0 clear, +1 frost)
    float4 refract_zoom;      // x = new_scale, y = old_scale, z = refract_px, w = refract_bevel_px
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

float4 sample_tex_guarded(Texture2D<float4> tex, float2 q, float2 sz) {
    float edge_x = smoothstep(-0.5, 0.5, q.x) * smoothstep(-0.5, 0.5, sz.x - q.x);
    float edge_y = smoothstep(-0.5, 0.5, q.y) * smoothstep(-0.5, 0.5, sz.y - q.y);
    float m = edge_x * edge_y;
    if (m <= 0.001) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }
    float2 uv = clamp(q, float2(0.5, 0.5), max(sz - float2(0.5, 0.5), float2(0.5, 0.5))) / max(sz, float2(1.0, 1.0));
    return tex.SampleLevel(linear_clamp, uv, 0) * m;
}

float4 sample_overlay_layer(Texture2D<float4> tex, float2 local, float2 sz, float blur_px) {
    if (sz.x < 1.0 || sz.y < 1.0) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }
    if (blur_px <= 0.25) {
        int2 li = int2(floor(local));
        if (li.x < 0 || li.y < 0 || li.x >= int(sz.x) || li.y >= int(sz.y)) {
            return float4(0.0, 0.0, 0.0, 0.0);
        }
        return tex.Load(int3(li, 0));
    }
    float pad = blur_px * 1.4 + 1.0;
    if (local.x < -pad || local.y < -pad || local.x > sz.x + pad || local.y > sz.y + pad) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }
    float r1 = blur_px * 0.55;
    float r2 = blur_px * 0.72;
    float4 acc = sample_tex_guarded(tex, local, sz) * 0.24;
    acc += sample_tex_guarded(tex, local + float2( r1, 0.0), sz) * 0.11;
    acc += sample_tex_guarded(tex, local + float2(-r1, 0.0), sz) * 0.11;
    acc += sample_tex_guarded(tex, local + float2(0.0,  r1), sz) * 0.11;
    acc += sample_tex_guarded(tex, local + float2(0.0, -r1), sz) * 0.11;
    acc += sample_tex_guarded(tex, local + float2( r2,  r2), sz) * 0.08;
    acc += sample_tex_guarded(tex, local + float2(-r2,  r2), sz) * 0.08;
    acc += sample_tex_guarded(tex, local + float2( r2, -r2), sz) * 0.08;
    acc += sample_tex_guarded(tex, local + float2(-r2, -r2), sz) * 0.08;
    return acc;
}

float4 sample_overlay_refracted(
    Texture2D<float4> tex,
    float2 local,
    float2 sz,
    float blur_px,
    float2 ca_shift,
    float scale_factor
) {
    // At rest (`blur_px <= 0.25 && scale_factor ~ 1.0 && ca_shift ~ 0`) preserve exact 1:1 texel Load().
    bool is_crisp_rest = (blur_px <= 0.25) && (abs(scale_factor - 1.0) < 1e-3) && (dot(ca_shift, ca_shift) < 0.04);
    if (is_crisp_rest) {
        return sample_overlay_layer(tex, local, sz, 0.0);
    }
    float4 c_g = (blur_px <= 0.25)
        ? sample_tex_guarded(tex, local, sz)
        : sample_overlay_layer(tex, local, sz, blur_px);
    if (dot(ca_shift, ca_shift) < 0.04) {
        return c_g;
    }
    // Single-tap bilinear chromatic edge dispersion (avoids 3x9 FXC O3 unroll explosion while
    // preserving the subtle prismatic rim shimmer on refracted menu glyphs/icons).
    float r_ch = lerp(c_g.r, sample_tex_guarded(tex, local + ca_shift, sz).r, 0.65);
    float b_ch = lerp(c_g.b, sample_tex_guarded(tex, local - ca_shift, sz).b, 0.65);
    return float4(r_ch, c_g.g, b_ch, c_g.a);
}

float4 ps_overlay(VSOut inp) : SV_Target {
    float2 p = inp.pos.xy;
    float2 half_clip = max(clip_half_px, float2(1.0, 1.0));
    float r = min(clip_radius_px, min(half_clip.x, half_clip.y));
    float d_outer = sd_squircle_box(p - clip_center_px, half_clip, r, clip_power);
    float outer_mask = saturate(0.5 - d_outer);
    if (outer_mask <= 0.001) {
        discard;
    }

    // Apple iOS 26 / macOS Liquid Glass in-glass optical content refraction during open/morph/close:
    // While the glass droplet inflates or morphs, menu items bend and magnify subtly along the curved
    // rim with delicate prismatic dispersion, then relax cleanly to 0.00px distortion once settled.
    float2 refracted_p = p;
    float2 ca_shift = float2(0.0, 0.0);
    float refract_px = refract_zoom.z;
    if (refract_px > 0.05) {
        float depth = max(-d_outer, 0.0);
        float bevel_w = max(refract_zoom.w, 1.0);
        if (depth < bevel_w) {
            float t = saturate(depth / bevel_w);
            float bend = pow(1.0 - t, 1.75) * (1.0 - 0.12 * t);
            const float eps = 0.75;
            float2 rel_c = p - clip_center_px;
            float gx = sd_squircle_raw(rel_c + float2(eps, 0.0), half_clip, r, clip_power)
                     - sd_squircle_raw(rel_c - float2(eps, 0.0), half_clip, r, clip_power);
            float gy = sd_squircle_raw(rel_c + float2(0.0, eps), half_clip, r, clip_power)
                     - sd_squircle_raw(rel_c - float2(0.0, eps), half_clip, r, clip_power);
            float gl = sqrt(gx * gx + gy * gy);
            float2 inward = (gl > 1e-4) ? (-float2(gx, gy) / gl) : float2(0.0, 0.0);
            float2 disp = inward * (bend * refract_px);
            refracted_p = p + disp;
            ca_shift = disp * 0.14;
        }
    }

    float4 glow_premul = float4(0.0, 0.0, 0.0, 0.0);
    if (glow_strength > 0.001 && glow_opacity > 0.001) {
        float2 local = p - new_offset_px;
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

            // Primary autonomous flowing light ribbon: wide sweep (+/-0.62) & plush cross-section
            // so the silk band clearly emerges around the opaque center thumbnail.
            float spine1 = sin(q.x * 1.85 - t * 1.05 + bend.x * 1.40) * 0.60
                         + sin(q.x * 3.10 + t * 0.68) * 0.16
                         + bend.y;
            float d1 = q.y - spine1;
            float band1 = exp(-(d1 * d1) / (0.56 * 0.56));
            float silk1 = 0.84 + 0.16 * sin(q.x * 2.80 - t * 1.35 + q.y * 1.60);

            // Companion half-cycle wave so one crest glides across the top/sides while the
            // other rolls beneath the bottom margin -- continuous flow with no dead gaps.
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

            float ga = ribbon * card_env * peak_alpha * saturate(glow_strength) * saturate(glow_opacity);
            glow_premul = float4(glow_rgb * ga, ga);
        }
    }

    float4 old_c = float4(0.0, 0.0, 0.0, 0.0);
    if (old_opacity > 0.001) {
        float old_scale = max(refract_zoom.y, 0.25);
        float2 old_pivot = old_offset_px + old_size_px * float2(0.5, 0.55);
        float2 old_local = (refracted_p - old_pivot) / old_scale + old_size_px * float2(0.5, 0.55);
        old_c = sample_overlay_refracted(
            prev_overlay_tex,
            old_local,
            old_size_px,
            old_blur_px,
            ca_shift / old_scale,
            old_scale
        ) * saturate(old_opacity);
    }

    float4 new_c = float4(0.0, 0.0, 0.0, 0.0);
    if (new_opacity > 0.001) {
        float new_scale = max(refract_zoom.x, 0.25);
        float2 new_pivot = new_offset_px + new_size_px * float2(0.5, 0.62);
        float2 new_local = (refracted_p - new_pivot) / new_scale + new_size_px * float2(0.5, 0.62);
        new_c = sample_overlay_refracted(
            overlay_tex,
            new_local,
            new_size_px,
            new_blur_px,
            ca_shift / new_scale,
            new_scale
        ) * saturate(new_opacity);
    }

    float4 ui_premul = (new_c + old_c * (1.0 - new_c.a)) * outer_mask;
    return ui_premul + glow_premul * (1.0 - ui_premul.a);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct OverlayCb {
    new_offset_px: [f32; 2],
    new_size_px: [f32; 2],
    old_offset_px: [f32; 2],
    old_size_px: [f32; 2],
    clip_center_px: [f32; 2],
    clip_half_px: [f32; 2],
    clip_radius_px: f32,
    clip_power: f32,
    new_opacity: f32,
    old_opacity: f32,
    new_blur_px: f32,
    old_blur_px: f32,
    glow_strength: f32,
    glow_opacity: f32,
    glow_box: [f32; 4],
    glow_cursor_time: [f32; 4],
    refract_zoom: [f32; 4],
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

/// Apple iOS 26 / macOS Tahoe Liquid Glass menu spring & optical lens constants.
/// Tuned to the silky-yet-crisp sweet spot (~230ms open/morph, ~170ms close) so per-frame
/// motion stays fluid without a lingering tail.
const LIQUID_OPEN_DURATION_SEC: f32 = 0.23;
const LIQUID_OPEN_BOUNCE: f32 = 0.13;
const LIQUID_CLOSE_DURATION_SEC: f32 = 0.17;
const LIQUID_CLOSE_BOUNCE: f32 = 0.04;
const LIQUID_LEAD_EXP: f32 = 1.60;
const LIQUID_FOLLOW_EXP: f32 = 1.40;
/// Keeps the expanding/closing menu genuinely droplet-round before relaxing into card corners.
const LIQUID_OPEN_ROUND_RATIO: f32 = 0.48;
const LIQUID_MORPH_ROUND_BUMP_LOGICAL: f32 = 12.0;
const LIQUID_CONTENT_BLUR_LOGICAL: f32 = 6.2;
const LIQUID_OLD_BLUR_LOGICAL: f32 = 4.6;
/// Peak optical rim refraction of menu content inside the inflating/morphing liquid glass droplet.
const LIQUID_REFRACT_LOGICAL: f32 = 22.0;
/// Maximum horizontal center distance (logical px) for in-place liquid morphing.
/// Beyond this threshold, a menu opens freshly from its own taskbar anchor instead of crossing the screen.
const LIQUID_MORPH_MAX_DIST_LOGICAL: f32 = 420.0;

#[inline]
fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
fn smoothstep_f32(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0).max(1e-4)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn union_rect(a: PhysRect, b: PhysRect) -> PhysRect {
    PhysRect {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}

#[derive(Clone, Copy, Debug)]
struct LiquidBox {
    cx: f32,
    cy: f32,
    hx: f32,
    hy: f32,
    r: f32,
}

impl LiquidBox {
    fn from_content(rect: PhysRect, corner_px: f32) -> Self {
        let hx = (rect.width().max(1) as f32) * 0.5;
        let hy = (rect.height().max(1) as f32) * 0.5;
        Self {
            cx: rect.left as f32 + hx,
            cy: rect.top as f32 + hy,
            hx,
            hy,
            r: corner_px.min(hx).min(hy).max(1.0),
        }
    }

    /// Compact pill droplet emerging from the taskbar button top edge, kept safely inside `plate`.
    fn anchor_seed(anchor: Option<PhysRect>, target: Self, plate: PhysRect, scale: f32) -> Self {
        let scale = scale.max(1.0);
        let hy = (14.0 * scale).min(target.hy * 0.45).max(4.0);
        let hx = match anchor {
            Some(btn) if btn.width() > 2 => {
                (btn.width() as f32 * 0.42).clamp(24.0 * scale, (target.hx * 0.68).max(24.0 * scale))
            }
            _ => (target.hx * 0.52).clamp(26.0 * scale, 64.0 * scale),
        }
        .min(target.hx);

        let desired_cx = match anchor {
            Some(btn) => (btn.left + btn.right) as f32 * 0.5,
            None => target.cx,
        };
        let min_cx = target.cx - (target.hx - hx).max(0.0);
        let max_cx = target.cx + (target.hx - hx).max(0.0);
        let cx = desired_cx.clamp(min_cx, max_cx);

        let max_cy = (plate.bottom as f32 - hy - 6.0 * scale).max(target.cy);
        let desired_cy = target.cy + target.hy + 6.0 * scale;
        let cy = desired_cy.min(max_cy);
        Self {
            cx,
            cy,
            hx,
            hy,
            r: hx.min(hy),
        }
    }

    fn bounds_with_pad(self, pad: i32) -> PhysRect {
        PhysRect {
            left: (self.cx - self.hx).floor() as i32 - pad,
            top: (self.cy - self.hy).floor() as i32 - pad,
            right: (self.cx + self.hx).ceil() as i32 + pad,
            bottom: (self.cy + self.hy).ceil() as i32 + pad,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Spring1D {
    x: f32,
    v: f32,
}

impl Spring1D {
    fn settled(x: f32) -> Self {
        Self { x, v: 0.0 }
    }

    /// 4-substep semi-implicit Euler matching SwiftUI / Glass HQ `stepSpring`.
    fn step_dt(&mut self, target: f32, duration_sec: f32, bounce: f32, dt: f32) -> bool {
        let dt = dt.clamp(0.0, 0.05);
        if dt <= 0.0 {
            return !self.is_settled(target);
        }
        let omega = std::f32::consts::TAU / duration_sec.max(0.08);
        let zeta = 1.0 - bounce.clamp(0.0, 0.90);
        let h = dt * 0.25;
        for _ in 0..4 {
            let acc = -omega * omega * (self.x - target) - 2.0 * zeta * omega * self.v;
            self.v += acc * h;
            self.x += self.v * h;
        }
        if self.is_settled(target) {
            self.x = target;
            self.v = 0.0;
            false
        } else {
            true
        }
    }

    fn is_settled(self, target: f32) -> bool {
        (self.x - target).abs() < 0.0008 && self.v.abs() < 0.006
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MotionMode {
    FadeOnly,
    LiquidOpen,
    LiquidMorph,
    LiquidClose,
}

#[derive(Clone, Copy, Debug)]
struct MotionFrame {
    cur_box: LiquidBox,
    plate_opacity: f32,
    new_opacity: f32,
    new_blur_px: f32,
    new_scale: f32,
    new_offset_px: [f32; 2],
    old_opacity: f32,
    old_blur_px: f32,
    old_scale: f32,
    old_offset_px: [f32; 2],
    refract_px: f32,
    motion_energy: f32,
}

fn eval_liquid_box(
    from: LiquidBox,
    to: LiquidBox,
    p: f32,
    along_y: bool,
    is_morph: bool,
    scale: f32,
) -> LiquidBox {
    let ease_axis = |leads: bool| -> f32 {
        if p >= 1.0 {
            p
        } else {
            let cp = p.max(0.0);
            if leads {
                1.0 - (1.0 - cp).powf(LIQUID_LEAD_EXP)
            } else {
                cp.powf(LIQUID_FOLLOW_EXP)
            }
        }
    };
    let px = ease_axis(!along_y);
    let py = ease_axis(along_y);

    let hx = lerp_f32(from.hx, to.hx, px).max(2.0);
    let hy = lerp_f32(from.hy, to.hy, py).max(2.0);
    let cx = lerp_f32(from.cx, to.cx, px);
    let cy = lerp_f32(from.cy, to.cy, py);

    let half = hx.min(hy);
    let far = p.clamp(0.0, 1.0);
    let own = lerp_f32(from.r.min(from.hx).min(from.hy), to.r.min(half), far);
    let r = if is_morph {
        let bump = LIQUID_MORPH_ROUND_BUMP_LOGICAL * scale.max(1.0);
        let mid_plump = (far * std::f32::consts::PI).sin() * 0.85;
        lerp_f32(own, (own + bump).min(half), mid_plump).min(half)
    } else {
        let liquid_round = (2.0 * LIQUID_OPEN_ROUND_RATIO * half).max(own).min(half);
        let round_mix = 1.0 - smoothstep_f32(0.35, 0.82, far);
        lerp_f32(own, liquid_round, round_mix).min(half)
    };

    LiquidBox { cx, cy, hx, hy, r: r.max(1.0) }
}

struct LiquidMotion {
    mode: MotionMode,
    from_box: LiquidBox,
    to_box: LiquidBox,
    cur_box: LiquidBox,
    prev_content_box: Option<LiquidBox>,
    canvas_plate: PhysRect,
    along_y: bool,
    move_dir: [f32; 2],
    spring: Spring1D,
    moving: bool,
    last_tick: std::time::Instant,
}

impl LiquidMotion {
    fn idle() -> Self {
        let zero_box = LiquidBox {
            cx: 0.0,
            cy: 0.0,
            hx: 1.0,
            hy: 1.0,
            r: 1.0,
        };
        Self {
            mode: MotionMode::FadeOnly,
            from_box: zero_box,
            to_box: zero_box,
            cur_box: zero_box,
            prev_content_box: None,
            canvas_plate: PhysRect {
                left: 0,
                top: 0,
                right: 1,
                bottom: 1,
            },
            along_y: true,
            move_dir: [0.0, -1.0],
            spring: Spring1D::settled(1.0),
            moving: false,
            last_tick: std::time::Instant::now(),
        }
    }

    fn is_liquid(&self) -> bool {
        self.mode != MotionMode::FadeOnly
    }

    fn is_moving(&self) -> bool {
        self.is_liquid() && self.moving
    }

    fn start_fade_only(&mut self, request: &PlateRequest) -> PhysRect {
        let target = LiquidBox::from_content(request.content, request.corner_px);
        self.mode = MotionMode::FadeOnly;
        self.from_box = target;
        self.to_box = target;
        self.cur_box = target;
        self.prev_content_box = None;
        self.canvas_plate = request.plate;
        self.spring = Spring1D::settled(1.0);
        self.moving = false;
        self.last_tick = std::time::Instant::now();
        self.canvas_plate
    }

    fn start_open_fresh(&mut self, request: &PlateRequest) -> PhysRect {
        let target = LiquidBox::from_content(request.content, request.corner_px);
        let seed = LiquidBox::anchor_seed(request.anchor, target, request.plate, request.scale);
        self.mode = MotionMode::LiquidOpen;
        self.from_box = seed;
        self.to_box = target;
        self.cur_box = seed;
        self.prev_content_box = None;
        self.canvas_plate = request.plate;
        self.along_y = true;
        self.move_dir = [0.0, -1.0];
        self.spring = Spring1D { x: 0.0, v: 0.0 };
        self.moving = true;
        // Advance one 8ms half-frame immediately so frame 0 renders the emerging liquid
        // droplet on the very first VSync instead of spending a full VSync at opacity 0.
        self.step_dt(request.scale, 0.008);
        self.last_tick = std::time::Instant::now();
        self.canvas_plate
    }

    fn start_morph(
        &mut self,
        prev_live_box: LiquidBox,
        prev_content_box: LiquidBox,
        prev_plate: PhysRect,
        request: &PlateRequest,
    ) -> PhysRect {
        let target = LiquidBox::from_content(request.content, request.corner_px);
        let dx = target.cx - prev_live_box.cx;
        let dy = target.cy - prev_live_box.cy;
        let dw = (target.hx - prev_live_box.hx).abs();
        let dh = (target.hy - prev_live_box.hy).abs();
        let scale = request.scale.max(1.0);
        let pad = crate::theme::plate_outset_px(request.material, scale);
        let live_plate = prev_live_box.bounds_with_pad(pad);
        let canvas = union_rect(union_rect(prev_plate, live_plate), request.plate);

        let carry_v = if self.moving {
            (self.spring.v.abs() * 0.22).min(1.6)
        } else {
            0.0
        };

        self.mode = MotionMode::LiquidMorph;
        self.from_box = prev_live_box;
        self.to_box = target;
        self.cur_box = prev_live_box;
        self.prev_content_box = Some(prev_content_box);
        self.canvas_plate = canvas;
        self.along_y = (dy.abs() + dh) >= (dx.abs() + dw);
        self.move_dir = [
            (dx / (90.0 * scale)).clamp(-1.0, 1.0),
            (dy / (70.0 * scale)).clamp(-1.0, 1.0),
        ];
        self.spring = Spring1D { x: 0.0, v: carry_v };
        self.moving = true;
        self.last_tick = std::time::Instant::now();
        self.canvas_plate
    }

    fn start_close(&mut self, request: &PlateRequest) {
        let target = LiquidBox::from_content(request.content, request.corner_px);
        let seed = LiquidBox::anchor_seed(request.anchor, target, self.canvas_plate, request.scale);
        self.from_box = self.cur_box;
        self.to_box = seed;
        self.prev_content_box = None;
        self.mode = MotionMode::LiquidClose;
        self.along_y = true;
        self.move_dir = [0.0, 1.0];
        self.spring = Spring1D { x: 0.0, v: 0.0 };
        self.moving = true;
        // Advance one 8ms half-frame immediately so frame 0 begins tucking inward on
        // the very first VSync instead of duplicating the resting open state for a frame.
        self.step_dt(request.scale, 0.008);
        self.last_tick = std::time::Instant::now();
    }

    fn step_dt(&mut self, scale: f32, dt: f32) {
        if !self.is_liquid() || !self.moving {
            return;
        }
        let (dur, bounce) = match self.mode {
            MotionMode::LiquidClose => (LIQUID_CLOSE_DURATION_SEC, LIQUID_CLOSE_BOUNCE),
            MotionMode::LiquidOpen | MotionMode::LiquidMorph => {
                (LIQUID_OPEN_DURATION_SEC, LIQUID_OPEN_BOUNCE)
            }
            MotionMode::FadeOnly => return,
        };
        self.moving = self.spring.step_dt(1.0, dur, bounce, dt);
        if self.mode == MotionMode::LiquidClose && self.spring.x >= 0.96 {
            // Once the closing droplet has faded completely (`plate_opacity == 0` at `0.96`),
            // finish immediately so `conceal()` clears on the next tick instead of ticking an
            // invisible ~200ms exponential tail.
            self.spring.x = 1.0;
            self.spring.v = 0.0;
            self.moving = false;
        }
        self.cur_box = eval_liquid_box(
            self.from_box,
            self.to_box,
            self.spring.x,
            self.along_y,
            self.mode == MotionMode::LiquidMorph,
            scale,
        );
    }

    fn step(&mut self, scale: f32) {
        let now = std::time::Instant::now();
        let dt = now.saturating_duration_since(self.last_tick).as_secs_f32();
        self.last_tick = now;
        self.step_dt(scale, dt);
    }

    fn eval_frame(&self, req: &PlateRequest, fade_opacity: f32) -> MotionFrame {
        let scale = req.scale.max(1.0);
        let base_new = [
            (req.content.left - self.canvas_plate.left) as f32,
            (req.content.top - self.canvas_plate.top) as f32,
        ];
        match self.mode {
            MotionMode::FadeOnly => MotionFrame {
                cur_box: LiquidBox::from_content(req.content, req.corner_px),
                plate_opacity: fade_opacity,
                new_opacity: fade_opacity,
                new_blur_px: 0.0,
                new_scale: 1.0,
                new_offset_px: base_new,
                old_opacity: 0.0,
                old_blur_px: 0.0,
                old_scale: 1.0,
                old_offset_px: [0.0, 0.0],
                refract_px: 0.0,
                motion_energy: 0.0,
            },
            MotionMode::LiquidOpen => {
                let pc = self.spring.x.clamp(0.0, 1.0);
                let plate_opacity = smoothstep_f32(0.0, 0.12, pc);
                let energy = if self.moving {
                    1.0 - smoothstep_f32(0.14, 0.88, pc)
                } else {
                    0.0
                };
                let new_a = if self.moving {
                    smoothstep_f32(0.08, 0.74, pc)
                } else {
                    1.0
                };
                let new_blur_px = if self.moving {
                    (1.0 - smoothstep_f32(0.12, 0.84, pc)) * LIQUID_CONTENT_BLUR_LOGICAL * scale
                } else {
                    0.0
                };
                let new_scale = if self.moving {
                    lerp_f32(0.76, 1.0, smoothstep_f32(0.0, 0.88, pc))
                } else {
                    1.0
                };
                let ride_y = if self.moving {
                    (1.0 - new_a) * 9.0 * scale
                } else {
                    0.0
                };
                MotionFrame {
                    cur_box: self.cur_box,
                    plate_opacity,
                    new_opacity: new_a,
                    new_blur_px,
                    new_scale,
                    new_offset_px: [base_new[0], base_new[1] + ride_y],
                    old_opacity: 0.0,
                    old_blur_px: 0.0,
                    old_scale: 1.0,
                    old_offset_px: [0.0, 0.0],
                    refract_px: energy * LIQUID_REFRACT_LOGICAL * scale,
                    motion_energy: energy,
                }
            }
            MotionMode::LiquidMorph => {
                let pc = self.spring.x.clamp(0.0, 1.0);
                let energy = if self.moving {
                    (pc * std::f32::consts::PI)
                        .sin()
                        .max((1.0 - smoothstep_f32(0.20, 0.88, pc)) * 0.85)
                } else {
                    0.0
                };
                let old_a = if self.moving {
                    1.0 - smoothstep_f32(0.0, 0.28, pc)
                } else {
                    0.0
                };
                let old_blur_px = (1.0 - old_a) * LIQUID_OLD_BLUR_LOGICAL * scale;
                let old_scale = lerp_f32(1.0, 0.86, 1.0 - old_a);
                let old_box = self.prev_content_box.unwrap_or(self.from_box);
                let old_offset_px = [
                    old_box.cx - old_box.hx - self.canvas_plate.left as f32
                        + self.move_dir[0] * 8.0 * scale * (1.0 - old_a),
                    old_box.cy - old_box.hy - self.canvas_plate.top as f32
                        + self.move_dir[1] * 5.0 * scale * (1.0 - old_a),
                ];

                let new_a = if self.moving {
                    smoothstep_f32(0.18, 0.80, pc)
                } else {
                    1.0
                };
                let new_blur_px = if self.moving {
                    (1.0 - smoothstep_f32(0.18, 0.85, pc)) * LIQUID_CONTENT_BLUR_LOGICAL * scale
                } else {
                    0.0
                };
                let new_scale = if self.moving {
                    lerp_f32(0.84, 1.0, new_a)
                } else {
                    1.0
                };
                let ride_x = if self.moving {
                    -self.move_dir[0] * 9.0 * scale * (1.0 - new_a)
                } else {
                    0.0
                };
                let ride_y = if self.moving {
                    -self.move_dir[1] * 6.0 * scale * (1.0 - new_a)
                } else {
                    0.0
                };

                MotionFrame {
                    cur_box: self.cur_box,
                    plate_opacity: 1.0,
                    new_opacity: new_a,
                    new_blur_px,
                    new_scale,
                    new_offset_px: [base_new[0] + ride_x, base_new[1] + ride_y],
                    old_opacity: old_a,
                    old_blur_px,
                    old_scale,
                    old_offset_px,
                    refract_px: energy * LIQUID_REFRACT_LOGICAL * 0.90 * scale,
                    motion_energy: energy,
                }
            }
            MotionMode::LiquidClose => {
                let pc = self.spring.x.clamp(0.0, 1.0);
                let energy = if self.moving {
                    smoothstep_f32(0.0, 0.42, pc)
                } else {
                    0.0
                };
                let plate_opacity = if self.moving {
                    1.0 - smoothstep_f32(0.20, 0.96, pc)
                } else {
                    0.0
                };
                let out_a = if self.moving {
                    1.0 - smoothstep_f32(0.0, 0.36, pc)
                } else {
                    0.0
                };
                let blur_px = (1.0 - out_a) * LIQUID_OLD_BLUR_LOGICAL * scale;
                let new_scale = lerp_f32(1.0, 0.78, smoothstep_f32(0.0, 0.65, pc));
                let ride_y = (1.0 - out_a) * 9.0 * scale;
                MotionFrame {
                    cur_box: self.cur_box,
                    plate_opacity,
                    new_opacity: out_a,
                    new_blur_px: blur_px,
                    new_scale,
                    new_offset_px: [base_new[0], base_new[1] + ride_y],
                    old_opacity: 0.0,
                    old_blur_px: 0.0,
                    old_scale: 1.0,
                    old_offset_px: [0.0, 0.0],
                    refract_px: energy * LIQUID_REFRACT_LOGICAL * 0.85 * scale,
                    motion_energy: energy,
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct OpenPlan {
    canvas_plate: PhysRect,
    keep_prev_overlay: bool,
}

/// Pure, D3D-free state machine controlling open/close/morph/fade/clear transitions.
struct PlateLogic {
    phase: PlatePhase,
    seen_generation: u64,
    seen_overlay_rev: u64,
    overlay_dirty: bool,
    clock: FadeClock,
    motion: LiquidMotion,
}

impl PlateLogic {
    fn new() -> Self {
        Self {
            phase: PlatePhase::Concealed,
            seen_generation: 0,
            seen_overlay_rev: 0,
            overlay_dirty: false,
            clock: FadeClock::idle(),
            motion: LiquidMotion::idle(),
        }
    }

    fn current_opacity(&self) -> f32 {
        let Some(req) = self.phase.request() else {
            return 0.0;
        };
        if self.motion.is_liquid() {
            self.motion.eval_frame(&req, self.clock.value()).plate_opacity
        } else {
            self.clock.value()
        }
    }

    fn step_motion(&mut self) {
        if let Some(req) = self.phase.request() {
            self.motion.step(req.scale);
        }
    }

    #[cfg(test)]
    fn step_motion_dt(&mut self, dt: f32) {
        if let Some(req) = self.phase.request() {
            self.motion.step_dt(req.scale, dt);
        }
    }

    fn is_fading(&self) -> bool {
        self.motion.is_moving() || self.clock.running() || self.phase.is_pending_clear()
    }

    fn visible(&self) -> bool {
        let Some(req) = self.phase.request() else {
            return false;
        };
        if self.motion.is_liquid() {
            self.motion.is_moving()
                || (!self.phase.is_closing()
                    && self.motion.eval_frame(&req, 1.0).plate_opacity > 0.01)
        } else {
            self.clock.value() > 0.01 || self.clock.target() > 0.0
        }
    }

    fn needs_redraw(&self) -> bool {
        if self.phase.is_pending_clear() {
            return true;
        }
        let Some(last) = self.phase.last_drawn_opacity() else {
            return false;
        };
        if !self.visible() {
            return false;
        }
        if self.overlay_dirty || self.motion.is_moving() {
            return true;
        }
        (self.current_opacity() - last).abs() > 0.001
    }

    fn start_open(&mut self, request: PlateRequest) -> OpenPlan {
        let prev_req = self.phase.request();
        let prev_opacity = self.current_opacity();
        let prev_live_box = prev_req.map(|prev| {
            if self.motion.is_liquid() {
                self.motion.cur_box
            } else {
                LiquidBox::from_content(prev.content, prev.corner_px)
            }
        });
        let prev_plate = if self.motion.is_liquid() {
            self.motion.canvas_plate
        } else {
            prev_req.map_or(request.plate, |prev| prev.plate)
        };

        let switched_popup = prev_req.is_some_and(|prev| prev.content_hwnd != request.content_hwnd);

        self.phase = PlatePhase::Active {
            request,
            last_drawn_opacity: -1.0,
        };
        self.overlay_dirty = true;

        match request.kind {
            bridge::PopupKind::Preview => {
                // Keep hover preview on its existing fast fade/slide path in this iteration.
                let canvas_plate = self.motion.start_fade_only(&request);
                if switched_popup {
                    self.clock = FadeClock::idle();
                }
                self.clock.retarget(1.0, DEFAULT_FADE);
                OpenPlan {
                    canvas_plate,
                    keep_prev_overlay: false,
                }
            }
            bridge::PopupKind::Menu => {
                self.clock = FadeClock::idle();
                self.clock.retarget(1.0, std::time::Duration::ZERO);
                let target_box = LiquidBox::from_content(request.content, request.corner_px);
                let max_dist_px = LIQUID_MORPH_MAX_DIST_LOGICAL * request.scale.max(1.0);
                let can_morph = prev_req.is_some()
                    && prev_opacity > 0.15
                    && prev_live_box.is_some_and(|pb| (target_box.cx - pb.cx).abs() <= max_dist_px);

                if can_morph {
                    let prev_req = prev_req.unwrap();
                    let prev_box = prev_live_box.unwrap();
                    let prev_content_box =
                        LiquidBox::from_content(prev_req.content, prev_req.corner_px);
                    let canvas_plate =
                        self.motion
                            .start_morph(prev_box, prev_content_box, prev_plate, &request);
                    OpenPlan {
                        canvas_plate,
                        keep_prev_overlay: true,
                    }
                } else {
                    let canvas_plate = self.motion.start_open_fresh(&request);
                    OpenPlan {
                        canvas_plate,
                        keep_prev_overlay: false,
                    }
                }
            }
        }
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
            if request.kind == bridge::PopupKind::Menu && self.motion.is_liquid() {
                self.motion.start_close(&request);
            } else {
                self.clock.retarget(0.0, DEFAULT_FADE);
            }
        }
    }

    fn fail_open(&mut self) {
        self.phase = PlatePhase::Concealed;
        self.overlay_dirty = false;
        self.clock.retarget(0.0, std::time::Duration::ZERO);
        self.motion = LiquidMotion::idle();
    }

    fn should_conceal(&self) -> bool {
        if !self.phase.is_closing() {
            return false;
        }
        if self.motion.is_liquid() {
            !self.motion.is_moving()
        } else {
            self.clock.target() <= 0.0 && !self.clock.running()
        }
    }

    fn finish_conceal(&mut self, clear_busy: bool) {
        self.clock.retarget(0.0, std::time::Duration::ZERO);
        self.motion = LiquidMotion::idle();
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

/// Lightweight per-transition frame pacing telemetry emitted ONLY when
/// `RUST_LOG=ShanGui::menu_perf=info` (or `debug`) is enabled.
struct AnimTelemetry {
    active_mode: Option<MotionMode>,
    started_at: std::time::Instant,
    last_present: Option<std::time::Instant>,
    frames: u32,
    intervals: u32,
    busy_drops: u32,
    min_dt_ms: f32,
    max_dt_ms: f32,
    sum_dt_ms: f32,
}

impl AnimTelemetry {
    fn new() -> Self {
        Self {
            active_mode: None,
            started_at: std::time::Instant::now(),
            last_present: None,
            frames: 0,
            intervals: 0,
            busy_drops: 0,
            min_dt_ms: f32::MAX,
            max_dt_ms: 0.0,
            sum_dt_ms: 0.0,
        }
    }

    fn start(&mut self, mode: MotionMode) {
        self.finish();
        if mode == MotionMode::FadeOnly {
            return;
        }
        self.active_mode = Some(mode);
        self.started_at = std::time::Instant::now();
        self.last_present = None;
        self.frames = 0;
        self.intervals = 0;
        self.busy_drops = 0;
        self.min_dt_ms = f32::MAX;
        self.max_dt_ms = 0.0;
        self.sum_dt_ms = 0.0;
    }

    fn record_present(&mut self) {
        if self.active_mode.is_none() {
            return;
        }
        let now = std::time::Instant::now();
        if let Some(prev) = self.last_present {
            let dt_ms = now.saturating_duration_since(prev).as_secs_f32() * 1000.0;
            self.min_dt_ms = self.min_dt_ms.min(dt_ms);
            self.max_dt_ms = self.max_dt_ms.max(dt_ms);
            self.sum_dt_ms += dt_ms;
            self.intervals += 1;
        }
        self.last_present = Some(now);
        self.frames += 1;
    }

    fn record_busy(&mut self) {
        if self.active_mode.is_some() {
            self.busy_drops += 1;
        }
    }

    fn finish(&mut self) {
        let Some(mode) = self.active_mode.take() else {
            return;
        };
        if self.frames == 0 || !log::log_enabled!(target: "ShanGui::menu_perf", log::Level::Info) {
            return;
        }
        let total_ms = self.started_at.elapsed().as_secs_f32() * 1000.0;
        let (min_ms, avg_ms, max_ms, avg_fps) = if self.intervals > 0 {
            let avg = self.sum_dt_ms / self.intervals as f32;
            let fps = if avg > 0.01 { 1000.0 / avg } else { 0.0 };
            (self.min_dt_ms, avg, self.max_dt_ms, fps)
        } else {
            (0.0, 0.0, 0.0, 0.0)
        };
        log::info!(
            target: "ShanGui::menu_perf",
            "[menu_perf] mode={mode:?} frames={} total={total_ms:.0}ms fps={avg_fps:.1} dt_ms(min={min_ms:.1} avg={avg_ms:.1} max={max_ms:.1}) busy_drops={}",
            self.frames,
            self.busy_drops
        );
    }
}

pub struct GlassPlate {
    logic: PlateLogic,
    hover_glow: HoverGlowAnim,
    telemetry: AnimTelemetry,
    hwnd: Option<HWND>,
    swap_chain: Option<IDXGISwapChain1>,
    waitable_obj: HANDLE,
    rtv: Option<ID3D11RenderTargetView>,
    cb: Option<ID3D11Buffer>,
    _comp_target: Option<IDCompositionTarget>,
    _comp_visual: Option<IDCompositionVisual>,
    needs_comp_commit: bool,
    pending_window_rect: Option<(PhysRect, isize)>,
    current_window_rect: Option<PhysRect>,
    size: (u32, u32),
    overlay_pipeline: Option<OverlayPipeline>,
    overlay_tex: Option<ID3D11Texture2D>,
    overlay_srv: Option<ID3D11ShaderResourceView>,
    overlay_size: (u32, u32),
    prev_overlay_tex: Option<ID3D11Texture2D>,
    prev_overlay_srv: Option<ID3D11ShaderResourceView>,
    prev_overlay_size: (u32, u32),
    logged_present_gen: u64,
    logged_no_src_gen: u64,
    presents_in_gen: u32,
    blur: Option<DualKawaseBlur>,
    blur_dirty: bool,
    last_blur_radius: f32,
}

impl Drop for GlassPlate {
    fn drop(&mut self) {
        self.close_waitable();
    }
}

impl GlassPlate {
    pub fn new() -> Self {
        Self {
            logic: PlateLogic::new(),
            hover_glow: HoverGlowAnim::new(),
            telemetry: AnimTelemetry::new(),
            hwnd: None,
            swap_chain: None,
            waitable_obj: HANDLE::default(),
            rtv: None,
            cb: None,
            _comp_target: None,
            _comp_visual: None,
            needs_comp_commit: false,
            pending_window_rect: None,
            current_window_rect: None,
            size: (0, 0),
            overlay_pipeline: None,
            overlay_tex: None,
            overlay_srv: None,
            overlay_size: (0, 0),
            prev_overlay_tex: None,
            prev_overlay_srv: None,
            prev_overlay_size: (0, 0),
            logged_present_gen: 0,
            logged_no_src_gen: 0,
            presents_in_gen: 0,
            blur: None,
            blur_dirty: true,
            last_blur_radius: -1.0,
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

    fn clear_prev_overlay(&mut self) {
        self.prev_overlay_tex = None;
        self.prev_overlay_srv = None;
        self.prev_overlay_size = (0, 0);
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
        self.rebuild_swapchain(renderer, hwnd, 16, 16, true)?;
        self.size = (16, 16);
        // Pre-compile both the menu overlay shader and blur shader at startup so the
        // very first right-click never blocks on FXC `D3DCompile`.
        if self.overlay_pipeline.is_none() {
            match OverlayPipeline::new(&renderer.device) {
                Ok(pipe) => self.overlay_pipeline = Some(pipe),
                Err(err) => log::warn!("precreate menu overlay pipeline failed: {err:#}"),
            }
        }
        if self.blur.is_none() {
            match DualKawaseBlur::new(
                renderer.device.clone(),
                renderer.context.clone(),
                16,
                16,
                DXGI_FORMAT_B8G8R8A8_UNORM,
            ) {
                Ok(blur) => self.blur = Some(blur),
                Err(err) => log::warn!("precreate menu blur pipeline failed: {err:#}"),
            }
        }
        unsafe {
            let _ = DwmFlush();
        }
        crate::win32::register_bar_hwnd(hwnd.0 as isize);
        Ok(())
    }

    pub fn is_fading(&self) -> bool {
        self.logic.is_fading() || (self.logic.visible() && self.hover_glow.is_active())
    }

    pub fn is_closing(&self) -> bool {
        self.logic.phase.is_closing()
    }

    pub fn visible(&self) -> bool {
        self.logic.visible()
    }

    pub fn needs_redraw(&self) -> bool {
        self.logic.needs_redraw() || (self.logic.visible() && self.hover_glow.is_active())
    }

    /// Apply a new open/close from the menu thread; active spring motion steps right
    /// inside `draw()` (after any bar VSync wait) so frames never render stale `dt`.
    pub fn begin_frame(&mut self, renderer: &D3DGlassRenderer, capture: &mut DesktopCapture) {
        let snap = bridge::snapshot();
        if snap.generation != self.logic.seen_generation
            || snap.closing
            || self.logic.phase.is_closing()
        {
            // Advance live motion before state transitions so interruptions or closes
            // capture the exact current liquid box and reach `should_conceal()` promptly.
            self.logic.step_motion();
        }
        if snap.generation != self.logic.seen_generation {
            self.logic.seen_generation = snap.generation;
            self.hover_glow.reset();
            if snap.closing {
                self.logic.start_close();
                if self.logic.motion.mode == MotionMode::LiquidClose {
                    self.telemetry.start(MotionMode::LiquidClose);
                }
            } else if let Some(request) = snap.show {
                let was_new = self.hwnd.is_none();
                let plan = self.logic.start_open(request);
                self.telemetry.start(self.logic.motion.mode);
                if plan.keep_prev_overlay {
                    // Move (never alias) the prior overlay texture so uploading the new menu
                    // bitmap cannot overwrite the fading-out previous menu even when sizes match.
                    self.prev_overlay_tex = self.overlay_tex.take();
                    self.prev_overlay_srv = self.overlay_srv.take();
                    self.prev_overlay_size = self.overlay_size;
                    self.overlay_size = (0, 0);
                } else {
                    self.clear_prev_overlay();
                }

                if let Err(err) = self.ensure(renderer, plan.canvas_plate, request.content_hwnd) {
                    diag::trace("plate", || {
                        format!("gen={} ensure failed: {err:#}", snap.generation)
                    });
                    log::warn!("glass menu plate failed: {err:#}");
                    self.logic.fail_open();
                    self.telemetry.finish();
                    self.clear_prev_overlay();
                    capture.set_plate_region(None);
                } else {
                    if was_new {
                        if let Some(hwnd) = self.hwnd {
                            crate::win32::register_bar_hwnd(hwnd.0 as isize);
                        }
                        capture.refresh_popup_exclusion();
                    }
                    capture.set_plate_region(Some(plan.canvas_plate));
                    self.blur_dirty = true;
                    self.presents_in_gen = 0;
                    diag::trace("plate", || {
                        format!(
                            "open gen={} mode={:?} canvas=({},{},{},{}) has_src={}",
                            snap.generation,
                            self.logic.motion.mode,
                            plan.canvas_plate.left,
                            plan.canvas_plate.top,
                            plan.canvas_plate.right,
                            plan.canvas_plate.bottom,
                            capture.plate_sources().is_some()
                        )
                    });
                }
            }
        } else if snap.closing {
            let was_closing = self.logic.phase.is_closing();
            self.logic.start_close();
            if !was_closing && self.logic.motion.mode == MotionMode::LiquidClose {
                self.telemetry.start(MotionMode::LiquidClose);
            }
        }

        // Release the temporary previous-menu texture as soon as a morph settles.
        if !self.logic.motion.is_moving() {
            self.telemetry.finish();
            if self.prev_overlay_tex.is_some() {
                self.clear_prev_overlay();
            }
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

        bridge::set_opacity(self.logic.current_opacity());
        if self.logic.should_conceal() {
            self.conceal(renderer, capture);
        } else if self.logic.phase.is_pending_clear() {
            let busy = self.clear_nonblocking(renderer, 32) == PresentOutcome::Busy;
            self.logic.finish_pending_clear(busy);
        }
    }

    /// Clear the plate to fully transparent without `SW_HIDE` or `1x1` shrink so
    /// DWM keeps both WGC exclusion and DirectComposition active across idle periods.
    pub fn conceal(&mut self, renderer: &D3DGlassRenderer, capture: &mut DesktopCapture) {
        if self.logic.phase.request().is_none() && self.hwnd.is_none() {
            return;
        }
        let already_clear = self
            .logic
            .phase
            .last_drawn_opacity()
            .is_some_and(|op| op <= 0.001);
        self.hover_glow.reset();
        self.telemetry.finish();
        self.clear_prev_overlay();
        self.needs_comp_commit = false;
        self.pending_window_rect = None;
        bridge::set_opacity(0.0);
        capture.set_plate_region(None);
        let busy = if already_clear {
            false
        } else {
            self.clear_nonblocking(renderer, 0) == PresentOutcome::Busy
        };
        self.logic.finish_conceal(busy);
        diag::trace("plate", || {
            format!(
                "concealed gen={} presents={} pending_clear={busy}",
                self.logic.seen_generation, self.presents_in_gen
            )
        });
    }

    fn clear_nonblocking(&self, renderer: &D3DGlassRenderer, wait_ms: u32) -> PresentOutcome {
        let (Some(rtv), Some(swap_chain)) = (self.rtv.as_ref(), self.swap_chain.as_ref()) else {
            return PresentOutcome::Presented;
        };
        if !self.wait_for_frame(wait_ms) {
            return PresentOutcome::Busy;
        }
        unsafe {
            renderer
                .context
                .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 0.0]);
            let _ = swap_chain.Present(0, DXGI_PRESENT(0));
            let _ = renderer._comp_device.Commit();
            PresentOutcome::Presented
        }
    }

    pub fn draw(
        &mut self,
        renderer: &D3DGlassRenderer,
        capture: &DesktopCapture,
        base: &GlassParamsCb,
        backdrop_updated: bool,
    ) {
        if !self.visible() {
            return;
        }
        if self.swap_chain.is_none() || self.rtv.is_none() || self.cb.is_none() {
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
        let (plate_w, plate_h) = self.size;
        if let Some(blur) = self.blur.as_mut() {
            if !blur.matches(plate_w, plate_h) {
                if let Err(err) = blur.resize(plate_w, plate_h, capture.tex_format()) {
                    log::warn!("menu plate blur resize failed: {err:?}");
                    return;
                }
                self.blur_dirty = true;
            }
        } else {
            match DualKawaseBlur::new(
                renderer.device.clone(),
                renderer.context.clone(),
                plate_w,
                plate_h,
                capture.tex_format(),
            ) {
                Ok(blur) => {
                    self.blur = Some(blur);
                    self.blur_dirty = true;
                }
                Err(err) => {
                    log::warn!("menu plate blur failed: {err:?}");
                    return;
                }
            }
        }
        // Acquire the swap chain's DXGI VSync frame slot BEFORE stepping the spring so
        // every animated frame samples post-VBlank time and paces cleanly at hardware
        // refresh rate (60Hz–240Hz+) with zero desktop-wide `DwmFlush()` stalls.
        let wait_ms = if self.is_fading() { 32 } else { 16 };
        if !self.wait_for_frame(wait_ms) {
            self.telemetry.record_busy();
            return;
        }
        self.logic.step_motion();
        let frame = self.logic.motion.eval_frame(&request, self.logic.clock.value());
        let opacity = frame.plate_opacity;
        bridge::set_opacity(opacity);
        if opacity <= 0.001 && !self.needs_comp_commit {
            // Balance the acquired waitable semaphore slot with a transparent present so
            // the plate clears cleanly on this VBlank and the semaphore never drifts.
            if let (Some(rtv), Some(swap_chain)) = (self.rtv.as_ref(), self.swap_chain.as_ref()) {
                unsafe {
                    renderer
                        .context
                        .ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 0.0]);
                    let _ = swap_chain.Present(0, DXGI_PRESENT(0));
                    let _ = renderer._comp_device.Commit();
                }
            }
            self.logic.mark_presented(0.0);
            if !self.logic.motion.is_moving() {
                self.telemetry.finish();
            }
            return;
        }
        let radius = (request.material.blur_radius * request.scale.max(1.0)).max(1.0);
        if backdrop_updated || (radius - self.last_blur_radius).abs() > 0.05 {
            self.blur_dirty = true;
        }
        let blur_srv = {
            let Some(blur) = self.blur.as_mut() else {
                return;
            };
            if self.blur_dirty {
                if let Err(err) = blur.run(
                    &sharp_tex,
                    &sharp_srv,
                    capture.tex_format(),
                    &renderer.sampler_clamp,
                    &renderer.blend_state,
                    radius,
                ) {
                    log::warn!("menu plate blur pass failed: {err:?}");
                } else {
                    self.blur_dirty = false;
                    self.last_blur_radius = radius;
                }
            }
            blur.output_srv().clone()
        };
        let canvas_plate = self.logic.motion.canvas_plate;
        let clip_center_px = [
            frame.cur_box.cx - canvas_plate.left as f32,
            frame.cur_box.cy - canvas_plate.top as f32,
        ];
        let mut params = *base;
        params.opacity = opacity;
        params.win_size = [plate_w as f32, plate_h as f32];
        params.cap_origin = [0.0, 0.0];
        params.cap_size = [plate_w as f32, plate_h as f32];
        params.has_capture = 1.0;
        params.debug_view = 0;
        params.half_size = [frame.cur_box.hx.max(1.0), frame.cur_box.hy.max(1.0)];
        params.corner_radius = frame
            .cur_box
            .r
            .min(params.half_size[0])
            .min(params.half_size[1])
            .max(1.0);
        params.center_offset = [
            clip_center_px[0] - plate_w as f32 * 0.5,
            clip_center_px[1] - plate_h as f32 * 0.5,
        ];
        params._pad0 = [0.0, 0.0];
        params.dpi_scale = request.scale;
        apply_menu_material(&mut params, &request.material, request.scale);
        if frame.motion_energy > 0.001 {
            // Subtly thicken the glass shell into a luminous liquid droplet mid-flight,
            // then relax back to the crisp resting material as it settles.
            let e = frame.motion_energy.clamp(0.0, 1.0);
            params.bezel *= 1.0 + 0.35 * e;
            params.thickness *= 1.0 + 0.30 * e;
            params.rim_intensity *= 1.0 + 0.22 * e;
        }
        params.corner_power = request.corner_power.max(2.0);
        if self.pending_window_rect.is_none() {
            self.place_under_menu();
        }
        match self.present(renderer, &sharp_srv, &blur_srv, &params, &frame, clip_center_px) {
            Err(err) => {
                diag::trace("plate", || {
                    format!("gen={} present failed: {err:?}", self.logic.seen_generation)
                });
                log::warn!("menu plate present failed: {err:?}");
            }
            Ok(PresentOutcome::Busy) => {
                // Swap chain busy (`DXGI_ERROR_WAS_STILL_DRAWING`); retry on next tick.
                self.telemetry.record_busy();
            }
            Ok(PresentOutcome::Presented) => {
                self.presents_in_gen = self.presents_in_gen.saturating_add(1);
                self.telemetry.record_present();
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
                if !self.logic.motion.is_moving() {
                    self.telemetry.finish();
                }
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

    fn apply_window_rect(&mut self, plate: PhysRect, content: isize) {
        let Some(hwnd) = self.hwnd else {
            return;
        };
        let width = plate.width().max(1);
        let height = plate.height().max(1);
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
                width,
                height,
                flags,
            ) {
                diag::trace("plate", || format!("SetWindowPos failed: {err:?}"));
            }
        }
        self.current_window_rect = Some(plate);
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
            self.current_window_rect = Some(plate);
        }
        let hwnd = self.hwnd.context("plate hwnd missing")?;
        // Reuse the swap chain when dimensions match; rebuild only on size change
        // or initial creation. Defer both `SetWindowPos` and `comp.Commit()` until
        // frame 0 presents so morph handoffs never stretch or flash an empty frame.
        let size_changed = self.size != (width, height);
        let rect_changed = self.current_window_rect != Some(plate);
        if size_changed || self.swap_chain.is_none() || self._comp_target.is_none() {
            self.rebuild_swapchain(renderer, hwnd, width, height, false)?;
            self.size = (width, height);
            self.pending_window_rect = Some((plate, content));
        } else if rect_changed {
            self.pending_window_rect = Some((plate, content));
            self.needs_comp_commit = true;
        } else {
            self.needs_comp_commit = true;
        }
        Ok(())
    }

    fn rebuild_swapchain(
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
            // Detach and release any previous composition swap chain before allocating a
            // replacement so DComp/DXGI never retain a torn-down visual binding.
            // Skip an intermediate `Commit()` during live morphs so DWM swaps atomically
            // once frame 0 presents on the replacement swap chain.
            if let Some(visual) = self._comp_visual.as_ref() {
                let _ = visual.SetContent(None);
                if clear_immediately {
                    let _ = comp.Commit();
                }
            }
            self.close_waitable();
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
                // Triple-buffered waitable DirectComposition FlipSequential swap chain paced
                // strictly 1:1 with hardware VSync (`Present(1, 0)` + `SetMaximumFrameLatency(1)`).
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
                    let _ = sc2.SetMaximumFrameLatency(1);
                    sc2.GetFrameLatencyWaitableObject()
                }
                Err(_) => HANDLE::default(),
            };
            let back: ID3D11Texture2D = swap_chain.GetBuffer(0).context("plate back buffer")?;
            let mut rtv = None;
            device
                .CreateRenderTargetView(&back, None, Some(&mut rtv))
                .context("plate RTV")?;
            if clear_immediately {
                if let Some(rtv_ref) = rtv.as_ref() {
                    if !waitable_obj.is_invalid() {
                        let _ = WaitForSingleObjectEx(waitable_obj, 0, false);
                    }
                    renderer
                        .context
                        .ClearRenderTargetView(rtv_ref, &[0.0, 0.0, 0.0, 0.0]);
                    let _ = swap_chain.Present(0, DXGI_PRESENT(0));
                }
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
                if clear_immediately {
                    comp.Commit().context("plate Commit")?;
                    self.needs_comp_commit = false;
                } else {
                    self.needs_comp_commit = true;
                }
                self._comp_target = Some(target);
                self._comp_visual = Some(visual);
            } else if let Some(visual) = self._comp_visual.as_ref() {
                visual.SetContent(&swap_chain).context("plate SetContent")?;
                if clear_immediately {
                    comp.Commit().context("plate Commit")?;
                    self.needs_comp_commit = false;
                } else {
                    self.needs_comp_commit = true;
                }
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
            self.waitable_obj = waitable_obj;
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
        frame: &MotionFrame,
        clip_center_px: [f32; 2],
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

            // Use `SyncInterval = 0` on the initial bind/move commit frame so DWM attaches
            // the new surface/geometry without double-queuing two `SyncInterval = 1` frames;
            // every subsequent animation frame uses `SyncInterval = 1` paired 1:1 with
            // `wait_for_frame()` for rock-solid monitor-refresh cadence (60Hz–240Hz+).
            let sync_interval = if self.needs_comp_commit || self.pending_window_rect.is_some() {
                0
            } else {
                1
            };
            swap_chain
                .Present(sync_interval, DXGI_PRESENT(0))
                .ok()
                .context("plate Present")?;
            if let Some((rect, content_hwnd)) = self.pending_window_rect.take() {
                self.apply_window_rect(rect, content_hwnd);
                self.needs_comp_commit = true;
            }
            if self.needs_comp_commit {
                let _ = renderer._comp_device.Commit();
                self.needs_comp_commit = false;
            }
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

    fn dummy_request_at(left: i32, top: i32, w: i32, h: i32, kind: bridge::PopupKind) -> PlateRequest {
        let content = PhysRect {
            left,
            top,
            right: left + w,
            bottom: top + h,
        };
        let pad = 40;
        let plate = PhysRect {
            left: content.left - pad,
            top: content.top - pad,
            right: content.right + pad,
            bottom: content.bottom + pad,
        };
        let anchor = PhysRect {
            left: left + w / 2 - 40,
            top: content.bottom + 12,
            right: left + w / 2 + 40,
            bottom: content.bottom + 52,
        };
        PlateRequest {
            plate,
            content,
            corner_px: 24.0,
            corner_power: 2.8,
            scale: 1.5,
            material: crate::theme::light(),
            content_hwnd: (left as isize).wrapping_add(1),
            kind,
            anchor: Some(anchor),
        }
    }

    fn dummy_request() -> PlateRequest {
        dummy_request_at(100, 200, 300, 300, bridge::PopupKind::Menu)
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
    fn liquid_menu_open_pours_and_settles_crisp_then_closes() {
        let mut logic = PlateLogic::new();
        let req = dummy_request_at(200, 300, 240, 280, bridge::PopupKind::Menu);
        let plan = logic.start_open(req);
        assert_eq!(logic.motion.mode, MotionMode::LiquidOpen);
        assert!(!plan.keep_prev_overlay);
        assert!(logic.is_fading());

        // Mid-flight (~32ms into the crisp 190ms spring): glass is pouring upward and content
        // is softly focusing in with active optical rim refraction.
        for _ in 0..2 {
            logic.step_motion_dt(0.016);
        }
        let mid = logic.motion.eval_frame(&req, 1.0);
        assert!(mid.plate_opacity > 0.5);
        assert!(mid.new_blur_px > 0.0);
        assert!(mid.refract_px > 0.0);
        assert!(mid.new_scale < 1.0);

        // Settle completely: 1:1 exact geometry, zero blur, and zero refraction distortion.
        for _ in 0..100 {
            logic.step_motion_dt(0.016);
        }
        assert!(!logic.motion.is_moving());
        let settled = logic.motion.eval_frame(&req, 1.0);
        assert!((settled.cur_box.hx - 120.0).abs() < 0.2);
        assert!((settled.cur_box.hy - 140.0).abs() < 0.2);
        assert_eq!(settled.new_blur_px, 0.0);
        assert_eq!(settled.refract_px, 0.0);
        assert_eq!(settled.new_scale, 1.0);
        assert_eq!(settled.new_opacity, 1.0);

        // Close shrinks back and reaches conceal cleanly.
        logic.start_close();
        assert_eq!(logic.motion.mode, MotionMode::LiquidClose);
        assert!(!logic.should_conceal());
        for _ in 0..100 {
            logic.step_motion_dt(0.016);
        }
        assert!(logic.should_conceal());
    }

    #[test]
    fn liquid_morph_triggers_for_nearby_menu_and_preview_to_menu_but_skips_far_and_preview() {
        let mut logic = PlateLogic::new();
        // Preview opens in FadeOnly mode (no Preview <-> Preview morph in this iteration).
        let preview_a = dummy_request_at(300, 420, 340, 220, bridge::PopupKind::Preview);
        let plan_p1 = logic.start_open(preview_a);
        assert_eq!(logic.motion.mode, MotionMode::FadeOnly);
        assert!(!plan_p1.keep_prev_overlay);

        let preview_b = dummy_request_at(440, 420, 340, 220, bridge::PopupKind::Preview);
        let plan_p2 = logic.start_open(preview_b);
        assert_eq!(logic.motion.mode, MotionMode::FadeOnly);
        assert!(!plan_p2.keep_prev_overlay);

        // Simulate visible preview then right-click -> Menu: must morph!
        logic.clock.retarget(1.0, std::time::Duration::ZERO);
        let menu_a = dummy_request_at(480, 340, 240, 300, bridge::PopupKind::Menu);
        let plan_pm = logic.start_open(menu_a);
        assert_eq!(logic.motion.mode, MotionMode::LiquidMorph);
        assert!(plan_pm.keep_prev_overlay);
        assert!(plan_pm.canvas_plate.left <= preview_b.plate.left.min(menu_a.plate.left));
        assert!(plan_pm.canvas_plate.right >= preview_b.plate.right.max(menu_a.plate.right));

        // Let menu_a advance briefly, then switch to adjacent menu_b within 420 logical px (630 phys px @ 1.5x).
        for _ in 0..12 {
            logic.step_motion_dt(0.016);
        }
        let menu_b = dummy_request_at(640, 380, 220, 260, bridge::PopupKind::Menu);
        let plan_mm = logic.start_open(menu_b);
        assert_eq!(logic.motion.mode, MotionMode::LiquidMorph);
        assert!(plan_mm.keep_prev_overlay);

        // Switching to a distant menu (> 420 logical px away) falls back to fresh LiquidOpen.
        let menu_far = dummy_request_at(1600, 380, 220, 260, bridge::PopupKind::Menu);
        let plan_far = logic.start_open(menu_far);
        assert_eq!(logic.motion.mode, MotionMode::LiquidOpen);
        assert!(!plan_far.keep_prev_overlay);
    }

    #[test]
    fn overlay_and_glass_hlsl_compile_cleanly() {
        assert!(compile_shader(OVERLAY_HLSL, s!("vs_overlay"), s!("vs_5_0")).is_ok());
        assert!(compile_shader(OVERLAY_HLSL, s!("ps_overlay"), s!("ps_5_0")).is_ok());
        let glass_hlsl = include_str!("../../shaders/glass.hlsl");
        assert!(compile_shader(glass_hlsl, s!("vs_main"), s!("vs_5_0")).is_ok());
        assert!(compile_shader(glass_hlsl, s!("ps_main"), s!("ps_5_0")).is_ok());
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

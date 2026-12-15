// Liquid Glass UI controls shader (Apple iOS 26 Toggle + Button optics).
//
// - `kind == 3`: Smooth Apple capsule track drawn into `window_rt`.
// - `kind == 1`: Approved Apple Toggle knob / clear water droplet (untouched).
// - `kind == 0`: Apple iOS 26 Liquid Glass pill & circular button:
//     * Approved `evalCapsule` silhouette (`hw == hh` for circular window buttons)
//     * Subtle curved bevel refraction (`0..4dp`), crystal-clear interior
//     * Cursor-reactive desktop hover shimmer + luminous press radiance wave from click point
//     * Razor-thin 1.25dp sculpted bevel rim + soft contact shadow
// - `VSBlit` / `PSBlit`: static overlay blit + GPU-scaled per-button text quads (`uv_rect`).

struct GlassControlGpu {
    float4 rect;        // (cx, cy, half_w, half_h) physical px
    float4 tint;        // kind=0: glass tint rgba; kind=3: inactive track rgba
    float4 frost_color; // kind=0: (press_x, press_y, glow, is_accent); kind=1: (r,g,b,frost); kind=3: active track rgba
    float4 optics;      // kind=0: (bevel_px, refract_px, _, _); kind=1: (_, _, lip_bend_px, shrink); kind=3: (_, fill_frac, full_crossfade, _)
    float4 highlights;  // (rim_intensity, press_glow, shadow_alpha, shadow_offset_y)
    float4 meta;        // (kind: 0=button, 1=toggle_droplet, 3=track; hover; press; extra)
};

cbuffer ControlsGlobal : register(b0) {
    float2 win_size;
    float2 cursor_px;
    float dpi_scale;
    uint control_count;
    float is_light_surface;
    float _pad0;
    float4 uv_rect; // For VSBlit: (u0, v0, du, dv) sub-rect in overlay texture
};

Texture2D<float4> window_rt : register(t0);
StructuredBuffer<GlassControlGpu> controls_buf : register(t1);
SamplerState samp_clamp : register(s0);

struct VSOut {
    float4 pos : SV_Position;
    float2 px : TEXCOORD0;
    nointerpolation uint idx : TEXCOORD1;
};

// Approved Apple smooth capsule silhouette (circular ends + soft-hinge C-infinity joint).
float sdCapsuleRaw(float2 p, float2 b) {
    float r = min(b.x, b.y);
    float s = max(b.x - r, 0.0);
    float qx = abs(p.x) - s;
    float k = 0.30 * r;
    float hq = 0.5 * (qx + sqrt(qx * qx + k * k));
    float hr = 0.5 * (r + sqrt(r * r + k * k));
    return length(float2(hq * (r / hr), p.y)) - r;
}

// Returns `(euclidean_sd, outward_nx, outward_ny)` without distorting deep interior distance.
float3 evalCapsule(float2 p, float2 b) {
    const float e = 0.5;
    float d = sdCapsuleRaw(p, b);
    float gx = (sdCapsuleRaw(p + float2(e, 0.0), b) - sdCapsuleRaw(p - float2(e, 0.0), b)) / (2.0 * e);
    float gy = (sdCapsuleRaw(p + float2(0.0, e), b) - sdCapsuleRaw(p - float2(0.0, e), b)) / (2.0 * e);
    float gl = length(float2(gx, gy));
    float de = (gl > 0.25) ? (d / gl) : d;
    float2 n = (gl > 1e-4) ? (float2(gx, gy) / gl) : float2(0.0, 0.0);
    return float3(de, n.x, n.y);
}

float3 sampleRt(float2 px_pos) {
    float2 uv = px_pos / max(win_size, float2(1.0, 1.0));
    return window_rt.SampleLevel(samp_clamp, uv, 0).rgb;
}

float2 dropletSamplePx(float2 center, float2 p, float2 half_size, float lip_bend_px, float shrink) {
    float3 e = evalCapsule(p, half_size);
    float depth = max(-e.x, 0.0);
    float hh = max(min(half_size.x, half_size.y), 1.0);
    float t = saturate(1.0 - depth / hh);

    float wall_t = smoothstep(0.56, 1.0, t);
    float eff_shrink = shrink * (1.0 - wall_t);

    float lip_w = max(min(2.4 * dpi_scale, hh * 0.16), 1.0);
    float lip_u = saturate(1.0 - depth / lip_w);
    float bend = lip_bend_px * pow(lip_u, 2.4);

    return center + p * (1.0 + eff_shrink) - e.yz * bend;
}

VSOut VSMain(uint vid : SV_VertexID, uint iid : SV_InstanceID) {
    VSOut o;
    GlassControlGpu c = controls_buf[iid];
    float kind = c.meta.x;
    float pad = (kind >= 3.5)
        ? max(42.0 * dpi_scale, c.highlights.w + 34.0 * dpi_scale)
        : (kind >= 2.5)
            ? max(2.0 * dpi_scale, 2.0)
            : max(18.0 * dpi_scale, c.highlights.w + 14.0 * dpi_scale);
    float2 half_ext = c.rect.zw + float2(pad, pad);

    float2 corner;
    if (vid == 0) corner = float2(-1.0, -1.0);
    else if (vid == 1) corner = float2( 1.0, -1.0);
    else if (vid == 2) corner = float2(-1.0,  1.0);
    else if (vid == 3) corner = float2(-1.0,  1.0);
    else if (vid == 4) corner = float2( 1.0, -1.0);
    else corner = float2( 1.0,  1.0);

    float2 px_pos = c.rect.xy + corner * half_ext;
    float2 ndc = (px_pos / max(win_size, float2(1.0, 1.0))) * 2.0 - 1.0;
    ndc.y = -ndc.y;
    o.pos = float4(ndc, 0.0, 1.0);
    o.px = px_pos;
    o.idx = iid;
    return o;
}

float4 shadeTrack(GlassControlGpu c, float2 p, float2 half_size) {
    float d = evalCapsule(p, half_size).x;
    float cov = saturate(0.5 - d);
    if (cov <= 0.001) {
        discard;
    }
    float fill = saturate(c.optics.y);
    float4 col;
    if (c.optics.z > 0.5) {
        col = lerp(c.tint, c.frost_color, fill);
    } else {
        float active_w = max(half_size.x * 2.0 * fill, half_size.y * 2.0);
        float2 ah = float2(min(active_w * 0.5, half_size.x), half_size.y);
        float2 ap = p - float2(-half_size.x + ah.x, 0.0);
        float acov = (fill > 0.001) ? saturate(0.5 - evalCapsule(ap, ah).x) : 0.0;
        col = lerp(c.tint, c.frost_color, acov);
    }
    float a = cov * saturate(col.a);
    return float4(col.rgb * a, a);
}

// Gradient-normalized continuous Apple squircle SDF + outward unit normal.
float sdWindowSquircleRaw(float2 p, float2 b, float r, float n) {
    float cr = min(r, min(b.x, b.y));
    float2 q = abs(p) - b + cr;
    float2 qp = max(q, 0.0);
    float sum = pow(qp.x, n) + pow(qp.y, n);
    float corner = (sum > 0.0) ? pow(sum, 1.0 / n) : 0.0;
    return min(max(q.x, q.y), 0.0) + corner - cr;
}

float sdWindowSquircle(float2 p, float2 b, float r, float n) {
    float d = sdWindowSquircleRaw(p, b, r, n);
    const float eps = 0.5;
    float gx = sdWindowSquircleRaw(p + float2(eps, 0.0), b, r, n) - sdWindowSquircleRaw(p - float2(eps, 0.0), b, r, n);
    float gy = sdWindowSquircleRaw(p + float2(0.0, eps), b, r, n) - sdWindowSquircleRaw(p - float2(0.0, eps), b, r, n);
    float gl = length(float2(gx, gy));
    return (gl > 1e-4) ? (d / max(gl, 0.5)) : d;
}

float3 evalButtonSquircle(float2 p, float2 b, float r) {
    const float n = 2.05;
    const float eps = 0.5;
    float d = sdWindowSquircleRaw(p, b, r, n);
    float gx = sdWindowSquircleRaw(p + float2(eps, 0.0), b, r, n) - sdWindowSquircleRaw(p - float2(eps, 0.0), b, r, n);
    float gy = sdWindowSquircleRaw(p + float2(0.0, eps), b, r, n) - sdWindowSquircleRaw(p - float2(0.0, eps), b, r, n);
    float gl = length(float2(gx, gy));
    float de = (gl > 0.25) ? (d / gl) : d;
    float2 n_out = (gl > 1e-4) ? (float2(gx, gy) / gl) : float2(0.0, 0.0);
    return float3(de, n_out.x, n_out.y);
}

// Convex squircle height curve ported 1:1 from `shaders/glass.hlsl`.
float squircleProf(float t) {
    float u = clamp(1.0 - t, 0.0, 1.0);
    float u4 = u * u * u * u;
    return pow(max(1.0 - u4, 0.0), 0.25);
}

// Mini taskbar bar (`shaders/glass.hlsl` 1:1 optical pipeline) on refined Apple squircle corners
// (`meta.w` = corner_r_px; circular when `corner_r >= min(hw, hh)` and `hw == hh`).
float4 shadeButton(GlassControlGpu c, float2 p, float2 half_size, float2 px_pos) {
    float hh = min(half_size.x, half_size.y);
    float corner_r = (c.meta.w > 0.5) ? min(c.meta.w, hh) : hh;
    float3 e = (corner_r >= hh - 0.25 && abs(half_size.x - half_size.y) < 1.0)
        ? evalCapsule(p, half_size)
        : evalButtonSquircle(p, half_size, corner_r);
    float d = e.x;
    float2 outward = e.yz;
    float cov = saturate(0.5 - d);

    if (cov <= 0.001) {
        discard;
    }

    // 1. Depth inside boundary & normalized bezel parameter t in [0, 1] (exact `glass.hlsl`)
    float depth = max(-d, 0.0);
    float bezel_safe = max(c.optics.x, 1.0);
    float bezel_height = max(c.optics.y, 1.0);
    float thickness = c.optics.z;
    float ca = c.optics.w;
    float t = saturate(depth / bezel_safe);

    // 2. Convex squircle height derivative dz/d(depth) (exact `glass.hlsl`)
    float dzdd = 0.0;
    if (depth < bezel_safe) {
        const float eps_d = 0.25;
        float d0 = max(depth - eps_d, 0.0);
        float d1 = min(depth + eps_d, bezel_safe);
        float dz = bezel_height * (squircleProf(d1 / bezel_safe) - squircleProf(d0 / bezel_safe));
        dzdd = clamp(dz / max(d1 - d0, 1e-4), 0.0, 8.0);
    }

    // 3. True 3D surface normal & Snell refraction (exact `glass.hlsl`, ior = 1.5)
    float3 n3 = normalize(float3(outward * dzdd, 1.0));
    float3 R = refract(float3(0.0, 0.0, -1.0), n3, 1.0 / 1.5);
    float rz = max(abs(R.z), 0.15);
    float2 offset = (R.xy / rz) * thickness;

    float max_refract = max(min(min(half_size.x, half_size.y) * 0.78, bezel_safe * 1.6), 1.0);
    float off_len = length(offset);
    if (off_len > 1e-4) {
        float capped_len = max_refract * tanh(off_len / max_refract);
        offset *= (capped_len / off_len);
    }

    // 4. Chromatic dispersion & sharp optical sampling from `window_rt`
    float ca_scale = ca * (1.0 - t);
    float3 col;
    if (ca_scale <= 0.001) {
        col = sampleRt(px_pos + offset);
    } else {
        float r_ch = sampleRt(px_pos + offset * (1.0 + ca_scale)).r;
        float g_ch = sampleRt(px_pos + offset).g;
        float b_ch = sampleRt(px_pos + offset * (1.0 - ca_scale)).b;
        col = float3(r_ch, g_ch, b_ch);
    }

    // 5. Saturation, subtle brightness & tint (exact `glass.hlsl` grading)
    float luma = dot(col, float3(0.2126, 0.7152, 0.0722));
    col = saturate(lerp(float3(luma, luma, luma), col, 1.25) + 0.01);
    col = lerp(col, c.tint.rgb, saturate(c.tint.a));

    // Top soft sheen (exact `glass.hlsl` lines 300-303)
    float y_frac = saturate((p.y + half_size.y) / max(half_size.y * 2.0, 1.0));
    float cur_sheen = 0.05 * (1.0 - smoothstep(0.0, 0.75, y_frac));
    col = lerp(col, float3(1.0, 1.0, 1.0), cur_sheen);

    // 6. Interactive hover shimmer + press luminous radiance wave from click point
    float hover = saturate(c.meta.y);
    float2 press_origin = c.frost_color.xy;
    float glow = saturate(c.frost_color.z);
    float is_accent = saturate(c.frost_color.w);

    if (hover > 0.001) {
        float r_h = length(px_pos - cursor_px) / max(max(half_size.x, half_size.y) * 1.4, 20.0);
        float spot = exp(-r_h * r_h * 1.8) * hover;
        col = saturate(col + float3(0.92, 0.96, 1.0) * (spot * 0.11));
    }

    if (glow > 0.001) {
        float max_span = max(length(half_size) * 1.45, 20.0);
        float dist_norm = length(px_pos - press_origin) / max_span;
        float wave = smoothstep(glow * 1.55 + 0.18, glow * 1.55 - 0.55, dist_norm);
        float g_eff = glow * wave;
        if (is_accent > 0.5) {
            float3 lit_jewel = saturate(col * 1.24 + float3(0.16, 0.22, 0.28));
            col = lerp(col, lit_jewel, g_eff * 0.72);
        } else if (is_light_surface > 0.5) {
            col = lerp(col, float3(0.78, 0.88, 1.0), g_eff * 0.52);
        } else {
            col = saturate(col + float3(0.22, 0.28, 0.36) * (g_eff * 0.78));
        }
    }

    // 7. Diagonal specular rim & 3D Fresnel inner glow (exact `glass.hlsl` lines 186-205!)
    float2 L = float2(-0.7071, -0.7071);
    float ndotl = dot(outward, L);
    float rim_width = max(1.35 * dpi_scale, 1.0);
    float rim_band = 1.0 - smoothstep(0.0, rim_width, depth);
    float glow_band = 1.0 - smoothstep(0.0, max(5.0 * dpi_scale, 1.0), depth);
    float fresnel = pow(1.0 - saturate(n3.z), 3.0);

    float dir_hierarchy = (ndotl >= 0.0) ? 1.0 : 0.48;
    float spec_dir = pow(abs(ndotl), 3.0) * dir_hierarchy;
    float rim_intensity = c.highlights.x * (1.0 + 0.25 * glow);
    float inner_glow = 0.13 * (1.0 + 0.35 * glow);

    float rim_spec = rim_band * (0.12 + 0.88 * spec_dir) * rim_intensity;
    float fresnel_glow = max(fresnel * 0.85, glow_band * 0.45) * (0.28 + 0.72 * spec_dir) * inner_glow;

    // Bright-surface subtle contour (exact `glass.hlsl` lines 313-316)
    float outer_contour = 1.0 - smoothstep(0.0, 2.0 * dpi_scale, depth);
    float white_bg = smoothstep(0.48, 0.92, luma);
    col *= (1.0 - white_bg * outer_contour * 0.12);

    float spec_damp = 1.0 - 0.30 * smoothstep(0.68, 1.0, luma);
    col = saturate(col + float3(1.0, 1.0, 1.0) * ((rim_spec + fresnel_glow) * spec_damp));

    return float4(col * cov, cov);
}

// Pass 1 (`kind == 4`): Pure solid Apple canvas (Obsidian Dark / Alabaster Light)
// with crisp 1px outer border and soft floating shadow.
float4 shadeWindowCanvas(GlassControlGpu c, float2 p, float2 half_size, float2 px_pos) {
    float corner_r = max(c.optics.x, 1.0);
    float cp = max(c.optics.y, 2.0);
    float d = sdWindowSquircle(p, half_size, corner_r, cp);
    float cov = saturate(0.5 - d);

    float sh_sigma = max(c.optics.z, 1.0);
    float sh_a = c.highlights.z;
    float sh_y = c.highlights.w;
    float d_sh = sdWindowSquircle(p - float2(0.0, sh_y), half_size, corner_r, cp);
    float s_dist = max(d_sh, 0.0);
    float ratio = s_dist / sh_sigma;
    float shadow_a = exp(-(ratio * ratio)) * saturate(sh_a);
    float edge_fade = min(min(px_pos.x, win_size.x - px_pos.x), min(px_pos.y, win_size.y - px_pos.y));
    shadow_a *= smoothstep(0.0, 4.0, edge_fade);

    if (cov <= 0.001) {
        if (shadow_a <= 0.001) {
            discard;
        }
        return float4(0.0, 0.0, 0.0, shadow_a);
    }

    float depth = max(-d, 0.0);
    float border_band = 1.0 - smoothstep(0.0, max(1.15 * dpi_scale, 1.0), depth);
    float3 col = lerp(c.tint.rgb, c.frost_color.rgb, border_band * saturate(c.frost_color.a));

    float out_a = cov + shadow_a * (1.0 - cov);
    return float4(col * cov, out_a);
}

float4 PSMain(VSOut i) : SV_Target {
    GlassControlGpu c = controls_buf[i.idx];
    float2 center = c.rect.xy;
    float2 half_size = max(c.rect.zw, float2(1.0, 1.0));
    float2 p = i.px - center;

    if (c.meta.x >= 3.5) {
        return shadeWindowCanvas(c, p, half_size, i.px);
    }
    if (c.meta.x >= 2.5) {
        return shadeTrack(c, p, half_size);
    }
    if (c.meta.x < 0.5) {
        return shadeButton(c, p, half_size, i.px);
    }

    // Approved Toggle droplet (`kind == 1.0`) — unchanged.
    float3 e = evalCapsule(p, half_size);
    float d = e.x;
    float cov = saturate(0.5 - d);

    float sh_a = c.highlights.z;
    float sh_y = c.highlights.w;
    float sigma = max(4.2 * dpi_scale, sh_y * 1.5);
    float ds = max(evalCapsule(p - float2(0.0, sh_y), half_size).x, 0.0);
    float sh = sh_a * exp(-(ds * ds) / (2.0 * sigma * sigma)) * (1.0 - cov);

    if (cov <= 0.001) {
        if (sh <= 0.001) {
            discard;
        }
        return float4(0.0, 0.0, 0.0, sh);
    }

    float frost = saturate(c.frost_color.a);
    float clear_amt = 1.0 - frost;
    float lip_bend_px = c.optics.z * clear_amt;
    float shrink = c.optics.w * clear_amt;

    float depth = max(-d, 0.0);
    float hh = max(min(half_size.x, half_size.y), 1.0);
    float t = saturate(1.0 - depth / hh);

    float3 glass;
    if (t > 0.50 && clear_amt > 0.01) {
        glass = 0.25 * (
            sampleRt(dropletSamplePx(center, p + float2( 0.375,  0.125), half_size, lip_bend_px, shrink)) +
            sampleRt(dropletSamplePx(center, p + float2(-0.375, -0.125), half_size, lip_bend_px, shrink)) +
            sampleRt(dropletSamplePx(center, p + float2(-0.125,  0.375), half_size, lip_bend_px, shrink)) +
            sampleRt(dropletSamplePx(center, p + float2( 0.125, -0.375), half_size, lip_bend_px, shrink)));
    } else {
        glass = sampleRt(dropletSamplePx(center, p, half_size, lip_bend_px, shrink));
    }

    float rim_outer = 1.0 - smoothstep(0.0, 1.3 * dpi_scale, depth);
    float wall_shade = smoothstep(0.68, 0.98, t) * 0.07 * clear_amt;
    glass *= (1.0 - wall_shade);
    if (is_light_surface > 0.5) {
        glass = lerp(glass, float3(0.52, 0.54, 0.58), rim_outer * 0.55 * clear_amt);
    } else {
        float blue_dom = saturate(glass.b - glass.r);
        float3 dark_rim_col = lerp(float3(0.55, 0.58, 0.64), glass * 0.72, blue_dom);
        glass = lerp(glass, dark_rim_col, rim_outer * 0.50 * clear_amt);
    }

    float3 rgb = lerp(glass, c.frost_color.rgb, frost);
    float a = cov + sh * (1.0 - cov);
    return float4(rgb * cov, a);
}

// -----------------------------------------------------------------------------
// Static overlay blit (`VSBlit` / `PSBlit`) supporting UV sub-rect cropping for
// GPU-scaled button text quads (`cursor_px` = dest_origin, `(dpi_scale, is_light_surface)` = dest_size).
// -----------------------------------------------------------------------------

struct BlitVSOut {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

BlitVSOut VSBlit(uint vid : SV_VertexID) {
    BlitVSOut o;
    float2 uv;
    if (vid == 0) uv = float2(0.0, 0.0);
    else if (vid == 1) uv = float2(1.0, 0.0);
    else if (vid == 2) uv = float2(0.0, 1.0);
    else if (vid == 3) uv = float2(0.0, 1.0);
    else if (vid == 4) uv = float2(1.0, 0.0);
    else uv = float2(1.0, 1.0);

    float2 px_pos = cursor_px + uv * float2(dpi_scale, is_light_surface);
    float2 ndc = (px_pos / max(win_size, float2(1.0, 1.0))) * 2.0 - 1.0;
    ndc.y = -ndc.y;
    o.pos = float4(ndc, 0.0, 1.0);
    o.uv = uv_rect.xy + uv * uv_rect.zw;
    return o;
}

float4 PSBlit(BlitVSOut i) : SV_Target {
    return window_rt.Sample(samp_clamp, i.uv);
}

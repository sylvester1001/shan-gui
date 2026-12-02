Texture2D<float4> backdrop_sharp : register(t0);
Texture2D<float4> backdrop_blur  : register(t1);
SamplerState linear_clamp : register(s0);

cbuffer GlassParamsCB : register(b0) {
    float2 win_size;
    float2 half_size;
    float2 cap_origin;
    float2 cap_size;
    float corner_radius;
    float has_capture;
    uint debug_view;
    float bezel;
    float bezel_height;
    float ior;
    float thickness;
    float lens_sign;
    float ca;
    float sharp_mix;
    float saturation;
    float brightness;
    float4 tint;
    float2 light_dir;
    float rim_width;
    float spec_power;
    float rim_intensity;
    float inner_glow;
    float shadow_sigma;
    float shadow_alpha;
    float shadow_offset_y;
    float dpi_scale;
    float sheen_alpha;
    float corner_power;
    float style_clear;
    float opacity;
    float noise;
    float legibility_mode;
    float2 center_offset;
    float2 _pad0;
};

float4 fade(float4 c) {
    return c * saturate(opacity);
}

struct VSOut {
    float4 pos : SV_Position;
};

VSOut vs_main(uint vid : SV_VertexID) {
    VSOut o;
    // Fullscreen triangle covering NDC [-1, 1]
    float2 uv = float2((vid << 1) & 2, vid & 2);
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return o;
}

float sdSquircleRaw(float2 p, float2 b, float r, float n) {
    float2 q = abs(p) - b + r;
    float2 qp = max(q, 0.0);
    float p_exp = clamp(n, 2.0, 6.0);
    float sum = pow(qp.x, p_exp) + pow(qp.y, p_exp);
    float corner = (sum > 0.0) ? pow(sum, 1.0 / p_exp) : 0.0;
    return min(max(q.x, q.y), 0.0) + corner - r;
}

// Gradient-normalized continuous-curvature squircle SDF (Apple Dock style corners)
float sdSquircleBox(float2 p, float2 b, float r, float n) {
    float d = sdSquircleRaw(p, b, r, n);
    const float eps = 0.5;
    float gx = sdSquircleRaw(p + float2(eps, 0.0), b, r, n) - sdSquircleRaw(p - float2(eps, 0.0), b, r, n);
    float gy = sdSquircleRaw(p + float2(0.0, eps), b, r, n) - sdSquircleRaw(p - float2(0.0, eps), b, r, n);
    float g_len = length(float2(gx, gy));
    return (g_len > 1e-4) ? (d / max(g_len, 0.5)) : d;
}

// Numerical gradient of SDF (points outward from the shape)
float2 gradSDF(float2 rel, float2 b, float r, float n) {
    const float eps = 0.5;
    float dx = sdSquircleRaw(rel + float2(eps, 0.0), b, r, n) - sdSquircleRaw(rel - float2(eps, 0.0), b, r, n);
    float dy = sdSquircleRaw(rel + float2(0.0, eps), b, r, n) - sdSquircleRaw(rel - float2(0.0, eps), b, r, n);
    float2 g = float2(dx, dy);
    float len = length(g);
    return (len > 1e-5) ? (g / len) : float2(0.0, 0.0);
}

// Convex squircle height curve prof(t) = (1 - (1 - t)^4)^0.25
float squircleProf(float t) {
    float u = clamp(1.0 - t, 0.0, 1.0);
    float u4 = u * u * u * u;
    return pow(max(1.0 - u4, 0.0), 0.25);
}

float3 sampleBackdropAt(float2 p_sample, float sharp_weight) {
    float2 uv = (cap_origin + p_sample) / max(cap_size, float2(1.0, 1.0));
    float3 blur_c = backdrop_blur.SampleLevel(linear_clamp, uv, 0).rgb;
    if (sharp_weight <= 0.001) {
        return blur_c;
    }
    float3 sharp_c = backdrop_sharp.SampleLevel(linear_clamp, uv, 0).rgb;
    return lerp(blur_c, sharp_c, sharp_weight);
}

float4 ps_main(VSOut inp) : SV_Target {
    float2 p = inp.pos.xy;
    float2 center = win_size * 0.5 + center_offset;
    float2 rel = p - center;
    float cp = max(corner_power, 2.0);
    float d = sdSquircleBox(rel, half_size, corner_radius, cp);

    // Anti-aliased coverage (1 inside, 0 outside)
    float cov = saturate(0.5 - d);

    // Outer drop shadow (d > 0 or under anti-aliased edge), shifted down by shadow_offset_y
    float d_shadow = sdSquircleBox(rel - float2(0.0, shadow_offset_y), half_size, corner_radius, cp);
    float s_dist = max(d_shadow, 0.0);
    float sigma_safe = max(shadow_sigma, 0.1);
    float ratio = s_dist / sigma_safe;
    float shadow_a = exp(-(ratio * ratio)) * saturate(shadow_alpha);

    // Smoothly fade shadow near outer window rect boundary to avoid hard box clipping
    float edge_dist = min(min(p.x, win_size.x - p.x), min(p.y, win_size.y - p.y));
    shadow_a *= smoothstep(0.0, 4.0, edge_dist);

    if (cov <= 0.0) {
        // Pure shadow outside the bar (debug_view 1-5 omit shadow for inspection)
        if (debug_view != 0u || has_capture < 0.5) {
            return fade(float4(0.0, 0.0, 0.0, 0.0));
        }
        return fade(float4(0.0, 0.0, 0.0, shadow_a));
    }

    // 1. Depth inside boundary & normalized bezel parameter t in [0, 1]
    float depth = max(-d, 0.0);
    float bezel_safe = max(bezel, 1e-3);
    float t = saturate(depth / bezel_safe);

    // 2. Convex squircle height & derivative dz/d(depth), clamped to [0, 8.0]
    float dzdd = 0.0;
    if (depth < bezel_safe) {
        const float eps_d = 0.25;
        float d0 = max(depth - eps_d, 0.0);
        float d1 = min(depth + eps_d, bezel_safe);
        float dz = bezel_height * (squircleProf(d1 / bezel_safe) - squircleProf(d0 / bezel_safe));
        dzdd = clamp(dz / max(d1 - d0, 1e-4), 0.0, 8.0);
    }

    // 3. Inward gradient & 3D surface normal
    float2 inward = -gradSDF(rel, half_size, corner_radius, cp);
    float3 n = normalize(float3(-inward * dzdd, 1.0));

    // 4. Snell refraction through surface normal
    float ior_safe = max(ior, 1.0);
    float3 R = refract(float3(0.0, 0.0, -1.0), n, 1.0 / ior_safe);
    float rz = max(abs(R.z), 0.15);
    float2 offset = (R.xy / rz) * thickness * lens_sign;

    // Soft-saturate extreme rim displacement so the bottom rim never samples across the bar's
    // centerline into the top edge, while preserving full thick-glass bending on the bezel.
    float max_refract = max(min(min(half_size.x, half_size.y) * 0.78, bezel_safe * 1.6), 1.0);
    float off_len = length(offset);
    if (off_len > 1e-4) {
        float capped_len = max_refract * tanh(off_len / max_refract);
        offset *= (capped_len / off_len);
    }

    // Debug View 3: Normal map
    if (debug_view == 3u) {
        float3 vis_n = n * 0.5 + 0.5;
        return fade(float4(vis_n * cov, cov));
    }

    // Debug View 4: Displacement vector visualization
    if (debug_view == 4u) {
        float scale = max(abs(thickness), 1.0);
        float2 norm_off = clamp(offset / scale, -1.0, 1.0);
        float3 vis_off = float3(
            0.5 + norm_off.x * 0.5,
            0.5 + norm_off.y * 0.5,
            saturate(length(offset) / scale)
        );
        return fade(float4(vis_off * cov, cov));
    }

    // 5. Specular rim & inner glow (switches cleanly between Volume and Clear styles)
    float l_len = length(light_dir);
    float2 L = (l_len > 1e-5) ? (light_dir / l_len) : float2(-0.7071, -0.7071);
    float ndotl = dot(-inward, L);
    float rim_band = 1.0 - smoothstep(0.0, max(rim_width, 0.1), depth);
    float glow_band = 1.0 - smoothstep(0.0, max(6.0 * dpi_scale, 1.0), depth);

    // Volume style: balanced diagonal rim catchlights + full 6pt glass bevel glow
    float spec_vol = pow(abs(ndotl), max(spec_power, 0.1));
    float spec_val_vol = rim_band * spec_vol * rim_intensity
        + glow_band * (0.35 + 0.65 * spec_vol) * inner_glow;

    // Clear style: asymmetric top/bottom light hierarchy + 3D Fresnel curvature sheen
    float dir_hierarchy = (ndotl >= 0.0) ? 1.0 : 0.48;
    float spec_dir = pow(abs(ndotl), max(spec_power, 0.1)) * dir_hierarchy;
    float fresnel = pow(1.0 - saturate(n.z), 3.0);
    float glow_band_clear = 1.0 - smoothstep(0.0, max(7.0 * dpi_scale, 1.0), depth);
    float rim_spec_clear = rim_band * (0.12 + 0.88 * spec_dir) * rim_intensity;
    float fresnel_clear = max(fresnel * 0.85, glow_band_clear * 0.45) * (0.28 + 0.72 * spec_dir) * inner_glow;

    float3 spec_rgb = float3(1.0, 1.0, 1.0) * lerp(spec_val_vol, rim_spec_clear + fresnel_clear, style_clear);

    // Debug View 5: Specular highlight only
    if (debug_view == 5u) {
        return fade(float4(saturate(spec_rgb) * cov, cov));
    }

    if (has_capture < 0.5) {
        return fade(float4(0.0, 0.0, 0.0, 0.0));
    }

    // Debug View 1: Raw sharp capture (1:1 aligned)
    if (debug_view == 1u) {
        float2 uv = (cap_origin + p) / max(cap_size, float2(1.0, 1.0));
        float3 raw_col = backdrop_sharp.SampleLevel(linear_clamp, uv, 0).rgb;
        return fade(float4(raw_col * cov, cov));
    }

    // Debug View 2: Pure blurred backdrop (no refraction)
    if (debug_view == 2u) {
        float2 uv = (cap_origin + p) / max(cap_size, float2(1.0, 1.0));
        float3 blur_col = backdrop_blur.SampleLevel(linear_clamp, uv, 0).rgb;
        return fade(float4(blur_col * cov, cov));
    }

    // 6. Final Liquid Glass:
    // Refraction + chromatic dispersion + blur mix
    float ca_scale = ca * (1.0 - t);
    float2 off_r = offset * (1.0 + ca_scale);
    float2 off_g = offset;
    float2 off_b = offset * (1.0 - ca_scale);

    float sharp_w = saturate(sharp_mix * (1.0 - t));
    float r = sampleBackdropAt(p + off_r, sharp_w).r;
    float g = sampleBackdropAt(p + off_g, sharp_w).g;
    float b = sampleBackdropAt(p + off_b, sharp_w).b;
    float3 col = float3(r, g, b);

    // Saturation, brightness & tint:
    // Volume keeps full body presence; Clear tones down dark-bg brightness/tint and adds bright-bg contour.
    float luma = dot(col, float3(0.2126, 0.7152, 0.0722));
    float raw_peak = max(col.r, max(col.g, col.b));
    float bright_bg = smoothstep(0.10, 0.65, luma);
    float adaptive_bright = brightness * lerp(1.0, lerp(0.35, 1.0, bright_bg), style_clear);
    float adaptive_tint_a = saturate(tint.a) * lerp(1.0, lerp(0.45, 1.0, bright_bg), style_clear);

    // Relax over-saturation only on bright high-peak colors (e.g. vivid web logos on white pages)
    // while keeping dark/mid wallpapers at full saturation. Purely per-pixel -> zero ghosting.
    float effective_sat = (legibility_mode < -0.01)
        ? lerp(saturation, min(saturation, 1.05), smoothstep(0.55, 0.92, raw_peak))
        : saturation;

    col = saturate(lerp(float3(luma, luma, luma), col, effective_sat) + adaptive_bright);
    col = lerp(col, tint.rgb, adaptive_tint_a);

    // Optical legibility protection (strictly per-pixel -> zero spatial ghosting or halos):
    // - legibility_mode < 0 (white ink): peak-weighted C1 rational shoulder compression.
    //   Using peak RGB (`max(r,g,b)`) ensures vivid red/blue logos scale in lockstep with
    //   white paper (no neon overexposure), and the wide rational slope preserves gray-on-white
    //   text contrast instead of crushing highlights flat.
    // - legibility_mode > 0 (dark ink): clean airy ice-frost lift on deep black pixels.
    if (legibility_mode < -0.01) {
        float strength = saturate(-legibility_mode);
        float post_luma = dot(col, float3(0.2126, 0.7152, 0.0722));
        float post_peak = max(col.r, max(col.g, col.b));
        float metric = lerp(post_luma, post_peak, 0.85);
        float knee = lerp(0.34, 0.14, strength);
        float ceil_v = lerp(0.86, 0.44, strength);
        if (metric > knee) {
            float r = clamp((ceil_v - knee) / max(1.0 - knee, 1e-4), 0.05, 0.98);
            float a = r / max(1.0 - r, 1e-4);
            float u = (metric - knee) / max(1.0 - knee, 1e-4);
            float mapped = knee + (ceil_v - knee) * (u * (1.0 + a)) / (u + a);
            col *= (mapped / max(metric, 1e-4));
        }
    } else if (legibility_mode > 0.01) {
        float post_luma = dot(col, float3(0.2126, 0.7152, 0.0722));
        float strength = saturate(legibility_mode);
        // Strictly monotonic C1 soft-knee floor lift (df/dx > 0 everywhere):
        // leaves bright/mid wallpapers 100% untouched for crystal refraction, and lifts dark
        // backdrops with chroma-preserving exposure rather than chalky white fog.
        float knee = lerp(0.38, 0.62, strength);
        float floor_luma = lerp(0.30, 0.48, strength);
        float span = max(knee - floor_luma, 0.04);
        float mapped_luma = (post_luma >= knee)
            ? post_luma
            : knee - span * tanh((knee - post_luma) / span);
        float delta = max(mapped_luma - post_luma, 0.0);
        float lift = saturate(delta / max(0.968 - post_luma, 1e-4));
        float3 crystal_lift = saturate(col + delta * float3(0.98, 0.995, 1.02));
        float3 frost_lift = lerp(col, float3(0.95, 0.97, 1.0), lift);
        col = lerp(crystal_lift, frost_lift, 0.25);
    }

    // Top soft sheen. The bar keeps a small value. A menu uses a little more.
    float y_frac = saturate((rel.y + half_size.y) / max(half_size.y * 2.0, 1.0));
    float cur_sheen = saturate(sheen_alpha) * lerp(1.0, lerp(0.50, 1.0, bright_bg), style_clear)
        * (1.0 - smoothstep(0.0, 0.75, y_frac));
    col = lerp(col, float3(1.0, 1.0, 1.0), cur_sheen);

    // Fine grain. Zero on the bar.
    if (noise > 0.001) {
        float2 cell = floor(p);
        float n = frac(sin(dot(cell, float2(12.9898, 78.233))) * 43758.5453);
        col += (n - 0.5) * noise;
    }

    // Subtle white-bg contour (stronger in Clear, very delicate in Volume so bright pages stay crisp)
    float outer_contour = 1.0 - smoothstep(0.0, 2.2 * dpi_scale, depth);
    float white_bg = smoothstep(0.48, 0.92, luma);
    float inner_depth_band = glow_band * (1.0 - rim_band) * smoothstep(0.30, 0.85, luma);
    col *= (1.0 - style_clear * (white_bg * outer_contour * 0.11 + inner_depth_band * 0.04));

    float spec_damp = 1.0 - style_clear * (0.30 * smoothstep(0.68, 1.0, luma));
    col = saturate(col + spec_rgb * spec_damp);

    // Composite premultiplied glass over outer shadow cleanly at the anti-aliased edge
    float out_a = cov + shadow_a * (1.0 - cov);
    return fade(float4(col * cov, out_a));
}

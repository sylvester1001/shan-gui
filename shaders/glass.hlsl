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
    float2 _pad;
};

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

float sdRoundBox(float2 p, float2 b, float r) {
    float2 q = abs(p) - b + r;
    return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
}

// Numerical gradient of SDF (points outward from the shape)
float2 gradSDF(float2 rel, float2 b, float r) {
    const float eps = 0.5;
    float dx = sdRoundBox(rel + float2(eps, 0.0), b, r) - sdRoundBox(rel - float2(eps, 0.0), b, r);
    float dy = sdRoundBox(rel + float2(0.0, eps), b, r) - sdRoundBox(rel - float2(0.0, eps), b, r);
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
    float2 center = win_size * 0.5;
    float2 rel = p - center;
    float d = sdRoundBox(rel, half_size, corner_radius);

    // Anti-aliased coverage (1 inside, 0 outside)
    float cov = saturate(0.5 - d);
    if (cov <= 0.0) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }

    // 1. Depth inside boundary & normalized bezel parameter t in [0, 1]
    float depth = max(-d, 0.0);
    float bezel_safe = max(bezel, 1e-3);
    float t = saturate(depth / bezel_safe);

    // 2. Convex squircle height & derivative dz/d(depth), clamped to [0, 8]
    float dzdd = 0.0;
    if (depth < bezel_safe) {
        const float eps_d = 0.25;
        float d0 = max(depth - eps_d, 0.0);
        float d1 = min(depth + eps_d, bezel_safe);
        float dz = bezel_height * (squircleProf(d1 / bezel_safe) - squircleProf(d0 / bezel_safe));
        dzdd = clamp(dz / max(d1 - d0, 1e-4), 0.0, 8.0);
    }

    // 3. Inward gradient & 3D surface normal
    float2 inward = -gradSDF(rel, half_size, corner_radius);
    float3 n = normalize(float3(-inward * dzdd, 1.0));

    // 4. Snell refraction through surface normal
    float ior_safe = max(ior, 1.0);
    float3 R = refract(float3(0.0, 0.0, -1.0), n, 1.0 / ior_safe);
    float rz = max(abs(R.z), 0.15);
    float2 offset = (R.xy / rz) * thickness * lens_sign;

    // Debug View 3: Normal map (even without capture)
    if (debug_view == 3u) {
        float3 vis_n = n * 0.5 + 0.5;
        return float4(vis_n * cov, cov);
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
        return float4(vis_off * cov, cov);
    }

    if (has_capture < 0.5) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }

    // Debug View 1: Raw sharp capture (1:1 aligned)
    if (debug_view == 1u) {
        float2 uv = (cap_origin + p) / max(cap_size, float2(1.0, 1.0));
        float3 raw_col = backdrop_sharp.SampleLevel(linear_clamp, uv, 0).rgb;
        return float4(raw_col * cov, cov);
    }

    // Debug View 2: Pure blurred backdrop (no refraction)
    if (debug_view == 2u) {
        float2 uv = (cap_origin + p) / max(cap_size, float2(1.0, 1.0));
        float3 blur_col = backdrop_blur.SampleLevel(linear_clamp, uv, 0).rgb;
        return float4(blur_col * cov, cov);
    }

    // 5. Stage 4 Final (debug_view == 0): Edge refraction + chromatic dispersion
    float ca_scale = ca * (1.0 - t);
    float2 off_r = offset * (1.0 + ca_scale);
    float2 off_g = offset;
    float2 off_b = offset * (1.0 - ca_scale);

    // Keep center blurred and bezel sharp so edge refraction reads crisply
    float sharp_w = saturate(sharp_mix * (1.0 - t));
    float r = sampleBackdropAt(p + off_r, sharp_w).r;
    float g = sampleBackdropAt(p + off_g, sharp_w).g;
    float b = sampleBackdropAt(p + off_b, sharp_w).b;
    float3 col = float3(r, g, b);

    return float4(col * cov, cov);
}

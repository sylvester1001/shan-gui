Texture2D<float4> backdrop_sharp : register(t0);
SamplerState linear_clamp : register(s0);

cbuffer GlassParamsCB : register(b0) {
    float2 win_size;
    float2 half_size;
    float2 cap_origin;
    float2 cap_size;
    float corner_radius;
    float has_capture;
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

float4 ps_main(VSOut inp) : SV_Target {
    if (has_capture < 0.5) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }

    float2 p = inp.pos.xy;
    float2 center = win_size * 0.5;
    float d = sdRoundBox(p - center, half_size, corner_radius);

    // Anti-aliased coverage (1 inside, 0 outside)
    float cov = saturate(0.5 - d);

    // Stage 2: direct 1:1 aligned screen capture inside rounded rect (no blur/refraction yet)
    float2 uv = (cap_origin + p) / max(cap_size, float2(1.0, 1.0));
    float3 bg = backdrop_sharp.SampleLevel(linear_clamp, uv, 0).rgb;

    return float4(bg * cov, cov);
}

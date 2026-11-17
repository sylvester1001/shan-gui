Texture2D<float4> src_tex : register(t0);
SamplerState linear_clamp : register(s0);

cbuffer BlurCB : register(b0) {
    float2 texel_step; // (1/src_w * stride, 0) for H-pass, (0, 1/src_h * stride) for V-pass
    float sigma_taps;  // Gaussian sigma measured in tap units (>= 0.35)
    int half_taps;     // Tap radius (e.g. 8 => 17 taps [-8..+8])
};

struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut vs_main(uint vid : SV_VertexID) {
    VSOut o;
    float2 uv = float2((vid << 1) & 2, vid & 2);
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.uv = uv;
    return o;
}

float4 ps_gaussian(VSOut inp) : SV_Target {
    float s = max(sigma_taps, 0.35);
    float inv_2s2 = 0.5 / (s * s);

    float3 acc = src_tex.SampleLevel(linear_clamp, inp.uv, 0).rgb;
    float w_sum = 1.0;

    [loop]
    for (int i = 1; i <= half_taps; i++) {
        float fi = (float)i;
        float w = exp(-(fi * fi) * inv_2s2);
        float2 off = texel_step * fi;
        acc += (src_tex.SampleLevel(linear_clamp, inp.uv + off, 0).rgb
              + src_tex.SampleLevel(linear_clamp, inp.uv - off, 0).rgb) * w;
        w_sum += 2.0 * w;
    }

    return float4(acc / w_sum, 1.0);
}

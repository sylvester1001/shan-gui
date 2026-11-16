Texture2D<float4> src_tex   : register(t0);
Texture2D<float4> sharp_tex : register(t1);
SamplerState linear_clamp : register(s0);

cbuffer BlurCB : register(b0) {
    float2 texel_size; // 1.0 / src_size
    float2 offset;     // x/y: Kawase sampling radius; in ps_mix: y = mix factor [0..1]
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

float4 ps_downsample(VSOut inp) : SV_Target {
    float2 uv = inp.uv;
    float2 d = texel_size * offset;

    float3 sum = src_tex.SampleLevel(linear_clamp, uv, 0).rgb * 4.0;
    sum += src_tex.SampleLevel(linear_clamp, uv - d, 0).rgb;
    sum += src_tex.SampleLevel(linear_clamp, uv + d, 0).rgb;
    sum += src_tex.SampleLevel(linear_clamp, uv + float2(d.x, -d.y), 0).rgb;
    sum += src_tex.SampleLevel(linear_clamp, uv - float2(d.x, -d.y), 0).rgb;

    return float4(sum * 0.125, 1.0);
}

float4 ps_upsample(VSOut inp) : SV_Target {
    float2 uv = inp.uv;
    float2 d = texel_size * offset;

    float3 sum = 0.0;
    sum += src_tex.SampleLevel(linear_clamp, uv + float2(-d.x * 2.0, 0.0), 0).rgb;
    sum += src_tex.SampleLevel(linear_clamp, uv + float2(-d.x, d.y), 0).rgb * 2.0;
    sum += src_tex.SampleLevel(linear_clamp, uv + float2(0.0, d.y * 2.0), 0).rgb;
    sum += src_tex.SampleLevel(linear_clamp, uv + float2(d.x, d.y), 0).rgb * 2.0;
    sum += src_tex.SampleLevel(linear_clamp, uv + float2(d.x * 2.0, 0.0), 0).rgb;
    sum += src_tex.SampleLevel(linear_clamp, uv + float2(d.x, -d.y), 0).rgb * 2.0;
    sum += src_tex.SampleLevel(linear_clamp, uv + float2(0.0, -d.y * 2.0), 0).rgb;
    sum += src_tex.SampleLevel(linear_clamp, uv + float2(-d.x, -d.y), 0).rgb * 2.0;

    return float4(sum / 12.0, 1.0);
}

float4 ps_mix(VSOut inp) : SV_Target {
    float3 b = src_tex.SampleLevel(linear_clamp, inp.uv, 0).rgb;
    float3 s = sharp_tex.SampleLevel(linear_clamp, inp.uv, 0).rgb;
    return float4(lerp(s, b, saturate(offset.y)), 1.0);
}

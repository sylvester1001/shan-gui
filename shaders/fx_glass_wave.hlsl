// Click FX: Liquid-Glass Optical Wavefront with 3D Water-Ripple Refraction
// and Undulating Caustic Rim Illumination.
//
// Features:
// 1. Real 3D liquid-glass ripple refraction using sharp+blurred desktop capture
//    with radial wave-normal displacement, subtle chromatic dispersion, and
//    directional specular/trough shading so the physical ripple reads clearly.
// 2. Organic undulating edge caustic lobes (varying inward depth & brightness
//    along the tab perimeter, matching thick-glass bevel refraction).
// 3. Restrained, translucent silver-white luminescence + whisper-thin wake dust.

struct GlassWaveBurstGpu {
    float4 tab_rect;    // [left, top, right, bottom] in glass-window physical pixels
    float4 tint_rgb_a;  // [r, g, b, tint_strength]
    float2 origin_px;   // Click origin in glass-window physical pixels
    float  progress;    // 0..1 normalized lifetime
    float  age_secs;    // Elapsed seconds since click
    float  max_radius;  // Distance to farthest tab corner + margin, in physical pixels
    float  corner_r;    // Tab corner radius in physical pixels
    float  dpi_scale;   // Display DPI scale
    float  fade_mul;    // Soft cancel multiplier
};

cbuffer FxWaveGlobalCB : register(b0) {
    float2 win_size;
    float2 cap_origin;
    float2 cap_size;
    float  has_capture;
    float  _cb_pad;
};

StructuredBuffer<GlassWaveBurstGpu> bursts : register(t0);
Texture2D<float4> backdrop_sharp : register(t1);
Texture2D<float4> backdrop_blur  : register(t2);
SamplerState linear_clamp : register(s0);

struct VSOut {
    float4 pos       : SV_Position;
    float4 tab_rect  : TEXCOORD0;
    float4 tint      : TEXCOORD1;
    float4 wave_meta : TEXCOORD2; // x=origin_x, y=origin_y, z=progress, w=age_secs
    float4 geom_meta : TEXCOORD3; // x=max_radius, y=corner_r, z=dpi_scale, w=fade_mul
};

VSOut vs_main(uint vid : SV_VertexID, uint iid : SV_InstanceID) {
    static const float2 CORNERS[6] = {
        float2(0.0, 0.0),
        float2(1.0, 0.0),
        float2(0.0, 1.0),
        float2(0.0, 1.0),
        float2(1.0, 0.0),
        float2(1.0, 1.0),
    };

    GlassWaveBurstGpu b = bursts[iid];
    float2 c = CORNERS[vid];

    float2 pad = float2(2.0, 2.0);
    float2 world_px = lerp(b.tab_rect.xy - pad, b.tab_rect.zw + pad, c);
    float2 ndc = (world_px / max(win_size, float2(1.0, 1.0))) * float2(2.0, -2.0) + float2(-1.0, 1.0);

    VSOut o;
    o.pos = float4(ndc, 0.0, 1.0);
    o.tab_rect = b.tab_rect;
    o.tint = b.tint_rgb_a;
    o.wave_meta = float4(b.origin_px, b.progress, b.age_secs);
    o.geom_meta = float4(b.max_radius, b.corner_r, b.dpi_scale, b.fade_mul);
    return o;
}

float sdRoundedBox(float2 p, float2 half_ext, float r) {
    float rr = min(r, min(half_ext.x, half_ext.y));
    float2 q = abs(p) - half_ext + rr;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - rr;
}

uint pcgHash(uint v) {
    uint state = v * 747796405u + 2891336453u;
    uint word = ((state >> ((state >> 28u) + 4u)) ^ state) * 277803737u;
    return (word >> 22u) ^ word;
}

float hash21(uint2 p) {
    uint h = pcgHash(p.x ^ pcgHash(p.y * 1664525u + 1013904223u));
    return float(h & 0x00FFFFFFu) * (1.0 / 16777216.0);
}

float vnoise(float2 x) {
    float2 i = floor(x);
    float2 f = frac(x);
    float2 u = f * f * (3.0 - 2.0 * f);

    uint2 ui = uint2(i + 32768.0);
    float a = hash21(ui + uint2(0u, 0u));
    float b = hash21(ui + uint2(1u, 0u));
    float c = hash21(ui + uint2(0u, 1u));
    float d = hash21(ui + uint2(1u, 1u));

    return lerp(lerp(a, b, u.x), lerp(c, d, u.x), u.y);
}

float fbm2(float2 p) {
    float v = 0.0;
    float amp = 0.56;
    for (int i = 0; i < 3; ++i) {
        v += amp * vnoise(p);
        p = float2(p.x * 1.58 - p.y * 1.12, p.x * 1.12 + p.y * 1.58) + float2(5.7, 11.3);
        amp *= 0.46;
    }
    return v;
}

float3 sampleBackdrop(float2 p_px, float sharp_mix) {
    float2 uv = (cap_origin + p_px) / max(cap_size, float2(1.0, 1.0));
    float3 blur_c = backdrop_blur.SampleLevel(linear_clamp, uv, 0).rgb;
    if (sharp_mix <= 0.001) {
        return blur_c;
    }
    float3 sharp_c = backdrop_sharp.SampleLevel(linear_clamp, uv, 0).rgb;
    return lerp(blur_c, sharp_c, sharp_mix);
}

// Whisper-thin, ultra-sparse micro-starlight glints in the inner wake (~10% presence).
float evalSubtleWakeDust(float2 pos_px, float2 rad_dir, float age_secs, float wake_mask, float dpi) {
    if (wake_mask <= 0.01) {
        return 0.0;
    }
    float cell = 9.0 * dpi;
    float2 sp = pos_px - rad_dir * (age_secs * 22.0 * dpi);
    float2 g = sp / cell;
    uint2 cid = uint2(floor(g) + 32768.0);
    float2 f = frac(g);

    float h_exist = hash21(cid ^ uint2(0x9E3779B9u, 0x85EBCA6Bu));
    if (h_exist > 0.14) {
        return 0.0;
    }
    float h_x = hash21(cid ^ uint2(0xC2B2AE35u, 0x27D4EB2Fu));
    float h_y = hash21(cid ^ uint2(0x165667B1u, 0xD3A2646Cu));
    float h_p = hash21(cid ^ uint2(0x517CC1B7u, 0x94D049BBu));

    float2 center = float2(0.24 + 0.52 * h_x, 0.24 + 0.52 * h_y);
    float d = length((f - center) * cell);
    float r = lerp(0.42, 0.78, h_p) * dpi;
    float dot_val = smoothstep(r + 0.50, max(r - 0.22, 0.0), d);
    float twinkle = 0.55 + 0.45 * sin(age_secs * (9.0 + h_p * 10.0) + h_p * 6.283);
    return dot_val * twinkle * wake_mask;
}

float4 ps_main(VSOut inp) : SV_Target {
    float2 origin_px  = inp.wave_meta.xy;
    float  progress   = saturate(inp.wave_meta.z);
    float  age_secs   = inp.wave_meta.w;
    float  max_radius = max(inp.geom_meta.x, 1.0);
    float  corner_r   = inp.geom_meta.y;
    float  dpi        = max(inp.geom_meta.z, 1.0);
    float  fade_mul   = inp.geom_meta.w;

    float2 tab_min    = inp.tab_rect.xy;
    float2 tab_max    = inp.tab_rect.zw;
    float2 tab_size   = max(tab_max - tab_min, float2(1.0, 1.0));
    float2 tab_center = 0.5 * (tab_min + tab_max);
    float2 tab_half   = 0.5 * tab_size;

    float d_tab = sdRoundedBox(inp.pos.xy - tab_center, tab_half, corner_r);
    float tab_mask = saturate(0.5 - d_tab);
    if (tab_mask <= 0.001 || fade_mul <= 0.002) {
        discard;
    }

    float2 uv = saturate((inp.pos.xy - tab_min) / tab_size);
    float inner_dist = max(-d_tab, 0.0);
    float click_seed = frac(dot(origin_px, float2(0.0173, 0.0317))) * 6.28318;

    // -------------------------------------------------------------------------
    // 1. Expanding silky liquid-glass wavefront ring
    // -------------------------------------------------------------------------
    float t_wave = saturate(progress / 0.78);
    float r_ease = 1.0 - pow(1.0 - t_wave, 2.35);
    float wave_r = r_ease * max_radius;

    float2 rel_o = inp.pos.xy - origin_px;
    float2 metric_o = float2(rel_o.x / 1.16, rel_o.y);
    float dist = length(metric_o);
    float2 rad_dir = (dist > 1e-3) ? (rel_o / max(length(rel_o), 1e-3)) : float2(1.0, 0.0);
    float dr = dist - wave_r;

    float ring_env = smoothstep(0.0, 0.055, progress)
                   * smoothstep(0.92, 0.56, progress)
                   * fade_mul;

    // Wavefront width & organic Gaussian surface profile (like a water ripple dome).
    float ring_w = lerp(8.0, 14.5, r_ease) * dpi;
    float u_ring = dr / max(ring_w, 1.0);
    float wave_band = exp(-(u_ring * u_ring) * 0.5);

    // Physical surface slope (derivative of Gaussian dome):
    // positive on leading slope, zero at crest, negative on trailing slope.
    float wave_slope = -u_ring * exp(-(u_ring * u_ring) * 0.55);

    // Tight optical caustic spine right along the crest.
    float crest_w = ring_w * 0.30;
    float u_crest = dr / max(crest_w, 1.0);
    float wave_crest = exp(-(u_crest * u_crest) * 0.5);

    // Subtle secondary trailing ripple echo (gives authentic liquid water-ring feel).
    float dr2 = dr + ring_w * 1.45;
    float u2 = dr2 / max(ring_w * 0.65, 1.0);
    float ripple_echo = exp(-(u2 * u2) * 0.5) * 0.28;
    float echo_slope  = -u2 * exp(-(u2 * u2) * 0.65) * 0.32;

    float total_slope = wave_slope + echo_slope;
    float total_wave_zone = saturate(wave_band + ripple_echo);

    // -------------------------------------------------------------------------
    // 2. Real 3D Liquid-Glass Water-Ripple Refraction (clearly visible!)
    // -------------------------------------------------------------------------
    float3 refract_rgb = float3(0.0, 0.0, 0.0);
    float  refract_a   = 0.0;
    // Directional 3D specular & shadow trough across the curved ripple surface.
    float3 wave_normal = normalize(float3(-rad_dir * total_slope * 2.2, 1.0));
    float3 light_dir   = normalize(float3(-0.42, -0.78, 0.46));
    float  ndotl       = dot(wave_normal, light_dir);
    // Bright caustic glint on the lit side of the ripple dome, delicate depth dip on the shadowed side.
    float  caustic_spec = pow(saturate(ndotl * 1.15 - 0.15), 3.0) * total_wave_zone;
    float  trough_shade = saturate(-total_slope * 0.85) * total_wave_zone;

    if (has_capture > 0.5 && total_wave_zone * ring_env > 0.008) {
        // Strong curved-lens displacement on SHARP+BLUR backdrop so background visibly ripples!
        float2 disp = rad_dir * total_slope * (28.0 * dpi) * ring_env;
        float sharp_w = saturate(0.68 * wave_band + 0.35 * ripple_echo);

        // Subtle glass prismatic chromatic dispersion across the curved water ripple.
        float rr = sampleBackdrop(inp.pos.xy + disp * 1.18, sharp_w).r;
        float rg = sampleBackdrop(inp.pos.xy + disp,        sharp_w).g;
        float rb = sampleBackdrop(inp.pos.xy + disp * 0.82, sharp_w).b;

        // Subtle refractive contrast: lit slope slightly brighter, shadowed trough slightly deeper.
        float3 refr = float3(rr, rg, rb);
        refr = refr * (1.0 + caustic_spec * 0.22 - trough_shade * 0.14);
        refract_rgb = saturate(refr);
        refract_a = saturate(total_wave_zone * 0.80 * ring_env);
    }

    // -------------------------------------------------------------------------
    // 3. Undulating Organic Edge Caustic Lobes (1:1 with glass-bevel reference!)
    // -------------------------------------------------------------------------
    // Perimeter-aware coordinates so the edge glow swells inward in smooth liquid lobes
    // and pinches thin in troughs — never a rigid uniform border stripe.
    float aspect = clamp(tab_size.x / max(tab_size.y, 1.0), 1.0, 5.5);
    float2 edge_p = float2(uv.x * (2.2 + aspect * 0.85), uv.y * 2.4);

    // Combine organic FBM + traveling harmonic waves so edge lobes visibly ripple & breathe.
    float n_edge = fbm2(edge_p + float2(-age_secs * 1.35 + click_seed, age_secs * 0.75));
    float h_w1   = sin(edge_p.x * 3.1 - age_secs * 5.2 + edge_p.y * 2.3 + click_seed);
    float h_w2   = cos(edge_p.x * 5.4 + age_secs * 3.6 - edge_p.y * 3.8 + click_seed * 1.7);
    float lobe_raw = saturate(0.50 + 0.28 * h_w1 + 0.16 * h_w2) * 0.62 + n_edge * 0.38;
    float lobe = smoothstep(0.20, 0.86, lobe_raw);

    // Undulating inward penetration depth: pinches crisp (~2.2px) in troughs, swells plush (~13.5px) in lobes!
    float rim_depth = lerp(2.2, 13.5, lobe) * dpi;
    float rim_plush = exp(-inner_dist / max(rim_depth, 1.0));

    // Crisp 1.2px beveled glass edge line (also varies gently in brightness with the caustic waves).
    float rim_stroke = exp(-inner_dist / (1.25 * dpi));

    // Wave-to-edge coupling: ignites where the expanding ripple reaches the perimeter,
    // then leaves undulating refractive caustics glowing along the beveled edges as it exhales.
    float hit_w = 20.0 * dpi;
    float rim_hit = exp(-(dr * dr) / (2.0 * hit_w * hit_w));
    float swept = smoothstep(wave_r + 14.0 * dpi, wave_r - 22.0 * dpi, dist);
    float afterglow_env = smoothstep(0.0, 0.14, progress)
                        * smoothstep(1.0, 0.58, progress)
                        * fade_mul;

    // Modulate edge brightness by the undulating caustic lobes (thick lobes glow warmer/richer,
    // pinched troughs stay delicate & dark so the edge reads as refracted glass light).
    float lobe_bright = lerp(0.24, 1.25, lobe);
    float border_lit = saturate(rim_hit * 0.68 * ring_env + swept * 0.34 * afterglow_env) * lerp(0.45, 1.15, lobe);
    float plush_lit  = saturate(rim_hit * 0.36 * ring_env + swept * 0.24 * afterglow_env) * lobe_bright;

    // -------------------------------------------------------------------------
    // 4. Whisper-thin micro-starlight dust in the inner wake
    // -------------------------------------------------------------------------
    float wake_dust_band = smoothstep(-36.0 * dpi, -10.0 * dpi, dr)
                         * smoothstep(2.0 * dpi, -6.0 * dpi, dr)
                         * ring_env;
    float dust = evalSubtleWakeDust(inp.pos.xy, rad_dir, age_secs, wake_dust_band, dpi);

    // -------------------------------------------------------------------------
    // 5. Restrained, glassy luminescence (translucent & refined — never overbright!)
    // -------------------------------------------------------------------------
    float3 base_tint  = inp.tint.rgb;
    float3 core_white = float3(1.0, 1.0, 1.0);

    // Wavefront light: keep translucent so the real 3D glass refraction shines through!
    float3 wave_light =
        base_tint  * ((wave_band * 0.11 + ripple_echo * 0.08) * ring_env)
      + core_white * ((wave_crest * 0.14 + caustic_spec * 0.16) * ring_env);

    // Undulating beveled rim caustics: velvety, organic, restrained luminance.
    float3 rim_light =
        core_white * (rim_stroke * border_lit * 0.34)
      + base_tint  * (rim_plush  * plush_lit  * 0.22);

    float3 dust_light = core_white * (dust * 0.18);

    // Premultiplied (ONE, INV_SRC_ALPHA) with alpha preserved:
    // - `refract_a` smoothly replaces the underlying glass pixel with the curved-lens
    //   displaced desktop sample right on the moving ripple dome.
    // - Subtle trough darkening (`trough_a`) adds tactile 3D glass wave relief even on flat backgrounds.
    // - Restrained luminous caustics add translucent glass gleam without whiteout.
    float trough_a = trough_shade * 0.10 * ring_env;
    float out_a = saturate(refract_a + trough_a * (1.0 - refract_a)) * tab_mask;
    float3 out_rgb = (refract_rgb * refract_a + wave_light + rim_light + dust_light) * tab_mask;

    return float4(out_rgb, out_a);
}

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
    float  dark_mode;
    float4 glass_tint;
    float  glass_saturation;
    float  glass_brightness;
    float  glass_legibility;
    float  glass_style_clear;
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
    float2 q_min = b.tab_rect.xy - pad;
    float2 q_max = b.tab_rect.zw + pad;
    if (b.corner_r < -0.5) {
        // Borderless compact-icon ripple: shade only a tight local quad around origin_px,
        // still clipped to the live glass pill (`b.tab_rect`).
        float reach = b.max_radius + 20.0 * max(b.dpi_scale, 1.0);
        q_min = max(q_min, b.origin_px - reach);
        q_max = min(q_max, b.origin_px + reach);
    }
    float2 world_px = lerp(q_min, q_max, c);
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

float3 sampleBackdrop(float2 p_px, float sharp_mix) {
    float2 uv = (cap_origin + p_px) / max(cap_size, float2(1.0, 1.0));
    float3 blur_c = backdrop_blur.SampleLevel(linear_clamp, uv, 0).rgb;
    if (sharp_mix <= 0.001) {
        return blur_c;
    }
    float3 sharp_c = backdrop_sharp.SampleLevel(linear_clamp, uv, 0).rgb;
    return lerp(blur_c, sharp_c, sharp_mix);
}

// Matches `shaders/glass.hlsl`'s Dark Smoked optical grading so the refracted water dome
// bends the obsidian glass itself instead of punching a raw un-smoked bright hole through it.
float3 gradeDarkGlass(float3 col) {
    float luma = dot(col, float3(0.2126, 0.7152, 0.0722));
    float bright_bg = smoothstep(0.10, 0.65, luma);
    float adaptive_bright = glass_brightness * lerp(1.0, lerp(0.35, 1.0, bright_bg), glass_style_clear);
    float adaptive_tint_a = saturate(glass_tint.a) * lerp(1.0, lerp(0.45, 1.0, bright_bg), glass_style_clear);

    col = saturate(lerp(float3(luma, luma, luma), col, glass_saturation) + adaptive_bright);
    // Keep the moving wave dome ~12% more optically translucent than resting glass
    // so curved-lens refraction reads cleanly while staying unmistakably obsidian.
    col = lerp(col, glass_tint.rgb, adaptive_tint_a * 0.88);

    float post_luma = dot(col, float3(0.2126, 0.7152, 0.0722));
    if (glass_legibility < -0.01) {
        float strength = saturate(-glass_legibility);
        float knee = lerp(0.76, 0.22, strength);
        float ceil_luma = lerp(0.84, 0.48, strength);
        float span = max(ceil_luma - knee, 0.04);
        float mapped_luma = (post_luma <= knee)
            ? post_luma
            : knee + span * tanh((post_luma - knee) / span);
        float scale = (post_luma > 1e-4) ? (mapped_luma / post_luma) : 1.0;
        col *= scale;
    }
    return saturate(col);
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

    bool   borderless   = (corner_r < -0.5);
    float  eff_corner_r = borderless ? (-corner_r) : corner_r;
    float  d_tab        = sdRoundedBox(inp.pos.xy - tab_center, tab_half, eff_corner_r);
    float  tab_mask     = saturate(0.5 - d_tab);
    if (tab_mask <= 0.001 || fade_mul <= 0.002) {
        discard;
    }

    float2 uv = saturate((inp.pos.xy - tab_min) / tab_size);
    float inner_dist = max(-d_tab, 0.0);
    float click_seed = frac(dot(origin_px, float2(0.0173, 0.0317))) * 6.28318;

    // -------------------------------------------------------------------------
    // 1. Expanding silky liquid-glass wavefront ring
    // -------------------------------------------------------------------------
    float t_wave = saturate(progress / 0.90);
    float r_ease = 1.0 - pow(1.0 - t_wave, 2.25);
    float wave_r = r_ease * max_radius;

    float2 rel_o = inp.pos.xy - origin_px;
    float2 metric_o = borderless ? rel_o : float2(rel_o.x / 1.16, rel_o.y);
    float dist = length(metric_o);
    float2 rad_dir = (dist > 1e-3) ? (rel_o / max(length(rel_o), 1e-3)) : float2(1.0, 0.0);
    float dr = dist - wave_r;

    // In borderless compact-icon mode, smoothly dissolve before `max_radius` so the ripple
    // remains compact and restrained on the glass surface with zero hard outer boundary.
    float radial_env = borderless ? smoothstep(max_radius, max_radius * 0.36, dist) : 1.0;
    if (radial_env <= 0.002) {
        discard;
    }

    float ring_env = smoothstep(0.0, 0.055, progress)
                   * smoothstep(0.96, borderless ? 0.52 : 0.62, progress)
                   * fade_mul
                   * radial_env;

    // Wavefront width & organic Gaussian surface profile (like a water ripple dome).
    float ring_w = (borderless ? lerp(5.2, 9.5, r_ease) : lerp(8.0, 14.5, r_ease)) * dpi;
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
    float  is_dark     = saturate(dark_mode);
    float3 refract_rgb = float3(0.0, 0.0, 0.0);
    float  refract_a   = 0.0;
    // Directional 3D specular & shadow trough across the curved ripple surface.
    float3 wave_normal = normalize(float3(-rad_dir * total_slope * 2.2, 1.0));
    float3 light_dir   = normalize(float3(-0.42, -0.78, 0.46));
    float  ndotl       = dot(wave_normal, light_dir);
    // Bright caustic glint on the lit side of the ripple dome, delicate depth dip on the shadowed side.
    float  caustic_spec = pow(saturate(ndotl * 1.15 - 0.15), 3.0) * total_wave_zone;
    // Tight glossy wet-meniscus catchlight for obsidian liquid surface relief in Dark mode.
    float  wet_meniscus = pow(saturate(ndotl * 1.18 - 0.22), 5.5) * total_wave_zone;
    float  trough_shade = saturate(-total_slope * 0.85) * total_wave_zone;

    if (has_capture > 0.5 && total_wave_zone * ring_env > 0.008) {
        // Strong curved-lens displacement on SHARP+BLUR backdrop so background visibly ripples!
        float disp_px   = lerp(28.0, 35.0, is_dark) * (borderless ? 0.65 : 1.0);
        float ca_spread = lerp(0.18, 0.24, is_dark);
        float2 disp = rad_dir * total_slope * (disp_px * dpi) * ring_env;
        float sharp_w = saturate(
            lerp(0.68, 0.78, is_dark) * wave_band
          + lerp(0.35, 0.44, is_dark) * ripple_echo
        );

        // Subtle glass prismatic chromatic dispersion across the curved water ripple.
        float rr = sampleBackdrop(inp.pos.xy + disp * (1.0 + ca_spread), sharp_w).r;
        float rg = sampleBackdrop(inp.pos.xy + disp,                     sharp_w).g;
        float rb = sampleBackdrop(inp.pos.xy + disp * (1.0 - ca_spread), sharp_w).b;

        // Refractive contrast: lit slope brighter, shadowed trough deeper;
        // Dark mode grades through the same smoked obsidian glass medium first.
        float3 refr = float3(rr, rg, rb);
        if (is_dark > 0.5) {
            refr = gradeDarkGlass(refr);
            refr = refr * (1.0 + caustic_spec * 0.32 + wet_meniscus * 0.48 - trough_shade * 0.40);
        } else {
            refr = refr * (1.0 + caustic_spec * 0.22 - trough_shade * 0.14);
        }
        refract_rgb = saturate(refr);
        refract_a = saturate(total_wave_zone * lerp(0.80, 0.88, is_dark) * (borderless ? 0.72 : 1.0) * ring_env);
    }

    // -------------------------------------------------------------------------
    // 3. Clean, Broad Undulating Edge Caustics (serene glass-bevel swells)
    // -------------------------------------------------------------------------
    // Use 2 broad low-frequency harmonic swells (~1.5 gentle lobes across the tab,
    // zero high-frequency noisy lumps) so the edge stays crystal-clean on a compact tab.
    float s1 = sin(uv.x * 4.6 - age_secs * 2.5 + uv.y * 1.5 + click_seed);
    float s2 = cos(uv.x * 7.2 + age_secs * 1.7 - uv.y * 2.2 + click_seed * 1.4);
    float lobe_raw = saturate(0.54 + 0.30 * s1 + 0.14 * s2);
    float lobe = smoothstep(0.18, 0.88, lobe_raw);

    // Gentle inward penetration depth (slightly tighter on Dark Smoked obsidian so the
    // traveling tab bevel gleam stays crisp and liquid instead of milky).
    float rim_depth = lerp(lerp(2.4, 8.5, lobe), lerp(1.8, 5.8, lobe), is_dark) * dpi;
    float rim_plush = exp(-inner_dist / max(rim_depth, 1.0));

    // Soft glass-chamfer highlight (broken by caustic troughs so it never forms a rigid outline).
    float rim_chamfer = exp(-inner_dist / (1.8 * dpi));

    // Pure traveling local wake along the border: ignites only as the wave brushes past
    // and fades away immediately behind the passing crest (zero static full-box retention).
    float edge_sigma = (dr > 0.0) ? (12.0 * dpi) : (32.0 * dpi);
    float edge_env = smoothstep(0.0, 0.05, progress)
                   * smoothstep(1.0, 0.72, progress)
                   * fade_mul;
    float traveling_edge = exp(-(dr * dr) / (2.0 * edge_sigma * edge_sigma)) * edge_env;

    // Smooth modulation by broad caustic swells (zero floor in troughs -> fluid broken light).
    float lobe_peak = pow(lobe, 1.45);
    float border_lit = traveling_edge * lobe_peak * 0.90;
    float plush_lit  = traveling_edge * lerp(0.14, 1.15, lobe);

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

    // Clear/Frost: translucent glass wavefront light over bright refractive backdrop.
    float3 wave_light_clear =
        base_tint  * ((wave_band * 0.11 + ripple_echo * 0.08) * ring_env)
      + core_white * ((wave_crest * 0.14 + caustic_spec * 0.16) * ring_env);

    // Dark Smoked: tame wide white wash so the curved obsidian water refraction leads,
    // keeping a subtle cool-silver ridge + directional glossy wet-meniscus gleam.
    float3 wave_light_dark =
        base_tint  * ((wave_band * 0.024 + ripple_echo * 0.030 + wave_crest * 0.055) * ring_env)
      + core_white * ((caustic_spec * 0.055 + wet_meniscus * 0.135) * ring_env);

    float3 wave_light = lerp(wave_light_clear, wave_light_dark, is_dark) * (borderless ? 0.70 : 1.0);

    // Subtle localized radial contact bloom right under the pressed icon on touchdown.
    float3 touch_bloom = float3(0.0, 0.0, 0.0);
    if (borderless) {
        float touch_r = 18.0 * dpi;
        float touch_spot = exp(-(dist * dist) / (2.0 * touch_r * touch_r));
        float touch_env = smoothstep(0.0, 0.07, progress)
                        * smoothstep(0.42, 0.08, progress)
                        * fade_mul;
        touch_bloom = base_tint * (touch_spot * touch_env * lerp(0.11, 0.06, is_dark));
    }

    // Broad, clean traveling rim caustics: disabled in borderless mode so no box outline appears.
    float3 rim_light = borderless
        ? float3(0.0, 0.0, 0.0)
        : (core_white * (rim_chamfer * border_lit * lerp(0.18, 0.135, is_dark))
         + base_tint  * (rim_plush   * plush_lit  * lerp(0.20, 0.085, is_dark)));

    float3 dust_light = core_white * (dust * lerp(0.18, 0.11, is_dark) * (borderless ? 0.45 : 1.0));

    // Premultiplied (ONE, INV_SRC_ALPHA) with alpha preserved:
    // - `refract_a` smoothly replaces the underlying glass pixel with the curved-lens
    //   displaced desktop sample right on the moving ripple dome.
    // - Deeper trough darkening in Dark adds tactile 3D obsidian wave relief even on dark walls.
    // - Restrained luminous caustics add translucent glass gleam without whiteout.
    float trough_a = trough_shade * lerp(0.10, 0.26, is_dark) * (borderless ? 0.65 : 1.0) * ring_env;
    float out_a = saturate(refract_a + trough_a * (1.0 - refract_a)) * tab_mask;
    float3 out_rgb = (refract_rgb * refract_a + wave_light + touch_bloom + rim_light + dust_light) * tab_mask;

    return float4(out_rgb, out_a);
}

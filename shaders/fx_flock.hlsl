// Click FX: Sub-pixel cellular micro-grain migrating stream with whole-tab linkage.
//
// Uses 3 parallax layers of continuous floating-point micro-cells so every single
// silver-white grain glides with silky sub-pixel anti-aliasing along curved
// streamlines (zero integer-grid snapping, zero solid-white washout).

struct FlockBurstGpu {
    float4 tab_rect;   // [left, top, right, bottom] in glass-window physical pixels
    float2 click_px;   // Click position in glass-window physical pixels
    float  progress;   // Normalized 0..1 progress
    float  age_secs;   // Elapsed seconds since click
    float  corner_r;   // Tab corner radius in physical pixels
    float  dpi_scale;  // Display DPI scale
    float  seed;       // Per-click random seed
    float  fade_mul;   // Overall multiplier (used for drag-cancel soft fade)
};

cbuffer FxGlobalCB : register(b0) {
    float2 win_size;
    float2 _cb_pad;
};

StructuredBuffer<FlockBurstGpu> bursts : register(t0);

struct VSOut {
    float4 pos      : SV_Position;
    float4 tab_rect : TEXCOORD0;
    float4 timing   : TEXCOORD1; // x=progress, y=age_secs, z=corner_r, w=dpi_scale
    float4 meta     : TEXCOORD2; // x=seed, y=fade_mul, z=click_u, w=click_v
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

    FlockBurstGpu b = bursts[iid];
    float2 c = CORNERS[vid];

    float2 pad = float2(2.0, 2.0);
    float2 min_p = b.tab_rect.xy - pad;
    float2 max_p = b.tab_rect.zw + pad;
    if (b.corner_r < -0.5) {
        float reach = 58.0 * max(b.dpi_scale, 1.0);
        min_p = max(min_p, b.click_px - reach);
        max_p = min(max_p, b.click_px + reach);
    }
    float2 world_px = lerp(min_p, max_p, c);

    float2 ndc = (world_px / max(win_size, float2(1.0, 1.0))) * float2(2.0, -2.0) + float2(-1.0, 1.0);
    float2 tab_size = max(b.tab_rect.zw - b.tab_rect.xy, float2(1.0, 1.0));
    float2 click_meta = (b.corner_r < -0.5)
        ? b.click_px
        : saturate((b.click_px - b.tab_rect.xy) / tab_size);

    VSOut o;
    o.pos = float4(ndc, 0.0, 1.0);
    o.tab_rect = b.tab_rect;
    o.timing = float4(b.progress, b.age_secs, b.corner_r, b.dpi_scale);
    o.meta = float4(b.seed, b.fade_mul, click_meta.x, click_meta.y);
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

float fbm(float2 p) {
    float v = 0.0;
    float amp = 0.55;
    for (int i = 0; i < 3; ++i) {
        v += amp * vnoise(p);
        p = float2(p.x * 1.62 - p.y * 1.18, p.x * 1.18 + p.y * 1.62) + float2(7.3, 13.1);
        amp *= 0.48;
    }
    return v;
}

// Evaluates one parallax layer of continuous sub-pixel micro-grains flowing along a
// smooth undulating streamline. Each grain stays strictly inside its micro-cell so
// motion is 100% sub-pixel smooth with zero grid snapping or neighbor search.
float evalGrainLayer(
    float2 pos_px,
    float  age_secs,
    float  speed_px,
    float2 cell_px,
    float  wave_amp_px,
    float  wave_freq,
    float  wave_phase,
    float  density,
    float  r_min_px,
    float  r_max_px,
    float  stretch_base,
    uint   layer_salt
) {
    if (density <= 0.01) {
        return 0.0;
    }

    // Advect continuously in floating-point pixel space along a traveling wave streamline.
    float flow_x = pos_px.x - age_secs * speed_px;
    float phase  = flow_x * wave_freq + wave_phase;
    float dy     = sin(phase) * wave_amp_px;
    float slope  = cos(phase) * wave_amp_px * wave_freq;
    float2 sp    = float2(flow_x, pos_px.y - dy);

    float2 g = sp / cell_px;
    float2 cell_f = floor(g);
    float2 f = frac(g);

    uint2 cid = uint2(cell_f + 32768.0) ^ uint2(layer_salt, layer_salt * 1664525u + 1013904223u);
    float h_exist = hash21(cid ^ uint2(0x9E3779B9u, 0x85EBCA6Bu));
    float h_x     = hash21(cid ^ uint2(0xC2B2AE35u, 0x27D4EB2Fu));
    float h_y     = hash21(cid ^ uint2(0x165667B1u, 0xD3A2646Cu));
    float h_size  = hash21(cid ^ uint2(0x517CC1B7u, 0x94D049BBu));

    // Stochastic stipple gate: higher local density lights a higher fraction of cells.
    float alive = smoothstep(density + 0.04, max(density - 0.06, 0.0), h_exist);
    if (alive <= 0.001) {
        return 0.0;
    }

    // Keep grain center padded from cell edges so micro-streaks never clip.
    float2 center = float2(0.32 + 0.36 * h_x, 0.30 + 0.40 * h_y);
    float2 delta_px = (f - center) * cell_px;

    // Align subtle aerodynamic micro-streak along the streamline tangent.
    float2 tang = normalize(float2(1.0, slope));
    float2 perp = float2(-tang.y, tang.x);
    float along  = dot(delta_px, tang);
    float across = dot(delta_px, perp);

    float r = lerp(r_min_px, r_max_px, h_size);
    float stretch = stretch_base * lerp(0.88, 1.18, h_size);
    float d = length(float2(along / stretch, across));

    // Crisp sub-pixel anti-aliased grain core + tiny pinpoint highlight.
    float core = smoothstep(r + 0.55, max(r - 0.35, 0.0), d);
    float glint = exp(-(d * d) / max(r * r * 1.6, 0.20)) * 0.42;
    float shimmer = 0.72 + 0.28 * sin(age_secs * (15.0 + h_size * 14.0) + h_x * 6.283);

    return saturate(core + glint) * alive * shimmer;
}

float4 ps_main(VSOut inp) : SV_Target {
    float progress  = saturate(inp.timing.x);
    float age_secs  = inp.timing.y;
    float corner_r  = inp.timing.z;
    float dpi       = max(inp.timing.w, 1.0);
    float seed      = inp.meta.x;
    float fade_mul  = inp.meta.y;

    float2 tab_min    = inp.tab_rect.xy;
    float2 tab_max    = inp.tab_rect.zw;
    float2 tab_size   = max(tab_max - tab_min, float2(1.0, 1.0));
    float2 tab_center = 0.5 * (tab_min + tab_max);
    float2 tab_half   = 0.5 * tab_size;

    bool  borderless   = (corner_r < -0.5);
    float eff_corner_r = borderless ? (-corner_r) : corner_r;
    float d_tab = sdRoundedBox(inp.pos.xy - tab_center, tab_half, eff_corner_r);
    float tab_mask = saturate(0.5 - d_tab);
    if (tab_mask <= 0.001 || fade_mul <= 0.002) {
        discard;
    }

    float2 uv = saturate((inp.pos.xy - tab_min) / tab_size);
    float inner_dist = max(-d_tab, 0.0);

    // Snappy entrance, decisive clean fade-out as the stream exits the right edge.
    float env_in  = smoothstep(0.0, 0.07, progress);
    float env_out = smoothstep(1.0, borderless ? 0.62 : 0.72, progress);
    float master  = env_in * env_out * fade_mul;
    if (master <= 0.002) {
        discard;
    }

    // Borderless compact-icon mode: localized circular micro-grain bloom around click_px,
    // strictly clipped to the glass pill with zero rectangular box outline.
    if (borderless) {
        float2 click_px = inp.meta.zw;
        float  max_r    = 52.0 * dpi;
        float2 rel      = inp.pos.xy - click_px;
        float  dist     = length(rel);
        float  rad_env  = smoothstep(max_r, max_r * 0.28, dist);
        if (rad_env <= 0.002) {
            discard;
        }
        float r_ease   = 1.0 - pow(1.0 - progress, 2.0);
        float wave_r   = r_ease * max_r;
        float dr       = dist - wave_r;
        float ring_sig = (dr > 0.0) ? (9.0 * dpi) : (16.0 * dpi);
        float ring     = exp(-(dr * dr) / (2.0 * ring_sig * ring_sig));
        float density  = saturate((ring * 0.85 + 0.15 * exp(-(dist * dist) / (2.0 * 18.0 * dpi * 18.0 * dpi))) * master * rad_env);

        float2 local_p = rel + float2(max_r, max_r);
        float base_phase = seed * 6.28318;
        float g1 = evalGrainLayer(local_p, age_secs, 150.0 * dpi, float2(6.0, 4.4) * dpi, 2.2 * dpi, 0.052 / dpi, base_phase, density * 0.78, 0.48 * dpi, 0.84 * dpi, 1.45, 0x11A3u);
        float g2 = evalGrainLayer(local_p + float2(2.3, 1.7) * dpi, age_secs, 95.0 * dpi, float2(4.6, 3.6) * dpi, 2.6 * dpi, 0.068 / dpi, base_phase * 1.7 + 1.4, density * 0.62, 0.40 * dpi, 0.70 * dpi, 1.30, 0x59F1u);
        float grain = saturate(g1 * 0.92 + g2 * 0.68);

        float soft_glow = pow(saturate(ring * master * rad_env), 2.2) * 0.10;
        float3 silver_col = lerp(float3(0.84, 0.91, 1.0), float3(1.0, 1.0, 1.0), grain);
        float3 out_rgb = (silver_col * grain * 0.92 + float3(0.90, 0.96, 1.0) * soft_glow) * tab_mask;
        float  out_a   = saturate(grain * 0.36) * tab_mask;
        return float4(out_rgb, out_a);
    }

    // -------------------------------------------------------------------------
    // 1. Swift, sculpted migrating wave (dense clusters + airy sparse pockets)
    // -------------------------------------------------------------------------
    // Ease-out surge so entry feels crisp and lively, gliding cleanly out the right side.
    float sweep = 1.0 - pow(1.0 - progress, 1.35);
    float wave_cx = -0.24 + 1.56 * sweep;

    float aspect = clamp(tab_size.x / max(tab_size.y, 1.0), 1.0, 5.5);
    float2 q = float2(uv.x * (1.4 + aspect * 0.55) - age_secs * 2.8, uv.y * 2.3 + seed * 13.7);
    float n1 = fbm(q);
    float n2 = fbm(q * 1.9 + float2(4.7 - age_secs * 2.1, n1 * 1.8 - 1.9));

    // Curved undulating wave front (organic murmuration profile).
    float front_curve = (n1 - 0.5) * 0.28 + sin(uv.y * 4.4 - age_secs * 7.0 + seed * 6.283) * 0.07;
    float dx = (uv.x + front_curve) - wave_cx;

    // Tighter leading edge & controlled trailing wake so the tab never washes solid white.
    float sigma = (dx > 0.0) ? 0.13 : 0.28;
    float wave_core = exp(-(dx * dx) / (2.0 * sigma * sigma));

    // Sculpted density pockets: pronounced contrast between dense flocks and thin gaps.
    float pockets = lerp(0.18, 1.15, smoothstep(0.28, 0.78, n2));
    float migrating_wave = saturate(wave_core * pockets);

    // -------------------------------------------------------------------------
    // 2. Whole-tab subtle linkage (airy sparse field + crisp traveling rim glint)
    // -------------------------------------------------------------------------
    float rim_band  = exp(-inner_dist / (5.5 * dpi));
    float rim_edge  = exp(-inner_dist / (1.8 * dpi));

    float left_cap  = smoothstep(0.32, 0.0, uv.x) * smoothstep(0.45, 0.02, progress);
    float right_cap = smoothstep(0.68, 1.0, uv.x) * smoothstep(0.38, 0.82, progress)
                    * smoothstep(1.0, 0.80, progress);

    // Subtle whole-tab sparse dusting so the entire tab responds cohesively without crowding.
    float reach = smoothstep(1.10, 0.05, abs(uv.x - saturate(wave_cx)));
    float sparse_ambient = (0.04 + 0.16 * smoothstep(0.36, 0.84, n2)) * (0.35 + 0.65 * reach);

    // Rim density rises cleanly where the wave brushes the capsule edges.
    float rim_density = rim_band * (0.14 + 0.68 * max(migrating_wave, max(left_cap, right_cap) * 0.85));

    // Keep peak density sculpted below saturation so individual silver grains stay distinct.
    float density = saturate((max(migrating_wave * 0.88, rim_density * 0.82) + sparse_ambient * 0.55) * master);

    // Soft edge fade right at the left/right seams for seamless entry & exit.
    float side_in  = smoothstep(0.0, 6.0 * dpi, inp.pos.xy.x - tab_min.x);
    float side_out = smoothstep(0.0, 7.0 * dpi, tab_max.x - inp.pos.xy.x);
    float side_mask = lerp(0.35, 1.0, side_in * side_out);
    density *= side_mask;

    // -------------------------------------------------------------------------
    // 3. Three fast, silky sub-pixel streaming micro-grain layers
    // -------------------------------------------------------------------------
    float2 local_p = inp.pos.xy - tab_min;
    float base_phase = seed * 6.28318;

    // Layer 1: Swift foreground silver sparks (strong directional flow).
    float g1 = evalGrainLayer(
        local_p,
        age_secs,
        300.0 * dpi,
        float2(6.2, 4.2) * dpi,
        2.6 * dpi,
        0.048 / dpi,
        base_phase,
        density * 0.82,
        0.52 * dpi,
        0.92 * dpi,
        1.72,
        0x11A3u
    );

    // Layer 2: Mid-speed murmuration body grains (rich parallax).
    float g2 = evalGrainLayer(
        local_p + float2(2.7, 1.9) * dpi,
        age_secs,
        205.0 * dpi,
        float2(4.9, 3.5) * dpi,
        3.2 * dpi,
        0.062 / dpi,
        base_phase * 1.7 + 1.4,
        density * 0.68,
        0.44 * dpi,
        0.78 * dpi,
        1.48,
        0x59F1u
    );

    // Layer 3: Fine slower silver dust (gives whole-tab airy depth & rim sparkle).
    float g3 = evalGrainLayer(
        local_p + float2(1.3, 2.5) * dpi,
        age_secs,
        120.0 * dpi,
        float2(3.9, 2.9) * dpi,
        1.8 * dpi,
        0.080 / dpi,
        base_phase * 2.3 + 2.9,
        saturate(density * 0.45 + rim_edge * master * 0.32),
        0.38 * dpi,
        0.62 * dpi,
        1.22,
        0xA73Du
    );

    // Combine cleanly without clipping into a flat white sheet.
    float grain = saturate(g1 * 0.98 + g2 * 0.72 + g3 * 0.52);

    // -------------------------------------------------------------------------
    // 4. Restrained, crisp luminous bloom + edge highlight (never washes white)
    // -------------------------------------------------------------------------
    float wave_glow = pow(saturate(migrating_wave * master), 2.4) * 0.16;
    float rim_glow  = rim_edge * (0.08 + 0.28 * max(migrating_wave, max(left_cap, right_cap))) * master;
    float soft_glow = (wave_glow + rim_glow) * side_mask;

    // Gentle dark contrast whisper beneath sparse areas so crisp silver grains pop cleanly.
    float contrast_veil = saturate(master * (0.08 + 0.08 * migrating_wave) * (1.0 - soft_glow * 2.0));

    float3 silver_col = lerp(float3(0.82, 0.90, 1.0), float3(1.0, 1.0, 1.0), grain);
    float3 glow_rgb   = float3(0.90, 0.96, 1.0) * soft_glow;

    float3 out_rgb = (silver_col * grain * 1.02 + glow_rgb) * tab_mask;
    float out_a    = saturate(contrast_veil * (1.0 - grain * 0.7) + grain * 0.42) * tab_mask;

    return float4(out_rgb, out_a);
}

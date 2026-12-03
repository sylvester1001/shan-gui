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

// True GPU Liquid Glass UI Controls Shader (Apple iOS 26 / macOS Tahoe optics).
//
// Instanced quad renderer (`DrawInstanced(6, count, 0, 0)`) reading the live rendered
// window surface (`t0`, containing frosted window glass + cards + toggle/slider tracks)
// and compositing real refracting glass buttons, swollen toggle/slider optical droplets,
// glossy pill badges, and circular window control buttons in premultiplied alpha.

struct GlassControlGpu {
    float4 rect;        // (cx, cy, half_w, half_h) in physical px
    float4 tint;        // (r, g, b, a) surface tint / active press wash
    float4 frost_color; // (r, g, b, frost) frost=1 opaque pill -> frost=0 clear refracting glass
    float4 optics;      // (corner_r, bevel_px, refract_px, ca_strength)
    float4 highlights;  // (rim_intensity, press_glow, shadow_alpha, shadow_offset_y)
    float4 meta;        // (kind: 0=button, 1=droplet_lens, 2=badge; hover; press; blur_mix)
};

cbuffer ControlsGlobal : register(b0) {
    float2 win_size;
    float2 cursor_px;
    float dpi_scale;
    uint control_count;
    float is_light_surface;
    float _pad0;
};

Texture2D<float4> window_rt : register(t0);
StructuredBuffer<GlassControlGpu> controls_buf : register(t1);
SamplerState samp_clamp : register(s0);

struct VSOut {
    float4 pos : SV_Position;
    float2 px : TEXCOORD0;
    nointerpolation uint idx : TEXCOORD1;
};

float sdRoundRect(float2 p, float2 b, float r) {
    float cr = min(r, min(b.x, b.y));
    float2 q = abs(p) - (b - float2(cr, cr));
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - cr;
}

float2 sdRoundRectGrad(float2 p, float2 b, float r) {
    const float e = 0.75;
    float gx = sdRoundRect(p + float2(e, 0.0), b, r) - sdRoundRect(p - float2(e, 0.0), b, r);
    float gy = sdRoundRect(p + float2(0.0, e), b, r) - sdRoundRect(p - float2(0.0, e), b, r);
    float len = max(length(float2(gx, gy)), 1e-4);
    return float2(gx, gy) / len;
}

float3 sampleWindowSoft(float2 px_pos, float blur_px) {
    float2 inv = 1.0 / max(win_size, float2(1.0, 1.0));
    float2 uv = px_pos * inv;
    float3 c = window_rt.Sample(samp_clamp, uv).rgb;
    if (blur_px <= 0.15) {
        return c;
    }
    float2 o = float2(blur_px, blur_px) * inv;
    c = c * 0.40
        + window_rt.Sample(samp_clamp, uv + float2( o.x,  o.y)).rgb * 0.15
        + window_rt.Sample(samp_clamp, uv + float2(-o.x,  o.y)).rgb * 0.15
        + window_rt.Sample(samp_clamp, uv + float2( o.x, -o.y)).rgb * 0.15
        + window_rt.Sample(samp_clamp, uv + float2(-o.x, -o.y)).rgb * 0.15;
    return c;
}

float3 sampleRefracted(float2 px_pos, float2 disp, float ca, float blur_px) {
    if (ca <= 0.001) {
        return sampleWindowSoft(px_pos + disp, blur_px);
    }
    float r = sampleWindowSoft(px_pos + disp * (1.0 + ca), blur_px).r;
    float g = sampleWindowSoft(px_pos + disp, blur_px).g;
    float b = sampleWindowSoft(px_pos + disp * (1.0 - ca), blur_px).b;
    return float3(r, g, b);
}

VSOut VSMain(uint vid : SV_VertexID, uint iid : SV_InstanceID) {
    VSOut o;
    GlassControlGpu c = controls_buf[iid];
    float pad = max(20.0 * dpi_scale, c.highlights.w + 16.0 * dpi_scale);
    float2 half_ext = c.rect.zw + float2(pad, pad);

    // 2 triangles forming quad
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

float4 PSMain(VSOut i) : SV_Target {
    GlassControlGpu c = controls_buf[i.idx];
    float2 center = c.rect.xy;
    float2 half_size = max(c.rect.zw, float2(1.0, 1.0));
    float2 p = i.px - center;
    float corner_r = min(c.optics.x, min(half_size.x, half_size.y));

    float d = sdRoundRect(p, half_size, corner_r);
    float shape_cov = saturate(0.5 - d);

    // Smooth analytical drop shadow strictly outside/under the glass body.
    float shadow_a = c.highlights.z;
    float shadow_off_y = c.highlights.w;
    float shadow_sigma = max(4.5 * dpi_scale, shadow_off_y * 1.45);
    float d_sh = sdRoundRect(p - float2(0.0, shadow_off_y), half_size, corner_r);
    float sh_falloff = exp(-max(d_sh, 0.0) * max(d_sh, 0.0) / max(2.0 * shadow_sigma * shadow_sigma, 1.0));
    float sh_out = shadow_a * sh_falloff * (1.0 - shape_cov);

    if (shape_cov <= 0.001) {
        if (sh_out <= 0.001) {
            discard;
        }
        return float4(0.0, 0.0, 0.0, sh_out);
    }

    float kind = c.meta.x;
    float hover = c.meta.y;
    float press = c.meta.z;
    float blur_mix = c.meta.w;
    float frost = saturate(c.frost_color.a);
    float clear_amt = 1.0 - frost;

    float2 n = sdRoundRectGrad(p, half_size, corner_r);
    float edge_dist = max(-d, 0.0);
    float bevel_px = max(c.optics.y, 1.0);
    float t = saturate(edge_dist / bevel_px);
    float dome_slope = (1.0 - t) * (1.0 - t);

    // Optical refraction displacement: rim curves light strongly inward, center stays calm/slightly magnified.
    float refract_px = c.optics.z * clear_amt;
    float2 rim_disp = -n * dome_slope * refract_px;
    float2 mag_disp = float2(0.0, 0.0);
    if (kind > 0.5 && kind < 1.5) {
        // Droplet lens (Toggle / Slider): subtle center magnification + dramatic rim bend of the track.
        mag_disp = -p * (0.14 * clear_amt);
        rim_disp = -n * pow(1.0 - t, 1.55) * refract_px;
    } else if (kind >= 1.5) {
        // Badge: slight center magnification along the curved capsule edges.
        mag_disp = -p * 0.08;
    }
    float2 total_disp = rim_disp + mag_disp;
    float sample_blur = lerp(0.25, 2.2, (1.0 - t) * blur_mix) * dpi_scale;
    float3 refracted = sampleRefracted(i.px, total_disp, c.optics.w * clear_amt, sample_blur);

    // Subtle saturation boost inside clear glass so refracted colors pop like real optical glass.
    float lum = dot(refracted, float3(0.299, 0.587, 0.114));
    refracted = saturate(lerp(float3(lum, lum, lum), refracted, 1.0 + 0.28 * clear_amt));

    // Surface tint wash
    float3 glass_col = lerp(refracted, c.tint.rgb, c.tint.a);

    // Cursor-reactive directional light for alive specular rim response.
    float2 to_cursor = cursor_px - center;
    float cursor_dist = length(to_cursor);
    float cursor_prox = saturate(1.0 - cursor_dist / max(max(half_size.x, half_size.y) * 3.2, 60.0));
    float2 light_dir = (cursor_dist > 1.0)
        ? normalize(lerp(float2(-0.45, -0.89), normalize(to_cursor), 0.55 * cursor_prox))
        : float2(-0.45, -0.89);

    float rim_band = exp(-edge_dist / max(1.35 * dpi_scale, 1.0));
    float inner_rim = exp(-edge_dist / max(4.5 * dpi_scale, 1.0));
    float rim_intensity = c.highlights.x;

    if (kind > 0.5 && kind < 1.5) {
        // Apple iOS 26 Toggle / Slider Swollen Glass Droplet (Video 1):
        // Twin crisp curved white inner rim specular arcs hugging top & bottom edges of the oval,
        // subtle cool rim contour, and clean optical clarity across the middle.
        float top_arc = pow(saturate(-n.y), 1.6) * smoothstep(bevel_px * 0.65, 0.0, edge_dist);
        float bot_arc = pow(saturate( n.y), 1.6) * smoothstep(bevel_px * 0.55, 0.0, edge_dist);
        float side_rim = pow(abs(n.x), 2.0) * rim_band * 0.35;
        float arc_glow = (top_arc * 0.92 + bot_arc * 0.78 + side_rim) * rim_intensity * clear_amt;
        glass_col = saturate(glass_col + float3(1.0, 1.0, 1.0) * arc_glow);

        // Delicate outer rim definition so the clear droplet reads crisply over both light & dark glass.
        float contour = rim_band * (is_light_surface > 0.5 ? 0.24 : 0.45) * clear_amt;
        float3 contour_col = is_light_surface > 0.5 ? float3(0.45, 0.52, 0.65) : float3(0.88, 0.94, 1.0);
        glass_col = lerp(glass_col, contour_col, contour);
    } else {
        // Apple iOS 26 Pill Button / Circle Window Button / Badge (Video 2):
        float top_lit = saturate(dot(n, light_dir) * 0.5 + 0.5);
        float rim_spec = rim_band * (0.38 + 0.62 * pow(top_lit, 2.0)) * rim_intensity;
        float top_sheen = saturate(1.0 - (p.y + half_size.y) / max(half_size.y * 1.45, 1.0));
        top_sheen = pow(top_sheen, 2.2) * (is_light_surface > 0.5 ? 0.22 : 0.14);

        // Icy-blue luminous inner rim flooding gently inward on hover/press (Video 2 signature).
        float press_glow = c.highlights.y;
        float3 icy_col = is_light_surface > 0.5
            ? float3(0.55, 0.78, 1.0)
            : float3(0.58, 0.82, 1.0);
        float inner_flood = inner_rim * press_glow * 0.55 + press_glow * 0.16;
        glass_col = lerp(glass_col, icy_col, saturate(inner_flood));
        glass_col = saturate(glass_col + float3(1.0, 1.0, 1.0) * (rim_spec + top_sheen));

        // Crisp subtle edge contrast on light surfaces so white-on-light pill stays jewel-sharp.
        if (is_light_surface > 0.5) {
            float crisp_edge = rim_band * 0.16 * (1.0 - press_glow * 0.5);
            glass_col = lerp(glass_col, float3(0.18, 0.24, 0.34), crisp_edge);
        }
    }

    // Frost-to-clear optical blend (resting solid white pill <-> clear refracting glass droplet).
    float3 solid_col = c.frost_color.rgb;
    if (frost > 0.001) {
        // Subtle vertical micro-shading on the resting white pill so it feels sculpted, never flat.
        float v_grad = saturate((p.y + half_size.y) / max(half_size.y * 2.0, 1.0));
        solid_col *= lerp(1.0, 0.93, v_grad);
        solid_col = saturate(solid_col + float3(1.0, 1.0, 1.0) * rim_band * 0.12);
    }
    float3 final_rgb = lerp(glass_col, solid_col, frost);

    // Composite glass body over edge shadow in premultiplied alpha.
    float out_a = shape_cov + sh_out * (1.0 - shape_cov);
    float3 out_pm = final_rgb * shape_cov;
    return float4(out_pm, out_a);
}

// -----------------------------------------------------------------------------
// Crisp 1:1 premultiplied overlay blit (`VSBlit` / `PSBlit`) for Pass 2 & Pass 4.
// Reuses `b0` (`win_size` = plate size, `cursor_px` = overlay origin in plate px,
// `dpi_scale` = overlay width, `is_light_surface` = overlay height) and `t0`.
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

    float2 origin = cursor_px;
    float2 sz = float2(dpi_scale, is_light_surface);
    float2 px_pos = origin + uv * sz;
    float2 ndc = (px_pos / max(win_size, float2(1.0, 1.0))) * 2.0 - 1.0;
    ndc.y = -ndc.y;
    o.pos = float4(ndc, 0.0, 1.0);
    o.uv = uv;
    return o;
}

float4 PSBlit(BlitVSOut i) : SV_Target {
    return window_rt.Sample(samp_clamp, i.uv);
}

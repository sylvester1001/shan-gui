// Liquid Glass UI controls shader (Apple iOS 26 Toggle optics).
//
// - `kind == 3`: Smooth Apple capsule track drawn into `window_rt`.
// - `kind == 1`: Toggle knob / clear water droplet:
//     * Approved Apple smooth capsule outer silhouette (`sdCapsuleRaw`)
//     * Interior 0.76x perspective shrink (`+0.31 * p`) tapering smoothly to 1:1 at the outer wall
//       so the track shrinks inside for depth AND flares seamlessly into the curved wall where it
//       enters/exits the droplet (matching Apple's left / mid / right reference frames)
//     * Hair-thin outer meniscus inward refraction (`-n * bend`) catching the 1dp track rim
//     * ZERO interior highlight, ZERO white bleed, ZERO blur — pure unaltered track color inside

struct GlassControlGpu {
    float4 rect;        // (cx, cy, half_w, half_h) physical px
    float4 tint;        // kind=3: inactive track rgba
    float4 frost_color; // kind=1: (r,g,b,frost)   kind=3: active track rgba
    float4 optics;      // kind=1: (_, _, lip_bend_px, shrink)   kind=3: (_, fill_frac, full_crossfade, _)
    float4 highlights;  // (rim_intensity, _, shadow_alpha, shadow_offset_y)
    float4 meta;        // (kind, _, press, _)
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

// Approved Apple smooth capsule silhouette (circular ends + soft-hinge C-infinity joint).
float sdCapsuleRaw(float2 p, float2 b) {
    float r = min(b.x, b.y);
    float s = max(b.x - r, 0.0);
    float qx = abs(p.x) - s;
    float k = 0.30 * r;
    float hq = 0.5 * (qx + sqrt(qx * qx + k * k));
    float hr = 0.5 * (r + sqrt(r * r + k * k));
    return length(float2(hq * (r / hr), p.y)) - r;
}

// Returns `(euclidean_sd, outward_nx, outward_ny)` without distorting deep interior distance.
float3 evalCapsule(float2 p, float2 b) {
    const float e = 0.5;
    float d = sdCapsuleRaw(p, b);
    float gx = (sdCapsuleRaw(p + float2(e, 0.0), b) - sdCapsuleRaw(p - float2(e, 0.0), b)) / (2.0 * e);
    float gy = (sdCapsuleRaw(p + float2(0.0, e), b) - sdCapsuleRaw(p - float2(0.0, e), b)) / (2.0 * e);
    float gl = length(float2(gx, gy));
    float de = (gl > 0.25) ? (d / gl) : d;
    float2 n = (gl > 1e-4) ? (float2(gx, gy) / gl) : float2(0.0, 0.0);
    return float3(de, n.x, n.y);
}

float3 sampleRt(float2 px_pos) {
    float2 uv = px_pos / max(win_size, float2(1.0, 1.0));
    return window_rt.SampleLevel(samp_clamp, uv, 0).rgb;
}

// Physical lens mapping matching Apple's 3 Toggle frames (OFF / MID / ON):
// 1. Center (`t < 0.56`): `p * (1 + shrink)` minifies the track inside to ~0.76x for 3D depth,
//    opening wide crystal-clear background channels above/below and on the overhanging end.
// 2. Curved inner wall (`t = 0.56..1.0`): `eff_shrink` tapers smoothly back to 0 at the rim so
//    wherever the droplet crosses the track, the track flares smoothly outward to meet the rim 1:1.
// 3. Outermost meniscus (`depth < 2.6dp`): subtle inward Snell bend wraps a crisp ~1dp refracted
//    track-colored lip along the top & bottom glass edge right above the track.
float2 dropletSamplePx(float2 center, float2 p, float2 half_size, float lip_bend_px, float shrink) {
    float3 e = evalCapsule(p, half_size);
    float depth = max(-e.x, 0.0);
    float hh = max(min(half_size.x, half_size.y), 1.0);
    float t = saturate(1.0 - depth / hh); // 0 at spine -> 1 at outer boundary

    float wall_t = smoothstep(0.56, 1.0, t);
    float eff_shrink = shrink * (1.0 - wall_t);

    float lip_u = saturate(1.0 - depth / max(2.6 * dpi_scale, 1.0));
    float bend = lip_bend_px * pow(lip_u, 2.4);

    return center + p * (1.0 + eff_shrink) - e.yz * bend;
}

VSOut VSMain(uint vid : SV_VertexID, uint iid : SV_InstanceID) {
    VSOut o;
    GlassControlGpu c = controls_buf[iid];
    float pad = (c.meta.x >= 2.5)
        ? max(2.0 * dpi_scale, 2.0)
        : max(18.0 * dpi_scale, c.highlights.w + 14.0 * dpi_scale);
    float2 half_ext = c.rect.zw + float2(pad, pad);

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

float4 shadeTrack(GlassControlGpu c, float2 p, float2 half_size) {
    float d = evalCapsule(p, half_size).x;
    float cov = saturate(0.5 - d);
    if (cov <= 0.001) {
        discard;
    }
    float fill = saturate(c.optics.y);
    float4 col;
    if (c.optics.z > 0.5) {
        col = lerp(c.tint, c.frost_color, fill);
    } else {
        float active_w = max(half_size.x * 2.0 * fill, half_size.y * 2.0);
        float2 ah = float2(min(active_w * 0.5, half_size.x), half_size.y);
        float2 ap = p - float2(-half_size.x + ah.x, 0.0);
        float acov = (fill > 0.001) ? saturate(0.5 - evalCapsule(ap, ah).x) : 0.0;
        col = lerp(c.tint, c.frost_color, acov);
    }
    float a = cov * saturate(col.a);
    return float4(col.rgb * a, a);
}

float4 PSMain(VSOut i) : SV_Target {
    GlassControlGpu c = controls_buf[i.idx];
    float2 center = c.rect.xy;
    float2 half_size = max(c.rect.zw, float2(1.0, 1.0));
    float2 p = i.px - center;

    if (c.meta.x >= 2.5) {
        return shadeTrack(c, p, half_size);
    }

    float3 e = evalCapsule(p, half_size);
    float d = e.x;
    float cov = saturate(0.5 - d);

    // Soft drop shadow strictly outside the droplet.
    float sh_a = c.highlights.z;
    float sh_y = c.highlights.w;
    float sigma = max(4.2 * dpi_scale, sh_y * 1.5);
    float ds = max(evalCapsule(p - float2(0.0, sh_y), half_size).x, 0.0);
    float sh = sh_a * exp(-(ds * ds) / (2.0 * sigma * sigma)) * (1.0 - cov);

    if (cov <= 0.001) {
        if (sh <= 0.001) {
            discard;
        }
        return float4(0.0, 0.0, 0.0, sh);
    }

    float frost = saturate(c.frost_color.a);
    float clear_amt = 1.0 - frost;
    float lip_bend_px = c.optics.z * clear_amt;
    float shrink = c.optics.w * clear_amt;

    float depth = max(-d, 0.0);
    float hh = max(min(half_size.x, half_size.y), 1.0);
    float t = saturate(1.0 - depth / hh);

    // 4x rotated-grid supersampling across the curved wall (`t > 0.50`) for silky edges;
    // 1-tap exact sampling in the flat center (`t <= 0.50`). ZERO blur, ZERO brightening!
    float3 glass;
    if (t > 0.50 && clear_amt > 0.01) {
        glass = 0.25 * (
            sampleRt(dropletSamplePx(center, p + float2( 0.375,  0.125), half_size, lip_bend_px, shrink)) +
            sampleRt(dropletSamplePx(center, p + float2(-0.375, -0.125), half_size, lip_bend_px, shrink)) +
            sampleRt(dropletSamplePx(center, p + float2(-0.125,  0.375), half_size, lip_bend_px, shrink)) +
            sampleRt(dropletSamplePx(center, p + float2( 0.125, -0.375), half_size, lip_bend_px, shrink)));
    } else {
        glass = sampleRt(dropletSamplePx(center, p, half_size, lip_bend_px, shrink));
    }

    // Subtle dark/neutral refractive edge contour ONLY on the outer ~1.3dp glass boundary
    // (as measured in Apple's screenshots: slight darkening at the grazing rim, NEVER additive
    // white glow that makes blue look brighter inside than outside!).
    float rim_outer = 1.0 - smoothstep(0.0, 1.3 * dpi_scale, depth);
    float wall_shade = smoothstep(0.68, 0.98, t) * 0.07 * clear_amt;
    glass *= (1.0 - wall_shade);
    if (is_light_surface > 0.5) {
        glass = lerp(glass, float3(0.52, 0.54, 0.58), rim_outer * 0.55 * clear_amt);
    } else {
        // Dark surface: subtle cool-gray glass edge contour without brightening saturated blue.
        float blue_dom = saturate(glass.b - glass.r);
        float3 dark_rim_col = lerp(float3(0.55, 0.58, 0.64), glass * 0.72, blue_dom);
        glass = lerp(glass, dark_rim_col, rim_outer * 0.50 * clear_amt);
    }

    float3 rgb = lerp(glass, c.frost_color.rgb, frost);
    float a = cov + sh * (1.0 - cov);
    return float4(rgb * cov, a);
}

// -----------------------------------------------------------------------------
// Static overlay blit. `cursor_px` = origin, (`dpi_scale`, `is_light_surface`) = size.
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

    float2 px_pos = cursor_px + uv * float2(dpi_scale, is_light_surface);
    float2 ndc = (px_pos / max(win_size, float2(1.0, 1.0))) * 2.0 - 1.0;
    ndc.y = -ndc.y;
    o.pos = float4(ndc, 0.0, 1.0);
    o.uv = uv;
    return o;
}

float4 PSBlit(BlitVSOut i) : SV_Target {
    return window_rt.Sample(samp_clamp, i.uv);
}

//! Shared CPU premultiplied-BGRA drawing primitives for floating Liquid Glass popups
//! (context menus and window previews).

use super::IconBitmap;

/// Converts `0xRRGGBBAA` to packed premultiplied BGRA (`0xAARRGGBB`).
#[inline]
pub(crate) fn premultiply(rgba: u32) -> u32 {
    let r = (rgba >> 24) & 0xff;
    let g = (rgba >> 16) & 0xff;
    let b = (rgba >> 8) & 0xff;
    let a = rgba & 0xff;
    let b = b * a / 255;
    let g = g * a / 255;
    let r = r * a / 255;
    b | (g << 8) | (r << 16) | (a << 24)
}

#[inline]
pub(crate) fn pack_premul_bgra(r: f32, g: f32, b: f32, alpha: f32) -> u32 {
    let a = (alpha * 255.0).round().clamp(0.0, 255.0) as u32;
    if a == 0 {
        return 0;
    }
    let pr = (r * alpha).round().clamp(0.0, 255.0) as u32;
    let pg = (g * alpha).round().clamp(0.0, 255.0) as u32;
    let pb = (b * alpha).round().clamp(0.0, 255.0) as u32;
    pb | (pg << 8) | (pr << 16) | (a << 24)
}

/// Premultiplied Porter-Duff source-over (truncating integer division).
#[inline]
pub(crate) fn over(src: u32, dst: u32) -> u32 {
    let sa = src >> 24;
    let inv = 255 - sa;
    let channel = |src_c: u32, dst_c: u32| src_c + dst_c * inv / 255;
    let b = channel(src & 0xff, dst & 0xff);
    let g = channel((src >> 8) & 0xff, (dst >> 8) & 0xff);
    let r = channel((src >> 16) & 0xff, (dst >> 16) & 0xff);
    let a = sa + ((dst >> 24) * inv / 255);
    b | (g << 8) | (r << 16) | (a << 24)
}

/// Premultiplied Porter-Duff source-over (rounded integer division).
#[inline]
pub(crate) fn over_rounded(src: u32, dst: u32) -> u32 {
    let sa = src >> 24;
    if sa == 0 {
        return dst;
    }
    if sa == 255 || dst == 0 {
        return src;
    }
    let inv = 255 - sa;
    let b = ((src & 0xff) + ((dst & 0xff) * inv + 127) / 255).min(255);
    let g = (((src >> 8) & 0xff) + (((dst >> 8) & 0xff) * inv + 127) / 255).min(255);
    let r = (((src >> 16) & 0xff) + (((dst >> 16) & 0xff) * inv + 127) / 255).min(255);
    let a = (sa + ((dst >> 24) * inv + 127) / 255).min(255);
    b | (g << 8) | (r << 16) | (a << 24)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn fill_rect(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    l: i32,
    t: i32,
    r: i32,
    b: i32,
    color: u32,
) {
    let l = l.max(0);
    let t = t.max(0);
    let r = r.min(width);
    let b = b.min(height);
    for y in t..b {
        for x in l..r {
            let dst = pixels[(y * width + x) as usize];
            pixels[(y * width + x) as usize] = over(color, dst);
        }
    }
}

/// Signed distance from point `p` to line segment `a..b`.
#[inline]
pub(crate) fn sd_segment(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let pa = [p[0] - a[0], p[1] - a[1]];
    let ba = [b[0] - a[0], b[1] - a[1]];
    let denom = ba[0] * ba[0] + ba[1] * ba[1];
    let h = if denom > 1e-6 {
        ((pa[0] * ba[0] + pa[1] * ba[1]) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = pa[0] - ba[0] * h;
    let dy = pa[1] - ba[1] * h;
    (dx * dx + dy * dy).sqrt()
}

pub(crate) fn sd_squircle_raw(p: [f32; 2], b: [f32; 2], r: f32, n: f32) -> f32 {
    let q = [p[0].abs() - b[0] + r, p[1].abs() - b[1] + r];
    let qp = [q[0].max(0.0), q[1].max(0.0)];
    let p_exp = n.clamp(2.0, 6.0);
    let sum = qp[0].powf(p_exp) + qp[1].powf(p_exp);
    let corner = if sum > 0.0 {
        sum.powf(1.0 / p_exp)
    } else {
        0.0
    };
    q[0].max(q[1]).min(0.0) + corner - r
}

pub(crate) fn sd_squircle_box(p: [f32; 2], b: [f32; 2], r: f32, n: f32) -> f32 {
    let d = sd_squircle_raw(p, b, r, n);
    let eps = 0.5;
    let gx =
        sd_squircle_raw([p[0] + eps, p[1]], b, r, n) - sd_squircle_raw([p[0] - eps, p[1]], b, r, n);
    let gy =
        sd_squircle_raw([p[0], p[1] + eps], b, r, n) - sd_squircle_raw([p[0], p[1] - eps], b, r, n);
    let g_len = (gx * gx + gy * gy).sqrt();
    if g_len > 1e-4 { d / g_len.max(0.5) } else { d }
}

/// Smooth anti-aliased borderless squircle highlight matching the popup's corner curve.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fill_squircle(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    corner_radius: f32,
    corner_power: f32,
    fill_rgba: u32,
    blend: fn(u32, u32) -> u32,
) {
    let l = left.max(0);
    let t = top.max(0);
    let r = right.min(width);
    let b = bottom.min(height);
    if r <= l || b <= t {
        return;
    }
    let lf = left as f32;
    let tf = top as f32;
    let rf = right as f32;
    let bf = bottom as f32;
    let half_x = (rf - lf) * 0.5;
    let half_y = (bf - tf) * 0.5;
    let cx = (lf + rf) * 0.5;
    let cy = (tf + bf) * 0.5;
    let radius = corner_radius.clamp(0.0, half_x.min(half_y));
    let cr = ((fill_rgba >> 24) & 0xff) as f32;
    let cg = ((fill_rgba >> 16) & 0xff) as f32;
    let cb = ((fill_rgba >> 8) & 0xff) as f32;
    let base_alpha = (fill_rgba & 0xff) as f32 / 255.0;

    for y in t..b {
        let py = y as f32 + 0.5;
        for x in l..r {
            let px = x as f32 + 0.5;
            let d = sd_squircle_box([px - cx, py - cy], [half_x, half_y], radius, corner_power);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov <= 0.001 {
                continue;
            }
            let src = pack_premul_bgra(cr, cg, cb, base_alpha * cov);
            if src == 0 {
                continue;
            }
            let idx = (y * width + x) as usize;
            pixels[idx] = blend(src, pixels[idx]);
        }
    }
}

/// Smoothly scales and blits a straight-alpha BGRA [`IconBitmap`] into premultiplied-BGRA `pixels`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn blit_icon_bilinear(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    icon: &IconBitmap,
    dst_x: i32,
    dst_y: i32,
    dst_w: i32,
    dst_h: i32,
    opacity: f32,
    blend: fn(u32, u32) -> u32,
) {
    let sw = icon.width as i32;
    let sh = icon.height as i32;
    if sw <= 0 || sh <= 0 || dst_w <= 0 || dst_h <= 0 {
        return;
    }
    if icon.bgra.len() < (sw as usize) * (sh as usize) * 4 {
        return;
    }
    let l = dst_x.max(0);
    let t = dst_y.max(0);
    let r = (dst_x + dst_w).min(width);
    let b = (dst_y + dst_h).min(height);

    let sample = |ix: i32, iy: i32| -> [f32; 4] {
        let cx = ix.clamp(0, sw - 1) as usize;
        let cy = iy.clamp(0, sh - 1) as usize;
        let off = (cy * sw as usize + cx) * 4;
        let sb = icon.bgra[off] as f32;
        let sg = icon.bgra[off + 1] as f32;
        let sr = icon.bgra[off + 2] as f32;
        let sa = icon.bgra[off + 3] as f32 / 255.0;
        [sr * sa, sg * sa, sb * sa, sa]
    };

    for y in t..b {
        let v = ((y - dst_y) as f32 + 0.5) * (sh as f32 / dst_h as f32) - 0.5;
        let y0 = v.floor() as i32;
        let fy = v - y0 as f32;
        for x in l..r {
            let u = ((x - dst_x) as f32 + 0.5) * (sw as f32 / dst_w as f32) - 0.5;
            let x0 = u.floor() as i32;
            let fx = u - x0 as f32;

            let p00 = sample(x0, y0);
            let p10 = sample(x0 + 1, y0);
            let p01 = sample(x0, y0 + 1);
            let p11 = sample(x0 + 1, y0 + 1);

            let mut out = [0.0f32; 4];
            for c in 0..4 {
                let top = p00[c] + (p10[c] - p00[c]) * fx;
                let bot = p01[c] + (p11[c] - p01[c]) * fx;
                out[c] = (top + (bot - top) * fy) * opacity;
            }
            let a = (out[3] * 255.0).round().clamp(0.0, 255.0) as u32;
            if a == 0 {
                continue;
            }
            let pr = out[0].round().clamp(0.0, 255.0) as u32;
            let pg = out[1].round().clamp(0.0, 255.0) as u32;
            let pb = out[2].round().clamp(0.0, 255.0) as u32;
            let src = pb | (pg << 8) | (pr << 16) | (a << 24);
            let idx = (y * width + x) as usize;
            pixels[idx] = blend(src, pixels[idx]);
        }
    }
}

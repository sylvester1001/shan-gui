//! Separable 2D Gaussian blur and Clear-mode dual-layer text shadow compositing.

use crate::dwrite::unpack_rgba;

/// Deep cool obsidian-navy shadow tint: blends cleanly into blue/cool wallpapers
/// and stays crisp cool graphite (never muddy warm gray) over `#FFFFFF` pages.
const SHADOW_R: f32 = 8.0 / 255.0;
const SHADOW_G: f32 = 14.0 / 255.0;
const SHADOW_B: f32 = 24.0 / 255.0;

/// Layer 1: tight contact Gaussian shadow hugs white glyph strokes without a wide smoky cloud.
const SIGMA_TIGHT_LOG: f32 = 0.85;
const OFFSET_TIGHT_Y_LOG: f32 = 0.5;
const ALPHA_TIGHT: f32 = 0.44;

/// Layer 2: soft airy Gaussian lift eliminates any hard/cyberpunk edge feel.
const SIGMA_SOFT_LOG: f32 = 2.0;
const OFFSET_SOFT_Y_LOG: f32 = 1.0;
const ALPHA_SOFT: f32 = 0.24;

/// Composite crisp foreground text over a true two-layer separable Gaussian drop shadow,
/// returning straight-alpha BGRA bytes suitable for GPUI's `RenderImage` sprite atlas.
pub(super) fn compose_shadowed_bgra(
    raw_mask: &[f32],
    fg_mask: &[f32],
    w: usize,
    h: usize,
    color: u32,
    scale: f32,
    dst_alpha: f32,
) -> Vec<u8> {
    let (fg_r_u, fg_g_u, fg_b_u, fg_a_u) = unpack_rgba(color);
    let fg_r = fg_r_u as f32 / 255.0;
    let fg_g = fg_g_u as f32 / 255.0;
    let fg_b = fg_b_u as f32 / 255.0;
    let fg_a_scale = fg_a_u as f32 / 255.0;
    let inv_dst_a = (1.0 - dst_alpha.clamp(0.0, 0.95)).max(0.05);

    let blur_tight = separable_gaussian_blur(raw_mask, w, h, SIGMA_TIGHT_LOG * scale);
    let blur_soft = separable_gaussian_blur(raw_mask, w, h, SIGMA_SOFT_LOG * scale);

    let off1_y = OFFSET_TIGHT_Y_LOG * scale;
    let off2_y = OFFSET_SOFT_Y_LOG * scale;

    let sh_r_u = (SHADOW_R * 255.0).round() as u8;
    let sh_g_u = (SHADOW_G * 255.0).round() as u8;
    let sh_b_u = (SHADOW_B * 255.0).round() as u8;

    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            let s1 = (sample_y_linear(&blur_tight, w, h, x, y as f32 - off1_y) * ALPHA_TIGHT)
                .clamp(0.0, 1.0);
            let s2 = (sample_y_linear(&blur_soft, w, h, x, y as f32 - off2_y) * ALPHA_SOFT)
                .clamp(0.0, 1.0);
            let sa = (1.0 - (1.0 - s1) * (1.0 - s2)) * fg_a_scale;
            let fa = fg_mask[idx].clamp(0.0, 1.0);

            let (r, g, b, a) =
                compensate_gpui_additive_alpha(fg_r, fg_g, fg_b, fa, sa, inv_dst_a);
            let dst = idx * 4;
            if a <= 1e-4 {
                // Keep shadow RGB in fully transparent pixels so linear atlas filtering has no fringe.
                out[dst] = sh_b_u;
                out[dst + 1] = sh_g_u;
                out[dst + 2] = sh_r_u;
                out[dst + 3] = 0;
            } else {
                out[dst] = (b * 255.0).round().clamp(0.0, 255.0) as u8;
                out[dst + 1] = (g * 255.0).round().clamp(0.0, 255.0) as u8;
                out[dst + 2] = (r * 255.0).round().clamp(0.0, 255.0) as u8;
                out[dst + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

/// Composite crisp foreground text WITHOUT any drop shadow, returning straight-alpha BGRA bytes
/// suitable for GPUI's `RenderImage` sprite atlas (`Dark` / `Frost` themes).
///
/// Uses the exact same DirectWrite coverage mask and GPUI additive-alpha compensation as
/// `compose_shadowed_bgra` so all themes share identical font family, weight, and 2D anti-aliasing
/// with zero Gaussian blur cost and zero dark-fringe bleeding in transparent pixels.
pub(super) fn compose_crisp_bgra(
    fg_mask: &[f32],
    w: usize,
    h: usize,
    color: u32,
    dst_alpha: f32,
) -> Vec<u8> {
    let (fg_r_u, fg_g_u, fg_b_u, _) = unpack_rgba(color);
    let fg_r = fg_r_u as f32 / 255.0;
    let fg_g = fg_g_u as f32 / 255.0;
    let fg_b = fg_b_u as f32 / 255.0;
    let inv_dst_a = (1.0 - dst_alpha.clamp(0.0, 0.95)).max(0.05);

    let mut out = vec![0u8; w * h * 4];
    for idx in 0..(w * h) {
        let fa = fg_mask[idx].clamp(0.0, 1.0);
        let dst = idx * 4;
        if fa <= 1e-4 {
            // Keep foreground RGB in fully transparent pixels so linear atlas filtering never
            // bleeds a dark fringe around white text.
            out[dst] = fg_b_u as u8;
            out[dst + 1] = fg_g_u as u8;
            out[dst + 2] = fg_r_u as u8;
            out[dst + 3] = 0;
        } else {
            let (r, g, b, a) =
                compensate_gpui_additive_alpha(fg_r, fg_g, fg_b, fa, 0.0, inv_dst_a);
            out[dst] = (b * 255.0).round().clamp(0.0, 255.0) as u8;
            out[dst + 1] = (g * 255.0).round().clamp(0.0, 255.0) as u8;
            out[dst + 2] = (r * 255.0).round().clamp(0.0, 255.0) as u8;
            out[dst + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

/// Composites our shared Clear-mode dual-layer separable Gaussian text shadow and
/// crisp premultiplied `text_layer` onto `dst` (premultiplied BGRA `u32` buffer).
/// Used by floating `Clear` glass menus so menu typography matches the `Clear` bar
/// without darkening the glass backdrop.
pub(crate) fn composite_clear_text_layer_bgra(
    dst: &mut [u32],
    text_layer: &[u32],
    w: usize,
    h: usize,
    scale: f32,
) {
    if w == 0 || h == 0 || dst.len() < w * h || text_layer.len() < w * h {
        return;
    }
    let scale = scale.max(1.0);
    let mut raw_mask = vec![0.0f32; w * h];
    let mut any_glyph = false;
    for i in 0..(w * h) {
        let a = (text_layer[i] >> 24) & 0xff;
        if a != 0 {
            raw_mask[i] = a as f32 / 255.0;
            any_glyph = true;
        }
    }
    if !any_glyph {
        return;
    }

    let blur_tight = separable_gaussian_blur(&raw_mask, w, h, SIGMA_TIGHT_LOG * scale);
    let blur_soft = separable_gaussian_blur(&raw_mask, w, h, SIGMA_SOFT_LOG * scale);
    let off1_y = OFFSET_TIGHT_Y_LOG * scale;
    let off2_y = OFFSET_SOFT_Y_LOG * scale;

    for y in 0..h {
        let (t_r0, t_r1, t_frac) = row_linear_slices(&blur_tight, w, h, y as f32 - off1_y);
        let (s_r0, s_r1, s_frac) = row_linear_slices(&blur_soft, w, h, y as f32 - off2_y);
        let t_inv = 1.0 - t_frac;
        let s_inv = 1.0 - s_frac;
        let row_off = y * w;
        for x in 0..w {
            let v1 = t_r0.map_or(0.0, |r| r[x]) * t_inv + t_r1.map_or(0.0, |r| r[x]) * t_frac;
            let v2 = s_r0.map_or(0.0, |r| r[x]) * s_inv + s_r1.map_or(0.0, |r| r[x]) * s_frac;
            let s1 = (v1 * ALPHA_TIGHT).clamp(0.0, 1.0);
            let s2 = (v2 * ALPHA_SOFT).clamp(0.0, 1.0);
            let sa = 1.0 - (1.0 - s1) * (1.0 - s2);

            let idx = row_off + x;
            let mut acc = dst[idx];
            if sa > 1e-4 {
                let sa_u = (sa * 255.0).round().clamp(0.0, 255.0) as u32;
                let sr_u = (SHADOW_R * sa * 255.0).round().clamp(0.0, 255.0) as u32;
                let sg_u = (SHADOW_G * sa * 255.0).round().clamp(0.0, 255.0) as u32;
                let sb_u = (SHADOW_B * sa * 255.0).round().clamp(0.0, 255.0) as u32;
                let sh_px = sb_u | (sg_u << 8) | (sr_u << 16) | (sa_u << 24);
                acc = over_bgra_premul(sh_px, acc);
            }
            let fg_px = text_layer[idx];
            if (fg_px >> 24) != 0 {
                acc = over_bgra_premul(fg_px, acc);
            }
            dst[idx] = acc;
        }
    }
}

#[inline]
fn row_linear_slices(
    buf: &[f32],
    w: usize,
    h: usize,
    yf: f32,
) -> (Option<&[f32]>, Option<&[f32]>, f32) {
    if yf <= -1.0 || yf >= h as f32 {
        return (None, None, 0.0);
    }
    let y0 = yf.floor() as isize;
    let frac = yf - y0 as f32;
    let y1 = y0 + 1;
    let r0 = if y0 >= 0 && (y0 as usize) < h {
        let s = y0 as usize * w;
        Some(&buf[s..s + w])
    } else {
        None
    };
    let r1 = if y1 >= 0 && (y1 as usize) < h {
        let s = y1 as usize * w;
        Some(&buf[s..s + w])
    } else {
        None
    };
    (r0, r1, frac)
}

#[inline]
fn over_bgra_premul(src: u32, dst: u32) -> u32 {
    let sa = src >> 24;
    let inv = 255 - sa;
    let b = ((src & 0xff) + ((dst & 0xff) * inv + 127) / 255).min(255);
    let g = (((src >> 8) & 0xff) + (((dst >> 8) & 0xff) * inv + 127) / 255).min(255);
    let r = (((src >> 16) & 0xff) + (((dst >> 16) & 0xff) * inv + 127) / 255).min(255);
    let a = (sa + ((dst >> 24) * inv + 127) / 255).min(255);
    b | (g << 8) | (r << 16) | (a << 24)
}

/// Compensate GPUI Windows's `SrcBlendAlpha = ONE, DestBlendAlpha = ONE` blend state on
/// transparent DirectComposition windows.
///
/// Without compensation, `final_a = min(1, out_a + dst_a)` over-adds `dst_a * out_a` onto
/// every anti-aliased glyph edge, crushing mid-coverage edge pixels dark over white backdrops
/// (most visibly on active tabs where `dst_a ~ 0.18..0.22`). Scaling the emitted alpha by
/// `(1 - dst_a)` restores exact Porter-Duff `out_a + dst_a * (1 - out_a)` across the entire
/// anti-aliased gradient while clamping `c_a >= max(pm_rgb)` so solid white cores stay 100% bright.
fn compensate_gpui_additive_alpha(
    fg_r: f32,
    fg_g: f32,
    fg_b: f32,
    fa: f32,
    sa: f32,
    inv_dst_a: f32,
) -> (f32, f32, f32, f32) {
    let out_a = fa + sa * (1.0 - fa);
    if out_a <= 1e-4 {
        return (SHADOW_R, SHADOW_G, SHADOW_B, 0.0);
    }
    let inv_fa = 1.0 - fa;
    let pm_r = fg_r * fa + SHADOW_R * sa * inv_fa;
    let pm_g = fg_g * fa + SHADOW_G * sa * inv_fa;
    let pm_b = fg_b * fa + SHADOW_B * sa * inv_fa;
    let max_pm = pm_r.max(pm_g).max(pm_b);
    let c_a = (out_a * inv_dst_a).max(max_pm).clamp(0.0, 1.0);
    if c_a <= 1e-4 {
        return (SHADOW_R, SHADOW_G, SHADOW_B, 0.0);
    }
    (
        (pm_r / c_a).clamp(0.0, 1.0),
        (pm_g / c_a).clamp(0.0, 1.0),
        (pm_b / c_a).clamp(0.0, 1.0),
        c_a,
    )
}

fn sample_y_linear(buf: &[f32], w: usize, h: usize, x: usize, yf: f32) -> f32 {
    if yf <= -1.0 || yf >= h as f32 {
        return 0.0;
    }
    let y0 = yf.floor() as isize;
    let frac = yf - y0 as f32;
    let y1 = y0 + 1;
    let v0 = if y0 >= 0 && (y0 as usize) < h {
        buf[y0 as usize * w + x]
    } else {
        0.0
    };
    let v1 = if y1 >= 0 && (y1 as usize) < h {
        buf[y1 as usize * w + x]
    } else {
        0.0
    };
    v0 * (1.0 - frac) + v1 * frac
}

/// Exact normalized separable 2D Gaussian blur (horizontal 1D pass + vertical 1D pass).
///
/// Exploits row sparsity (blank inter-row bands) and contiguous row-major accumulation so
/// the compiler auto-vectorizes both passes while preserving the exact Gaussian kernel.
fn separable_gaussian_blur(src: &[f32], w: usize, h: usize, sigma: f32) -> Vec<f32> {
    if w == 0 || h == 0 || sigma < 0.15 {
        return src.to_vec();
    }
    let radius = (sigma * 3.0).ceil().clamp(1.0, 24.0) as usize;
    let mut kernel = vec![0.0f32; radius + 1];
    let inv_two_sigma_sq = 1.0 / (2.0 * sigma * sigma);
    let mut sum = 1.0f32;
    kernel[0] = 1.0;
    for (i, weight) in kernel.iter_mut().enumerate().skip(1) {
        let d = i as f32;
        let k = (-d * d * inv_two_sigma_sq).exp();
        *weight = k;
        sum += 2.0 * k;
    }
    for weight in &mut kernel {
        *weight /= sum;
    }

    let k0 = kernel[0];
    let mut tmp = vec![0.0f32; w * h];
    let mut row_non_zero = vec![false; h];

    // Pass 1 (horizontal): skip completely blank rows and split interior from borders so the
    // interior loop has zero bounds checks and vectorizes cleanly.
    for y in 0..h {
        let row_off = y * w;
        let src_row = &src[row_off..row_off + w];
        let Some(first_nz) = src_row.iter().position(|&v| v != 0.0) else {
            continue;
        };
        let last_nz = src_row.iter().rposition(|&v| v != 0.0).unwrap_or(first_nz);
        row_non_zero[y] = true;

        let x_start = first_nz.saturating_sub(radius);
        let x_end = (last_nz + 1 + radius).min(w);
        let dst_row = &mut tmp[row_off..row_off + w];

        for (o, &v) in dst_row[x_start..x_end]
            .iter_mut()
            .zip(&src_row[x_start..x_end])
        {
            *o = v * k0;
        }

        let mid_start = x_start.max(radius);
        let mid_end = x_end.min(w.saturating_sub(radius));

        // Left border (`x < radius`).
        for x in x_start..mid_start.min(x_end) {
            let mut acc = dst_row[x];
            for (d, &kw) in kernel.iter().enumerate().skip(1) {
                let left = if x >= d { src_row[x - d] } else { 0.0 };
                let right = if x + d < w { src_row[x + d] } else { 0.0 };
                acc += (left + right) * kw;
            }
            dst_row[x] = acc;
        }

        // Branch-free contiguous interior (`radius <= x < w - radius`).
        if mid_start < mid_end {
            let dst_mid = &mut dst_row[mid_start..mid_end];
            for (d, &kw) in kernel.iter().enumerate().skip(1) {
                let left_slice = &src_row[mid_start - d..mid_end - d];
                let right_slice = &src_row[mid_start + d..mid_end + d];
                for ((o, &l), &r) in dst_mid.iter_mut().zip(left_slice).zip(right_slice) {
                    *o += (l + r) * kw;
                }
            }
        }

        // Right border (`x >= w - radius`).
        let right_start = mid_end.max(mid_start).max(x_start);
        for x in right_start..x_end {
            let mut acc = dst_row[x];
            for (d, &kw) in kernel.iter().enumerate().skip(1) {
                let left = if x >= d { src_row[x - d] } else { 0.0 };
                let right = if x + d < w { src_row[x + d] } else { 0.0 };
                acc += (left + right) * kw;
            }
            dst_row[x] = acc;
        }
    }

    // Pass 2 (vertical): accumulate full contiguous rows instead of strided column reads,
    // skipping any tap whose source row is completely zero.
    let mut dst = vec![0.0f32; w * h];
    for y in 0..h {
        let dst_row = &mut dst[y * w..(y + 1) * w];
        if row_non_zero[y] {
            let center_row = &tmp[y * w..(y + 1) * w];
            for (o, &v) in dst_row.iter_mut().zip(center_row) {
                *o = v * k0;
            }
        }
        for (d, &kw) in kernel.iter().enumerate().skip(1) {
            let up_row = (y >= d && row_non_zero[y - d])
                .then(|| &tmp[(y - d) * w..(y - d + 1) * w]);
            let down_row = (y + d < h && row_non_zero[y + d])
                .then(|| &tmp[(y + d) * w..(y + d + 1) * w]);
            match (up_row, down_row) {
                (Some(up), Some(dn)) => {
                    for ((o, &u), &v) in dst_row.iter_mut().zip(up).zip(dn) {
                        *o += (u + v) * kw;
                    }
                }
                (Some(up), None) => {
                    for (o, &u) in dst_row.iter_mut().zip(up) {
                        *o += u * kw;
                    }
                }
                (None, Some(dn)) => {
                    for (o, &v) in dst_row.iter_mut().zip(dn) {
                        *o += v * kw;
                    }
                }
                (None, None) => {}
            }
        }
    }
    dst
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separable_gaussian_preserves_mass_and_decays_smoothly() {
        let (w, h) = (33, 33);
        let mut src = vec![0.0f32; w * h];
        src[16 * w + 16] = 1.0;

        let blurred = separable_gaussian_blur(&src, w, h, 2.0);
        let total: f32 = blurred.iter().sum();
        assert!(
            (total - 1.0).abs() < 1e-3,
            "normalized Gaussian should preserve unit mass, got {total}"
        );

        let center = blurred[16 * w + 16];
        let d1 = blurred[16 * w + 17];
        let d2 = blurred[16 * w + 18];
        let d4 = blurred[16 * w + 20];
        assert!(center > d1 && d1 > d2 && d2 > d4 && d4 > 0.0);
    }

    fn naive_separable_gaussian_blur(src: &[f32], w: usize, h: usize, sigma: f32) -> Vec<f32> {
        if w == 0 || h == 0 || sigma < 0.15 {
            return src.to_vec();
        }
        let radius = (sigma * 3.0).ceil().clamp(1.0, 24.0) as usize;
        let mut kernel = vec![0.0f32; radius + 1];
        let inv_two_sigma_sq = 1.0 / (2.0 * sigma * sigma);
        let mut sum = 1.0f32;
        kernel[0] = 1.0;
        for (i, weight) in kernel.iter_mut().enumerate().skip(1) {
            let d = i as f32;
            let k = (-d * d * inv_two_sigma_sq).exp();
            *weight = k;
            sum += 2.0 * k;
        }
        for weight in &mut kernel {
            *weight /= sum;
        }
        let mut tmp = vec![0.0f32; w * h];
        for y in 0..h {
            let row = y * w;
            for x in 0..w {
                let mut acc = src[row + x] * kernel[0];
                for (d, &kw) in kernel.iter().enumerate().skip(1) {
                    let left = if x >= d { src[row + x - d] } else { 0.0 };
                    let right = if x + d < w { src[row + x + d] } else { 0.0 };
                    acc += (left + right) * kw;
                }
                tmp[row + x] = acc;
            }
        }
        let mut dst = vec![0.0f32; w * h];
        for y in 0..h {
            let row = y * w;
            for x in 0..w {
                let mut acc = tmp[row + x] * kernel[0];
                for (d, &kw) in kernel.iter().enumerate().skip(1) {
                    let up = if y >= d { tmp[(y - d) * w + x] } else { 0.0 };
                    let down = if y + d < h { tmp[(y + d) * w + x] } else { 0.0 };
                    acc += (up + down) * kw;
                }
                dst[row + x] = acc;
            }
        }
        dst
    }

    #[test]
    fn fast_separable_gaussian_matches_naive_reference_across_edges_and_sparse_rows() {
        // Test narrow buffers (w < 2 * radius), edges, corners, and sparse menu-like bands.
        for &(w, h, sigma) in &[
            (5usize, 7usize, 3.0f32),
            (64, 96, 1.275),
            (120, 160, 3.0),
        ] {
            let mut src = vec![0.0f32; w * h];
            // Corners and edges.
            src[0] = 1.0;
            src[w - 1] = 0.75;
            src[(h - 1) * w] = 0.5;
            src[h * w - 1] = 0.9;
            // Sparse horizontal text-like bands separated by blank rows.
            for row_band in [2usize, h / 2, h.saturating_sub(3)] {
                if row_band < h {
                    for x in (w / 6)..(w * 5 / 6).min(w) {
                        src[row_band * w + x] = ((x * 37 + row_band * 13) % 255) as f32 / 255.0;
                    }
                }
            }
            let expected = naive_separable_gaussian_blur(&src, w, h, sigma);
            let actual = separable_gaussian_blur(&src, w, h, sigma);
            assert_eq!(actual.len(), expected.len());
            let mut max_diff = 0.0f32;
            for (&a, &e) in actual.iter().zip(expected.iter()) {
                max_diff = max_diff.max((a - e).abs());
            }
            assert!(
                max_diff < 1e-6,
                "w={w} h={h} sigma={sigma}: fast blur diverged by {max_diff}"
            );
        }
    }

    #[test]
    fn composite_clear_text_layer_matches_naive_reference_pixel_for_pixel() {
        let (w, h, scale) = (96usize, 80usize, 1.5f32);
        let mut text_layer = vec![0u32; w * h];
        for y in [12usize, 13, 14, 42, 43, 44] {
            for x in 10..78 {
                let a = ((x * 29 + y * 17) % 256) as u32;
                let premul = a; // white glyph premultiplied
                text_layer[y * w + x] = premul | (premul << 8) | (premul << 16) | (a << 24);
            }
        }
        let mut actual = vec![0x2018_1410u32; w * h];
        composite_clear_text_layer_bgra(&mut actual, &text_layer, w, h, scale);

        // Build naive reference using `naive_separable_gaussian_blur` + `sample_y_linear`.
        let mut expected = vec![0x2018_1410u32; w * h];
        let mut raw_mask = vec![0.0f32; w * h];
        for i in 0..(w * h) {
            let a = (text_layer[i] >> 24) & 0xff;
            if a != 0 {
                raw_mask[i] = a as f32 / 255.0;
            }
        }
        let blur_tight = naive_separable_gaussian_blur(&raw_mask, w, h, SIGMA_TIGHT_LOG * scale);
        let blur_soft = naive_separable_gaussian_blur(&raw_mask, w, h, SIGMA_SOFT_LOG * scale);
        let off1_y = OFFSET_TIGHT_Y_LOG * scale;
        let off2_y = OFFSET_SOFT_Y_LOG * scale;
        for y in 0..h {
            for x in 0..w {
                let idx = y * w + x;
                let s1 = (sample_y_linear(&blur_tight, w, h, x, y as f32 - off1_y) * ALPHA_TIGHT)
                    .clamp(0.0, 1.0);
                let s2 = (sample_y_linear(&blur_soft, w, h, x, y as f32 - off2_y) * ALPHA_SOFT)
                    .clamp(0.0, 1.0);
                let sa = 1.0 - (1.0 - s1) * (1.0 - s2);
                let mut acc = expected[idx];
                if sa > 1e-4 {
                    let sa_u = (sa * 255.0).round().clamp(0.0, 255.0) as u32;
                    let sr_u = (SHADOW_R * sa * 255.0).round().clamp(0.0, 255.0) as u32;
                    let sg_u = (SHADOW_G * sa * 255.0).round().clamp(0.0, 255.0) as u32;
                    let sb_u = (SHADOW_B * sa * 255.0).round().clamp(0.0, 255.0) as u32;
                    let sh_px = sb_u | (sg_u << 8) | (sr_u << 16) | (sa_u << 24);
                    acc = over_bgra_premul(sh_px, acc);
                }
                let fg_px = text_layer[idx];
                if (fg_px >> 24) != 0 {
                    acc = over_bgra_premul(fg_px, acc);
                }
                expected[idx] = acc;
            }
        }
        assert_eq!(
            actual, expected,
            "optimized Clear text shadow composite must be bit-identical to naive reference"
        );
    }

    #[test]
    fn gpui_additive_alpha_compensation_keeps_antialiased_edge_smooth_over_white() {
        let dst_a = 0.20f32;
        let dst_rgb = 0.06 * dst_a;
        let sa = 0.45f32;
        let eval_screen_on_white = |fa: f32| {
            let (r, _g, _b, a) =
                compensate_gpui_additive_alpha(0.98, 0.98, 0.98, fa, sa, 1.0 - dst_a);
            // Simulate GPUI's exact D3D11 blend state (SRC_ALPHA/INV_SRC_ALPHA, ONE/ONE)
            // followed by DWM premultiplied compositing over pure white (1.0).
            let final_rgb = r * a + dst_rgb * (1.0 - a);
            let final_a = (a + dst_a).min(1.0);
            final_rgb + 1.0 * (1.0 - final_a)
        };
        let s0 = eval_screen_on_white(0.0);
        let s50 = eval_screen_on_white(0.5);
        let s100 = eval_screen_on_white(1.0);
        // Mid-coverage AA pixel must sit smoothly near the midpoint (not crushed down to shadow).
        let mid = 0.5 * (s0 + s100);
        assert!(
            (s50 - mid).abs() < 0.05,
            "AA midpoint should stay smooth: s0={s0:.3}, s50={s50:.3}, s100={s100:.3}, mid={mid:.3}"
        );
    }

    #[test]
    fn clear_menu_text_shadow_adds_halo_around_white_glyphs_without_darkening_core() {
        let (w, h) = (32usize, 24usize);
        let mut dst = vec![0u32; w * h];
        let mut text_layer = vec![0u32; w * h];
        // Solid white glyph pixel in the center (premultiplied BGRA = 0xFFFFFFFF).
        let cx = 16;
        let cy = 10;
        text_layer[cy * w + cx] = 0xffff_ffff;

        composite_clear_text_layer_bgra(&mut dst, &text_layer, w, h, 1.5);

        // White glyph core stays crisp full-alpha white.
        assert_eq!(dst[cy * w + cx], 0xffff_ffff);
        // Pixels just below the glyph receive a soft cool-dark shadow halo.
        let halo = dst[(cy + 2) * w + cx];
        let halo_a = halo >> 24;
        assert!(
            halo_a > 0 && halo_a < 180,
            "expected soft shadow halo, got a={halo_a}"
        );
    }
}

//! Minimal CPU premultiplied-BGRA helpers for static `bg_overlay` / `fg_overlay`
//! (rasterized once on open or theme change; 0ms CPU during animation).

use windows::Win32::Graphics::DirectWrite::{
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_METRICS,
};

use super::primitive::UiLabelPaint;
use crate::{
    config::UiFontPreset,
    dwrite::{self, FontPair, LayoutOptions, correct_alpha, unpack_rgba},
    fonts::resolve_font_spec,
    taskbar::popup::canvas::over_rounded,
};

/// Paints a crisp 1px hairline horizontal divider into `pixels` (premultiplied BGRA).
pub fn paint_divider(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    x0_dp: f32,
    x1_dp: f32,
    y_dp: f32,
    rgba: u32,
    scale: f32,
) {
    let x0 = (x0_dp * scale).round().clamp(0.0, width as f32) as i32;
    let x1 = (x1_dp * scale).round().clamp(0.0, width as f32) as i32;
    let y = (y_dp * scale).round() as i32;
    if y < 0 || y >= height || x0 >= x1 {
        return;
    }
    let (r, g, b, a) = unpack_rgba(rgba);
    if a == 0 {
        return;
    }
    let pr = r * a / 255;
    let pg = g * a / 255;
    let pb = b * a / 255;
    let src = pb | (pg << 8) | (pr << 16) | (a << 24);
    let row_off = (y * width) as usize;
    for x in x0..x1 {
        let idx = row_off + x as usize;
        pixels[idx] = over_rounded(src, pixels[idx]);
    }
}

/// Alpha-composites a straight-alpha RGBA bitmap (`src_w x src_h`, 4 bytes per pixel) into
/// `pixels` (premultiplied BGRA), Lanczos-resampled to the physical size of the logical rect
/// `(x_dp, y_dp, w_dp x h_dp)`. Pixels outside the buffer are clipped.
#[allow(clippy::too_many_arguments)]
pub fn paint_rgba_image(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    rgba: &[u8],
    src_w: u32,
    src_h: u32,
    x_dp: f32,
    y_dp: f32,
    w_dp: f32,
    h_dp: f32,
    scale: f32,
) {
    let dst_w = (w_dp * scale).round().max(1.0) as u32;
    let dst_h = (h_dp * scale).round().max(1.0) as u32;
    let Some(src) = image::RgbaImage::from_raw(src_w, src_h, rgba.to_vec()) else {
        return;
    };
    let scaled = if (src_w, src_h) == (dst_w, dst_h) {
        src
    } else {
        image::imageops::resize(&src, dst_w, dst_h, image::imageops::FilterType::Lanczos3)
    };
    let x0 = (x_dp * scale).round() as i32;
    let y0 = (y_dp * scale).round() as i32;
    for (sx, sy, px) in scaled.enumerate_pixels() {
        let dx = x0 + sx as i32;
        let dy = y0 + sy as i32;
        if dx < 0 || dy < 0 || dx >= width || dy >= height {
            continue;
        }
        let [r, g, b, a] = px.0.map(u32::from);
        if a == 0 {
            continue;
        }
        let src_px = (b * a / 255) | ((g * a / 255) << 8) | ((r * a / 255) << 16) | (a << 24);
        let idx = (dy * width + dx) as usize;
        pixels[idx] = over_rounded(src_px, pixels[idx]);
    }
}

/// Paints DirectWrite `NATURAL_SYMMETRIC` crisp static labels (Google Sans + MiSans) into `pixels`.
pub fn paint_labels(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    labels: &[UiLabelPaint],
    scale: f32,
) {
    if labels.is_empty() || width <= 0 || height <= 0 {
        return;
    }
    let scale = scale.max(1.0);
    let _ = dwrite::with_context(|draw| {
        for label in labels {
            if label.text.is_empty() {
                continue;
            }
            let spec = resolve_font_spec(
                UiFontPreset::GoogleSans,
                label.cjk_weight.clamp(100, 900) as u16,
            );
            let pair = FontPair {
                latin_family: spec.primary_family,
                latin_weight: label.latin_weight,
                cjk_family: spec.cjk_family,
                cjk_weight: spec.cjk_weight.round() as i32,
            };
            let font_px = label.font_px * scale;
            let box_x = (label.rect.x * scale).round();
            let box_y = (label.rect.y * scale).round();
            let box_w = (label.rect.w * scale).round().max(1.0);
            let box_h = (label.rect.h * scale).round().max(1.0);

            let layout = draw.create_layout(
                &label.text,
                pair,
                LayoutOptions {
                    font_px,
                    max_width: box_w,
                    max_height: box_h * 2.0,
                    align: if label.centered {
                        DWRITE_TEXT_ALIGNMENT_CENTER
                    } else {
                        DWRITE_TEXT_ALIGNMENT_LEADING
                    },
                    no_wrap: true,
                    trim_ellipsis: true,
                },
            )?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            if unsafe { layout.GetMetrics(&mut metrics) }.is_err() {
                continue;
            }
            let draw_y = box_y + ((box_h - metrics.height) * 0.5).round();
            let (r, g, b, a_col) = unpack_rgba(label.color);
            let a_scale = a_col as f32 / 255.0;

            draw.rasterize_glyph_runs(
                &layout,
                box_x,
                draw_y,
                true,
                false,
                &mut |left, top, tex_w, tex_h, alpha| {
                    for row in 0..tex_h {
                        for col in 0..tex_w {
                            let raw = alpha[(row * tex_w + col) as usize];
                            if raw == 0 {
                                continue;
                            }
                            let px = left + col;
                            let py = top + row;
                            if px < 0 || py < 0 || px >= width || py >= height {
                                continue;
                            }
                            let corrected =
                                correct_alpha(raw as f32 / 255.0, r, g, b) * a_scale;
                            let cov = (corrected * 255.0).round().clamp(0.0, 255.0) as u32;
                            if cov == 0 {
                                continue;
                            }
                            let pr = r * cov / 255;
                            let pg = g * cov / 255;
                            let pb = b * cov / 255;
                            let src = pb | (pg << 8) | (pr << 16) | (cov << 24);
                            let idx = (py * width + px) as usize;
                            pixels[idx] = over_rounded(src, pixels[idx]);
                        }
                    }
                },
            )?;
        }
        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_rgba_image_composites_premultiplied_and_clips() {
        // 2x2: opaque red, transparent, half-alpha green, opaque blue.
        let rgba = [
            255, 0, 0, 255, //
            0, 0, 0, 0, //
            0, 255, 0, 128, //
            0, 0, 255, 255,
        ];
        let mut px = vec![0u32; 4 * 4];
        paint_rgba_image(&mut px, 4, 4, &rgba, 2, 2, 1.0, 1.0, 2.0, 2.0, 1.0);
        // Opaque red lands at (1,1) as premultiplied BGRA 0xFFFF0000.
        assert_eq!(px[1 * 4 + 1], 0xFFFF_0000);
        // Fully transparent source pixel leaves destination untouched.
        assert_eq!(px[1 * 4 + 2], 0);
        // Opaque blue at (2,2).
        assert_eq!(px[2 * 4 + 2], 0xFF00_00FF);
        // Pixels outside the rect stay untouched.
        assert_eq!(px[0], 0);

        // Clipping: rect hanging off the buffer edge must not panic or wrap.
        let mut clip = vec![0u32; 4 * 4];
        paint_rgba_image(&mut clip, 4, 4, &rgba, 2, 2, 3.0, 3.0, 2.0, 2.0, 1.0);
        assert_eq!(clip[3 * 4 + 3], 0xFFFF_0000);
        assert!(clip[..3 * 4].iter().all(|&p| p == 0));
    }
}

//! Reusable CPU premultiplied-BGRA helpers for `glass_ui` (Pass 2 tracks/cards and Pass 4
//! crisp DirectWrite `NATURAL_SYMMETRIC` labels).

use windows::Win32::Graphics::DirectWrite::{
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_METRICS,
};

use super::primitive::{TrackPaint, UiLabelPaint, UiRect};
use super::spring::lerp_rgba;
use crate::{
    config::UiFontPreset,
    dwrite::{self, FontPair, LayoutOptions, correct_alpha, unpack_rgba},
    fonts::resolve_font_spec,
    taskbar::popup::canvas::{fill_squircle, over_rounded},
};

/// Paints a translucent rounded card into `pixels` (premultiplied BGRA).
pub fn paint_card(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    rect: UiRect,
    corner_dp: f32,
    fill_rgba: u32,
    scale: f32,
) {
    let l = (rect.x * scale).round() as i32;
    let t = (rect.y * scale).round() as i32;
    let r = ((rect.x + rect.w) * scale).round() as i32;
    let b = ((rect.y + rect.h) * scale).round() as i32;
    fill_squircle(
        pixels,
        width,
        height,
        l,
        t,
        r,
        b,
        corner_dp * scale,
        2.8,
        fill_rgba,
        over_rounded,
    );
}

/// Paints a Toggle or Slider pill track into Pass 2 (`bg_overlay`) so Pass 3's HLSL droplet
/// lens refracts the real track pixels directly on the GPU.
pub fn paint_track(pixels: &mut [u32], width: i32, height: i32, track: &TrackPaint, scale: f32) {
    let l = (track.rect.x * scale).round() as i32;
    let t = (track.rect.y * scale).round() as i32;
    let r = ((track.rect.x + track.rect.w) * scale).round() as i32;
    let b = ((track.rect.y + track.rect.h) * scale).round() as i32;
    let radius = (track.rect.h * 0.5 * scale).max(1.0);

    if track.full_pill_crossfade {
        let color = lerp_rgba(track.track_rgba, track.active_rgba, track.fill_fraction);
        fill_squircle(
            pixels,
            width,
            height,
            l,
            t,
            r,
            b,
            radius,
            2.0,
            color,
            over_rounded,
        );
    } else {
        fill_squircle(
            pixels,
            width,
            height,
            l,
            t,
            r,
            b,
            radius,
            2.0,
            track.track_rgba,
            over_rounded,
        );
        let fill_w = (track.rect.w * track.fill_fraction.clamp(0.0, 1.0) * scale).round() as i32;
        let min_w = (track.rect.h * scale).round() as i32;
        if fill_w > 1 {
            let active_r = (l + fill_w.max(min_w)).min(r);
            fill_squircle(
                pixels,
                width,
                height,
                l,
                t,
                active_r,
                b,
                radius,
                2.0,
                track.active_rgba,
                over_rounded,
            );
        }
    }
}

/// Paints DirectWrite `NATURAL_SYMMETRIC` crisp labels (Google Sans + MiSans) into `pixels`.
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

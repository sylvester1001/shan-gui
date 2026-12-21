//! Menu text as a DirectWrite coverage mask, using the bar's Latin and CJK faces.
//!
//! Uses `DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC` with GPUI's gamma=1.8 contrast
//! correction so menu text matches the taskbar's fullness and 2D anti-aliasing.

use anyhow::{Context, Result};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_METRICS,
};

use crate::dwrite::{self, FontPair, LayoutOptions, correct_alpha, unpack_rgba};
use crate::fonts::MenuFonts;

const FONT_PX: f32 = 12.0;

pub(crate) struct LabelPaint {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub color: u32,
}

pub(crate) struct GlyphPaint {
    pub glyph: char,
    pub x: f32,
    pub y: f32,
    pub box_size: f32,
    pub font_px: f32,
    pub color: u32,
}

fn menu_font_pair(fonts: &MenuFonts) -> FontPair<'_> {
    FontPair {
        latin_family: &fonts.latin_family,
        latin_weight: fonts.latin_weight,
        cjk_family: &fonts.cjk_family,
        cjk_weight: fonts.cjk_weight,
    }
}

pub(crate) fn warm_draw_context() {
    let _ = dwrite::with_context(|_| Ok(()));
}

pub(crate) fn text_size(text: &str, fonts: &MenuFonts, scale: f32) -> Result<(i32, i32)> {
    dwrite::with_context(|draw| {
        let size = FONT_PX * scale.max(1.0);
        let layout = draw.create_layout(
            text,
            menu_font_pair(fonts),
            LayoutOptions {
                font_px: size,
                max_width: 10_000.0,
                max_height: size * 4.0,
                align: DWRITE_TEXT_ALIGNMENT_LEADING,
                no_wrap: false,
                trim_ellipsis: false,
            },
        )?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        unsafe { layout.GetMetrics(&mut metrics) }.context("text metrics")?;
        Ok((
            metrics.width.round().max(1.0) as i32,
            metrics.height.round().max(1.0) as i32,
        ))
    })
}

/// Draws labels into `pixels` (premultiplied BGRA). Existing pixels stay underneath.
/// The origin is snapped to whole pixels. Nothing here blurs or fades the glyphs.
pub(crate) fn paint_labels(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    labels: &[LabelPaint],
    fonts: &MenuFonts,
    scale: f32,
) -> Result<()> {
    if labels.is_empty() || width <= 0 || height <= 0 {
        return Ok(());
    }
    let size = FONT_PX * scale.max(1.0);
    dwrite::with_context(|draw| {
        for label in labels {
            let (r, g, b, a_color) = unpack_rgba(label.color);
            let a_scale = a_color as f32 / 255.0;
            let layout = draw.create_layout(
                &label.text,
                menu_font_pair(fonts),
                LayoutOptions {
                    font_px: size,
                    max_width: (width as f32) - label.x,
                    max_height: size * 4.0,
                    align: DWRITE_TEXT_ALIGNMENT_LEADING,
                    no_wrap: false,
                    trim_ellipsis: false,
                },
            )?;
            draw.rasterize_glyph_runs(
                &layout,
                label.x.round(),
                label.y.round(),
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
                            let corrected = correct_alpha(raw as f32 / 255.0, r, g, b) * a_scale;
                            let coverage = (corrected * 255.0).round().clamp(0.0, 255.0) as u32;
                            if coverage == 0 {
                                continue;
                            }
                            let src = premul(r, g, b, coverage);
                            let index = (py * width + px) as usize;
                            pixels[index] = over(src, pixels[index]);
                        }
                    }
                },
            )?;
        }
        Ok(())
    })
}

/// Draws single-codepoint `Segoe Fluent Icons` glyphs centered inside each `(x, y, box_size, box_size)`
/// slot into `pixels` (premultiplied BGRA). Uses DirectWrite with the same contrast curve as labels.
pub(crate) fn paint_fluent_glyphs(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    glyphs: &[GlyphPaint],
) -> Result<()> {
    if glyphs.is_empty() || width <= 0 || height <= 0 {
        return Ok(());
    }
    let font_pair = FontPair {
        latin_family: "Segoe Fluent Icons",
        latin_weight: 400,
        cjk_family: "Segoe Fluent Icons",
        cjk_weight: 400,
    };
    dwrite::with_context(|draw| {
        let mut buf = [0u8; 4];
        for g in glyphs {
            let text = g.glyph.encode_utf8(&mut buf);
            let (r, g_c, b, a_color) = unpack_rgba(g.color);
            let a_scale = a_color as f32 / 255.0;
            let layout = draw.create_layout(
                text,
                font_pair,
                LayoutOptions {
                    font_px: g.font_px.max(1.0),
                    max_width: g.box_size.max(1.0),
                    max_height: g.box_size.max(1.0) * 2.0,
                    align: DWRITE_TEXT_ALIGNMENT_CENTER,
                    no_wrap: true,
                    trim_ellipsis: false,
                },
            )?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            let draw_y = if unsafe { layout.GetMetrics(&mut metrics) }.is_ok() {
                g.y + (g.box_size - metrics.height) * 0.5
            } else {
                g.y + (g.box_size - g.font_px) * 0.5
            };
            draw.rasterize_glyph_runs(
                &layout,
                g.x.round(),
                draw_y.round(),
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
                                correct_alpha(raw as f32 / 255.0, r, g_c, b) * a_scale;
                            let coverage = (corrected * 255.0).round().clamp(0.0, 255.0) as u32;
                            if coverage == 0 {
                                continue;
                            }
                            let src = premul(r, g_c, b, coverage);
                            let index = (py * width + px) as usize;
                            pixels[index] = over(src, pixels[index]);
                        }
                    }
                },
            )?;
        }
        Ok(())
    })
}

/// Binary-searches the longest character prefix + `"…"` that fits within `max_px`.
pub(crate) fn fit_label_ellipsis(
    label: &str,
    max_px: i32,
    fonts: &MenuFonts,
    scale: f32,
) -> String {
    if let Ok((w, _)) = text_size(label, fonts, scale) {
        if w <= max_px {
            return label.to_string();
        }
    }
    let chars: Vec<char> = label.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect::<String>() + "…";
        let fits = text_size(&candidate, fonts, scale)
            .map(|(w, _)| w <= max_px)
            .unwrap_or(false);
        if fits {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        "…".to_string()
    } else {
        chars[..lo].iter().collect::<String>() + "…"
    }
}

fn premul(r: u32, g: u32, b: u32, coverage: u32) -> u32 {
    let r = r * coverage / 255;
    let g = g * coverage / 255;
    let b = b * coverage / 255;
    b | (g << 8) | (r << 16) | (coverage << 24)
}

fn over(src: u32, dst: u32) -> u32 {
    let sa = src >> 24;
    let inv = 255 - sa;
    let channel = |src_c: u32, dst_c: u32| src_c + dst_c * inv / 255;
    let b = channel(src & 0xff, dst & 0xff);
    let g = channel((src >> 8) & 0xff, (dst >> 8) & 0xff);
    let r = channel((src >> 16) & 0xff, (dst >> 16) & 0xff);
    let a = sa + ((dst >> 24) * inv / 255);
    b | (g << 8) | (r << 16) | (a << 24)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_glyphs_are_grayscale_and_the_fringe_stays_on_the_stem() {
        let fonts = MenuFonts {
            latin_family: "Segoe UI".to_string(),
            latin_weight: 600,
            cjk_family: "Segoe UI".to_string(),
            cjk_weight: 600,
        };
        let mut pixels = vec![0u32; 160 * 96];
        paint_labels(
            &mut pixels,
            160,
            96,
            &[LabelPaint {
                text: "H".to_string(),
                x: 16.0,
                y: 12.0,
                color: 0xf8fafcff,
            }],
            &fonts,
            3.0,
        )
        .expect("paint");

        let mut solid = Vec::new();
        let mut partial = Vec::new();
        for y in 0..96 {
            for x in 0..160 {
                let a = pixels[(y * 160 + x) as usize] >> 24;
                if a >= 180 {
                    solid.push((x, y));
                } else if a >= 16 {
                    partial.push((x, y));
                }
            }
        }
        assert!(!solid.is_empty(), "stem should be opaque");
        assert!(!partial.is_empty(), "edge should be grayscale, not bilevel");
        for (x, y) in partial {
            let near = solid
                .iter()
                .any(|&(sx, sy): &(i32, i32)| (sx - x).abs() <= 2 && (sy - y).abs() <= 2);
            assert!(near, "coverage at ({x},{y}) sits away from the stem");
        }
    }
}

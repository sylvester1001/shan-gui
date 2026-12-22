//! Minimal modern rounded-rectangle multi-window count badge (`#0B0D12` black fill + crisp
//! white DirectWrite numeral, zero border, zero outer halo shadow).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use gpui::{Bounds, Corners, RenderImage, Size, Window, point, px, rgba};
use image::{Frame, ImageBuffer, Rgba};
use smallvec::SmallVec;
use windows::Win32::Graphics::DirectWrite::{DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_METRICS};

use crate::{
    config::UiFontPreset,
    dwrite::{self, FontPair, LayoutOptions, correct_alpha},
    fonts::resolve_font_spec,
    ui::text_shadow,
};

/// Sleek translucent deep black fill (~72% opacity) used uniformly across all themes.
pub(in crate::ui) const BADGE_BG: u32 = 0x0b0d12b8;
pub(in crate::ui) const BADGE_HEIGHT_DP: f32 = 15.0;
pub(in crate::ui) const BADGE_RADIUS_DP: f32 = 4.5;

const MAX_CACHED_GLYPHS: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    label: String,
    scale_x100: u32,
}

#[derive(Clone)]
pub(in crate::ui) struct CachedCountBadge {
    pub glyph: Arc<RenderImage>,
    pub width_px: i32,
    pub height_px: i32,
}

fn format_count(count: usize) -> String {
    if count > 99 {
        "99+".to_string()
    } else {
        count.to_string()
    }
}

fn badge_size_dp(label: &str) -> (f32, f32) {
    let w = match label.chars().count() {
        0 | 1 => BADGE_HEIGHT_DP,
        2 => 20.0,
        _ => 25.0,
    };
    (w, BADGE_HEIGHT_DP)
}

fn cache() -> &'static Mutex<HashMap<CacheKey, CachedCountBadge>> {
    static CACHE: OnceLock<Mutex<HashMap<CacheKey, CachedCountBadge>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Returns a cached crisp white DirectWrite numeral texture sized 1:1 to the badge's physical box.
pub(in crate::ui) fn cached_count_badge(count: usize, scale: f32) -> Option<CachedCountBadge> {
    let label = format_count(count);
    let scale = scale.max(1.0);
    let key = CacheKey {
        label: label.clone(),
        scale_x100: (scale * 100.0).round() as u32,
    };
    if let Ok(guard) = cache().lock() {
        if let Some(hit) = guard.get(&key) {
            return Some(hit.clone());
        }
    }

    let (w_dp, h_dp) = badge_size_dp(&label);
    let width_px = (w_dp * scale).round().max(1.0) as usize;
    let height_px = (h_dp * scale).round().max(1.0) as usize;

    let mut mask = vec![0.0_f32; width_px * height_px];
    let font_dp = if label.chars().count() >= 3 { 8.5 } else { 9.5 };
    let _ = dwrite::with_context(|draw| {
        let spec = resolve_font_spec(UiFontPreset::GoogleSans, 600);
        let pair = FontPair {
            latin_family: spec.primary_family,
            latin_weight: 600,
            cjk_family: spec.cjk_family,
            cjk_weight: 600,
        };
        let layout = draw.create_layout(
            &label,
            pair,
            LayoutOptions {
                font_px: font_dp * scale,
                max_width: width_px as f32,
                max_height: height_px as f32 * 1.5,
                align: DWRITE_TEXT_ALIGNMENT_CENTER,
                no_wrap: true,
                trim_ellipsis: false,
            },
        )?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        if unsafe { layout.GetMetrics(&mut metrics) }.is_err() {
            return Ok(());
        }
        let draw_y = ((height_px as f32 - metrics.height) * 0.5 - 0.25 * scale).round();
        draw.rasterize_glyph_runs(&layout, 0.0, draw_y, true, false, &mut |left,
                                                                           top,
                                                                           tex_w,
                                                                           tex_h,
                                                                           alpha| {
            for row in 0..tex_h {
                for col in 0..tex_w {
                    let raw = alpha[(row * tex_w + col) as usize];
                    if raw == 0 {
                        continue;
                    }
                    let x = left + col;
                    let y = top + row;
                    if x < 0 || y < 0 || x >= width_px as i32 || y >= height_px as i32 {
                        continue;
                    }
                    let cov = correct_alpha(raw as f32 / 255.0, 255, 255, 255);
                    let idx = (y as usize) * width_px + (x as usize);
                    mask[idx] = mask[idx] + cov * (1.0 - mask[idx]);
                }
            }
        })?;
        Ok(())
    });

    // Straight-alpha BGRA with white RGB in transparent pixels so linear atlas filtering has zero
    // dark fringe around the crisp white numeral.
    let mut bgra = vec![255u8; width_px * height_px * 4];
    for (i, &cov) in mask.iter().enumerate() {
        bgra[i * 4 + 3] = (cov.clamp(0.0, 1.0) * 255.0).round() as u8;
    }
    crate::atlas_image::zero_outer_alpha_ring(&mut bgra, width_px, height_px);
    let buf = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(width_px as u32, height_px as u32, bgra)?;
    let entry = CachedCountBadge {
        glyph: Arc::new(RenderImage::new(SmallVec::from_elem(Frame::new(buf), 1))),
        width_px: width_px as i32,
        height_px: height_px as i32,
    };

    if let Ok(mut guard) = cache().lock() {
        if guard.len() >= MAX_CACHED_GLYPHS {
            guard.clear();
        }
        guard.insert(key, entry.clone());
    }
    Some(entry)
}

/// Paints the borderless black rounded-rectangle badge and centered white numeral at exact
/// physical window coordinates `(x_phys, y_phys)` inside a GPUI canvas callback.
pub(in crate::ui) fn paint_count_badge(
    window: &mut Window,
    x_phys: f32,
    y_phys: f32,
    badge: &CachedCountBadge,
    scale: f32,
) {
    let quad_bounds = Bounds {
        origin: point(px(x_phys / scale), px(y_phys / scale)),
        size: Size {
            width: px(badge.width_px as f32 / scale),
            height: px(badge.height_px as f32 / scale),
        },
    };
    let mut q = gpui::fill(quad_bounds, rgba(BADGE_BG));
    q.corner_radii = Corners::all(px(BADGE_RADIUS_DP));
    window.paint_quad(q);

    let img_bounds =
        text_shadow::exact_paint_bounds(x_phys, y_phys, badge.width_px, badge.height_px, scale);
    let _ = window.paint_image(
        img_bounds,
        Corners::default(),
        badge.glyph.clone(),
        0,
        false,
    );
}

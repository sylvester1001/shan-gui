//! Cached Gaussian drop-shadow text renderer for `Clear` Liquid Glass mode.
//!
//! GPUI `0.2.2` does not expose a native Gaussian `text_shadow` property. This module
//! renders single-line DirectWrite grayscale text (matching GPUI's `gamma = 1.8` contrast
//! curve and native ellipsis trimming) together with a tight two-layer separable Gaussian
//! shadow into a bounded LRU cache of `RenderImage` tiles.
//!
//! Performance & memory guarantees:
//! - Steady-state frames (120 fps animations, hover, scrolling) hit the HashMap cache in O(1)
//!   with zero DirectWrite calls, zero blur work, and one GPU sprite quad draw.
//! - Cache size is strictly bounded (`MAX_CACHE_ENTRIES = 64`, < ~2.5 MB worst-case at 4K),
//!   and evicted tiles are dropped immediately from GPUI's GPU sprite atlas via `drop_image`.

mod blur;

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use gpui::{
    AnyElement, Bounds, Corners, IntoElement, RenderImage, SharedString, Styled, canvas, point, px,
    size,
};
use image::{Frame, ImageBuffer, Rgba};
use smallvec::SmallVec;
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_LINE_METRICS, DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS,
};

pub(crate) use blur::composite_clear_text_layer_bgra;

use self::blur::{compose_crisp_bgra, compose_shadowed_bgra};
use crate::dwrite::{self, FontPair, LayoutOptions, correct_alpha, unpack_rgba};

/// Logical font size matching GPUI `.text_xs()` (`0.75rem` at 16px root).
const DEFAULT_FONT_PX: f32 = 12.0;

/// Logical padding around the text box so Gaussian tails decay smoothly to zero without clipping.
const PAD_LOG: f32 = 6.0;
/// Compact padding for shadowless crisp labels (just enough for subpixel glyph overhang).
const CRISP_PAD_LOG: f32 = 1.0;

/// Hard LRU cache ceiling for rasterized labels & utility glyphs (< ~2.5 MB worst-case at 4K).
const MAX_CACHE_ENTRIES: usize = 64;
/// Hard ceiling for intrinsic width measurements (tiny 4-byte entries).
const MAX_WIDTH_CACHE_ENTRIES: usize = 128;
/// Width quantization step (physical pixels) for truncated labels so 1-3 px flex jitter
/// never thrashes GPUI 0.2.2's `DirectXAtlas` (whose `remove()` does not reclaim tile slots).
const TRUNCATED_WIDTH_QUANT_PHYS: i32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum TextAlign {
    Leading,
    Center,
    Trailing,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct ShadowFontSpec {
    pub latin_family: String,
    pub latin_weight: i32,
    pub cjk_family: String,
    pub cjk_weight: i32,
    /// Logical font size in hundredths of a pixel (e.g. `1200` = 12.0px).
    pub font_px_x100: u16,
}

impl ShadowFontSpec {
    pub(super) fn new(
        latin_family: String,
        latin_weight: i32,
        cjk_family: String,
        cjk_weight: i32,
    ) -> Self {
        Self::with_size(
            latin_family,
            latin_weight,
            cjk_family,
            cjk_weight,
            DEFAULT_FONT_PX,
        )
    }

    pub(super) fn with_size(
        latin_family: String,
        latin_weight: i32,
        cjk_family: String,
        cjk_weight: i32,
        font_px: f32,
    ) -> Self {
        Self {
            latin_family,
            latin_weight,
            cjk_family,
            cjk_weight,
            font_px_x100: (font_px * 100.0).round() as u16,
        }
    }

    fn font_px(&self) -> f32 {
        self.font_px_x100 as f32 / 100.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    text: String,
    color: u32,
    font: ShadowFontSpec,
    max_w_phys: i32,
    h_phys: i32,
    align: TextAlign,
    scale_x100: u16,
    /// Alpha (0..255) already written into GPUI's transparent backbuffer behind this label
    /// (e.g. tab pill fill or right-zone capsule). Used to compensate GPUI Windows's
    /// `DestBlendAlpha = ONE` blend state so anti-aliased glyph edges never over-darken.
    dst_alpha_u8: u8,
    /// True in `Clear` mode (adds dual-layer Gaussian drop shadow); false in `Dark`/`Frost`
    /// (pure DirectWrite 2D anti-aliased glyphs with zero blur overhead).
    with_shadow: bool,
}

#[derive(Clone)]
struct CachedLabel {
    image: Arc<RenderImage>,
    img_w: i32,
    img_h: i32,
    pad_phys: i32,
    /// Physical content width actually drawn inside `[pad_phys .. pad_phys + content_w]`.
    content_w_phys: i32,
    align: TextAlign,
    last_used: u64,
}

struct BoundedLabelCache {
    max_entries: usize,
    tick: u64,
    entries: HashMap<CacheKey, CachedLabel>,
}

impl BoundedLabelCache {
    fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            tick: 0,
            entries: HashMap::new(),
        }
    }

    fn get(&mut self, key: &CacheKey) -> Option<CachedLabel> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.last_used = tick;
        Some(entry.clone())
    }

    fn insert(&mut self, key: CacheKey, mut value: CachedLabel) -> Vec<Arc<RenderImage>> {
        self.tick = self.tick.wrapping_add(1);
        value.last_used = self.tick;
        let mut evicted = Vec::new();
        if let Some(old) = self.entries.insert(key, value) {
            evicted.push(old.image);
        }
        while self.entries.len() > self.max_entries {
            if let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            {
                if let Some(removed) = self.entries.remove(&oldest_key) {
                    evicted.push(removed.image);
                }
            } else {
                break;
            }
        }
        evicted
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct WidthKey {
    text: String,
    font: ShadowFontSpec,
    scale_x100: u16,
}

thread_local! {
    static LABEL_CACHE: RefCell<BoundedLabelCache> =
        RefCell::new(BoundedLabelCache::new(MAX_CACHE_ENTRIES));
    static WIDTH_CACHE: RefCell<HashMap<WidthKey, f32>> = RefCell::new(HashMap::new());
    /// Hysteresis memory of the last quantized truncation width per `(text, font, scale)` so
    /// ±1px Taffy layout rounding jitter during horizontal animations never oscillates across
    /// a `TRUNCATED_WIDTH_QUANT_PHYS` cliff.
    static STABLE_TRUNC_WIDTH: RefCell<HashMap<WidthKey, i32>> = RefCell::new(HashMap::new());
}

fn shadow_font_pair(font: &ShadowFontSpec) -> FontPair<'_> {
    FontPair {
        latin_family: &font.latin_family,
        latin_weight: font.latin_weight,
        cjk_family: &font.cjk_family,
        cjk_weight: font.cjk_weight,
    }
}

fn dwrite_align(align: TextAlign) -> DWRITE_TEXT_ALIGNMENT {
    match align {
        TextAlign::Leading => DWRITE_TEXT_ALIGNMENT_LEADING,
        TextAlign::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
        TextAlign::Trailing => DWRITE_TEXT_ALIGNMENT_TRAILING,
    }
}

/// Measure intrinsic logical width of a single-line label (cached for 0-cost steady-state calls).
pub(super) fn measure_logical_width(text: &str, font: &ShadowFontSpec, scale: f32) -> f32 {
    if text.is_empty() {
        return 1.0;
    }
    let scale = scale.max(1.0);
    let key = WidthKey {
        text: text.to_string(),
        font: font.clone(),
        scale_x100: (scale * 100.0).round() as u16,
    };
    if let Some(hit) = WIDTH_CACHE.with(|c| c.borrow().get(&key).copied()) {
        return hit;
    }
    let size = font.font_px() * scale;
    let measured = dwrite::with_context(|draw| {
        let layout = draw.create_layout(
            text,
            shadow_font_pair(font),
            LayoutOptions {
                font_px: size,
                max_width: 10_000.0,
                max_height: size * 3.0,
                align: DWRITE_TEXT_ALIGNMENT_LEADING,
                no_wrap: true,
                trim_ellipsis: false,
            },
        )?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        unsafe { layout.GetMetrics(&mut metrics) }.context("shadow text metrics")?;
        Ok((metrics.width / scale).ceil().max(1.0))
    })
    .unwrap_or_else(|_| (text.chars().count() as f32 * font.font_px() * 0.65).max(8.0));

    WIDTH_CACHE.with(|c| {
        let mut map = c.borrow_mut();
        if map.len() >= MAX_WIDTH_CACHE_ENTRIES {
            map.clear();
        }
        map.insert(key, measured);
    });
    measured
}

/// Build a GPUI `Canvas` element that draws `text` with a cached true-Gaussian drop shadow.
///
/// Pass `intrinsic_width_log = None` for flex-growing labels (e.g. taskbar tabs, which use the
/// flex container's exact laid-out width with DirectWrite ellipsis trimming), or `Some(w)` for
/// shrink-wrapped inline labels (e.g. IME and clock).
/// `dst_alpha` (`0.0..=1.0`) is the alpha already painted beneath this label inside GPUI's
/// transparent swapchain (tab pill / right capsule), compensating GPUI's additive alpha blend.
pub(super) fn shadowed_label_element(
    text: SharedString,
    color: u32,
    font: ShadowFontSpec,
    line_height_log: f32,
    align: TextAlign,
    intrinsic_width_log: Option<f32>,
    dst_alpha: f32,
    with_shadow: bool,
) -> AnyElement {
    let text_str = text.to_string();
    let shrink_wrapped = intrinsic_width_log.is_some();
    let dst_alpha_u8 = (dst_alpha.clamp(0.0, 0.95) * 255.0).round() as u8;
    let el = canvas(
        move |_bounds, _window, _cx| {},
        move |bounds, (), window, _cx| {
            if text_str.is_empty() {
                return;
            }
            let scale = window.scale_factor().max(1.0);
            let max_w_phys = (f32::from(bounds.size.width) * scale).round().max(1.0) as i32;
            let h_phys = (f32::from(bounds.size.height) * scale).round().max(1.0) as i32;
            let effective_max_w = match align {
                TextAlign::Center => max_w_phys,
                TextAlign::Leading | TextAlign::Trailing => {
                    if shrink_wrapped {
                        // Shrink-wrapped inline labels (clock time/date, IME) are sized to fit
                        // their full natural width and must never be truncated or quantized down.
                        0
                    } else {
                        let intrinsic_log = measure_logical_width(&text_str, &font, scale);
                        let intrinsic_phys = (intrinsic_log * scale).ceil() as i32;
                        let wkey = WidthKey {
                            text: text_str.clone(),
                            font: font.clone(),
                            scale_x100: (scale * 100.0).round() as u16,
                        };
                        stabilize_cache_max_width(&wkey, intrinsic_phys, max_w_phys)
                    }
                }
            };
            let key = CacheKey {
                text: text_str.clone(),
                color,
                font: font.clone(),
                max_w_phys: effective_max_w,
                h_phys,
                align,
                scale_x100: (scale * 100.0).round() as u16,
                dst_alpha_u8,
                with_shadow,
            };

            let (cached, evicted) = get_or_rasterize(key, scale);
            for old in evicted {
                let _ = window.drop_image(old);
            }
            let Some(label) = cached else {
                return;
            };

            let origin_x_phys = match label.align {
                TextAlign::Leading => {
                    (f32::from(bounds.origin.x) * scale).round() - label.pad_phys as f32
                }
                TextAlign::Center => {
                    let center_phys = (f32::from(bounds.origin.x) * scale).round()
                        + ((f32::from(bounds.size.width) * scale - label.content_w_phys as f32)
                            * 0.5)
                            .round();
                    center_phys - label.pad_phys as f32
                }
                TextAlign::Trailing => {
                    let right_phys =
                        (f32::from(bounds.origin.x + bounds.size.width) * scale).round();
                    right_phys - label.content_w_phys as f32 - label.pad_phys as f32
                }
            };
            let origin_y_phys =
                (f32::from(bounds.origin.y) * scale).round() - label.pad_phys as f32;
            let paint_bounds = exact_paint_bounds(
                origin_x_phys,
                origin_y_phys,
                label.img_w,
                label.img_h,
                scale,
            );
            let _ = window.paint_image(paint_bounds, Corners::default(), label.image, 0, false);
        },
    );

    if let Some(w) = intrinsic_width_log {
        el.w(px(w))
            .h(px(line_height_log))
            .flex_shrink_0()
            .into_any_element()
    } else {
        el.w_full().h(px(line_height_log)).into_any_element()
    }
}

/// Compute logical `Bounds<Pixels>` that survive GPUI's `paint_image` physical-pixel snapping
/// (`bounds.scale(scale).map_origin(floor).map_size(ceil)`) with 100% exact 1:1 texel alignment
/// at fractional DPI scales (1.25, 1.5, 1.75, 2.25, etc.) — preventing +1px bilinear stretching.
pub(in crate::ui) fn exact_paint_bounds(
    origin_x_phys: f32,
    origin_y_phys: f32,
    img_w: i32,
    img_h: i32,
    scale: f32,
) -> Bounds<gpui::Pixels> {
    Bounds {
        origin: point(
            px((origin_x_phys + 0.25) / scale),
            px((origin_y_phys + 0.25) / scale),
        ),
        size: size(
            px((img_w as f32 - 0.25) / scale),
            px((img_h as f32 - 0.25) / scale),
        ),
    }
}

fn get_or_rasterize(key: CacheKey, scale: f32) -> (Option<CachedLabel>, Vec<Arc<RenderImage>>) {
    if let Some(hit) = LABEL_CACHE.with(|c| c.borrow_mut().get(&key)) {
        return (Some(hit), Vec::new());
    }
    let Ok(rendered) = rasterize_shadowed_label(
        &key.text,
        key.color,
        &key.font,
        key.max_w_phys,
        key.h_phys,
        key.align,
        scale,
        key.dst_alpha_u8 as f32 / 255.0,
        key.with_shadow,
    ) else {
        return (None, Vec::new());
    };
    let evicted = LABEL_CACHE.with(|c| c.borrow_mut().insert(key, rendered.clone()));
    (Some(rendered), evicted)
}

/// Normalizes `max_w_phys` for `CacheKey` so unclipped labels share a single cached
/// texture (`0` sentinel) across flex-width changes when tabs open or close, and clipped
/// labels quantize down cleanly to `TRUNCATED_WIDTH_QUANT_PHYS` without overflowing.
fn normalize_cache_max_width(intrinsic_w_phys: i32, max_w_phys: i32) -> i32 {
    if intrinsic_w_phys <= max_w_phys {
        0
    } else {
        ((max_w_phys / TRUNCATED_WIDTH_QUANT_PHYS) * TRUNCATED_WIDTH_QUANT_PHYS).max(1)
    }
}

/// Applies Schmitt-trigger hysteresis around `TRUNCATED_WIDTH_QUANT_PHYS` boundaries so
/// `±1px` layout rounding dither (e.g. `211 <-> 212`) never flips a truncated label's width.
fn apply_trunc_hysteresis(prev_quant: Option<i32>, intrinsic_w_phys: i32, max_w_phys: i32) -> i32 {
    if intrinsic_w_phys <= max_w_phys {
        return 0;
    }
    if let Some(prev) = prev_quant {
        if prev > 0 && max_w_phys >= prev - 1 && max_w_phys <= prev + TRUNCATED_WIDTH_QUANT_PHYS {
            return prev;
        }
    }
    normalize_cache_max_width(intrinsic_w_phys, max_w_phys)
}

fn stabilize_cache_max_width(key: &WidthKey, intrinsic_w_phys: i32, max_w_phys: i32) -> i32 {
    let prev = STABLE_TRUNC_WIDTH.with(|c| c.borrow().get(key).copied());
    let next = apply_trunc_hysteresis(prev, intrinsic_w_phys, max_w_phys);
    STABLE_TRUNC_WIDTH.with(|c| {
        let mut map = c.borrow_mut();
        if next == 0 {
            map.remove(key);
        } else {
            if map.len() >= MAX_WIDTH_CACHE_ENTRIES && !map.contains_key(key) {
                map.clear();
            }
            map.insert(key.clone(), next);
        }
    });
    next
}

#[allow(clippy::too_many_arguments)]
fn rasterize_shadowed_label(
    text: &str,
    color: u32,
    font: &ShadowFontSpec,
    max_w_phys: i32,
    h_phys: i32,
    align: TextAlign,
    scale: f32,
    dst_alpha: f32,
    with_shadow: bool,
) -> Result<CachedLabel> {
    let pad_phys = ((if with_shadow { PAD_LOG } else { CRISP_PAD_LOG }) * scale).ceil() as i32;
    let size = font.font_px() * scale.max(1.0);
    let (content_w_phys, img_w, img_h, raw_mask, fg_mask) = dwrite::with_context(|draw| {
        let unclipped = max_w_phys == 0 && align != TextAlign::Center;
        let layout_w = if unclipped {
            10_000.0
        } else {
            max_w_phys.max(1) as f32
        };
        let layout_align = if unclipped { TextAlign::Leading } else { align };
        let trim_ellipsis = !unclipped && align != TextAlign::Center;
        let layout = draw.create_layout(
            text,
            shadow_font_pair(font),
            LayoutOptions {
                font_px: size,
                max_width: layout_w,
                max_height: size * 3.0,
                align: dwrite_align(layout_align),
                no_wrap: true,
                trim_ellipsis,
            },
        )?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        unsafe { layout.GetMetrics(&mut metrics) }.context("shadow layout metrics")?;

        // Shrink the allocated texture to the actual drawn text width (+1px safety margin)
        // so short labels like "Grok Bot" only occupy ~20 KB instead of full tab width.
        // Centered icons keep the full target box so DirectWrite centering stays exact.
        let content_w = match align {
            TextAlign::Center => max_w_phys.max(1),
            TextAlign::Leading | TextAlign::Trailing => {
                let measured = (metrics.width.ceil() as i32 + 1).max(1);
                if unclipped {
                    measured
                } else {
                    measured.min(max_w_phys.max(1))
                }
            }
        };
        let img_w = content_w + pad_phys * 2;
        let img_h = h_phys.max(1) + pad_phys * 2;
        let mut raw_mask = if with_shadow {
            vec![0.0f32; (img_w * img_h) as usize]
        } else {
            Vec::new()
        };
        let mut fg_mask = vec![0.0f32; (img_w * img_h) as usize];

        let (r, g, b, a_col) = unpack_rgba(color);
        let a_scale = a_col as f32 / 255.0;

        // Re-align inside the tight `content_w` texture box:
        // for clipped trailing alignment, shift the layout origin left so right edge lands at `pad + content_w`.
        let draw_x = match layout_align {
            TextAlign::Leading | TextAlign::Center => pad_phys as f32,
            TextAlign::Trailing => (pad_phys + content_w - max_w_phys) as f32,
        };
        let draw_y = if font.latin_family.eq_ignore_ascii_case("Segoe Fluent Icons") {
            // Icon fonts fill the full 1em square (`baseline == height`), so geometric line-box
            // centering aligns tray chevron / network / volume / battery icons dead-center.
            pad_phys as f32 + ((h_phys as f32 - metrics.height) * 0.5).round()
        } else {
            let mut line_metrics = DWRITE_LINE_METRICS::default();
            let mut line_count = 0u32;
            let baseline = if unsafe {
                layout.GetLineMetrics(
                    Some(std::slice::from_mut(&mut line_metrics)),
                    &mut line_count,
                )
            }
            .is_ok()
                && line_count > 0
            {
                line_metrics.baseline
            } else {
                metrics.height * 0.78
            };
            // Center the optical glyph body (`baseline - 0.28 * em`, balanced between cap-height
            // and lowercase x-height) at `h_phys * 0.5` so all text tabs share one baseline.
            pad_phys as f32 + (h_phys as f32 * 0.5 - (baseline - size * 0.28)).round()
        };

        draw.rasterize_glyph_runs(
            &layout,
            draw_x.round(),
            draw_y.round(),
            false,
            true,
            &mut |left, top, tex_w, tex_h, alpha| {
                for row in 0..tex_h {
                    for col in 0..tex_w {
                        let raw_u8 = alpha[(row * tex_w + col) as usize];
                        if raw_u8 == 0 {
                            continue;
                        }
                        let px = left + col;
                        let py = top + row;
                        if px < 0 || py < 0 || px >= img_w || py >= img_h {
                            continue;
                        }
                        let idx = (py * img_w + px) as usize;
                        let raw_f = raw_u8 as f32 / 255.0;
                        let fg_f = correct_alpha(raw_f, r, g, b) * a_scale;
                        // Porter-Duff union for adjacent/overlapping glyph runs.
                        if with_shadow {
                            raw_mask[idx] = raw_mask[idx] + raw_f * (1.0 - raw_mask[idx]);
                        }
                        fg_mask[idx] = fg_mask[idx] + fg_f * (1.0 - fg_mask[idx]);
                    }
                }
            },
        )?;
        Ok((content_w, img_w, img_h, raw_mask, fg_mask))
    })?;

    let bgra = if with_shadow {
        compose_shadowed_bgra(
            &raw_mask,
            &fg_mask,
            img_w as usize,
            img_h as usize,
            color,
            scale,
            dst_alpha,
        )
    } else {
        compose_crisp_bgra(&fg_mask, img_w as usize, img_h as usize, color, dst_alpha)
    };
    let buf = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(img_w as u32, img_h as u32, bgra)
        .context("shadow label buffer dimensions")?;
    let image = Arc::new(RenderImage::new(SmallVec::from_elem(Frame::new(buf), 1)));
    Ok(CachedLabel {
        image,
        img_w,
        img_h,
        pad_phys,
        content_w_phys,
        align,
        last_used: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_cache_evicts_oldest_entries_for_atlas_drop() {
        let mut cache = BoundedLabelCache::new(2);
        let font = ShadowFontSpec::new("Segoe UI".into(), 600, "Segoe UI".into(), 600);
        let make_key = |t: &str| CacheKey {
            text: t.to_string(),
            color: 0xf8fafcff,
            font: font.clone(),
            max_w_phys: 100,
            h_phys: 24,
            align: TextAlign::Leading,
            scale_x100: 100,
            dst_alpha_u8: 0,
            with_shadow: true,
        };
        let dummy_img = || {
            let buf = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(2, 2, vec![0; 16]).unwrap();
            CachedLabel {
                image: Arc::new(RenderImage::new(SmallVec::from_elem(Frame::new(buf), 1))),
                img_w: 2,
                img_h: 2,
                pad_phys: 0,
                content_w_phys: 2,
                align: TextAlign::Leading,
                last_used: 0,
            }
        };

        assert!(cache.insert(make_key("A"), dummy_img()).is_empty());
        assert!(cache.insert(make_key("B"), dummy_img()).is_empty());
        // Touch A so B becomes oldest.
        assert!(cache.get(&make_key("A")).is_some());
        let evicted = cache.insert(make_key("C"), dummy_img());
        assert_eq!(evicted.len(), 1);
        assert!(cache.get(&make_key("B")).is_none());
        assert!(cache.get(&make_key("A")).is_some());
        assert!(cache.get(&make_key("C")).is_some());
    }

    #[test]
    fn shadowed_label_rasterizes_crisp_white_glyph_with_soft_dark_halo() {
        let font = ShadowFontSpec::new("Segoe UI".into(), 600, "Segoe UI".into(), 600);
        let label = rasterize_shadowed_label(
            "Grok Bot",
            0xf8fafcff,
            &font,
            240,
            36,
            TextAlign::Leading,
            2.0,
            0.18,
            true,
        )
        .expect("rasterize shadowed label");
        let bytes = label.image.as_bytes(0).expect("frame bytes");

        let mut white_core = 0usize;
        let mut dark_shadow = 0usize;
        for px in bytes.chunks_exact(4) {
            let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
            if a >= 220 && r >= 220 && g >= 220 && b >= 220 {
                white_core += 1;
            } else if (8..=160).contains(&a) && r < 60 && g < 60 && b < 70 {
                dark_shadow += 1;
            }
        }
        assert!(white_core > 40, "expected crisp opaque white glyph pixels");
        assert!(
            dark_shadow > 80,
            "expected smooth feathered dark Gaussian shadow pixels"
        );

        // Shadowless crisp mode (Dark/Frost) produces identical white cores with zero dark halo.
        let crisp = rasterize_shadowed_label(
            "Grok Bot",
            0xf8fafcff,
            &font,
            240,
            36,
            TextAlign::Leading,
            2.0,
            0.18,
            false,
        )
        .expect("rasterize crisp label");
        let crisp_bytes = crisp.image.as_bytes(0).expect("crisp bytes");
        let mut crisp_white = 0usize;
        let mut crisp_dark = 0usize;
        for px in crisp_bytes.chunks_exact(4) {
            let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
            if a >= 220 && r >= 220 && g >= 220 && b >= 220 {
                crisp_white += 1;
            } else if a >= 8 && r < 200 && g < 200 && b < 200 {
                crisp_dark += 1;
            }
        }
        assert_eq!(crisp_white, white_core, "shadowless core should match shadowed core");
        assert_eq!(crisp_dark, 0, "shadowless mode must not emit dark shadow pixels");
    }

    #[test]
    fn exact_paint_bounds_locks_one_to_one_pixels_across_fractional_dpi() {
        for &scale in &[1.0f32, 1.25, 1.5, 1.75, 2.0, 2.25, 2.5, 3.0] {
            for px_val in 1..=600 {
                let b = exact_paint_bounds(px_val as f32, px_val as f32, px_val, px_val, scale);
                let ox = (f32::from(b.origin.x) * scale).floor() as i32;
                let oy = (f32::from(b.origin.y) * scale).floor() as i32;
                let sw = (f32::from(b.size.width) * scale).ceil() as i32;
                let sh = (f32::from(b.size.height) * scale).ceil() as i32;
                assert_eq!(ox, px_val, "origin.x drifted at scale={scale}, px={px_val}");
                assert_eq!(oy, px_val, "origin.y drifted at scale={scale}, px={px_val}");
                assert_eq!(sw, px_val, "size.width drifted at scale={scale}, px={px_val}");
                assert_eq!(sh, px_val, "size.height drifted at scale={scale}, px={px_val}");
            }
        }
    }

    #[test]
    fn unclipped_labels_share_cache_key_and_clipped_labels_quantize_down() {
        // Short tab label (intrinsic 108px) fits inside 320px, 240px, and 108px -> same `0` sentinel.
        assert_eq!(normalize_cache_max_width(108, 320), 0);
        assert_eq!(normalize_cache_max_width(108, 240), 0);
        assert_eq!(normalize_cache_max_width(108, 108), 0);

        // Long tab label (intrinsic 260px) clipped at 183px/181px/180px -> quantized down to 180px.
        assert_eq!(normalize_cache_max_width(260, 183), 180);
        assert_eq!(normalize_cache_max_width(260, 181), 180);
        assert_eq!(normalize_cache_max_width(260, 180), 180);
        assert_eq!(normalize_cache_max_width(260, 3), 1);

        // Shrink-wrapped clock/date labels rasterized with `max_w_phys = 0` must render their
        // full natural width without ellipsis truncation at fractional DPI scales.
        let font = ShadowFontSpec::new("Segoe UI".into(), 600, "Segoe UI".into(), 600);
        for &scale in &[1.0f32, 1.25, 1.5, 2.0] {
            for sample in ["11:44", "12/01"] {
                let measured_w = (measure_logical_width(sample, &font, scale) * scale).ceil() as i32;
                let rendered = rasterize_shadowed_label(
                    sample,
                    0xf8fafcff,
                    &font,
                    0,
                    (14.0 * scale).round() as i32,
                    TextAlign::Trailing,
                    scale,
                    0.2,
                    true,
                )
                .expect("unclipped inline label should rasterize");
                assert!(
                    rendered.content_w_phys >= measured_w - 1,
                    "inline label {sample:?} at scale={scale} truncated: content={} < measured={}",
                    rendered.content_w_phys,
                    measured_w
                );
            }
        }
    }
}

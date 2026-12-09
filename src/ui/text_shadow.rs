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
//! - Cache size is strictly bounded (`MAX_CACHE_ENTRIES = 32`, < ~2 MB worst-case at 4K),
//!   and evicted tiles are dropped immediately from GPUI's GPU sprite atlas via `drop_image`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use gpui::{AnyElement, Bounds, Corners, IntoElement, RenderImage, SharedString, Styled, canvas, point, px, size};
use image::{Frame, ImageBuffer, Rgba};
use smallvec::SmallVec;
use windows::{
    Win32::{
        Graphics::DirectWrite::{
            DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_WEIGHT, DWRITE_GLYPH_RUN, DWRITE_GRID_FIT_MODE_DEFAULT,
            DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
            DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC, DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
            DWRITE_TEXT_ANTIALIAS_MODE_GRAYSCALE,
            DWRITE_TEXT_METRICS, DWRITE_TEXT_RANGE, DWRITE_TEXTURE_ALIASED_1x1, DWRITE_TRIMMING,
            DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP,
            DWriteCreateFactory, IDWriteFactory, IDWriteFactory2, IDWriteInlineObject,
            IDWriteTextFormat, IDWriteTextLayout, IDWriteTextRenderer,
        },
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
    },
    core::{BOOL, Interface, PCWSTR, implement, w},
};

/// Logical font size matching GPUI `.text_xs()` (`0.75rem` at 16px root).
const DEFAULT_FONT_PX: f32 = 12.0;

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

/// Logical padding around the text box so Gaussian tails decay smoothly to zero without clipping.
const PAD_LOG: f32 = 6.0;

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
    static DRAW_CONTEXT: RefCell<Option<DrawContext>> = const { RefCell::new(None) };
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
    let measured = with_draw_context(|draw| {
        let layout = draw.layout(text, font, scale, 10_000.0, TextAlign::Leading, false)?;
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
                        normalize_cache_max_width(intrinsic_phys, max_w_phys)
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
fn exact_paint_bounds(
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

fn rasterize_shadowed_label(
    text: &str,
    color: u32,
    font: &ShadowFontSpec,
    max_w_phys: i32,
    h_phys: i32,
    align: TextAlign,
    scale: f32,
    dst_alpha: f32,
) -> Result<CachedLabel> {
    let pad_phys = (PAD_LOG * scale).ceil() as i32;
    let (content_w_phys, img_w, img_h, raw_mask, fg_mask) = with_draw_context(|draw| {
        let unclipped = max_w_phys == 0 && align != TextAlign::Center;
        let layout_w = if unclipped {
            10_000.0
        } else {
            max_w_phys.max(1) as f32
        };
        let layout_align = if unclipped { TextAlign::Leading } else { align };
        let trim_ellipsis = !unclipped && align != TextAlign::Center;
        let layout = draw.layout(text, font, scale, layout_w, layout_align, trim_ellipsis)?;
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
        let mut raw_mask = vec![0.0f32; (img_w * img_h) as usize];
        let mut fg_mask = vec![0.0f32; (img_w * img_h) as usize];

        let renderer: IDWriteTextRenderer = MaskRenderer.into();
        let (r, g, b, a_col) = unpack_rgba(color);
        let ctx = MaskPaintCtx {
            raw_mask: raw_mask.as_mut_ptr(),
            fg_mask: fg_mask.as_mut_ptr(),
            width: img_w,
            height: img_h,
            r,
            g,
            b,
            a_scale: a_col as f32 / 255.0,
            factory: draw.factory2.clone(),
            renderer: renderer.clone(),
        };

        // Re-align inside the tight `content_w` texture box:
        // for clipped trailing alignment, shift the layout origin left so right edge lands at `pad + content_w`.
        let draw_x = match layout_align {
            TextAlign::Leading | TextAlign::Center => pad_phys as f32,
            TextAlign::Trailing => (pad_phys + content_w - max_w_phys) as f32,
        };
        let draw_y = pad_phys as f32 + ((h_phys as f32 - metrics.height) * 0.5).round();

        unsafe {
            layout
                .Draw(
                    Some((&raw const ctx).cast()),
                    &renderer,
                    draw_x.round(),
                    draw_y.round(),
                )
                .context("draw shadowed text mask")?;
        }
        Ok((content_w, img_w, img_h, raw_mask, fg_mask))
    })?;

    let bgra = compose_shadowed_bgra(
        &raw_mask,
        &fg_mask,
        img_w as usize,
        img_h as usize,
        color,
        scale,
        dst_alpha,
    );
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

/// Composite crisp foreground text over a true two-layer separable Gaussian drop shadow,
/// returning straight-alpha BGRA bytes suitable for GPUI's `RenderImage` sprite atlas.
fn compose_shadowed_bgra(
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

fn with_draw_context<T>(f: impl FnOnce(&DrawContext) -> Result<T>) -> Result<T> {
    DRAW_CONTEXT.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.is_none() {
            *guard = Some(DrawContext::new()?);
        }
        f(guard.as_ref().expect("DrawContext initialized"))
    })
}

struct DrawContext {
    factory: IDWriteFactory,
    factory2: IDWriteFactory2,
    format: IDWriteTextFormat,
}

impl DrawContext {
    fn new() -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let factory: IDWriteFactory =
                DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).context("DirectWrite factory")?;
            let factory2: IDWriteFactory2 = factory.cast().context("DirectWrite 2")?;
            let format = factory
                .CreateTextFormat(
                    w!("Segoe UI"),
                    None,
                    DWRITE_FONT_WEIGHT(400),
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    DEFAULT_FONT_PX,
                    w!("zh-CN"),
                )
                .context("text format")?;
            format
                .SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)
                .context("paragraph alignment")?;
            format
                .SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)
                .context("no wrap")?;
            Ok(Self {
                factory,
                factory2,
                format,
            })
        }
    }

    fn layout(
        &self,
        text: &str,
        font: &ShadowFontSpec,
        scale: f32,
        max_width: f32,
        align: TextAlign,
        trim_ellipsis: bool,
    ) -> Result<IDWriteTextLayout> {
        let wide: Vec<u16> = text.encode_utf16().collect();
        let size = font.font_px() * scale.max(1.0);
        unsafe {
            let layout = self
                .factory
                .CreateTextLayout(&wide, &self.format, max_width.max(1.0), size * 3.0)
                .context("shadow text layout")?;
            let all = DWRITE_TEXT_RANGE {
                startPosition: 0,
                length: wide.len() as u32,
            };
            layout
                .SetTextAlignment(match align {
                    TextAlign::Leading => DWRITE_TEXT_ALIGNMENT_LEADING,
                    TextAlign::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                    TextAlign::Trailing => DWRITE_TEXT_ALIGNMENT_TRAILING,
                })
                .context("text alignment")?;
            layout.SetFontSize(size, all).context("font size")?;
            apply_fonts(&layout, text, font)?;
            if trim_ellipsis {
                let ellipsis = self
                    .factory
                    .CreateEllipsisTrimmingSign(&layout)
                    .context("ellipsis sign")?;
                let trimming = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    delimiter: 0,
                    delimiterCount: 0,
                };
                layout
                    .SetTrimming(&trimming, Some(&ellipsis))
                    .context("set trimming")?;
            }
            Ok(layout)
        }
    }
}

struct MaskPaintCtx {
    raw_mask: *mut f32,
    fg_mask: *mut f32,
    width: i32,
    height: i32,
    r: u32,
    g: u32,
    b: u32,
    a_scale: f32,
    factory: IDWriteFactory2,
    renderer: IDWriteTextRenderer,
}

#[implement(IDWriteTextRenderer)]
struct MaskRenderer;

impl windows::Win32::Graphics::DirectWrite::IDWritePixelSnapping_Impl for MaskRenderer_Impl {
    fn IsPixelSnappingDisabled(&self, _: *const core::ffi::c_void) -> windows::core::Result<BOOL> {
        Ok(false.into())
    }

    fn GetCurrentTransform(
        &self,
        _: *const core::ffi::c_void,
        transform: *mut windows::Win32::Graphics::DirectWrite::DWRITE_MATRIX,
    ) -> windows::core::Result<()> {
        unsafe {
            *transform = windows::Win32::Graphics::DirectWrite::DWRITE_MATRIX {
                m11: 1.0,
                m12: 0.0,
                m21: 0.0,
                m22: 1.0,
                dx: 0.0,
                dy: 0.0,
            };
        }
        Ok(())
    }

    fn GetPixelsPerDip(&self, _: *const core::ffi::c_void) -> windows::core::Result<f32> {
        Ok(1.0)
    }
}

impl windows::Win32::Graphics::DirectWrite::IDWriteTextRenderer_Impl for MaskRenderer_Impl {
    fn DrawGlyphRun(
        &self,
        clientdrawingcontext: *const core::ffi::c_void,
        baselineoriginx: f32,
        baselineoriginy: f32,
        _measuringmode: windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE,
        glyphrun: *const DWRITE_GLYPH_RUN,
        _glyphrundescription: *const windows::Win32::Graphics::DirectWrite::DWRITE_GLYPH_RUN_DESCRIPTION,
        _clientdrawingeffect: windows::core::Ref<'_, windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        if glyphrun.is_null() || clientdrawingcontext.is_null() {
            return Ok(());
        }
        let ctx = unsafe { &*(clientdrawingcontext as *const MaskPaintCtx) };
        let run = unsafe { &*glyphrun };
        if run.glyphCount == 0 {
            return Ok(());
        }
        stamp_masks(
            ctx,
            baselineoriginx,
            baselineoriginy.round(),
            glyphrun,
        )
    }

    fn DrawUnderline(
        &self,
        _: *const core::ffi::c_void,
        _: f32,
        _: f32,
        _: *const windows::Win32::Graphics::DirectWrite::DWRITE_UNDERLINE,
        _: windows::core::Ref<'_, windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn DrawStrikethrough(
        &self,
        _: *const core::ffi::c_void,
        _: f32,
        _: f32,
        _: *const windows::Win32::Graphics::DirectWrite::DWRITE_STRIKETHROUGH,
        _: windows::core::Ref<'_, windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn DrawInlineObject(
        &self,
        clientdrawingcontext: *const core::ffi::c_void,
        originx: f32,
        originy: f32,
        inlineobject: windows::core::Ref<'_, IDWriteInlineObject>,
        issideways: BOOL,
        isrighttoleft: BOOL,
        clientdrawingeffect: windows::core::Ref<'_, windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        if clientdrawingcontext.is_null() {
            return Ok(());
        }
        if let Some(obj) = inlineobject.as_ref() {
            let ctx = unsafe { &*(clientdrawingcontext as *const MaskPaintCtx) };
            unsafe {
                obj.Draw(
                    Some(clientdrawingcontext),
                    &ctx.renderer,
                    originx,
                    originy,
                    issideways.as_bool(),
                    isrighttoleft.as_bool(),
                    clientdrawingeffect.as_ref(),
                )?;
            }
        }
        Ok(())
    }
}

fn stamp_masks(
    ctx: &MaskPaintCtx,
    x: f32,
    y: f32,
    run: *const DWRITE_GLYPH_RUN,
) -> windows::core::Result<()> {
    let analysis = unsafe {
        ctx.factory.CreateGlyphRunAnalysis(
            run,
            None,
            DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
            DWRITE_MEASURING_MODE_NATURAL,
            DWRITE_GRID_FIT_MODE_DEFAULT,
            DWRITE_TEXT_ANTIALIAS_MODE_GRAYSCALE,
            x,
            y,
        )?
    };
    let bounds = unsafe { analysis.GetAlphaTextureBounds(DWRITE_TEXTURE_ALIASED_1x1) }?;
    let tex_w = bounds.right - bounds.left;
    let tex_h = bounds.bottom - bounds.top;
    if tex_w <= 0 || tex_h <= 0 {
        return Ok(());
    }
    let mut alpha = vec![0u8; (tex_w * tex_h) as usize];
    unsafe { analysis.CreateAlphaTexture(DWRITE_TEXTURE_ALIASED_1x1, &bounds, &mut alpha) }?;

    let len = (ctx.width * ctx.height) as usize;
    let raw_slice = unsafe { std::slice::from_raw_parts_mut(ctx.raw_mask, len) };
    let fg_slice = unsafe { std::slice::from_raw_parts_mut(ctx.fg_mask, len) };

    for row in 0..tex_h {
        for col in 0..tex_w {
            let raw_u8 = alpha[(row * tex_w + col) as usize];
            if raw_u8 == 0 {
                continue;
            }
            let px = bounds.left + col;
            let py = bounds.top + row;
            if px < 0 || py < 0 || px >= ctx.width || py >= ctx.height {
                continue;
            }
            let idx = (py * ctx.width + px) as usize;
            let raw_f = raw_u8 as f32 / 255.0;
            let fg_f = correct_alpha(raw_f, ctx.r, ctx.g, ctx.b) * ctx.a_scale;
            // Porter-Duff union for adjacent/overlapping glyph runs.
            raw_slice[idx] = raw_slice[idx] + raw_f * (1.0 - raw_slice[idx]);
            fg_slice[idx] = fg_slice[idx] + fg_f * (1.0 - fg_slice[idx]);
        }
    }
    Ok(())
}

fn apply_fonts(layout: &IDWriteTextLayout, text: &str, font: &ShadowFontSpec) -> Result<()> {
    let latin: Vec<u16> = font.latin_family.encode_utf16().chain(Some(0)).collect();
    let cjk: Vec<u16> = font.cjk_family.encode_utf16().chain(Some(0)).collect();
    unsafe {
        for (start, len, ascii) in utf16_runs(text) {
            let range = DWRITE_TEXT_RANGE {
                startPosition: start,
                length: len,
            };
            let face = if ascii { &latin } else { &cjk };
            let weight = if ascii {
                font.latin_weight
            } else {
                font.cjk_weight
            };
            layout
                .SetFontFamilyName(PCWSTR(face.as_ptr()), range)
                .context("font family")?;
            layout
                .SetFontWeight(DWRITE_FONT_WEIGHT(weight), range)
                .context("font weight")?;
        }
    }
    Ok(())
}

fn utf16_runs(text: &str) -> Vec<(u32, u32, bool)> {
    let mut runs = Vec::new();
    let mut start = 0u32;
    let mut index = 0u32;
    let mut current: Option<bool> = None;
    for ch in text.chars() {
        let ascii = ch.is_ascii();
        let len = ch.len_utf16() as u32;
        if current.is_some_and(|prev| prev != ascii) {
            runs.push((start, index - start, current.unwrap_or(true)));
            start = index;
        }
        current = Some(ascii);
        index += len;
    }
    if let Some(ascii) = current {
        runs.push((start, index - start, ascii));
    }
    runs
}

// Matches GPUI's Windows DirectWrite shader (`alpha_correction.hlsl`, gamma = 1.8).
const GAMMA_RATIOS_1_8: [f32; 4] = [
    0.1469 / 4.0,
    -0.8911 / 4.0,
    1.4644 / 4.0,
    -0.3234 / 4.0,
];
const GRAYSCALE_ENHANCED_CONTRAST: f32 = 0.5;

fn correct_alpha(sample: f32, r: u32, g: u32, b: u32) -> f32 {
    let rf = r as f32 / 255.0;
    let gf = g as f32 / 255.0;
    let bf = b as f32 / 255.0;
    let brightness = 0.30 * rf + 0.59 * gf + 0.11 * bf;
    let contrast_mult = (4.0 * (0.75 - brightness)).clamp(0.0, 1.0);
    let k = GRAYSCALE_ENHANCED_CONTRAST * contrast_mult;
    let contrasted = sample * (k + 1.0) / (sample * k + 1.0);
    let gr = GAMMA_RATIOS_1_8;
    let brightness_adj = gr[0] * brightness + gr[1];
    let correction = brightness_adj * contrasted + (gr[2] * brightness + gr[3]);
    (contrasted + contrasted * (1.0 - contrasted) * correction).clamp(0.0, 1.0)
}

fn unpack_rgba(rgba: u32) -> (u32, u32, u32, u32) {
    (
        (rgba >> 24) & 0xff,
        (rgba >> 16) & 0xff,
        (rgba >> 8) & 0xff,
        rgba & 0xff,
    )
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
        assert!(halo_a > 0 && halo_a < 180, "expected soft shadow halo, got a={halo_a}");
    }
}

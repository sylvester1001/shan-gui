//! Layered CPU overlay rasterizer for glass menus (static content layer + per-row hover pill).

use super::model::{MenuIcon, MenuState, display_label, hover_corner_radius};
use crate::fonts::MenuFonts;
use crate::glass::bridge;
use crate::taskbar::popup::{
    IconBitmap,
    canvas::{self, fill_rect, over, over_rounded, premultiply, sd_segment},
    text::{self, GlyphPaint, LabelPaint, fit_label_ellipsis},
};

pub(super) fn sync_overlay(state: &mut MenuState) {
    let expected = (state.width.max(1) as usize).saturating_mul(state.height.max(1) as usize);
    if state.content_pixels.len() != expected || state.pixels.len() != expected {
        init_layered_pixels(state);
        bridge::publish_overlay_in(
            state.plate_slot,
            state.generation,
            state.width,
            state.height,
            state.pixels.clone(),
        );
        return;
    }
    if !state.dirty && state.rendered_hot == state.hot {
        return;
    }
    let old_hot = state.rendered_hot;
    let new_hot = state.hot;
    let mut dirty_bands: Vec<(u32, u32)> = Vec::with_capacity(2);
    if old_hot != new_hot {
        if let Some(old) = old_hot {
            if let Some(band) = composite_row_band(state, old, false) {
                dirty_bands.push(band);
            }
        }
        if let Some(new) = new_hot {
            if let Some(band) = composite_row_band(state, new, true) {
                dirty_bands.push(band);
            }
        }
        state.rendered_hot = new_hot;
    }
    state.dirty = false;
    if !dirty_bands.is_empty() {
        publish_dirty_bands(state, &dirty_bands);
    }
}

pub(super) fn publish_dirty_bands(state: &MenuState, bands: &[(u32, u32)]) {
    let w = state.width.max(1) as usize;
    let mut slices: Vec<(u32, u32, &[u32])> = Vec::with_capacity(bands.len());
    for &(y0, y1) in bands {
        if y0 >= y1 {
            continue;
        }
        let start = (y0 as usize).saturating_mul(w);
        let end = (y1 as usize).saturating_mul(w);
        if end <= state.pixels.len() {
            slices.push((y0, y1, &state.pixels[start..end]));
        }
    }
    if !slices.is_empty() {
        if !bridge::publish_overlay_bands_in(
            state.plate_slot,
            state.generation,
            state.width,
            state.height,
            &slices,
        ) {
            bridge::publish_overlay_in(
                state.plate_slot,
                state.generation,
                state.width,
                state.height,
                state.pixels.clone(),
            );
        }
    }
}

pub(super) fn init_layered_pixels(state: &mut MenuState) {
    state.content_pixels = rasterize_static_content(state);
    state.pixels = state.content_pixels.clone();
    state.rendered_hot = state.hot;
    if let Some(hot) = state.hot {
        let _ = composite_row_band(state, hot, true);
    }
    state.dirty = false;
}

/// Computes the exact pixel bounds of a row's hover pill `(left, top, right, bottom)`.
fn hover_pill_bounds(state: &MenuState, row_idx: usize) -> Option<(i32, i32, i32, i32)> {
    let top = state.tops.get(row_idx).copied()?;
    let inset_x = (state.spacing.hover_inset_x * state.scale).round() as i32;
    let inset_y = (state.spacing.hover_inset_y * state.scale).round() as i32;
    Some((
        inset_x,
        top + inset_y,
        state.width - inset_x,
        top + state.row_h - inset_y,
    ))
}

/// Conservative vertical pixel band `[y0, y1)` enclosing both the row and its hover pill
/// (plus 2px AA safety margin) so restoring/compositing a row can never leave edge residue.
fn row_dirty_band(state: &MenuState, row_idx: usize) -> Option<(u32, u32)> {
    let top = state.tops.get(row_idx).copied()?;
    let (_, pill_top, _, pill_bottom) = hover_pill_bounds(state, row_idx)?;
    let pad = 2i32;
    let y0 = (top.min(pill_top) - pad).clamp(0, state.height.max(1)) as u32;
    let y1 = ((top + state.row_h).max(pill_bottom) + pad).clamp(0, state.height.max(1)) as u32;
    (y0 < y1).then_some((y0, y1))
}

#[cfg(test)]
fn draw_hover_pill_for_row(pixels: &mut [u32], state: &MenuState, row_idx: usize) {
    let Some((left, top, right, bottom)) = hover_pill_bounds(state, row_idx) else {
        return;
    };
    let corner_radius =
        hover_corner_radius(state.corners, state.spacing) * state.scale.max(1.0);
    fill_glass_pill(
        pixels,
        state.width.max(1),
        state.height.max(1),
        left,
        top,
        right,
        bottom,
        corner_radius,
        state.corners.power,
        state.material.hover_fill,
    );
}

/// Updates only `row_idx`'s horizontal band in `state.pixels` by restoring from
/// `state.content_pixels` (`with_pill = false`) or drawing the hover pill underneath
/// `state.content_pixels` (`with_pill = true`). Zero DirectWrite or Gaussian blur work.
pub(super) fn composite_row_band(
    state: &mut MenuState,
    row_idx: usize,
    with_pill: bool,
) -> Option<(u32, u32)> {
    let (y0, y1) = row_dirty_band(state, row_idx)?;
    let w = state.width.max(1) as usize;
    let start = (y0 as usize).saturating_mul(w);
    let end = (y1 as usize).saturating_mul(w);
    if end > state.pixels.len() || end > state.content_pixels.len() {
        return None;
    }
    if !with_pill {
        state.pixels[start..end].copy_from_slice(&state.content_pixels[start..end]);
    } else {
        let pill = hover_pill_bounds(state, row_idx);
        let width = state.width.max(1);
        let height = state.height.max(1);
        let corner_radius =
            hover_corner_radius(state.corners, state.spacing) * state.scale.max(1.0);
        let corner_power = state.corners.power;
        let hover_fill = state.material.hover_fill;
        state.pixels[start..end].fill(0);
        if let Some((left, top, right, bottom)) = pill {
            fill_glass_pill(
                &mut state.pixels,
                width,
                height,
                left,
                top,
                right,
                bottom,
                corner_radius,
                corner_power,
                hover_fill,
            );
        }
        for i in start..end {
            let fg = state.content_pixels[i];
            if fg != 0 {
                state.pixels[i] = over_rounded(fg, state.pixels[i]);
            }
        }
    }
    Some((y0, y1))
}

/// Renders the static menu foreground layer (separators + icons + text + Clear text shadow)
/// without the dynamic hover pill so pointer hover updates never rerun DirectWrite or blur.
fn rasterize_static_content(state: &MenuState) -> Vec<u32> {
    let width = state.width.max(1);
    let height = state.height.max(1);
    let mut pixels = vec![0u32; (width * height) as usize];
    rasterize_content_onto(&mut pixels, state);
    pixels
}

fn rasterize_content_onto(pixels: &mut [u32], state: &MenuState) {
    let width = state.width.max(1);
    let height = state.height.max(1);
    let sep = premultiply(state.material.separator);
    for (index, row) in state.rows.iter().enumerate() {
        if !row.separator {
            continue;
        }
        let Some(top) = state.tops.get(index).copied() else {
            continue;
        };
        let y = top + state.sep_h / 2;
        fill_rect(
            pixels,
            width,
            height,
            state.pad_x,
            y,
            width - state.pad_x,
            y + (state.scale).round().max(1.0) as i32,
            sep,
        );
    }

    // Draw bitmap icons directly onto `pixels` (full-color Jump List & app icons).
    let icon_sz = state.icon_sz.max(1);
    for (index, row) in state.rows.iter().enumerate() {
        if row.separator || row.header {
            continue;
        }
        let Some(top) = state.tops.get(index).copied() else {
            continue;
        };
        if let Some(MenuIcon::Bitmap(bmp)) = row.icon.as_ref() {
            let icon_y = top + (state.row_h - icon_sz) / 2;
            let opacity = if row.enabled { 1.0 } else { 0.55 };
            blit_icon_bilinear(
                pixels,
                width,
                height,
                bmp,
                state.pad_x,
                icon_y,
                icon_sz,
                icon_sz,
                opacity,
            );
        }
    }

    let line_h = text::text_size("Mg", &state.fonts, state.scale)
        .map(|(_, height)| height)
        .unwrap_or(state.row_h);
    let mut labels = Vec::new();
    let mut fluent_glyphs: Vec<GlyphPaint> = Vec::new();
    let mut vector_icons: Vec<(i32, i32, MenuIcon, u32)> = Vec::new();
    let glyph_font_px = (icon_sz as f32 * 0.90).max(1.0);
    for (index, row) in state.rows.iter().enumerate() {
        if row.separator {
            continue;
        }
        let Some(top) = state.tops.get(index).copied() else {
            continue;
        };
        if row.header {
            let max_w = (width - state.pad_x * 2).max(1);
            let text = fit_menu_label(&row.label, max_w, &state.fonts, state.scale);
            let y = top + (state.header_h - line_h).max(0) / 2;
            labels.push(LabelPaint {
                text,
                x: state.pad_x as f32,
                y: y as f32,
                color: state.material.text_secondary,
            });
            continue;
        }

        let color = if row.enabled {
            state.material.text
        } else {
            state.material.text_disabled
        };
        if let Some(icon) = row.icon.as_ref() {
            let icon_y = top + (state.row_h - icon_sz) / 2;
            match icon {
                MenuIcon::Bitmap(_) | MenuIcon::Pending(_) => {}
                MenuIcon::FluentGlyph(ch) => {
                    fluent_glyphs.push(GlyphPaint {
                        glyph: *ch,
                        x: state.pad_x as f32,
                        y: icon_y as f32,
                        box_size: icon_sz as f32,
                        font_px: glyph_font_px,
                        color,
                    });
                }
                _ => {
                    vector_icons.push((state.pad_x, icon_y, icon.clone(), color));
                }
            }
        }
        let text_x = state.pad_x + state.icon_gutter;
        let trailing_gutter = if row.has_submenu() {
            let icon_y = top + (state.row_h - icon_sz) / 2;
            let chev_x = (width - state.pad_x - icon_sz).max(text_x);
            vector_icons.push((chev_x, icon_y, MenuIcon::ChevronRight, color));
            icon_sz + (8.0 * state.scale).round().max(1.0) as i32
        } else {
            0
        };
        let max_w = (width - state.pad_x - text_x - trailing_gutter).max(1);
        let text = fit_menu_label(&display_label(row), max_w, &state.fonts, state.scale);
        let y = top + (state.row_h - line_h).max(0) / 2;
        labels.push(LabelPaint {
            text,
            x: text_x as f32,
            y: y as f32,
            color,
        });
    }

    if state.material.text_shadow {
        let mut text_layer = vec![0u32; (width * height) as usize];
        for (ix, iy, icon, color) in &vector_icons {
            draw_vector_menu_icon(
                &mut text_layer,
                width,
                height,
                *ix,
                *iy,
                icon_sz,
                icon,
                *color,
                state.scale,
            );
        }
        if let Err(err) = text::paint_fluent_glyphs(&mut text_layer, width, height, &fluent_glyphs)
        {
            log::warn!("menu fluent glyph failed: {err:#}");
        }
        if let Err(err) = text::paint_labels(
            &mut text_layer,
            width,
            height,
            &labels,
            &state.fonts,
            state.scale,
        ) {
            log::warn!("menu text failed: {err:#}");
        } else {
            crate::ui::text_shadow::composite_clear_text_layer_bgra(
                pixels,
                &text_layer,
                width as usize,
                height as usize,
                state.scale,
            );
        }
    } else {
        for (ix, iy, icon, color) in &vector_icons {
            draw_vector_menu_icon(
                pixels,
                width,
                height,
                *ix,
                *iy,
                icon_sz,
                icon,
                *color,
                state.scale,
            );
        }
        if let Err(err) = text::paint_fluent_glyphs(pixels, width, height, &fluent_glyphs) {
            log::warn!("menu fluent glyph failed: {err:#}");
        }
        if let Err(err) = text::paint_labels(
            pixels,
            width,
            height,
            &labels,
            &state.fonts,
            state.scale,
        ) {
            log::warn!("menu text failed: {err:#}");
        }
    }
}

fn fit_menu_label(label: &str, max_px: i32, fonts: &MenuFonts, scale: f32) -> String {
    fit_label_ellipsis(label, max_px, fonts, scale)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn blit_icon_bilinear(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    icon: &IconBitmap,
    dst_x: i32,
    dst_y: i32,
    dst_w: i32,
    dst_h: i32,
    opacity: f32,
) {
    canvas::blit_icon_bilinear(
        pixels, width, height, icon, dst_x, dst_y, dst_w, dst_h, opacity, over,
    );
}

#[inline]
fn sd_seg(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    sd_segment(p, a, b)
}

/// Renders crisp anti-aliased Fluent-style monochrome action icons (Pin, Unpin, Close, etc.).
#[allow(clippy::too_many_arguments)]
fn draw_vector_menu_icon(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    x0: i32,
    y0: i32,
    size: i32,
    icon: &MenuIcon,
    color_rgba: u32,
    scale: f32,
) {
    let cr = ((color_rgba >> 24) & 0xff) as f32;
    let cg = ((color_rgba >> 16) & 0xff) as f32;
    let cb = ((color_rgba >> 8) & 0xff) as f32;
    let base_a = (color_rgba & 0xff) as f32 / 255.0;
    let cx = x0 as f32 + size as f32 * 0.5;
    let cy = y0 as f32 + size as f32 * 0.5;
    let s = size as f32;
    let stroke = (0.65 * scale).max(0.65);

    let l = (x0 - 1).max(0);
    let t = (y0 - 1).max(0);
    let r = (x0 + size + 1).min(width);
    let b = (y0 + size + 1).min(height);

    for y in t..b {
        let py = (y as f32 + 0.5 - cy) / s;
        for x in l..r {
            let px = (x as f32 + 0.5 - cx) / s;
            let p = [px, py];
            let d_norm = match icon {
                MenuIcon::Close => {
                    let a = 0.28;
                    sd_seg(p, [-a, -a], [a, a]).min(sd_seg(p, [a, -a], [-a, a]))
                }
                MenuIcon::Minimize => sd_seg(p, [-0.28, 0.04], [0.28, 0.04]),
                MenuIcon::Maximize => {
                    let a = 0.28;
                    sd_seg(p, [-a, -a], [a, -a])
                        .min(sd_seg(p, [a, -a], [a, a]))
                        .min(sd_seg(p, [a, a], [-a, a]))
                        .min(sd_seg(p, [-a, a], [-a, -a]))
                }
                MenuIcon::Restore => {
                    let b1 = sd_seg(p, [-0.30, -0.14], [0.14, -0.14])
                        .min(sd_seg(p, [0.14, -0.14], [0.14, 0.30]))
                        .min(sd_seg(p, [0.14, 0.30], [-0.30, 0.30]))
                        .min(sd_seg(p, [-0.30, 0.30], [-0.30, -0.14]));
                    let b2 = sd_seg(p, [-0.12, -0.30], [0.30, -0.30])
                        .min(sd_seg(p, [0.30, -0.30], [0.30, 0.12]));
                    b1.min(b2)
                }
                MenuIcon::Pin => {
                    // Angled thumbtack: head + angled body + needle pointing bottom-left.
                    let head = sd_seg(p, [0.02, -0.34], [0.34, -0.02]);
                    let neck1 = sd_seg(p, [0.06, -0.26], [-0.14, -0.04]);
                    let neck2 = sd_seg(p, [0.26, -0.06], [0.04, 0.14]);
                    let collar = sd_seg(p, [-0.22, -0.10], [0.10, 0.22]);
                    let needle = sd_seg(p, [-0.06, 0.06], [-0.32, 0.32]);
                    head.min(neck1).min(neck2).min(collar).min(needle)
                }
                MenuIcon::Unpin => {
                    let head = sd_seg(p, [0.02, -0.34], [0.34, -0.02]);
                    let neck1 = sd_seg(p, [0.06, -0.26], [-0.14, -0.04]);
                    let neck2 = sd_seg(p, [0.26, -0.06], [0.04, 0.14]);
                    let collar = sd_seg(p, [-0.22, -0.10], [0.10, 0.22]);
                    let needle = sd_seg(p, [-0.06, 0.06], [-0.32, 0.32]);
                    let slash = sd_seg(p, [-0.34, -0.34], [0.34, 0.34]);
                    head.min(neck1).min(neck2).min(collar).min(needle).min(slash)
                }
                MenuIcon::ChevronRight => {
                    let top_leg = sd_seg(p, [-0.14, -0.26], [0.16, 0.0]);
                    let bot_leg = sd_seg(p, [0.16, 0.0], [-0.14, 0.26]);
                    top_leg.min(bot_leg)
                }
                MenuIcon::Bitmap(_) | MenuIcon::Pending(_) | MenuIcon::FluentGlyph(_) => 10.0,
            };
            let d_px = d_norm * s - stroke;
            let cov = (0.5 - d_px).clamp(0.0, 1.0);
            if cov <= 0.001 {
                continue;
            }
            let alpha = base_a * cov;
            let a = (alpha * 255.0).round().clamp(0.0, 255.0) as u32;
            if a == 0 {
                continue;
            }
            let pr = (cr * alpha).round().clamp(0.0, 255.0) as u32;
            let pg = (cg * alpha).round().clamp(0.0, 255.0) as u32;
            let pb = (cb * alpha).round().clamp(0.0, 255.0) as u32;
            let src = pb | (pg << 8) | (pr << 16) | (a << 24);
            let idx = (y * width + x) as usize;
            pixels[idx] = over(src, pixels[idx]);
        }
    }
}

/// Smooth anti-aliased borderless squircle highlight matching the menu's corner curve.
#[allow(clippy::too_many_arguments)]
fn fill_glass_pill(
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
) {
    canvas::fill_squircle(
        pixels,
        width,
        height,
        left,
        top,
        right,
        bottom,
        corner_radius,
        corner_power,
        fill_rgba,
        over,
    );
}

pub(super) fn set_hover(state: &mut MenuState, next: Option<usize>) {
    if state.hot == next {
        return;
    }
    state.hot = next;
    state.dirty = true;
    sync_overlay(state);
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::taskbar::menu::model::{GlassRow, measure};

    #[test]
    fn hover_highlight_is_borderless_and_concentric_with_menu_corners() {
        let corners = crate::theme::menu_corners();
        let spacing = crate::theme::menu_spacing();
        let radius = hover_corner_radius(corners, spacing);
        let pill_half_h = (spacing.row - spacing.hover_inset_y * 2.0) * 0.5;
        assert!(radius < pill_half_h);
        assert!((radius - 10.0).abs() < 1e-4);

        let w = 160;
        let h = 40;
        let mut pixels = vec![0u32; (w * h) as usize];
        fill_glass_pill(
            &mut pixels,
            w,
            h,
            8,
            5,
            152,
            35,
            radius,
            corners.power,
            0xffffff24,
        );

        let center_a = pixels[(20 * w + 80) as usize] >> 24;
        assert!(center_a > 0);
        // Borderless fill: no pixel along the perimeter may be brighter than the center fill.
        for px in &pixels {
            assert!((px >> 24) <= center_a);
        }
    }

    #[test]
    fn layered_hover_composite_matches_single_pass_within_1_lsb_and_leaves_no_residue() {
        let fonts = crate::fonts::menu_fonts(crate::config::UiFontPreset::Auto, 400);
        let spacing = crate::theme::menu_spacing();
        let corners = crate::theme::menu_corners();
        let material = crate::theme::menu_material(crate::theme::GlassThemeKind::Clear);
        assert!(
            material.text_shadow,
            "LightClear must exercise Clear Gaussian text shadow"
        );

        let bmp = IconBitmap {
            width: 16,
            height: 16,
            bgra: std::sync::Arc::new(
                (0..16 * 16)
                    .flat_map(|i| [(i % 255) as u8, 180, 90, 220])
                    .collect(),
            ),
        };
        let rows = vec![
            GlassRow::header("常用"),
            GlassRow::item_with_icon(0, "下载 Downloads", true, false, Some(MenuIcon::Bitmap(bmp))),
            GlassRow::item_with_icon(1, "文件资源管理器", true, false, Some(MenuIcon::Pin)),
            GlassRow::separator(),
            GlassRow::item_with_icon(2, "关闭窗口", true, false, Some(MenuIcon::Close)),
        ];
        let scale = 1.5f32;
        let measured = measure(&rows, &fonts, scale, spacing).expect("measure menu");
        let mut state = MenuState {
            plate_slot: bridge::PlateSlot::Primary,
            rows,
            tops: measured.tops,
            row_h: measured.row_h,
            header_h: measured.header_h,
            sep_h: measured.sep_h,
            pad_x: measured.pad_x,
            icon_sz: measured.icon_sz,
            icon_gutter: measured.icon_gutter,
            width: measured.width,
            height: measured.height,
            origin_x: 0,
            origin_y: 0,
            scale,
            hot: Some(1),
            rendered_hot: None,
            last_cursor: (0, 0),
            pointer_inside: true,
            callback: None,
            seen_active: true,
            baseline_fg: 0,
            token: 0,
            generation: 0,
            opened_at: Instant::now(),
            armed: true,
            dirty: true,
            content_pixels: Vec::new(),
            pixels: Vec::new(),
            material,
            fonts,
            corners,
            spacing,
        };

        // Reference: single-pass full rasterize (hover pill first, then icons + text + shadow).
        let mut reference = vec![0u32; (state.width * state.height) as usize];
        draw_hover_pill_for_row(&mut reference, &state, 1);
        rasterize_content_onto(&mut reference, &state);

        // Layered: static content layer + per-row hover pill composite.
        init_layered_pixels(&mut state);
        assert_eq!(state.pixels.len(), reference.len());

        let mut max_channel_diff = 0i32;
        for (&a, &b) in state.pixels.iter().zip(reference.iter()) {
            for shift in [0, 8, 16, 24] {
                let da = ((a >> shift) & 0xff) as i32;
                let db = ((b >> shift) & 0xff) as i32;
                max_channel_diff = max_channel_diff.max((da - db).abs());
            }
        }
        assert!(
            max_channel_diff <= 1,
            "layered hover composite diverged from single-pass by {max_channel_diff} LSB (expected <= 1)"
        );

        // Sweep hover Row 1 -> Row 2 -> None and verify zero residual pixels anywhere.
        let _ = composite_row_band(&mut state, 1, false);
        let _ = composite_row_band(&mut state, 2, true);
        let mut ref_row2 = vec![0u32; (state.width * state.height) as usize];
        draw_hover_pill_for_row(&mut ref_row2, &state, 2);
        rasterize_content_onto(&mut ref_row2, &state);
        for (&a, &b) in state.pixels.iter().zip(ref_row2.iter()) {
            for shift in [0, 8, 16, 24] {
                let diff = (((a >> shift) & 0xff) as i32 - ((b >> shift) & 0xff) as i32).abs();
                assert!(diff <= 1, "row 1 -> row 2 transition left diff={diff} > 1");
            }
        }

        let _ = composite_row_band(&mut state, 2, false);
        assert_eq!(
            state.pixels, state.content_pixels,
            "unhovering must restore exact static content_pixels with zero residue"
        );
    }
}

//! CPU premultiplied-BGRA overlay rasterizer for the Liquid Glass hover preview.
//!
//! Renders card/row hover squircles, app icons, DirectWrite titles (with Clear-mode
//! dual-layer Gaussian text shadows), the hover-only Option A red close `×` button,
//! and minimized-window icon fallbacks into a transparent bitmap uploaded to the
//! shared `GlassPlate` D3D11 swap chain.

use std::sync::Arc;

use crate::taskbar::menu::text::{self, LabelPaint};
use crate::theme::Material;
use crate::ui::text_shadow::composite_clear_text_layer_bgra;
use crate::ui::typography::MenuFonts;

use super::layout::{
    FALLBACK_ICON_SIZE_LOGICAL, LocalRect, PreviewHit, PreviewLayout, PreviewMode,
};

/// Straight-alpha BGRA icon bitmap extracted once from `gpui::RenderImage`.
#[derive(Clone)]
pub struct PreviewIcon {
    pub width: u32,
    pub height: u32,
    pub bgra: Arc<Vec<u8>>,
}

/// Minimal per-window visual data needed to rasterize the preview overlay.
#[derive(Clone)]
pub struct RenderItem<'a> {
    pub title: &'a str,
    pub icon: Option<&'a PreviewIcon>,
    /// True when a live DWM thumbnail window is currently covering the thumbnail well.
    pub has_live_thumb: bool,
}

/// Rasterizes the full preview overlay into a premultiplied-BGRA buffer of
/// `(layout.content.width(), layout.content.height())`.
pub fn rasterize_preview(
    layout: &PreviewLayout,
    items: &[RenderItem<'_>],
    hover: PreviewHit,
    material: Material,
    fonts: &MenuFonts,
) -> Vec<u32> {
    let width = layout.content.width().max(1);
    let height = layout.content.height().max(1);
    let mut pixels = vec![0u32; (width as usize).saturating_mul(height as usize)];

    let hovered_index = match hover {
        PreviewHit::Item(i) | PreviewHit::CloseButton(i) => Some(i),
        PreviewHit::None => None,
    };
    let close_hot_index = match hover {
        PreviewHit::CloseButton(i) => Some(i),
        _ => None,
    };

    let scale = layout.scale.max(1.0);
    let is_light_ink = (material.text >> 24) > 0x80;
    let well_bg = if is_light_ink {
        // Subtle frosted fallback well only when a minimized window has no live DWM surface.
        0x0b101838u32
    } else {
        0x0f172a18u32
    };

    let mut labels = Vec::with_capacity(layout.items.len());
    let (_, sample_text_h) =
        text::text_size("Mg", fonts, scale).unwrap_or((16, (16.0 * scale) as i32));

    for item_layout in &layout.items {
        let Some(data) = items.get(item_layout.index) else {
            continue;
        };
        let is_hovered = hovered_index == Some(item_layout.index);
        let is_close_hot = close_hot_index == Some(item_layout.index);

        // 1. CompactList rows mirror `glass_menu` with a concentric squircle hover pill.
        //    Cards mode intentionally has NO hard-edged hover box; hover feedback is rendered
        //    by the borderless flowing Liquid Glass light field in `GlassPlate`.
        if is_hovered && layout.mode == PreviewMode::CompactList {
            fill_squircle(
                &mut pixels,
                width,
                height,
                item_layout.bounds,
                layout.hover_corner_px,
                layout.corner_power,
                material.hover_fill,
            );
        }

        // 2. Minimized-window icon fallback (Cards mode only).
        //    When a live DWM thumbnail is active, leave the Liquid Glass behind it completely
        //    clear with zero gray letterbox backdrop.
        if layout.mode == PreviewMode::Cards && !data.has_live_thumb {
            if let Some(well) = item_layout.thumb_well {
                fill_squircle(
                    &mut pixels,
                    width,
                    height,
                    well,
                    layout.thumb_corner_px,
                    2.0,
                    well_bg,
                );
                let fb_sz = (FALLBACK_ICON_SIZE_LOGICAL * scale).round().max(16.0) as i32;
                let fb_left = well.left + (well.width() - fb_sz) / 2;
                let fb_top = well.top + (well.height() - fb_sz) / 2;
                let fb_rect = LocalRect::new(fb_left, fb_top, fb_left + fb_sz, fb_top + fb_sz);
                if let Some(icon) = data.icon {
                    blit_icon_bilinear(&mut pixels, width, height, icon, fb_rect, 0.90);
                }
            }
        }

        // 3. Header / row 16px app icon.
        if let Some(icon) = data.icon {
            blit_icon_bilinear(&mut pixels, width, height, icon, item_layout.icon_rect, 1.0);
        } else {
            fill_squircle(
                &mut pixels,
                width,
                height,
                item_layout.icon_rect,
                (4.0 * scale).round(),
                2.0,
                well_bg,
            );
        }

        // 4. Single-line title (expands to full width when not hovered, yields to `×` when hovered).
        let max_title_w = if is_hovered {
            (item_layout.title_right_hovered - item_layout.title_left).max(1)
        } else {
            (item_layout.title_right_idle - item_layout.title_left).max(1)
        };
        let fitted_title = fit_single_line_title(data.title, max_title_w, fonts, scale);
        let text_y =
            item_layout.title_top as f32 + ((item_layout.title_height - sample_text_h) as f32) * 0.5;
        labels.push(LabelPaint {
            text: fitted_title,
            x: item_layout.title_left as f32,
            y: text_y.max(item_layout.title_top as f32),
            color: material.text,
        });

        // 5. Option A hover-only red close button (`×`).
        //    Card hovered -> soft red circle (#EF4444 @ 78%) + crisp white ×.
        //    Direct hover on `×` -> solid bright red circle (#EF4444 @ 100%) + crisp white ×.
        if is_hovered {
            let circle_rgba = if is_close_hot {
                0xef4444ffu32
            } else {
                0xef4444c8u32
            };
            draw_close_button(&mut pixels, width, height, item_layout.close_rect, circle_rgba, scale);
        }
    }

    // 6. Composite DirectWrite labels (with Clear-mode dual-layer Gaussian shadow when enabled).
    if material.text_shadow {
        let mut text_layer = vec![0u32; pixels.len()];
        if let Err(err) = text::paint_labels(&mut text_layer, width, height, &labels, fonts, scale) {
            log::warn!("preview text draw failed: {err:#}");
        } else {
            composite_clear_text_layer_bgra(
                &mut pixels,
                &text_layer,
                width as usize,
                height as usize,
                scale,
            );
        }
    } else if let Err(err) = text::paint_labels(&mut pixels, width, height, &labels, fonts, scale) {
        log::warn!("preview text draw failed: {err:#}");
    }

    pixels
}

/// Truncates `title` with `"…"` so its DirectWrite width fits within `max_px`.
fn fit_single_line_title(title: &str, max_px: i32, fonts: &MenuFonts, scale: f32) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return "窗口".to_string();
    }
    if let Ok((w, _)) = text::text_size(trimmed, fonts, scale) {
        if w <= max_px {
            return trimmed.to_string();
        }
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect::<String>() + "…";
        let fits = text::text_size(&candidate, fonts, scale)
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

/// Premultiplied Porter-Duff source-over (`src` over `dst`, both packed BGRA `0xAARRGGBB`).
#[inline]
fn over(src: u32, dst: u32) -> u32 {
    let sa = (src >> 24) & 0xff;
    if sa == 0 {
        return dst;
    }
    if sa == 255 || dst == 0 {
        return src;
    }
    let inv = 255 - sa;
    let out = |shift: u32| {
        let s = (src >> shift) & 0xff;
        let d = (dst >> shift) & 0xff;
        (s + (d * inv + 127) / 255).min(255)
    };
    out(0) | (out(8) << 8) | (out(16) << 16) | (out(24) << 24)
}

#[inline]
fn pack_premul_bgra(r: f32, g: f32, b: f32, alpha: f32) -> u32 {
    let a = (alpha * 255.0).round().clamp(0.0, 255.0) as u32;
    if a == 0 {
        return 0;
    }
    let pr = (r * alpha).round().clamp(0.0, 255.0) as u32;
    let pg = (g * alpha).round().clamp(0.0, 255.0) as u32;
    let pb = (b * alpha).round().clamp(0.0, 255.0) as u32;
    pb | (pg << 8) | (pr << 16) | (a << 24)
}

fn sd_squircle_raw(p: [f32; 2], b: [f32; 2], r: f32, n: f32) -> f32 {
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

fn sd_squircle_box(p: [f32; 2], b: [f32; 2], r: f32, n: f32) -> f32 {
    let d = sd_squircle_raw(p, b, r, n);
    let eps = 0.5;
    let gx =
        sd_squircle_raw([p[0] + eps, p[1]], b, r, n) - sd_squircle_raw([p[0] - eps, p[1]], b, r, n);
    let gy =
        sd_squircle_raw([p[0], p[1] + eps], b, r, n) - sd_squircle_raw([p[0], p[1] - eps], b, r, n);
    let g_len = (gx * gx + gy * gy).sqrt();
    if g_len > 1e-4 { d / g_len.max(0.5) } else { d }
}

fn fill_squircle(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    rect: LocalRect,
    corner_radius: f32,
    corner_power: f32,
    fill_rgba: u32,
) {
    let l = rect.left.max(0);
    let t = rect.top.max(0);
    let r = rect.right.min(width);
    let b = rect.bottom.min(height);
    if r <= l || b <= t {
        return;
    }
    let lf = rect.left as f32;
    let tf = rect.top as f32;
    let rf = rect.right as f32;
    let bf = rect.bottom as f32;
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
            pixels[idx] = over(src, pixels[idx]);
        }
    }
}

/// Draws an anti-aliased circular red close button with a crisp white `×` cross.
fn draw_close_button(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    rect: LocalRect,
    circle_rgba: u32,
    scale: f32,
) {
    let l = (rect.left - 1).max(0);
    let t = (rect.top - 1).max(0);
    let r = (rect.right + 1).min(width);
    let b = (rect.bottom + 1).min(height);
    if r <= l || b <= t {
        return;
    }
    let cx = (rect.left + rect.right) as f32 * 0.5;
    let cy = (rect.top + rect.bottom) as f32 * 0.5;
    let radius = (rect.width().min(rect.height()) as f32) * 0.5;

    let cr = ((circle_rgba >> 24) & 0xff) as f32;
    let cg = ((circle_rgba >> 16) & 0xff) as f32;
    let cb = ((circle_rgba >> 8) & 0xff) as f32;
    let circle_alpha = (circle_rgba & 0xff) as f32 / 255.0;

    // Cross arm half-length & stroke half-thickness in physical px.
    let arm = (radius * 0.34).max(2.0);
    let stroke_half = (0.62 * scale).max(0.65);

    for y in t..b {
        let py = y as f32 + 0.5 - cy;
        for x in l..r {
            let px = x as f32 + 0.5 - cx;
            let dist_circle = (px * px + py * py).sqrt() - radius;
            let circle_cov = (0.5 - dist_circle).clamp(0.0, 1.0);
            if circle_cov <= 0.001 {
                continue;
            }
            let idx = (y * width + x) as usize;
            let bg = pack_premul_bgra(cr, cg, cb, circle_alpha * circle_cov);
            let mut dst = over(bg, pixels[idx]);

            // Signed distance to the two diagonals of the `×` cross.
            let d1 = sd_segment([px, py], [-arm, -arm], [arm, arm]) - stroke_half;
            let d2 = sd_segment([px, py], [arm, -arm], [-arm, arm]) - stroke_half;
            let cross_cov = (0.5 - d1.min(d2)).clamp(0.0, 1.0);
            if cross_cov > 0.001 {
                let fg = pack_premul_bgra(255.0, 255.0, 255.0, cross_cov * 0.96);
                dst = over(fg, dst);
            }
            pixels[idx] = dst;
        }
    }
}

#[inline]
fn sd_segment(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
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

/// Smoothly downscales/blits a straight-alpha BGRA icon into premultiplied-BGRA `pixels`.
fn blit_icon_bilinear(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    icon: &PreviewIcon,
    dst: LocalRect,
    opacity: f32,
) {
    let sw = icon.width as i32;
    let sh = icon.height as i32;
    let dw = dst.width();
    let dh = dst.height();
    if sw <= 0 || sh <= 0 || dw <= 0 || dh <= 0 {
        return;
    }
    if icon.bgra.len() < (sw as usize) * (sh as usize) * 4 {
        return;
    }

    let l = dst.left.max(0);
    let t = dst.top.max(0);
    let r = dst.right.min(width);
    let b = dst.bottom.min(height);

    let sample = |ix: i32, iy: i32| -> [f32; 4] {
        let cx = ix.clamp(0, sw - 1) as usize;
        let cy = iy.clamp(0, sh - 1) as usize;
        let off = (cy * sw as usize + cx) * 4;
        let sb = icon.bgra[off] as f32;
        let sg = icon.bgra[off + 1] as f32;
        let sr = icon.bgra[off + 2] as f32;
        let sa = icon.bgra[off + 3] as f32 / 255.0;
        // Premultiply before bilinear filtering to avoid dark fringes around edges.
        [sr * sa, sg * sa, sb * sa, sa]
    };

    for y in t..b {
        let v = ((y - dst.top) as f32 + 0.5) * (sh as f32 / dh as f32) - 0.5;
        let y0 = v.floor() as i32;
        let fy = v - y0 as f32;
        for x in l..r {
            let u = ((x - dst.left) as f32 + 0.5) * (sw as f32 / dw as f32) - 0.5;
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
            pixels[idx] = over(src, pixels[idx]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::UiFontPreset;
    use crate::layout::PhysRect;
    use crate::taskbar::preview::layout::compute_layout;
    use crate::theme::{GlassThemeKind, menu_look};

    #[test]
    fn close_button_renders_only_for_hovered_card() {
        let look = menu_look(UiFontPreset::System, 500, GlassThemeKind::DarkSmoked);
        let work = PhysRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let btn = PhysRect {
            left: 800,
            top: 1020,
            right: 848,
            bottom: 1068,
        };
        let layout = compute_layout(
            &[Some((1920, 1080)), Some((1200, 1000))],
            btn,
            1010,
            work,
            1.0,
            look.corners,
            look.spacing,
        )
        .unwrap();
        let items = vec![
            RenderItem {
                title: "Window A",
                icon: None,
                has_live_thumb: true,
            },
            RenderItem {
                title: "Window B",
                icon: None,
                has_live_thumb: true,
            },
        ];

        let idle_buf = rasterize_preview(&layout, &items, PreviewHit::None, look.material, &look.fonts);
        let hov_buf = rasterize_preview(&layout, &items, PreviewHit::Item(0), look.material, &look.fonts);

        let w = layout.content.width();
        let c0 = layout.items[0].close_rect;
        let cx = (c0.left + c0.right) / 2;
        let cy = (c0.top + c0.bottom) / 2;
        let px_idle = idle_buf[(cy * w + cx) as usize];
        let px_hov = hov_buf[(cy * w + cx) as usize];

        // Idle close button region has zero alpha; hovered card draws the red close button.
        assert_eq!(px_idle >> 24, 0);
        assert!(px_hov >> 24 > 180);

        // Card 1's close button must still be completely invisible when only Card 0 is hovered.
        let c1 = layout.items[1].close_rect;
        let c1x = (c1.left + c1.right) / 2;
        let c1y = (c1.top + c1.bottom) / 2;
        assert_eq!(hov_buf[(c1y * w + c1x) as usize] >> 24, 0);
    }
}

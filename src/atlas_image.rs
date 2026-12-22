//! GPUI `DirectXAtlas` polychrome tile safety helpers.
//!
//! GPUI `0.2.2`'s Windows `DirectXAtlas` packs polychrome sprites (`RenderImage`) with
//! `padding: 0`, `MipLevels: 1`, and a `D3D11_FILTER_MIN_MAG_MIP_LINEAR` sampler without
//! half-texel UV clamping. Whenever a sprite is drawn at any scale other than exact 1:1,
//! bilinear filtering along its outer edge samples across the tile boundary into whichever
//! neighbor sprite happens to be packed adjacent in the GPU atlas.
//!
//! Every polychrome image uploaded through this module enforces two invariants:
//! 1. **1px transparent gutter (`alpha == 0`)** around all four edges (sufficient for both
//!    upscaling and downscaling because `DirectXAtlas` allocates `MipLevels: 1` with no
//!    mipmaps). Adjacent tiles always see `alpha == 0` across tile boundaries.
//! 2. **RGB edge bleeding into all transparent pixels** (including the 1px gutter), because
//!    GPUI samples straight-alpha textures and interpolates RGB and alpha independently.
//!    Keeping the nearest visible icon RGB in `alpha == 0` pixels eliminates dark fringes
//!    around full-bleed icons and anti-aliased silhouettes.

use std::collections::VecDeque;
use std::sync::Arc;

use gpui::{AnyElement, Bounds, Corners, IntoElement, Pixels, RenderImage, Styled, Window, canvas, point, px, size};
use image::{Frame, ImageBuffer, Rgba};
use smallvec::SmallVec;

/// Transparent safety border added around every uploaded icon/picture tile (in texels).
pub const ATLAS_GUTTER_PX: u32 = 1;

/// Propagates the RGB color of the nearest visible (`alpha != 0`) pixel into every fully
/// transparent (`alpha == 0`) pixel via O(W*H) multi-source BFS while keeping `alpha == 0`.
///
/// Channel-order agnostic (works identically on BGRA and RGBA buffers).
pub fn bleed_transparent_bgra(pixels: &mut [u8], w: u32, h: u32) {
    let w = w as usize;
    let h = h as usize;
    let total = w.saturating_mul(h);
    if total == 0 || pixels.len() < total * 4 {
        return;
    }

    let mut visited = vec![false; total];
    let mut queue = VecDeque::with_capacity(total);
    for i in 0..total {
        if pixels[i * 4 + 3] != 0 {
            visited[i] = true;
            queue.push_back(i);
        }
    }
    if queue.is_empty() || queue.len() == total {
        return;
    }

    while let Some(idx) = queue.pop_front() {
        let x = idx % w;
        let y = idx / w;
        let src = idx * 4;
        let c0 = pixels[src];
        let c1 = pixels[src + 1];
        let c2 = pixels[src + 2];

        let mut visit = |nx: usize, ny: usize| {
            let nidx = ny * w + nx;
            if !visited[nidx] {
                visited[nidx] = true;
                let dst = nidx * 4;
                pixels[dst] = c0;
                pixels[dst + 1] = c1;
                pixels[dst + 2] = c2;
                pixels[dst + 3] = 0;
                queue.push_back(nidx);
            }
        };

        if x > 0 {
            visit(x - 1, y);
        }
        if x + 1 < w {
            visit(x + 1, y);
        }
        if y > 0 {
            visit(x, y - 1);
        }
        if y + 1 < h {
            visit(x, y + 1);
        }
    }
}

/// Pads a `w x h` BGRA image with a `1px` transparent gutter on all four sides and bleeds
/// the nearest visible RGB into every transparent pixel (including the gutter).
pub fn pad_and_bleed_bgra(w: u32, h: u32, bgra: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let expected = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    if w == 0 || h == 0 || bgra.len() != expected {
        return None;
    }

    let pad = ATLAS_GUTTER_PX;
    let pw = w.checked_add(pad * 2)?;
    let ph = h.checked_add(pad * 2)?;
    let mut out = vec![0u8; (pw as usize).checked_mul(ph as usize)?.checked_mul(4)?];

    let src_stride = (w as usize) * 4;
    let dst_stride = (pw as usize) * 4;
    let x_off = (pad as usize) * 4;
    for y in 0..(h as usize) {
        let src_start = y * src_stride;
        let dst_start = (y + pad as usize) * dst_stride + x_off;
        out[dst_start..dst_start + src_stride]
            .copy_from_slice(&bgra[src_start..src_start + src_stride]);
    }

    bleed_transparent_bgra(&mut out, pw, ph);
    Some((pw, ph, out))
}

/// Builds a GPUI `RenderImage` with a `1px` RGB-bled transparent gutter so it can never
/// bleed into or sample from adjacent tiles in GPUI's `DirectXAtlas`.
pub fn bgra_to_atlas_image(w: u32, h: u32, bgra: Vec<u8>) -> Option<Arc<RenderImage>> {
    let (pw, ph, padded) = pad_and_bleed_bgra(w, h, &bgra)?;
    let buf = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(pw, ph, padded)?;
    Some(Arc::new(RenderImage::new(SmallVec::from_elem(
        Frame::new(buf),
        1,
    ))))
}

/// Zeroes only the alpha channel on the outermost `1px` ring of an already-padded straight-alpha
/// surface (such as `text_shadow` or `badge`), preserving its RGB and exact pixel dimensions so
/// faint blur tails can never leak across zero-padding atlas boundaries.
pub fn zero_outer_alpha_ring(bgra: &mut [u8], w: usize, h: usize) {
    if w < 3 || h < 3 || bgra.len() < w.saturating_mul(h).saturating_mul(4) {
        return;
    }
    for x in 0..w {
        bgra[x * 4 + 3] = 0;
        bgra[((h - 1) * w + x) * 4 + 3] = 0;
    }
    for y in 1..(h - 1) {
        bgra[(y * w) * 4 + 3] = 0;
        bgra[(y * w + (w - 1)) * 4 + 3] = 0;
    }
}

/// Computes the physical quad size `(quad_w, quad_h)` for a gutter-padded `RenderImage` so that
/// its inner content maps to `(visual_w_phys, visual_h_phys)` without shrinkage or 1:1 blur.
pub fn padded_quad_size(
    tile_w: i32,
    tile_h: i32,
    visual_w_phys: f32,
    visual_h_phys: f32,
) -> (i32, i32) {
    let gutter_2 = (ATLAS_GUTTER_PX * 2) as i32;
    if tile_w > gutter_2 && tile_h > gutter_2 {
        let inner_w = (tile_w - gutter_2) as f32;
        let inner_h = (tile_h - gutter_2) as f32;
        (
            (visual_w_phys * (tile_w as f32 / inner_w)).round().max(1.0) as i32,
            (visual_h_phys * (tile_h as f32 / inner_h)).round().max(1.0) as i32,
        )
    } else {
        (
            visual_w_phys.round().max(1.0) as i32,
            visual_h_phys.round().max(1.0) as i32,
        )
    }
}

/// Computes logical `Bounds<Pixels>` that survive GPUI's `paint_image` physical-pixel snapping
/// (`bounds.scale(scale).map_origin(floor).map_size(ceil)`) with 100% exact 1:1 texel alignment
/// at fractional DPI scales (1.25, 1.5, 1.75, 2.25, etc.) — preventing +1px bilinear stretching.
pub fn exact_paint_bounds(
    origin_x_phys: f32,
    origin_y_phys: f32,
    img_w: i32,
    img_h: i32,
    scale: f32,
) -> Bounds<Pixels> {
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

/// Paints a gutter-padded `RenderImage` centered at `(visual_cx_phys, visual_cy_phys)` so its
/// inner icon occupies `(visual_w_phys, visual_h_phys)` with exact physical-pixel alignment.
pub fn paint_padded_centered(
    window: &mut Window,
    image: &Arc<RenderImage>,
    visual_cx_phys: f32,
    visual_cy_phys: f32,
    visual_w_phys: f32,
    visual_h_phys: f32,
    scale: f32,
) {
    let sz = image.size(0);
    let (quad_w, quad_h) = padded_quad_size(
        sz.width.0.max(1),
        sz.height.0.max(1),
        visual_w_phys,
        visual_h_phys,
    );
    // Use integer half-quad / floor-gutter offsets so odd padded quads (such as 96x96+2px
    // icons drawn at 48px on 150% DPI -> quad_w = 49) never subtract `24.5` from integer-aligned
    // resting centers and land on a `.5` rounding cliff in X or Y.
    let x_phys = (visual_cx_phys - (quad_w / 2) as f32).round();
    let gutter_y = ((quad_h as f32 - visual_h_phys) * 0.5).floor();
    let y_phys = (visual_cy_phys - visual_h_phys * 0.5 - gutter_y).round();
    let bounds = exact_paint_bounds(x_phys, y_phys, quad_w, quad_h, scale);
    let _ = window.paint_image(bounds, Corners::default(), image.clone(), 0, false);
}

/// Renders a gutter-padded `RenderImage` inside a `size_log x size_log` layout slot while
/// compensating for the transparent gutter so icons keep exact visual size and 1:1 sharpness.
pub fn padded_icon_element(image: Arc<RenderImage>, size_log: f32) -> AnyElement {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let scale = window.scale_factor().max(1.0);
            let w_log = f32::from(bounds.size.width);
            let h_log = f32::from(bounds.size.height);
            let x_log = f32::from(bounds.origin.x);
            let y_log = f32::from(bounds.origin.y);
            let vis_w = (w_log * scale).round().max(1.0);
            let vis_h = (h_log * scale).round().max(1.0);
            let vis_cx = (x_log + w_log * 0.5) * scale;
            let vis_cy = (y_log + h_log * 0.5) * scale;
            paint_padded_centered(window, &image, vis_cx, vis_cy, vis_w, vis_h, scale);
        },
    )
    .w(px(size_log))
    .h(px(size_log))
    .flex_shrink_0()
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pad_and_bleed_adds_transparent_gutter_with_edge_rgb() {
        // 2x2 opaque BGRA: left column red (0,0,255,255), right column green (0,255,0,255).
        let src = vec![
            0, 0, 255, 255, 0, 255, 0, 255, //
            0, 0, 255, 255, 0, 255, 0, 255,
        ];
        let (pw, ph, padded) = pad_and_bleed_bgra(2, 2, &src).expect("padded");
        assert_eq!((pw, ph), (4, 4));

        // Entire outer 1px perimeter must stay alpha == 0 and carry nearest visible RGB.
        for y in 0..4usize {
            for x in 0..4usize {
                let i = (y * 4 + x) * 4;
                let px = &padded[i..i + 4];
                if x == 0 || y == 0 || x == 3 || y == 3 {
                    assert_eq!(px[3], 0, "gutter ({x},{y}) must be transparent");
                    assert!(
                        px[1] == 255 || px[2] == 255,
                        "gutter ({x},{y}) should bleed edge RGB instead of black, got {px:?}"
                    );
                } else {
                    assert_eq!(px[3], 255, "inner ({x},{y}) stays opaque");
                }
            }
        }
        // Left gutter specifically inherits red from left column; right gutter inherits green.
        assert_eq!(&padded[(4) * 4..(4) * 4 + 4], &[0, 0, 255, 0]);
        assert_eq!(&padded[(7) * 4..(7) * 4 + 4], &[0, 255, 0, 0]);
    }

    #[test]
    fn zero_outer_alpha_ring_preserves_rgb_and_inner_pixels() {
        let mut buf = vec![200u8; 3 * 3 * 4];
        zero_outer_alpha_ring(&mut buf, 3, 3);
        for y in 0..3 {
            for x in 0..3 {
                let i = (y * 3 + x) * 4;
                assert_eq!(&buf[i..i + 3], &[200, 200, 200]);
                let expected_a = if x == 1 && y == 1 { 200 } else { 0 };
                assert_eq!(buf[i + 3], expected_a);
            }
        }
    }

    #[test]
    fn padded_quad_size_preserves_exact_1to1_and_monotonic_wave_growth() {
        // 32x32 icon padded to 34x34 drawn at 32px must expand to exact 34x34 (1:1 inner texels).
        assert_eq!(padded_quad_size(34, 34, 32.0, 32.0), (34, 34));

        // Across Dock wave growth 60..=84px, quad size grows monotonically with no multi-px jumps.
        let mut prev = 0;
        for vis in 60..=84 {
            let (qw, _) = padded_quad_size(34, 34, vis as f32, vis as f32);
            if prev > 0 {
                assert!(
                    qw >= prev && qw - prev <= 2,
                    "unexpected jump at vis={vis}: {prev} -> {qw}"
                );
            }
            prev = qw;
        }
    }
}

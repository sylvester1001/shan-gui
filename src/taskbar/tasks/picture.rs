//! Load Start / Search / Task View pictures into the format GPUI samples.
//!
//! The atlas sampler is linear. A transparent pixel stored as black gets mixed
//! into neighboring edges and turns gaps and outlines gray. Fully transparent
//! pixels keep alpha 0, but take on the color of the nearest visible pixel so
//! that mix stays the picture's own color.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use gpui::RenderImage;
use image::{Frame, ImageBuffer, Rgba};
use smallvec::SmallVec;

const SVG_EDGE: u32 = 192;

pub fn load_picture(path: &Path) -> Option<Arc<RenderImage>> {
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock().ok()?;
    if let Some(hit) = guard.get(path) {
        return hit.clone();
    }
    let loaded = decode_picture(path).map(bgra_to_render_image);
    guard.insert(path.to_path_buf(), loaded.clone());
    loaded
}

fn decode_picture(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    let bytes = std::fs::read(path).ok()?;
    let (w, h, mut rgba) = if path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"))
    {
        raster_svg(&bytes, SVG_EDGE)?
    } else {
        decode_png(&bytes)?
    };
    bleed_transparent(&mut rgba, w, h);
    rgba_to_bgra(&mut rgba);
    Some((w, h, rgba))
}

fn raster_svg(bytes: &[u8], edge: u32) -> Option<(u32, u32, Vec<u8>)> {
    let tree = resvg::usvg::Tree::from_data(bytes, &resvg::usvg::Options::default()).ok()?;
    let size = tree.size();
    let scale = edge as f32 / size.width().max(size.height());
    let w = (size.width() * scale).round().max(1.0) as u32;
    let h = (size.height() * scale).round().max(1.0) as u32;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(w, h)?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let mut rgba = pixmap.take();
    for px in rgba.chunks_exact_mut(4) {
        unpremultiply(px);
    }
    Some((w, h, rgba))
}

fn decode_png(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let image = image::load_from_memory(bytes).ok()?.into_rgba8();
    let (w, h) = image.dimensions();
    Some((w, h, image.into_raw()))
}

fn unpremultiply(px: &mut [u8]) {
    let a = px[3];
    if a == 0 || a == 255 {
        return;
    }
    let af = f32::from(a) / 255.0;
    for channel in &mut px[..3] {
        *channel = (f32::from(*channel) / af).round().clamp(0.0, 255.0) as u8;
    }
}

/// Copy RGB from the nearest visible pixel into fully transparent pixels.
/// Alpha stays 0, so the hole is still a hole.
fn bleed_transparent(pixels: &mut [u8], w: u32, h: u32) {
    let w = w as i32;
    let h = h as i32;
    let mut filled = vec![false; (w * h) as usize];
    for (i, px) in pixels.chunks_exact(4).enumerate() {
        filled[i] = px[3] != 0;
    }
    for _ in 0..64 {
        let snapshot = pixels.to_vec();
        let known = filled.clone();
        let mut changed = false;
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) as usize;
                if known[i] {
                    continue;
                }
                for (dx, dy) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                    let nx = x + dx;
                    let ny = y + dy;
                    if nx < 0 || ny < 0 || nx >= w || ny >= h {
                        continue;
                    }
                    let j = (ny * w + nx) as usize;
                    if !known[j] {
                        continue;
                    }
                    let src = j * 4;
                    let dst = i * 4;
                    pixels[dst] = snapshot[src];
                    pixels[dst + 1] = snapshot[src + 1];
                    pixels[dst + 2] = snapshot[src + 2];
                    filled[i] = true;
                    changed = true;
                    break;
                }
            }
        }
        if !changed {
            break;
        }
    }
}

fn rgba_to_bgra(pixels: &mut [u8]) {
    for px in pixels.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
}

fn bgra_to_render_image((w, h, bgra): (u32, u32, Vec<u8>)) -> Arc<RenderImage> {
    let buf = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(w, h, bgra)
        .expect("picture buffer matches its dimensions");
    Arc::new(RenderImage::new(SmallVec::from_elem(Frame::new(buf), 1)))
}

static CACHE: OnceLock<Mutex<HashMap<PathBuf, Option<Arc<RenderImage>>>>> = OnceLock::new();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bleed_fills_a_transparent_pixel_without_giving_it_opacity() {
        let mut pixels = vec![
            10, 20, 30, 255, //
            0, 0, 0, 0, //
            40, 50, 60, 255,
        ];
        bleed_transparent(&mut pixels, 3, 1);
        assert_eq!(pixels[7], 0);
        assert!(pixels[4..7] == [10, 20, 30] || pixels[4..7] == [40, 50, 60]);
    }

    #[test]
    fn start_gap_is_transparent_but_not_black() {
        let path = super::super::shell_glyphs::bundled_icon("Windows_11_start_button_icon.svg");
        let (w, h, bgra) = decode_picture(&path).expect("start svg");
        let x = w / 2;
        let y = h / 2;
        let i = ((y * w + x) * 4) as usize;
        let px = &bgra[i..i + 4];
        assert!(
            px[3] < 250,
            "center of the four panes should stay open, got {px:?}"
        );
        assert!(
            u16::from(px[0]) + u16::from(px[1]) + u16::from(px[2]) > 30,
            "open pixel should keep the logo color, got {px:?}"
        );
    }

    #[test]
    fn task_view_top_edge_is_not_black() {
        let path = super::super::shell_glyphs::bundled_icon("icons8-task-view-96.png");
        let (w, h, bgra) = decode_picture(&path).expect("task view png");
        assert!(h > 2);
        let i = ((w / 2) * 4) as usize;
        let px = &bgra[i..i + 4];
        assert_eq!(px[3], 0, "top margin stays transparent");
        assert!(
            u16::from(px[0]) + u16::from(px[1]) + u16::from(px[2]) > 30,
            "top margin should carry the icon color, got {px:?}"
        );
    }
}

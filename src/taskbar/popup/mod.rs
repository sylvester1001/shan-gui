//! Shared infrastructure for floating Liquid Glass popups (context menus & window previews).

pub(crate) mod canvas;
pub(crate) mod hit_window;
pub(crate) mod place;
pub(crate) mod text;

use std::sync::Arc;

use gpui::RenderImage;

pub use place::MenuAnchor;

/// Straight-alpha BGRA icon bitmap shared across menus, Jump Lists, and window previews.
#[derive(Clone)]
pub struct IconBitmap {
    pub width: u32,
    pub height: u32,
    pub bgra: Arc<Vec<u8>>,
}

/// Extracts a straight-alpha BGRA [`IconBitmap`] from a cached GPUI `RenderImage`.
pub fn icon_from_render_image(image: &Arc<RenderImage>) -> Option<IconBitmap> {
    let size = image.size(0);
    let w = size.width.0.max(0) as u32;
    let h = size.height.0.max(0) as u32;
    let bytes = image.as_bytes(0)?;
    if w == 0 || h == 0 || bytes.len() < (w as usize).saturating_mul(h as usize).saturating_mul(4) {
        return None;
    }
    Some(IconBitmap {
        width: w,
        height: h,
        bgra: Arc::new(bytes.to_vec()),
    })
}

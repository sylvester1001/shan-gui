//! Decoupled Liquid Glass hover live-thumbnail preview (`DwmRegisterThumbnail` + shared `GlassPlate`).
//!
//! Designed around [`PreviewTarget`] so it works identically for individual taskbar
//! tabs, compact grouped app icons, and future macOS-style icon-only Dock mode.

mod host;
pub mod layout;
mod render;

use std::sync::Arc;

use gpui::RenderImage;

use crate::taskbar::tasks::TaskWindowItem;
use crate::theme::MenuLook;

pub use host::{PreviewTarget, PreviewWindow};
pub use render::PreviewIcon;

/// Extracts a straight-alpha BGRA [`PreviewIcon`] from a cached GPUI `RenderImage`.
pub fn icon_from_render_image(image: &Arc<RenderImage>) -> Option<PreviewIcon> {
    let size = image.size(0);
    let w = size.width.0.max(0) as u32;
    let h = size.height.0.max(0) as u32;
    let bytes = image.as_bytes(0)?;
    if w == 0 || h == 0 || bytes.len() < (w as usize).saturating_mul(h as usize).saturating_mul(4) {
        return None;
    }
    Some(PreviewIcon {
        width: w,
        height: h,
        bgra: Arc::new(bytes.to_vec()),
    })
}

/// Converts taskbar window items into [`PreviewWindow`] entries for [`PreviewTarget`].
pub fn preview_windows_from_tasks(
    windows: &[TaskWindowItem],
    fallback_icon: Option<&Arc<RenderImage>>,
) -> Vec<PreviewWindow> {
    let fallback = fallback_icon.and_then(icon_from_render_image);
    windows
        .iter()
        .map(|w| {
            let icon = w
                .icon
                .as_ref()
                .and_then(icon_from_render_image)
                .or_else(|| fallback.clone());
            PreviewWindow {
                hwnd_raw: w.hwnd_raw,
                title: w.title.clone(),
                is_active: w.is_active,
                icon,
            }
        })
        .collect()
}

/// Notify that the pointer entered a running taskbar button / dock icon.
pub fn hover_enter(target: PreviewTarget) {
    host::post_command(host::PreviewCommand::HoverEnter(target));
}

/// Notify that the pointer left the taskbar button identified by `key`.
pub fn hover_leave(key: &str) {
    host::post_command(host::PreviewCommand::HoverLeave(key.to_string()));
}

/// Toggle the live thumbnail preview immediately on left-click of a multi-window group.
pub fn toggle_from_click(target: PreviewTarget) {
    host::post_command(host::PreviewCommand::ToggleClick(target));
}

/// Live-sync an open preview when the taskbar window list or glass theme changes.
pub fn sync_live(windows: &[TaskWindowItem], look: MenuLook) {
    if !host::is_open() {
        return;
    }
    let live = windows
        .iter()
        .map(|w| {
            (
                w.hwnd_raw,
                w.title.clone(),
                w.is_active,
                w.icon.as_ref().and_then(icon_from_render_image),
            )
        })
        .collect();
    host::post_command(host::PreviewCommand::SyncLive {
        windows: live,
        look,
    });
}

/// Immediately dismiss any pending or visible preview (e.g., on drag, click, fullscreen).
pub fn hide_now() {
    host::post_command(host::PreviewCommand::HideNow);
}

/// Smoothly hand off an active preview to a newly published context menu on the shared
/// `GlassPlate`: hides preview hit-testing immediately and dissolves DWM thumbnails over
/// ~65ms without sending a close signal to the glass plate.
pub fn handoff_to_menu() {
    host::post_command(host::PreviewCommand::HandoffToMenu);
}

/// Returns true while a hover preview panel is open.
pub fn is_open() -> bool {
    host::is_open()
}

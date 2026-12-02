//! Cross-thread request for the glass plate. The menu thread publishes a
//! rect; the glass thread owns the device and is the only one that draws it.
//!
//! `signal_menu` wakes the capture wait so a fade does not sit behind the
//! idle timeout.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::{
    Foundation::HANDLE,
    System::Threading::{CreateEventW, SetEvent},
};

use crate::layout::PhysRect;
use crate::theme::{GlassThemeKind, Material};

static BAR_THEME: AtomicU8 = AtomicU8::new(GlassThemeKind::DarkSmoked as u8);

/// Publishes the resolved glass theme to the D3D11 render thread and wakes it immediately.
pub fn publish_theme(kind: GlassThemeKind) {
    let prev = BAR_THEME.swap(kind.to_u8(), Ordering::AcqRel);
    if prev != kind.to_u8() {
        signal_menu();
    }
}

pub fn current_theme() -> GlassThemeKind {
    GlassThemeKind::from_u8(BAR_THEME.load(Ordering::Acquire))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PopupKind {
    Menu,
    Preview,
}

#[derive(Clone, Copy, Debug)]
pub struct PlateRequest {
    /// Glass window, larger than the menu by the shadow pad.
    pub plate: PhysRect,
    /// Interactive menu rect. The rounded shape is this rect, centered in the plate.
    pub content: PhysRect,
    pub corner_px: f32,
    pub corner_power: f32,
    pub scale: f32,
    pub material: Material,
    /// Invisible hit-test / keyboard input window. The plate stays directly beneath it.
    pub content_hwnd: isize,
    /// Distinguishes context menus (which use liquid spring open/morph/close) from hover previews.
    pub kind: PopupKind,
    /// Optional taskbar button / click anchor in physical screen coordinates for liquid open/close.
    pub anchor: Option<PhysRect>,
}

#[derive(Clone)]
pub struct OverlayBitmap {
    pub revision: u64,
    pub width: u32,
    pub height: u32,
    pub pixels: Arc<Vec<u32>>,
}

/// Borderless flowing hover-light target in content-local physical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HoverGlowTarget {
    pub center: [f32; 2],
    pub half_size: [f32; 2],
    pub cursor: [f32; 2],
}

struct Bridge {
    generation: u64,
    show: Option<PlateRequest>,
    closing: bool,
    opacity: f32,
    overlay_revision: u64,
    overlay: Option<OverlayBitmap>,
    hover_glow: Option<HoverGlowTarget>,
}

static BRIDGE: Mutex<Bridge> = Mutex::new(Bridge {
    generation: 0,
    show: None,
    closing: false,
    opacity: 0.0,
    overlay_revision: 0,
    overlay: None,
    hover_glow: None,
});

fn lock() -> std::sync::MutexGuard<'static, Bridge> {
    BRIDGE.lock().unwrap_or_else(|err| err.into_inner())
}

#[allow(dead_code)]
pub fn publish_open(request: PlateRequest) -> u64 {
    let mut bridge = lock();
    bridge.generation = bridge.generation.wrapping_add(1).max(1);
    let generation = bridge.generation;
    bridge.show = Some(request);
    bridge.closing = false;
    bridge.hover_glow = None;
    drop(bridge);
    signal_menu();
    generation
}

/// Atomically publishes a new glass menu plate request together with its initial
/// overlay bitmap so the glass loop sees both in one snapshot and never wakes up
/// with a stale bitmap from a prior menu.
pub fn publish_open_with_overlay(
    request: PlateRequest,
    width: i32,
    height: i32,
    pixels: Vec<u32>,
) -> u64 {
    let mut bridge = lock();
    bridge.generation = bridge.generation.wrapping_add(1).max(1);
    let generation = bridge.generation;
    bridge.show = Some(request);
    bridge.closing = false;
    bridge.hover_glow = None;
    if width > 0 && height > 0 {
        bridge.overlay_revision = bridge.overlay_revision.wrapping_add(1);
        let revision = bridge.overlay_revision;
        bridge.overlay = Some(OverlayBitmap {
            revision,
            width: width as u32,
            height: height as u32,
            pixels: Arc::new(pixels),
        });
    }
    drop(bridge);
    signal_menu();
    generation
}

/// Publishes a borderless flowing hover-light target for the active preview generation.
pub fn publish_hover_glow(generation: u64, glow: Option<HoverGlowTarget>) {
    if generation == 0 {
        return;
    }
    let mut bridge = lock();
    if bridge.generation != generation || bridge.closing {
        return;
    }
    if bridge.hover_glow == glow {
        return;
    }
    bridge.hover_glow = glow;
    drop(bridge);
    signal_menu();
}

/// Publishes a hover/keyboard overlay update only if `generation` is still the
/// active menu, preventing a closing old menu from overwriting a newer menu's UI.
pub fn publish_overlay_for(generation: u64, width: i32, height: i32, pixels: Vec<u32>) {
    if generation == 0 || width <= 0 || height <= 0 {
        return;
    }
    let mut bridge = lock();
    if bridge.generation != generation || bridge.closing {
        return;
    }
    bridge.overlay_revision = bridge.overlay_revision.wrapping_add(1);
    let revision = bridge.overlay_revision;
    bridge.overlay = Some(OverlayBitmap {
        revision,
        width: width as u32,
        height: height as u32,
        pixels: Arc::new(pixels),
    });
    drop(bridge);
    signal_menu();
}

pub fn overlay() -> Option<OverlayBitmap> {
    lock().overlay.clone()
}

pub fn publish_close() {
    lock().closing = true;
    signal_menu();
}

pub fn publish_close_if_gen(generation: u64) {
    if generation == 0 {
        return;
    }
    let mut bridge = lock();
    if bridge.generation == generation && !bridge.closing {
        bridge.closing = true;
        drop(bridge);
        signal_menu();
    }
}

/// Auto-reset event. The capture wait includes it so open and close run on the next loop.
pub fn menu_event_raw() -> isize {
    static EVENT: OnceLock<isize> = OnceLock::new();
    *EVENT.get_or_init(|| unsafe {
        CreateEventW(None, false, false, None)
            .map(|handle| handle.0 as isize)
            .unwrap_or(0)
    })
}

/// Wakes the glass render loop immediately so animations do not wait behind the idle timeout.
pub fn wake_glass_loop() {
    signal_menu();
}

fn signal_menu() {
    let raw = menu_event_raw();
    if raw != 0 {
        unsafe {
            let _ = SetEvent(HANDLE(raw as *mut core::ffi::c_void));
        }
    }
}

pub fn is_closing_for(generation: u64) -> bool {
    let bridge = lock();
    bridge.generation != generation || bridge.closing
}

#[allow(dead_code)]
pub fn opacity() -> f32 {
    lock().opacity
}

pub fn set_opacity(opacity: f32) {
    lock().opacity = opacity.clamp(0.0, 1.0);
}

pub struct PlateSnapshot {
    pub generation: u64,
    pub show: Option<PlateRequest>,
    pub closing: bool,
    pub overlay_revision: u64,
    pub hover_glow: Option<HoverGlowTarget>,
}

pub fn snapshot() -> PlateSnapshot {
    let bridge = lock();
    PlateSnapshot {
        generation: bridge.generation,
        show: bridge.show,
        closing: bridge.closing,
        overlay_revision: bridge.overlay_revision,
        hover_glow: bridge.hover_glow,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn dummy_request() -> PlateRequest {
        let rect = PhysRect {
            left: 0,
            top: 0,
            right: 200,
            bottom: 120,
        };
        PlateRequest {
            plate: rect,
            content: rect,
            corner_px: 24.0,
            corner_power: 2.8,
            scale: 1.0,
            material: crate::theme::light(),
            content_hwnd: 0,
            kind: PopupKind::Menu,
            anchor: None,
        }
    }

    #[test]
    fn stale_generation_close_does_not_close_newer_menu() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let g1 = publish_open(dummy_request());
        assert!(!is_closing_for(g1));

        let g2 = publish_open(dummy_request());
        assert_ne!(g1, g2);
        assert!(is_closing_for(g1));
        assert!(!is_closing_for(g2));

        // Late Drop from menu g1 must not close menu g2.
        publish_close_if_gen(g1);
        assert!(!is_closing_for(g2));

        // Closing g2 itself marks g2 closing.
        publish_close_if_gen(g2);
        assert!(is_closing_for(g2));
    }

    #[test]
    fn stale_generation_overlay_does_not_overwrite_newer_menu() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let g1 = publish_open_with_overlay(dummy_request(), 2, 2, vec![1, 2, 3, 4]);
        let g2 = publish_open_with_overlay(dummy_request(), 2, 2, vec![5, 6, 7, 8]);
        let rev_after_g2 = snapshot().overlay_revision;

        // Stale g1 overlay must be ignored.
        publish_overlay_for(g1, 2, 2, vec![9, 9, 9, 9]);
        assert_eq!(snapshot().overlay_revision, rev_after_g2);
        assert_eq!(overlay().unwrap().pixels.as_slice(), &[5, 6, 7, 8]);

        // Active g2 overlay updates cleanly.
        publish_overlay_for(g2, 2, 2, vec![10, 11, 12, 13]);
        assert_ne!(snapshot().overlay_revision, rev_after_g2);
        assert_eq!(overlay().unwrap().pixels.as_slice(), &[10, 11, 12, 13]);
    }
}

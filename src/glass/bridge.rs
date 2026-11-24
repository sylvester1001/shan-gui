//! Cross-thread request for the glass plate. The menu thread publishes a
//! rect; the glass thread owns the device and is the only one that draws it.
//!
//! `signal_menu` wakes the capture wait so a fade does not sit behind the
//! idle timeout.

use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::{
    Foundation::HANDLE,
    System::Threading::{CreateEventW, SetEvent},
};

use crate::layout::PhysRect;
use crate::theme::Material;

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
}

#[derive(Clone)]
pub struct OverlayBitmap {
    pub revision: u64,
    pub width: u32,
    pub height: u32,
    pub pixels: Arc<Vec<u32>>,
}

struct Bridge {
    generation: u64,
    show: Option<PlateRequest>,
    closing: bool,
    opacity: f32,
    overlay_revision: u64,
    overlay: Option<OverlayBitmap>,
}

static BRIDGE: Mutex<Bridge> = Mutex::new(Bridge {
    generation: 0,
    show: None,
    closing: false,
    opacity: 0.0,
    overlay_revision: 0,
    overlay: None,
});

fn lock() -> std::sync::MutexGuard<'static, Bridge> {
    BRIDGE.lock().unwrap_or_else(|err| err.into_inner())
}

pub fn publish_open(request: PlateRequest) {
    let mut bridge = lock();
    bridge.generation = bridge.generation.wrapping_add(1);
    bridge.show = Some(request);
    bridge.closing = false;
    drop(bridge);
    signal_menu();
}

pub fn publish_overlay(width: i32, height: i32, pixels: Vec<u32>) {
    if width <= 0 || height <= 0 {
        return;
    }
    let mut bridge = lock();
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

/// Auto-reset event. The capture wait includes it so open and close run on the next loop.
pub fn menu_event_raw() -> isize {
    static EVENT: OnceLock<isize> = OnceLock::new();
    *EVENT.get_or_init(|| unsafe {
        CreateEventW(None, false, false, None)
            .map(|handle| handle.0 as isize)
            .unwrap_or(0)
    })
}

fn signal_menu() {
    let raw = menu_event_raw();
    if raw != 0 {
        unsafe {
            let _ = SetEvent(HANDLE(raw as *mut core::ffi::c_void));
        }
    }
}

pub fn is_closing() -> bool {
    lock().closing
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
}

pub fn snapshot() -> PlateSnapshot {
    let bridge = lock();
    PlateSnapshot {
        generation: bridge.generation,
        show: bridge.show,
        closing: bridge.closing,
        overlay_revision: bridge.overlay_revision,
    }
}

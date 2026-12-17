//! Cross-thread request for the glass plate. The menu thread publishes a
//! rect; the glass thread owns the device and is the only one that draws it.
//!
//! `signal_menu` wakes the capture wait so a fade does not sit behind the
//! idle timeout.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::{
    Foundation::HANDLE,
    System::Threading::{CreateEventW, SetEvent},
};

use crate::config::UiFontPreset;
use crate::layout::PhysRect;
use crate::theme::{GlassThemeKind, Material};

static BAR_THEME: AtomicU8 = AtomicU8::new(GlassThemeKind::DarkSmoked as u8);
/// Packed menu typography cache `(cjk_weight << 16) | preset_id` so tray right-click menus
/// never touch the filesystem on the interactive hot path.
static MENU_FONT_PACKED: AtomicU32 = AtomicU32::new(400u32 << 16);
/// Active glass bar width in physical pixels (`0` bits = full `bar_rect.width()`).
static BAR_WIDTH_PHYS: AtomicU32 = AtomicU32::new(0);
/// Packed physical screen X span `(left << 32) | right` of the active interactive pill
/// (`0` = entire `ui_hwnd` accepts input). Used by `ui_hwnd`'s `WM_NCHITTEST` so transparent
/// wings outside a centered Dock pill pass mouse clicks straight through to the desktop.
static BAR_HIT_SPAN_PHYS: AtomicU64 = AtomicU64::new(0);
/// Physical screen Y of the `60dp` glass bar's top edge (`i32::MIN` = unset).
static BAR_GLASS_TOP_PHYS: AtomicI32 = AtomicI32::new(i32::MIN);
/// Whether any magnified icon is currently protruding into `ui_hwnd`'s top overflow band.
static BAR_OVERFLOW_HIT_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Packed physical screen X span `(left << 32) | right` of the live protruding icon head rect.
static BAR_OVERFLOW_HIT_X: AtomicU64 = AtomicU64::new(0);
/// Packed physical screen Y span `(top << 32) | bottom` of the live protruding icon head rect.
static BAR_OVERFLOW_HIT_Y: AtomicU64 = AtomicU64::new(0);
/// Pending WGC dirty-rect self-echo budget bumped whenever GPUI renders `ui_hwnd`.
static UI_PRESENT_ECHO: AtomicU8 = AtomicU8::new(0);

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

fn font_preset_to_u16(preset: UiFontPreset) -> u16 {
    match preset {
        UiFontPreset::Auto => 0,
        UiFontPreset::GoogleSans => 1,
        UiFontPreset::Inter => 2,
        UiFontPreset::MiSans => 3,
        UiFontPreset::NotoSansSC => 4,
        UiFontPreset::System => 5,
    }
}

fn font_preset_from_u16(raw: u16) -> UiFontPreset {
    match raw {
        1 => UiFontPreset::GoogleSans,
        2 => UiFontPreset::Inter,
        3 => UiFontPreset::MiSans,
        4 => UiFontPreset::NotoSansSC,
        5 => UiFontPreset::System,
        _ => UiFontPreset::Auto,
    }
}

/// Caches the active UI font preset & CJK weight in lock-free memory for zero-I/O tray menus.
pub fn publish_menu_font(preset: UiFontPreset, cjk_weight: u16) {
    let packed = ((cjk_weight as u32) << 16) | (font_preset_to_u16(preset) as u32);
    MENU_FONT_PACKED.store(packed, Ordering::Release);
}

pub fn current_menu_font() -> (UiFontPreset, u16) {
    let packed = MENU_FONT_PACKED.load(Ordering::Acquire);
    let preset = font_preset_from_u16((packed & 0xffff) as u16);
    let weight = (packed >> 16) as u16;
    (preset, if weight == 0 { 400 } else { weight })
}

/// Publishes the active bar pill width (`width_phys`, `0.0` = full bar) and optional screen-X
/// hit-test span `(left_phys, right_phys)` for click-through outside a centered Dock pill.
pub fn publish_bar_pill_geometry(width_phys: f32, hit_span_phys: Option<(i32, i32)>) {
    let span_packed = match hit_span_phys {
        Some((left, right)) if right > left => {
            ((left as u32 as u64) << 32) | (right as u32 as u64)
        }
        _ => 0,
    };
    BAR_HIT_SPAN_PHYS.store(span_packed, Ordering::Release);

    let next_bits = if width_phys > 1.0 {
        width_phys.to_bits()
    } else {
        0
    };
    let prev_bits = BAR_WIDTH_PHYS.load(Ordering::Acquire);
    let prev_w = if prev_bits == 0 {
        0.0
    } else {
        f32::from_bits(prev_bits)
    };
    let next_w = if next_bits == 0 { 0.0 } else { width_phys };
    if (prev_w - next_w).abs() > 0.25 || (prev_bits == 0) != (next_bits == 0) {
        BAR_WIDTH_PHYS.store(next_bits, Ordering::Release);
        signal_menu();
    }
}

/// Returns the active bar pill width in physical pixels, clamped to `[120.0, full_width_phys]`.
pub fn current_bar_width_phys(full_width_phys: f32) -> f32 {
    let bits = BAR_WIDTH_PHYS.load(Ordering::Acquire);
    if bits == 0 {
        full_width_phys
    } else {
        f32::from_bits(bits).clamp(120.0, full_width_phys)
    }
}

/// Returns `Some((left_phys, right_phys))` when the bar is in compact Dock width and pixels
/// outside `[left_phys, right_phys)` should pass through (`HTTRANSPARENT`).
pub fn bar_hit_span_phys() -> Option<(i32, i32)> {
    let packed = BAR_HIT_SPAN_PHYS.load(Ordering::Acquire);
    if packed == 0 {
        return None;
    }
    let left = (packed >> 32) as u32 as i32;
    let right = (packed & 0xffff_ffff) as u32 as i32;
    (right > left).then_some((left, right))
}

/// Records the physical screen Y of the visible `60dp` glass bar's top edge so `ui_hwnd`'s
/// `WM_NCHITTEST` can distinguish the top transparent overflow strip from the glass bar band.
pub fn set_bar_glass_top_phys(top_phys: i32) {
    BAR_GLASS_TOP_PHYS.store(top_phys, Ordering::Release);
}

pub fn bar_glass_top_phys() -> Option<i32> {
    let v = BAR_GLASS_TOP_PHYS.load(Ordering::Acquire);
    (v != i32::MIN).then_some(v)
}

/// Publishes the tight physical screen bounding box of currently protruding magnified icon heads
/// inside `ui_hwnd`'s top overflow band (`None` = entire top overflow band passes through).
pub fn publish_bar_overflow_hit_rect(rect: Option<PhysRect>) {
    match rect {
        Some(r) if r.right > r.left && r.bottom > r.top => {
            let x = ((r.left as u32 as u64) << 32) | (r.right as u32 as u64);
            let y = ((r.top as u32 as u64) << 32) | (r.bottom as u32 as u64);
            BAR_OVERFLOW_HIT_X.store(x, Ordering::Release);
            BAR_OVERFLOW_HIT_Y.store(y, Ordering::Release);
            BAR_OVERFLOW_HIT_ACTIVE.store(true, Ordering::Release);
        }
        _ => {
            BAR_OVERFLOW_HIT_ACTIVE.store(false, Ordering::Release);
        }
    }
}

pub fn bar_overflow_hit_rect_phys() -> Option<PhysRect> {
    if !BAR_OVERFLOW_HIT_ACTIVE.load(Ordering::Acquire) {
        return None;
    }
    let x = BAR_OVERFLOW_HIT_X.load(Ordering::Acquire);
    let y = BAR_OVERFLOW_HIT_Y.load(Ordering::Acquire);
    let left = (x >> 32) as u32 as i32;
    let right = (x & 0xffff_ffff) as u32 as i32;
    let top = (y >> 32) as u32 as i32;
    let bottom = (y & 0xffff_ffff) as u32 as i32;
    (right > left && bottom > top).then_some(PhysRect {
        left,
        top,
        right,
        bottom,
    })
}

/// Records that GPUI is presenting a frame to `ui_hwnd` so WGC can recognize and drop
/// DWM's dirty-region echo for the excluded `ui_hwnd` (including its top overflow band)
/// instead of self-triggering redundant bar/plate DualKawase re-blurs on a static desktop.
pub fn note_ui_present() {
    let _ = UI_PRESENT_ECHO.try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
        Some(v.saturating_add(1).min(4))
    });
}

/// Drains pending `ui_hwnd` present notifications into the glass capture loop.
pub fn take_ui_present_echo() -> u8 {
    UI_PRESENT_ECHO.swap(0, Ordering::AcqRel)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlateSlot {
    Primary = 0,
    Secondary = 1,
}

impl PlateSlot {
    pub const fn index(self) -> usize {
        self as usize
    }
}

/// Live render frame produced for the D3D11 glass thread.
#[derive(Clone, Debug)]
pub struct SettingsSurfaceFrame {
    pub content: PhysRect,
    pub plate: PhysRect,
    pub corner_logical: f32,
    pub scale: f32,
    pub cursor_px: [f32; 2],
    pub animating: bool,
    pub tracks: Vec<crate::glass_ui::primitive::GlassControlGpu>,
    pub controls: Vec<crate::glass_ui::primitive::GlassControlGpu>,
    pub fg_quads: Vec<crate::glass_ui::primitive::GlassLabelQuad>,
}

#[derive(Clone)]
pub struct SettingsOverlayBitmap {
    pub rev: u64,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PopupKind {
    Menu,
    Preview,
    Tooltip,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverlayBand {
    pub y0: u32,
    pub y1: u32,
    pub pixels: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OverlayUpload {
    Full {
        revision: u64,
        width: u32,
        height: u32,
        pixels: Vec<u32>,
    },
    Bands {
        revision: u64,
        width: u32,
        height: u32,
        bands: Vec<OverlayBand>,
    },
}

impl OverlayUpload {
    pub fn revision(&self) -> u64 {
        match self {
            Self::Full { revision, .. } | Self::Bands { revision, .. } => *revision,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum OverlayDirty {
    Full,
    Bands(Vec<(u32, u32)>),
}

struct OverlayState {
    revision: u64,
    width: u32,
    height: u32,
    pixels: Vec<u32>,
    dirty: OverlayDirty,
}

fn merge_dirty_band(ranges: &mut Vec<(u32, u32)>, y0: u32, y1: u32) {
    if y0 >= y1 {
        return;
    }
    ranges.push((y0, y1));
    ranges.sort_unstable_by_key(|&(a, _)| a);
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges.drain(..) {
        if let Some(last) = merged.last_mut() {
            if a <= last.1 {
                last.1 = last.1.max(b);
                continue;
            }
        }
        merged.push((a, b));
    }
    *ranges = merged;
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
    overlay: Option<OverlayState>,
    hover_glow: Option<HoverGlowTarget>,
}

const fn empty_bridge() -> Bridge {
    Bridge {
        generation: 0,
        show: None,
        closing: false,
        opacity: 0.0,
        overlay_revision: 0,
        overlay: None,
        hover_glow: None,
    }
}

static PRIMARY_BRIDGE: Mutex<Bridge> = Mutex::new(empty_bridge());
static SECONDARY_BRIDGE: Mutex<Bridge> = Mutex::new(empty_bridge());

fn lock_slot(slot: PlateSlot) -> std::sync::MutexGuard<'static, Bridge> {
    let target = match slot {
        PlateSlot::Primary => &PRIMARY_BRIDGE,
        PlateSlot::Secondary => &SECONDARY_BRIDGE,
    };
    target.lock().unwrap_or_else(|err| err.into_inner())
}

fn lock() -> std::sync::MutexGuard<'static, Bridge> {
    lock_slot(PlateSlot::Primary)
}

#[allow(dead_code)]
pub fn publish_open(request: PlateRequest) -> u64 {
    let mut bridge = lock();
    let switched_popup = bridge
        .show
        .is_some_and(|prev| prev.content_hwnd != request.content_hwnd || prev.kind != request.kind);
    bridge.generation = bridge.generation.wrapping_add(1).max(1);
    let generation = bridge.generation;
    bridge.show = Some(request);
    bridge.closing = false;
    if switched_popup {
        bridge.opacity = 0.0;
    }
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
    publish_open_with_overlay_for(PlateSlot::Primary, request, width, height, pixels)
}

pub fn publish_open_with_overlay_for(
    slot: PlateSlot,
    request: PlateRequest,
    width: i32,
    height: i32,
    pixels: Vec<u32>,
) -> u64 {
    let mut bridge = lock_slot(slot);
    let switched_popup = bridge
        .show
        .is_some_and(|prev| prev.content_hwnd != request.content_hwnd || prev.kind != request.kind);
    bridge.generation = bridge.generation.wrapping_add(1).max(1);
    let generation = bridge.generation;
    bridge.show = Some(request);
    bridge.closing = false;
    if switched_popup {
        bridge.opacity = 0.0;
    }
    bridge.hover_glow = None;
    if width > 0 && height > 0 {
        bridge.overlay_revision = bridge.overlay_revision.wrapping_add(1);
        let revision = bridge.overlay_revision;
        bridge.overlay = Some(OverlayState {
            revision,
            width: width as u32,
            height: height as u32,
            pixels,
            dirty: OverlayDirty::Full,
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

/// Publishes a full overlay bitmap only if `generation` is still the active menu.
#[allow(dead_code)]
pub fn publish_overlay_for(generation: u64, width: i32, height: i32, pixels: Vec<u32>) {
    publish_overlay_in(PlateSlot::Primary, generation, width, height, pixels);
}

pub fn publish_overlay_in(
    slot: PlateSlot,
    generation: u64,
    width: i32,
    height: i32,
    pixels: Vec<u32>,
) {
    if generation == 0 || width <= 0 || height <= 0 {
        return;
    }
    let mut bridge = lock_slot(slot);
    if bridge.generation != generation || bridge.closing {
        return;
    }
    bridge.overlay_revision = bridge.overlay_revision.wrapping_add(1);
    let revision = bridge.overlay_revision;
    bridge.overlay = Some(OverlayState {
        revision,
        width: width as u32,
        height: height as u32,
        pixels,
        dirty: OverlayDirty::Full,
    });
    drop(bridge);
    signal_menu();
}

/// Patches one or more full-width horizontal bands (`[y0..y1]`) into the active overlay in place,
/// avoiding full-bitmap clones and allowing `GlassPlate` to sub-upload only the dirty bands.
pub fn publish_overlay_bands_in(
    slot: PlateSlot,
    generation: u64,
    width: i32,
    height: i32,
    bands: &[(u32, u32, &[u32])],
) -> bool {
    if generation == 0 || width <= 0 || height <= 0 || bands.is_empty() {
        return false;
    }
    let w = width as u32;
    let h = height as u32;
    let mut bridge = lock_slot(slot);
    if bridge.generation != generation || bridge.closing {
        return false;
    }
    let next_rev = bridge.overlay_revision.wrapping_add(1);
    let Some(overlay) = bridge.overlay.as_mut() else {
        return false;
    };
    if overlay.width != w || overlay.height != h {
        return false;
    }
    let expected_full = (w as usize).saturating_mul(h as usize);
    if overlay.pixels.len() < expected_full {
        return false;
    }
    let mut patched_any = false;
    for &(raw_y0, raw_y1, src) in bands {
        let y0 = raw_y0.min(h);
        let y1 = raw_y1.min(h);
        if y0 >= y1 {
            continue;
        }
        let start = (y0 as usize).saturating_mul(w as usize);
        let end = (y1 as usize).saturating_mul(w as usize);
        let need = end - start;
        if src.len() < need {
            continue;
        }
        overlay.pixels[start..end].copy_from_slice(&src[..need]);
        if let OverlayDirty::Bands(ref mut ranges) = overlay.dirty {
            merge_dirty_band(ranges, y0, y1);
        }
        patched_any = true;
    }
    if !patched_any {
        return false;
    }
    overlay.revision = next_rev;
    bridge.overlay_revision = next_rev;
    drop(bridge);
    signal_menu();
    true
}

/// Takes pending overlay pixel updates for GPU upload.
///
/// Returns `OverlayUpload::Full` when the texture must be initialized/resized or the full
/// bitmap was replaced, and `OverlayUpload::Bands` when only incremental horizontal bands
/// changed since the previous upload.
#[allow(dead_code)]
pub fn take_overlay_upload(force_full: bool, current_tex_size: (u32, u32)) -> Option<OverlayUpload> {
    take_overlay_upload_for(PlateSlot::Primary, force_full, current_tex_size)
}

pub fn take_overlay_upload_for(
    slot: PlateSlot,
    force_full: bool,
    current_tex_size: (u32, u32),
) -> Option<OverlayUpload> {
    let mut bridge = lock_slot(slot);
    let overlay = bridge.overlay.as_mut()?;
    let need_full = force_full
        || current_tex_size != (overlay.width, overlay.height)
        || matches!(overlay.dirty, OverlayDirty::Full);
    if need_full {
        overlay.dirty = OverlayDirty::Bands(Vec::new());
        return Some(OverlayUpload::Full {
            revision: overlay.revision,
            width: overlay.width,
            height: overlay.height,
            pixels: overlay.pixels.clone(),
        });
    }
    let ranges = match &mut overlay.dirty {
        OverlayDirty::Bands(r) => std::mem::take(r),
        OverlayDirty::Full => Vec::new(),
    };
    let w = overlay.width as usize;
    let mut bands = Vec::with_capacity(ranges.len());
    for (y0, y1) in ranges {
        let y0 = y0.min(overlay.height);
        let y1 = y1.min(overlay.height);
        if y0 >= y1 {
            continue;
        }
        let start = (y0 as usize).saturating_mul(w);
        let end = (y1 as usize).saturating_mul(w);
        if end <= overlay.pixels.len() {
            bands.push(OverlayBand {
                y0,
                y1,
                pixels: overlay.pixels[start..end].to_vec(),
            });
        }
    }
    Some(OverlayUpload::Bands {
        revision: overlay.revision,
        width: overlay.width,
        height: overlay.height,
        bands,
    })
}

pub fn publish_close() {
    lock().closing = true;
    signal_menu();
}

pub fn publish_close_if_gen(generation: u64) {
    publish_close_if_gen_in(PlateSlot::Primary, generation);
}

pub fn publish_close_if_gen_in(slot: PlateSlot, generation: u64) {
    if generation == 0 {
        return;
    }
    let mut bridge = lock_slot(slot);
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

pub fn signal_menu() {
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

pub fn opacity() -> f32 {
    lock().opacity
}

pub fn set_opacity_for(slot: PlateSlot, generation: u64, opacity: f32) {
    let mut bridge = lock_slot(slot);
    if generation != 0 && bridge.generation != generation {
        return;
    }
    bridge.opacity = opacity.clamp(0.0, 1.0);
}

pub struct PlateSnapshot {
    pub generation: u64,
    pub show: Option<PlateRequest>,
    pub closing: bool,
    pub overlay_revision: u64,
    pub hover_glow: Option<HoverGlowTarget>,
}

#[allow(dead_code)]
pub fn snapshot() -> PlateSnapshot {
    snapshot_for(PlateSlot::Primary)
}

pub fn snapshot_for(slot: PlateSlot) -> PlateSnapshot {
    let bridge = lock_slot(slot);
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
        match take_overlay_upload(true, (0, 0)).unwrap() {
            OverlayUpload::Full { pixels, .. } => assert_eq!(pixels, vec![5, 6, 7, 8]),
            other => panic!("expected full upload, got {other:?}"),
        }

        // Active g2 overlay updates cleanly.
        publish_overlay_for(g2, 2, 2, vec![10, 11, 12, 13]);
        assert_ne!(snapshot().overlay_revision, rev_after_g2);
        match take_overlay_upload(true, (0, 0)).unwrap() {
            OverlayUpload::Full { pixels, .. } => assert_eq!(pixels, vec![10, 11, 12, 13]),
            other => panic!("expected full upload, got {other:?}"),
        }
    }

    #[test]
    fn partial_overlay_bands_accumulate_and_force_full_returns_complete_frame() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        // 2x4 overlay initialized to zeros.
        let g = publish_open_with_overlay(dummy_request(), 2, 4, vec![0; 8]);
        // Consume initial full upload.
        assert!(matches!(
            take_overlay_upload(false, (2, 4)),
            Some(OverlayUpload::Full { .. })
        ));

        // Patch row 0 and row 2 separately before GPU reads -> both bands accumulate.
        assert!(publish_overlay_bands_in(
            PlateSlot::Primary,
            g,
            2,
            4,
            &[(0, 1, &[11, 12])]
        ));
        assert!(publish_overlay_bands_in(
            PlateSlot::Primary,
            g,
            2,
            4,
            &[(2, 3, &[21, 22])]
        ));

        match take_overlay_upload(false, (2, 4)).unwrap() {
            OverlayUpload::Bands { bands, .. } => {
                assert_eq!(
                    bands,
                    vec![
                        OverlayBand {
                            y0: 0,
                            y1: 1,
                            pixels: vec![11, 12]
                        },
                        OverlayBand {
                            y0: 2,
                            y1: 3,
                            pixels: vec![21, 22]
                        },
                    ]
                );
            }
            other => panic!("expected incremental band upload, got {other:?}"),
        }

        // Force full (e.g. texture recreated) still sees the coherent patched frame.
        match take_overlay_upload(true, (0, 0)).unwrap() {
            OverlayUpload::Full { pixels, .. } => {
                assert_eq!(pixels, vec![11, 12, 0, 0, 21, 22, 0, 0]);
            }
            other => panic!("expected full upload on force_full, got {other:?}"),
        }
    }

    #[test]
    fn primary_and_secondary_slots_are_independent() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let g_primary =
            publish_open_with_overlay_for(PlateSlot::Primary, dummy_request(), 1, 1, vec![1]);
        let g_secondary =
            publish_open_with_overlay_for(PlateSlot::Secondary, dummy_request(), 1, 1, vec![2]);

        assert!(!snapshot_for(PlateSlot::Primary).closing);
        assert!(!snapshot_for(PlateSlot::Secondary).closing);

        publish_close_if_gen_in(PlateSlot::Secondary, g_secondary);
        assert!(snapshot_for(PlateSlot::Secondary).closing);
        assert!(!snapshot_for(PlateSlot::Primary).closing);

        publish_close_if_gen_in(PlateSlot::Primary, g_primary);
        assert!(snapshot_for(PlateSlot::Primary).closing);
    }

    #[test]
    fn popup_handoff_resets_opacity_and_rejects_stale_generation_writes() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let mut tip = dummy_request();
        tip.kind = PopupKind::Tooltip;
        tip.content_hwnd = 0;
        let g_tip = publish_open_with_overlay(tip, 1, 1, vec![1]);
        set_opacity_for(PlateSlot::Primary, g_tip, 1.0);
        assert!((opacity() - 1.0).abs() < 1e-6);

        // Switching from Tooltip -> Preview resets opacity immediately so DWM thumbnails
        // never flash at 100% before GlassPlate starts the preview fade-in.
        let mut prev_a = dummy_request();
        prev_a.kind = PopupKind::Preview;
        prev_a.content_hwnd = 0x1234;
        let g_prev_a = publish_open_with_overlay(prev_a, 1, 1, vec![2]);
        assert!((opacity() - 0.0).abs() < 1e-6);

        // A late concurrent render frame from the old tooltip generation must be ignored.
        set_opacity_for(PlateSlot::Primary, g_tip, 1.0);
        assert!((opacity() - 0.0).abs() < 1e-6);

        // Active preview generation updates opacity normally, and Preview -> Preview keeps it.
        set_opacity_for(PlateSlot::Primary, g_prev_a, 1.0);
        assert!((opacity() - 1.0).abs() < 1e-6);
        let g_prev_b = publish_open_with_overlay(prev_a, 1, 1, vec![3]);
        assert!((opacity() - 1.0).abs() < 1e-6);
        publish_close_if_gen(g_prev_b);
    }
}

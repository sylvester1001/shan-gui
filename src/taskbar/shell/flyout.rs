//! Shell flyout (Start menu / Quick Settings / Notification Center) discovery, alignment & restore.
//!
//! On Windows 11, `EnumWindows` omits immersive `Windows.UI.Core.CoreWindow` hosts such as
//! `StartMenuExperienceHost.exe`, `ShellExperienceHost.exe`, and `ControlCenter.exe`. Walking
//! with `FindWindowExW` lets us inspect their visibility/cloaked state and align their bottom
//! edge with our bar (`max_bottom`), saving original rects to restore cleanly on exit.

use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicI32, AtomicIsize, AtomicU8, AtomicU64, Ordering},
};

use windows::{
    Win32::{
        Foundation::{HWND, RECT},
        System::SystemInformation::GetTickCount64,
        UI::WindowsAndMessaging::{
            FindWindowExW, FindWindowW, GetForegroundWindow, GetWindowRect,
            GetWindowThreadProcessId, IsWindow, IsWindowVisible, SWP_NOACTIVATE, SWP_NOSIZE,
            SWP_NOZORDER, SetWindowPos,
        },
    },
    core::w,
};

use crate::win32::{
    dwm::is_cloaked,
    window::{process_exe_name, window_text_and_class},
};

pub const FLYOUT_NONE: u8 = 0;
pub const FLYOUT_START_MENU: u8 = 1;
pub const FLYOUT_SEARCH: u8 = 2;
pub const FLYOUT_SHELL_PANEL: u8 = 3;

static DISMISSED_FLYOUT_KIND: AtomicU8 = AtomicU8::new(FLYOUT_NONE);
static DISMISSED_FLYOUT_TICK: AtomicU64 = AtomicU64::new(0);

pub fn foreground_shell_flyout_hwnd() -> Option<(u8, HWND)> {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return None;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        let exe = process_exe_name(pid)?;
        let kind = match exe.as_str() {
            "startmenuexperiencehost.exe" => FLYOUT_START_MENU,
            "searchhost.exe" | "searchapp.exe" => FLYOUT_SEARCH,
            "shellexperiencehost.exe" | "controlcenter.exe" | "shellhost.exe" => FLYOUT_SHELL_PANEL,
            _ => return None,
        };
        Some((kind, fg))
    }
}

pub fn current_foreground_flyout() -> u8 {
    // Check Start menu first via FindWindowExW: on Windows 11 24H2+, Start can keep
    // SearchHost.exe as GetForegroundWindow() while StartMenuExperienceHost is open.
    if start_menu_shown() {
        return FLYOUT_START_MENU;
    }
    foreground_shell_flyout_hwnd()
        .map(|(k, _)| k)
        .unwrap_or(FLYOUT_NONE)
}

pub(crate) fn capture_shell_flyout_before_dismiss() {
    let kind = current_foreground_flyout();
    if kind != FLYOUT_NONE {
        DISMISSED_FLYOUT_KIND.store(kind, Ordering::Release);
        DISMISSED_FLYOUT_TICK.store(unsafe { GetTickCount64() }, Ordering::Release);
    }
}

/// Returns which shell flyout (if any) was in the foreground when the mouse was pressed on
/// the bar within the last `within_ms`, and clears the record.
pub fn take_flyout_at_press(within_ms: u64) -> u8 {
    let kind = DISMISSED_FLYOUT_KIND.swap(FLYOUT_NONE, Ordering::AcqRel);
    let elapsed =
        unsafe { GetTickCount64() }.saturating_sub(DISMISSED_FLYOUT_TICK.load(Ordering::Acquire));
    if elapsed <= within_ms {
        kind
    } else {
        FLYOUT_NONE
    }
}

static CACHED_START_HWND: AtomicIsize = AtomicIsize::new(0);
static CACHED_QUICK_SETTINGS_HWND: AtomicIsize = AtomicIsize::new(0);
static CACHED_TRAY_OVERFLOW_HWND: AtomicIsize = AtomicIsize::new(0);
static LAST_START_SCAN_TICK: AtomicU64 = AtomicU64::new(0);
/// Desired physical right edge for right-anchored shell flyouts (Quick Settings) when in
/// compact Dock mode (`i32::MIN` = full-width bar; restore native monitor right edge).
static DOCK_RIGHT_EDGE_PHYS: AtomicI32 = AtomicI32::new(i32::MIN);
/// Desired physical center X for the native tray overflow popup (`TopLevelWindowForOverflowXamlIsland`),
/// matching our bar's `^` chevron button (`i32::MIN` = restore native X).
static TRAY_OVERFLOW_ANCHOR_X_PHYS: AtomicI32 = AtomicI32::new(i32::MIN);

/// Updates the resting physical right edge of the bar pill for Quick Settings alignment.
/// Pass `Some(right_phys)` in Dock mode and `None` in full-width Standard mode.
pub fn set_dock_right_edge_phys(right_edge: Option<i32>) {
    DOCK_RIGHT_EDGE_PHYS.store(right_edge.unwrap_or(i32::MIN), Ordering::Release);
}

/// Updates the resting physical center X of our `^` tray overflow chevron button so
/// `TopLevelWindowForOverflowXamlIsland` stays pre-aligned even before the first click.
pub fn set_tray_overflow_anchor_x_phys(anchor_x: Option<i32>) {
    TRAY_OVERFLOW_ANCHOR_X_PHYS.store(anchor_x.unwrap_or(i32::MIN), Ordering::Release);
}

/// Caches `TopLevelWindowForOverflowXamlIsland` so the 12ms background guard thread keeps
/// it aligned across cold-start XAML creation and layout/resize passes.
pub fn cache_tray_overflow_hwnd(hwnd: HWND) {
    if !hwnd.is_invalid() {
        CACHED_TRAY_OVERFLOW_HWND.store(hwnd.0 as isize, Ordering::Release);
    }
}

fn dock_right_edge_phys() -> Option<i32> {
    let v = DOCK_RIGHT_EDGE_PHYS.load(Ordering::Acquire);
    (v != i32::MIN).then_some(v)
}

fn tray_overflow_anchor_x_phys() -> Option<i32> {
    let v = TRAY_OVERFLOW_ANCHOR_X_PHYS.load(Ordering::Acquire);
    (v != i32::MIN).then_some(v)
}

fn saved_orig_left(hwnd_raw: isize) -> Option<i32> {
    saved_rects()
        .lock()
        .ok()
        .and_then(|guard| guard.iter().find(|i| i.hwnd_raw == hwnd_raw).map(|i| i.orig.left))
}

#[derive(Clone, Copy, Debug)]
struct SavedFlyoutRect {
    hwnd_raw: isize,
    orig: RECT,
}

fn saved_rects() -> &'static Mutex<Vec<SavedFlyoutRect>> {
    static SAVED: OnceLock<Mutex<Vec<SavedFlyoutRect>>> = OnceLock::new();
    SAVED.get_or_init(|| Mutex::new(Vec::new()))
}

fn save_orig_rect_once(hwnd_raw: isize, orig: RECT) {
    if let Ok(mut guard) = saved_rects().lock() {
        if !guard.iter().any(|item| item.hwnd_raw == hwnd_raw) {
            guard.push(SavedFlyoutRect { hwnd_raw, orig });
        }
    }
}

/// Drops cached flyout HWNDs and stale saved-rect entries after Explorer restarts so
/// newly spawned Start/Quick Settings hosts are rediscovered cleanly.
pub(crate) fn clear_cached_flyouts() {
    CACHED_START_HWND.store(0, Ordering::Release);
    CACHED_QUICK_SETTINGS_HWND.store(0, Ordering::Release);
    CACHED_TRAY_OVERFLOW_HWND.store(0, Ordering::Release);
    if let Ok(mut guard) = saved_rects().lock() {
        guard.retain(|item| unsafe { IsWindow(Some(HWND(item.hwnd_raw as *mut _))).as_bool() });
    }
}

fn find_shell_flyout_windows() -> Vec<(HWND, String, String, String, RECT, bool)> {
    let mut out = Vec::new();
    let mut cur = HWND::default();
    for _ in 0..4096 {
        let next = unsafe { FindWindowExW(None, Some(cur), None, None) }.unwrap_or_default();
        if next.is_invalid() {
            break;
        }
        cur = next;

        unsafe {
            let mut rc = RECT::default();
            if GetWindowRect(next, &mut rc).is_err()
                || (rc.right - rc.left) <= 200
                || (rc.bottom - rc.top) <= 200
            {
                continue;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(next, Some(&mut pid));
            let Some(exe) = process_exe_name(pid) else {
                continue;
            };
            if !matches!(
                exe.as_str(),
                "startmenuexperiencehost.exe"
                    | "shellexperiencehost.exe"
                    | "controlcenter.exe"
                    | "shellhost.exe"
            ) {
                continue;
            }
            let (class_name, title) = window_text_and_class(next);
            let shown = IsWindowVisible(next).as_bool() && !is_cloaked(next);
            out.push((next, exe, class_name, title, rc, shown));
        }
    }
    out
}

fn cached_start_menu_hwnd() -> Option<HWND> {
    let raw = CACHED_START_HWND.load(Ordering::Acquire);
    if raw != 0 {
        let hwnd = HWND(raw as *mut _);
        if unsafe { IsWindow(Some(hwnd)).as_bool() } {
            return Some(hwnd);
        }
        CACHED_START_HWND.store(0, Ordering::Release);
    }
    let now = unsafe { GetTickCount64() };
    let prev = LAST_START_SCAN_TICK.load(Ordering::Acquire);
    if prev != 0 && now.saturating_sub(prev) < 2_000 {
        return None;
    }
    LAST_START_SCAN_TICK.store(now, Ordering::Release);
    for (hwnd, exe, class_name, _, _, _) in find_shell_flyout_windows() {
        if exe == "startmenuexperiencehost.exe" && class_name == "Windows.UI.Core.CoreWindow" {
            CACHED_START_HWND.store(hwnd.0 as isize, Ordering::Release);
            return Some(hwnd);
        }
    }
    None
}

/// Fast O(1) check after initial discovery: returns `true` when Start's CoreWindow is
/// currently shown (visible and uncloaked).
pub fn start_menu_shown() -> bool {
    let Some(hwnd) = cached_start_menu_hwnd() else {
        return false;
    };
    unsafe { IsWindowVisible(hwnd).as_bool() && !is_cloaked(hwnd) }
}

/// Fast O(1) check: returns `true` when Quick Settings (`shellhost.exe` CoreWindow) is shown.
pub fn quick_settings_shown() -> bool {
    let raw = CACHED_QUICK_SETTINGS_HWND.load(Ordering::Acquire);
    if raw == 0 {
        return false;
    }
    let hwnd = HWND(raw as *mut _);
    unsafe {
        IsWindow(Some(hwnd)).as_bool() && IsWindowVisible(hwnd).as_bool() && !is_cloaked(hwnd)
    }
}

/// Fast O(1) alignment check for cached Start Menu and Quick Settings HWNDs.
/// Called frequently on the background guard thread so keyboard `Win` / `Win+A` openings
/// also start cleanly at `bar_top` (and Quick Settings aligns above the Dock right edge).
pub fn fast_lift_cached_flyouts(max_bottom: i32) {
    if crate::taskbar::fullscreen::is_fullscreen_hidden() {
        return;
    }
    let dock_right = dock_right_edge_phys();
    for (cache, exe, align_right) in [
        (&CACHED_START_HWND, "startmenuexperiencehost.exe", false),
        (&CACHED_QUICK_SETTINGS_HWND, "shellhost.exe", true),
    ] {
        let raw = cache.load(Ordering::Acquire);
        if raw == 0 {
            continue;
        }
        let hwnd = HWND(raw as *mut _);
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                cache.store(0, Ordering::Release);
                continue;
            }
            let mut rc = RECT::default();
            if GetWindowRect(hwnd, &mut rc).is_ok() {
                let desired_right = if align_right { dock_right } else { None };
                adjust_flyout_rect(hwnd, exe, "", rc, max_bottom, desired_right, align_right);
            }
        }
    }
    let overflow_raw = CACHED_TRAY_OVERFLOW_HWND.load(Ordering::Acquire);
    if overflow_raw != 0 {
        let hwnd = HWND(overflow_raw as *mut _);
        if unsafe { IsWindow(Some(hwnd)).as_bool() } {
            align_hwnd_above_anchor(
                hwnd,
                "TopLevelWindowForOverflowXamlIsland",
                tray_overflow_anchor_x_phys(),
                max_bottom,
                true,
            );
        } else {
            CACHED_TRAY_OVERFLOW_HWND.store(0, Ordering::Release);
        }
    }
}

/// Aligns an external popup HWND (such as `TopLevelWindowForOverflowXamlIsland`) above
/// `max_bottom` and optionally horizontally centered over `anchor_center_x`, recording its
/// original rect for clean restoration on exit. Returns `false` if the window is not yet
/// measured (`<= 20px` wide or tall) so cold-start callers keep waiting for XAML layout.
pub fn align_hwnd_above_anchor(
    hwnd: HWND,
    label: &str,
    anchor_center_x: Option<i32>,
    max_bottom: i32,
    restore_x_when_none: bool,
) -> bool {
    let mut rc = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rc) }.is_err() {
        return false;
    }
    let w = rc.right - rc.left;
    let h = rc.bottom - rc.top;
    if w <= 20 || h <= 20 {
        return false;
    }
    let target_left = if let Some(cx) = anchor_center_x {
        let mut left = cx - w / 2;
        if let Some(wa) = crate::win32::window::work_area_at(cx, max_bottom) {
            let margin = 8;
            let lo = wa.left + margin;
            let hi = (wa.right - margin - w).max(lo);
            left = left.clamp(lo, hi);
        }
        left
    } else if restore_x_when_none {
        saved_orig_left(hwnd.0 as isize).unwrap_or(rc.left)
    } else {
        rc.left
    };
    let target_top = if rc.bottom > max_bottom {
        rc.top - (rc.bottom - max_bottom)
    } else {
        rc.top
    };
    if (rc.left - target_left).abs() <= 1 && (rc.top - target_top).abs() <= 1 {
        return true;
    }
    save_orig_rect_once(hwnd.0 as isize, rc);
    let res = unsafe {
        SetWindowPos(
            hwnd,
            None,
            target_left,
            target_top,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
    log::info!(
        "Aligned flyout exe={label} ({},{},{},{}) -> ({},{}) res={:?}",
        rc.left,
        rc.top,
        rc.right,
        rc.bottom,
        target_left,
        target_top,
        res
    );
    true
}

fn adjust_flyout_rect(
    hwnd: HWND,
    exe: &str,
    title: &str,
    rc: RECT,
    max_bottom: i32,
    desired_right_x: Option<i32>,
    restore_x_when_none: bool,
) {
    let w = (rc.right - rc.left).max(1);
    let target_left = if let Some(right_x) = desired_right_x {
        let mut left = right_x - w;
        if let Some(wa) = crate::win32::window::work_area_at(right_x, max_bottom) {
            let margin = 8;
            let lo = wa.left + margin;
            let hi = (wa.right - margin - w).max(lo);
            left = left.clamp(lo, hi);
        }
        left
    } else if restore_x_when_none {
        saved_orig_left(hwnd.0 as isize).unwrap_or(rc.left)
    } else {
        rc.left
    };
    let target_top = if rc.bottom > max_bottom {
        rc.top - (rc.bottom - max_bottom)
    } else {
        rc.top
    };
    if (rc.left - target_left).abs() <= 2 && rc.top == target_top {
        return;
    }
    save_orig_rect_once(hwnd.0 as isize, rc);

    let res = unsafe {
        SetWindowPos(
            hwnd,
            None,
            target_left,
            target_top,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };

    let mut after = RECT::default();
    let _ = unsafe { GetWindowRect(hwnd, &mut after) };
    log::info!(
        "Aligned flyout exe={exe} title=\"{title}\" ({},{},{},{}) -> ({},{},{},{}) res={:?}",
        rc.left,
        rc.top,
        rc.right,
        rc.bottom,
        after.left,
        after.top,
        after.right,
        after.bottom,
        res
    );
}

/// Discovers and pre-aligns Start Menu and Quick Settings flyouts (even while cloaked)
/// so both button clicks and physical `Win` / `Win+A` hotkeys emerge cleanly from `bar_top`.
/// Notification Center (`Win+N`) is deferred to a dedicated step (full-height sidebar).
pub fn lift_start_menu_if_needed(max_bottom: i32) {
    if crate::taskbar::fullscreen::is_fullscreen_hidden() {
        return;
    }
    let dock_right = dock_right_edge_phys();
    for (hwnd, exe, class_name, title, rc, shown) in find_shell_flyout_windows() {
        if exe == "startmenuexperiencehost.exe" && class_name == "Windows.UI.Core.CoreWindow" {
            CACHED_START_HWND.store(hwnd.0 as isize, Ordering::Release);
            adjust_flyout_rect(hwnd, &exe, &title, rc, max_bottom, None, false);
        } else if exe == "shellhost.exe"
            && matches!(
                class_name.as_str(),
                "ControlCenterWindow" | "Windows.UI.Core.CoreWindow"
            )
        {
            CACHED_QUICK_SETTINGS_HWND.store(hwnd.0 as isize, Ordering::Release);
            adjust_flyout_rect(hwnd, &exe, &title, rc, max_bottom, dock_right, true);
        } else if shown && exe == "controlcenter.exe" {
            adjust_flyout_rect(hwnd, &exe, &title, rc, max_bottom, dock_right, true);
        }
    }
    if let Ok(overflow_hwnd) =
        unsafe { FindWindowW(w!("TopLevelWindowForOverflowXamlIsland"), None) }
    {
        if !overflow_hwnd.is_invalid() {
            CACHED_TRAY_OVERFLOW_HWND.store(overflow_hwnd.0 as isize, Ordering::Release);
            align_hwnd_above_anchor(
                overflow_hwnd,
                "TopLevelWindowForOverflowXamlIsland",
                tray_overflow_anchor_x_phys(),
                max_bottom,
                true,
            );
        }
    }
}

/// Logs any shown flyout windows (used briefly right after Win+A / Win+N) and aligns them.
/// Returns `true` if at least one known shell flyout window was currently shown.
pub fn align_and_log_active_panel(tag: &str, max_bottom: i32, log_details: bool) -> bool {
    let mut matched = false;
    let dock_right = dock_right_edge_phys();
    for (hwnd, exe, class_name, title, rc, shown) in find_shell_flyout_windows() {
        if shown {
            matched = true;
            let is_quick_settings = (exe == "shellhost.exe"
                && matches!(
                    class_name.as_str(),
                    "ControlCenterWindow" | "Windows.UI.Core.CoreWindow"
                ))
                || exe == "controlcenter.exe";
            if is_quick_settings && exe == "shellhost.exe" {
                CACHED_QUICK_SETTINGS_HWND.store(hwnd.0 as isize, Ordering::Release);
            }
            if log_details {
                log::info!(
                    "[{tag}] shown flyout hwnd=0x{:X} exe={exe} class=\"{class_name}\" title=\"{title}\" rect=({},{},{},{})",
                    hwnd.0 as isize,
                    rc.left,
                    rc.top,
                    rc.right,
                    rc.bottom
                );
            }
            // Leave full-height Notification Center (Win+N) untouched for the next step.
            if tag == "notif-center" || (exe == "shellexperiencehost.exe" && rc.top == 0) {
                continue;
            }
            let desired_right = if is_quick_settings { dock_right } else { None };
            adjust_flyout_rect(
                hwnd,
                &exe,
                &title,
                rc,
                max_bottom,
                desired_right,
                is_quick_settings,
            );
        }
    }
    // If Win+A is hosted by another process/window (not in the list above), dump nearby shown
    // bottom windows so we immediately see its exact exe/class/rect.
    if !matched && log_details && tag != "notif-center" {
        let own_pid = std::process::id();
        let mut cur = HWND::default();
        for _ in 0..4096 {
            let next = unsafe { FindWindowExW(None, Some(cur), None, None) }.unwrap_or_default();
            if next.is_invalid() {
                break;
            }
            cur = next;
            unsafe {
                if !IsWindowVisible(next).as_bool() || is_cloaked(next) {
                    continue;
                }
                let mut rc = RECT::default();
                if GetWindowRect(next, &mut rc).is_err() {
                    continue;
                }
                let w = rc.right - rc.left;
                let h = rc.bottom - rc.top;
                if w <= 200 || h <= 200 || h >= 2100 || rc.bottom < max_bottom - 50 {
                    continue;
                }
                let mut pid = 0u32;
                GetWindowThreadProcessId(next, Some(&mut pid));
                if pid == own_pid {
                    continue;
                }
                let exe = process_exe_name(pid).unwrap_or_default();
                let (cls, title) = window_text_and_class(next);
                if cls == "Shell_TrayWnd" || cls == "Progman" {
                    continue;
                }
                log::info!(
                    "[{tag}] candidate hwnd=0x{:X} exe={exe} class=\"{cls}\" title=\"{title}\" rect=({},{},{},{})",
                    next.0 as isize,
                    rc.left,
                    rc.top,
                    rc.right,
                    rc.bottom
                );
            }
        }
    }
    matched
}

/// Restores all adjusted shell flyouts (Start, Quick Settings, Notification Center) on exit.
pub fn restore_start_menu_position() {
    let entries: Vec<SavedFlyoutRect> = match saved_rects().lock() {
        Ok(mut guard) => std::mem::take(&mut *guard),
        Err(_) => return,
    };
    for entry in entries {
        let hwnd = HWND(entry.hwnd_raw as *mut _);
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                continue;
            }
            let _ = SetWindowPos(
                hwnd,
                None,
                entry.orig.left,
                entry.orig.top,
                entry.orig.right - entry.orig.left,
                entry.orig.bottom - entry.orig.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

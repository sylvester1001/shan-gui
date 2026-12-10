//! Shell flyout (Start menu / Quick Settings / Notification Center) discovery, alignment & restore.
//!
//! On Windows 11, `EnumWindows` omits immersive `Windows.UI.Core.CoreWindow` hosts such as
//! `StartMenuExperienceHost.exe`, `ShellExperienceHost.exe`, and `ControlCenter.exe`. Walking
//! with `FindWindowExW` lets us inspect their visibility/cloaked state and align their bottom
//! edge with our bar (`max_bottom`), saving original rects to restore cleanly on exit.

use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicIsize, AtomicU8, AtomicU64, Ordering},
};

use windows::{
    Win32::{
        Foundation::{CloseHandle, HWND, RECT},
        Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        System::{
            SystemInformation::GetTickCount64,
            Threading::{
                OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
        },
        UI::WindowsAndMessaging::{
            FindWindowExW, GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowTextW,
            GetWindowThreadProcessId, IsWindow, IsWindowVisible, SWP_NOACTIVATE, SWP_NOSIZE,
            SWP_NOZORDER, SetWindowPos,
        },
    },
    core::PWSTR,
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

pub fn process_exe_name(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 260];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        Some(
            path.rsplit(['\\', '/'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase(),
        )
    }
}

pub(crate) fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
    }
}

pub(crate) fn window_text_and_class(hwnd: HWND) -> (String, String) {
    unsafe {
        let mut class_buf = [0u16; 96];
        let clen = GetClassNameW(hwnd, &mut class_buf).max(0) as usize;
        let mut title_buf = [0u16; 96];
        let tlen = GetWindowTextW(hwnd, &mut title_buf).max(0) as usize;
        (
            String::from_utf16_lossy(&class_buf[..clen]),
            String::from_utf16_lossy(&title_buf[..tlen]),
        )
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
/// also start cleanly at `bar_top` without scanning all desktop windows every tick.
pub fn fast_lift_cached_flyouts(max_bottom: i32) {
    if crate::taskbar::fullscreen::is_fullscreen_hidden() {
        return;
    }
    for (cache, exe) in [
        (&CACHED_START_HWND, "startmenuexperiencehost.exe"),
        (&CACHED_QUICK_SETTINGS_HWND, "shellhost.exe"),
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
            if GetWindowRect(hwnd, &mut rc).is_ok() && rc.bottom > max_bottom {
                adjust_flyout_rect(hwnd, exe, "", rc, max_bottom);
            }
        }
    }
}

/// Aligns an external popup HWND (such as `TopLevelWindowForOverflowXamlIsland`) above
/// `max_bottom` and records its original rect for clean restoration on exit.
pub fn lift_hwnd_above_bar(hwnd: HWND, label: &str, max_bottom: i32) {
    let mut rc = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rc) }.is_ok() && rc.bottom > max_bottom {
        adjust_flyout_rect(hwnd, label, "", rc, max_bottom);
    }
}

fn adjust_flyout_rect(hwnd: HWND, exe: &str, title: &str, rc: RECT, max_bottom: i32) {
    if rc.bottom <= max_bottom {
        return;
    }
    save_orig_rect_once(hwnd.0 as isize, rc);

    let delta = rc.bottom - max_bottom;
    let res = unsafe {
        SetWindowPos(
            hwnd,
            None,
            rc.left,
            rc.top - delta,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };

    let mut after = RECT::default();
    let _ = unsafe { GetWindowRect(hwnd, &mut after) };
    log::info!(
        "Aligned flyout exe={exe} title=\"{title}\" shift (-{delta}px) ({},{},{},{}) -> ({},{},{},{}) res={:?}",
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
    for (hwnd, exe, class_name, title, rc, shown) in find_shell_flyout_windows() {
        if exe == "startmenuexperiencehost.exe" && class_name == "Windows.UI.Core.CoreWindow" {
            CACHED_START_HWND.store(hwnd.0 as isize, Ordering::Release);
            adjust_flyout_rect(hwnd, &exe, &title, rc, max_bottom);
        } else if exe == "shellhost.exe"
            && matches!(
                class_name.as_str(),
                "ControlCenterWindow" | "Windows.UI.Core.CoreWindow"
            )
        {
            CACHED_QUICK_SETTINGS_HWND.store(hwnd.0 as isize, Ordering::Release);
            adjust_flyout_rect(hwnd, &exe, &title, rc, max_bottom);
        } else if shown && exe == "controlcenter.exe" {
            adjust_flyout_rect(hwnd, &exe, &title, rc, max_bottom);
        }
    }
}

/// Logs any shown flyout windows (used briefly right after Win+A / Win+N) and aligns them.
/// Returns `true` if at least one known shell flyout window was currently shown.
pub fn align_and_log_active_panel(tag: &str, max_bottom: i32, log_details: bool) -> bool {
    let mut matched = false;
    for (hwnd, exe, class_name, title, rc, shown) in find_shell_flyout_windows() {
        if shown {
            matched = true;
            if exe == "shellhost.exe"
                && matches!(
                    class_name.as_str(),
                    "ControlCenterWindow" | "Windows.UI.Core.CoreWindow"
                )
            {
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
            adjust_flyout_rect(hwnd, &exe, &title, rc, max_bottom);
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

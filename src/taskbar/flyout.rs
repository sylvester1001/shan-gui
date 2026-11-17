//! Shell flyout (Start menu / Search) discovery, lifting, and restoration.
//!
//! On Windows 11, `EnumWindows` omits immersive `Windows.UI.Core.CoreWindow` hosts such as
//! `StartMenuExperienceHost.exe` and `SearchHost.exe`. Walking the desktop with `FindWindowExW`
//! finds `StartMenuExperienceHost`'s persistent `CoreWindow`, lets us query its cloaked/shown
//! state in O(1) via a cached HWND, and shifts it above our custom bar with `SetWindowPos`.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, Ordering};

use windows::{
    Win32::{
        Foundation::{CloseHandle, HWND, RECT},
        Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        System::Threading::{
            OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
        UI::WindowsAndMessaging::{
            FindWindowExW, GetClassNameW, GetWindowRect, GetWindowThreadProcessId, IsWindow,
            IsWindowVisible, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
        },
    },
    core::PWSTR,
};

static CACHED_START_HWND: AtomicIsize = AtomicIsize::new(0);
static ORIG_START_VALID: AtomicBool = AtomicBool::new(false);
static ORIG_START_LEFT: AtomicI32 = AtomicI32::new(0);
static ORIG_START_TOP: AtomicI32 = AtomicI32::new(0);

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

fn is_cloaked(hwnd: HWND) -> bool {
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

fn find_start_menu_core_hwnd() -> Option<HWND> {
    let mut cur = HWND::default();
    for _ in 0..4096 {
        let next = unsafe { FindWindowExW(None, Some(cur), None, None) }.unwrap_or_default();
        if next.is_invalid() {
            break;
        }
        cur = next;

        unsafe {
            let mut class_buf = [0u16; 64];
            let clen = GetClassNameW(next, &mut class_buf).max(0) as usize;
            if &class_buf[..clen]
                != &*"Windows.UI.Core.CoreWindow"
                    .encode_utf16()
                    .collect::<Vec<u16>>()
            {
                continue;
            }
            let mut rc = RECT::default();
            if GetWindowRect(next, &mut rc).is_err()
                || (rc.right - rc.left) <= 200
                || (rc.bottom - rc.top) <= 200
            {
                continue;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(next, Some(&mut pid));
            if process_exe_name(pid).as_deref() == Some("startmenuexperiencehost.exe") {
                return Some(next);
            }
        }
    }
    None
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
    let found = find_start_menu_core_hwnd()?;
    CACHED_START_HWND.store(found.0 as isize, Ordering::Release);
    Some(found)
}

/// Fast O(1) check after initial discovery: returns `true` when Start's CoreWindow is
/// currently shown (visible and uncloaked).
pub fn start_menu_shown() -> bool {
    let Some(hwnd) = cached_start_menu_hwnd() else {
        return false;
    };
    unsafe { IsWindowVisible(hwnd).as_bool() && !is_cloaked(hwnd) }
}

/// Lifts the Start menu CoreWindow so its bottom sits at `max_bottom` (the top of our bar).
/// Safe to call even while cloaked; saves original coordinates once for restore on exit.
pub fn lift_start_menu_if_needed(max_bottom: i32) {
    let Some(hwnd) = cached_start_menu_hwnd() else {
        return;
    };
    unsafe {
        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc).is_err() || rc.bottom <= max_bottom {
            return;
        }
        if ORIG_START_VALID
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            ORIG_START_LEFT.store(rc.left, Ordering::Relaxed);
            ORIG_START_TOP.store(rc.top, Ordering::Relaxed);
        }
        let delta = rc.bottom - max_bottom;
        let new_top = rc.top - delta;
        if let Err(err) = SetWindowPos(
            hwnd,
            None,
            rc.left,
            new_top,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        ) {
            log::debug!("SetWindowPos on StartMenuExperienceHost failed: {err}");
        } else {
            log::info!(
                "Lifted StartMenuExperienceHost up by {delta}px (bottom {} -> {})",
                rc.bottom,
                max_bottom
            );
        }
    }
}

/// Restores Start menu CoreWindow to its original position when yielding back to the native taskbar.
pub fn restore_start_menu_position() {
    if ORIG_START_VALID
        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let raw = CACHED_START_HWND.load(Ordering::Acquire);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut _);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return;
        }
        let left = ORIG_START_LEFT.load(Ordering::Relaxed);
        let top = ORIG_START_TOP.load(Ordering::Relaxed);
        let _ = SetWindowPos(
            hwnd,
            None,
            left,
            top,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

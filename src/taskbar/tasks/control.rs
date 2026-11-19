//! Activate / minimize task windows, with UIPI fallback for elevated windows.

use std::sync::atomic::Ordering;

use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{
        ASFW_ANY, AllowSetForegroundWindow, GetForegroundWindow, IsIconic, IsWindow, SW_MINIMIZE,
        SW_RESTORE, SetForegroundWindow, ShowWindow, ShowWindowAsync,
    },
};

use super::foreground::LAST_EXTERNAL_FG;
use super::model::ClickOutcome;
use super::uac::build_native_target;
use super::win_util::is_own_process_window;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExpectedState {
    Foreground,
    Minimized,
}

fn window_state_reached(hwnd: HWND, expected: ExpectedState) -> bool {
    unsafe {
        match expected {
            ExpectedState::Foreground => !IsIconic(hwnd).as_bool() && GetForegroundWindow() == hwnd,
            ExpectedState::Minimized => IsIconic(hwnd).as_bool(),
        }
    }
}

/// Synchronous restore + focus. Unlike `ShowWindowAsync` (a posted message that UIPI drops for
/// elevated windows), the synchronous `ShowWindow(SW_RESTORE)` was observed to restore minimized
/// elevated windows, so elevated windows can still be brought to the front without a broker.
/// (Synchronous *minimize* was verified NOT to work across integrity levels.)
fn restore_and_focus_sync(hwnd: HWND) {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = SetForegroundWindow(hwnd);
    }
}

/// Windows UIPI silently rejects `ShowWindowAsync` from a normal-integrity process against
/// elevated (High) or SYSTEM windows. Verify shortly after the direct attempt and escalate:
/// 1) (activate only) synchronous restore + focus, 2) delegate the click to the native taskbar
/// button — this reliably raises the dimmed Secure Desktop UAC prompt.
/// Minimizing elevated app windows requires an equally privileged helper (see the broker).
fn spawn_uipi_fallback(hwnd_raw: isize, expected: ExpectedState) {
    let _ = std::thread::Builder::new()
        .name("uipi-fallback".into())
        .spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(180));
            let hwnd = HWND(hwnd_raw as *mut _);
            if !unsafe { IsWindow(Some(hwnd)) }.as_bool() || window_state_reached(hwnd, expected) {
                return;
            }
            let target = build_native_target(hwnd);
            if expected == ExpectedState::Foreground && !target.is_uac {
                restore_and_focus_sync(hwnd);
                std::thread::sleep(std::time::Duration::from_millis(80));
                if window_state_reached(hwnd, expected) {
                    log::info!("[uipi-fallback] sync restore+focus succeeded");
                    return;
                }
            }
            log::info!("[uipi-fallback] delegating to native taskbar: {target:?}");
            crate::taskbar::tray_probe::invoke_native_taskbar_window(target);
        });
}

pub fn activate_or_toggle_minimize(hwnd_raw: isize) -> ClickOutcome {
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return ClickOutcome::Ignored;
        }
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let fg = GetForegroundWindow();
        let last_ext = LAST_EXTERNAL_FG.load(Ordering::Relaxed);
        let was_foreground =
            (fg.0 as isize == hwnd_raw) || (is_own_process_window(fg) && last_ext == hwnd_raw);

        if was_foreground && !IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_MINIMIZE);
            LAST_EXTERNAL_FG.store(0, Ordering::Relaxed);
            spawn_uipi_fallback(hwnd_raw, ExpectedState::Minimized);
            return ClickOutcome::Minimized;
        }

        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
        LAST_EXTERNAL_FG.store(hwnd_raw, Ordering::Relaxed);
        spawn_uipi_fallback(hwnd_raw, ExpectedState::Foreground);
        ClickOutcome::Activated
    }
}

pub fn activate_window_foreground(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return;
        }
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
        LAST_EXTERNAL_FG.store(hwnd_raw, Ordering::Relaxed);
    }
    spawn_uipi_fallback(hwnd_raw, ExpectedState::Foreground);
}

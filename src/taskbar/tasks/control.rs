//! Activate / minimize task windows, with UIPI fallback for elevated windows.

use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{GetForegroundWindow, IsIconic, IsWindow},
};

use super::action::{DirectController, ExpectedState, WindowAction, WindowController};
use super::foreground::{clear_last_external_fg, last_external_fg, set_last_external_fg};
use super::model::ClickOutcome;
use super::uac::build_native_target;
use super::win_util::is_own_process_window;

fn window_state_reached(hwnd: HWND, expected: ExpectedState) -> bool {
    unsafe {
        match expected {
            ExpectedState::Foreground => !IsIconic(hwnd).as_bool() && GetForegroundWindow() == hwnd,
            ExpectedState::Minimized => IsIconic(hwnd).as_bool(),
        }
    }
}

/// Windows UIPI silently rejects `ShowWindowAsync` from a normal-integrity process against
/// elevated (High) or SYSTEM windows. Verify shortly after the direct attempt and, if the
/// window did not move, delegate the click to the native taskbar button — this reliably
/// raises the dimmed Secure Desktop UAC prompt.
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
            log::info!("[uipi-fallback] delegating to native taskbar: {target:?}");
            crate::taskbar::tray_probe::invoke_native_taskbar_window(target);
        });
}

/// Click on an already-foreground, restored window minimizes it. Every other click activates.
pub fn decide_action(was_foreground: bool, is_iconic: bool) -> WindowAction {
    if was_foreground && !is_iconic {
        WindowAction::Minimize
    } else {
        WindowAction::Activate
    }
}

/// Single entry for window mutations. Menu items and task buttons both come through here.
pub fn perform_action(hwnd_raw: isize, action: WindowAction) {
    if !DirectController.perform(hwnd_raw, action) {
        return;
    }
    if let Some(expected) = action.expected_state() {
        spawn_uipi_fallback(hwnd_raw, expected);
    }
}

pub fn activate_or_toggle_minimize(hwnd_raw: isize) -> ClickOutcome {
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return ClickOutcome::Ignored;
        }
        let fg = GetForegroundWindow();
        let last_ext = last_external_fg();
        let was_foreground =
            (fg.0 as isize == hwnd_raw) || (is_own_process_window(fg) && last_ext == hwnd_raw);
        let is_iconic = IsIconic(hwnd).as_bool();
        let action = decide_action(was_foreground, is_iconic);
        perform_action(hwnd_raw, action);
        match action {
            WindowAction::Minimize => {
                clear_last_external_fg();
                ClickOutcome::Minimized
            }
            _ => {
                set_last_external_fg(hwnd_raw);
                ClickOutcome::Activated
            }
        }
    }
}

pub fn activate_window_foreground(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut _);
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return;
    }
    perform_action(hwnd_raw, WindowAction::Activate);
    set_last_external_fg(hwnd_raw);
}

#[cfg(test)]
mod tests {
    use super::decide_action;
    use crate::taskbar::tasks::WindowAction;

    #[test]
    fn decide_action_truth_table() {
        let cases = [
            (true, false, WindowAction::Minimize),
            (true, true, WindowAction::Activate),
            (false, false, WindowAction::Activate),
            (false, true, WindowAction::Activate),
        ];
        for (was_foreground, is_iconic, expected) in cases {
            assert_eq!(
                decide_action(was_foreground, is_iconic),
                expected,
                "was_foreground={was_foreground} is_iconic={is_iconic}"
            );
        }
    }
}

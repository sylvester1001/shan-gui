//! Activate / minimize task windows.
//!
//! Elevated windows go through the broker when it is listening. UAC stays on the
//! native taskbar button: the helper cannot drive a SYSTEM window. The UI calls
//! `AllowSetForegroundWindow(ASFW_ANY)` before a broker request so the helper is
//! allowed to take the foreground.

use std::time::Duration;

use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{
        ASFW_ANY, AllowSetForegroundWindow, GetForegroundWindow, IsIconic, IsWindow,
    },
};

use super::action::{DirectController, ExpectedState, WindowAction, WindowController};
use super::elevation::window_needs_broker;
use super::foreground::{clear_last_external_fg, last_external_fg, set_last_external_fg};
use super::model::ClickOutcome;
use super::route::{FallbackRoute, ImmediateRoute, fallback_route, has_fallback, immediate_route};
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

fn direct_and_fallback(hwnd_raw: isize, action: WindowAction) {
    let accepted = DirectController.perform(hwnd_raw, action);
    log::debug!("[broker-client] direct {action:?} hwnd={hwnd_raw:#x} accepted={accepted}");
    if accepted && has_fallback(action) {
        spawn_uipi_fallback(hwnd_raw, action);
    }
}

fn spawn_uipi_fallback(hwnd_raw: isize, action: WindowAction) {
    let Some(expected) = action.expected_state() else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("uipi-fallback".into())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(180));
            let hwnd = HWND(hwnd_raw as *mut _);
            if !unsafe { IsWindow(Some(hwnd)) }.as_bool() || window_state_reached(hwnd, expected) {
                return;
            }
            let target = build_native_target(hwnd);
            let available = crate::broker::is_available();
            log::debug!(
                "[uipi-fallback] hwnd={hwnd_raw:#x} action={action:?} expected={expected:?} uac={} broker={available}",
                target.is_uac
            );
            match fallback_route(target.is_uac, available) {
                FallbackRoute::Broker => {
                    unsafe {
                        let _ = AllowSetForegroundWindow(ASFW_ANY);
                    }
                    match crate::broker::send(action, hwnd_raw) {
                        Ok(()) => log::debug!("[uipi-fallback] broker recovered hwnd={hwnd_raw:#x}"),
                        Err(err) => {
                            log::warn!("[uipi-fallback] broker miss ({err}) hwnd={hwnd_raw:#x}")
                        }
                    }
                }
                FallbackRoute::Uac => {
                    log::debug!("[uipi-fallback] delegating to native taskbar: {target:?}");
                    crate::taskbar::tray_probe::invoke_native_taskbar_window(target);
                }
                FallbackRoute::None => {
                    log::debug!("[uipi-fallback] giving up hwnd={hwnd_raw:#x} action={action:?}");
                }
            }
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
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut _);
    if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        log::debug!("[broker-client] skip dead hwnd={hwnd_raw:#x} action={action:?}");
        return;
    }
    if matches!(
        action,
        WindowAction::Activate | WindowAction::Restore | WindowAction::Maximize
    ) {
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
        }
    }

    let is_uac = build_native_target(hwnd).is_uac;
    let needs_broker = !is_uac && window_needs_broker(hwnd_raw);
    let available = crate::broker::is_available();
    let route = immediate_route(is_uac, needs_broker, available);
    log::debug!(
        "[broker-client] hwnd={hwnd_raw:#x} action={action:?} uac={is_uac} needs_broker={needs_broker} broker={available} route={route:?}"
    );

    match route {
        ImmediateRoute::BrokerFirst => {
            let _ = std::thread::Builder::new()
                .name("broker-route".into())
                .spawn(move || match crate::broker::send(action, hwnd_raw) {
                    Ok(()) => {
                        log::debug!("[broker-client] delivered {action:?} hwnd={hwnd_raw:#x}")
                    }
                    Err(err) => {
                        log::warn!(
                            "[broker-client] {err}; direct fallback hwnd={hwnd_raw:#x} action={action:?}"
                        );
                        direct_and_fallback(hwnd_raw, action);
                    }
                });
        }
        ImmediateRoute::Direct => direct_and_fallback(hwnd_raw, action),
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
    if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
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

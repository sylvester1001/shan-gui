//! Window actions and the controller that performs them.
//!
//! `DirectController` issues the Win32 calls from this process. A later broker
//! controller can implement the same trait and take over elevated windows.

use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::WindowsAndMessaging::{
        ASFW_ANY, AllowSetForegroundWindow, IsIconic, IsWindow, PostMessageW, SC_CLOSE,
        SC_MINIMIZE, SC_RESTORE, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SetForegroundWindow,
        ShowWindowAsync, SwitchToThisWindow, WM_SYSCOMMAND,
    },
};

/// What to do to a top-level window. The broker protocol speaks this same set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowAction {
    Activate,
    Restore,
    Minimize,
    Maximize,
    Close,
}

/// Observable state used to check whether an action landed.
/// Maximize and Close are not checked: maximize has no single reliable signal here,
/// and close races with window destruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExpectedState {
    Foreground,
    Minimized,
}

impl WindowAction {
    /// State to verify after the action. `None` means "do not poll".
    pub fn expected_state(self) -> Option<ExpectedState> {
        match self {
            Self::Activate | Self::Restore => Some(ExpectedState::Foreground),
            Self::Minimize => Some(ExpectedState::Minimized),
            Self::Maximize | Self::Close => None,
        }
    }
}

/// Issues a window action. `true` means the request was accepted, not that the
/// window has already reached [`WindowAction::expected_state`].
pub trait WindowController: Send + Sync {
    fn perform(&self, hwnd_raw: isize, action: WindowAction) -> bool;
}

/// Performs actions with the Win32 APIs available to this process.
/// Elevated targets silently drop these calls under UIPI; callers route those
/// through the broker instead.
pub struct DirectController;

impl WindowController for DirectController {
    fn perform(&self, hwnd_raw: isize, action: WindowAction) -> bool {
        if hwnd_raw == 0 {
            return false;
        }
        let hwnd = HWND(hwnd_raw as *mut _);
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return false;
            }
            match action {
                // Foreground-lock bypass must happen in the process the user just
                // clicked (the UI). The broker relies on this call already having run.
                WindowAction::Activate => {
                    let _ = AllowSetForegroundWindow(ASFW_ANY);
                    let iconic = IsIconic(hwnd).as_bool();
                    if iconic {
                        // Send `SC_RESTORE` (matching Explorer taskbar / Alt-Tab) in addition to
                        // `SW_RESTORE` so custom-frame elevated apps like Win11 Task Manager
                        // actually un-minimize when triggered from the background broker.
                        let _ = PostMessageW(
                            Some(hwnd),
                            WM_SYSCOMMAND,
                            WPARAM(SC_RESTORE as usize),
                            LPARAM(0),
                        );
                        let _ = ShowWindowAsync(hwnd, SW_RESTORE);
                    }
                    let fg_ok = SetForegroundWindow(hwnd).as_bool();
                    if iconic || !fg_ok {
                        SwitchToThisWindow(hwnd, true);
                    }
                }
                WindowAction::Restore => {
                    let _ = AllowSetForegroundWindow(ASFW_ANY);
                    let _ = PostMessageW(
                        Some(hwnd),
                        WM_SYSCOMMAND,
                        WPARAM(SC_RESTORE as usize),
                        LPARAM(0),
                    );
                    let _ = ShowWindowAsync(hwnd, SW_RESTORE);
                    if !SetForegroundWindow(hwnd).as_bool() {
                        SwitchToThisWindow(hwnd, true);
                    }
                }
                WindowAction::Maximize => {
                    let _ = ShowWindowAsync(hwnd, SW_MAXIMIZE);
                    let _ = SetForegroundWindow(hwnd);
                }
                WindowAction::Minimize => {
                    // Send `WM_SYSCOMMAND(SC_MINIMIZE)` just like Explorer's native taskbar and
                    // the window's `-` button so custom-frame / minimize-to-tray apps (including
                    // Win11 Task Manager) actually minimize instead of ignoring `ShowWindowAsync`.
                    if PostMessageW(
                        Some(hwnd),
                        WM_SYSCOMMAND,
                        WPARAM(SC_MINIMIZE as usize),
                        LPARAM(0),
                    )
                    .is_err()
                    {
                        let _ = ShowWindowAsync(hwnd, SW_MINIMIZE);
                    }
                }
                WindowAction::Close => {
                    let _ = PostMessageW(
                        Some(hwnd),
                        WM_SYSCOMMAND,
                        WPARAM(SC_CLOSE as usize),
                        LPARAM(0),
                    );
                }
            }
            true
        }
    }
}

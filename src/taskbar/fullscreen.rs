//! Fullscreen application / video detection on the primary monitor.
//!
//! Coordinates pausing DXGI desktop duplication + D3D11 glass rendering and hiding both
//! bar windows whenever an exclusive-fullscreen game or borderless/F11 fullscreen app
//! covers the primary monitor. Multi-monitor aware: fullscreen apps on secondary monitors
//! leave the primary bar visible.

use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(target_os = "windows")]
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::{
        Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
        Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITOR_DEFAULTTONULL, MONITORINFO,
            MonitorFromPoint, MonitorFromWindow,
        },
    },
    UI::{
        Shell::{QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState},
        WindowsAndMessaging::{
            GA_ROOTOWNER, GetAncestor, GetForegroundWindow, GetWindowRect,
            GetWindowThreadProcessId, IsIconic, IsWindowVisible,
        },
    },
};

use crate::layout::PhysRect;

static FULLSCREEN_HIDDEN: AtomicBool = AtomicBool::new(false);

pub fn is_fullscreen_hidden() -> bool {
    FULLSCREEN_HIDDEN.load(Ordering::Acquire)
}

pub fn set_fullscreen_hidden(hidden: bool) {
    FULLSCREEN_HIDDEN.store(hidden, Ordering::Release);
}

pub(crate) fn is_window_covering_monitor(win_rect: PhysRect, mon_rect: PhysRect) -> bool {
    win_rect.left <= mon_rect.left
        && win_rect.top <= mon_rect.top
        && win_rect.right >= mon_rect.right
        && win_rect.bottom >= mon_rect.bottom
}

pub(crate) fn is_excluded_fullscreen_window(class_name: &str, exe_name: &str) -> bool {
    matches!(
        class_name,
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    ) || matches!(
        exe_name,
        "startmenuexperiencehost.exe"
            | "searchhost.exe"
            | "searchapp.exe"
            | "shellexperiencehost.exe"
            | "shellhost.exe"
            | "controlcenter.exe"
    )
}

pub struct FullscreenDetector {
    primary_hmon_raw: isize,
    primary_mon_rect: PhysRect,
    own_pid: u32,
}

impl FullscreenDetector {
    pub fn new() -> Self {
        let (primary_hmon_raw, primary_mon_rect) = query_primary_monitor();
        Self {
            primary_hmon_raw,
            primary_mon_rect,
            own_pid: std::process::id(),
        }
    }

    pub fn is_primary_fullscreen(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            self.is_primary_fullscreen_win32()
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    #[cfg(target_os = "windows")]
    fn is_primary_fullscreen_win32(&self) -> bool {
        unsafe {
            let fg = GetForegroundWindow();
            let fg_on_primary = if fg.is_invalid() {
                false
            } else {
                MonitorFromWindow(fg, MONITOR_DEFAULTTONULL).0 as isize == self.primary_hmon_raw
            };

            if let Ok(state) = SHQueryUserNotificationState() {
                if matches!(state, QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE) {
                    // During exclusive D3D mode transitions `fg` can momentarily be null;
                    // otherwise require it not to live exclusively on a secondary monitor.
                    if fg.is_invalid() || fg_on_primary {
                        return true;
                    }
                }
            }

            if fg.is_invalid() || !fg_on_primary {
                return false;
            }

            if self.hwnd_is_fullscreen_on_primary(fg) {
                return true;
            }

            // If focus temporarily sits on an owned menu/popup inside a fullscreen player/game,
            // check its root owner so right-clicking inside fullscreen video won't flash the bar.
            let root = GetAncestor(fg, GA_ROOTOWNER);
            if !root.is_invalid() && root != fg {
                return self.hwnd_is_fullscreen_on_primary(root);
            }

            false
        }
    }

    #[cfg(target_os = "windows")]
    unsafe fn hwnd_is_fullscreen_on_primary(&self, hwnd: HWND) -> bool {
        unsafe {
            if !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
                || crate::taskbar::flyout::is_cloaked(hwnd)
            {
                return false;
            }

            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == self.own_pid {
                return false;
            }

            let (class_name, _) = crate::taskbar::flyout::window_text_and_class(hwnd);
            let exe_name = crate::taskbar::flyout::process_exe_name(pid).unwrap_or_default();
            if is_excluded_fullscreen_window(&class_name, &exe_name) {
                return false;
            }

            let mut rect = RECT::default();
            let got_bounds = DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut rect as *mut RECT as *mut _,
                std::mem::size_of::<RECT>() as u32,
            )
            .is_ok()
                || GetWindowRect(hwnd, &mut rect).is_ok();
            if !got_bounds {
                return false;
            }

            let win_rect = PhysRect {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            };
            is_window_covering_monitor(win_rect, self.primary_mon_rect)
        }
    }
}

#[cfg(target_os = "windows")]
fn query_primary_monitor() -> (isize, PhysRect) {
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let rect = if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            PhysRect {
                left: mi.rcMonitor.left,
                top: mi.rcMonitor.top,
                right: mi.rcMonitor.right,
                bottom: mi.rcMonitor.bottom,
            }
        } else {
            PhysRect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        };
        (hmon.0 as isize, rect)
    }
}

#[cfg(not(target_os = "windows"))]
fn query_primary_monitor() -> (isize, PhysRect) {
    (
        0,
        PhysRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maximized_window_does_not_trigger_fullscreen_coverage() {
        let mon = PhysRect {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2160,
        };
        // Normal maximized window stops at bar top (2058)
        let maximized = PhysRect {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2058,
        };
        assert!(!is_window_covering_monitor(maximized, mon));

        // Exact borderless/F11 fullscreen covers full monitor
        assert!(is_window_covering_monitor(mon, mon));

        // Oversized borderless game slightly beyond monitor bounds also counts
        let borderless = PhysRect {
            left: -2,
            top: -2,
            right: 3842,
            bottom: 2162,
        };
        assert!(is_window_covering_monitor(borderless, mon));
    }

    #[test]
    fn desktop_and_shell_flyouts_are_excluded() {
        assert!(is_excluded_fullscreen_window("Progman", "explorer.exe"));
        assert!(is_excluded_fullscreen_window("Shell_TrayWnd", "explorer.exe"));
        assert!(is_excluded_fullscreen_window(
            "Windows.UI.Core.CoreWindow",
            "startmenuexperiencehost.exe"
        ));
        assert!(is_excluded_fullscreen_window(
            "ControlCenterWindow",
            "shellhost.exe"
        ));
        assert!(!is_excluded_fullscreen_window("MozillaWindowClass", "firefox.exe"));
    }
}

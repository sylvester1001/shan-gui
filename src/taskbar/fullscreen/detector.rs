//! Primary-monitor fullscreen window geometry and shell-exclusion detection.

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
            GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
        },
    },
};

use super::{FullscreenEval, lock_state};
use crate::layout::PhysRect;

pub(crate) fn is_window_covering_monitor(win_rect: PhysRect, mon_rect: PhysRect) -> bool {
    win_rect.left <= mon_rect.left
        && win_rect.top <= mon_rect.top
        && win_rect.right >= mon_rect.right
        && win_rect.bottom >= mon_rect.bottom
}

/// Relaxed monitor-coverage check for inactive background fullscreen windows: Chromium/Electron
/// shrinks unfocused F11 fullscreen windows vertically by 1px (e.g. `2159` vs `2160`) while
/// still covering the entire bar strip.
pub(crate) fn is_window_covering_monitor_relaxed(win_rect: PhysRect, mon_rect: PhysRect) -> bool {
    const TOL: i32 = 8;
    win_rect.left <= mon_rect.left + TOL
        && win_rect.top <= mon_rect.top + TOL
        && win_rect.right >= mon_rect.right - TOL
        && win_rect.bottom >= mon_rect.bottom - TOL
}

pub(crate) fn is_excluded_fullscreen_window(class_name: &str, exe_name: &str) -> bool {
    // Task View covers the monitor but the native taskbar stays on top of it.
    // Windows 11 hosts it as `XamlExplorerHostIslandWindow`; older builds use
    // `MultitaskingViewFrame`.
    matches!(
        class_name,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "MultitaskingViewFrame"
            | "XamlExplorerHostIslandWindow"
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

    /// Checks whether any tracked fullscreen window (optionally excluding `exclude_hwnd`, e.g.
    /// the newly focused fullscreen window) is still covering the primary monitor in the
    /// background, pruning windows that exited fullscreen or closed.
    pub fn has_background_fullscreen_excluding(&self, exclude_hwnd: isize) -> bool {
        let mut st = lock_state();
        self.has_background_fullscreen_locked(&mut st.known_fullscreen, exclude_hwnd)
    }

    pub(super) fn has_background_fullscreen_locked(
        &self,
        list: &mut Vec<isize>,
        exclude_hwnd: isize,
    ) -> bool {
        #[cfg(target_os = "windows")]
        {
            if list.is_empty() {
                return false;
            }
            list.retain(|&raw| {
                let hwnd = HWND(raw as *mut core::ffi::c_void);
                unsafe {
                    IsWindow(Some(hwnd)).as_bool()
                        && self.hwnd_is_fullscreen_on_primary_inner(hwnd, true)
                }
            });
            list.iter().any(|&raw| raw != exclude_hwnd)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (list, exclude_hwnd);
            false
        }
    }

    /// Evaluates whether the primary monitor currently has a fullscreen foreground app.
    pub fn evaluate_primary_fullscreen(&self) -> FullscreenEval {
        #[cfg(target_os = "windows")]
        {
            self.evaluate_primary_fullscreen_win32()
        }
        #[cfg(not(target_os = "windows"))]
        {
            FullscreenEval::DesktopVisible
        }
    }

    #[cfg(target_os = "windows")]
    fn evaluate_primary_fullscreen_win32(&self) -> FullscreenEval {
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
                    if fg.is_invalid() {
                        return FullscreenEval::ActiveFullscreen {
                            fg_raw: 0,
                            exclusive_d3d: true,
                        };
                    }
                    if fg_on_primary {
                        return FullscreenEval::ActiveFullscreen {
                            fg_raw: fg.0 as isize,
                            exclusive_d3d: true,
                        };
                    }
                }
            }

            if fg.is_invalid() || !fg_on_primary {
                return FullscreenEval::DesktopVisible;
            }

            if self.hwnd_is_fullscreen_on_primary(fg) {
                return FullscreenEval::ActiveFullscreen {
                    fg_raw: fg.0 as isize,
                    exclusive_d3d: false,
                };
            }

            // If focus temporarily sits on an owned menu/popup inside a fullscreen player/game,
            // check its root owner so right-clicking inside fullscreen video won't flash the bar.
            let root = GetAncestor(fg, GA_ROOTOWNER);
            if !root.is_invalid() && root != fg && self.hwnd_is_fullscreen_on_primary(root) {
                return FullscreenEval::ActiveFullscreen {
                    fg_raw: root.0 as isize,
                    exclusive_d3d: false,
                };
            }

            FullscreenEval::DesktopVisible
        }
    }

    #[cfg(target_os = "windows")]
    unsafe fn hwnd_is_fullscreen_on_primary(&self, hwnd: HWND) -> bool {
        unsafe { self.hwnd_is_fullscreen_on_primary_inner(hwnd, false) }
    }

    #[cfg(target_os = "windows")]
    unsafe fn hwnd_is_fullscreen_on_primary_inner(&self, hwnd: HWND, relaxed: bool) -> bool {
        unsafe {
            if !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
                || crate::win32::dwm::is_cloaked(hwnd)
            {
                return false;
            }

            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == self.own_pid {
                return false;
            }

            let (class_name, _) = crate::win32::window::window_text_and_class(hwnd);
            let exe_name = crate::win32::window::process_exe_name(pid).unwrap_or_default();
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
            if relaxed {
                is_window_covering_monitor_relaxed(win_rect, self.primary_mon_rect)
            } else {
                is_window_covering_monitor(win_rect, self.primary_mon_rect)
            }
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

        // Inactive Chromium/Electron F11 window shrinks by 1px vertically (2159 vs 2160)
        let inactive_chromium = PhysRect {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2159,
        };
        assert!(!is_window_covering_monitor(inactive_chromium, mon));
        assert!(is_window_covering_monitor_relaxed(inactive_chromium, mon));
        assert!(!is_window_covering_monitor_relaxed(maximized, mon));
    }

    #[test]
    fn desktop_and_shell_flyouts_are_excluded() {
        assert!(is_excluded_fullscreen_window("Progman", "explorer.exe"));
        assert!(is_excluded_fullscreen_window(
            "Shell_TrayWnd",
            "explorer.exe"
        ));
        assert!(is_excluded_fullscreen_window(
            "Windows.UI.Core.CoreWindow",
            "startmenuexperiencehost.exe"
        ));
        assert!(is_excluded_fullscreen_window(
            "ControlCenterWindow",
            "shellhost.exe"
        ));
        assert!(is_excluded_fullscreen_window(
            "XamlExplorerHostIslandWindow",
            "explorer.exe"
        ));
        assert!(is_excluded_fullscreen_window(
            "MultitaskingViewFrame",
            "explorer.exe"
        ));
        assert!(!is_excluded_fullscreen_window(
            "MozillaWindowClass",
            "firefox.exe"
        ));
    }
}

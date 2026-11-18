//! Fullscreen detection and zero-flash / zero-pop-in yield on the primary monitor.
//!
//! Normal borderless/F11 fullscreen keeps both bar windows uncloaked (`DWMWA_CLOAK = 0`)
//! strictly behind the fullscreen window (`HWND_NOTOPMOST -> after fg`) so `F11` exit
//! reveals the bar instantaneously at `0ms` like the native taskbar. When `Alt+Tab` opens
//! while a background fullscreen window still covers the bar strip, the bar is briefly
//! cloaked (`DWMWA_CLOAK = 1`) only until `glass` renders + `DwmFlush`-latches a live frame.

use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicIsize, Ordering},
};

#[cfg(target_os = "windows")]
use windows::Win32::{
    Foundation::{HWND, LPARAM, POINT, RECT, WPARAM},
    Graphics::{
        Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
        Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITOR_DEFAULTTONULL, MONITORINFO,
            MonitorFromPoint, MonitorFromWindow,
        },
    },
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        Shell::{QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState},
        WindowsAndMessaging::{
            DispatchMessageW, EVENT_OBJECT_LOCATIONCHANGE, EVENT_SYSTEM_FOREGROUND,
            GA_ROOTOWNER, GetAncestor, GetForegroundWindow, GetMessageW, GetWindowRect,
            GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, MSG, PostMessageW,
            TranslateMessage, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP,
        },
    },
};

use crate::layout::PhysRect;

pub const WM_APP_FULLSCREEN_SYNC: u32 = WM_APP + 0x42;

static SYNC_LOCK: Mutex<()> = Mutex::new(());
static FULLSCREEN_HIDDEN: AtomicBool = AtomicBool::new(false);
static IS_EXCLUSIVE_D3D: AtomicBool = AtomicBool::new(false);
static DEFER_UNCLOAK: AtomicBool = AtomicBool::new(false);
static FULLSCREEN_FG_HWND: AtomicIsize = AtomicIsize::new(0);
static KNOWN_FULLSCREEN_HWNDS: Mutex<Vec<isize>> = Mutex::new(Vec::new());
static UI_HWND_RAW: AtomicIsize = AtomicIsize::new(0);
static GLASS_HWND_RAW: AtomicIsize = AtomicIsize::new(0);
static WATCHER_STARTED: AtomicBool = AtomicBool::new(false);

pub fn is_fullscreen_hidden() -> bool {
    FULLSCREEN_HIDDEN.load(Ordering::Acquire)
}

pub fn is_exclusive_d3d() -> bool {
    IS_EXCLUSIVE_D3D.load(Ordering::Acquire)
}

pub fn take_defer_uncloak() -> bool {
    DEFER_UNCLOAK.swap(false, Ordering::AcqRel)
}

pub fn fullscreen_fg_raw() -> isize {
    FULLSCREEN_FG_HWND.load(Ordering::Acquire)
}

pub fn register_ui_hwnd(hwnd_raw: isize) {
    UI_HWND_RAW.store(hwnd_raw, Ordering::Release);
}

pub fn register_glass_hwnd(hwnd_raw: isize) {
    GLASS_HWND_RAW.store(hwnd_raw, Ordering::Release);
}

pub fn glass_hwnd_raw() -> isize {
    GLASS_HWND_RAW.load(Ordering::Acquire)
}

pub fn set_bar_cloaked(cloaked: bool) {
    let ui_raw = UI_HWND_RAW.load(Ordering::Acquire);
    let glass_raw = GLASS_HWND_RAW.load(Ordering::Acquire);
    if cloaked {
        crate::win32::set_window_cloaked(ui_raw, true);
        crate::win32::set_window_cloaked(glass_raw, true);
    } else {
        crate::win32::set_window_cloaked(glass_raw, false);
        crate::win32::set_window_cloaked(ui_raw, false);
    }
}

pub fn set_fullscreen_hidden(hidden: bool) {
    let _guard = SYNC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !hidden {
        FULLSCREEN_FG_HWND.store(0, Ordering::Release);
        IS_EXCLUSIVE_D3D.store(false, Ordering::Release);
        DEFER_UNCLOAK.store(false, Ordering::Release);
        set_bar_cloaked(false);
    }
    FULLSCREEN_HIDDEN.store(hidden, Ordering::Release);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullscreenEval {
    ActiveFullscreen { fg_raw: isize, exclusive_d3d: bool },
    DesktopVisible,
}

/// Evaluates primary-monitor fullscreen state and coordinates instant Z-order yield / cloak.
pub fn sync_with_detector(detector: &FullscreenDetector) -> bool {
    let eval = detector.evaluate_primary_fullscreen();
    let _guard = SYNC_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    match eval {
        FullscreenEval::ActiveFullscreen {
            fg_raw,
            exclusive_d3d,
        } => {
            FULLSCREEN_FG_HWND.store(fg_raw, Ordering::Release);
            IS_EXCLUSIVE_D3D.store(exclusive_d3d, Ordering::Release);
            DEFER_UNCLOAK.store(false, Ordering::Release);
            if fg_raw != 0 {
                let mut list = KNOWN_FULLSCREEN_HWNDS.lock().unwrap_or_else(|e| e.into_inner());
                if !list.contains(&fg_raw) {
                    if list.len() >= 8 {
                        list.remove(0);
                    }
                    list.push(fg_raw);
                }
            }
            let prev = FULLSCREEN_HIDDEN.swap(true, Ordering::AcqRel);
            if !prev {
                if exclusive_d3d {
                    set_bar_cloaked(true);
                } else {
                    set_bar_cloaked(false);
                }
                log::info!("Fullscreen yield state -> hidden");
                notify_windows_sync();
            }
            true
        }
        FullscreenEval::DesktopVisible => {
            FULLSCREEN_FG_HWND.store(0, Ordering::Release);
            IS_EXCLUSIVE_D3D.store(false, Ordering::Release);
            let prev = FULLSCREEN_HIDDEN.swap(false, Ordering::AcqRel);
            if prev {
                // Only cloak across the Z-order lift when another fullscreen window is still
                // covering the bar area (`Alt+Tab` over fullscreen). When the fullscreen window
                // itself shrank (`F11` exit), stay uncloaked so the bar appears at 0ms behind it.
                let need_cloak = detector.has_background_fullscreen_excluding(0);
                DEFER_UNCLOAK.store(need_cloak, Ordering::Release);
                if need_cloak {
                    set_bar_cloaked(true);
                } else {
                    set_bar_cloaked(false);
                }
                log::info!(
                    "Fullscreen yield state -> visible (defer_uncloak={})",
                    need_cloak
                );
                notify_windows_sync();
            }
            false
        }
    }
}

/// Requests `ui_hwnd` (and chained `glass_hwnd`) to re-synchronize Z-order with current
/// authoritative fullscreen state.
pub fn request_zorder_sync() {
    notify_windows_sync();
}

#[cfg(target_os = "windows")]
fn notify_windows_sync() {
    let ui_raw = UI_HWND_RAW.load(Ordering::Acquire);
    if ui_raw != 0 {
        let ui_hwnd = HWND(ui_raw as *mut core::ffi::c_void);
        if unsafe { IsWindow(Some(ui_hwnd)) }.as_bool() {
            let _ = unsafe { PostMessageW(Some(ui_hwnd), WM_APP_FULLSCREEN_SYNC, WPARAM(0), LPARAM(0)) };
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn notify_windows_sync() {}

/// Starts the low-latency WinEventHook listener (`EVENT_SYSTEM_FOREGROUND` +
/// `EVENT_OBJECT_LOCATIONCHANGE`) so F11 fullscreen transitions take effect in <1ms.
pub fn spawn_fullscreen_watcher() {
    #[cfg(target_os = "windows")]
    if !WATCHER_STARTED.swap(true, Ordering::AcqRel) {
        std::thread::Builder::new()
            .name("fullscreen-watch".into())
            .spawn(run_win_event_watcher)
            .expect("Failed to spawn fullscreen-watch thread");
    }
}

#[cfg(target_os = "windows")]
thread_local! {
    static HOOK_DETECTOR: FullscreenDetector = FullscreenDetector::new();
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    // Only inspect top-level window events (`OBJID_WINDOW == 0`, `CHILDID_SELF == 0`).
    if id_object != 0 || id_child != 0 || hwnd.is_invalid() {
        return;
    }
    if event == EVENT_OBJECT_LOCATIONCHANGE {
        let fg = unsafe { GetForegroundWindow() };
        if hwnd != fg {
            return;
        }
    }
    HOOK_DETECTOR.with(|detector| {
        sync_with_detector(detector);
    });
}

#[cfg(target_os = "windows")]
fn run_win_event_watcher() {
    unsafe {
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        let hook_fg = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(win_event_proc),
            0,
            0,
            flags,
        );
        let hook_loc = SetWinEventHook(
            EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_LOCATIONCHANGE,
            None,
            Some(win_event_proc),
            0,
            0,
            flags,
        );

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if !hook_fg.is_invalid() {
            let _ = UnhookWinEvent(hook_fg);
        }
        if !hook_loc.is_invalid() {
            let _ = UnhookWinEvent(hook_loc);
        }
    }
}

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

    /// Checks whether any tracked fullscreen window (optionally excluding `exclude_hwnd`, e.g.
    /// the newly focused fullscreen window) is still covering the primary monitor in the
    /// background, pruning windows that exited fullscreen or closed.
    pub fn has_background_fullscreen_excluding(&self, exclude_hwnd: isize) -> bool {
        #[cfg(target_os = "windows")]
        {
            let mut list = KNOWN_FULLSCREEN_HWNDS.lock().unwrap_or_else(|e| e.into_inner());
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
            let _ = exclude_hwnd;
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

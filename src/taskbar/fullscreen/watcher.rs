//! Low-latency WinEventHook watcher (`fullscreen-watch`) for foreground, minimize, desktop
//! switch, and location-change events.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(target_os = "windows")]
use windows::Win32::{
    Foundation::HWND,
    System::StationsAndDesktops::{CloseDesktop, DESKTOP_ACCESS_FLAGS, OpenInputDesktop},
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        WindowsAndMessaging::{
            DispatchMessageW, EVENT_OBJECT_LOCATIONCHANGE, EVENT_SYSTEM_DESKTOPSWITCH,
            EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART,
            GetForegroundWindow, GetMessageW, IsIconic, IsWindow, MSG, TranslateMessage,
            WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
        },
    },
};

use super::{FullscreenDetector, is_fullscreen_hidden, sync_with_detector};

static WATCHER_STARTED: AtomicBool = AtomicBool::new(false);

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

/// Tracks windows currently between `EVENT_SYSTEM_MINIMIZESTART` and `EVENT_SYSTEM_MINIMIZEEND`
/// so minimize/restore animations do not trigger redundant synchronous fullscreen checks on every
/// `EVENT_OBJECT_LOCATIONCHANGE` tick. A unified check runs on `EVENT_SYSTEM_MINIMIZEEND`.
#[derive(Default)]
struct MinimizeWatchFilter {
    minimizing: HashSet<isize>,
}

impl MinimizeWatchFilter {
    fn on_minimize_start(
        &mut self,
        hwnd_raw: isize,
        fullscreen_hidden: bool,
        prune: impl Fn(isize) -> bool,
    ) -> bool {
        if self.minimizing.len() >= 16 {
            self.minimizing.retain(|&h| prune(h));
        }
        self.minimizing.insert(hwnd_raw);
        // Only sync immediately on minimize-start when the bar is currently hidden for fullscreen
        // (so minimizing a fullscreen app reveals the taskbar with zero delay). When the bar is
        // already visible, minimizing a window cannot enter fullscreen, and the newly focused
        // window will trigger `EVENT_SYSTEM_FOREGROUND`.
        fullscreen_hidden
    }

    fn on_minimize_end(&mut self, hwnd_raw: isize) -> bool {
        self.minimizing.remove(&hwnd_raw);
        true
    }

    fn should_check_location_change(
        &self,
        hwnd_raw: isize,
        is_iconic: bool,
        fullscreen_hidden: bool,
    ) -> bool {
        if self.minimizing.contains(&hwnd_raw) {
            return false;
        }
        if is_iconic && !fullscreen_hidden {
            return false;
        }
        true
    }
}

#[cfg(target_os = "windows")]
thread_local! {
    static HOOK_DETECTOR: FullscreenDetector = FullscreenDetector::new();
    static MINIMIZE_FILTER: RefCell<MinimizeWatchFilter> = RefCell::new(MinimizeWatchFilter::default());
}

/// Returns `true` when the active input desktop is the user's accessible desktop (`Default`)
/// and `false` when Windows has switched into a secure desktop (`Winlogon`: lock screen,
/// UAC prompt, Ctrl+Alt+Del).
#[cfg(target_os = "windows")]
fn is_user_input_desktop_accessible() -> bool {
    const DESKTOP_READOBJECTS: u32 = 0x0001;
    unsafe {
        match OpenInputDesktop(
            Default::default(),
            false,
            DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS),
        ) {
            Ok(hdesk) => {
                let _ = CloseDesktop(hdesk);
                true
            }
            Err(_) => false,
        }
    }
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
    // `EVENT_SYSTEM_DESKTOPSWITCH` is delivered with `hwnd == NULL` on UAC / Ctrl+Alt+Del /
    // lock-unlock / virtual desktop transitions; handle it before the HWND validity check.
    if event == EVENT_SYSTEM_DESKTOPSWITCH {
        if is_user_input_desktop_accessible() {
            crate::glass::control::notify_secure_desktop_exit();
        } else {
            crate::glass::control::notify_secure_desktop_enter();
        }
        return;
    }

    // Only inspect top-level window events (`OBJID_WINDOW == 0`, `CHILDID_SELF == 0`).
    if id_object != 0 || id_child != 0 || hwnd.is_invalid() {
        return;
    }

    if crate::glass::control::is_desktop_paused() {
        return;
    }

    let hwnd_raw = hwnd.0 as isize;
    if event == EVENT_SYSTEM_FOREGROUND {
        crate::taskbar::shell::shell_bar::notify_flyout_activity();
    }
    if matches!(
        event,
        EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_MINIMIZESTART | EVENT_SYSTEM_MINIMIZEEND
    ) {
        crate::taskbar::tasks::notify_window_state_event();
    }
    let fs_hidden = is_fullscreen_hidden();
    match event {
        EVENT_SYSTEM_MINIMIZESTART => {
            let should_sync = MINIMIZE_FILTER.with(|filter| {
                filter
                    .borrow_mut()
                    .on_minimize_start(hwnd_raw, fs_hidden, |h| unsafe {
                        IsWindow(Some(HWND(h as *mut core::ffi::c_void))).as_bool()
                    })
            });
            if !should_sync {
                return;
            }
        }
        EVENT_SYSTEM_MINIMIZEEND => {
            let should_sync =
                MINIMIZE_FILTER.with(|filter| filter.borrow_mut().on_minimize_end(hwnd_raw));
            if !should_sync {
                return;
            }
        }
        EVENT_OBJECT_LOCATIONCHANGE => {
            let fg = unsafe { GetForegroundWindow() };
            if hwnd != fg {
                return;
            }
            let iconic = unsafe { IsIconic(hwnd) }.as_bool();
            let should_sync = MINIMIZE_FILTER.with(|filter| {
                filter
                    .borrow()
                    .should_check_location_change(hwnd_raw, iconic, fs_hidden)
            });
            if !should_sync {
                return;
            }
        }
        _ => {}
    }

    HOOK_DETECTOR.with(|detector| {
        let _ = sync_with_detector(detector);
    });
}

#[cfg(target_os = "windows")]
fn run_win_event_watcher() {
    unsafe {
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        let hooks = [
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(win_event_proc),
                0,
                0,
                flags,
            ),
            SetWinEventHook(
                EVENT_SYSTEM_MINIMIZESTART,
                EVENT_SYSTEM_MINIMIZEEND,
                None,
                Some(win_event_proc),
                0,
                0,
                flags,
            ),
            SetWinEventHook(
                EVENT_SYSTEM_DESKTOPSWITCH,
                EVENT_SYSTEM_DESKTOPSWITCH,
                None,
                Some(win_event_proc),
                0,
                0,
                flags,
            ),
            SetWinEventHook(
                EVENT_OBJECT_LOCATIONCHANGE,
                EVENT_OBJECT_LOCATIONCHANGE,
                None,
                Some(win_event_proc),
                0,
                0,
                flags,
            ),
        ];

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        for hook in hooks {
            if !hook.is_invalid() {
                let _ = UnhookWinEvent(hook);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimize_watch_filter_pauses_location_checks_until_minimize_end() {
        let mut filter = MinimizeWatchFilter::default();
        let hwnd = 0x23919ca;

        // Normal window minimize while taskbar is visible: skip redundant MIN_START check,
        // suppress intervening LOCATIONCHANGE ticks, and run a unified check on MIN_END.
        assert!(!filter.on_minimize_start(hwnd, false, |_| true));
        assert!(!filter.should_check_location_change(hwnd, false, false));
        assert!(!filter.should_check_location_change(hwnd, true, false));
        // Unrelated non-iconic foreground window is unaffected.
        assert!(filter.should_check_location_change(0x9999, false, false));
        // Minimize-start LOCATIONCHANGE firing after the window is already iconic is skipped too.
        assert!(!filter.should_check_location_change(0x9999, true, false));
        // MIN_END removes the hwnd and triggers the single post-animation check.
        assert!(filter.on_minimize_end(hwnd));
        assert!(filter.should_check_location_change(hwnd, false, false));

        // Fullscreen window minimize while taskbar is hidden: MIN_START must sync immediately
        // so the taskbar reappears without waiting for restore.
        assert!(filter.on_minimize_start(hwnd, true, |_| true));
        assert!(filter.on_minimize_end(hwnd));
    }
}

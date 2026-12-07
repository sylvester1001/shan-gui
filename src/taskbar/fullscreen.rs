//! Fullscreen detection and zero-flash / zero-pop-in yield on the primary monitor.
//!
//! Entering fullscreen immediately cloaks both bar windows (`DWMWA_CLOAK = 1`) from
//! the WinEventHook thread so `ui_hwnd` and `glass_hwnd` never tear across threads.
//! For normal borderless/F11 fullscreen (`exclusive_d3d = false`), once both windows
//! are settled strictly behind `fg_hwnd` (`fg_hwnd -> ui_hwnd -> glass_hwnd`) with a
//! clean pre-fullscreen backdrop, they uncloak invisibly behind `fg_hwnd` so `F11`
//! exit reveals the bar instantaneously at `0ms` like the native taskbar with zero
//! pop-in. Only `Alt+Tab` over a still-fullscreen background window stays cloaked
//! (`PendingUncloak`) until `glass` renders + `DwmFlush`-latches a live frame.

use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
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
    System::StationsAndDesktops::{CloseDesktop, DESKTOP_ACCESS_FLAGS, OpenInputDesktop},
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        Shell::{QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState},
        WindowsAndMessaging::{
            DispatchMessageW, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_DESKTOPSWITCH,
            EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, GA_ROOT,
            GA_ROOTOWNER, GetAncestor, GetForegroundWindow, GetMessageW, GetWindowRect,
            GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, MSG, PostMessageW,
            TranslateMessage, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP,
        },
    },
};

use crate::layout::PhysRect;

pub const WM_APP_FULLSCREEN_SYNC: u32 = WM_APP + 0x42;

/// Authoritative fullscreen yield phase for both bar windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum YieldPhase {
    /// Bar sits on `HWND_TOPMOST` above desktop windows.
    Visible,
    /// Primary monitor is covered by a fullscreen app; bar yields behind `fg_hwnd`.
    Yielded {
        fg_hwnd: isize,
        exclusive_d3d: bool,
    },
    /// Bar is rising over a still-fullscreen background window (`Alt+Tab`); cloaked until
    /// `glass` renders and DWM-latches a live frame.
    PendingUncloak,
}

impl YieldPhase {
    pub fn is_yielded(self) -> bool {
        matches!(self, Self::Yielded { .. })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullscreenEval {
    ActiveFullscreen { fg_raw: isize, exclusive_d3d: bool },
    DesktopVisible,
}

#[derive(Default)]
struct YieldState {
    phase: Option<YieldPhase>,
    ui_hwnd: isize,
    glass_hwnd: isize,
    bar_phys: Option<PhysRect>,
    capture_phys: Option<PhysRect>,
    known_fullscreen: Vec<isize>,
}

impl YieldState {
    fn phase(&self) -> YieldPhase {
        self.phase.unwrap_or(YieldPhase::Visible)
    }

    fn apply_eval(
        &mut self,
        eval: FullscreenEval,
        bg_fullscreen: impl FnOnce(&mut Vec<isize>) -> bool,
    ) -> Option<bool> {
        let prev_yielded = self.phase().is_yielded();
        match eval {
            FullscreenEval::ActiveFullscreen {
                fg_raw,
                exclusive_d3d,
            } => {
                if fg_raw != 0 && !self.known_fullscreen.contains(&fg_raw) {
                    if self.known_fullscreen.len() >= 8 {
                        self.known_fullscreen.remove(0);
                    }
                    self.known_fullscreen.push(fg_raw);
                }
                self.phase = Some(YieldPhase::Yielded {
                    fg_hwnd: fg_raw,
                    exclusive_d3d,
                });
                (!prev_yielded).then_some(true)
            }
            FullscreenEval::DesktopVisible => {
                if !prev_yielded {
                    return None;
                }
                let defer_cloak = bg_fullscreen(&mut self.known_fullscreen);
                self.phase = Some(if defer_cloak {
                    YieldPhase::PendingUncloak
                } else {
                    YieldPhase::Visible
                });
                Some(defer_cloak)
            }
        }
    }
}

static COORDINATOR: OnceLock<Mutex<YieldState>> = OnceLock::new();
static IS_YIELDED: AtomicBool = AtomicBool::new(false);
static WATCHER_STARTED: AtomicBool = AtomicBool::new(false);

fn coordinator() -> &'static Mutex<YieldState> {
    COORDINATOR.get_or_init(|| Mutex::new(YieldState::default()))
}

fn lock_state() -> std::sync::MutexGuard<'static, YieldState> {
    coordinator().lock().unwrap_or_else(|e| e.into_inner())
}

fn set_windows_cloaked(ui_raw: isize, glass_raw: isize, cloaked: bool) {
    if cloaked {
        crate::win32::set_window_cloaked(ui_raw, true);
        crate::win32::set_window_cloaked(glass_raw, true);
    } else {
        crate::win32::set_window_cloaked(glass_raw, false);
        crate::win32::set_window_cloaked(ui_raw, false);
    }
}

pub fn is_fullscreen_hidden() -> bool {
    IS_YIELDED.load(Ordering::Acquire)
}

pub fn yield_phase() -> YieldPhase {
    lock_state().phase()
}

pub fn register_ui_hwnd(hwnd_raw: isize) {
    lock_state().ui_hwnd = hwnd_raw;
}

pub fn ui_hwnd_raw() -> isize {
    lock_state().ui_hwnd
}

pub fn register_glass_hwnd(hwnd_raw: isize) {
    lock_state().glass_hwnd = hwnd_raw;
}

pub fn register_bar_bands(bar_phys: PhysRect, capture_phys: PhysRect) {
    let mut st = lock_state();
    st.bar_phys = Some(bar_phys);
    st.capture_phys = Some(capture_phys);
}

fn registered_bar_bands() -> (Option<PhysRect>, Option<PhysRect>) {
    let st = lock_state();
    (st.bar_phys, st.capture_phys)
}

pub fn glass_hwnd_raw() -> isize {
    lock_state().glass_hwnd
}

pub fn finish_pending_uncloak() {
    let (ui_raw, glass_raw) = {
        let mut st = lock_state();
        if !matches!(st.phase(), YieldPhase::PendingUncloak) {
            return;
        }
        st.phase = Some(YieldPhase::Visible);
        (st.ui_hwnd, st.glass_hwnd)
    };
    set_windows_cloaked(ui_raw, glass_raw, false);
}

/// Uncloaks both bar windows while they are already parked strictly behind a
/// borderless/F11 fullscreen window (`fg_hwnd -> ui_hwnd -> glass_hwnd`), so
/// exiting F11 reveals the bar at 0ms like the native taskbar without pop-in.
pub fn uncloak_behind_fullscreen() {
    let (ui_raw, glass_raw) = {
        let st = lock_state();
        if !matches!(
            st.phase(),
            YieldPhase::Yielded {
                exclusive_d3d: false,
                ..
            }
        ) {
            return;
        }
        (st.ui_hwnd, st.glass_hwnd)
    };
    set_windows_cloaked(ui_raw, glass_raw, false);
}

pub fn set_fullscreen_hidden(hidden: bool) {
    let mut st = lock_state();
    if hidden {
        st.phase = Some(YieldPhase::Yielded {
            fg_hwnd: 0,
            exclusive_d3d: false,
        });
        IS_YIELDED.store(true, Ordering::Release);
    } else {
        st.phase = Some(YieldPhase::Visible);
        IS_YIELDED.store(false, Ordering::Release);
        set_windows_cloaked(st.ui_hwnd, st.glass_hwnd, false);
    }
}

/// Evaluates primary-monitor fullscreen state and coordinates instant Z-order yield / cloak.
pub fn sync_with_detector(detector: &FullscreenDetector) -> bool {
    if crate::glass::control::is_desktop_paused() {
        return is_fullscreen_hidden();
    }
    let eval = detector.evaluate_primary_fullscreen();
    let (ui_raw, glass_raw, notify, now_yielded) = {
        let mut st = lock_state();
        let prev_yielded = st.phase().is_yielded();
        let transition = st.apply_eval(eval, |known| {
            detector.has_background_fullscreen_locked(known, 0)
        });
        let now_yielded = st.phase().is_yielded();
        IS_YIELDED.store(now_yielded, Ordering::Release);

        if let Some(cloak) = transition {
            set_windows_cloaked(st.ui_hwnd, st.glass_hwnd, cloak);
            if !prev_yielded && now_yielded {
                log::debug!("Fullscreen yield state -> hidden");
            } else if prev_yielded && !now_yielded {
                log::debug!("Fullscreen yield state -> visible (defer_uncloak={})", cloak);
            }
        }
        (st.ui_hwnd, st.glass_hwnd, transition.is_some(), now_yielded)
    };

    if notify {
        post_sync_to_hwnd(ui_raw);
        if now_yielded {
            post_sync_to_hwnd(glass_raw);
        }
    }
    now_yielded
}

/// Requests `ui_hwnd` (and chained `glass_hwnd`) to re-synchronize Z-order with current
/// authoritative fullscreen state.
pub fn request_zorder_sync() {
    let ui_raw = lock_state().ui_hwnd;
    post_sync_to_hwnd(ui_raw);
}

#[cfg(target_os = "windows")]
fn post_sync_to_hwnd(hwnd_raw: isize) {
    if hwnd_raw != 0 {
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            let _ =
                unsafe { PostMessageW(Some(hwnd), WM_APP_FULLSCREEN_SYNC, WPARAM(0), LPARAM(0)) };
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn post_sync_to_hwnd(_hwnd_raw: isize) {}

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
static PREV_FG_TOUCHED_CAPTURE: AtomicBool = AtomicBool::new(false);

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

    if matches!(
        event,
        EVENT_OBJECT_SHOW | EVENT_OBJECT_HIDE | EVENT_OBJECT_CLOAKED | EVENT_OBJECT_UNCLOAKED
    ) {
        if is_fullscreen_hidden() {
            return;
        }
        if unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd {
            return;
        }
        if matches!(event, EVENT_OBJECT_HIDE | EVENT_OBJECT_CLOAKED) {
            crate::glass::control::notify_strip_stale();
            return;
        }
        let allow_cloaked = event == EVENT_OBJECT_SHOW;
        HOOK_DETECTOR.with(|detector| {
            let (overlaps_bar, touches_capture) =
                detector.classify_bar_intersection(hwnd, allow_cloaked);
            if overlaps_bar {
                crate::glass::control::notify_bar_overlap();
                crate::glass::control::request_capture_wake();
            } else if touches_capture {
                crate::glass::control::request_capture_wake();
            } else {
                crate::glass::control::notify_strip_stale();
            }
        });
        return;
    }

    if event == EVENT_OBJECT_LOCATIONCHANGE {
        let fg = unsafe { GetForegroundWindow() };
        if hwnd != fg {
            return;
        }
    }

    HOOK_DETECTOR.with(|detector| {
        let yielded = sync_with_detector(detector);
        match event {
            EVENT_SYSTEM_FOREGROUND => {
                // Allow cloaked windows on FOREGROUND so Electron/Chromium apps whose saved
                // position sits behind the bar start waking WGC in parallel with uncloaking.
                let (overlaps_bar, touches_capture) =
                    detector.classify_bar_intersection(hwnd, true);
                let prev_touched = PREV_FG_TOUCHED_CAPTURE.swap(touches_capture, Ordering::AcqRel);
                crate::glass::control::notify_foreground_window(overlaps_bar);
                crate::glass::control::notify_strip_stale();
                if !yielded {
                    // Wake WGC when the new foreground window touches the capture band, when
                    // the previous foreground window did (e.g. closing/minimizing a window
                    // behind the bar while focus shifts elsewhere), or when focus returns to
                    // the desktop shell (`Progman`/`WorkerW`).
                    let returned_to_desktop = {
                        let (cls, _) = crate::taskbar::flyout::window_text_and_class(hwnd);
                        matches!(cls.as_str(), "Progman" | "WorkerW")
                    };
                    if returned_to_desktop || touches_capture || prev_touched {
                        crate::glass::control::request_capture_wake();
                    }
                }
            }
            EVENT_OBJECT_LOCATIONCHANGE => {
                if !yielded {
                    let (overlaps_bar, touches_capture) =
                        detector.classify_bar_intersection(hwnd, false);
                    if overlaps_bar {
                        PREV_FG_TOUCHED_CAPTURE.store(true, Ordering::Release);
                        crate::glass::control::notify_bar_overlap();
                        crate::glass::control::request_capture_wake();
                    } else if touches_capture {
                        PREV_FG_TOUCHED_CAPTURE.store(true, Ordering::Release);
                        crate::glass::control::request_capture_wake();
                    }
                }
            }
            EVENT_SYSTEM_MINIMIZESTART => {
                crate::glass::control::notify_strip_stale();
                if !yielded {
                    crate::glass::control::request_capture_wake();
                }
            }
            EVENT_SYSTEM_MINIMIZEEND => {
                crate::glass::control::notify_strip_stale();
                if !yielded {
                    let (overlaps_bar, touches_capture) =
                        detector.classify_bar_intersection(hwnd, false);
                    if overlaps_bar {
                        crate::glass::control::notify_bar_overlap();
                    }
                    if touches_capture {
                        crate::glass::control::request_capture_wake();
                    }
                }
            }
            _ => {}
        }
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
                EVENT_OBJECT_SHOW,
                EVENT_OBJECT_HIDE,
                None,
                Some(win_event_proc),
                0,
                0,
                flags,
            ),
            SetWinEventHook(
                EVENT_OBJECT_CLOAKED,
                EVENT_OBJECT_UNCLOAKED,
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

pub(crate) fn rects_intersect(a: PhysRect, b: PhysRect) -> bool {
    a.right > b.left && a.left < b.right && a.bottom > b.top && a.top < b.bottom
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

    fn has_background_fullscreen_locked(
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

    /// Classifies how a visible external window intersects the taskbar on the primary monitor:
    /// returns `(overlaps_bar_body, touches_capture_band)`.
    /// - `overlaps_bar_body`: window extends behind the visible glass bar itself (`bar_phys`).
    /// - `touches_capture_band`: window enters the bar's backdrop capture/blur pad (`capture_phys`).
    #[cfg(target_os = "windows")]
    pub(crate) fn classify_bar_intersection(&self, hwnd: HWND, allow_cloaked: bool) -> (bool, bool) {
        unsafe {
            if !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
                || (!allow_cloaked && crate::taskbar::flyout::is_cloaked(hwnd))
            {
                return (false, false);
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == self.own_pid {
                return (false, false);
            }
            let mut rect = RECT::default();
            let got_dwm = DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut rect as *mut RECT as *mut _,
                std::mem::size_of::<RECT>() as u32,
            )
            .is_ok()
                && rect.right > rect.left
                && rect.bottom > rect.top;
            let got_bounds = got_dwm || GetWindowRect(hwnd, &mut rect).is_ok();
            if !got_bounds || rect.right <= rect.left || rect.bottom <= rect.top {
                return (false, false);
            }
            let win_rect = PhysRect {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            };
            let (bar_opt, cap_opt) = registered_bar_bands();
            let bar_rect = bar_opt.unwrap_or(PhysRect {
                left: self.primary_mon_rect.left,
                top: self.primary_mon_rect.bottom.saturating_sub(96),
                right: self.primary_mon_rect.right,
                bottom: self.primary_mon_rect.bottom,
            });
            let cap_rect = cap_opt.unwrap_or(PhysRect {
                left: self.primary_mon_rect.left,
                top: self.primary_mon_rect.bottom.saturating_sub(220),
                right: self.primary_mon_rect.right,
                bottom: self.primary_mon_rect.bottom,
            });
            let overlaps_bar = rects_intersect(win_rect, bar_rect);
            let touches_capture = overlaps_bar || rects_intersect(win_rect, cap_rect);
            (overlaps_bar, touches_capture)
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
        assert!(is_excluded_fullscreen_window(
            "XamlExplorerHostIslandWindow",
            "explorer.exe"
        ));
        assert!(is_excluded_fullscreen_window(
            "MultitaskingViewFrame",
            "explorer.exe"
        ));
        assert!(!is_excluded_fullscreen_window("MozillaWindowClass", "firefox.exe"));
    }

    #[test]
    fn yield_state_transitions_are_explicit_and_consistent() {
        let mut st = YieldState::default();
        assert_eq!(st.phase(), YieldPhase::Visible);

        // Entering borderless fullscreen cloaks immediately (`Some(true)`) so UI and glass
        // never tear across threads.
        let t1 = st.apply_eval(
            FullscreenEval::ActiveFullscreen {
                fg_raw: 0x1001,
                exclusive_d3d: false,
            },
            |_| false,
        );
        assert_eq!(t1, Some(true));
        assert_eq!(
            st.phase(),
            YieldPhase::Yielded {
                fg_hwnd: 0x1001,
                exclusive_d3d: false
            }
        );

        // Exiting F11 with no background fullscreen returns directly to `Visible` (`Some(false)`)
        // so the already-uncloaked bar behind `fg` appears at 0ms with zero pop-in.
        let t2 = st.apply_eval(FullscreenEval::DesktopVisible, |_| false);
        assert_eq!(t2, Some(false));
        assert_eq!(st.phase(), YieldPhase::Visible);

        // Alt+Tab over a background fullscreen app transitions to `PendingUncloak` (`Some(true)`).
        let _ = st.apply_eval(
            FullscreenEval::ActiveFullscreen {
                fg_raw: 0x1002,
                exclusive_d3d: false,
            },
            |_| false,
        );
        let t3 = st.apply_eval(FullscreenEval::DesktopVisible, |_| true);
        assert_eq!(t3, Some(true));
        assert_eq!(st.phase(), YieldPhase::PendingUncloak);
    }
}

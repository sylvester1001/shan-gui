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

mod detector;
mod watcher;

use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};

#[cfg(target_os = "windows")]
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::WindowsAndMessaging::{IsWindow, PostMessageW, WM_APP},
};

pub use detector::FullscreenDetector;
pub use watcher::spawn_fullscreen_watcher;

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
pub(super) struct YieldState {
    phase: Option<YieldPhase>,
    ui_hwnd: isize,
    glass_hwnd: isize,
    startup_pending: bool,
    startup_ui_ready: bool,
    startup_glass_ready: bool,
    pub(super) known_fullscreen: Vec<isize>,
}

impl YieldState {
    fn phase(&self) -> YieldPhase {
        self.phase.unwrap_or(YieldPhase::Visible)
    }

    fn try_finish_startup(&mut self) -> Option<(isize, isize)> {
        if !self.startup_pending || !self.startup_ui_ready || !self.startup_glass_ready {
            return None;
        }
        self.startup_pending = false;
        if self.phase().is_yielded() || matches!(self.phase(), YieldPhase::PendingUncloak) {
            return None;
        }
        Some((self.ui_hwnd, self.glass_hwnd))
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

fn coordinator() -> &'static Mutex<YieldState> {
    COORDINATOR.get_or_init(|| Mutex::new(YieldState::default()))
}

pub(super) fn lock_state() -> std::sync::MutexGuard<'static, YieldState> {
    coordinator().lock().unwrap_or_else(|e| e.into_inner())
}

fn set_windows_cloaked(ui_raw: isize, glass_raw: isize, cloaked: bool) {
    if cloaked {
        crate::win32::dwm::set_window_cloaked(ui_raw, true);
        crate::win32::dwm::set_window_cloaked(glass_raw, true);
    } else {
        crate::win32::dwm::set_window_cloaked(glass_raw, false);
        crate::win32::dwm::set_window_cloaked(ui_raw, false);
    }
}

pub fn is_fullscreen_hidden() -> bool {
    IS_YIELDED.load(Ordering::Acquire)
}

pub fn yield_phase() -> YieldPhase {
    lock_state().phase()
}

pub fn register_ui_hwnd(hwnd_raw: isize) {
    let mut st = lock_state();
    st.ui_hwnd = hwnd_raw;
    if st.startup_pending {
        crate::win32::dwm::set_window_cloaked(hwnd_raw, true);
    }
}

pub fn ui_hwnd_raw() -> isize {
    lock_state().ui_hwnd
}

pub fn register_glass_hwnd(hwnd_raw: isize) {
    let mut st = lock_state();
    st.glass_hwnd = hwnd_raw;
    if st.startup_pending {
        crate::win32::dwm::set_window_cloaked(hwnd_raw, true);
    }
}

pub fn glass_hwnd_raw() -> isize {
    lock_state().glass_hwnd
}

/// Cloaks the bar at startup so UI and glass reveal together on the same DWM VSync
/// once both have presented their first complete frame.
pub fn begin_startup_cloak(ui_hwnd_raw: isize) {
    let mut st = lock_state();
    st.ui_hwnd = ui_hwnd_raw;
    st.startup_pending = true;
    st.startup_ui_ready = false;
    st.startup_glass_ready = false;
    crate::win32::dwm::set_window_cloaked(ui_hwnd_raw, true);
    if st.glass_hwnd != 0 {
        crate::win32::dwm::set_window_cloaked(st.glass_hwnd, true);
    }
}

/// Signals that GPUI has presented its first complete bar frame (positioned, with initial icons).
pub fn mark_startup_ui_ready() {
    let reveal = {
        let mut st = lock_state();
        st.startup_ui_ready = true;
        st.try_finish_startup()
    };
    if let Some((ui_raw, glass_raw)) = reveal {
        set_windows_cloaked(ui_raw, glass_raw, false);
    }
}

/// Signals that D3D11 glass has presented and DWM-latched its first real backdrop frame.
pub fn mark_startup_glass_ready() {
    let reveal = {
        let mut st = lock_state();
        st.startup_glass_ready = true;
        st.try_finish_startup()
    };
    if let Some((ui_raw, glass_raw)) = reveal {
        set_windows_cloaked(ui_raw, glass_raw, false);
    }
}

/// Safety fallback timeout so startup can never remain cloaked if capture stalls.
pub fn force_finish_startup_uncloak() {
    let reveal = {
        let mut st = lock_state();
        if !st.startup_pending {
            return;
        }
        st.startup_ui_ready = true;
        st.startup_glass_ready = true;
        st.try_finish_startup()
    };
    if let Some((ui_raw, glass_raw)) = reveal {
        set_windows_cloaked(ui_raw, glass_raw, false);
    }
}

pub fn finish_pending_uncloak() {
    let (ui_raw, glass_raw) = {
        let mut st = lock_state();
        if !matches!(st.phase(), YieldPhase::PendingUncloak) {
            return;
        }
        st.phase = Some(YieldPhase::Visible);
        if st.startup_pending {
            return;
        }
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
        if st.startup_pending
            || !matches!(
                st.phase(),
                YieldPhase::Yielded {
                    exclusive_d3d: false,
                    ..
                }
            )
        {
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
        if !st.startup_pending {
            set_windows_cloaked(st.ui_hwnd, st.glass_hwnd, false);
        }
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
            if cloak || !st.startup_pending {
                set_windows_cloaked(st.ui_hwnd, st.glass_hwnd, cloak);
            }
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

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn startup_barrier_waits_for_both_sides_and_respects_fullscreen() {
        let mut st = YieldState::default();
        st.ui_hwnd = 0x10;
        st.glass_hwnd = 0x20;
        st.startup_pending = true;

        st.startup_ui_ready = true;
        assert_eq!(st.try_finish_startup(), None);
        assert!(st.startup_pending);

        st.startup_glass_ready = true;
        assert_eq!(st.try_finish_startup(), Some((0x10, 0x20)));
        assert!(!st.startup_pending);
        assert_eq!(st.try_finish_startup(), None);

        // If already yielded behind fullscreen at startup, clear pending without uncloaking.
        st.startup_pending = true;
        st.startup_ui_ready = true;
        st.startup_glass_ready = true;
        st.phase = Some(YieldPhase::Yielded {
            fg_hwnd: 0x99,
            exclusive_d3d: false,
        });
        assert_eq!(st.try_finish_startup(), None);
        assert!(!st.startup_pending);
    }
}

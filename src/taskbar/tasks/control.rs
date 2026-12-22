//! Activate / minimize task windows.
//!
//! Elevated windows go through the broker when it is listening. UAC stays on the
//! native taskbar button: the helper cannot drive a SYSTEM window. The UI calls
//! `AllowSetForegroundWindow(ASFW_ANY)` before a broker request so the helper is
//! allowed to take the foreground.

use std::collections::HashMap;
use std::sync::{
    Condvar, Mutex, OnceLock,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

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
use super::uac::{build_native_target, is_uac_hwnd_fast};
use super::win_util::is_own_process_window;

/// Safety-net deadline for UIPI silent drops: Win32 `ShowWindowAsync` / `SetForegroundWindow`
/// silently drop elevated/UAC calls without emitting any WinEvent, so fallback cannot wait
/// indefinitely on OS events alone. Normal clicks exit immediately on the WinEvent or on any
/// newer click for the same HWND.
const UIPI_SILENT_DROP_DEADLINE: Duration = Duration::from_millis(180);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FallbackWaitOutcome {
    /// A newer click arrived for this HWND; abort stale fallback immediately.
    Superseded,
    /// The window closed or reached its expected state (often woken early by WinEvent).
    Settled,
    /// Deadline elapsed with no superseding click and state still unreached.
    TimedOut,
}

#[derive(Default)]
struct FallbackCoordinatorState {
    epochs: HashMap<isize, u64>,
    state_event_seq: u64,
}

struct FallbackCoordinator {
    next_epoch: AtomicU64,
    pending_waiters: AtomicUsize,
    state: Mutex<FallbackCoordinatorState>,
    cv: Condvar,
}

impl FallbackCoordinator {
    fn new() -> Self {
        Self {
            next_epoch: AtomicU64::new(1),
            pending_waiters: AtomicUsize::new(0),
            state: Mutex::new(FallbackCoordinatorState::default()),
            cv: Condvar::new(),
        }
    }

    fn begin_action(&self, hwnd_raw: isize) -> u64 {
        let epoch = self.next_epoch.fetch_add(1, Ordering::Relaxed);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.epochs.len() >= 64 {
            st.epochs.retain(|&h, _| {
                h == hwnd_raw || unsafe { IsWindow(Some(HWND(h as *mut _))) }.as_bool()
            });
        }
        st.epochs.insert(hwnd_raw, epoch);
        if self.pending_waiters.load(Ordering::Acquire) > 0 {
            self.cv.notify_all();
        }
        epoch
    }

    fn notify_state_event(&self) {
        if self.pending_waiters.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.state_event_seq = st.state_event_seq.wrapping_add(1);
        self.cv.notify_all();
    }

    fn is_current(&self, hwnd_raw: isize, epoch: u64) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.epochs.get(&hwnd_raw).copied() == Some(epoch)
    }

    fn wait_until_settled(
        &self,
        hwnd_raw: isize,
        epoch: u64,
        deadline: Duration,
        mut is_settled: impl FnMut() -> bool,
    ) -> FallbackWaitOutcome {
        struct PendingGuard<'a>(&'a AtomicUsize);
        impl Drop for PendingGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Release);
            }
        }

        self.pending_waiters.fetch_add(1, Ordering::AcqRel);
        let _guard = PendingGuard(&self.pending_waiters);
        let end = Instant::now() + deadline;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.epochs.get(&hwnd_raw).copied() != Some(epoch) {
                return FallbackWaitOutcome::Superseded;
            }
            let seq = st.state_event_seq;
            drop(st);
            if is_settled() {
                return FallbackWaitOutcome::Settled;
            }
            let now = Instant::now();
            if now >= end {
                return if self.is_current(hwnd_raw, epoch) {
                    FallbackWaitOutcome::TimedOut
                } else {
                    FallbackWaitOutcome::Superseded
                };
            }
            st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.epochs.get(&hwnd_raw).copied() != Some(epoch) {
                return FallbackWaitOutcome::Superseded;
            }
            if st.state_event_seq != seq {
                continue;
            }
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                drop(st);
                if is_settled() {
                    return FallbackWaitOutcome::Settled;
                }
                return if self.is_current(hwnd_raw, epoch) {
                    FallbackWaitOutcome::TimedOut
                } else {
                    FallbackWaitOutcome::Superseded
                };
            }
            let (guard, _) = self
                .cv
                .wait_timeout(st, remaining)
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
    }
}

fn coordinator() -> &'static FallbackCoordinator {
    static COORD: OnceLock<FallbackCoordinator> = OnceLock::new();
    COORD.get_or_init(FallbackCoordinator::new)
}

/// Wakes any pending UIPI fallback waiter and requests an immediate background window resample
/// when Windows emits a foreground or minimize-transition WinEvent.
pub fn notify_window_state_event() {
    coordinator().notify_state_event();
    super::sampler::request_window_sample();
}

fn should_spawn_fallback(action: WindowAction, is_uac: bool, broker_available: bool) -> bool {
    has_fallback(action) && fallback_route(is_uac, broker_available) != FallbackRoute::None
}

fn window_state_reached(hwnd: HWND, expected: ExpectedState) -> bool {
    unsafe {
        match expected {
            ExpectedState::Foreground => !IsIconic(hwnd).as_bool() && GetForegroundWindow() == hwnd,
            ExpectedState::Minimized => IsIconic(hwnd).as_bool(),
        }
    }
}

fn direct_and_fallback(
    hwnd_raw: isize,
    action: WindowAction,
    epoch: u64,
    is_uac: bool,
    broker_available: bool,
) {
    let accepted = DirectController.perform(hwnd_raw, action);
    log::debug!("[broker-client] direct {action:?} hwnd={hwnd_raw:#x} accepted={accepted}");
    if accepted && should_spawn_fallback(action, is_uac, broker_available) {
        spawn_uipi_fallback(hwnd_raw, action, epoch);
    }
}

fn spawn_uipi_fallback(hwnd_raw: isize, action: WindowAction, epoch: u64) {
    let Some(expected) = action.expected_state() else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("uipi-fallback".into())
        .spawn(move || {
            let hwnd = HWND(hwnd_raw as *mut _);
            let outcome = coordinator().wait_until_settled(
                hwnd_raw,
                epoch,
                UIPI_SILENT_DROP_DEADLINE,
                || {
                    !unsafe { IsWindow(Some(hwnd)) }.as_bool()
                        || window_state_reached(hwnd, expected)
                },
            );
            if outcome != FallbackWaitOutcome::TimedOut {
                return;
            }
            if !coordinator().is_current(hwnd_raw, epoch)
                || !unsafe { IsWindow(Some(hwnd)) }.as_bool()
                || window_state_reached(hwnd, expected)
            {
                return;
            }
            let target = build_native_target(hwnd);
            let available = crate::broker::is_available();
            let fb = fallback_route(target.is_uac, available);
            log::debug!(
                "[uipi-fallback] hwnd={hwnd_raw:#x} action={action:?} expected={expected:?} uac={} broker={available}",
                target.is_uac
            );
            match fb {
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
                    crate::taskbar::shell::tray_probe::invoke_native_taskbar_window(target);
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

    let epoch = coordinator().begin_action(hwnd_raw);
    let is_uac = is_uac_hwnd_fast(hwnd);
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
                .spawn(move || {
                    if !coordinator().is_current(hwnd_raw, epoch) {
                        return;
                    }
                    match crate::broker::send(action, hwnd_raw) {
                        Ok(()) => {
                            log::debug!("[broker-client] delivered {action:?} hwnd={hwnd_raw:#x}")
                        }
                        Err(err) => {
                            log::warn!(
                                "[broker-client] {err}; direct fallback hwnd={hwnd_raw:#x} action={action:?}"
                            );
                            if coordinator().is_current(hwnd_raw, epoch) {
                                let avail_now = crate::broker::is_available();
                                direct_and_fallback(hwnd_raw, action, epoch, is_uac, avail_now);
                            }
                        }
                    }
                });
        }
        ImmediateRoute::Direct => direct_and_fallback(hwnd_raw, action, epoch, is_uac, available),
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
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::Duration;

    use super::{FallbackCoordinator, FallbackWaitOutcome, decide_action, should_spawn_fallback};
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

    #[test]
    fn fallback_is_skipped_when_no_route_is_available() {
        assert!(!should_spawn_fallback(WindowAction::Activate, false, false));
        assert!(!should_spawn_fallback(WindowAction::Minimize, false, false));
        assert!(should_spawn_fallback(WindowAction::Activate, false, true));
        assert!(should_spawn_fallback(WindowAction::Activate, true, false));
        assert!(!should_spawn_fallback(WindowAction::Close, true, true));
    }

    #[test]
    fn newer_click_cancels_pending_fallback_immediately() {
        let coord = Arc::new(FallbackCoordinator::new());
        let hwnd = 0x123456;
        let epoch1 = coord.begin_action(hwnd);
        let coord_bg = Arc::clone(&coord);
        let handle = std::thread::spawn(move || {
            coord_bg.wait_until_settled(hwnd, epoch1, Duration::from_secs(2), || false)
        });
        while coord.pending_waiters.load(Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }
        let _epoch2 = coord.begin_action(hwnd);
        assert_eq!(handle.join().unwrap(), FallbackWaitOutcome::Superseded);
    }

    #[test]
    fn state_event_wakes_and_settles_pending_fallback_early() {
        let coord = Arc::new(FallbackCoordinator::new());
        let hwnd = 0x654321;
        let epoch = coord.begin_action(hwnd);
        let reached = Arc::new(AtomicBool::new(false));
        let coord_bg = Arc::clone(&coord);
        let reached_bg = Arc::clone(&reached);
        let handle = std::thread::spawn(move || {
            coord_bg.wait_until_settled(hwnd, epoch, Duration::from_secs(2), || {
                reached_bg.load(Ordering::Acquire)
            })
        });
        while coord.pending_waiters.load(Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }
        reached.store(true, Ordering::Release);
        coord.notify_state_event();
        assert_eq!(handle.join().unwrap(), FallbackWaitOutcome::Settled);
    }
}

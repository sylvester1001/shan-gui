//! Cross-thread capture lifecycle signals between taskbar subsystems and the glass loop.
//!
//! Kept separate from [`super::bridge`] (which manages the menu glass plate) and uses a
//! [`Condvar`] instead of sleep-polling so launchers block for the exact few milliseconds
//! required for WGC to pause and flush its DWM buffers.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use super::bridge::wake_glass_loop;

struct YieldSync {
    state: Mutex<YieldState>,
    paused_cv: Condvar,
}

struct YieldState {
    wgc_active: bool,
    yield_until: Option<Instant>,
}

static WAKE_PENDING: AtomicBool = AtomicBool::new(false);
static FG_WINDOW_CHANGED: AtomicBool = AtomicBool::new(false);

static YIELD_SYNC: YieldSync = YieldSync {
    state: Mutex::new(YieldState {
        wgc_active: false,
        yield_until: None,
    }),
    paused_cv: Condvar::new(),
};

fn lock_state() -> std::sync::MutexGuard<'static, YieldState> {
    YIELD_SYNC.state.lock().unwrap_or_else(|err| err.into_inner())
}

/// Signals the glass loop that desktop geometry near the bar changed (e.g. a window moved
/// near the bar, or a maximized window minimized/closed to reveal the desktop).
pub fn request_capture_wake() {
    WAKE_PENDING.store(true, Ordering::Release);
    wake_glass_loop();
}

pub fn take_capture_wake() -> bool {
    WAKE_PENDING.swap(false, Ordering::AcqRel)
}

/// Signals that a top-level foreground window changed so an active launch-yield knows
/// the target window has materialized on screen.
pub fn notify_foreground_window() {
    FG_WINDOW_CHANGED.store(true, Ordering::Release);
    wake_glass_loop();
}

pub fn take_foreground_window() -> bool {
    FG_WINDOW_CHANGED.swap(false, Ordering::AcqRel)
}

/// Requests WGC to yield until at least `now + duration` and wakes the glass loop immediately.
pub fn request_launch_yield(duration: Duration) {
    let target = Instant::now() + duration;
    {
        let mut st = lock_state();
        st.yield_until = Some(st.yield_until.map_or(target, |prev| prev.max(target)));
    }
    wake_glass_loop();
}

/// Requests a WGC launch-yield and waits on a condition variable (up to `max_wait`, off the
/// UI thread) until the glass thread confirms WGC has paused and flushed its D3D11 context.
pub fn request_launch_yield_and_wait(duration: Duration, max_wait: Duration) {
    request_launch_yield(duration);
    let guard = lock_state();
    if !guard.wgc_active {
        return;
    }
    let _ = YIELD_SYNC
        .paused_cv
        .wait_timeout_while(guard, max_wait, |st| st.wgc_active);
}

/// Returns the active external launch-yield deadline if it lies in the future.
pub fn active_yield_deadline(now: Instant) -> Option<Instant> {
    let mut st = lock_state();
    match st.yield_until {
        Some(until) if until > now => Some(until),
        Some(_) => {
            st.yield_until = None;
            None
        }
        None => None,
    }
}

/// Updates whether the WGC session is currently holding live DWM buffers, waking any
/// launcher thread waiting on [`request_launch_yield_and_wait`] as soon as it becomes `false`.
pub fn set_wgc_active(active: bool) {
    let mut st = lock_state();
    st.wgc_active = active;
    if !active {
        YIELD_SYNC.paused_cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yield_wait_returns_immediately_when_wgc_inactive_and_wakes_on_pause() {
        set_wgc_active(false);
        let t0 = Instant::now();
        request_launch_yield_and_wait(Duration::from_millis(200), Duration::from_millis(80));
        assert!(t0.elapsed() < Duration::from_millis(20));
        assert!(active_yield_deadline(Instant::now()).is_some());

        set_wgc_active(true);
        let worker = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(10));
            set_wgc_active(false);
        });
        let t1 = Instant::now();
        request_launch_yield_and_wait(Duration::from_millis(200), Duration::from_millis(250));
        assert!(t1.elapsed() < Duration::from_millis(120));
        worker.join().unwrap();
    }
}

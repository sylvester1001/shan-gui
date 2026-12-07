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
static BAR_OVERLAP_PENDING: AtomicBool = AtomicBool::new(false);
static STRIP_STALE_PENDING: AtomicBool = AtomicBool::new(false);
static SESSION_LOCKED: AtomicBool = AtomicBool::new(false);
static SECURE_DESKTOP: AtomicBool = AtomicBool::new(false);
static SESSION_UNLOCK_PENDING: AtomicBool = AtomicBool::new(false);
static DESKTOP_SWITCH_PENDING: AtomicBool = AtomicBool::new(false);
static LAUNCH_YIELD_ENABLED: AtomicBool = AtomicBool::new(false);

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
/// the target window has materialized on screen. When `overlaps_bar` is true, the window
/// visibly covers the bar body itself and glass should refresh promptly.
pub fn notify_foreground_window(overlaps_bar: bool) {
    FG_WINDOW_CHANGED.store(true, Ordering::Release);
    if overlaps_bar {
        BAR_OVERLAP_PENDING.store(true, Ordering::Release);
    }
    wake_glass_loop();
}

pub fn take_foreground_window() -> bool {
    FG_WINDOW_CHANGED.swap(false, Ordering::AcqRel)
}

/// Signals that a visible external window now overlaps the bar's visual body.
pub fn notify_bar_overlap() {
    BAR_OVERLAP_PENDING.store(true, Ordering::Release);
    wake_glass_loop();
}

pub fn take_bar_overlap() -> bool {
    BAR_OVERLAP_PENDING.swap(false, Ordering::AcqRel)
}

/// Marks the cached bottom menu strip potentially out of date (e.g. a top-level window
/// or toast notification appeared, hid, or minimized while WGC was `Asleep`). Intentionally
/// does NOT wake the glass loop so idle power stays zero until the user interacts with the bar.
pub fn notify_strip_stale() {
    STRIP_STALE_PENDING.store(true, Ordering::Release);
}

pub fn take_strip_stale() -> bool {
    STRIP_STALE_PENDING.swap(false, Ordering::AcqRel)
}

/// Signals that the user session locked, disconnected, or entered suspend so WGC pauses
/// immediately and never captures lockscreen / LogonUI frames.
pub fn notify_session_lock() {
    SESSION_LOCKED.store(true, Ordering::Release);
    SESSION_UNLOCK_PENDING.store(false, Ordering::Release);
    DESKTOP_SWITCH_PENDING.store(false, Ordering::Release);
    wake_glass_loop();
}

/// Signals that the user session unlocked, reconnected, or resumed from suspend so WGC
/// cleanly restarts against the active Default desktop and discards stale lockscreen frames.
pub fn notify_session_unlock() {
    SESSION_LOCKED.store(false, Ordering::Release);
    SECURE_DESKTOP.store(false, Ordering::Release);
    DESKTOP_SWITCH_PENDING.store(false, Ordering::Release);
    SESSION_UNLOCK_PENDING.store(true, Ordering::Release);
    wake_glass_loop();
}

/// Signals that Windows switched away from the user desktop into the secure `Winlogon`
/// desktop (lock screen, UAC prompt, or Ctrl+Alt+Del) so WGC pauses before capturing any
/// black secure-desktop frames.
pub fn notify_secure_desktop_enter() {
    SECURE_DESKTOP.store(true, Ordering::Release);
    DESKTOP_SWITCH_PENDING.store(false, Ordering::Release);
    wake_glass_loop();
}

/// Signals that Windows returned to the accessible user desktop from a desktop switch.
pub fn notify_secure_desktop_exit() {
    SECURE_DESKTOP.store(false, Ordering::Release);
    if !SESSION_LOCKED.load(Ordering::Acquire) {
        DESKTOP_SWITCH_PENDING.store(true, Ordering::Release);
        wake_glass_loop();
    }
}

/// True while the user desktop is inaccessible (session locked/suspended or secure desktop active).
pub fn is_desktop_paused() -> bool {
    SESSION_LOCKED.load(Ordering::Acquire) || SECURE_DESKTOP.load(Ordering::Acquire)
}

pub fn take_session_unlock() -> bool {
    SESSION_UNLOCK_PENDING.swap(false, Ordering::AcqRel)
}

/// Signals a display change or user-desktop switch while unlocked so WGC recreates its session cleanly.
pub fn notify_desktop_switch() {
    if !is_desktop_paused() {
        DESKTOP_SWITCH_PENDING.store(true, Ordering::Release);
        wake_glass_loop();
    }
}

pub fn take_desktop_switch() -> bool {
    DESKTOP_SWITCH_PENDING.swap(false, Ordering::AcqRel)
}

/// Enables or disables launch-yield coordination based on GPU VRAM tier.
/// When disabled (`>= 7 GiB` VRAM), pinned-app launches skip the condvar pause/wait completely.
pub fn set_launch_yield_enabled(enabled: bool) {
    LAUNCH_YIELD_ENABLED.store(enabled, Ordering::Release);
    if !enabled {
        let mut st = lock_state();
        st.yield_until = None;
        YIELD_SYNC.paused_cv.notify_all();
    }
}

/// Requests WGC to yield until at least `now + duration` and wakes the glass loop immediately.
pub fn request_launch_yield(duration: Duration) {
    if !LAUNCH_YIELD_ENABLED.load(Ordering::Acquire) {
        return;
    }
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
    if !LAUNCH_YIELD_ENABLED.load(Ordering::Acquire) {
        return;
    }
    request_launch_yield(duration);
    let guard = lock_state();
    if !guard.wgc_active {
        return;
    }
    let _ = YIELD_SYNC
        .paused_cv
        .wait_timeout_while(guard, max_wait, |st| st.wgc_active);
}

/// Returns true when an explicit app-launch WGC yield deadline is pending in the future,
/// so active tab click FX does not delay pausing WGC for a launching app on low-VRAM GPUs.
pub fn has_launch_yield_pending(now: Instant) -> bool {
    if !LAUNCH_YIELD_ENABLED.load(Ordering::Acquire) {
        return false;
    }
    lock_state().yield_until.is_some_and(|until| until > now)
}

/// Consumes a pending external launch-yield deadline (one-shot) if it lies in the future,
/// so a later window appearance can shorten the active `Yield` window without the old
/// deadline overwriting it on the next loop tick.
pub fn take_launch_yield(now: Instant) -> Option<Instant> {
    let mut st = lock_state();
    st.yield_until.take().filter(|&until| until > now)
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
        set_launch_yield_enabled(false);
        set_wgc_active(true);
        let t_off = Instant::now();
        request_launch_yield_and_wait(Duration::from_millis(200), Duration::from_millis(80));
        assert!(t_off.elapsed() < Duration::from_millis(20));
        assert!(take_launch_yield(Instant::now()).is_none());

        set_launch_yield_enabled(true);
        set_wgc_active(false);
        let t0 = Instant::now();
        request_launch_yield_and_wait(Duration::from_millis(200), Duration::from_millis(80));
        assert!(t0.elapsed() < Duration::from_millis(20));
        assert!(has_launch_yield_pending(Instant::now()));
        // One-shot consumption: first call returns the deadline, second returns None.
        assert!(take_launch_yield(Instant::now()).is_some());
        assert!(!has_launch_yield_pending(Instant::now()));
        assert!(take_launch_yield(Instant::now()).is_none());

        set_wgc_active(true);
        let worker = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(10));
            set_wgc_active(false);
        });
        let t1 = Instant::now();
        request_launch_yield_and_wait(Duration::from_millis(200), Duration::from_millis(250));
        assert!(t1.elapsed() < Duration::from_millis(120));
        let _ = take_launch_yield(Instant::now());
        worker.join().unwrap();
    }

    #[test]
    fn session_lock_and_secure_desktop_pause_and_resume_cleanly() {
        notify_session_lock();
        assert!(is_desktop_paused());
        assert!(!take_session_unlock());

        let _ = take_desktop_switch();
        notify_desktop_switch();
        assert!(!take_desktop_switch());

        notify_session_unlock();
        assert!(!is_desktop_paused());
        assert!(take_session_unlock());
        assert!(!take_session_unlock());

        // Secure desktop entry (e.g. UAC / Win+L pre-lock) pauses without WTS_SESSION_LOCK.
        notify_secure_desktop_enter();
        assert!(is_desktop_paused());
        notify_secure_desktop_exit();
        assert!(!is_desktop_paused());
        assert!(take_desktop_switch());

        let _ = take_strip_stale();
        assert!(!take_strip_stale());
        notify_strip_stale();
        assert!(take_strip_stale());
        assert!(!take_strip_stale());
    }
}

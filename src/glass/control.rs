//! Cross-thread desktop/session pause signals between window/hook listeners and the glass loop.
//!
//! Covers session lock/unlock (`WTS_SESSION_LOCK`/`UNLOCK`, suspend/resume) and secure-desktop
//! transitions (`EVENT_SYSTEM_DESKTOPSWITCH` for UAC / Ctrl+Alt+Del / lock screen) so WGC pauses
//! cleanly while the user desktop is inaccessible and restarts cleanly on return.

use std::sync::atomic::{AtomicBool, Ordering};

use super::bridge::wake_glass_loop;

static SESSION_LOCKED: AtomicBool = AtomicBool::new(false);
static SECURE_DESKTOP: AtomicBool = AtomicBool::new(false);
static SESSION_UNLOCK_PENDING: AtomicBool = AtomicBool::new(false);
static DESKTOP_SWITCH_PENDING: AtomicBool = AtomicBool::new(false);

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
    crate::taskbar::tasks::request_window_sample();
    crate::taskbar::shell::shell_bar::notify_flyout_activity();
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
        crate::taskbar::tasks::request_window_sample();
        crate::taskbar::shell::shell_bar::notify_flyout_activity();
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

#[cfg(test)]
mod tests {
    use super::*;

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
    }
}

//! Fullscreen Z-order yield, OS session/desktop pause/resume, and post-resume settle gate
//! for the glass render loop.

use std::time::{Duration, Instant};

use windows::Win32::{
    Foundation::{HANDLE, HWND},
    Graphics::Dwm::DwmFlush,
    UI::WindowsAndMessaging::{
        DispatchMessageW, GW_HWNDNEXT, GetWindow, HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOPMOST,
        IsWindow, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW,
        QS_ALLINPUT, TranslateMessage, WM_QUIT,
    },
};

use crate::{
    glass::{
        blur::DualKawaseBlur,
        bridge,
        capture::{CaptureUpdate, DesktopCapture},
        control,
        d3d::{D3DGlassRenderer, GlassParamsCb},
        params::GlassParams,
        present_clean_backdrop,
    },
    taskbar::fullscreen::{self, FullscreenDetector, YieldPhase},
    win32::window::{has_topmost_style, set_window_zorder},
};

const FULLSCREEN_RESUME_SETTLE: Duration = Duration::from_millis(180);
/// Brief settle measured *after* WGC restarts on `WTS_SESSION_UNLOCK` / wake from suspend
/// so DWM's initial black / `LogonUI` transition frame is absorbed without flashing onto the bar.
const SESSION_UNLOCK_SETTLE: Duration = Duration::from_millis(180);
/// Brief settle measured *after* WGC restarts on `EVENT_SYSTEM_DESKTOPSWITCH` (UAC / virtual desktop).
const DESKTOP_SWITCH_SETTLE: Duration = Duration::from_millis(140);
/// Cooldown after a session-unlock WGC restart so the paired `EVENT_SYSTEM_DESKTOPSWITCH`
/// Windows emits alongside `WTS_SESSION_UNLOCK` does not trigger a duplicate 300ms restart.
const DESKTOP_SWITCH_DEDUP_WINDOW: Duration = Duration::from_millis(1_500);

fn is_below_ui(ui_hwnd: HWND, glass_hwnd: HWND) -> bool {
    let mut cur = unsafe { GetWindow(ui_hwnd, GW_HWNDNEXT) }.unwrap_or_default();
    while !cur.is_invalid() {
        if cur == glass_hwnd {
            return true;
        }
        cur = unsafe { GetWindow(cur, GW_HWNDNEXT) }.unwrap_or_default();
    }
    false
}

fn apply_glass_fullscreen_zorder(glass_hwnd: HWND, ui_hwnd: HWND, yield_to_fs: bool) {
    if yield_to_fs {
        set_window_zorder(glass_hwnd, HWND_NOTOPMOST);
        let anchor = if !has_topmost_style(ui_hwnd) {
            ui_hwnd
        } else {
            HWND_BOTTOM
        };
        set_window_zorder(glass_hwnd, anchor);
    } else if has_topmost_style(ui_hwnd) {
        // Insert directly below topmost `ui_hwnd` in a single atomic Z-order update
        // so `glass_hwnd` never flashes above `ui_hwnd` for one DWM frame.
        set_window_zorder(glass_hwnd, ui_hwnd);
        if !has_topmost_style(glass_hwnd) {
            set_window_zorder(glass_hwnd, HWND_TOPMOST);
            set_window_zorder(glass_hwnd, ui_hwnd);
        }
    } else {
        // Wait for `ui_hwnd` to become topmost first; its sync handler immediately
        // chains `WM_APP_FULLSCREEN_SYNC` back to `glass_hwnd`.
        fullscreen::request_zorder_sync();
    }
}

fn wait_idle_with_menu_event(wait_ms: u32) {
    let raw = bridge::menu_event_raw();
    let handles = [HANDLE(raw as *mut core::ffi::c_void)];
    let slice = (raw != 0).then_some(handles.as_slice());
    unsafe {
        let _ = MsgWaitForMultipleObjectsEx(slice, wait_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
    }
}

/// Coordinates WGC pause/restart across OS session lock, secure desktop (`Winlogon`),
/// suspend/resume, and display/desktop switches.
#[derive(Default)]
pub(super) struct SessionDesktopSync {
    was_paused: bool,
    last_restart: Option<Instant>,
}

impl SessionDesktopSync {
    /// Returns `true` when the user desktop is currently locked or on a secure desktop
    /// and the glass loop should stay idle until unlocked.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn sync(
        &mut self,
        fs_detector: &FullscreenDetector,
        capture: &mut DesktopCapture,
        renderer: &D3DGlassRenderer,
        blur: &mut DualKawaseBlur,
        cb: &mut GlassParamsCb,
        params: &GlassParams,
        scale: f32,
        resume_settle: &mut ResumeSettleGate,
    ) -> bool {
        if control::is_desktop_paused() {
            if !self.was_paused {
                self.was_paused = true;
                present_clean_backdrop(capture, renderer, blur, cb, params, scale, 32, true);
                if capture.is_wgc() {
                    // Use `flush()` (not `trim()`) so the DirectComposition swapchain stays
                    // resident across lock/unlock and never flashes black while waking.
                    capture.pause_keep_backdrop(|| renderer.flush());
                    log::debug!("[wgc] desktop locked/secure -> paused capture");
                }
            }
            wait_idle_with_menu_event(250);
            return true;
        }

        let session_unlocked = control::take_session_unlock() || self.was_paused;
        let raw_desktop_switch = control::take_desktop_switch();
        let desktop_switched = !session_unlocked
            && raw_desktop_switch
            && self
                .last_restart
                .is_none_or(|t| t.elapsed() >= DESKTOP_SWITCH_DEDUP_WINDOW);
        if !(session_unlocked || desktop_switched) {
            return false;
        }

        self.was_paused = false;
        // Re-sync fullscreen state immediately because `EVENT_SYSTEM_FOREGROUND` often
        // does not fire when unlocking back to the same foreground window.
        let _ = fullscreen::sync_with_detector(fs_detector);
        present_clean_backdrop(capture, renderer, blur, cb, params, scale, 16, false);

        let settle = if session_unlocked {
            SESSION_UNLOCK_SETTLE
        } else {
            DESKTOP_SWITCH_SETTLE
        };
        if capture.is_wgc() {
            let t0 = Instant::now();
            capture.force_restart_wgc();
            let post_restart = Instant::now();
            // Arm settle *after* `force_restart_wgc()` completes (~300ms) so transitional
            // black / `LogonUI` frames are absorbed instead of expiring mid-restart.
            resume_settle.arm(post_restart, settle);
            self.last_restart = Some(post_restart);
            let _ = control::take_desktop_switch();
            log::debug!(
                "[wgc] {} -> restarted capture (start_ms={}, settle_ms={})",
                if session_unlocked {
                    "session unlocked"
                } else {
                    "desktop switch"
                },
                t0.elapsed().as_millis(),
                settle.as_millis()
            );
        } else {
            let _ = capture.discard_stale_frames();
            let post_restart = Instant::now();
            resume_settle.arm(post_restart, settle);
            self.last_restart = Some(post_restart);
        }
        false
    }
}

/// Holds glass backdrop presentation briefly after exiting fullscreen so stale
/// WGC frames and browser/Electron F11 teardown black frames are drained
/// without flashing onto `glass_hwnd`.
#[derive(Default)]
pub(super) struct ResumeSettleGate {
    until: Option<Instant>,
    saw_frame: bool,
}

impl ResumeSettleGate {
    pub(super) fn arm(&mut self, now: Instant, duration: Duration) {
        self.until = Some(now + duration);
        self.saw_frame = false;
    }

    pub(super) fn clear(&mut self) {
        self.until = None;
        self.saw_frame = false;
    }

    pub(super) fn is_active(&self, now: Instant) -> bool {
        self.until.is_some_and(|deadline| now < deadline)
    }

    /// Advances the gate for one loop tick.
    /// Returns `(suppress_render, force_render_now)`.
    pub(super) fn step(&mut self, now: Instant, captured_frame: bool) -> (bool, bool) {
        let Some(deadline) = self.until else {
            return (false, false);
        };
        if captured_frame {
            self.saw_frame = true;
        }
        if now < deadline {
            (true, false)
        } else {
            let force = self.saw_frame;
            self.clear();
            (false, force)
        }
    }
}

pub(super) struct GlassYieldController {
    pub(super) was_paused: bool,
    pending_behind_uncloak_since: Option<Instant>,
    behind_uncloak_nudged: bool,
    dirty_from_bg_fullscreen: bool,
    last_clean_snap: Instant,
    awaiting_uncloak_since: Option<Instant>,
    last_z_check: Instant,
    pub(super) resume_settle: ResumeSettleGate,
}

impl GlassYieldController {
    pub(super) fn new() -> Self {
        let now = Instant::now();
        Self {
            was_paused: false,
            pending_behind_uncloak_since: None,
            behind_uncloak_nudged: false,
            dirty_from_bg_fullscreen: false,
            last_clean_snap: now - Duration::from_secs(1),
            awaiting_uncloak_since: None,
            last_z_check: now,
            resume_settle: ResumeSettleGate::default(),
        }
    }

    pub(super) fn is_awaiting_uncloak(&self) -> bool {
        self.awaiting_uncloak_since.is_some()
    }

    pub(super) fn pump_messages(&self, glass_hwnd: HWND, ui_hwnd: HWND) -> bool {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                return false;
            }
            if msg.message == fullscreen::WM_APP_FULLSCREEN_SYNC {
                apply_glass_fullscreen_zorder(
                    glass_hwnd,
                    ui_hwnd,
                    fullscreen::is_fullscreen_hidden(),
                );
                continue;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        unsafe { IsWindow(Some(ui_hwnd)) }.as_bool()
    }

    /// Synchronizes pause/resume transitions with `fullscreen::yield_phase()`.
    /// Returns `true` when the glass loop should stay idle (`paused`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn sync_phase(
        &mut self,
        glass_hwnd: HWND,
        ui_hwnd: HWND,
        fs_detector: &FullscreenDetector,
        capture: &mut DesktopCapture,
        renderer: &D3DGlassRenderer,
        blur: &mut DualKawaseBlur,
        cb: &mut GlassParamsCb,
        params: &GlassParams,
        scale: f32,
    ) -> bool {
        let phase = fullscreen::yield_phase();
        let paused = phase.is_yielded();
        if paused && !self.was_paused {
            self.was_paused = true;
            self.awaiting_uncloak_since = None;
            self.resume_settle.clear();
            apply_glass_fullscreen_zorder(glass_hwnd, ui_hwnd, true);
            if let YieldPhase::Yielded {
                fg_hwnd,
                exclusive_d3d,
            } = phase
            {
                self.pending_behind_uncloak_since = (!exclusive_d3d).then(Instant::now);
                self.behind_uncloak_nudged = false;
                // Restore a lagged clean pre-fullscreen desktop backdrop while cloaked
                // so exiting fullscreen reveals clean desktop glass at 0ms.
                if !fs_detector.has_background_fullscreen_excluding(fg_hwnd) {
                    present_clean_backdrop(
                        capture,
                        renderer,
                        blur,
                        cb,
                        params,
                        scale,
                        if exclusive_d3d { 0 } else { 32 },
                        !exclusive_d3d,
                    );
                    self.dirty_from_bg_fullscreen = false;
                }
                if exclusive_d3d {
                    capture.pause();
                }
                crate::diag::trace("glass", || {
                    format!("fs_enter fg={fg_hwnd:#x} exclusive_d3d={exclusive_d3d}")
                });
            }
            log::debug!("Paused glass render & lowered Z-order for fullscreen");
        } else if !paused && self.was_paused {
            self.was_paused = false;
            self.pending_behind_uncloak_since = None;
            self.behind_uncloak_nudged = false;
            let discarded = capture.discard_stale_frames();
            if matches!(phase, YieldPhase::PendingUncloak) {
                self.awaiting_uncloak_since = Some(Instant::now());
                self.dirty_from_bg_fullscreen = true;
                self.resume_settle.clear();
            } else {
                self.awaiting_uncloak_since = None;
                self.resume_settle
                    .arm(Instant::now(), FULLSCREEN_RESUME_SETTLE);
            }
            apply_glass_fullscreen_zorder(glass_hwnd, ui_hwnd, false);
            self.last_z_check = Instant::now();
            crate::diag::trace("glass", || {
                format!(
                    "fs_resume phase={phase:?} discarded_stale={discarded} settle_ms={}",
                    if self.resume_settle.is_active(Instant::now()) {
                        FULLSCREEN_RESUME_SETTLE.as_millis()
                    } else {
                        0
                    }
                )
            });
            log::debug!("Restored glass Z-order after fullscreen");
        }
        if paused {
            if let Some(started) = self.pending_behind_uncloak_since {
                if !has_topmost_style(ui_hwnd) {
                    // Now that `ui_hwnd` is parked behind `fg_hwnd`, anchor `glass_hwnd` directly
                    // behind `ui_hwnd` and uncloak both invisibly behind `fg_hwnd` so exiting F11
                    // reveals the bar at 0ms like the native taskbar with zero pop-in.
                    apply_glass_fullscreen_zorder(glass_hwnd, ui_hwnd, true);
                    let _ = unsafe { DwmFlush() };
                    fullscreen::uncloak_behind_fullscreen();
                    self.pending_behind_uncloak_since = None;
                    crate::diag::trace("glass", || {
                        format!(
                            "fs_parked_uncloaked ms={} below_ui={}",
                            started.elapsed().as_millis(),
                            is_below_ui(ui_hwnd, glass_hwnd)
                        )
                    });
                } else {
                    let elapsed = started.elapsed();
                    if elapsed >= Duration::from_millis(500) {
                        self.pending_behind_uncloak_since = None;
                    } else if elapsed >= Duration::from_millis(100) && !self.behind_uncloak_nudged {
                        self.behind_uncloak_nudged = true;
                        fullscreen::request_zorder_sync();
                    }
                }
            }
            let wait_ms = if self.pending_behind_uncloak_since.is_some() {
                16
            } else {
                200
            };
            unsafe {
                let _ =
                    MsgWaitForMultipleObjectsEx(None, wait_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
        }
        paused
    }

    pub(super) fn maintain_zorder(&mut self, glass_hwnd: HWND, ui_hwnd: HWND) {
        if self.awaiting_uncloak_since.is_some()
            || self.last_z_check.elapsed() < Duration::from_millis(350)
        {
            return;
        }
        self.last_z_check = Instant::now();
        if !has_topmost_style(ui_hwnd) {
            fullscreen::request_zorder_sync();
        } else if !has_topmost_style(glass_hwnd) || !is_below_ui(ui_hwnd, glass_hwnd) {
            apply_glass_fullscreen_zorder(glass_hwnd, ui_hwnd, false);
        }
    }

    pub(super) fn track_backdrop_cleanliness(
        &mut self,
        capture: &mut DesktopCapture,
        fs_detector: &FullscreenDetector,
        cap: CaptureUpdate,
    ) {
        if !(cap.has_frame && cap.bar_updated) {
            return;
        }
        if fs_detector.has_background_fullscreen_excluding(0) {
            self.dirty_from_bg_fullscreen = true;
        } else {
            self.dirty_from_bg_fullscreen = false;
            if self.last_clean_snap.elapsed() >= Duration::from_millis(300) {
                capture.snapshot_clean_backdrop();
                self.last_clean_snap = Instant::now();
            }
        }
    }

    pub(super) fn finish_uncloak_if_ready(
        &mut self,
        glass_hwnd: HWND,
        ui_hwnd: HWND,
        freshly_rendered: bool,
    ) {
        let Some(started) = self.awaiting_uncloak_since else {
            return;
        };
        if !freshly_rendered && started.elapsed() < Duration::from_millis(160) {
            return;
        }
        if freshly_rendered {
            let _ = unsafe { DwmFlush() };
        }
        if !has_topmost_style(ui_hwnd) {
            fullscreen::request_zorder_sync();
        } else if !has_topmost_style(glass_hwnd) || !is_below_ui(ui_hwnd, glass_hwnd) {
            apply_glass_fullscreen_zorder(glass_hwnd, ui_hwnd, false);
        }
        self.awaiting_uncloak_since = None;
        fullscreen::finish_pending_uncloak();
        self.last_z_check = Instant::now();
        log::debug!(
            "Uncloaked bar after {}ms (fresh_frame={})",
            started.elapsed().as_millis(),
            freshly_rendered
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_settle_gate_suppresses_teardown_frames_then_flushes_once() {
        let t0 = Instant::now();
        let mut gate = ResumeSettleGate::default();
        assert_eq!(gate.step(t0, true), (false, false));

        gate.arm(t0, Duration::from_millis(120));
        assert!(gate.is_active(t0 + Duration::from_millis(10)));
        // Teardown black frame at 10ms is absorbed without rendering.
        assert_eq!(
            gate.step(t0 + Duration::from_millis(10), true),
            (true, false)
        );
        // Clean desktop frame at 50ms updates backdrop_sharp but waits for settle end.
        assert_eq!(
            gate.step(t0 + Duration::from_millis(50), true),
            (true, false)
        );
        // Once settled at 120ms, even with no brand-new frame, forces one clean render.
        assert_eq!(
            gate.step(t0 + Duration::from_millis(120), false),
            (false, true)
        );
        assert!(!gate.is_active(t0 + Duration::from_millis(120)));
        // Subsequent ticks behave normally.
        assert_eq!(
            gate.step(t0 + Duration::from_millis(140), false),
            (false, false)
        );

        // If zero frames arrived during the settle window, no redundant render is forced.
        gate.arm(t0, Duration::from_millis(120));
        assert_eq!(
            gate.step(t0 + Duration::from_millis(60), false),
            (true, false)
        );
        assert_eq!(
            gate.step(t0 + Duration::from_millis(120), false),
            (false, false)
        );
    }
}

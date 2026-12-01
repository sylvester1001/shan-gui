//! Pure deterministic state machine for WGC's `Live / Asleep / Yield` capture lifecycle.
//!
//! Kept free of Win32/D3D11 calls so transition timing, window-settle recovery, and
//! idle sleep rules remain easy to reason about and unit-test deterministically.

use std::time::{Duration, Instant};

/// Wait 5s of static bar pixels before pausing WGC into `Asleep` so normal desktop
/// interaction does not thrash 4K WGC session teardown/recreation (`~130ms` DWM alloc).
const IDLE_SLEEP: Duration = Duration::from_millis(5_000);
pub(crate) const INITIAL_LAUNCH_YIELD: Duration = Duration::from_millis(2_200);
const POST_WINDOW_SETTLE: Duration = Duration::from_millis(1_200);
const CHILD_SPAWN_EXTEND: Duration = Duration::from_millis(1_500);
const MAX_LAUNCH_YIELD: Duration = Duration::from_millis(6_000);
/// Dedicated VRAM threshold below which `Yield` protection is enabled automatically.
/// `7 GiB` cleanly separates 8 GB+ discrete GPUs (DXGI reports ~7.8–7.99 GiB after driver
/// reservation) from <= 6 GB GPUs and iGPUs without any GPU name heuristics.
const LAUNCH_YIELD_VRAM_THRESHOLD_BYTES: u64 = 7 * 1024 * 1024 * 1024;

/// Resolves whether WGC launch-yield protection should be active for this GPU, honoring an
/// optional `SHAN_GUI_LAUNCH_YIELD` (`0`/`1`/`true`/`false`/`on`/`off`) override.
pub(crate) fn resolve_launch_yield_enabled(
    dedicated_vram_bytes: u64,
    env_override: Option<&str>,
) -> bool {
    if let Some(raw) = env_override.map(str::trim) {
        if raw == "0" || raw.eq_ignore_ascii_case("false") || raw.eq_ignore_ascii_case("off") {
            return false;
        }
        if raw == "1" || raw.eq_ignore_ascii_case("true") || raw.eq_ignore_ascii_case("on") {
            return true;
        }
    }
    dedicated_vram_bytes < LAUNCH_YIELD_VRAM_THRESHOLD_BYTES
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureMode {
    Live,
    Asleep,
    Yield {
        until: Instant,
        max_until: Instant,
        saw_window: bool,
        resume_live: bool,
    },
}

impl CaptureMode {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Live => "Live",
            Self::Asleep => "Asleep",
            Self::Yield { .. } => "Yield",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LifecycleAction {
    None,
    PauseToAsleep,
    PauseToYield,
    ResumeToLive,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct LifecycleInputs {
    pub external_yield_until: Option<Instant>,
    pub new_gui_process: bool,
    pub foreground_window_changed: bool,
    pub bar_overlap: bool,
    pub menu_active: bool,
    pub wake_signal: bool,
    pub fx_active: bool,
    pub has_frame: bool,
}

pub(crate) struct WgcLifecycle {
    mode: CaptureMode,
    last_bar_change: Instant,
    launch_yield_enabled: bool,
}

impl WgcLifecycle {
    #[cfg(test)]
    pub(crate) fn new(now: Instant) -> Self {
        Self::with_launch_yield(now, true)
    }

    pub(crate) fn with_launch_yield(now: Instant, launch_yield_enabled: bool) -> Self {
        Self {
            mode: CaptureMode::Live,
            last_bar_change: now,
            launch_yield_enabled,
        }
    }

    pub(crate) fn mode(&self) -> CaptureMode {
        self.mode
    }

    pub(crate) fn is_live(&self) -> bool {
        matches!(self.mode, CaptureMode::Live)
    }

    pub(crate) fn observe_bar_change(&mut self, now: Instant) {
        self.last_bar_change = now;
    }

    pub(crate) fn force_live(&mut self, now: Instant) -> bool {
        let was_live = self.is_live();
        self.mode = CaptureMode::Live;
        self.last_bar_change = now;
        !was_live
    }

    pub(crate) fn step(&mut self, now: Instant, inp: LifecycleInputs) -> LifecycleAction {
        // An open glass menu or a visible window directly behind the bar body always
        // requires live capture immediately (`WgcSession::start` itself takes ~280-320ms).
        let immediate_live = inp.menu_active || inp.bar_overlap;
        let allow_yield = self.launch_yield_enabled;
        match self.mode {
            CaptureMode::Live => {
                if immediate_live {
                    self.last_bar_change = now;
                    LifecycleAction::None
                } else if allow_yield && (inp.external_yield_until.is_some() || inp.new_gui_process)
                {
                    let max_until = now + MAX_LAUNCH_YIELD;
                    let base = now + INITIAL_LAUNCH_YIELD;
                    let mut target = inp
                        .external_yield_until
                        .map_or(base, |ext| ext.max(base))
                        .min(max_until);
                    if inp.foreground_window_changed {
                        target = target.min((now + POST_WINDOW_SETTLE).min(max_until));
                    }
                    self.mode = CaptureMode::Yield {
                        until: target,
                        max_until,
                        saw_window: inp.foreground_window_changed,
                        resume_live: true,
                    };
                    LifecycleAction::PauseToYield
                } else if inp.has_frame
                    && !inp.fx_active
                    && now.saturating_duration_since(self.last_bar_change) >= IDLE_SLEEP
                {
                    self.mode = CaptureMode::Asleep;
                    LifecycleAction::PauseToAsleep
                } else {
                    LifecycleAction::None
                }
            }
            CaptureMode::Asleep => {
                if immediate_live {
                    self.mode = CaptureMode::Live;
                    self.last_bar_change = now;
                    LifecycleAction::ResumeToLive
                } else if allow_yield && inp.external_yield_until.is_some() {
                    let ext = inp.external_yield_until.unwrap();
                    let max_until = now + MAX_LAUNCH_YIELD;
                    let mut until = ext.min(max_until);
                    if inp.foreground_window_changed {
                        until = until.min((now + POST_WINDOW_SETTLE).min(max_until));
                    }
                    self.mode = CaptureMode::Yield {
                        until,
                        max_until,
                        saw_window: inp.foreground_window_changed,
                        resume_live: inp.wake_signal,
                    };
                    LifecycleAction::None
                } else if allow_yield && inp.new_gui_process {
                    let max_until = now + MAX_LAUNCH_YIELD;
                    let until = if inp.foreground_window_changed {
                        (now + POST_WINDOW_SETTLE).min(max_until)
                    } else {
                        (now + INITIAL_LAUNCH_YIELD).min(max_until)
                    };
                    self.mode = CaptureMode::Yield {
                        until,
                        max_until,
                        saw_window: inp.foreground_window_changed,
                        resume_live: true,
                    };
                    LifecycleAction::None
                } else if inp.wake_signal {
                    self.mode = CaptureMode::Live;
                    self.last_bar_change = now;
                    LifecycleAction::ResumeToLive
                } else {
                    LifecycleAction::None
                }
            }
            CaptureMode::Yield {
                mut until,
                max_until,
                mut saw_window,
                mut resume_live,
            } => {
                if immediate_live {
                    self.mode = CaptureMode::Live;
                    self.last_bar_change = now;
                    return LifecycleAction::ResumeToLive;
                }
                // Never discard a bar-band wake signal during Yield: once the launch yield
                // completes, WGC must resume to refresh the changed backdrop behind the bar.
                if inp.wake_signal {
                    resume_live = true;
                }
                if let Some(ext) = inp.external_yield_until {
                    until = until.max(ext.min(max_until));
                    saw_window = false;
                }
                if inp.foreground_window_changed && !saw_window {
                    // Once the newly launched app's window materializes, switch from the initial
                    // launch grace window to a post-window settle window so fast apps recover
                    // promptly while slow apps push past their initial workspace render.
                    saw_window = true;
                    until = until.min((now + POST_WINDOW_SETTLE).min(max_until));
                }
                if inp.new_gui_process {
                    until = until.max((now + CHILD_SPAWN_EXTEND).min(max_until));
                }
                if now >= until {
                    if resume_live {
                        self.mode = CaptureMode::Live;
                        self.last_bar_change = now;
                        LifecycleAction::ResumeToLive
                    } else {
                        self.mode = CaptureMode::Asleep;
                        LifecycleAction::None
                    }
                } else {
                    self.mode = CaptureMode::Yield {
                        until,
                        max_until,
                        saw_window,
                        resume_live,
                    };
                    LifecycleAction::None
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_inputs() -> LifecycleInputs {
        LifecycleInputs {
            external_yield_until: None,
            new_gui_process: false,
            foreground_window_changed: false,
            bar_overlap: false,
            menu_active: false,
            wake_signal: false,
            fx_active: false,
            has_frame: true,
        }
    }

    #[test]
    fn sleeps_on_static_desktop_and_stays_live_for_live_wallpaper() {
        let t0 = Instant::now();
        let mut lc = WgcLifecycle::new(t0);
        assert_eq!(lc.mode(), CaptureMode::Live);

        lc.observe_bar_change(t0 + Duration::from_millis(500));
        assert_eq!(
            lc.step(t0 + IDLE_SLEEP + Duration::from_millis(300), base_inputs()),
            LifecycleAction::None
        );
        assert_eq!(lc.mode(), CaptureMode::Live);

        assert_eq!(
            lc.step(t0 + IDLE_SLEEP + Duration::from_millis(500), base_inputs()),
            LifecycleAction::PauseToAsleep
        );
        assert_eq!(lc.mode(), CaptureMode::Asleep);

        let mut wake = base_inputs();
        wake.wake_signal = true;
        assert_eq!(
            lc.step(t0 + IDLE_SLEEP + Duration::from_millis(1_500), wake),
            LifecycleAction::ResumeToLive
        );
        assert_eq!(lc.mode(), CaptureMode::Live);
    }

    #[test]
    fn fast_app_window_appearance_recovers_after_post_window_settle() {
        let t0 = Instant::now();
        let mut lc = WgcLifecycle::new(t0);

        let mut launch = base_inputs();
        launch.external_yield_until = Some(t0 + INITIAL_LAUNCH_YIELD);
        assert_eq!(lc.step(t0, launch), LifecycleAction::PauseToYield);

        // Fast app creates its window at +200ms -> deadline resets to 200ms + 1200ms = 1400ms.
        let mut win_up = base_inputs();
        win_up.foreground_window_changed = true;
        assert_eq!(
            lc.step(t0 + Duration::from_millis(200), win_up),
            LifecycleAction::None
        );
        assert_eq!(
            lc.step(t0 + Duration::from_millis(1_300), base_inputs()),
            LifecycleAction::None
        );
        assert_eq!(
            lc.step(t0 + Duration::from_millis(1_400), base_inputs()),
            LifecycleAction::ResumeToLive
        );
    }

    #[test]
    fn bar_overlapping_window_recovers_immediately_even_from_asleep_launch() {
        let t0 = Instant::now();
        let mut lc = WgcLifecycle::new(t0);
        let asleep_at = t0 + IDLE_SLEEP;
        assert_eq!(lc.step(asleep_at, base_inputs()), LifecycleAction::PauseToAsleep);

        // Bar-launch from static desktop (Asleep) enters Yield.
        let launch_at = asleep_at + Duration::from_millis(100);
        let mut bar_launch = base_inputs();
        bar_launch.external_yield_until = Some(launch_at + INITIAL_LAUNCH_YIELD);
        assert_eq!(lc.step(launch_at, bar_launch), LifecycleAction::None);

        // App window opens behind the bar at +200ms -> resumes WGC immediately.
        let mut overlap = base_inputs();
        overlap.foreground_window_changed = true;
        overlap.bar_overlap = true;
        overlap.wake_signal = true;
        assert_eq!(
            lc.step(launch_at + Duration::from_millis(200), overlap),
            LifecycleAction::ResumeToLive
        );
        assert_eq!(lc.mode(), CaptureMode::Live);
    }

    #[test]
    fn external_launch_already_behind_bar_while_asleep_resumes_immediately() {
        let t0 = Instant::now();
        let mut lc = WgcLifecycle::new(t0);
        let asleep_at = t0 + IDLE_SLEEP;
        assert_eq!(lc.step(asleep_at, base_inputs()), LifecycleAction::PauseToAsleep);

        let mut ext_behind_bar = base_inputs();
        ext_behind_bar.new_gui_process = true;
        ext_behind_bar.foreground_window_changed = true;
        ext_behind_bar.bar_overlap = true;
        ext_behind_bar.wake_signal = true;
        assert_eq!(
            lc.step(asleep_at + Duration::from_millis(500), ext_behind_bar),
            LifecycleAction::ResumeToLive
        );
        assert_eq!(lc.mode(), CaptureMode::Live);
    }

    #[test]
    fn heavy_app_child_spawns_extend_yield_when_not_overlapping_bar() {
        let t0 = Instant::now();
        let mut lc = WgcLifecycle::new(t0);

        let mut spawn = base_inputs();
        spawn.new_gui_process = true;
        assert_eq!(lc.step(t0, spawn), LifecycleAction::PauseToYield);

        // Non-overlapping wake_signal during Yield is remembered without ending Yield early.
        let mut loc = base_inputs();
        loc.wake_signal = true;
        assert_eq!(
            lc.step(t0 + Duration::from_millis(500), loc),
            LifecycleAction::None
        );

        // Child GPU/worker spawns at +1500ms and +2800ms extend Yield past initial render.
        assert_eq!(
            lc.step(t0 + Duration::from_millis(1_500), spawn),
            LifecycleAction::None
        );
        assert_eq!(
            lc.step(t0 + Duration::from_millis(2_800), spawn),
            LifecycleAction::None
        );
        assert_eq!(
            lc.step(t0 + Duration::from_millis(4_200), base_inputs()),
            LifecycleAction::None
        );
        assert_eq!(
            lc.step(t0 + Duration::from_millis(4_300), base_inputs()),
            LifecycleAction::ResumeToLive
        );
    }

    #[test]
    fn asleep_bar_launch_stays_asleep_when_nothing_touches_bar_and_menu_overrides_yield() {
        let t0 = Instant::now();
        let mut lc = WgcLifecycle::new(t0);
        let asleep_at = t0 + IDLE_SLEEP;
        assert_eq!(lc.step(asleep_at, base_inputs()), LifecycleAction::PauseToAsleep);

        let launch_at = asleep_at + Duration::from_millis(500);
        let mut bar_launch = base_inputs();
        bar_launch.external_yield_until = Some(launch_at + INITIAL_LAUNCH_YIELD);
        assert_eq!(lc.step(launch_at, bar_launch), LifecycleAction::None);
        assert_eq!(
            lc.step(launch_at + INITIAL_LAUNCH_YIELD, base_inputs()),
            LifecycleAction::None
        );
        assert_eq!(lc.mode(), CaptureMode::Asleep);

        let ext_at = launch_at + INITIAL_LAUNCH_YIELD + Duration::from_millis(800);
        let mut ext_gui = base_inputs();
        ext_gui.new_gui_process = true;
        assert_eq!(lc.step(ext_at, ext_gui), LifecycleAction::None);
        let mut menu = base_inputs();
        menu.menu_active = true;
        assert_eq!(
            lc.step(ext_at + Duration::from_millis(100), menu),
            LifecycleAction::ResumeToLive
        );
        assert_eq!(lc.mode(), CaptureMode::Live);
    }

    #[test]
    fn vram_threshold_gates_launch_yield_cleanly_and_honors_env_override() {
        const GIB: u64 = 1024 * 1024 * 1024;
        // iGPU / 4 GB (RX 550) / 6 GB (RTX 2060) enable launch-yield protection.
        assert!(resolve_launch_yield_enabled(512 * 1024 * 1024, None));
        assert!(resolve_launch_yield_enabled(4 * GIB, None));
        assert!(resolve_launch_yield_enabled(6 * GIB, None));
        // 8 GB discrete GPUs (DXGI reports ~7.8 GiB) and above run pure Live/Asleep.
        assert!(!resolve_launch_yield_enabled(7 * GIB + 800 * 1024 * 1024, None));
        assert!(!resolve_launch_yield_enabled(24 * GIB, None));

        // Explicit env overrides win regardless of VRAM.
        assert!(!resolve_launch_yield_enabled(4 * GIB, Some("0")));
        assert!(!resolve_launch_yield_enabled(4 * GIB, Some("off")));
        assert!(resolve_launch_yield_enabled(24 * GIB, Some("1")));
        assert!(resolve_launch_yield_enabled(24 * GIB, Some("true")));
    }

    #[test]
    fn disabled_launch_yield_stays_pure_live_asleep_without_pausing_on_launch() {
        let t0 = Instant::now();
        let mut lc = WgcLifecycle::with_launch_yield(t0, false);

        let mut launch = base_inputs();
        launch.external_yield_until = Some(t0 + INITIAL_LAUNCH_YIELD);
        launch.new_gui_process = true;
        assert_eq!(lc.step(t0, launch), LifecycleAction::None);
        assert_eq!(lc.mode(), CaptureMode::Live);

        // Still sleeps cleanly when static and wakes immediately on wake_signal.
        let asleep_at = t0 + IDLE_SLEEP;
        assert_eq!(lc.step(asleep_at, base_inputs()), LifecycleAction::PauseToAsleep);
        let mut wake = base_inputs();
        wake.wake_signal = true;
        wake.new_gui_process = true;
        assert_eq!(
            lc.step(asleep_at + Duration::from_millis(500), wake),
            LifecycleAction::ResumeToLive
        );
        assert_eq!(lc.mode(), CaptureMode::Live);
    }
}

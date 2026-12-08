//! Pure deterministic state machine for WGC's `Live / Yield` capture lifecycle.
//!
//! Kept free of Win32/D3D11 calls so launch-yield transition timing and window-settle
//! recovery remain easy to reason about and unit-test deterministically.
//!
//! WGC stays `Live` across normal desktop idle (0% CPU / 0% GPU when no frames arrive) so
//! dragging windows away from the bar or right-clicking after idle never hits a 125–300ms
//! `WgcSession::start()` cold-start split.

use std::time::{Duration, Instant};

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
    Yield {
        until: Instant,
        max_until: Instant,
        saw_window: bool,
    },
}

impl CaptureMode {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Live => "Live",
            Self::Yield { .. } => "Yield",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LifecycleAction {
    None,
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
}

pub(crate) struct WgcLifecycle {
    mode: CaptureMode,
    launch_yield_enabled: bool,
}

impl WgcLifecycle {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_launch_yield(true)
    }

    pub(crate) fn with_launch_yield(launch_yield_enabled: bool) -> Self {
        Self {
            mode: CaptureMode::Live,
            launch_yield_enabled,
        }
    }

    pub(crate) fn mode(&self) -> CaptureMode {
        self.mode
    }

    pub(crate) fn is_live(&self) -> bool {
        matches!(self.mode, CaptureMode::Live)
    }

    pub(crate) fn force_live(&mut self) -> bool {
        let was_live = self.is_live();
        self.mode = CaptureMode::Live;
        !was_live
    }

    pub(crate) fn step(&mut self, now: Instant, inp: LifecycleInputs) -> LifecycleAction {
        // An open glass menu or a visible window directly behind the bar body always
        // requires live capture immediately (`WgcSession::start` itself takes ~125-200ms).
        let immediate_live = inp.menu_active || inp.bar_overlap;
        let allow_yield = self.launch_yield_enabled;
        match self.mode {
            CaptureMode::Live => {
                if immediate_live {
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
                    };
                    LifecycleAction::PauseToYield
                } else {
                    LifecycleAction::None
                }
            }
            CaptureMode::Yield {
                mut until,
                max_until,
                mut saw_window,
            } => {
                if immediate_live {
                    self.mode = CaptureMode::Live;
                    return LifecycleAction::ResumeToLive;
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
                    self.mode = CaptureMode::Live;
                    LifecycleAction::ResumeToLive
                } else {
                    self.mode = CaptureMode::Yield {
                        until,
                        max_until,
                        saw_window,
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
        }
    }

    #[test]
    fn stays_live_on_static_desktop_indefinitely() {
        let t0 = Instant::now();
        let mut lc = WgcLifecycle::new();
        assert_eq!(lc.mode(), CaptureMode::Live);
        assert_eq!(
            lc.step(t0 + Duration::from_secs(300), base_inputs()),
            LifecycleAction::None
        );
        assert_eq!(lc.mode(), CaptureMode::Live);
    }

    #[test]
    fn fast_app_window_appearance_recovers_after_post_window_settle() {
        let t0 = Instant::now();
        let mut lc = WgcLifecycle::new();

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
    fn bar_overlapping_window_or_menu_overrides_yield_immediately() {
        let t0 = Instant::now();
        let mut lc = WgcLifecycle::new();

        let mut launch = base_inputs();
        launch.external_yield_until = Some(t0 + INITIAL_LAUNCH_YIELD);
        assert_eq!(lc.step(t0, launch), LifecycleAction::PauseToYield);

        let mut overlap = base_inputs();
        overlap.foreground_window_changed = true;
        overlap.bar_overlap = true;
        assert_eq!(
            lc.step(t0 + Duration::from_millis(200), overlap),
            LifecycleAction::ResumeToLive
        );
        assert_eq!(lc.mode(), CaptureMode::Live);

        // Menu open also cancels an active Yield immediately.
        let t1 = t0 + Duration::from_secs(1);
        let mut launch2 = base_inputs();
        launch2.external_yield_until = Some(t1 + INITIAL_LAUNCH_YIELD);
        assert_eq!(lc.step(t1, launch2), LifecycleAction::PauseToYield);
        let mut menu = base_inputs();
        menu.menu_active = true;
        assert_eq!(
            lc.step(t1 + Duration::from_millis(100), menu),
            LifecycleAction::ResumeToLive
        );
        assert_eq!(lc.mode(), CaptureMode::Live);
    }

    #[test]
    fn heavy_app_child_spawns_extend_yield_when_not_overlapping_bar() {
        let t0 = Instant::now();
        let mut lc = WgcLifecycle::new();

        let mut spawn = base_inputs();
        spawn.new_gui_process = true;
        assert_eq!(lc.step(t0, spawn), LifecycleAction::PauseToYield);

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
    fn vram_threshold_gates_launch_yield_cleanly_and_honors_env_override() {
        const GIB: u64 = 1024 * 1024 * 1024;
        // iGPU / 4 GB (RX 550) / 6 GB (RTX 2060) enable launch-yield protection.
        assert!(resolve_launch_yield_enabled(512 * 1024 * 1024, None));
        assert!(resolve_launch_yield_enabled(4 * GIB, None));
        assert!(resolve_launch_yield_enabled(6 * GIB, None));
        // 8 GB discrete GPUs (DXGI reports ~7.8 GiB) and above stay always Live.
        assert!(!resolve_launch_yield_enabled(7 * GIB + 800 * 1024 * 1024, None));
        assert!(!resolve_launch_yield_enabled(24 * GIB, None));

        // Explicit env overrides win regardless of VRAM.
        assert!(!resolve_launch_yield_enabled(4 * GIB, Some("0")));
        assert!(!resolve_launch_yield_enabled(4 * GIB, Some("off")));
        assert!(resolve_launch_yield_enabled(24 * GIB, Some("1")));
        assert!(resolve_launch_yield_enabled(24 * GIB, Some("true")));
    }

    #[test]
    fn disabled_launch_yield_stays_live_without_pausing_on_launch() {
        let t0 = Instant::now();
        let mut lc = WgcLifecycle::with_launch_yield(false);

        let mut launch = base_inputs();
        launch.external_yield_until = Some(t0 + INITIAL_LAUNCH_YIELD);
        launch.new_gui_process = true;
        assert_eq!(lc.step(t0, launch), LifecycleAction::None);
        assert_eq!(lc.mode(), CaptureMode::Live);
    }
}

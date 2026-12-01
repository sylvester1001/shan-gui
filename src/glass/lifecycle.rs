//! Pure deterministic state machine for WGC's `Live / Asleep / Yield` capture lifecycle.
//!
//! Kept free of Win32/D3D11 calls so transition timing, window-settle recovery, and
//! idle sleep rules remain easy to reason about and unit-test deterministically.

use std::time::{Duration, Instant};

const IDLE_SLEEP: Duration = Duration::from_millis(1_500);
pub(crate) const INITIAL_LAUNCH_YIELD: Duration = Duration::from_millis(2_200);
const POST_WINDOW_SETTLE: Duration = Duration::from_millis(1_600);
const CHILD_SPAWN_EXTEND: Duration = Duration::from_millis(2_000);
const MAX_LAUNCH_YIELD: Duration = Duration::from_millis(8_000);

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
    pub menu_active: bool,
    pub wake_signal: bool,
    pub fx_active: bool,
    pub has_frame: bool,
}

pub(crate) struct WgcLifecycle {
    mode: CaptureMode,
    last_bar_change: Instant,
}

impl WgcLifecycle {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            mode: CaptureMode::Live,
            last_bar_change: now,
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
        match self.mode {
            CaptureMode::Live => {
                if inp.external_yield_until.is_some() || inp.new_gui_process {
                    let max_until = now + MAX_LAUNCH_YIELD;
                    let base = now + INITIAL_LAUNCH_YIELD;
                    let target = inp
                        .external_yield_until
                        .map_or(base, |ext| ext.max(base))
                        .min(max_until);
                    self.mode = CaptureMode::Yield {
                        until: target,
                        max_until,
                        saw_window: false,
                        resume_live: true,
                    };
                    LifecycleAction::PauseToYield
                } else if inp.has_frame
                    && !inp.menu_active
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
                if let Some(ext) = inp.external_yield_until {
                    let max_until = now + MAX_LAUNCH_YIELD;
                    self.mode = CaptureMode::Yield {
                        until: ext.min(max_until),
                        max_until,
                        saw_window: false,
                        resume_live: false,
                    };
                    LifecycleAction::None
                } else if inp.new_gui_process {
                    let max_until = now + MAX_LAUNCH_YIELD;
                    self.mode = CaptureMode::Yield {
                        until: (now + INITIAL_LAUNCH_YIELD).min(max_until),
                        max_until,
                        saw_window: false,
                        resume_live: true,
                    };
                    LifecycleAction::None
                } else if inp.menu_active || inp.wake_signal {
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
                resume_live,
            } => {
                if let Some(ext) = inp.external_yield_until {
                    until = until.max(ext.min(max_until));
                }
                // Once the newly launched app's window materializes, switch from the initial
                // launch grace window to a post-window settle window so fast apps recover
                // promptly while slow apps push past their initial workspace render.
                if inp.foreground_window_changed && !saw_window {
                    saw_window = true;
                    until = (now + POST_WINDOW_SETTLE).min(max_until);
                }
                if inp.new_gui_process {
                    until = until.max((now + CHILD_SPAWN_EXTEND).min(max_until));
                }
                self.mode = CaptureMode::Yield {
                    until,
                    max_until,
                    saw_window,
                    resume_live,
                };
                if inp.menu_active {
                    self.mode = CaptureMode::Live;
                    self.last_bar_change = now;
                    LifecycleAction::ResumeToLive
                } else if now >= until {
                    if resume_live {
                        self.mode = CaptureMode::Live;
                        self.last_bar_change = now;
                        LifecycleAction::ResumeToLive
                    } else {
                        self.mode = CaptureMode::Asleep;
                        LifecycleAction::None
                    }
                } else {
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
            lc.step(t0 + Duration::from_millis(1_800), base_inputs()),
            LifecycleAction::None
        );
        assert_eq!(lc.mode(), CaptureMode::Live);

        assert_eq!(
            lc.step(t0 + Duration::from_millis(2_000), base_inputs()),
            LifecycleAction::PauseToAsleep
        );
        assert_eq!(lc.mode(), CaptureMode::Asleep);

        let mut wake = base_inputs();
        wake.wake_signal = true;
        assert_eq!(
            lc.step(t0 + Duration::from_millis(3_000), wake),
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

        // Fast app creates its window at +200ms -> deadline resets to 200ms + 1600ms = 1800ms.
        let mut win_up = base_inputs();
        win_up.foreground_window_changed = true;
        assert_eq!(
            lc.step(t0 + Duration::from_millis(200), win_up),
            LifecycleAction::None
        );
        assert_eq!(
            lc.step(t0 + Duration::from_millis(1_700), base_inputs()),
            LifecycleAction::None
        );
        assert_eq!(
            lc.step(t0 + Duration::from_millis(1_800), base_inputs()),
            LifecycleAction::ResumeToLive
        );
    }

    #[test]
    fn heavy_app_child_spawns_extend_yield_and_ignore_locationchange() {
        let t0 = Instant::now();
        let mut lc = WgcLifecycle::new(t0);

        let mut spawn = base_inputs();
        spawn.new_gui_process = true;
        assert_eq!(lc.step(t0, spawn), LifecycleAction::PauseToYield);

        // LOCATIONCHANGE wake_signal during Yield is ignored.
        let mut loc = base_inputs();
        loc.wake_signal = true;
        assert_eq!(
            lc.step(t0 + Duration::from_millis(500), loc),
            LifecycleAction::None
        );

        // Child GPU/worker spawns at +1500ms and +3200ms extend Yield past initial render.
        assert_eq!(
            lc.step(t0 + Duration::from_millis(1_500), spawn),
            LifecycleAction::None
        );
        assert_eq!(
            lc.step(t0 + Duration::from_millis(3_200), spawn),
            LifecycleAction::None
        );
        assert_eq!(
            lc.step(t0 + Duration::from_millis(5_000), base_inputs()),
            LifecycleAction::None
        );
        assert_eq!(
            lc.step(t0 + Duration::from_millis(5_200), base_inputs()),
            LifecycleAction::ResumeToLive
        );
    }

    #[test]
    fn asleep_bar_launch_stays_asleep_and_menu_overrides_yield() {
        let t0 = Instant::now();
        let mut lc = WgcLifecycle::new(t0);
        assert_eq!(
            lc.step(t0 + Duration::from_millis(1_500), base_inputs()),
            LifecycleAction::PauseToAsleep
        );

        let mut bar_launch = base_inputs();
        bar_launch.external_yield_until = Some(t0 + Duration::from_millis(4_200));
        assert_eq!(
            lc.step(t0 + Duration::from_millis(2_000), bar_launch),
            LifecycleAction::None
        );
        assert_eq!(
            lc.step(t0 + Duration::from_millis(4_200), base_inputs()),
            LifecycleAction::None
        );
        assert_eq!(lc.mode(), CaptureMode::Asleep);

        let mut ext_gui = base_inputs();
        ext_gui.new_gui_process = true;
        assert_eq!(
            lc.step(t0 + Duration::from_millis(5_000), ext_gui),
            LifecycleAction::None
        );
        let mut menu = base_inputs();
        menu.menu_active = true;
        assert_eq!(
            lc.step(t0 + Duration::from_millis(5_100), menu),
            LifecycleAction::ResumeToLive
        );
        assert_eq!(lc.mode(), CaptureMode::Live);
    }
}

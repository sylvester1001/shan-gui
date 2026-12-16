//! Pure D3D-free lifecycle state machine for [super::GlassPlate].

use crate::glass::anim::{DEFAULT_FADE, FadeClock};
use crate::glass::bridge::{self, PlateRequest};
use crate::layout::PhysRect;

use super::motion::{LIQUID_MORPH_MAX_DIST_LOGICAL, LiquidBox, LiquidMotion};

/// Explicit lifecycle for the menu glass plate.
///
/// Invariants preserved across every state:
/// 1. `plate_hwnd` stays `WS_VISIBLE` and is never shrunk to `1x1` on conceal
///    (shrinking an idle DirectComposition HWND to `1x1` can cause DWM to stop
///    compositing later presents, and `SW_HIDE` breaks WGC exclusion).
/// 2. `PlateSurface` shares `renderer._comp_device` with `glass_hwnd`.
/// 3. Swap-chain rebuild always detaches `visual.SetContent(None)` + `Commit()`
///    before releasing the previous swap chain.
/// 4. Presents use `DXGI_PRESENT_DO_NOT_WAIT`; a busy clear transitions to
///    `PendingClear` and retries on the next 8ms tick instead of blocking.
#[derive(Clone, Copy, Debug)]
pub(super) enum PlatePhase {
    Concealed,
    Active {
        request: PlateRequest,
        last_drawn_opacity: f32,
    },
    Closing {
        request: PlateRequest,
        last_drawn_opacity: f32,
    },
    PendingClear,
}

impl PlatePhase {
    pub(super) fn request(self) -> Option<PlateRequest> {
        match self {
            Self::Active { request, .. } | Self::Closing { request, .. } => Some(request),
            Self::Concealed | Self::PendingClear => None,
        }
    }

    pub(super) fn last_drawn_opacity(self) -> Option<f32> {
        match self {
            Self::Active {
                last_drawn_opacity, ..
            }
            | Self::Closing {
                last_drawn_opacity, ..
            } => Some(last_drawn_opacity),
            Self::Concealed | Self::PendingClear => None,
        }
    }

    pub(super) fn is_closing(self) -> bool {
        matches!(self, Self::Closing { .. })
    }

    pub(super) fn is_pending_clear(self) -> bool {
        matches!(self, Self::PendingClear)
    }

    pub(super) fn set_last_drawn_opacity(&mut self, opacity: f32) {
        match self {
            Self::Active {
                last_drawn_opacity, ..
            }
            | Self::Closing {
                last_drawn_opacity, ..
            } => *last_drawn_opacity = opacity,
            Self::Concealed | Self::PendingClear => {}
        }
    }
}

/// Apple iOS 26 / macOS Tahoe Liquid Glass menu spring & optical lens constants.
/// Tuned to the silky-yet-crisp sweet spot (~230ms open/morph, ~170ms close) so per-frame
/// motion stays fluid without a lingering tail.

pub(super) struct OpenPlan {
    pub(super) canvas_plate: PhysRect,
    pub(super) keep_prev_overlay: bool,
}

/// Pure, D3D-free state machine controlling open/close/morph/fade/clear transitions.
pub(super) struct PlateLogic {
    pub(super) phase: PlatePhase,
    pub(super) seen_generation: u64,
    pub(super) seen_overlay_rev: u64,
    pub(super) overlay_dirty: bool,
    pub(super) clock: FadeClock,
    pub(super) motion: LiquidMotion,
}

impl PlateLogic {
    pub(super) fn new() -> Self {
        Self {
            phase: PlatePhase::Concealed,
            seen_generation: 0,
            seen_overlay_rev: 0,
            overlay_dirty: false,
            clock: FadeClock::idle(),
            motion: LiquidMotion::idle(),
        }
    }

    pub(super) fn current_opacity(&self) -> f32 {
        let Some(req) = self.phase.request() else {
            return 0.0;
        };
        if self.motion.is_liquid() {
            self.motion.eval_frame(&req, self.clock.value()).plate_opacity
        } else {
            self.clock.value()
        }
    }

    pub(super) fn current_content_opacity(&self) -> f32 {
        let Some(req) = self.phase.request() else {
            return 0.0;
        };
        if self.motion.is_liquid() {
            self.motion.eval_frame(&req, self.clock.value()).content_opacity
        } else {
            self.clock.value()
        }
    }

    pub(super) fn step_motion(&mut self) {
        if let Some(req) = self.phase.request() {
            self.motion.step(req.scale);
        }
    }

    pub(super) fn step_motion_with_min_dt(&mut self, min_dt: f32) {
        if let Some(req) = self.phase.request() {
            self.motion.step_with_min_dt(req.scale, min_dt);
        }
    }

    #[cfg(test)]
    pub(super) fn step_motion_dt(&mut self, dt: f32) {
        if let Some(req) = self.phase.request() {
            self.motion.step_dt(req.scale, dt);
        }
    }

    pub(super) fn is_fading(&self) -> bool {
        self.motion.is_moving() || self.clock.running() || self.phase.is_pending_clear()
    }

    pub(super) fn visible(&self) -> bool {
        let Some(req) = self.phase.request() else {
            return false;
        };
        if self.motion.is_liquid() {
            self.motion.is_moving()
                || (!self.phase.is_closing()
                    && self.motion.eval_frame(&req, 1.0).plate_opacity > 0.01)
        } else {
            self.clock.value() > 0.01 || self.clock.target() > 0.0
        }
    }

    pub(super) fn needs_redraw(&self) -> bool {
        if self.phase.is_pending_clear() {
            return true;
        }
        let Some(last) = self.phase.last_drawn_opacity() else {
            return false;
        };
        if !self.visible() {
            return false;
        }
        if self.overlay_dirty || self.motion.is_moving() {
            return true;
        }
        (self.current_opacity() - last).abs() > 0.001
    }

    pub(super) fn start_open(&mut self, request: PlateRequest) -> OpenPlan {
        let prev_req = self.phase.request();
        let prev_opacity = self.current_opacity();
        let prev_live_box = prev_req.map(|prev| {
            if self.motion.is_liquid() {
                self.motion.cur_box
            } else {
                LiquidBox::from_content(prev.content, prev.corner_px)
            }
        });
        let prev_plate = if self.motion.is_liquid() {
            self.motion.canvas_plate
        } else {
            prev_req.map_or(request.plate, |prev| prev.plate)
        };

        let switched_popup = prev_req.is_some_and(|prev| prev.content_hwnd != request.content_hwnd);

        self.phase = PlatePhase::Active {
            request,
            last_drawn_opacity: -1.0,
        };
        self.overlay_dirty = true;

        match request.kind {
            bridge::PopupKind::Preview => {
                let target_box = LiquidBox::from_content(request.content, request.corner_px);
                let max_dist_px = LIQUID_MORPH_MAX_DIST_LOGICAL * request.scale.max(1.0);
                let can_morph_from_tip =
                    prev_req.is_some_and(|prev| prev.kind == bridge::PopupKind::Tooltip)
                        && prev_opacity > 0.15
                        && prev_live_box
                            .is_some_and(|pb| (target_box.cx - pb.cx).abs() <= max_dist_px);

                if can_morph_from_tip {
                    self.clock = FadeClock::idle();
                    self.clock.retarget(1.0, std::time::Duration::ZERO);
                    let prev_req = prev_req.unwrap();
                    let prev_box = prev_live_box.unwrap();
                    let prev_content_box =
                        LiquidBox::from_content(prev_req.content, prev_req.corner_px);
                    let canvas_plate =
                        self.motion
                            .start_morph(prev_box, prev_content_box, prev_plate, &request);
                    OpenPlan {
                        canvas_plate,
                        keep_prev_overlay: true,
                    }
                } else {
                    let canvas_plate = self.motion.start_fade_only(&request);
                    if switched_popup {
                        self.clock = FadeClock::idle();
                    }
                    self.clock.retarget(1.0, DEFAULT_FADE);
                    OpenPlan {
                        canvas_plate,
                        keep_prev_overlay: false,
                    }
                }
            }
            bridge::PopupKind::Tooltip => {
                self.clock = FadeClock::idle();
                self.clock.retarget(1.0, std::time::Duration::ZERO);
                let target_box = LiquidBox::from_content(request.content, request.corner_px);
                let max_dist_px = LIQUID_MORPH_MAX_DIST_LOGICAL * request.scale.max(1.0);
                let can_morph = prev_req.is_some_and(|prev| {
                    matches!(prev.kind, bridge::PopupKind::Tooltip | bridge::PopupKind::Preview)
                }) && prev_opacity > 0.15
                    && prev_live_box.is_some_and(|pb| (target_box.cx - pb.cx).abs() <= max_dist_px);

                if can_morph {
                    let prev_req = prev_req.unwrap();
                    let prev_box = prev_live_box.unwrap();
                    let prev_content_box =
                        LiquidBox::from_content(prev_req.content, prev_req.corner_px);
                    let canvas_plate =
                        self.motion
                            .start_morph(prev_box, prev_content_box, prev_plate, &request);
                    OpenPlan {
                        canvas_plate,
                        keep_prev_overlay: true,
                    }
                } else {
                    let canvas_plate = self.motion.start_open_fresh(&request);
                    OpenPlan {
                        canvas_plate,
                        keep_prev_overlay: false,
                    }
                }
            }
            bridge::PopupKind::Menu => {
                self.clock = FadeClock::idle();
                self.clock.retarget(1.0, std::time::Duration::ZERO);
                let target_box = LiquidBox::from_content(request.content, request.corner_px);
                let max_dist_px = LIQUID_MORPH_MAX_DIST_LOGICAL * request.scale.max(1.0);
                // Reserve `LiquidMorph` exclusively for in-place `Preview -> Menu` transitions;
                // `Menu -> Menu` switches always open cleanly from the destination icon's anchor
                // without sideways translation or hold-time races.
                let can_morph = prev_req.is_some_and(|prev| prev.kind == bridge::PopupKind::Preview)
                    && prev_opacity > 0.15
                    && prev_live_box.is_some_and(|pb| (target_box.cx - pb.cx).abs() <= max_dist_px);

                if can_morph {
                    let prev_req = prev_req.unwrap();
                    let prev_box = prev_live_box.unwrap();
                    let prev_content_box =
                        LiquidBox::from_content(prev_req.content, prev_req.corner_px);
                    let canvas_plate =
                        self.motion
                            .start_morph(prev_box, prev_content_box, prev_plate, &request);
                    OpenPlan {
                        canvas_plate,
                        keep_prev_overlay: true,
                    }
                } else {
                    let canvas_plate = self.motion.start_open_fresh(&request);
                    OpenPlan {
                        canvas_plate,
                        keep_prev_overlay: false,
                    }
                }
            }
        }
    }

    pub(super) fn start_close(&mut self) {
        if let PlatePhase::Active {
            request,
            last_drawn_opacity,
        } = self.phase
        {
            self.phase = PlatePhase::Closing {
                request,
                last_drawn_opacity,
            };
            if matches!(
                request.kind,
                bridge::PopupKind::Menu | bridge::PopupKind::Tooltip
            ) && self.motion.is_liquid()
            {
                self.motion.start_close(&request);
            } else {
                if self.motion.is_liquid() {
                    self.motion.switch_to_fade_only();
                }
                self.clock.retarget(0.0, DEFAULT_FADE);
            }
        }
    }

    pub(super) fn fail_open(&mut self) {
        self.phase = PlatePhase::Concealed;
        self.overlay_dirty = false;
        self.clock.retarget(0.0, std::time::Duration::ZERO);
        self.motion = LiquidMotion::idle();
    }

    pub(super) fn should_conceal(&self) -> bool {
        if !self.phase.is_closing() {
            return false;
        }
        if self.motion.is_liquid() {
            !self.motion.is_moving()
        } else {
            self.clock.target() <= 0.0 && !self.clock.running()
        }
    }

    pub(super) fn finish_conceal(&mut self, clear_busy: bool) {
        self.clock.retarget(0.0, std::time::Duration::ZERO);
        self.motion = LiquidMotion::idle();
        self.overlay_dirty = false;
        self.phase = if clear_busy {
            PlatePhase::PendingClear
        } else {
            PlatePhase::Concealed
        };
    }

    pub(super) fn finish_pending_clear(&mut self, clear_busy: bool) {
        if self.phase.is_pending_clear() && !clear_busy {
            self.phase = PlatePhase::Concealed;
        }
    }

    pub(super) fn mark_presented(&mut self, opacity: f32) {
        self.phase.set_last_drawn_opacity(opacity);
        self.overlay_dirty = false;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PresentOutcome {
    Presented,
    Occluded,
    Busy,
}

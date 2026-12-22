//! Refresh-rate-independent drag-reorder physics for the taskbar track.
//!
//! All motion is evaluated analytically from [`Instant`] timestamps so 60, 120,
//! 144, 165, and 240+ Hz displays follow the exact same trajectory. During an
//! active drag the grabbed tab tracks the pointer 1:1 with zero spring lag;
//! analytical springs drive lift, neighbor FLIP reflow, drop settle, and
//! brief landing luminescence.

use std::collections::HashMap;
use std::time::Instant;

use super::SlotKey;

/// Centralized aesthetic tuning constants for drag-reorder motion.
///
/// Physical convergence thresholds are NOT stored here — they are derived from
/// `dpi_scale` (half a physical pixel) in [`settle_pos_eps`].
#[derive(Clone, Copy, Debug)]
pub struct DragTuning {
    /// Lift-up spring angular frequency (rad/s) and damping ratio (<1 = subtle bounce).
    pub lift_omega: f32,
    pub lift_zeta: f32,
    /// Lower-down spring when dropping or moving outside the bar (critically damped).
    pub lower_omega: f32,
    pub lower_zeta: f32,
    /// Neighbor FLIP reflow spring (critically damped, zero overshoot).
    pub neighbor_omega: f32,
    pub neighbor_zeta: f32,
    /// Drop-settle horizontal flight spring (taut with gentle cushion).
    pub settle_omega: f32,
    pub settle_zeta: f32,
    /// Horizontal rubber-band pull cap beyond the track ends (logical px).
    pub max_overscroll_px: f32,
    /// Upward float offset at full lift (logical px, fits inside 5px top clearance).
    pub lift_y_px: f32,
    /// Total height expansion at full lift (logical px, +half top / +half bottom).
    pub lift_grow_y_px: f32,
    /// Total width expansion at full lift (logical px, +half left / +half right).
    pub lift_grow_x_px: f32,
    /// Extra horizontal stretch cap at high fling speeds (logical px).
    pub stretch_max_px: f32,
    /// Horizontal speed (px/s) at which velocity stretch reaches ~half max.
    pub stretch_vel_scale: f32,
    /// Exponential time constant (seconds) for pointer velocity filtering & stretch decay.
    pub vel_tau_s: f32,
    /// Clamp on release velocity handed to the settle spring (px/s).
    pub release_vel_cap: f32,
    /// Landing glow fires once remaining settle distance <= ratio * card_width.
    pub glow_trigger_ratio: f32,
    /// Landing glow crisp rise duration (seconds).
    pub glow_rise_s: f32,
    /// Landing glow soft fade-out duration (seconds).
    pub glow_decay_s: f32,
}

pub const DRAG_TUNING: DragTuning = DragTuning {
    lift_omega: 20.0,
    lift_zeta: 0.72,
    lower_omega: 22.0,
    lower_zeta: 1.0,
    neighbor_omega: 24.0,
    neighbor_zeta: 1.0,
    settle_omega: 28.0,
    settle_zeta: 1.0,
    max_overscroll_px: 22.0,
    lift_y_px: 1.5,
    lift_grow_y_px: 2.0,
    lift_grow_x_px: 4.0,
    stretch_max_px: 3.0,
    stretch_vel_scale: 1400.0,
    vel_tau_s: 0.025,
    release_vel_cap: 1200.0,
    glow_trigger_ratio: 0.08,
    glow_rise_s: 0.070,
    glow_decay_s: 0.420,
};

/// Quarter of a physical pixel in logical coordinates so floating->resting handoff
/// never snaps across a physical pixel rounding boundary.
#[inline]
pub fn settle_pos_eps(dpi_scale: f32) -> f32 {
    0.25 / dpi_scale.max(1.0)
}

/// Convergence threshold for normalized `[0, 1]` channels (e.g. `lift`) so the
/// largest driven pixel effect (including up to ~32dp wave peak-to-rest icon scaling)
/// is below a quarter physical pixel at handoff.
#[inline]
pub fn settle_norm_eps(dpi_scale: f32) -> f32 {
    let max_px = DRAG_TUNING
        .lift_grow_x_px
        .max(DRAG_TUNING.lift_grow_y_px)
        .max(DRAG_TUNING.lift_y_px)
        .max(32.0);
    (settle_pos_eps(dpi_scale) / max_px).min(0.005)
}

/// Smooth hyperbolic-tangent rubber-band clamp outside `[min_val, max_val]`.
pub fn rubber_band(value: f32, min_val: f32, max_val: f32, max_pull: f32) -> f32 {
    let (lo, hi) = if min_val <= max_val {
        (min_val, max_val)
    } else {
        (min_val, min_val)
    };
    if max_pull <= 0.0 {
        return value.clamp(lo, hi);
    }
    if value < lo {
        let excess = lo - value;
        lo - max_pull * (excess / max_pull).tanh()
    } else if value > hi {
        let excess = value - hi;
        hi + max_pull * (excess / max_pull).tanh()
    } else {
        value
    }
}

/// Closed-form analytical second-order spring evaluated directly at any timestamp.
#[derive(Clone, Copy, Debug)]
pub struct AnalyticalSpring {
    origin: Instant,
    start_x: f32,
    start_v: f32,
    target: f32,
    omega: f32,
    zeta: f32,
}

impl AnalyticalSpring {
    pub fn new(
        now: Instant,
        start_x: f32,
        start_v: f32,
        target: f32,
        omega: f32,
        zeta: f32,
    ) -> Self {
        Self {
            origin: now,
            start_x,
            start_v,
            target,
            omega: omega.max(0.001),
            zeta: zeta.max(0.001),
        }
    }

    /// Evaluate exact `(position, velocity)` at `now`.
    pub fn eval(&self, now: Instant) -> (f32, f32) {
        let dt = now.saturating_duration_since(self.origin).as_secs_f32();
        self.eval_at_dt(dt)
    }

    /// Evaluate exact `(position, velocity)` at elapsed seconds `dt >= 0`.
    pub fn eval_at_dt(&self, dt: f32) -> (f32, f32) {
        let t = dt.max(0.0);
        let x0 = self.start_x - self.target;
        let v0 = self.start_v;
        if t == 0.0 || (x0 == 0.0 && v0 == 0.0) {
            return (self.start_x, self.start_v);
        }
        let w = self.omega;
        let z = self.zeta;

        if (z - 1.0).abs() < 1e-4 {
            // Critically damped
            let decay = (-w * t).exp();
            let c2 = v0 + w * x0;
            let disp = decay * (x0 + c2 * t);
            let vel = decay * (v0 - w * c2 * t);
            (self.target + disp, vel)
        } else if z < 1.0 {
            // Underdamped
            let wd = w * (1.0 - z * z).sqrt();
            let decay = (-z * w * t).exp();
            let a = x0;
            let b = (v0 + z * w * x0) / wd;
            let (sin_t, cos_t) = (wd * t).sin_cos();
            let disp = decay * (a * cos_t + b * sin_t);
            let vel = decay * ((b * wd - z * w * a) * cos_t - (a * wd + z * w * b) * sin_t);
            (self.target + disp, vel)
        } else {
            // Overdamped
            let gamma = w * (z * z - 1.0).sqrt();
            let r1 = -z * w + gamma;
            let r2 = -z * w - gamma;
            let c1 = (v0 - r2 * x0) / (r1 - r2);
            let c2 = x0 - c1;
            let e1 = (r1 * t).exp();
            let e2 = (r2 * t).exp();
            let disp = c1 * e1 + c2 * e2;
            let vel = c1 * r1 * e1 + c2 * r2 * e2;
            (self.target + disp, vel)
        }
    }

    /// Re-aim the spring at `new_target`, preserving exact position and velocity ($C^1$).
    pub fn retarget(&mut self, now: Instant, new_target: f32, omega: f32, zeta: f32) {
        let (x, v) = self.eval(now);
        self.origin = now;
        self.start_x = x;
        self.start_v = v;
        self.target = new_target;
        self.omega = omega.max(0.001);
        self.zeta = zeta.max(0.001);
    }

    /// Shift the spring's current position by `delta` while preserving velocity ($C^1$ FLIP).
    pub fn shift_by(&mut self, now: Instant, delta: f32) {
        let (x, v) = self.eval(now);
        self.origin = now;
        self.start_x = x + delta;
        self.start_v = v;
    }

    pub fn is_settled(&self, now: Instant, pos_eps: f32) -> bool {
        let (x, v) = self.eval(now);
        let vel_eps = pos_eps * self.omega;
        (x - self.target).abs() <= pos_eps && v.abs() <= vel_eps
    }
}

/// Computed visual geometry for the floating dragged/settling card on this frame.
#[derive(Clone, Copy, Debug)]
pub struct FloatingVisual {
    /// Left coordinate in window logical pixels (already expanded symmetrically).
    pub left: f32,
    /// Top coordinate in window logical pixels (already lifted & expanded).
    pub top: f32,
    /// Rendered width in logical pixels (base + lift grow + velocity stretch).
    pub width: f32,
    /// Rendered height in logical pixels (base + lift grow).
    pub height: f32,
    /// Unexpanded resting card width (keeps inner label box width constant -> zero atlas thrash).
    pub base_width: f32,
    /// Unexpanded resting card height.
    pub base_height: f32,
    /// Current lift intensity in `[0.0, ~1.05]` for lift sheen and expansion scaling.
    pub lift: f32,
    /// Current landing luminescence intensity in `[0.0, 1.0]`.
    pub landing_glow: f32,
}

#[derive(Clone, Copy, Debug)]
enum FloatingPhase {
    Dragging {
        grab_offset_x: f32,
        visual_x: f32,
    },
    Settling {
        /// Current resting left edge of the destination slot (updated in lockstep with
        /// continuous layout solvers like `dock_wave` so a settling icon never lags behind
        /// a collapsing or gliding Dock).
        target_left: f32,
        /// Slot-relative horizontal offset (`visual_center - slot_center`) decaying
        /// monotonically to `0.0` via a critically damped spring.
        offset: AnalyticalSpring,
        glow_allowed: bool,
        glow_triggered: bool,
    },
}

#[derive(Clone, Debug)]
struct FloatingCard {
    key: SlotKey,
    phase: FloatingPhase,
    base_y: f32,
    base_width: f32,
    base_height: f32,
    track_min_x: f32,
    track_max_x: f32,
    bar_width: f32,
    lift: AnalyticalSpring,
    vel_x: f32,
    last_vel_at: Instant,
}

#[derive(Clone, Debug)]
struct LandingGlow {
    key: SlotKey,
    started_at: Instant,
}

impl LandingGlow {
    fn intensity(&self, now: Instant) -> f32 {
        let dt = now.saturating_duration_since(self.started_at).as_secs_f32();
        let rise = DRAG_TUNING.glow_rise_s;
        let decay = DRAG_TUNING.glow_decay_s;
        if dt <= 0.0 {
            0.0
        } else if dt < rise {
            let u = (dt / rise).clamp(0.0, 1.0);
            1.0 - (1.0 - u) * (1.0 - u)
        } else {
            let u = ((dt - rise) / decay).clamp(0.0, 1.0);
            let inv = 1.0 - u;
            inv * inv * (3.0 - 2.0 * inv)
        }
    }

    fn is_done(&self, now: Instant) -> bool {
        let dt = now.saturating_duration_since(self.started_at).as_secs_f32();
        dt >= DRAG_TUNING.glow_rise_s + DRAG_TUNING.glow_decay_s
    }
}

/// Complete animation state for taskbar drag-reorder and post-drop settle.
#[derive(Default)]
pub struct DragMotionState {
    floating: Option<FloatingCard>,
    neighbors: HashMap<SlotKey, AnalyticalSpring>,
    glow: Option<LandingGlow>,
    /// Previous resting `(SlotKey, left_x, width)` snapshot used to compute FLIP deltas.
    last_resting: Vec<(SlotKey, f32, f32)>,
}

impl DragMotionState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Key of the card currently rendered in the floating top-level overlay
    /// (during both active drag and drop settle).
    pub fn floating_key(&self) -> Option<&SlotKey> {
        self.floating.as_ref().map(|f| &f.key)
    }

    /// Start dragging a slot after the pointer crosses `DRAG_THRESHOLD_PX`.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_drag(
        &mut self,
        now: Instant,
        key: SlotKey,
        slot_x: f32,
        slot_y: f32,
        slot_width: f32,
        slot_height: f32,
        press_x: f32,
        pointer_x: f32,
        track_min_x: f32,
        track_max_x: f32,
        bar_width: f32,
    ) {
        // Re-grabbing the exact same tab mid-settle preserves its current lift and position!
        let (init_lift, init_visual_x) = match self.floating.take() {
            Some(mut prev) if prev.key == key => {
                prev.lift.retarget(
                    now,
                    1.0,
                    DRAG_TUNING.lift_omega,
                    DRAG_TUNING.lift_zeta,
                );
                let prev_x = match prev.phase {
                    FloatingPhase::Dragging { visual_x, .. } => visual_x,
                    FloatingPhase::Settling {
                        target_left,
                        offset,
                        ..
                    } => target_left + offset.eval(now).0 + 0.5 * (prev.base_width - slot_width),
                };
                (prev.lift, prev_x)
            }
            _ => (
                AnalyticalSpring::new(
                    now,
                    0.0,
                    0.0,
                    1.0,
                    DRAG_TUNING.lift_omega,
                    DRAG_TUNING.lift_zeta,
                ),
                slot_x,
            ),
        };

        // Any active neighbor offset on the newly grabbed slot is absorbed cleanly.
        self.neighbors.remove(&key);
        if self.glow.as_ref().is_some_and(|g| g.key == key) {
            self.glow = None;
        }

        let grab_offset_x = press_x - init_visual_x;
        let visual_x = Self::clamped_drag_x(
            pointer_x - grab_offset_x,
            slot_width,
            track_min_x,
            track_max_x,
            bar_width,
        );

        self.floating = Some(FloatingCard {
            key,
            phase: FloatingPhase::Dragging {
                grab_offset_x,
                visual_x,
            },
            base_y: slot_y,
            base_width: slot_width,
            base_height: slot_height,
            track_min_x,
            track_max_x,
            bar_width,
            lift: init_lift,
            vel_x: 0.0,
            last_vel_at: now,
        });
    }

    /// Update 1:1 horizontal cursor tracking during drag (continues even if pointer drifts vertically outside the bar).
    pub fn update_pointer(
        &mut self,
        now: Instant,
        pointer_x: f32,
        track_min_x: f32,
        track_max_x: f32,
        bar_width: f32,
    ) {
        let Some(card) = self.floating.as_mut() else {
            return;
        };
        card.track_min_x = track_min_x;
        card.track_max_x = track_max_x;
        card.bar_width = bar_width;

        if let FloatingPhase::Dragging {
            grab_offset_x,
            visual_x,
        } = &mut card.phase
        {
            let next_x = Self::clamped_drag_x(
                pointer_x - *grab_offset_x,
                card.base_width,
                track_min_x,
                track_max_x,
                bar_width,
            );
            let dt = now.saturating_duration_since(card.last_vel_at).as_secs_f32();
            if dt > 1e-4 {
                let inst_v = (next_x - *visual_x) / dt;
                let alpha = 1.0 - (-dt / DRAG_TUNING.vel_tau_s).exp();
                card.vel_x += (inst_v - card.vel_x) * alpha;
                card.last_vel_at = now;
            }
            *visual_x = next_x;
        }
    }

    /// Transition from active drag to drop-settle (or Esc cancel).
    pub fn end_drag(&mut self, now: Instant, target_x: f32, play_landing_glow: bool) {
        let remembered_width = self.floating.as_ref().and_then(|card| {
            self.last_resting
                .iter()
                .find(|(k, _, _)| k == &card.key)
                .map(|(_, _, w)| *w)
        });
        let Some(card) = self.floating.as_mut() else {
            return;
        };
        let (mut cur_x, raw_v) = match card.phase {
            FloatingPhase::Dragging { visual_x, .. } => {
                let decay = (-now
                    .saturating_duration_since(card.last_vel_at)
                    .as_secs_f32()
                    / DRAG_TUNING.vel_tau_s)
                    .exp();
                let v = (card.vel_x * decay)
                    .clamp(-DRAG_TUNING.release_vel_cap, DRAG_TUNING.release_vel_cap);
                (visual_x, v)
            }
            FloatingPhase::Settling {
                target_left,
                offset,
                ..
            } => {
                let (off, v) = offset.eval(now);
                (target_left + off, v)
            }
        };
        // Align `base_width` to the live slot width on frame 0 while keeping visual center
        // (`cur_x + 0.5 * base_width`) exact.
        if let Some(live_w) = remembered_width {
            let dw = live_w - card.base_width;
            if dw.abs() > 1e-3 {
                cur_x -= 0.5 * dw;
                card.base_width = live_w;
            }
        }
        // Clamp release velocity so a critically damped settle spring arrives monotonically
        // without overshooting past `target_x` and snapping back.
        let x0 = cur_x - target_x;
        let max_toward = DRAG_TUNING.settle_omega * x0.abs();
        let cur_v = if x0 > 0.0 {
            raw_v.clamp(-max_toward, 0.0)
        } else if x0 < 0.0 {
            raw_v.clamp(0.0, max_toward)
        } else {
            0.0
        };

        card.lift.retarget(
            now,
            0.0,
            DRAG_TUNING.lower_omega,
            DRAG_TUNING.lower_zeta,
        );
        card.vel_x = 0.0;
        card.last_vel_at = now;

        let already_close =
            (cur_x - target_x).abs() <= card.base_width.max(1.0) * DRAG_TUNING.glow_trigger_ratio;
        let glow_triggered = play_landing_glow && already_close;
        if glow_triggered {
            self.glow = Some(LandingGlow {
                key: card.key.clone(),
                started_at: now,
            });
        }

        card.phase = FloatingPhase::Settling {
            target_left: target_x,
            offset: AnalyticalSpring::new(
                now,
                x0,
                cur_v,
                0.0,
                DRAG_TUNING.settle_omega,
                DRAG_TUNING.settle_zeta,
            ),
            glow_allowed: play_landing_glow,
            glow_triggered,
        };
    }

    /// Update the settle slot frame during continuous layout motion (such as `dock_wave`
    /// gliding or collapsing when the pointer leaves the Dock).
    ///
    /// Because `Settling` stores a slot-relative offset (`visual_center - slot_center`),
    /// updating `target_left` and `base_width` locks the icon onto its moving slot with
    /// zero pursuit lag while `offset` decays monotonically to `0.0`.
    pub fn update_settle_target(&mut self, _now: Instant, target_x: f32, target_y: f32, width: f32) {
        let Some(card) = self.floating.as_mut() else {
            return;
        };
        card.base_y = target_y;
        if let FloatingPhase::Settling { target_left, .. } = &mut card.phase {
            *target_left = target_x;
            card.base_width = width;
        }
    }

    /// Synchronize exact live slot geometry `(key, left_x, width)` produced by a continuous
    /// layout solver (such as `dock_wave`).
    ///
    /// Applies center-anchored $C^1$-continuous FLIP offsets to non-floating neighbors ONLY when
    /// the slot key order actually changes, avoiding any jitter when the wave glides smoothly
    /// without reordering. Returns the live `(left_x, width)` of the floating key, if present.
    pub fn sync_live_layout(
        &mut self,
        now: Instant,
        live_slots: Vec<(SlotKey, f32, f32)>,
    ) -> Option<(f32, f32)> {
        let floating_rect = self.floating.as_ref().and_then(|f| {
            live_slots
                .iter()
                .find(|(k, _, _)| k == &f.key)
                .map(|(_, x, w)| (*x, *w))
        });

        let same_order = self.last_resting.len() == live_slots.len()
            && self
                .last_resting
                .iter()
                .zip(live_slots.iter())
                .all(|((ok, _, _), (nk, _, _))| ok == nk);

        if !same_order && !self.last_resting.is_empty() && !live_slots.is_empty() {
            let mut old_centers: HashMap<&SlotKey, f32> =
                HashMap::with_capacity(self.last_resting.len());
            for (k, x, w) in &self.last_resting {
                old_centers.insert(k, *x + *w * 0.5);
            }
            let floating_key = self.floating.as_ref().map(|f| f.key.clone());
            let mut shifts = Vec::new();
            let mut floating_flip: Option<(f32, f32, f32)> = None;
            for (key, new_x, new_w) in &live_slots {
                if floating_key.as_ref() == Some(key) {
                    floating_flip = Some((*new_x, *new_w, *new_x + *new_w * 0.5));
                    continue;
                }
                if let Some(&old_cx) = old_centers.get(key) {
                    let new_cx = *new_x + *new_w * 0.5;
                    let delta = old_cx - new_cx;
                    if delta.abs() > 0.01 {
                        shifts.push((key.clone(), delta));
                    }
                }
            }
            drop(old_centers);
            for (key, delta) in shifts {
                self.shift_neighbor(key, delta, now);
            }
            // If a discrete reorder/open/close happened mid-settle, apply a C1 FLIP shift to
            // the settling card's relative offset so it glides cleanly from its old screen X.
            if let (Some((new_x, new_w, new_cx)), Some(card)) =
                (floating_flip, self.floating.as_mut())
            {
                if let FloatingPhase::Settling {
                    target_left,
                    offset,
                    ..
                } = &mut card.phase
                {
                    let old_cx = *target_left + card.base_width * 0.5;
                    let delta = old_cx - new_cx;
                    if delta.abs() > 0.01 {
                        offset.shift_by(now, delta);
                    }
                    *target_left = new_x;
                    card.base_width = new_w;
                }
            }
        }

        self.last_resting = live_slots;
        floating_rect
    }

    /// Record the latest exact resting `(key, left_x, width)` from `slot_bounds`
    /// (called when no unpredicted permutation occurred, or right after prepaint).
    pub fn sync_resting_snapshot(&mut self, resting: Vec<(SlotKey, f32, f32)>) {
        self.last_resting = resting;
    }

    /// Predict new resting `x` positions for `new_keys` after a reorder/restore,
    /// accumulating exact $C^1$-continuous FLIP offsets on every shifted neighbor.
    ///
    /// Returns the predicted resting `x` of the floating key (if present), which
    /// is also used when settling or retracting before GPUI lays out the new order.
    pub fn apply_order_change(
        &mut self,
        now: Instant,
        new_keys: &[SlotKey],
        gap: f32,
    ) -> Option<f32> {
        if self.last_resting.is_empty() || new_keys.is_empty() {
            return None;
        }
        // Only apply FLIP when the order actually changed.
        let same_order = self.last_resting.len() == new_keys.len()
            && self
                .last_resting
                .iter()
                .zip(new_keys.iter())
                .all(|((k, _, _), nk)| k == nk);
        if same_order {
            return self.floating.as_ref().and_then(|f| {
                self.last_resting
                    .iter()
                    .find(|(k, _, _)| k == &f.key)
                    .map(|(_, x, _)| *x)
            });
        }

        // Track start stays invariant under any permutation of the same slot widths
        // (even in centered mode, total track width is unchanged!).
        let track_left = self
            .last_resting
            .iter()
            .map(|(_, x, _)| *x)
            .fold(f32::INFINITY, f32::min);
        if !track_left.is_finite() {
            return None;
        }

        // Look up previous (x, width) for each key; if any key is unknown (e.g. brand new window),
        // fall back cleanly without inventing bogus widths.
        let mut old_map: HashMap<&SlotKey, (f32, f32)> =
            HashMap::with_capacity(self.last_resting.len());
        for (k, x, w) in &self.last_resting {
            old_map.insert(k, (*x, *w));
        }
        if new_keys.iter().any(|k| !old_map.contains_key(k)) {
            return None;
        }

        let floating_key = self.floating.as_ref().map(|f| f.key.clone());
        let mut cursor_x = track_left;
        let mut next_resting = Vec::with_capacity(new_keys.len());
        let mut shifts = Vec::new();
        let mut floating_new_x = None;

        for (i, key) in new_keys.iter().enumerate() {
            if i > 0 {
                cursor_x += gap;
            }
            let (old_x, width) = old_map[key];
            let new_x = cursor_x;
            cursor_x += width;
            next_resting.push((key.clone(), new_x, width));

            if floating_key.as_ref() == Some(key) {
                floating_new_x = Some(new_x);
                continue;
            }

            let delta = old_x - new_x;
            if delta.abs() > 0.01 {
                shifts.push((key.clone(), delta));
            }
        }

        drop(old_map);
        for (key, delta) in shifts {
            self.shift_neighbor(key, delta, now);
        }
        if let (Some(new_x), Some(card)) = (floating_new_x, self.floating.as_mut()) {
            if let FloatingPhase::Settling {
                target_left,
                offset,
                ..
            } = &mut card.phase
            {
                let delta = *target_left - new_x;
                if delta.abs() > 0.01 {
                    offset.shift_by(now, delta);
                }
                *target_left = new_x;
            }
        }
        self.last_resting = next_resting;
        floating_new_x
    }

    /// Shift a single neighbor's spring offset by `delta` while preserving current velocity.
    pub fn shift_neighbor(&mut self, key: SlotKey, delta: f32, now: Instant) {
        if let Some(spring) = self.neighbors.get_mut(&key) {
            spring.shift_by(now, delta);
        } else {
            self.neighbors.insert(
                key,
                AnalyticalSpring::new(
                    now,
                    delta,
                    0.0,
                    0.0,
                    DRAG_TUNING.neighbor_omega,
                    DRAG_TUNING.neighbor_zeta,
                ),
            );
        }
    }

    /// Advance animation state, prune settled springs, fire landing glow when entering
    /// target proximity, and return whether another animation frame is needed.
    pub fn tick(&mut self, now: Instant, dpi_scale: f32) -> bool {
        let pos_eps = settle_pos_eps(dpi_scale);
        let norm_eps = settle_norm_eps(dpi_scale);

        // Prune settled neighbor springs.
        self.neighbors
            .retain(|_, spring| !spring.is_settled(now, pos_eps));

        // Update floating card state.
        let mut finish_floating = false;
        if let Some(card) = self.floating.as_mut() {
            match &mut card.phase {
                FloatingPhase::Dragging { .. } => {
                    // Decay stored pointer velocity smoothly when cursor is still.
                    let dt = now.saturating_duration_since(card.last_vel_at).as_secs_f32();
                    if dt > 0.0 && card.vel_x.abs() > 0.1 {
                        card.vel_x *= (-dt / DRAG_TUNING.vel_tau_s).exp();
                        card.last_vel_at = now;
                        if card.vel_x.abs() < 1.0 {
                            card.vel_x = 0.0;
                        }
                    }
                }
                FloatingPhase::Settling {
                    offset,
                    glow_allowed,
                    glow_triggered,
                    ..
                } => {
                    let (cur_off, _) = offset.eval(now);
                    if *glow_allowed && !*glow_triggered {
                        if cur_off.abs() <= card.base_width.max(1.0) * DRAG_TUNING.glow_trigger_ratio
                        {
                            *glow_triggered = true;
                            self.glow = Some(LandingGlow {
                                key: card.key.clone(),
                                started_at: now,
                            });
                        }
                    }
                    if offset.is_settled(now, pos_eps) && card.lift.is_settled(now, norm_eps) {
                        finish_floating = true;
                    }
                }
            }
        }
        if finish_floating {
            self.floating = None;
        }

        // Prune finished landing glow.
        if self.glow.as_ref().is_some_and(|g| g.is_done(now)) {
            self.glow = None;
        }

        self.is_animating(now, dpi_scale)
    }

    /// True if any spring, velocity stretch, or landing glow still requires frames.
    pub fn is_animating(&self, now: Instant, dpi_scale: f32) -> bool {
        let pos_eps = settle_pos_eps(dpi_scale);
        let norm_eps = settle_norm_eps(dpi_scale);

        if !self.neighbors.is_empty() || self.glow.is_some() {
            return true;
        }
        if let Some(card) = &self.floating {
            match &card.phase {
                FloatingPhase::Settling { .. } => return true,
                FloatingPhase::Dragging { .. } => {
                    if !card.lift.is_settled(now, norm_eps) {
                        return true;
                    }
                    if Self::velocity_stretch_px(card.vel_x) > pos_eps {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Current horizontal FLIP offset for a neighbor slot (0.0 when settled).
    pub fn neighbor_offset(&self, key: &SlotKey, now: Instant) -> f32 {
        self.neighbors
            .get(key)
            .map_or(0.0, |spring| spring.eval(now).0)
    }

    /// Current landing glow intensity `[0.0, 1.0]` for an in-flow slot (after handoff).
    pub fn landing_glow_for(&self, key: &SlotKey, now: Instant) -> f32 {
        self.glow
            .as_ref()
            .filter(|g| &g.key == key)
            .map_or(0.0, |g| g.intensity(now))
    }

    /// Compute the floating card's visual rect, lift, and glow for this frame.
    pub fn floating_visual(&self, now: Instant) -> Option<FloatingVisual> {
        let card = self.floating.as_ref()?;
        let lift = card.lift.eval(now).0.max(0.0);
        let (x, stretch) = match &card.phase {
            FloatingPhase::Dragging { visual_x, .. } => {
                (*visual_x, Self::velocity_stretch_px(card.vel_x) * lift.min(1.0))
            }
            FloatingPhase::Settling {
                target_left,
                offset,
                ..
            } => (target_left + offset.eval(now).0, 0.0),
        };

        let grow_x = DRAG_TUNING.lift_grow_x_px * lift + stretch;
        let grow_y = DRAG_TUNING.lift_grow_y_px * lift;
        let lift_y = DRAG_TUNING.lift_y_px * lift;

        let width = card.base_width + grow_x;
        let height = card.base_height + grow_y;
        let left = x - grow_x * 0.5;
        let top = card.base_y - grow_y * 0.5 - lift_y;
        let landing_glow = self.landing_glow_for(&card.key, now);

        Some(FloatingVisual {
            left,
            top,
            width,
            height,
            base_width: card.base_width,
            base_height: card.base_height,
            lift,
            landing_glow,
        })
    }

    /// Resting `x` currently remembered for `key` (useful as fallback target on cancel/drop).
    pub fn remembered_resting_x(&self, key: &SlotKey) -> Option<f32> {
        self.last_resting
            .iter()
            .find(|(k, _, _)| k == key)
            .map(|(_, x, _)| *x)
    }

    /// Clear all motion immediately (e.g. track mode changed mid-drag).
    pub fn clear(&mut self) {
        self.floating = None;
        self.neighbors.clear();
        self.glow = None;
    }

    fn velocity_stretch_px(vel_x: f32) -> f32 {
        let speed = vel_x.abs();
        if speed < 1.0 {
            return 0.0;
        }
        DRAG_TUNING.stretch_max_px * (speed / DRAG_TUNING.stretch_vel_scale).tanh()
    }

    fn clamped_drag_x(
        raw_x: f32,
        card_width: f32,
        track_min_x: f32,
        track_max_x: f32,
        bar_width: f32,
    ) -> f32 {
        let max_slot_x = (track_max_x - card_width).max(track_min_x);
        let banded = rubber_band(
            raw_x,
            track_min_x,
            max_slot_x,
            DRAG_TUNING.max_overscroll_px,
        );
        // Never allow the dragged card outside the window bounds.
        let win_max = (bar_width - card_width).max(0.0);
        banded.clamp(0.0, win_max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn analytical_spring_c1_continuity_on_mid_flight_retarget() {
        let t0 = Instant::now();
        let mut spring = AnalyticalSpring::new(t0, 0.0, 0.0, 120.0, 24.0, 1.0);

        // Halfway through flight, retarget to a different destination.
        let t1 = t0 + ms(35);
        let (x_before, v_before) = spring.eval(t1);
        assert!(x_before > 10.0 && x_before < 110.0);
        assert!(v_before > 100.0);

        spring.retarget(t1, -40.0, 24.0, 1.0);
        let (x_after, v_after) = spring.eval(t1);
        assert!((x_after - x_before).abs() < 1e-4, "position must be C0 continuous");
        assert!((v_after - v_before).abs() < 1e-3, "velocity must be C1 continuous");

        // Just after retarget, position still moves briefly in +v direction before reversing.
        let (x_next, _) = spring.eval(t1 + ms(1));
        assert!(x_next > x_after);

        // Eventually settles at -40.0 within DPI-derived threshold.
        assert!(spring.is_settled(t1 + ms(600), settle_pos_eps(1.5)));
        let (x_end, _) = spring.eval(t1 + ms(600));
        assert!((x_end - (-40.0)).abs() < settle_pos_eps(1.5));
    }

    #[test]
    fn underdamped_spring_c1_continuity_and_bounded_overshoot() {
        let t0 = Instant::now();
        let mut spring =
            AnalyticalSpring::new(t0, 0.0, 0.0, 1.0, DRAG_TUNING.lift_omega, DRAG_TUNING.lift_zeta);

        let mut peak = 0.0f32;
        for step in 0..=400 {
            let (x, _) = spring.eval(t0 + Duration::from_micros(step * 1000));
            peak = peak.max(x);
        }
        // zeta = 0.72 -> analytic overshoot is ~3.8%, so peak should stay under 1.05
        assert!(peak > 1.01 && peak < 1.05, "unexpected peak={peak}");

        // Retarget mid-overshoot to 0.0 (critically damped lower).
        let t_mid = t0 + ms(90);
        let (x_b, v_b) = spring.eval(t_mid);
        spring.retarget(t_mid, 0.0, DRAG_TUNING.lower_omega, DRAG_TUNING.lower_zeta);
        let (x_a, v_a) = spring.eval(t_mid);
        assert!((x_a - x_b).abs() < 1e-5);
        assert!((v_a - v_b).abs() < 1e-4);
    }

    #[test]
    fn rubber_band_is_exact_inside_and_bounded_outside() {
        assert_eq!(rubber_band(150.0, 100.0, 400.0, 22.0), 150.0);
        let left_pull = rubber_band(50.0, 100.0, 400.0, 22.0);
        assert!(left_pull < 100.0 && left_pull > 100.0 - 22.0);
        let far_right = rubber_band(10_000.0, 100.0, 400.0, 22.0);
        assert!((far_right - 422.0).abs() < 1e-3);
    }

    #[test]
    fn neighbor_flip_preserves_screen_position_and_velocity_on_unequal_width_reversal() {
        let t0 = Instant::now();
        let mut motion = DragMotionState::new();
        let a = SlotKey::Pin("a".into()); // 50px pin
        let b = SlotKey::Window(1); // 164px window
        let c = SlotKey::Window(2); // 164px window
        let gap = 6.0;

        // Initial resting positions: A=100(50), B=156(164), C=326(164)
        motion.sync_resting_snapshot(vec![
            (a.clone(), 100.0, 50.0),
            (b.clone(), 156.0, 164.0),
            (c.clone(), 326.0, 164.0),
        ]);
        motion.begin_drag(t0, a.clone(), 100.0, 5.0, 50.0, 50.0, 125.0, 132.0, 100.0, 490.0, 1200.0);

        // Swap A past B -> [B(100..264), A(270..320), C(326..490)]
        let t1 = t0 + ms(20);
        let a_new_x = motion.apply_order_change(t1, &[b.clone(), a.clone(), c.clone()], gap);
        assert_eq!(a_new_x, Some(270.0));
        // Right at swap moment, B's visual screen x = new_x(100) + offset(+56) = 156 (zero jump!)
        assert!((100.0 + motion.neighbor_offset(&b, t1) - 156.0).abs() < 1e-4);
        assert_eq!(motion.neighbor_offset(&c, t1), 0.0);

        // 15ms later while B is mid-flight, reverse back -> [A(100..150), B(156..320), C(326..490)]
        let t2 = t1 + ms(15);
        let b_screen_before = 100.0 + motion.neighbor_offset(&b, t2);
        let b_vel_before = motion.neighbors.get(&b).unwrap().eval(t2).1;
        assert!(b_vel_before < -100.0);

        motion.apply_order_change(t2, &[a.clone(), b.clone(), c.clone()], gap);
        let b_screen_after = 156.0 + motion.neighbor_offset(&b, t2);
        let b_vel_after = motion.neighbors.get(&b).unwrap().eval(t2).1;
        assert!(
            (b_screen_after - b_screen_before).abs() < 1e-3,
            "reversal must preserve B screen x: before={b_screen_before} after={b_screen_after}"
        );
        assert!(
            (b_vel_after - b_vel_before).abs() < 1e-2,
            "reversal must preserve B velocity: before={b_vel_before} after={b_vel_after}"
        );
    }

    #[test]
    fn lifted_tab_stays_strictly_inside_60px_bar_height() {
        let t0 = Instant::now();
        let mut motion = DragMotionState::new();
        let key = SlotKey::Window(42);
        motion.begin_drag(t0, key, 200.0, 5.0, 164.0, 50.0, 280.0, 290.0, 100.0, 800.0, 1200.0);

        for step in 0..=300 {
            let t = t0 + Duration::from_millis(step);
            let vis = motion.floating_visual(t).unwrap();
            assert!(
                vis.top >= 1.5,
                "top={} too close to 0px ui_hwnd clip edge at step={step}",
                vis.top
            );
            assert!(
                vis.top + vis.height <= 56.0,
                "bottom={} leaves <4px shadow clearance at step={step}",
                vis.top + vis.height
            );
        }
    }

    #[test]
    fn drop_triggers_landing_glow_and_eventually_stops_animating() {
        let t0 = Instant::now();
        let mut motion = DragMotionState::new();
        let key = SlotKey::Window(7);
        motion.begin_drag(t0, key.clone(), 100.0, 5.0, 160.0, 50.0, 140.0, 220.0, 100.0, 600.0, 1200.0);

        let t_drop = t0 + ms(80);
        motion.end_drag(t_drop, 260.0, true);
        assert!(motion.is_animating(t_drop, 1.5));

        let mut saw_glow = false;
        let mut settled_at = None;
        for step in 1..=1200 {
            let t = t_drop + Duration::from_millis(step);
            let active = motion.tick(t, 1.5);
            if motion.landing_glow_for(&key, t) > 0.2 {
                saw_glow = true;
            }
            if !active {
                settled_at = Some(step);
                break;
            }
        }
        assert!(saw_glow, "landing glow must trigger as card enters target slot");
        assert!(
            settled_at.is_some(),
            "animation must cleanly converge and stop requesting frames"
        );
        assert!(motion.floating_key().is_none());
    }

    #[test]
    fn regrab_mid_settle_preserves_continuity() {
        let t0 = Instant::now();
        let mut motion = DragMotionState::new();
        let key = SlotKey::Window(9);
        motion.begin_drag(t0, key.clone(), 100.0, 5.0, 160.0, 50.0, 140.0, 260.0, 100.0, 600.0, 1200.0);
        let t_drop = t0 + ms(100);
        motion.end_drag(t_drop, 100.0, true);

        let t_regrab = t_drop + ms(40);
        let vis_before = motion.floating_visual(t_regrab).unwrap();
        assert!(vis_before.lift > 0.1 && vis_before.lift < 1.0);

        motion.begin_drag(
            t_regrab,
            key,
            100.0,
            5.0,
            160.0,
            50.0,
            vis_before.left + 40.0,
            vis_before.left + 40.0,
            100.0,
            600.0,
            1200.0,
        );
        let vis_after = motion.floating_visual(t_regrab).unwrap();
        assert!(
            (vis_after.lift - vis_before.lift).abs() < 1e-4,
            "re-grabbing mid-settle must preserve lift without snapping"
        );
    }

    #[test]
    fn sync_live_layout_flips_neighbors_by_center_only_on_order_change() {
        let t0 = Instant::now();
        let mut state = DragMotionState::new();
        let a = SlotKey::Pin("a".into());
        let b = SlotKey::Pin("b".into());
        let c = SlotKey::Pin("c".into());

        state.sync_live_layout(
            t0,
            vec![
                (a.clone(), 100.0, 56.0),
                (b.clone(), 164.0, 52.0),
                (c.clone(), 224.0, 46.0),
            ],
        );
        state.begin_drag(
            t0,
            a.clone(),
            100.0,
            10.0,
            56.0,
            46.0,
            128.0,
            136.0,
            100.0,
            270.0,
            800.0,
        );

        let t1 = t0 + ms(16);
        state.sync_live_layout(
            t1,
            vec![
                (a.clone(), 98.0, 54.0),
                (b.clone(), 160.0, 56.0),
                (c.clone(), 224.0, 48.0),
            ],
        );
        assert_eq!(state.neighbor_offset(&b, t1), 0.0);
        assert_eq!(state.neighbor_offset(&c, t1), 0.0);

        let t2 = t1 + ms(16);
        let float_rect = state.sync_live_layout(
            t2,
            vec![
                (b.clone(), 100.0, 52.0),
                (a.clone(), 160.0, 56.0),
                (c.clone(), 224.0, 48.0),
            ],
        );
        assert_eq!(float_rect, Some((160.0, 56.0)));
        assert!((state.neighbor_offset(&b, t2) - 62.0).abs() < 1e-3);
        assert_eq!(state.neighbor_offset(&a, t2), 0.0);
        assert_eq!(state.neighbor_offset(&c, t2), 0.0);
    }

    #[test]
    fn update_settle_target_preserves_visual_center_when_wave_width_changes() {
        let t0 = Instant::now();
        let mut state = DragMotionState::new();
        let a = SlotKey::Pin("a".into());

        state.begin_drag(
            t0,
            a.clone(),
            100.0,
            10.0,
            60.0,
            46.0,
            130.0,
            190.0,
            100.0,
            400.0,
            800.0,
        );
        let t1 = t0 + ms(32);
        state.end_drag(t1, 200.0, false);

        let t2 = t1 + ms(20);
        let before = state.floating_visual(t2).expect("settling visual");
        let center_before = before.left + before.width * 0.5;

        state.update_settle_target(t2, 206.0, 10.0, 48.0);
        let after = state
            .floating_visual(t2)
            .expect("settling visual after retarget");
        let center_after = after.left + after.width * 0.5;
        assert!(
            (center_after - center_before).abs() < 1e-3,
            "visual center jumped from {center_before} to {center_after}"
        );
    }

    #[test]
    fn drop_settle_never_overshoots_even_with_high_release_velocity() {
        let t0 = Instant::now();
        let mut state = DragMotionState::new();
        let a = SlotKey::Pin("a".into());

        state.begin_drag(
            t0,
            a.clone(),
            100.0,
            10.0,
            56.0,
            46.0,
            128.0,
            140.0,
            100.0,
            500.0,
            800.0,
        );
        // Simulate fast rightward drag right up to near target_x = 200.0
        for step in 1..=8 {
            let t = t0 + ms(step * 4);
            state.update_pointer(t, 140.0 + step as f32 * 10.5, 100.0, 500.0, 800.0);
        }
        let t_drop = t0 + ms(32);
        let vis_at_drop = state.floating_visual(t_drop).unwrap();
        let start_center = vis_at_drop.left + vis_at_drop.width * 0.5;
        let target_x = 200.0;
        let target_center = target_x + 28.0;
        assert!(start_center < target_center);

        state.end_drag(t_drop, target_x, false);
        let mut prev_center = start_center;
        for step in 1..=500 {
            let t = t_drop + ms(step);
            state.tick(t, 2.0);
            let Some(vis) = state.floating_visual(t) else {
                break;
            };
            let cx = vis.left + vis.width * 0.5;
            assert!(
                cx <= target_center + 1e-3,
                "settle overshot target_center={target_center} at step={step} (cx={cx})"
            );
            assert!(
                cx >= prev_center - 1e-3,
                "settle reversed direction at step={step} (prev={prev_center}, cx={cx})"
            );
            prev_center = cx;
        }
        assert!(state.floating_key().is_none());
        assert!((prev_center - target_center).abs() <= settle_pos_eps(2.0) + 0.05);
    }

    #[test]
    fn wave_settle_handoff_is_subpixel_continuous_while_target_drifts() {
        let t0 = Instant::now();
        let mut state = DragMotionState::new();
        let a = SlotKey::Pin("a".into());

        state.sync_live_layout(t0, vec![(a.clone(), 100.0, 62.0)]);
        state.begin_drag(
            t0,
            a.clone(),
            100.0,
            10.0,
            62.0,
            46.0,
            131.0,
            165.0,
            80.0,
            400.0,
            800.0,
        );
        let t_drop = t0 + ms(32);
        state.end_drag(t_drop, 120.0, false);

        let mut last_cx = 0.0f32;
        let mut last_lift = 1.0f32;
        let mut final_target_cx = 0.0f32;
        for step in 1..=600 {
            let t = t_drop + ms(step);
            // Simulate dock_wave gently collapsing width 62 -> 46 and shifting center smoothly.
            let frac = (step as f32 / 220.0).min(1.0);
            let live_w = 62.0 - 16.0 * frac;
            let live_x = 120.0 + 8.0 * frac;
            final_target_cx = live_x + live_w * 0.5;

            state.sync_live_layout(t, vec![(a.clone(), live_x, live_w)]);
            state.update_settle_target(t, live_x, 10.0, live_w);
            state.tick(t, 2.0);
            if let Some(vis) = state.floating_visual(t) {
                last_cx = vis.left + vis.width * 0.5;
                last_lift = vis.lift;
            } else {
                break;
            }
        }
        assert!(state.floating_key().is_none());
        assert!(
            (last_cx - final_target_cx).abs() <= 0.2,
            "handoff X jumped: last_cx={last_cx} target_cx={final_target_cx}"
        );
        assert!(
            last_lift <= 0.006,
            "handoff lift was too large: last_lift={last_lift}"
        );
    }

    #[test]
    fn wave_collapse_never_causes_pursuit_lag_on_settled_drop() {
        let t0 = Instant::now();
        let mut state = DragMotionState::new();
        let a = SlotKey::Pin("a".into());

        // User drops icon right near its slot center, then immediately leaves the Dock so
        // `dock_wave` collapses rapidly (shifting the slot center left by 30dp over 250ms).
        state.sync_live_layout(t0, vec![(a.clone(), 400.0, 62.0)]);
        state.begin_drag(
            t0,
            a.clone(),
            400.0,
            10.0,
            62.0,
            46.0,
            431.0,
            435.0,
            100.0,
            700.0,
            900.0,
        );
        let t_drop = t0 + ms(32);
        state.end_drag(t_drop, 400.0, false);

        let initial_err = {
            let vis = state.floating_visual(t_drop).unwrap();
            ((vis.left + vis.width * 0.5) - 431.0).abs()
        };
        let mut prev_err = initial_err;
        for step in 1..=500 {
            let t = t_drop + ms(step);
            let frac = 1.0 - (-14.0 * (step as f32 / 1000.0)).exp();
            let live_w = 62.0 - 16.0 * frac;
            let live_center = 431.0 - 30.0 * frac;
            let live_x = live_center - live_w * 0.5;

            state.sync_live_layout(t, vec![(a.clone(), live_x, live_w)]);
            state.update_settle_target(t, live_x, 10.0, live_w);
            state.tick(t, 2.0);
            let Some(vis) = state.floating_visual(t) else {
                break;
            };
            let err = ((vis.left + vis.width * 0.5) - live_center).abs();
            assert!(
                err <= prev_err + 1e-3,
                "wave collapse introduced pursuit lag at step={step}: prev_err={prev_err}, err={err}"
            );
            prev_err = err;
        }
        assert!(state.floating_key().is_none());
        assert!(prev_err <= settle_pos_eps(2.0) + 0.05);
    }
}

//! Pure spring kinematics, liquid morph geometry, hover-glow animation, and frame telemetry.

use crate::glass::bridge::{self, PlateRequest};
use crate::layout::PhysRect;

const LIQUID_OPEN_DURATION_SEC: f32 = 0.23;
const LIQUID_OPEN_BOUNCE: f32 = 0.13;
const LIQUID_CLOSE_DURATION_SEC: f32 = 0.17;
const LIQUID_CLOSE_BOUNCE: f32 = 0.04;
const LIQUID_LEAD_EXP: f32 = 1.60;
const LIQUID_FOLLOW_EXP: f32 = 1.40;
/// Keeps the expanding/closing menu genuinely droplet-round before relaxing into card corners.
const LIQUID_OPEN_ROUND_RATIO: f32 = 0.48;
const LIQUID_MORPH_ROUND_BUMP_LOGICAL: f32 = 12.0;
const LIQUID_CONTENT_BLUR_LOGICAL: f32 = 6.2;
const LIQUID_OLD_BLUR_LOGICAL: f32 = 4.6;
/// Peak optical rim refraction of menu content inside the inflating/morphing liquid glass droplet.
const LIQUID_REFRACT_LOGICAL: f32 = 22.0;
/// Maximum horizontal center distance (logical px) for in-place liquid morphing.
/// Beyond this threshold, a menu opens freshly from its own taskbar anchor instead of crossing the screen.
pub(super) const LIQUID_MORPH_MAX_DIST_LOGICAL: f32 = 420.0;

#[inline]
fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
fn smoothstep_f32(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0).max(1e-4)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

pub(super) fn union_rect(a: PhysRect, b: PhysRect) -> PhysRect {
    PhysRect {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct LiquidBox {
    pub(super) cx: f32,
    pub(super) cy: f32,
    pub(super) hx: f32,
    pub(super) hy: f32,
    pub(super) r: f32,
}

impl LiquidBox {
    pub(super) fn from_content(rect: PhysRect, corner_px: f32) -> Self {
        let hx = (rect.width().max(1) as f32) * 0.5;
        let hy = (rect.height().max(1) as f32) * 0.5;
        Self {
            cx: rect.left as f32 + hx,
            cy: rect.top as f32 + hy,
            hx,
            hy,
            r: corner_px.min(hx).min(hy).max(1.0),
        }
    }

    /// Compact pill droplet emerging from the taskbar button top edge, kept safely inside `plate`.
    pub(super) fn anchor_seed(anchor: Option<PhysRect>, target: Self, plate: PhysRect, scale: f32) -> Self {
        let scale = scale.max(1.0);
        let hy = (14.0 * scale).min(target.hy * 0.45).max(4.0);
        let hx = match anchor {
            Some(btn) if btn.width() > 2 => {
                (btn.width() as f32 * 0.42).clamp(24.0 * scale, (target.hx * 0.68).max(24.0 * scale))
            }
            _ => (target.hx * 0.52).clamp(26.0 * scale, 64.0 * scale),
        }
        .min(target.hx);

        let desired_cx = match anchor {
            Some(btn) => (btn.left + btn.right) as f32 * 0.5,
            None => target.cx,
        };
        let min_cx = target.cx - (target.hx - hx).max(0.0);
        let max_cx = target.cx + (target.hx - hx).max(0.0);
        let cx = desired_cx.clamp(min_cx, max_cx);

        let max_cy = (plate.bottom as f32 - hy - 6.0 * scale).max(target.cy);
        let desired_cy = target.cy + target.hy + 6.0 * scale;
        let cy = desired_cy.min(max_cy);
        Self {
            cx,
            cy,
            hx,
            hy,
            r: hx.min(hy),
        }
    }

    pub(super) fn bounds_with_pad(self, pad: i32) -> PhysRect {
        PhysRect {
            left: (self.cx - self.hx).floor() as i32 - pad,
            top: (self.cy - self.hy).floor() as i32 - pad,
            right: (self.cx + self.hx).ceil() as i32 + pad,
            bottom: (self.cy + self.hy).ceil() as i32 + pad,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Spring1D {
    x: f32,
    v: f32,
}

impl Spring1D {
    pub(super) fn settled(x: f32) -> Self {
        Self { x, v: 0.0 }
    }

    /// 4-substep semi-implicit Euler matching SwiftUI / Glass HQ `stepSpring`.
    pub(super) fn step_dt(&mut self, target: f32, duration_sec: f32, bounce: f32, dt: f32) -> bool {
        let dt = dt.clamp(0.0, 0.05);
        if dt <= 0.0 {
            return !self.is_settled(target);
        }
        let omega = std::f32::consts::TAU / duration_sec.max(0.08);
        let zeta = 1.0 - bounce.clamp(0.0, 0.90);
        let h = dt * 0.25;
        for _ in 0..4 {
            let acc = -omega * omega * (self.x - target) - 2.0 * zeta * omega * self.v;
            self.v += acc * h;
            self.x += self.v * h;
        }
        if self.is_settled(target) {
            self.x = target;
            self.v = 0.0;
            false
        } else {
            true
        }
    }

    pub(super) fn is_settled(self, target: f32) -> bool {
        (self.x - target).abs() < 0.0008 && self.v.abs() < 0.006
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MotionMode {
    FadeOnly,
    LiquidOpen,
    LiquidMorph,
    LiquidClose,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct MotionFrame {
    pub(super) cur_box: LiquidBox,
    pub(super) plate_opacity: f32,
    /// Opacity exposed to external child carriers (such as live DWM preview thumbnails):
    /// holds back during `Tooltip -> Preview` glass expansion so thumbnails never protrude
    /// outside the growing glass capsule, then fades in smoothly once enclosed.
    pub(super) content_opacity: f32,
    pub(super) new_opacity: f32,
    pub(super) new_blur_px: f32,
    pub(super) new_scale: f32,
    pub(super) new_offset_px: [f32; 2],
    pub(super) old_opacity: f32,
    pub(super) old_blur_px: f32,
    pub(super) old_scale: f32,
    pub(super) old_offset_px: [f32; 2],
    pub(super) refract_px: f32,
    pub(super) motion_energy: f32,
}

fn eval_liquid_box(
    from: LiquidBox,
    to: LiquidBox,
    p: f32,
    along_y: bool,
    is_morph: bool,
    plump_corners: bool,
    scale: f32,
) -> LiquidBox {
    let ease_axis = |leads: bool| -> f32 {
        if p >= 1.0 {
            p
        } else {
            let cp = p.max(0.0);
            if leads {
                1.0 - (1.0 - cp).powf(LIQUID_LEAD_EXP)
            } else {
                cp.powf(LIQUID_FOLLOW_EXP)
            }
        }
    };
    let px = ease_axis(!along_y);
    let py = ease_axis(along_y);

    let hx = lerp_f32(from.hx, to.hx, px).max(2.0);
    let hy = lerp_f32(from.hy, to.hy, py).max(2.0);
    let cx = lerp_f32(from.cx, to.cx, px);
    let cy = lerp_f32(from.cy, to.cy, py);

    let half = hx.min(hy);
    let far = p.clamp(0.0, 1.0);
    let own = lerp_f32(from.r.min(from.hx).min(from.hy), to.r.min(half), far);
    let r = if !plump_corners {
        own.min(half)
    } else if is_morph {
        let bump = LIQUID_MORPH_ROUND_BUMP_LOGICAL * scale.max(1.0);
        let mid_plump = (far * std::f32::consts::PI).sin() * 0.85;
        lerp_f32(own, (own + bump).min(half), mid_plump).min(half)
    } else {
        let liquid_round = (2.0 * LIQUID_OPEN_ROUND_RATIO * half).max(own).min(half);
        let round_mix = 1.0 - smoothstep_f32(0.35, 0.82, far);
        lerp_f32(own, liquid_round, round_mix).min(half)
    };

    LiquidBox { cx, cy, hx, hy, r: r.max(1.0) }
}

pub(super) struct LiquidMotion {
    pub(super) mode: MotionMode,
    from_box: LiquidBox,
    to_box: LiquidBox,
    pub(super) cur_box: LiquidBox,
    prev_content_box: Option<LiquidBox>,
    pub(super) canvas_plate: PhysRect,
    along_y: bool,
    plump_corners: bool,
    move_dir: [f32; 2],
    spring: Spring1D,
    moving: bool,
    last_tick: std::time::Instant,
}

impl LiquidMotion {
    pub(super) fn idle() -> Self {
        let zero_box = LiquidBox {
            cx: 0.0,
            cy: 0.0,
            hx: 1.0,
            hy: 1.0,
            r: 1.0,
        };
        Self {
            mode: MotionMode::FadeOnly,
            from_box: zero_box,
            to_box: zero_box,
            cur_box: zero_box,
            prev_content_box: None,
            canvas_plate: PhysRect {
                left: 0,
                top: 0,
                right: 1,
                bottom: 1,
            },
            along_y: true,
            plump_corners: true,
            move_dir: [0.0, -1.0],
            spring: Spring1D::settled(1.0),
            moving: false,
            last_tick: std::time::Instant::now(),
        }
    }

    pub(super) fn is_liquid(&self) -> bool {
        self.mode != MotionMode::FadeOnly
    }

    pub(super) fn is_moving(&self) -> bool {
        self.is_liquid() && self.moving
    }

    pub(super) fn start_fade_only(&mut self, request: &PlateRequest) -> PhysRect {
        let target = LiquidBox::from_content(request.content, request.corner_px);
        self.mode = MotionMode::FadeOnly;
        self.from_box = target;
        self.to_box = target;
        self.cur_box = target;
        self.prev_content_box = None;
        self.canvas_plate = request.plate;
        self.spring = Spring1D::settled(1.0);
        self.moving = false;
        self.last_tick = std::time::Instant::now();
        self.canvas_plate
    }

    /// Transitions a settled or mid-morph preview back to `FadeOnly` while preserving its
    /// current `canvas_plate` and `cur_box` so closing fades out in place without snapping.
    pub(super) fn switch_to_fade_only(&mut self) {
        self.mode = MotionMode::FadeOnly;
        self.prev_content_box = None;
        self.spring = Spring1D::settled(1.0);
        self.moving = false;
    }

    pub(super) fn start_open_fresh(&mut self, request: &PlateRequest) -> PhysRect {
        let target = LiquidBox::from_content(request.content, request.corner_px);
        let seed = LiquidBox::anchor_seed(request.anchor, target, request.plate, request.scale);
        self.mode = MotionMode::LiquidOpen;
        self.from_box = seed;
        self.to_box = target;
        self.cur_box = seed;
        self.prev_content_box = None;
        self.canvas_plate = request.plate;
        self.along_y = true;
        self.plump_corners = request.kind != bridge::PopupKind::Tooltip;
        self.move_dir = [0.0, -1.0];
        self.spring = Spring1D { x: 0.0, v: 0.0 };
        self.moving = true;
        // Advance one 8ms half-frame immediately so frame 0 renders the emerging liquid
        // droplet on the very first VSync instead of spending a full VSync at opacity 0.
        self.step_dt(request.scale, 0.008);
        self.last_tick = std::time::Instant::now();
        self.canvas_plate
    }

    pub(super) fn start_morph(
        &mut self,
        prev_live_box: LiquidBox,
        prev_content_box: LiquidBox,
        prev_plate: PhysRect,
        request: &PlateRequest,
    ) -> PhysRect {
        let target = LiquidBox::from_content(request.content, request.corner_px);
        let dx = target.cx - prev_live_box.cx;
        let dy = target.cy - prev_live_box.cy;
        let dw = (target.hx - prev_live_box.hx).abs();
        let dh = (target.hy - prev_live_box.hy).abs();
        let scale = request.scale.max(1.0);
        let pad = crate::theme::plate_outset_px(request.material, scale);
        let live_plate = prev_live_box.bounds_with_pad(pad);
        let canvas = union_rect(union_rect(prev_plate, live_plate), request.plate);

        let carry_v = if self.moving {
            (self.spring.v.abs() * 0.22).min(1.6)
        } else {
            0.0
        };

        self.mode = MotionMode::LiquidMorph;
        self.from_box = prev_live_box;
        self.to_box = target;
        self.cur_box = prev_live_box;
        self.prev_content_box = Some(prev_content_box);
        self.canvas_plate = canvas;
        self.along_y = (dy.abs() + dh) >= (dx.abs() + dw);
        self.plump_corners = request.kind == bridge::PopupKind::Menu;
        self.move_dir = [
            (dx / (90.0 * scale)).clamp(-1.0, 1.0),
            (dy / (70.0 * scale)).clamp(-1.0, 1.0),
        ];
        self.spring = Spring1D { x: 0.0, v: carry_v };
        self.moving = true;
        self.last_tick = std::time::Instant::now();
        self.canvas_plate
    }

    pub(super) fn start_close(&mut self, request: &PlateRequest) {
        let target = LiquidBox::from_content(request.content, request.corner_px);
        let seed = LiquidBox::anchor_seed(request.anchor, target, self.canvas_plate, request.scale);
        self.from_box = self.cur_box;
        self.to_box = seed;
        self.prev_content_box = None;
        self.mode = MotionMode::LiquidClose;
        self.along_y = true;
        self.plump_corners = request.kind != bridge::PopupKind::Tooltip;
        self.move_dir = [0.0, 1.0];
        self.spring = Spring1D { x: 0.0, v: 0.0 };
        self.moving = true;
        // Advance one 8ms half-frame immediately so frame 0 begins tucking inward on
        // the very first VSync instead of duplicating the resting open state for a frame.
        self.step_dt(request.scale, 0.008);
        self.last_tick = std::time::Instant::now();
    }

    pub(super) fn step_dt(&mut self, scale: f32, dt: f32) {
        if !self.is_liquid() || !self.moving {
            return;
        }
        let (dur, bounce) = match self.mode {
            MotionMode::LiquidClose => (LIQUID_CLOSE_DURATION_SEC, LIQUID_CLOSE_BOUNCE),
            MotionMode::LiquidOpen | MotionMode::LiquidMorph => {
                (LIQUID_OPEN_DURATION_SEC, LIQUID_OPEN_BOUNCE)
            }
            MotionMode::FadeOnly => return,
        };
        self.moving = self.spring.step_dt(1.0, dur, bounce, dt);
        if self.mode == MotionMode::LiquidClose && self.spring.x >= 0.96 {
            // Once the closing droplet has faded completely (`plate_opacity == 0` at `0.96`),
            // finish immediately so `conceal()` clears on the next tick instead of ticking an
            // invisible ~200ms exponential tail.
            self.spring.x = 1.0;
            self.spring.v = 0.0;
            self.moving = false;
        }
        self.cur_box = eval_liquid_box(
            self.from_box,
            self.to_box,
            self.spring.x,
            self.along_y,
            self.mode == MotionMode::LiquidMorph,
            self.plump_corners,
            scale,
        );
    }

    pub(super) fn step(&mut self, scale: f32) {
        self.step_with_min_dt(scale, 0.0);
    }

    pub(super) fn step_with_min_dt(&mut self, scale: f32, min_dt: f32) {
        let now = std::time::Instant::now();
        let dt = now
            .saturating_duration_since(self.last_tick)
            .as_secs_f32()
            .max(min_dt);
        self.last_tick = now;
        self.step_dt(scale, dt);
    }

    pub(super) fn eval_frame(&self, req: &PlateRequest, fade_opacity: f32) -> MotionFrame {
        let scale = req.scale.max(1.0);
        let base_new = [
            (req.content.left - self.canvas_plate.left) as f32,
            (req.content.top - self.canvas_plate.top) as f32,
        ];
        match self.mode {
            MotionMode::FadeOnly => MotionFrame {
                cur_box: self.cur_box,
                plate_opacity: fade_opacity,
                content_opacity: fade_opacity,
                new_opacity: fade_opacity,
                new_blur_px: 0.0,
                new_scale: 1.0,
                new_offset_px: base_new,
                old_opacity: 0.0,
                old_blur_px: 0.0,
                old_scale: 1.0,
                old_offset_px: [0.0, 0.0],
                refract_px: 0.0,
                motion_energy: 0.0,
            },
            MotionMode::LiquidOpen => {
                let pc = self.spring.x.clamp(0.0, 1.0);
                let is_tooltip = req.kind == bridge::PopupKind::Tooltip;
                let plate_opacity = smoothstep_f32(0.0, 0.12, pc);
                let energy = if self.moving && !is_tooltip {
                    1.0 - smoothstep_f32(0.14, 0.88, pc)
                } else {
                    0.0
                };
                let new_a = if self.moving {
                    smoothstep_f32(0.08, 0.74, pc)
                } else {
                    1.0
                };
                let new_blur_px = if self.moving && !is_tooltip {
                    (1.0 - smoothstep_f32(0.12, 0.84, pc)) * LIQUID_CONTENT_BLUR_LOGICAL * scale
                } else {
                    0.0
                };
                let new_scale = if self.moving {
                    lerp_f32(if is_tooltip { 0.92 } else { 0.76 }, 1.0, smoothstep_f32(0.0, 0.88, pc))
                } else {
                    1.0
                };
                let ride_y = if self.moving {
                    (1.0 - new_a) * (if is_tooltip { 4.0 } else { 9.0 }) * scale
                } else {
                    0.0
                };
                MotionFrame {
                    cur_box: self.cur_box,
                    plate_opacity,
                    content_opacity: plate_opacity,
                    new_opacity: new_a,
                    new_blur_px,
                    new_scale,
                    new_offset_px: [base_new[0], base_new[1] + ride_y],
                    old_opacity: 0.0,
                    old_blur_px: 0.0,
                    old_scale: 1.0,
                    old_offset_px: [0.0, 0.0],
                    refract_px: energy * LIQUID_REFRACT_LOGICAL * scale,
                    motion_energy: energy,
                }
            }
            MotionMode::LiquidMorph => {
                let pc = self.spring.x.clamp(0.0, 1.0);
                let clean_hover =
                    matches!(req.kind, bridge::PopupKind::Tooltip | bridge::PopupKind::Preview);
                let energy = if self.moving && !clean_hover {
                    (pc * std::f32::consts::PI)
                        .sin()
                        .max((1.0 - smoothstep_f32(0.20, 0.88, pc)) * 0.85)
                } else {
                    0.0
                };
                let old_a = if self.moving {
                    1.0 - smoothstep_f32(0.0, 0.28, pc)
                } else {
                    0.0
                };
                let old_blur_px = if clean_hover {
                    0.0
                } else {
                    (1.0 - old_a) * LIQUID_OLD_BLUR_LOGICAL * scale
                };
                let old_scale = if clean_hover {
                    1.0
                } else {
                    lerp_f32(1.0, 0.86, 1.0 - old_a)
                };
                let old_box = self.prev_content_box.unwrap_or(self.from_box);
                let old_offset_px = [
                    old_box.cx - old_box.hx - self.canvas_plate.left as f32
                        + self.move_dir[0] * (if clean_hover { 3.0 } else { 8.0 }) * scale * (1.0 - old_a),
                    old_box.cy - old_box.hy - self.canvas_plate.top as f32
                        + self.move_dir[1] * (if clean_hover { 2.0 } else { 5.0 }) * scale * (1.0 - old_a),
                ];

                let new_a = if self.moving {
                    smoothstep_f32(0.18, 0.80, pc)
                } else {
                    1.0
                };
                let new_blur_px = if self.moving && !clean_hover {
                    (1.0 - smoothstep_f32(0.18, 0.85, pc)) * LIQUID_CONTENT_BLUR_LOGICAL * scale
                } else {
                    0.0
                };
                let new_scale = if self.moving && !clean_hover {
                    lerp_f32(0.84, 1.0, new_a)
                } else {
                    1.0
                };
                let ride_x = if self.moving {
                    -self.move_dir[0] * (if clean_hover { 3.0 } else { 9.0 }) * scale * (1.0 - new_a)
                } else {
                    0.0
                };
                let ride_y = if self.moving {
                    -self.move_dir[1] * (if clean_hover { 2.0 } else { 6.0 }) * scale * (1.0 - new_a)
                } else {
                    0.0
                };
                let content_opacity = if req.kind == bridge::PopupKind::Preview && self.moving {
                    smoothstep_f32(0.58, 0.96, pc)
                } else {
                    1.0
                };

                MotionFrame {
                    cur_box: self.cur_box,
                    plate_opacity: 1.0,
                    content_opacity,
                    new_opacity: new_a,
                    new_blur_px,
                    new_scale,
                    new_offset_px: [base_new[0] + ride_x, base_new[1] + ride_y],
                    old_opacity: old_a,
                    old_blur_px,
                    old_scale,
                    old_offset_px,
                    refract_px: energy * LIQUID_REFRACT_LOGICAL * 0.90 * scale,
                    motion_energy: energy,
                }
            }
            MotionMode::LiquidClose => {
                let pc = self.spring.x.clamp(0.0, 1.0);
                let is_tooltip = req.kind == bridge::PopupKind::Tooltip;
                let energy = if self.moving && !is_tooltip {
                    smoothstep_f32(0.0, 0.42, pc)
                } else {
                    0.0
                };
                let plate_opacity = if self.moving {
                    1.0 - smoothstep_f32(0.20, 0.96, pc)
                } else {
                    0.0
                };
                let out_a = if self.moving {
                    1.0 - smoothstep_f32(0.0, 0.36, pc)
                } else {
                    0.0
                };
                let blur_px = if is_tooltip {
                    0.0
                } else {
                    (1.0 - out_a) * LIQUID_OLD_BLUR_LOGICAL * scale
                };
                let new_scale = lerp_f32(
                    1.0,
                    if is_tooltip { 0.94 } else { 0.78 },
                    smoothstep_f32(0.0, 0.65, pc),
                );
                let ride_y = (1.0 - out_a) * (if is_tooltip { 4.0 } else { 9.0 }) * scale;
                MotionFrame {
                    cur_box: self.cur_box,
                    plate_opacity,
                    content_opacity: plate_opacity,
                    new_opacity: out_a,
                    new_blur_px: blur_px,
                    new_scale,
                    new_offset_px: [base_new[0], base_new[1] + ride_y],
                    old_opacity: 0.0,
                    old_blur_px: 0.0,
                    old_scale: 1.0,
                    old_offset_px: [0.0, 0.0],
                    refract_px: energy * LIQUID_REFRACT_LOGICAL * 0.85 * scale,
                    motion_energy: energy,
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]

pub(super) struct HoverGlowAnim {
    pub(super) center: [f32; 2],
    pub(super) half_size: [f32; 2],
    pub(super) cursor: [f32; 2],
    pub(super) strength: f32,
    pub(super) phase_sec: f32,
    last_tick: std::time::Instant,
}

impl HoverGlowAnim {
    pub(super) fn new() -> Self {
        Self {
            center: [0.0, 0.0],
            half_size: [64.0, 64.0],
            cursor: [0.0, 0.0],
            strength: 0.0,
            phase_sec: 0.0,
            last_tick: std::time::Instant::now(),
        }
    }

    pub(super) fn reset(&mut self) {
        self.strength = 0.0;
        self.last_tick = std::time::Instant::now();
    }

    pub(super) fn is_active(&self) -> bool {
        self.strength > 0.004
    }

    pub(super) fn step_dt(&mut self, target: Option<bridge::HoverGlowTarget>, dt: f32) {
        let dt = dt.clamp(0.0, 0.05);
        if let Some(t) = target {
            if self.strength <= 0.01 {
                self.center = t.center;
                self.half_size = t.half_size;
                self.cursor = t.cursor;
            } else {
                // Smooth card-to-card glide (~160ms) + slow watery drag on pointer micro-influence.
                let k_pos = 1.0 - (-dt * 12.0).exp();
                let k_cursor = 1.0 - (-dt * 4.5).exp();
                for i in 0..2 {
                    self.center[i] += (t.center[i] - self.center[i]) * k_pos;
                    self.half_size[i] += (t.half_size[i] - self.half_size[i]) * k_pos;
                    self.cursor[i] += (t.cursor[i] - self.cursor[i]) * k_cursor;
                }
            }
            // Gentle, unhurried fade-in (~260ms).
            let k_in = 1.0 - (-dt * 8.5).exp();
            self.strength = (self.strength + (1.0 - self.strength) * k_in).min(1.0);
            self.phase_sec = (self.phase_sec + dt) % 628.3185;
        } else if self.strength > 0.0 {
            // Gentle, unhurried fade-out (~240ms).
            let k_out = 1.0 - (-dt * 9.0).exp();
            self.strength *= 1.0 - k_out;
            self.phase_sec = (self.phase_sec + dt) % 628.3185;
            if self.strength < 0.004 {
                self.strength = 0.0;
            }
        }
    }

    pub(super) fn step(&mut self, target: Option<bridge::HoverGlowTarget>) {
        let now = std::time::Instant::now();
        let dt = now.saturating_duration_since(self.last_tick).as_secs_f32();
        self.last_tick = now;
        self.step_dt(target, dt);
    }
}

/// Lightweight per-transition frame pacing telemetry emitted ONLY when
/// `RUST_LOG=ShanGui::menu_perf=info` (or `debug`) is enabled.
pub(super) struct AnimTelemetry {
    active_mode: Option<MotionMode>,
    started_at: std::time::Instant,
    last_present: Option<std::time::Instant>,
    frames: u32,
    intervals: u32,
    busy_drops: u32,
    min_dt_ms: f32,
    max_dt_ms: f32,
    sum_dt_ms: f32,
}

impl AnimTelemetry {
    pub(super) fn new() -> Self {
        Self {
            active_mode: None,
            started_at: std::time::Instant::now(),
            last_present: None,
            frames: 0,
            intervals: 0,
            busy_drops: 0,
            min_dt_ms: f32::MAX,
            max_dt_ms: 0.0,
            sum_dt_ms: 0.0,
        }
    }

    pub(super) fn start(&mut self, mode: MotionMode) {
        self.finish();
        if mode == MotionMode::FadeOnly {
            return;
        }
        self.active_mode = Some(mode);
        self.started_at = std::time::Instant::now();
        self.last_present = None;
        self.frames = 0;
        self.intervals = 0;
        self.busy_drops = 0;
        self.min_dt_ms = f32::MAX;
        self.max_dt_ms = 0.0;
        self.sum_dt_ms = 0.0;
    }

    pub(super) fn has_presented(&self) -> bool {
        self.active_mode.is_some() && self.frames > 0
    }

    pub(super) fn record_present(&mut self, is_prefill: bool) {
        if self.active_mode.is_none() {
            return;
        }
        let now = std::time::Instant::now();
        if let Some(prev) = self.last_present {
            // Skip only the single cold-start queue-prefill slot of a latency-2 swap chain
            // (~0.3–1ms between frame 0 and frame 1) so steady-state VBlank cadence isn't
            // skewed upward; every real VBlank interval and every drop is recorded verbatim.
            if !is_prefill {
                let dt_ms = now.saturating_duration_since(prev).as_secs_f32() * 1000.0;
                self.min_dt_ms = self.min_dt_ms.min(dt_ms);
                self.max_dt_ms = self.max_dt_ms.max(dt_ms);
                self.sum_dt_ms += dt_ms;
                self.intervals += 1;
            }
        }
        self.last_present = Some(now);
        self.frames += 1;
    }

    pub(super) fn record_busy(&mut self) {
        if self.active_mode.is_some() {
            self.busy_drops += 1;
        }
    }

    pub(super) fn finish(&mut self) {
        let Some(mode) = self.active_mode.take() else {
            return;
        };
        if self.frames == 0 || !log::log_enabled!(target: "ShanGui::menu_perf", log::Level::Info) {
            return;
        }
        let total_ms = self.started_at.elapsed().as_secs_f32() * 1000.0;
        let (min_ms, avg_ms, max_ms, avg_fps) = if self.intervals > 0 {
            let avg = self.sum_dt_ms / self.intervals as f32;
            let fps = if avg > 0.01 { 1000.0 / avg } else { 0.0 };
            (self.min_dt_ms, avg, self.max_dt_ms, fps)
        } else {
            (0.0, 0.0, 0.0, 0.0)
        };
        log::info!(
            target: "ShanGui::menu_perf",
            "[menu_perf] mode={mode:?} frames={} total={total_ms:.0}ms fps={avg_fps:.1} dt_ms(min={min_ms:.1} avg={avg_ms:.1} max={max_ms:.1}) busy_drops={}",
            self.frames,
            self.busy_drops
        );
    }
}

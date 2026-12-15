//! Self-contained Apple iOS 26 Liquid Glass toggle switch.
//!
//! - Track: rendered 100% on GPU into `window_rt` (`to_track_gpu`, `0.00ms` CPU per frame).
//! - Resting thumb: compact crisp opaque white pill (`36×23`, `frost = 1.0`).
//! - Pressed / Crossing: expands smoothly (`1.45×`) with velocity-driven liquid stretch
//!   while melting `frost` from `1.0 -> 0.0` into a real 3D convex-dome Snell-refracting
//!   clear glass droplet (`shaders/glass_controls.hlsl`).
//! - Interactions: tap, press-and-hold, smooth drag (`>= 3px`), velocity flick (`>= 0.11 px/ms`).

use std::time::Instant;

use super::primitive::{GlassControlGpu, UiRect};
use super::spring::{Spring1D, lerp_f32};

pub const TOGGLE_TRACK_W: f32 = 48.0;
pub const TOGGLE_TRACK_H: f32 = 22.0;
const TRACK_PAD: f32 = 2.0;
const KNOB_W: f32 = 28.0;
const KNOB_H: f32 = 18.0;
const KNOB_TRAVEL: f32 = TOGGLE_TRACK_W - KNOB_W - TRACK_PAD * 2.0; // 16.0
const LENS_SCALE: f32 = 1.56;
const MAX_STRETCH: f32 = 0.045;
const DRAG_THRESHOLD_PX: f32 = 3.0;
const FLICK_SPEED_PX_PER_MS: f32 = 0.11;
const FLICK_WINDOW_MS: f32 = 80.0;

#[derive(Clone, Debug)]
pub struct GlassToggle {
    pub rect: UiRect,
    pub checked: bool,
    pos: Spring1D,
    press: Spring1D,
    stretch: f32,
    crossing: bool,
    pointer_down: bool,
    dragging: bool,
    drag_start_x: f32,
    drag_start_pos: f32,
    drag_target: f32,
    samples: Vec<(Instant, f32)>,
}

impl GlassToggle {
    pub fn new(x: f32, y: f32, checked: bool) -> Self {
        let init = if checked { 1.0 } else { 0.0 };
        Self {
            rect: UiRect::new(x, y, TOGGLE_TRACK_W, TOGGLE_TRACK_H),
            checked,
            pos: Spring1D::settled(init),
            press: Spring1D::settled(0.0),
            stretch: 0.0,
            crossing: false,
            pointer_down: false,
            dragging: false,
            drag_start_x: 0.0,
            drag_start_pos: init,
            drag_target: init,
            samples: Vec::with_capacity(8),
        }
    }

    pub fn set_checked_animated(&mut self, checked: bool) -> bool {
        if self.checked != checked {
            self.checked = checked;
            self.crossing = true;
            true
        } else {
            false
        }
    }

    pub fn hit_rect(&self) -> UiRect {
        UiRect::new(
            self.rect.x - 6.0,
            self.rect.y - 6.0,
            self.rect.w + 12.0,
            self.rect.h + 12.0,
        )
    }

    pub fn on_pointer_down(&mut self, lx: f32, ly: f32) -> bool {
        if !self.hit_rect().contains(lx, ly) {
            return false;
        }
        self.pointer_down = true;
        self.dragging = false;
        self.drag_start_x = lx;
        self.drag_start_pos = self.pos.x.clamp(0.0, 1.0);
        self.drag_target = self.drag_start_pos;
        self.samples.clear();
        self.samples.push((Instant::now(), lx));
        true
    }

    pub fn on_pointer_move(&mut self, lx: f32) -> bool {
        if !self.pointer_down {
            return false;
        }
        let dx = lx - self.drag_start_x;
        if !self.dragging && dx.abs() >= DRAG_THRESHOLD_PX {
            self.dragging = true;
        }
        if self.dragging {
            let now = Instant::now();
            self.drag_target = (self.drag_start_pos + dx / KNOB_TRAVEL).clamp(0.0, 1.0);
            self.samples.push((now, lx));
            self.samples
                .retain(|(t, _)| now.duration_since(*t).as_secs_f32() * 1000.0 <= FLICK_WINDOW_MS);
            return true;
        }
        false
    }

    /// Completes the gesture; returns `Some(new_checked)` when the toggle state flipped.
    pub fn on_pointer_up(&mut self, lx: f32) -> Option<bool> {
        if !self.pointer_down {
            return None;
        }
        let was_dragging = self.dragging;
        self.pointer_down = false;
        self.dragging = false;
        let next = if !was_dragging {
            !self.checked
        } else {
            let vel = self.flick_velocity_px_per_ms(Instant::now(), lx);
            if vel.abs() >= FLICK_SPEED_PX_PER_MS {
                vel > 0.0
            } else {
                self.drag_target > 0.5
            }
        };
        self.samples.clear();
        if next != self.checked {
            self.checked = next;
            self.crossing = true;
            Some(next)
        } else {
            self.crossing = false;
            None
        }
    }

    fn flick_velocity_px_per_ms(&self, now: Instant, end_x: f32) -> f32 {
        let Some(&(first_t, first_x)) = self.samples.first() else {
            return 0.0;
        };
        let dt_ms = now.duration_since(first_t).as_secs_f32() * 1000.0;
        if dt_ms < 4.0 {
            return 0.0;
        }
        (end_x - first_x) / dt_ms
    }

    pub fn tick_dt(&mut self, dt: f32) -> bool {
        let dt = dt.clamp(0.0, 0.05);
        let pos_target = if self.dragging {
            self.drag_target
        } else if self.checked {
            1.0
        } else {
            0.0
        };
        let (pos_omega, pos_zeta) = if self.dragging {
            (40.0, 1.0)
        } else {
            (15.0, 0.7)
        };
        let pos_moving = self.pos.step_dt(pos_target, pos_omega, pos_zeta, dt);

        // Latch `crossing` off as soon as the knob first reaches the destination side so
        // underdamped `pos` overshoot (e.g. 1.04 -> 1.00) can NEVER re-trigger expansion.
        if self.crossing {
            let arrived = if self.checked {
                self.pos.x >= 0.94
            } else {
                self.pos.x <= 0.06
            };
            if arrived || self.dragging {
                self.crossing = false;
            }
        }
        let press_target = if self.pointer_down || self.crossing {
            1.0
        } else {
            0.0
        };
        let (press_omega, press_zeta) = if press_target > 0.5 {
            (18.0, 0.65)
        } else {
            (18.0, 0.85)
        };
        let press_moving = self.press.step_dt(press_target, press_omega, press_zeta, dt);

        // Subtle liquid horizontal stretch proportional to crossing velocity.
        let target_stretch = (self.pos.v.abs() * 0.012).min(MAX_STRETCH);
        self.stretch = lerp_f32(self.stretch, target_stretch, (dt * 20.0).clamp(0.0, 1.0));
        if !pos_moving && self.stretch < 0.0005 {
            self.stretch = 0.0;
        }
        pos_moving || press_moving || self.pointer_down || self.stretch > 0.0005
    }

    /// Emits Pass 2b GPU pill track (`kind = 3.0`) rendered directly into `window_rt`.
    pub fn to_track_gpu(
        &self,
        origin_phys: (f32, f32),
        scale: f32,
        is_light_surface: bool,
    ) -> GlassControlGpu {
        let scale = scale.max(1.0);
        let hw = (self.rect.w * 0.5 * scale).max(1.0);
        let hh = (self.rect.h * 0.5 * scale).max(1.0);
        let cx = origin_phys.0 + self.rect.cx() * scale;
        let cy = origin_phys.1 + self.rect.cy() * scale;
        let inactive = if is_light_surface {
            [0.64, 0.67, 0.73, 0.90]
        } else {
            [0.24, 0.26, 0.31, 0.92]
        };
        // Crisp Apple iOS 26 active blue (`#0A84FF`)
        let active = [0.04, 0.52, 1.0, 1.0];

        GlassControlGpu {
            rect: [cx, cy, hw, hh],
            tint: inactive,
            frost_color: active,
            optics: [hh, self.pos.x.clamp(0.0, 1.0), 1.0, 0.0],
            highlights: [0.0, 0.0, 0.0, 0.0],
            meta: [3.0, 0.0, 0.0, 0.0],
        }
    }

    /// Emits Pass 3 GPU crystal-clear 3D dome glass droplet (`kind = 1.0`).
    pub fn to_droplet_gpu(&self, origin_phys: (f32, f32), scale: f32) -> GlassControlGpu {
        let scale = scale.max(1.0);
        let pos_t = self.pos.x.clamp(0.0, 1.0);
        let press_raw = self.press.x.max(0.0);
        let clear = press_raw.clamp(0.0, 1.0);
        // Dissolve white pill completely in the first 38% of expansion so while swollen/crossing
        // `frost` is strictly 0.0 (zero white wash brightening the blue track!).
        let frost = (1.0 - (press_raw * 2.6).clamp(0.0, 1.0)).powi(2);

        let lens_s = lerp_f32(1.0, LENS_SCALE, press_raw);
        let st = self.stretch;
        let hw = (KNOB_W * 0.5 * lens_s * (1.0 + st) * scale).max(1.0);
        let hh = (KNOB_H * 0.5 * lens_s * (1.0 - st * 0.45) * scale).max(1.0);
        let cx = origin_phys.0
            + (self.rect.x + TRACK_PAD + KNOB_W * 0.5 + pos_t * KNOB_TRAVEL) * scale;
        let cy = origin_phys.1 + self.rect.cy() * scale;

        // Clear droplet optics (`shaders/glass_controls.hlsl`), scaled proportionally for `48×22`:
        // - `optics.z` = outermost meniscus inward bend (`5.3dp`)
        // - `optics.w` = interior 0.76x perspective shrink (`0.31`)
        GlassControlGpu {
            rect: [cx, cy, hw, hh],
            tint: [0.0, 0.0, 0.0, 0.0],
            frost_color: [1.0, 1.0, 1.0, frost],
            optics: [0.0, 0.0, 5.3 * scale, 0.31],
            highlights: [
                1.0,
                0.0,
                lerp_f32(0.16, 0.24, clear),
                lerp_f32(1.2, 3.6, clear) * scale,
            ],
            meta: [1.0, 0.0, clear, 0.0],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_melts_into_clear_refracting_droplet_while_crossing() {
        let mut t = GlassToggle::new(0.0, 0.0, false);
        assert!((t.to_droplet_gpu((0.0, 0.0), 1.0).frost_color[3] - 1.0).abs() < 1e-4);

        t.checked = true;
        t.crossing = true;
        let mut min_frost = 1.0f32;
        let mut shrinking = false;
        let mut prev_press = 0.0f32;
        for _ in 0..240 {
            let moving = t.tick_dt(1.0 / 144.0);
            min_frost = min_frost.min(t.to_droplet_gpu((0.0, 0.0), 1.0).frost_color[3]);
            if !t.crossing && prev_press > 0.5 && t.press.x < prev_press - 1e-4 {
                shrinking = true;
            }
            if shrinking {
                assert!(
                    t.press.x <= prev_press + 1e-3,
                    "droplet re-expanded mid-shrink: prev={prev_press}, cur={}",
                    t.press.x
                );
            }
            prev_press = t.press.x;
            if !moving {
                break;
            }
        }
        assert!(
            min_frost < 0.01,
            "expected completely clear droplet mid-cross, min_frost={min_frost}"
        );
        assert!((t.to_droplet_gpu((0.0, 0.0), 1.0).frost_color[3] - 1.0).abs() < 1e-2);
    }
}

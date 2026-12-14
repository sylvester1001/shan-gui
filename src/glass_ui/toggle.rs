//! Self-contained Apple iOS 26 Liquid Glass toggle switch (Video 1 optics + onemorethink feel).
//!
//! - Resting: compact `58×28` pill track with crisp opaque white wide pill thumb (`35×23`, `frost = 1.0`).
//! - Pressed / Crossing: springs outward (`1.45×` -> `50.8×33.4`) while melting `frost` from `1.0 -> 0.0`,
//!   turning into a true GPU Snell-refracting clear oval glass droplet (`shaders/glass_controls.hlsl`)
//!   that optically bends the live blue/gray track underneath with twin curved white rim specular arcs.
//! - Supports tap, press-and-hold, smooth drag (`>= 3px`), and velocity flick (`>= 0.11 px/ms`).

use std::time::Instant;

use super::primitive::{GlassControlGpu, TrackPaint, UiRect};
use super::spring::{Spring1D, lerp_f32};

pub const TOGGLE_TRACK_W: f32 = 58.0;
pub const TOGGLE_TRACK_H: f32 = 28.0;
const TRACK_PAD: f32 = 2.5;
const KNOB_W: f32 = 35.0;
const KNOB_H: f32 = 23.0;
const KNOB_TRAVEL: f32 = TOGGLE_TRACK_W - KNOB_W - TRACK_PAD * 2.0; // 18.0
const LENS_SCALE: f32 = 1.45;
const DRAG_THRESHOLD_PX: f32 = 3.0;
const FLICK_SPEED_PX_PER_MS: f32 = 0.11;
const FLICK_WINDOW_MS: f32 = 80.0;

#[derive(Clone, Debug)]
pub struct GlassToggle {
    pub id: usize,
    pub rect: UiRect,
    pub checked: bool,
    pos: Spring1D,
    press: Spring1D,
    pointer_down: bool,
    dragging: bool,
    drag_start_x: f32,
    drag_start_pos: f32,
    drag_target: f32,
    samples: Vec<(Instant, f32)>,
}

impl GlassToggle {
    pub fn new(id: usize, x: f32, y: f32, checked: bool) -> Self {
        let init = if checked { 1.0 } else { 0.0 };
        Self {
            id,
            rect: UiRect::new(x, y, TOGGLE_TRACK_W, TOGGLE_TRACK_H),
            checked,
            pos: Spring1D::settled(init),
            press: Spring1D::settled(0.0),
            pointer_down: false,
            dragging: false,
            drag_start_x: 0.0,
            drag_start_pos: init,
            drag_target: init,
            samples: Vec::with_capacity(8),
        }
    }

    #[allow(dead_code)]
    pub fn sync_checked(&mut self, checked: bool) {
        if !self.pointer_down {
            self.checked = checked;
        }
    }

    #[allow(dead_code)]
    pub fn is_active(&self) -> bool {
        self.pointer_down
    }

    pub fn on_pointer_down(&mut self, lx: f32, ly: f32) -> bool {
        // Slightly generous hit area (+4px) so grabbing the knob feels effortless.
        let hit = UiRect::new(
            self.rect.x - 4.0,
            self.rect.y - 4.0,
            self.rect.w + 8.0,
            self.rect.h + 8.0,
        );
        if !hit.contains(lx, ly) {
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

    /// Returns `Some(new_checked)` when the toggle state flipped.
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
            Some(next)
        } else {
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

        // Keep the clear glass droplet swollen while held OR actively crossing the track.
        let travelling = !self.dragging && (self.pos.x - pos_target).abs() > 0.08;
        let press_target = if self.pointer_down || travelling {
            1.0
        } else {
            0.0
        };
        let press_moving = self.press.step_dt(press_target, 16.0, 0.6, dt);
        pos_moving || press_moving || self.pointer_down
    }

    pub fn to_track(&self, is_light_surface: bool) -> TrackPaint {
        TrackPaint {
            rect: self.rect,
            track_rgba: if is_light_surface {
                0xaeb4c0ff
            } else {
                0x3f434eff
            },
            active_rgba: 0x1a73ffff,
            fill_fraction: self.pos.x.clamp(0.0, 1.0),
            full_pill_crossfade: true,
        }
    }

    pub fn to_gpu(&self, origin_phys: (f32, f32), scale: f32) -> GlassControlGpu {
        let scale = scale.max(1.0);
        let pos_t = self.pos.x.clamp(0.0, 1.0);
        let press_raw = self.press.x.max(0.0);
        let clear = press_raw.clamp(0.0, 1.0);
        let frost = (1.0 - clear).powf(1.25);

        let lens_s = lerp_f32(1.0, LENS_SCALE, press_raw);
        let hw = (KNOB_W * 0.5 * lens_s * scale).max(1.0);
        let hh = (KNOB_H * 0.5 * lens_s * scale).max(1.0);
        let cx = origin_phys.0 + (self.rect.x + TRACK_PAD + KNOB_W * 0.5 + pos_t * KNOB_TRAVEL) * scale;
        let cy = origin_phys.1 + self.rect.cy() * scale;

        GlassControlGpu {
            rect: [cx, cy, hw, hh],
            tint: [1.0, 1.0, 1.0, 0.04 * clear],
            frost_color: [1.0, 1.0, 1.0, frost],
            optics: [
                hh,
                lerp_f32(8.0, 15.0, clear) * scale,
                lerp_f32(4.0, 24.0, clear) * scale,
                0.08 * clear,
            ],
            highlights: [
                lerp_f32(0.25, 0.95, clear),
                0.0,
                lerp_f32(0.16, 0.24, clear),
                lerp_f32(1.5, 4.5, clear) * scale,
            ],
            meta: [1.0, 0.0, clear, 0.65],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_melts_into_clear_refracting_droplet_while_crossing() {
        let mut t = GlassToggle::new(1, 0.0, 0.0, false);
        assert!((t.to_gpu((0.0, 0.0), 1.0).frost_color[3] - 1.0).abs() < 1e-4);

        t.checked = true;
        let mut min_frost = 1.0f32;
        for _ in 0..180 {
            let moving = t.tick_dt(1.0 / 144.0);
            min_frost = min_frost.min(t.to_gpu((0.0, 0.0), 1.0).frost_color[3]);
            if !moving {
                break;
            }
        }
        assert!(min_frost < 0.35, "expected clear droplet mid-cross, min_frost={min_frost}");
        assert!((t.to_gpu((0.0, 0.0), 1.0).frost_color[3] - 1.0).abs() < 1e-2);
    }
}

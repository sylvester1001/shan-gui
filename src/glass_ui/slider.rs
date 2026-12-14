//! Self-contained compact Liquid Glass slider aligned with [`super::toggle::GlassToggle`]'s
//! refined thumb proportions (`34×22` resting white pill -> `1.45×` clear refracting glass
//! droplet while held/dragging + velocity-driven horizontal stretch/squash).

use super::primitive::{GlassControlGpu, TrackPaint, UiRect};
use super::spring::{Spring1D, lerp_f32};

const TRACK_H: f32 = 8.0;
const THUMB_W: f32 = 34.0;
const THUMB_H: f32 = 22.0;
const LENS_SCALE: f32 = 1.45;
const MAX_STRETCH: f32 = 0.04;

#[derive(Clone, Debug)]
pub struct GlassSlider {
    #[allow(dead_code)]
    pub id: usize,
    /// Full interactive hit box (`h >= 34.0`, track vertically centered inside).
    pub rect: UiRect,
    value: f32,
    display: Spring1D,
    press: Spring1D,
    stretch: f32,
    dragging: bool,
}

impl GlassSlider {
    pub fn new(id: usize, x: f32, y: f32, width: f32, initial: f32) -> Self {
        let v = initial.clamp(0.0, 1.0);
        Self {
            id,
            rect: UiRect::new(x, y, width.max(THUMB_W + 24.0), 34.0),
            value: v,
            display: Spring1D::settled(v),
            press: Spring1D::settled(0.0),
            stretch: 0.0,
            dragging: false,
        }
    }

    pub fn value(&self) -> f32 {
        self.value
    }

    #[allow(dead_code)]
    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    fn value_for_x(&self, lx: f32) -> f32 {
        let left = self.rect.x + THUMB_W * 0.5;
        let span = (self.rect.w - THUMB_W).max(1.0);
        ((lx - left) / span).clamp(0.0, 1.0)
    }

    pub fn on_pointer_down(&mut self, lx: f32, ly: f32) -> Option<f32> {
        if !self.rect.contains(lx, ly) {
            return None;
        }
        self.dragging = true;
        self.value = self.value_for_x(lx);
        Some(self.value)
    }

    pub fn on_pointer_move(&mut self, lx: f32) -> Option<f32> {
        if !self.dragging {
            return None;
        }
        let next = self.value_for_x(lx);
        if (next - self.value).abs() > 1e-4 {
            self.value = next;
            Some(next)
        } else {
            None
        }
    }

    pub fn on_pointer_up(&mut self) -> bool {
        if !self.dragging {
            return false;
        }
        self.dragging = false;
        true
    }

    pub fn tick_dt(&mut self, dt: f32) -> bool {
        let dt = dt.clamp(0.0, 0.05);
        let val_moving = self.display.step_dt(self.value, 30.0, 1.0, dt);
        let press_target = if self.dragging { 1.0 } else { 0.0 };
        let press_moving = self.press.step_dt(press_target, 16.0, 0.6, dt);

        let target_stretch = (self.display.v * 0.015).clamp(-MAX_STRETCH, MAX_STRETCH);
        self.stretch = lerp_f32(self.stretch, target_stretch, (dt * 18.0).clamp(0.0, 1.0));
        if !val_moving && self.stretch.abs() < 0.0005 {
            self.stretch = 0.0;
        }
        val_moving || press_moving || self.dragging || self.stretch.abs() > 0.0005
    }

    pub fn to_track(&self, is_light_surface: bool) -> TrackPaint {
        let t = self.display.x.clamp(0.0, 1.0);
        let travel = (self.rect.w - THUMB_W).max(1.0);
        let fill_frac = ((THUMB_W * 0.5 + t * travel) / self.rect.w.max(1.0)).clamp(0.0, 1.0);
        TrackPaint {
            rect: UiRect::new(
                self.rect.x,
                self.rect.y + (self.rect.h - TRACK_H) * 0.5,
                self.rect.w,
                TRACK_H,
            ),
            track_rgba: if is_light_surface {
                0xb4bac6ff
            } else {
                0x3f434eff
            },
            active_rgba: 0x1a73ffff,
            fill_fraction: fill_frac,
            full_pill_crossfade: false,
        }
    }

    pub fn to_gpu(&self, origin_phys: (f32, f32), scale: f32) -> GlassControlGpu {
        let scale = scale.max(1.0);
        let t = self.display.x.clamp(0.0, 1.0);
        let press_raw = self.press.x.max(0.0);
        let clear = press_raw.clamp(0.0, 1.0);
        let frost = (1.0 - clear).powf(1.25);

        let lens_s = lerp_f32(1.0, LENS_SCALE, press_raw);
        let st = self.stretch.abs();
        let hw = (THUMB_W * 0.5 * lens_s * (1.0 + st) * scale).max(1.0);
        let hh = (THUMB_H * 0.5 * lens_s * (1.0 - st * 0.45) * scale).max(1.0);

        let travel = (self.rect.w - THUMB_W).max(1.0);
        let cx_log = self.rect.x + THUMB_W * 0.5 + t * travel + self.stretch * -14.0;
        let cx = origin_phys.0 + cx_log * scale;
        let cy = origin_phys.1 + self.rect.cy() * scale;

        GlassControlGpu {
            rect: [cx, cy, hw, hh],
            tint: [1.0, 1.0, 1.0, 0.04 * clear],
            frost_color: [1.0, 1.0, 1.0, frost],
            optics: [
                hh,
                lerp_f32(7.0, 14.0, clear) * scale,
                lerp_f32(4.0, 22.0, clear) * scale,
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
    fn slider_uses_compact_toggle_sized_thumb_and_stretches_on_drag() {
        let mut s = GlassSlider::new(1, 0.0, 0.0, 200.0, 0.2);
        s.dragging = true;
        s.value = 0.85;
        let mut max_stretch = 0.0f32;
        for _ in 0..180 {
            s.tick_dt(1.0 / 144.0);
            max_stretch = max_stretch.max(s.stretch.abs());
        }
        assert!(max_stretch > 0.005 && max_stretch <= MAX_STRETCH + 1e-4);
        assert!((s.display.x - 0.85).abs() < 1e-2);
    }
}

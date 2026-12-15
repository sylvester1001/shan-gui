//! Self-contained Apple iOS 26 Liquid Glass pill & circular button component.
//!
//! Matches Apple's iOS 26 Liquid Glass button interaction:
//! - Resting: smooth `evalCapsule` silhouette (`hw == hh` for circular window buttons),
//!   translucent refracting glass body, crisp ~1.2dp beveled glass rim, and soft contact shadow.
//! - Hover (desktop): subtle liquid lift (`~1.025×`) + soft cursor-following shimmer.
//! - Press: springs outward (`1.00× -> 1.14×`) with a luminous internal radiance wave flooding
//!   from the exact click point; button text scales in 1:1 GPU lockstep via [`GlassLabelQuad`].
//! - Release: elastic liquid rebound (`1.14× -> ~0.96× -> 1.00×`).

use super::primitive::{GlassControlGpu, GlassLabelQuad, UiLabelPaint, UiRect};
use super::spring::{Spring1D, lerp_f32};

const HOVER_SCALE_ADD: f32 = 0.02;
const PRESS_SCALE_ADD: f32 = 0.10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlassButtonTone {
    /// Transparent neutral Liquid Glass pill (lets window glass & ambient color shine through).
    Neutral,
    /// Vivid colored Liquid Glass primary pill (Apple blue jewel glass).
    Accent,
    /// Circular top-right window control button (minimize / restore).
    #[allow(dead_code)]
    WindowControl,
    /// Circular top-right window close button (warm red luminous glass on hover/press).
    WindowClose,
}

#[derive(Clone, Debug)]
pub struct GlassButton {
    pub id: usize,
    pub rect: UiRect,
    pub label: String,
    pub tone: GlassButtonTone,
    pub hovered: bool,
    pub pressed: bool,
    hover: Spring1D,
    press: Spring1D,
    glow: Spring1D,
    /// Last press/hover origin in content-local logical coordinates.
    press_origin_log: [f32; 2],
}

impl GlassButton {
    pub fn new(id: usize, rect: UiRect, label: impl Into<String>, tone: GlassButtonTone) -> Self {
        Self {
            id,
            rect,
            label: label.into(),
            tone,
            hovered: false,
            pressed: false,
            hover: Spring1D::settled(0.0),
            press: Spring1D::settled(0.0),
            glow: Spring1D::settled(0.0),
            press_origin_log: [rect.cx(), rect.cy()],
        }
    }

    pub fn is_hovered(&self) -> bool {
        self.hovered
    }

    pub fn current_scale(&self) -> f32 {
        let h = self.hover.x.clamp(0.0, 1.0);
        let p = self.press.x.clamp(-0.35, 1.25);
        (1.0 + HOVER_SCALE_ADD * h + PRESS_SCALE_ADD * p).max(0.85)
    }

    /// Updates hover state; returns `true` when hover flipped (caller should wake render loop).
    pub fn on_pointer_move(&mut self, lx: f32, ly: f32) -> bool {
        let now_hovered = self.rect.contains(lx, ly);
        if now_hovered && !self.pressed {
            self.press_origin_log = [lx, ly];
        }
        if now_hovered != self.hovered {
            self.hovered = now_hovered;
            true
        } else {
            false
        }
    }

    pub fn clear_hover(&mut self) -> bool {
        if self.hovered {
            self.hovered = false;
            true
        } else {
            false
        }
    }

    pub fn on_pointer_down(&mut self, lx: f32, ly: f32) -> bool {
        if self.rect.contains(lx, ly) {
            self.pressed = true;
            self.hovered = true;
            self.press_origin_log = [lx, ly];
            true
        } else {
            false
        }
    }

    /// Completes a click if released inside the button bounds (with generous +6dp forgiveness).
    pub fn on_pointer_up(&mut self, lx: f32, ly: f32) -> bool {
        if !self.pressed {
            return false;
        }
        self.pressed = false;
        let release_hit = UiRect::new(
            self.rect.x - 6.0,
            self.rect.y - 6.0,
            self.rect.w + 12.0,
            self.rect.h + 12.0,
        );
        self.hovered = self.rect.contains(lx, ly);
        release_hit.contains(lx, ly)
    }

    pub fn tick_dt(&mut self, dt: f32) -> bool {
        let dt = dt.clamp(0.0, 0.05);
        let h_target = if self.hovered { 1.0 } else { 0.0 };
        let p_target = if self.pressed { 1.0 } else { 0.0 };

        let h_moving = self.hover.step_dt(h_target, 20.0, 0.90, dt);

        // Press down: lush liquid swell (`zeta = 0.68`).
        // Release: brisk elastic rebound past `1.0` to `~0.965x` then settle (`zeta = 0.56`).
        let (p_omega, p_zeta) = if self.pressed {
            (22.0, 0.68)
        } else {
            (22.0, 0.56)
        };
        let p_moving = self.press.step_dt(p_target, p_omega, p_zeta, dt);

        let (g_omega, g_zeta) = if self.pressed {
            (28.0, 0.85)
        } else {
            (14.0, 0.92)
        };
        let g_moving = self.glow.step_dt(p_target, g_omega, g_zeta, dt);

        h_moving || p_moving || g_moving
    }

    /// Emits Pass 3 GPU Liquid Glass button primitive (`kind = 0.0`).
    pub fn to_gpu(
        &self,
        origin_phys: (f32, f32),
        scale: f32,
        is_light_surface: bool,
    ) -> GlassControlGpu {
        let scale = scale.max(1.0);
        let h = self.hover.x.clamp(0.0, 1.0);
        let p_pos = self.press.x.clamp(0.0, 1.2);
        let glow = self.glow.x.clamp(0.0, 1.0);
        let s = self.current_scale();

        let hw = (self.rect.w * 0.5 * s * scale).max(1.0);
        let hh = (self.rect.h * 0.5 * s * scale).max(1.0);
        let cx = origin_phys.0 + self.rect.cx() * scale;
        let cy = origin_phys.1 + self.rect.cy() * scale;

        let press_px = [
            origin_phys.0 + self.press_origin_log[0] * scale,
            origin_phys.1 + self.press_origin_log[1] * scale,
        ];

        let (tint, is_accent, rim_intensity) = match self.tone {
            GlassButtonTone::Neutral => {
                if is_light_surface {
                    ([1.0, 1.0, 1.0, lerp_f32(0.82, 0.94, h)], 0.0, 0.56)
                } else {
                    ([1.0, 1.0, 1.0, lerp_f32(0.075, 0.125, h)], 0.0, 0.54)
                }
            }
            GlassButtonTone::Accent => {
                if is_light_surface {
                    ([0.32, 0.54, 1.0, lerp_f32(0.32, 0.40, h)], 1.0, 0.58)
                } else {
                    ([0.08, 0.50, 1.0, lerp_f32(0.50, 0.60, h)], 1.0, 0.60)
                }
            }
            GlassButtonTone::WindowControl => {
                if is_light_surface {
                    ([1.0, 1.0, 1.0, lerp_f32(0.80, 0.92, h)], 0.0, 0.54)
                } else {
                    ([1.0, 1.0, 1.0, lerp_f32(0.075, 0.13, h)], 0.0, 0.52)
                }
            }
            GlassButtonTone::WindowClose => {
                let active = h.max(glow);
                (
                    [
                        lerp_f32(1.0, 0.94, active),
                        lerp_f32(1.0, 0.25, active),
                        lerp_f32(1.0, 0.28, active),
                        lerp_f32(if is_light_surface { 0.80 } else { 0.075 }, 0.64, active),
                    ],
                    active,
                    0.54,
                )
            }
        };

        // Mini taskbar `GlassParams` scaled proportionally from 48dp bar -> ~32dp button:
        // `(bezel, bezel_height, thickness, ca)`; refined macOS continuous squircle radius (`9.5dp`)
        // for standard buttons, full circle (`hh`) for square window control buttons.
        let is_circle = matches!(
            self.tone,
            GlassButtonTone::WindowControl | GlassButtonTone::WindowClose
        );
        let corner_r = if is_circle {
            hh
        } else {
            (13.0 * s * scale).min(hh).max(1.0)
        };
        let bezel = (hh * 0.60).clamp(7.0 * scale, 10.0 * scale);
        let bezel_height = bezel * 1.12;
        let thickness = (hh * 2.0).clamp(22.0 * scale, 32.0 * scale);
        GlassControlGpu {
            rect: [cx, cy, hw, hh],
            tint,
            // For `kind == 0`: `(press_origin_px.x, press_origin_px.y, glow, is_accent)`
            frost_color: [press_px[0], press_px[1], glow, is_accent],
            optics: [bezel, bezel_height, thickness, 0.04],
            highlights: [rim_intensity, glow, 0.0, 0.0],
            meta: [0.0, h, p_pos, corner_r],
        }
    }

    pub fn to_label(&self, is_light_surface: bool) -> UiLabelPaint {
        let is_win_btn = matches!(
            self.tone,
            GlassButtonTone::WindowControl | GlassButtonTone::WindowClose
        );
        let color = match self.tone {
            GlassButtonTone::Accent if is_light_surface => 0x111318ff,
            GlassButtonTone::Accent => 0xffffffff,
            GlassButtonTone::WindowClose if self.hovered || self.pressed => 0xffffffff,
            _ if is_light_surface => 0x14161aff,
            _ => 0xf8fafcff,
        };
        UiLabelPaint {
            text: self.label.clone(),
            rect: self.rect,
            font_px: if is_win_btn { 13.0 } else { 12.0 },
            latin_weight: if is_win_btn { 500 } else { 600 },
            cjk_weight: 500,
            color,
            centered: true,
        }
    }

    /// Emits the GPU-scaled quad cropping this button's text from static `fg_overlay`.
    pub fn to_label_quad(
        &self,
        origin_phys: (f32, f32),
        scale: f32,
        fg_size_phys: (f32, f32),
    ) -> GlassLabelQuad {
        let scale = scale.max(1.0);
        let fg_w = fg_size_phys.0.max(1.0);
        let fg_h = fg_size_phys.1.max(1.0);
        let rx = self.rect.x * scale;
        let ry = self.rect.y * scale;
        let rw = self.rect.w * scale;
        let rh = self.rect.h * scale;

        let s = self.current_scale();
        let dw = rw * s;
        let dh = rh * s;
        let cx = origin_phys.0 + self.rect.cx() * scale;
        let cy = origin_phys.1 + self.rect.cy() * scale;

        GlassLabelQuad {
            dest_origin: [cx - dw * 0.5, cy - dh * 0.5],
            dest_size: [dw, dh],
            uv_rect: [rx / fg_w, ry / fg_h, rw / fg_w, rh / fg_h],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn button_swells_on_press_and_rebounds_cleanly_on_release() {
        let mut b = GlassButton::new(1, UiRect::new(0.0, 0.0, 100.0, 36.0), "完成", GlassButtonTone::Accent);
        assert!((b.current_scale() - 1.0).abs() < 1e-4);

        assert!(b.on_pointer_down(50.0, 18.0));
        let mut peak_scale = 1.0f32;
        for _ in 0..120 {
            b.tick_dt(1.0 / 144.0);
            peak_scale = peak_scale.max(b.current_scale());
        }
        assert!(peak_scale > 1.09, "expected liquid swell on press, peak={peak_scale}");

        assert!(b.on_pointer_up(50.0, 18.0));
        let mut min_rebound = 1.0f32;
        for _ in 0..240 {
            let moving = b.tick_dt(1.0 / 144.0);
            min_rebound = min_rebound.min(b.current_scale());
            if !moving {
                break;
            }
        }
        assert!(min_rebound < 1.02);
        assert!((b.current_scale() - 1.025).abs() < 0.03);
    }
}

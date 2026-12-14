//! Self-contained Apple iOS 26 Liquid Glass pill & circle button component (Video 2).
//!
//! Features true GPU backdrop refraction, cursor-reactive specular rim, tactile 144Hz spring
//! press scale (`1.0 -> 0.955` with subtle bounce), and soft icy-blue inner rim luminescence
//! flooding smoothly inward on hover and press.

use super::primitive::{GlassControlGpu, UiLabelPaint, UiRect};
use super::spring::{Spring1D, lerp_f32};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlassButtonTone {
    /// Clean translucent iOS 26 glass pill (Video 2: clear crystal capsule + icy-blue press sheen).
    Default,
    /// Selected pill option (luminous icy-blue tinted glass capsule).
    Selected,
    /// Prominent accent glass pill.
    Accent,
    /// Top-right circular window control button (minimize / maximize).
    WindowControl,
    /// Top-right circular window close button (warm red luminescence on hover/press).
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
    hover_spring: Spring1D,
    press_spring: Spring1D,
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
            hover_spring: Spring1D::settled(0.0),
            press_spring: Spring1D::settled(0.0),
        }
    }

    pub fn on_pointer_move(&mut self, lx: f32, ly: f32) -> bool {
        let now_hovered = self.rect.contains(lx, ly);
        if now_hovered != self.hovered {
            self.hovered = now_hovered;
            true
        } else {
            false
        }
    }

    pub fn on_pointer_down(&mut self, lx: f32, ly: f32) -> bool {
        if self.rect.contains(lx, ly) {
            self.pressed = true;
            true
        } else {
            false
        }
    }

    /// Completes a click if released inside the button bounds.
    pub fn on_pointer_up(&mut self, lx: f32, ly: f32) -> bool {
        if !self.pressed {
            return false;
        }
        self.pressed = false;
        self.rect.contains(lx, ly)
    }

    pub fn tick_dt(&mut self, dt: f32) -> bool {
        let h_target = if self.hovered { 1.0 } else { 0.0 };
        let p_target = if self.pressed { 1.0 } else { 0.0 };
        let h_moving = self.hover_spring.step_dt(h_target, 22.0, 0.9, dt);
        let p_moving = self.press_spring.step_dt(p_target, 26.0, 0.65, dt);
        h_moving || p_moving
    }

    pub fn to_gpu(
        &self,
        origin_phys: (f32, f32),
        scale: f32,
        is_light_surface: bool,
    ) -> GlassControlGpu {
        let scale = scale.max(1.0);
        let h = self.hover_spring.x.clamp(0.0, 1.0);
        let p = self.press_spring.x.clamp(0.0, 1.2);
        let press_scale = lerp_f32(1.0, 0.955, p);

        let hw = (self.rect.w * 0.5 * press_scale * scale).max(1.0);
        let hh = (self.rect.h * 0.5 * press_scale * scale).max(1.0);
        let cx = origin_phys.0 + self.rect.cx() * scale;
        let cy = origin_phys.1 + self.rect.cy() * scale;
        let corner_r = hh;

        let (tint, press_glow, rim_intensity, refract_dp, shadow_a) = match self.tone {
            GlassButtonTone::Default => {
                if is_light_surface {
                    (
                        [1.0, 1.0, 1.0, lerp_f32(0.46, 0.62, h)],
                        (h * 0.35 + p * 0.65).clamp(0.0, 1.0),
                        lerp_f32(0.62, 0.85, h.max(p)),
                        11.0,
                        lerp_f32(0.14, 0.08, p.min(1.0)),
                    )
                } else {
                    (
                        [1.0, 1.0, 1.0, lerp_f32(0.08, 0.14, h)],
                        (h * 0.38 + p * 0.68).clamp(0.0, 1.0),
                        lerp_f32(0.58, 0.88, h.max(p)),
                        12.0,
                        lerp_f32(0.24, 0.14, p.min(1.0)),
                    )
                }
            }
            GlassButtonTone::Selected => {
                if is_light_surface {
                    (
                        [0.45, 0.72, 1.0, lerp_f32(0.32, 0.42, h)],
                        (0.55 + h * 0.20 + p * 0.25).clamp(0.0, 1.0),
                        0.88,
                        12.0,
                        0.15,
                    )
                } else {
                    (
                        [0.32, 0.64, 1.0, lerp_f32(0.26, 0.36, h)],
                        (0.52 + h * 0.22 + p * 0.26).clamp(0.0, 1.0),
                        0.88,
                        13.0,
                        0.22,
                    )
                }
            }
            GlassButtonTone::Accent => (
                [0.06, 0.50, 1.0, lerp_f32(0.68, 0.80, h)],
                (h * 0.30 + p * 0.45).clamp(0.0, 1.0),
                0.85,
                12.0,
                0.24,
            ),
            GlassButtonTone::WindowControl => {
                if is_light_surface {
                    (
                        [1.0, 1.0, 1.0, lerp_f32(0.42, 0.62, h)],
                        (h * 0.35 + p * 0.55).clamp(0.0, 1.0),
                        lerp_f32(0.55, 0.82, h),
                        9.0,
                        0.12,
                    )
                } else {
                    (
                        [1.0, 1.0, 1.0, lerp_f32(0.09, 0.18, h)],
                        (h * 0.35 + p * 0.55).clamp(0.0, 1.0),
                        lerp_f32(0.55, 0.85, h),
                        10.0,
                        0.20,
                    )
                }
            }
            GlassButtonTone::WindowClose => (
                [
                    lerp_f32(1.0, 0.94, h),
                    lerp_f32(1.0, 0.26, h),
                    lerp_f32(1.0, 0.26, h),
                    lerp_f32(if is_light_surface { 0.42 } else { 0.09 }, 0.72, h),
                ],
                p * 0.35,
                lerp_f32(0.55, 0.85, h),
                10.0,
                0.20,
            ),
        };

        GlassControlGpu {
            rect: [cx, cy, hw, hh],
            tint,
            frost_color: [1.0, 1.0, 1.0, 0.0],
            optics: [corner_r, 12.0 * scale, refract_dp * scale, 0.05],
            highlights: [
                rim_intensity,
                press_glow,
                shadow_a,
                lerp_f32(3.0, 1.5, p.min(1.0)) * scale,
            ],
            meta: [0.0, h, p, 0.55],
        }
    }

    pub fn to_label(&self, is_light_surface: bool) -> UiLabelPaint {
        let is_win_btn = matches!(
            self.tone,
            GlassButtonTone::WindowControl | GlassButtonTone::WindowClose
        );
        let color = match self.tone {
            GlassButtonTone::Accent => 0xffffffff,
            GlassButtonTone::WindowClose if self.hovered => 0xffffffff,
            _ if is_light_surface => 0x14161aff,
            _ => 0xf8fafcff,
        };
        UiLabelPaint {
            text: self.label.clone(),
            rect: self.rect,
            font_px: if is_win_btn { 13.0 } else { 12.5 },
            latin_weight: if is_win_btn { 500 } else { 600 },
            cjk_weight: 500,
            color,
            centered: true,
        }
    }
}

//! Self-contained Liquid Glass pill badge component (`onemorethink` jewel-pill aesthetic).
//!
//! Renders a translucent saturated glass capsule with curved-edge refraction, chromatic
//! dispersion, bright specular rim, and crisp centered DirectWrite text.

use super::primitive::{GlassControlGpu, UiLabelPaint, UiRect, rect_to_phys_center};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlassBadgeTone {
    Accent,
    Warm,
    Neutral,
}

#[derive(Clone, Debug)]
pub struct GlassBadge {
    pub rect: UiRect,
    pub label: String,
    pub tone: GlassBadgeTone,
}

impl GlassBadge {
    pub fn new(rect: UiRect, label: impl Into<String>, tone: GlassBadgeTone) -> Self {
        Self {
            rect,
            label: label.into(),
            tone,
        }
    }

    pub fn to_gpu(
        &self,
        origin_phys: (f32, f32),
        scale: f32,
        is_light_surface: bool,
    ) -> GlassControlGpu {
        let scale = scale.max(1.0);
        let tint = match self.tone {
            GlassBadgeTone::Accent => [0.06, 0.52, 1.0, 0.72],
            GlassBadgeTone::Warm => [0.92, 0.35, 0.05, 0.76],
            GlassBadgeTone::Neutral => {
                if is_light_surface {
                    [1.0, 1.0, 1.0, 0.48]
                } else {
                    [1.0, 1.0, 1.0, 0.14]
                }
            }
        };
        let corner_r = (self.rect.h * 0.5 * scale).max(1.0);
        GlassControlGpu {
            rect: rect_to_phys_center(self.rect, origin_phys, scale),
            tint,
            frost_color: [1.0, 1.0, 1.0, 0.0],
            optics: [corner_r, 9.5 * scale, 12.0 * scale, 0.06],
            highlights: [0.68, 0.0, 0.16, 2.5 * scale],
            meta: [2.0, 0.0, 0.0, 0.4],
        }
    }

    pub fn to_label(&self, is_light_surface: bool) -> UiLabelPaint {
        let color = match self.tone {
            GlassBadgeTone::Accent | GlassBadgeTone::Warm => 0xffffffff,
            GlassBadgeTone::Neutral => {
                if is_light_surface {
                    0x14161aff
                } else {
                    0xf8fafcff
                }
            }
        };
        UiLabelPaint {
            text: self.label.clone(),
            rect: self.rect,
            font_px: 10.5,
            latin_weight: 600,
            cjk_weight: 500,
            color,
            centered: true,
        }
    }
}

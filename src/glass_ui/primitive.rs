//! Shared GPU primitive layout and logical geometry types for `glass_ui` components.

/// Exact `#[repr(C)]` GPU struct matching `GlassControlGpu` in `shaders/glass_controls.hlsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlassControlGpu {
    /// `(cx, cy, half_w, half_h)` in physical window-local pixels.
    pub rect: [f32; 4],
    /// `(r, g, b, a)` surface tint wash (`0..1`).
    pub tint: [f32; 4],
    /// `(r, g, b, frost)` where `frost = 1.0` is solid opaque pill and `0.0` is clear glass.
    pub frost_color: [f32; 4],
    /// `(corner_r_px, bevel_px, refract_px, ca_strength)`.
    pub optics: [f32; 4],
    /// `(rim_intensity, press_glow, shadow_alpha, shadow_offset_y_px)`.
    pub highlights: [f32; 4],
    /// `(kind: 0=button, 1=droplet_lens, 2=badge; hover; press; blur_mix)`.
    pub meta: [f32; 4],
}

/// Logical-pixel rectangle inside a glass UI window's content area.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl UiRect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }

    pub fn cx(self) -> f32 {
        self.x + self.w * 0.5
    }

    pub fn cy(self) -> f32 {
        self.y + self.h * 0.5
    }
}

/// Pill track painted into the Pass 2 background layer so Pass 3's swollen glass droplet
/// refracts the real track pixels directly on the GPU.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrackPaint {
    pub rect: UiRect,
    /// Inactive pill fill (`0xRRGGBBAA`).
    pub track_rgba: u32,
    /// Optional active fill (`0xRRGGBBAA`) from left edge to `fill_fraction` (`0.0..=1.0`).
    pub active_rgba: u32,
    pub fill_fraction: f32,
    /// If true, crossfades the full track pill with `active_rgba` (Toggle style);
    /// if false, paints a partial left-to-right active pill up to `fill_fraction` (Slider style).
    pub full_pill_crossfade: bool,
}

/// Crisp DirectWrite label painted onto either Pass 2 (static background text) or Pass 4
/// (crisp foreground button / window-control / badge text above glass controls).
#[derive(Clone, Debug, PartialEq)]
pub struct UiLabelPaint {
    pub text: String,
    pub rect: UiRect,
    pub font_px: f32,
    pub latin_weight: i32,
    pub cjk_weight: i32,
    pub color: u32,
    pub centered: bool,
}

/// Converts a logical rect + content-origin offset to physical `(cx, cy, half_w, half_h)`.
#[inline]
pub fn rect_to_phys_center(rect: UiRect, origin_phys: (f32, f32), scale: f32) -> [f32; 4] {
    [
        origin_phys.0 + rect.cx() * scale,
        origin_phys.1 + rect.cy() * scale,
        (rect.w * 0.5 * scale).max(1.0),
        (rect.h * 0.5 * scale).max(1.0),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glass_control_gpu_layout_is_16_byte_aligned() {
        assert_eq!(std::mem::size_of::<GlassControlGpu>(), 6 * 16);
    }
}

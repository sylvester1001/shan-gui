//! Shared GPU primitive layout and logical geometry types for `glass_ui` components.

/// Exact `#[repr(C)]` GPU struct matching `GlassControlGpu` in `shaders/glass_controls.hlsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlassControlGpu {
    /// `(cx, cy, half_w, half_h)` in physical window-local pixels.
    pub rect: [f32; 4],
    /// `kind=1`: glass tint wash (`rgba`); `kind=3`: inactive track color (`rgba`).
    pub tint: [f32; 4],
    /// `kind=1`: `(r, g, b, frost)` (`1.0` opaque white pill -> `0.0` clear glass);
    /// `kind=3`: active track color (`rgba`).
    pub frost_color: [f32; 4],
    /// `kind=1`: `(corner_r_px, bevel_px, thickness_px, ca_strength)`;
    /// `kind=3`: `(corner_r_px, fill_fraction, full_crossfade, 0.0)`.
    pub optics: [f32; 4],
    /// `(rim_intensity, press_glow, shadow_alpha, shadow_offset_y_px)`.
    pub highlights: [f32; 4],
    /// `(kind: 1=droplet_lens, 3=track; hover; press; extra)`.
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

/// Crisp DirectWrite static label painted once into Pass 2a (`bg_overlay`) or Pass 4 (`fg_overlay`).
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

/// GPU-scaled label quad sampled from static `fg_overlay` so button text swells and rebounds
/// in 1:1 144Hz lockstep with the glass capsule at 0ms CPU cost.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlassLabelQuad {
    /// Destination top-left `(x, y)` in physical plate pixels.
    pub dest_origin: [f32; 2],
    /// Destination `(width, height)` in physical plate pixels.
    pub dest_size: [f32; 2],
    /// Source UV `(u0, v0, du, dv)` inside `fg_overlay`.
    pub uv_rect: [f32; 4],
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glass_control_gpu_layout_is_16_byte_aligned() {
        assert_eq!(std::mem::size_of::<GlassControlGpu>(), 6 * 16);
    }
}

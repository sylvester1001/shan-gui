//! Shared surface for the bar and later windows.
//!
//! Light is what the menu uses now. Dark is a stub so a later switch has a
//! place to land; nothing in the UI reads it yet.
//!
//! Corner shape lives here. The bar, the menu, and later windows read
//! [`corners`] unless that choice is changed on purpose.

use crate::config::UiFontPreset;
use crate::ui::palette;
use crate::ui::typography::{MenuFonts, menu_fonts};

/// Glass and chrome values. Lengths are logical pixels. Colors are `0xRRGGBBAA`.
#[derive(Clone, Copy, Debug)]
pub struct Material {
    pub tint: [f32; 4],
    pub blur_radius: f32,
    pub saturation: f32,
    pub brightness: f32,
    pub rim_width: f32,
    pub rim_intensity: f32,
    pub spec_power: f32,
    /// Width of the bent rim. The center past this band is optically flat.
    pub refraction_px: f32,
    /// Convex dome height of the rim bevel, in logical pixels.
    pub bezel_height: f32,
    /// Index of refraction for that rim band.
    pub lens_ior: f32,
    /// How far the rim bends the backdrop, in logical pixels.
    pub lens_depth: f32,
    /// Chromatic dispersion strength along the curved rim.
    pub ca: f32,
    /// Blend toward sharp capture along the curved rim.
    pub sharp_mix: f32,
    /// 0.0 = sculpted Volume Liquid Glass, 1.0 = Clear glass, intermediate blends both.
    pub style_clear: f32,
    pub inner_glow: f32,
    pub text: u32,
    /// Secondary labels. Reserved for the upcoming settings window.
    #[allow(dead_code)]
    pub text_secondary: u32,
    pub text_disabled: u32,
    pub separator: u32,
    pub shadow_sigma: f32,
    pub shadow_alpha: f32,
    /// Positive moves the shadow down. Negative leaves more of it above the plate.
    pub shadow_offset_y: f32,
    pub sheen: f32,
    pub noise: f32,
    pub light_dir: [f32; 2],
}

/// Squircle shared by the bar outline, the menu plate, and hover pills.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CornerShape {
    /// Outer radius, logical pixels.
    pub radius: f32,
    /// Superellipse exponent. 2 is a circle. The bar is 2.8.
    pub power: f32,
}

/// Menu padding, in logical pixels.
#[derive(Clone, Copy, Debug)]
pub struct MenuSpacing {
    pub pad_x: f32,
    pub pad_y: f32,
    pub row: f32,
    pub separator: f32,
    pub hover_inset_x: f32,
    pub hover_inset_y: f32,
}

#[derive(Clone)]
pub struct MenuLook {
    pub material: Material,
    pub fonts: MenuFonts,
    pub corners: CornerShape,
    pub spacing: MenuSpacing,
}

pub fn menu_look(preset: UiFontPreset, cjk_weight: u16) -> MenuLook {
    MenuLook {
        material: light(),
        fonts: menu_fonts(preset, cjk_weight),
        corners: menu_corners(),
        spacing: menu_spacing(),
    }
}

/// One squircle for the bar and matching surfaces.
pub fn corners() -> CornerShape {
    CornerShape {
        radius: 18.0,
        power: 2.8,
    }
}

/// Plush Apple Liquid Glass squircle for floating popup menus.
pub fn menu_corners() -> CornerShape {
    CornerShape {
        radius: 24.0,
        power: 2.8,
    }
}

/// Inner controls use the same squircle, pulled in so a circular GPUI radius
/// meets the bar's outer corner.
pub fn control_corner_radius_from(outer: f32) -> f32 {
    (outer * 0.58).clamp(8.5, 13.0)
}

pub fn menu_spacing() -> MenuSpacing {
    MenuSpacing {
        pad_x: 18.0,
        pad_y: 11.0,
        row: 36.0,
        separator: 10.0,
        hover_inset_x: 8.0,
        hover_inset_y: 3.0,
    }
}

/// Logical pixels of glass around the menu. The plate window is the capture
/// exclusion, so the soft shadow has to sit inside this pad.
pub fn shadow_pad(material: Material) -> f32 {
    let spread = material.shadow_sigma * 2.4 + material.shadow_offset_y.abs();
    spread.max(12.0)
}

pub fn plate_outset_px(material: Material, scale: f32) -> i32 {
    (shadow_pad(material) * scale.max(1.0)).round().max(1.0) as i32
}

pub fn light() -> Material {
    Material {
        tint: [1.0, 1.0, 1.0, 0.04],
        blur_radius: 2.0,
        saturation: 1.25,
        brightness: 0.0,
        rim_width: 1.25,
        rim_intensity: 0.48,
        spec_power: 3.0,
        refraction_px: 18.0,
        bezel_height: 18.0,
        lens_ior: 1.50,
        lens_depth: 48.0,
        ca: 0.04,
        sharp_mix: 0.35,
        style_clear: 0.15,
        inner_glow: 0.12,
        text: palette::TEXT_PRIMARY,
        text_secondary: palette::TEXT_SECONDARY,
        text_disabled: dim(palette::TEXT_SECONDARY),
        separator: 0xffffff22,
        shadow_sigma: 22.0,
        shadow_alpha: 0.20,
        shadow_offset_y: 6.0,
        sheen: 0.05,
        noise: 0.004,
        light_dir: [-0.62, -0.78],
    }
}

/// Reserved for the upcoming dark glass theme switch.
#[allow(dead_code)]
pub fn dark() -> Material {
    Material {
        tint: [0.08, 0.09, 0.12, 0.36],
        blur_radius: 10.0,
        saturation: 1.32,
        brightness: 0.0,
        rim_width: 1.2,
        rim_intensity: 0.44,
        spec_power: 3.0,
        refraction_px: 22.0,
        bezel_height: 20.0,
        lens_ior: 1.52,
        lens_depth: 52.0,
        ca: 0.04,
        sharp_mix: 0.15,
        style_clear: 0.25,
        inner_glow: 0.13,
        text: 0xf4f4f5ff,
        text_secondary: 0xe4e4e7b0,
        text_disabled: 0xe4e4e766,
        separator: 0xffffff22,
        shadow_sigma: 24.0,
        shadow_alpha: 0.26,
        shadow_offset_y: 6.0,
        sheen: 0.05,
        noise: 0.004,
        light_dir: [-0.62, -0.78],
    }
}

fn dim(color: u32) -> u32 {
    let alpha = ((color & 0xff) as f32 * 0.55).round() as u32;
    (color & 0xffff_ff00) | alpha.min(255)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn light_text_hierarchy_is_distinct() {
        let light = light();
        assert_eq!(light.text_secondary, palette::TEXT_SECONDARY);
        assert_ne!(light.text, light.text_secondary);
        assert_ne!(light.text_disabled, light.text_secondary);
    }

    #[test]
    fn light_glass_is_volume_liquid_glass_with_a_soft_shadow() {
        let light = light();
        assert!(light.tint[3] <= 0.25);
        assert!(light.blur_radius <= 8.0);
        assert!(light.saturation > 1.2);
        assert!(light.refraction_px >= 16.0);
        assert!(light.lens_depth >= 40.0);
        assert!(light.style_clear < 0.5);
        assert!(light.shadow_sigma > 16.0);
        assert!(light.shadow_alpha <= 0.30);
        assert!(shadow_pad(light) > 8.0);
        assert_eq!(corners().radius, 18.0);
        assert!(menu_corners().radius >= 22.0);
        assert!((corners().power - 2.8).abs() < 1e-4);
        assert_eq!(
            crate::layout::BarLayout::default().corner_radius,
            corners().radius
        );
    }
}

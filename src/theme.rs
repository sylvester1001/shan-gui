//! Shared theme & glass material definitions across the bar, floating menus,
//! click effects, and the settings window.
//!
//! Four user-facing modes (`ThemeMode` in `config.rs`):
//! - `system` -> follows Windows light/dark theme (`clear` on light, `dark` on dark)
//! - `clear`  -> ultra-transparent crystal glass + consistent white ink
//!               + 0ms per-pixel GPU photochromic highlight guard on bright windows
//! - `dark`   -> iOS-style deep obsidian smoked Liquid Glass + white ink
//! - `frost`  -> airy light frost glass + dark charcoal ink (tailored for bright/light desktops)

use crate::config::{ThemeMode, UiFontPreset};
use crate::fonts::{MenuFonts, menu_fonts};

pub const TEXT_PRIMARY_LIGHT_INK: u32 = 0xf8fafcff;
pub const TEXT_SECONDARY_LIGHT_INK: u32 = 0xffffffc4;
pub const TEXT_PRIMARY_DARK_INK: u32 = 0x14161aff;
pub const TEXT_SECONDARY_DARK_INK: u32 = 0x1e2430b8;

/// Concrete resolved appearance for glass surfaces (bar, menus, click FX).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum GlassThemeKind {
    /// iOS-style deep smoked obsidian Liquid Glass with crisp snow-white ink.
    DarkSmoked = 0,
    /// Airy ice-light frost glass with deep charcoal ink (best over bright/light wallpapers).
    Frost = 1,
    /// Ultra-clear crystal glass with consistent white ink + 0ms GPU photochromic bright-pixel guard.
    Clear = 2,
}

impl GlassThemeKind {
    pub const fn to_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::DarkSmoked,
            1 => Self::Frost,
            2 => Self::Clear,
            _ => Self::DarkSmoked,
        }
    }

    /// True when foreground text/icons are dark charcoal (frost glass surface).
    pub const fn uses_dark_ink(self) -> bool {
        matches!(self, Self::Frost)
    }
}

/// Resolves the active glass appearance from user `ThemeMode` and Windows system theme.
pub const fn resolve_glass_theme(mode: ThemeMode, system_light: bool) -> GlassThemeKind {
    match mode {
        ThemeMode::Dark => GlassThemeKind::DarkSmoked,
        ThemeMode::Frost => GlassThemeKind::Frost,
        ThemeMode::System => {
            if system_light {
                GlassThemeKind::Clear
            } else {
                GlassThemeKind::DarkSmoked
            }
        }
        ThemeMode::Clear => GlassThemeKind::Clear,
    }
}

/// Resolves whether opaque windows (like the Settings window) use Light or Dark appearance.
pub const fn resolve_settings_is_light(mode: ThemeMode, system_light: bool) -> bool {
    match mode {
        ThemeMode::Frost => true,
        ThemeMode::Dark => false,
        ThemeMode::System | ThemeMode::Clear => system_light,
    }
}

/// Theme-level optical adjustments applied on top of `glass_params.toml` for the main bar.
#[derive(Clone, Copy, Debug)]
pub struct BarGlassOverride {
    /// Overrides `glass_params.toml` tint when `Some`; `None` preserves user's clear tint.
    pub tint: Option<[f32; 4]>,
    pub saturation: Option<f32>,
    pub brightness: Option<f32>,
    /// Minimum optical blur radius (logical px) so scrolling text stays clean on smoked/frosted glass.
    pub blur_min: f32,
    pub rim_intensity_mul: f32,
    pub sheen_mul: f32,
    /// Passed to `shaders/glass.hlsl`:
    /// - `-1.0`  = strong dark-smoked highlight compression (white ink stays crisp over #FFF)
    /// - `+1.0`  = light-frosted shadow lift (dark ink stays crisp over #000)
    /// - `-0.62` = 0ms per-pixel photochromic highlight guard ONLY on bright pixels in `Clear` mode
    pub legibility_mode: f32,
}

pub const fn bar_glass_override(kind: GlassThemeKind) -> BarGlassOverride {
    match kind {
        GlassThemeKind::DarkSmoked => BarGlassOverride {
            // Crystal-clear obsidian glass: pure black optical absorption (no gray haze)
            // with Clear-equivalent sharpness, rich saturation, and crisp rim speculars.
            tint: Some([0.0, 0.0, 0.0, 0.4]),
            saturation: Some(1.45),
            brightness: Some(0.0),
            blur_min: 0.0,
            rim_intensity_mul: 1.35,
            sheen_mul: 0.05,
            legibility_mode: 0.0,
        },
        GlassThemeKind::Frost => BarGlassOverride {
            // Crystal-clear Frost Liquid Glass: matches Clear sharpness with cool refractive clarity.
            tint: Some([0.98, 0.99, 1.0, 0.07]),
            saturation: Some(1.36),
            brightness: Some(0.03),
            blur_min: 0.0,
            rim_intensity_mul: 1.15,
            sheen_mul: 0.75,
            legibility_mode: 0.65,
        },
        GlassThemeKind::Clear => BarGlassOverride {
            // Preserves user's crystal-clear glass_params.toml with no backdrop darkening.
            tint: None,
            saturation: None,
            brightness: None,
            blur_min: 0.0,
            rim_intensity_mul: 1.0,
            sheen_mul: 1.0,
            legibility_mode: 0.0,
        },
    }
}

/// Luminous tint used by `GlassWave` click FX; 3D water-ripple refraction adapts to glass grading.
pub const fn click_fx_tint(kind: GlassThemeKind) -> [f32; 4] {
    match kind {
        GlassThemeKind::Frost => [0.36, 0.62, 1.0, 1.0],
        GlassThemeKind::DarkSmoked => [0.84, 0.91, 1.0, 1.0],
        GlassThemeKind::Clear => [0.95, 0.98, 1.0, 1.0],
    }
}

/// Glass and chrome values for floating glass menus. Lengths are logical pixels. Colors are `0xRRGGBBAA`.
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
    #[allow(dead_code)]
    pub text_secondary: u32,
    pub text_disabled: u32,
    pub separator: u32,
    /// Borderless hover highlight color (`0xRRGGBBAA`).
    pub hover_fill: u32,
    /// Optical legibility mode passed to `glass.hlsl`.
    pub legibility_mode: f32,
    /// Composite the Clear-mode dual-layer Gaussian text shadow behind white menu glyphs
    /// so `Clear` menus stay crystal transparent without dark backdrop crushing.
    pub text_shadow: bool,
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

pub fn menu_look(preset: UiFontPreset, cjk_weight: u16, kind: GlassThemeKind) -> MenuLook {
    MenuLook {
        material: menu_material(kind),
        fonts: menu_fonts(preset, cjk_weight),
        corners: menu_corners(),
        spacing: menu_spacing(),
    }
}

pub fn tooltip_look(preset: UiFontPreset, cjk_weight: u16, kind: GlassThemeKind) -> MenuLook {
    MenuLook {
        material: tooltip_material(kind),
        fonts: menu_fonts(preset, cjk_weight),
        corners: tooltip_corners(),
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

/// Compact rounded squircle for floating Liquid Glass hover tooltip tags (not full pill).
pub fn tooltip_corners() -> CornerShape {
    CornerShape {
        radius: 11.0,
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

pub fn menu_material(kind: GlassThemeKind) -> Material {
    match kind {
        GlassThemeKind::DarkSmoked => dark_smoked_menu(),
        GlassThemeKind::Frost => frost_menu(),
        GlassThemeKind::Clear => clear_light_ink_menu(),
    }
}

/// Compact Liquid Glass material for hover tooltip tags. Inherits the exact optical
/// palette (tint, blur, saturation, brightness, legibility, text ink/shadow) from
/// `menu_material(kind)` and narrows only the rim refraction geometry to fit a ~32px tag.
pub fn tooltip_material(kind: GlassThemeKind) -> Material {
    let mut m = menu_material(kind);
    m.refraction_px = 9.0;
    m.bezel_height = 10.0;
    m.lens_depth = 22.0;
    m.shadow_sigma = 9.0;
    m.shadow_offset_y = 3.0;
    m
}

/// Crystal-clear Liquid Glass menu matching the `Clear` bar: zero backdrop darkening
/// (`legibility_mode = 0.0`) paired with white ink + dual-layer Gaussian text shadow.
pub fn clear_light_ink_menu() -> Material {
    Material {
        tint: [1.0, 1.0, 1.0, 0.06],
        blur_radius: 1.6,
        saturation: 1.25,
        brightness: 0.01,
        rim_width: 1.25,
        rim_intensity: 0.48,
        spec_power: 3.0,
        refraction_px: 18.0,
        bezel_height: 18.0,
        lens_ior: 1.50,
        lens_depth: 48.0,
        ca: 0.04,
        sharp_mix: 0.42,
        style_clear: 0.15,
        inner_glow: 0.12,
        text: TEXT_PRIMARY_LIGHT_INK,
        text_secondary: TEXT_SECONDARY_LIGHT_INK,
        text_disabled: dim(TEXT_SECONDARY_LIGHT_INK),
        separator: 0x94a3b838,
        hover_fill: 0x94a3b82e,
        legibility_mode: 0.0,
        text_shadow: true,
        shadow_sigma: 12.0,
        shadow_alpha: 0.08,
        shadow_offset_y: 4.0,
        sheen: 0.05,
        noise: 0.004,
        light_dir: [-0.62, -0.78],
    }
}

/// Crystal-clear Frost Liquid Glass menu with deep charcoal text.
pub fn frost_menu() -> Material {
    Material {
        tint: [0.98, 0.99, 1.0, 0.10],
        blur_radius: 2.2,
        saturation: 1.35,
        brightness: 0.03,
        rim_width: 1.25,
        rim_intensity: 0.50,
        spec_power: 3.0,
        refraction_px: 18.0,
        bezel_height: 18.0,
        lens_ior: 1.50,
        lens_depth: 48.0,
        ca: 0.04,
        sharp_mix: 0.40,
        style_clear: 0.18,
        inner_glow: 0.13,
        text: TEXT_PRIMARY_DARK_INK,
        text_secondary: TEXT_SECONDARY_DARK_INK,
        text_disabled: dim(TEXT_SECONDARY_DARK_INK),
        separator: 0x0f172a1e,
        hover_fill: 0x0f172a16,
        legibility_mode: 0.72,
        text_shadow: false,
        shadow_sigma: 12.0,
        shadow_alpha: 0.08,
        shadow_offset_y: 4.0,
        sheen: 0.04,
        noise: 0.004,
        light_dir: [-0.62, -0.78],
    }
}

/// Crystal-clear obsidian glass menu & hover preview sharing the exact `DarkSmoked`
/// optical palette with the main bar.
pub fn dark_smoked_menu() -> Material {
    let ov = bar_glass_override(GlassThemeKind::DarkSmoked);
    const BASE_BLUR_RADIUS: f32 = 1.2;
    const BASE_RIM_INTENSITY: f32 = 0.45;
    const BASE_SHEEN_ALPHA: f32 = 0.05;
    Material {
        tint: ov.tint.unwrap_or([0.0, 0.0, 0.0, 0.4]),
        blur_radius: BASE_BLUR_RADIUS.max(ov.blur_min),
        saturation: ov.saturation.unwrap_or(1.45),
        brightness: ov.brightness.unwrap_or(0.0),
        rim_width: 1.25,
        rim_intensity: BASE_RIM_INTENSITY * ov.rim_intensity_mul,
        spec_power: 3.0,
        refraction_px: 20.0,
        bezel_height: 18.0,
        lens_ior: 1.52,
        lens_depth: 50.0,
        ca: 0.04,
        sharp_mix: 0.45,
        style_clear: 0.18,
        inner_glow: 0.13,
        text: TEXT_PRIMARY_LIGHT_INK,
        text_secondary: TEXT_SECONDARY_LIGHT_INK,
        text_disabled: dim(TEXT_SECONDARY_LIGHT_INK),
        separator: 0xffffff22,
        hover_fill: 0xffffff24,
        legibility_mode: ov.legibility_mode,
        text_shadow: false,
        shadow_sigma: 13.0,
        shadow_alpha: 0.11,
        shadow_offset_y: 4.0,
        sheen: BASE_SHEEN_ALPHA * ov.sheen_mul,
        noise: 0.004,
        light_dir: [-0.62, -0.78],
    }
}

/// Backwards-compatible alias used in unit tests.
#[cfg(test)]
pub fn light() -> Material {
    clear_light_ink_menu()
}

/// Semantic colors for opaque windows (the upcoming Settings window).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettingsPalette {
    pub window_bg: u32,
    pub card_bg: u32,
    pub card_border: u32,
    pub text_primary: u32,
    pub text_secondary: u32,
    pub accent: u32,
}

impl SettingsPalette {
    pub const fn for_light(is_light: bool) -> Self {
        if is_light {
            Self {
                window_bg: 0xf5f6f8ff,
                card_bg: 0xffffffff,
                card_border: 0x0f172a14,
                text_primary: 0x14161aff,
                text_secondary: 0x57606aff,
                accent: 0x2563ebff,
            }
        } else {
            Self {
                window_bg: 0x12141aff,
                card_bg: 0x1b1f29ff,
                card_border: 0xffffff14,
                text_primary: 0xf4f6faff,
                text_secondary: 0x9aa3b2ff,
                accent: 0x60a5faff,
            }
        }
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
        let m = light();
        assert_eq!(m.text_secondary, TEXT_SECONDARY_LIGHT_INK);
        assert_ne!(m.text, m.text_secondary);
        assert_ne!(m.text_disabled, m.text_secondary);
    }

    #[test]
    fn light_glass_is_volume_liquid_glass_with_a_soft_shadow() {
        let m = light();
        assert!(m.tint[3] <= 0.25);
        assert!(m.blur_radius <= 8.0);
        assert!(m.saturation > 1.2);
        assert!(m.refraction_px >= 16.0);
        assert!(m.lens_depth >= 40.0);
        assert!(m.style_clear < 0.5);
        assert!(m.shadow_sigma >= 10.0 && m.shadow_sigma <= 16.0);
        assert!(m.shadow_alpha <= 0.12);
        assert!(shadow_pad(m) > 8.0);
        assert_eq!(corners().radius, 18.0);
        assert!(menu_corners().radius >= 22.0);
        assert!((corners().power - 2.8).abs() < 1e-4);
        assert_eq!(
            crate::layout::BarLayout::default().corner_radius,
            corners().radius
        );
    }

    #[test]
    fn theme_resolution_maps_all_four_modes_cleanly() {
        assert_eq!(
            resolve_glass_theme(ThemeMode::Dark, true),
            GlassThemeKind::DarkSmoked
        );
        assert_eq!(
            resolve_glass_theme(ThemeMode::Frost, false),
            GlassThemeKind::Frost
        );
        assert_eq!(
            resolve_glass_theme(ThemeMode::System, true),
            GlassThemeKind::Clear
        );
        assert_eq!(
            resolve_glass_theme(ThemeMode::System, false),
            GlassThemeKind::DarkSmoked
        );
        assert_eq!(
            resolve_glass_theme(ThemeMode::Clear, false),
            GlassThemeKind::Clear
        );
        assert_eq!(
            resolve_glass_theme(ThemeMode::Clear, true),
            GlassThemeKind::Clear
        );
    }

    #[test]
    fn dark_and_frost_menus_use_opposing_ink_and_shared_bar_optics() {
        let clear = menu_material(GlassThemeKind::Clear);
        let dark = menu_material(GlassThemeKind::DarkSmoked);
        let dark_bar = bar_glass_override(GlassThemeKind::DarkSmoked);
        let frost = menu_material(GlassThemeKind::Frost);
        assert_eq!(clear.legibility_mode, 0.0);
        assert!(clear.text_shadow);
        assert_eq!(dark.tint, dark_bar.tint.unwrap());
        assert_eq!(dark.saturation, dark_bar.saturation.unwrap());
        assert_eq!(dark.brightness, dark_bar.brightness.unwrap());
        assert_eq!(dark.legibility_mode, dark_bar.legibility_mode);
        assert!(!dark.text_shadow);
        assert!(frost.legibility_mode > 0.0);
        assert!(!frost.text_shadow);
        assert_eq!(dark.text, TEXT_PRIMARY_LIGHT_INK);
        assert_eq!(frost.text, TEXT_PRIMARY_DARK_INK);
        assert_ne!(dark.hover_fill, frost.hover_fill);

        for kind in [
            GlassThemeKind::Clear,
            GlassThemeKind::DarkSmoked,
            GlassThemeKind::Frost,
        ] {
            let menu = menu_material(kind);
            let tip = tooltip_material(kind);
            assert_eq!(tip.tint, menu.tint);
            assert_eq!(tip.blur_radius, menu.blur_radius);
            assert_eq!(tip.saturation, menu.saturation);
            assert_eq!(tip.brightness, menu.brightness);
            assert_eq!(tip.legibility_mode, menu.legibility_mode);
            assert_eq!(tip.text, menu.text);
            assert_eq!(tip.text_shadow, menu.text_shadow);
            assert!(tip.refraction_px < menu.refraction_px);
        }
    }
}

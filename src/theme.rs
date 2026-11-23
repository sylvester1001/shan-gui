//! Shared surface for the bar and later windows.
//!
//! Light is what the menu uses now. Dark is a stub so a later switch has a
//! place to land; nothing in the UI reads it yet.

use crate::config::{InactiveCardStyle, UiFontPreset};
use crate::ui::palette;
use crate::ui::typography::{MenuFonts, menu_fonts};

/// Glass and chrome values. Lengths are logical pixels. Colors are `0xRRGGBBAA`.
#[derive(Clone, Copy, Debug)]
pub struct Material {
    pub tint: [f32; 4],
    pub blur_radius: f32,
    pub saturation: f32,
    pub rim_width: f32,
    pub rim_intensity: f32,
    pub spec_power: f32,
    pub refraction_px: f32,
    pub text: u32,
    /// Secondary labels. No menu row uses this yet; later windows will.
    #[allow(dead_code)]
    pub text_secondary: u32,
    pub text_disabled: u32,
    pub separator: u32,
    pub hover: u32,
    pub shadow_sigma: f32,
    pub shadow_alpha: f32,
    pub shadow_offset_y: f32,
    pub sheen: f32,
    pub noise: f32,
    pub light_dir: [f32; 2],
}

#[derive(Clone)]
pub struct MenuLook {
    pub material: Material,
    pub fonts: MenuFonts,
}

pub fn menu_look(preset: UiFontPreset, cjk_weight: u16, card: InactiveCardStyle) -> MenuLook {
    MenuLook {
        material: light(card),
        fonts: menu_fonts(preset, cjk_weight),
    }
}

pub fn light(card: InactiveCardStyle) -> Material {
    Material {
        tint: [1.0, 1.0, 1.0, 0.22],
        blur_radius: 16.0,
        saturation: 1.45,
        rim_width: 1.0,
        rim_intensity: 0.55,
        spec_power: 8.0,
        refraction_px: 2.0,
        text: palette::TEXT_PRIMARY,
        text_secondary: palette::TEXT_SECONDARY,
        text_disabled: dim(palette::TEXT_SECONDARY),
        separator: palette::PILL_ACTIVE_BORDER,
        hover: palette::card_background(card),
        shadow_sigma: 3.5,
        shadow_alpha: 0.28,
        shadow_offset_y: 1.0,
        sheen: 0.10,
        noise: 0.012,
        light_dir: [-0.55, -0.84],
    }
}

/// Not selected by any window yet.
#[allow(dead_code)]
pub fn dark() -> Material {
    Material {
        tint: [0.08, 0.09, 0.12, 0.42],
        blur_radius: 16.0,
        saturation: 1.2,
        rim_width: 1.0,
        rim_intensity: 0.35,
        spec_power: 8.0,
        refraction_px: 2.0,
        text: 0xf4f4f5ff,
        text_secondary: 0xe4e4e7b0,
        text_disabled: 0xe4e4e766,
        separator: 0xffffff22,
        hover: 0xffffff18,
        shadow_sigma: 4.0,
        shadow_alpha: 0.4,
        shadow_offset_y: 1.0,
        sheen: 0.06,
        noise: 0.012,
        light_dir: [-0.55, -0.84],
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
    fn light_hover_is_the_bar_card_fill() {
        assert_eq!(
            light(InactiveCardStyle::SoftCharcoal).hover,
            palette::card_background(InactiveCardStyle::SoftCharcoal)
        );
        assert_eq!(
            light(InactiveCardStyle::ClearMist).hover,
            palette::card_background(InactiveCardStyle::ClearMist)
        );
        assert_ne!(
            light(InactiveCardStyle::SoftCharcoal).hover,
            light(InactiveCardStyle::ClearMist).hover
        );
        let light = light(InactiveCardStyle::SoftCharcoal);
        assert_eq!(light.text_secondary, palette::TEXT_SECONDARY);
        assert_ne!(light.text, light.text_secondary);
        assert_ne!(light.text_disabled, light.text_secondary);
    }
}

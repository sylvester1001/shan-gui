//! Semantic color palette (`0xRRGGBBAA`) used by the bar UI across themes.

use crate::config::InactiveCardStyle;
use crate::theme::GlassThemeKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiPalette {
    pub text_primary: u32,
    pub text_secondary: u32,

    pub divider: u32,
    pub capsule_divider: u32,

    pub icon_hover_bg: u32,
    pub icon_active_hover_bg: u32,
    pub icon_pressed_bg: u32,
    pub icon_active_bg: u32,

    pub pill_active_bg: u32,
    pub pill_active_hover_bg: u32,
    pub pill_hover_bg: u32,
    pub pill_pressed_bg: u32,
    pub pill_idle_charcoal_bg: u32,
    pub pill_idle_mist_bg: u32,

    pub drag_sheen_top: u32,
    pub drag_sheen_bottom: u32,
    pub drag_land_sheen: u32,

    pub right_capsule_bg: u32,
    pub right_capsule_border: u32,
    pub right_item_hover: u32,
    pub right_item_pressed: u32,

    pub indicator_active: u32,
    pub indicator_active_glow: u32,
    pub active_glow_core: u32,
    pub active_glow_aura: u32,
    pub indicator_open: u32,
    pub badge_bg: u32,
    pub badge_border: u32,
    pub badge_text: u32,

    pub uac_urgent_bg: u32,
    pub uac_urgent_border: u32,
    pub indicator_uac: u32,
    pub indicator_uac_glow: u32,
    pub uac_glow_core: u32,
    pub uac_glow_aura: u32,
}

impl UiPalette {
    pub const fn for_glass(kind: GlassThemeKind) -> Self {
        match kind {
            GlassThemeKind::DarkSmoked => Self::dark_smoked(),
            GlassThemeKind::Frost => Self::frost(),
            GlassThemeKind::Clear => Self::clear_light_ink(),
        }
    }

    /// Resting fill of a bar tab / window button.
    pub const fn card_background(&self, style: InactiveCardStyle) -> u32 {
        match style {
            InactiveCardStyle::SoftCharcoal => self.pill_idle_charcoal_bg,
            InactiveCardStyle::ClearMist => self.pill_idle_mist_bg,
        }
    }

    /// iOS-style deep obsidian smoked glass: crisp white ink with subtle luminous frost pills.
    pub const fn dark_smoked() -> Self {
        Self {
            text_primary: 0xf8fafcff,
            text_secondary: 0xffffffc4,

            divider: 0xffffff22,
            capsule_divider: 0xffffff18,

            icon_hover_bg: 0xffffff16,
            icon_active_hover_bg: 0xffffff24,
            icon_pressed_bg: 0xffffff2c,
            icon_active_bg: 0xffffff1a,

            pill_active_bg: 0xffffff18,
            pill_active_hover_bg: 0xffffff22,
            pill_hover_bg: 0xffffff14,
            pill_pressed_bg: 0xffffff28,
            pill_idle_charcoal_bg: 0xffffff0c,
            pill_idle_mist_bg: 0xffffff06,

            drag_sheen_top: 0xffffff2a,
            drag_sheen_bottom: 0xffffff0c,
            drag_land_sheen: 0xffffff2e,

            right_capsule_bg: 0xffffff12,
            right_capsule_border: 0xffffff18,
            right_item_hover: 0xffffff1a,
            right_item_pressed: 0xffffff28,

            indicator_active: 0x7dd3fcff,
            indicator_active_glow: 0x60a5fa99,
            active_glow_core: 0x7cc4ff48,
            active_glow_aura: 0x60a5fa26,
            indicator_open: 0xffffffb8,
            badge_bg: 0x090d16b8,
            badge_border: 0xffffff28,
            badge_text: 0xf8fafcff,

            uac_urgent_bg: 0xf59e0b30,
            uac_urgent_border: 0xf59e0b70,
            indicator_uac: 0xf59e0bff,
            indicator_uac_glow: 0xf59e0b88,
            uac_glow_core: 0xf59e0b44,
            uac_glow_aura: 0xf59e0b20,
        }
    }

    /// Ultra-clear crystal glass over dark/mid desktop: preserves the classic charcoal-whisper pills.
    pub const fn clear_light_ink() -> Self {
        Self {
            text_primary: 0xf8fafcff,
            text_secondary: 0xffffffc8,

            divider: 0xffffff22,
            capsule_divider: 0xffffff16,

            icon_hover_bg: 0x0f172a19,
            icon_active_hover_bg: 0x0f172a2f,
            icon_pressed_bg: 0x0f172a30,
            icon_active_bg: 0x0f172a29,

            pill_active_bg: 0x0f172a2e,
            pill_active_hover_bg: 0x0f172a34,
            pill_hover_bg: 0x0f172a21,
            pill_pressed_bg: 0x0f172a38,
            pill_idle_charcoal_bg: 0x0f172a18,
            pill_idle_mist_bg: 0x0f172a0b,

            drag_sheen_top: 0xffffff26,
            drag_sheen_bottom: 0xffffff08,
            drag_land_sheen: 0xffffff28,

            right_capsule_bg: 0x0f172a24,
            right_capsule_border: 0xffffff14,
            right_item_hover: 0xffffff14,
            right_item_pressed: 0xffffff22,

            indicator_active: 0x7dd3fcff,
            indicator_active_glow: 0x60a5fa99,
            active_glow_core: 0x7cc4ff44,
            active_glow_aura: 0x60a5fa24,
            indicator_open: 0xffffffbd,
            badge_bg: 0x0f172a7a,
            badge_border: 0xffffff22,
            badge_text: 0xf8fafcff,

            uac_urgent_bg: 0xf59e0b30,
            uac_urgent_border: 0xf59e0b70,
            indicator_uac: 0xf59e0bff,
            indicator_uac_glow: 0xf59e0b88,
            uac_glow_core: 0xf59e0b44,
            uac_glow_aura: 0xf59e0b20,
        }
    }

    /// Airy ice-light frost glass: crisp dark charcoal ink with subtle crystal glass capsules.
    pub const fn frost() -> Self {
        Self {
            text_primary: 0x14161aff,
            text_secondary: 0x1e2430b8,

            divider: 0x0f172a1c,
            capsule_divider: 0x0f172a16,

            icon_hover_bg: 0x0f172a0f,
            icon_active_hover_bg: 0x0f172a20,
            icon_pressed_bg: 0x0f172a24,
            icon_active_bg: 0x0f172a16,

            pill_active_bg: 0x0f172a14,
            pill_active_hover_bg: 0x0f172a1e,
            pill_hover_bg: 0x0f172a0e,
            pill_pressed_bg: 0x0f172a22,
            pill_idle_charcoal_bg: 0x0f172a09,
            pill_idle_mist_bg: 0x0f172a04,

            drag_sheen_top: 0xffffff68,
            drag_sheen_bottom: 0xffffff26,
            drag_land_sheen: 0xffffff6c,

            right_capsule_bg: 0x0f172a0d,
            right_capsule_border: 0x0f172a14,
            right_item_hover: 0x0f172a10,
            right_item_pressed: 0x0f172a1e,

            indicator_active: 0x2563ebff,
            indicator_active_glow: 0x3b82f688,
            active_glow_core: 0x3b82f63c,
            active_glow_aura: 0x60a5fa22,
            indicator_open: 0x1e293b88,
            badge_bg: 0xffffffc8,
            badge_border: 0x0f172a20,
            badge_text: 0x14161aff,

            uac_urgent_bg: 0xf59e0b2c,
            uac_urgent_border: 0xd9770678,
            indicator_uac: 0xd97706ff,
            indicator_uac_glow: 0xf59e0b80,
            uac_glow_core: 0xf59e0b3c,
            uac_glow_aura: 0xf59e0b1e,
        }
    }
}

pub const TEXT_PRIMARY_LIGHT_INK: u32 = UiPalette::dark_smoked().text_primary;
pub const TEXT_SECONDARY_LIGHT_INK: u32 = UiPalette::dark_smoked().text_secondary;
pub const TEXT_PRIMARY_DARK_INK: u32 = UiPalette::frost().text_primary;
pub const TEXT_SECONDARY_DARK_INK: u32 = UiPalette::frost().text_secondary;

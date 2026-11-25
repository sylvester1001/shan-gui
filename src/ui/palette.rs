//! Color palette (RGBA `0xRRGGBBAA`) used by the bar UI.

use crate::config::InactiveCardStyle;

/// Resting fill of a bar tab / window button. The menu hover reads this
/// instead of keeping its own copy of the color.
pub fn card_background(style: InactiveCardStyle) -> u32 {
    match style {
        InactiveCardStyle::SoftCharcoal => PILL_IDLE_CHARCOAL_BG,
        InactiveCardStyle::ClearMist => PILL_IDLE_MIST_BG,
    }
}

pub const TEXT_PRIMARY: u32 = 0xf8fafcff;
pub const TEXT_SECONDARY: u32 = 0xffffffc8;

pub const ICON_HOVER_BG: u32 = 0x0f172a19;
pub const ICON_ACTIVE_HOVER_BG: u32 = 0x0f172a2f;
pub const ICON_PRESSED_BG: u32 = 0x0f172a30;
pub const ICON_ACTIVE_BG: u32 = 0x0f172a29;

pub const PILL_ACTIVE_BG: u32 = 0x0f172a2e;
pub const PILL_ACTIVE_HOVER_BG: u32 = 0x0f172a34;
pub const PILL_ACTIVE_BORDER: u32 = 0xffffff18;
pub const PILL_HOVER_BG: u32 = 0x0f172a21;
pub const PILL_PRESSED_BG: u32 = 0x0f172a38;
pub const PILL_IDLE_CHARCOAL_BG: u32 = 0x0f172a18;
pub const PILL_IDLE_MIST_BG: u32 = 0x0f172a0b;

pub const RIGHT_CAPSULE_BG: u32 = 0x0f172a24;
pub const RIGHT_CAPSULE_BORDER: u32 = 0xffffff14;
pub const RIGHT_ITEM_HOVER: u32 = 0xffffff14;
pub const RIGHT_ITEM_PRESSED: u32 = 0xffffff22;

pub const INDICATOR_ACTIVE: u32 = 0x7dd3fcff;
pub const INDICATOR_ACTIVE_GLOW: u32 = 0x60a5fa99;
pub const ACTIVE_GLOW_CORE: u32 = 0x7cc4ff44;
pub const ACTIVE_GLOW_AURA: u32 = 0x60a5fa24;
pub const INDICATOR_OPEN: u32 = 0xffffffbd;
pub const BADGE_BG: u32 = 0x0f172a7a;

pub const UAC_URGENT_BG: u32 = 0xf59e0b30;
pub const UAC_URGENT_BORDER: u32 = 0xf59e0b70;
pub const INDICATOR_UAC: u32 = 0xf59e0bff;
pub const INDICATOR_UAC_GLOW: u32 = 0xf59e0b88;
pub const UAC_GLOW_CORE: u32 = 0xf59e0b44;
pub const UAC_GLOW_AURA: u32 = 0xf59e0b20;

//! Taskbar status glyphs from Segoe Fluent Icons, the font SystemTray.dll draws with.

use super::sys_controls::NetworkState;

/// Hidden-icons chevron (`ChevronUp`).
pub const TRAY_CHEVRON: char = '\u{E70E}';

pub fn network_glyph(state: NetworkState) -> char {
    match state {
        NetworkState::Wifi => '\u{E701}',
        NetworkState::Ethernet => '\u{E839}',
        // Full Wi-Fi bars plus the warning badge. The sampler does not split
        // "no internet" into wired versus wireless.
        NetworkState::Limited => '\u{EB63}',
        NetworkState::Offline => '\u{F384}',
    }
}

pub fn volume_glyph(muted: bool, pct: u8) -> char {
    if muted {
        '\u{E74F}'
    } else if pct == 0 {
        '\u{E992}'
    } else if pct < 34 {
        '\u{E993}'
    } else if pct < 67 {
        '\u{E994}'
    } else {
        '\u{E995}'
    }
}

/// `pct` is 0–100. Level 10 is the full battery; charging uses the charging series.
pub fn battery_glyph(pct: u8, charging: bool) -> char {
    let level = u32::from(pct.min(100)) * 10 / 100;
    if level == 10 {
        return '\u{E83F}';
    }
    if charging {
        if level == 9 {
            '\u{E83E}'
        } else {
            char::from_u32(0xE85A + level).unwrap()
        }
    } else {
        char::from_u32(0xE850 + level).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_glyphs_follow_mute_and_level() {
        assert_eq!(volume_glyph(true, 80), '\u{E74F}');
        assert_eq!(volume_glyph(false, 0), '\u{E992}');
        assert_eq!(volume_glyph(false, 10), '\u{E993}');
        assert_eq!(volume_glyph(false, 50), '\u{E994}');
        assert_eq!(volume_glyph(false, 90), '\u{E995}');
    }

    #[test]
    fn network_glyphs_match_the_fluent_set() {
        assert_eq!(network_glyph(NetworkState::Wifi), '\u{E701}');
        assert_eq!(network_glyph(NetworkState::Ethernet), '\u{E839}');
        assert_eq!(network_glyph(NetworkState::Limited), '\u{EB63}');
        assert_eq!(network_glyph(NetworkState::Offline), '\u{F384}');
    }

    #[test]
    fn battery_glyphs_span_empty_full_and_charging() {
        assert_eq!(battery_glyph(0, false), '\u{E850}');
        assert_eq!(battery_glyph(50, false), '\u{E855}');
        assert_eq!(battery_glyph(100, false), '\u{E83F}');
        assert_eq!(battery_glyph(0, true), '\u{E85A}');
        assert_eq!(battery_glyph(50, true), '\u{E85F}');
        assert_eq!(battery_glyph(95, true), '\u{E83E}');
        assert_eq!(battery_glyph(100, true), '\u{E83F}');
    }
}

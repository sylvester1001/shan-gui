//! Liquid Glass right-click menus for right-zone Windows 11 system controls
//! (Network, Volume, Clock, Battery), aligned 1:1 with Windows 11 10.0.26200.

use windows::{
    Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    core::{PCWSTR, w},
};

use super::host;
use super::model::{GlassRow, MenuIcon};
use crate::{taskbar::popup::MenuAnchor, theme::MenuLook, win32::wstr::encode_wide};

const FALLBACK_SETTINGS_URI: &str = "ms-settings:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemCornerKind {
    Network,
    Volume,
    Clock,
    Battery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SystemCornerEntry {
    label: &'static str,
    glyph: Option<char>,
    target: &'static str,
}

const NETWORK_ENTRIES: &[SystemCornerEntry] = &[
    SystemCornerEntry {
        label: "诊断网络问题",
        glyph: Some('\u{E90F}'),
        target: "ms-settings:troubleshoot",
    },
    SystemCornerEntry {
        label: "执行速度测试",
        glyph: Some('\u{F42F}'),
        target: "https://www.bing.com/tools/speedtest",
    },
    SystemCornerEntry {
        label: "网络和 Internet 设置",
        glyph: Some('\u{E713}'),
        target: "ms-settings:network",
    },
];

const VOLUME_ENTRIES: &[SystemCornerEntry] = &[
    SystemCornerEntry {
        label: "声音问题疑难解答",
        glyph: None,
        target: "ms-settings:troubleshoot",
    },
    SystemCornerEntry {
        label: "打开音量合成器",
        glyph: Some('\u{E713}'),
        target: "ms-settings:apps-volume",
    },
    SystemCornerEntry {
        label: "声音设置",
        glyph: Some('\u{E713}'),
        target: "ms-settings:sound",
    },
];

const CLOCK_ENTRIES: &[SystemCornerEntry] = &[
    SystemCornerEntry {
        label: "调整日期和时间",
        glyph: Some('\u{E713}'),
        target: "ms-settings:dateandtime",
    },
    SystemCornerEntry {
        label: "通知设置",
        glyph: Some('\u{E713}'),
        target: "ms-settings:notifications",
    },
];

const BATTERY_ENTRIES: &[SystemCornerEntry] = &[SystemCornerEntry {
    label: "电源和睡眠设置",
    glyph: Some('\u{E713}'),
    target: "ms-settings:powersleep",
}];

fn entries_for(kind: SystemCornerKind) -> &'static [SystemCornerEntry] {
    match kind {
        SystemCornerKind::Network => NETWORK_ENTRIES,
        SystemCornerKind::Volume => VOLUME_ENTRIES,
        SystemCornerKind::Clock => CLOCK_ENTRIES,
        SystemCornerKind::Battery => BATTERY_ENTRIES,
    }
}

fn rows_for(kind: SystemCornerKind) -> Vec<GlassRow> {
    entries_for(kind)
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            GlassRow::item_with_icon(
                idx + 1,
                entry.label,
                true,
                false,
                entry.glyph.map(MenuIcon::FluentGlyph),
            )
        })
        .collect()
}

fn target_for_command(kind: SystemCornerKind, cmd: usize) -> Option<&'static str> {
    let idx = cmd.checked_sub(1)?;
    entries_for(kind).get(idx).map(|entry| entry.target)
}

/// Opens the Liquid Glass right-click menu for a right-zone Windows 11 system control.
pub fn request_system_corner_menu(kind: SystemCornerKind, anchor: MenuAnchor, look: MenuLook) {
    let rows = rows_for(kind);
    host::open_glass_menu(rows, anchor, look, move |cmd| {
        if let Some(target) = target_for_command(kind, cmd) {
            shell_open_with_fallback(target);
        }
    });
}

fn shell_open_uri(target: &str) -> bool {
    let file_w = encode_wide(target);
    let ret = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(file_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    (ret.0 as isize) > 32
}

fn shell_open_with_fallback(target: &str) {
    if !shell_open_uri(target) && target != FALLBACK_SETTINGS_URI {
        log::warn!("[sys_corner_menu] ShellExecuteW failed for {target:?}; falling back to {FALLBACK_SETTINGS_URI}");
        let _ = shell_open_uri(FALLBACK_SETTINGS_URI);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::taskbar::menu::model::measure;

    #[test]
    fn declarative_entries_match_windows_11_system_corner_menus() {
        let net = entries_for(SystemCornerKind::Network);
        assert_eq!(net.len(), 3);
        assert_eq!(
            (net[0].glyph, net[0].label, net[0].target),
            (Some('\u{E90F}'), "诊断网络问题", "ms-settings:troubleshoot")
        );
        assert_eq!(
            (net[1].glyph, net[1].label, net[1].target),
            (
                Some('\u{F42F}'),
                "执行速度测试",
                "https://www.bing.com/tools/speedtest"
            )
        );
        assert_eq!(
            (net[2].glyph, net[2].label, net[2].target),
            (
                Some('\u{E713}'),
                "网络和 Internet 设置",
                "ms-settings:network"
            )
        );

        let vol = entries_for(SystemCornerKind::Volume);
        assert_eq!(vol.len(), 3);
        assert_eq!(
            (vol[0].glyph, vol[0].label, vol[0].target),
            (None, "声音问题疑难解答", "ms-settings:troubleshoot")
        );
        assert_eq!(
            (vol[1].glyph, vol[1].label, vol[1].target),
            (Some('\u{E713}'), "打开音量合成器", "ms-settings:apps-volume")
        );
        assert_eq!(
            (vol[2].glyph, vol[2].label, vol[2].target),
            (Some('\u{E713}'), "声音设置", "ms-settings:sound")
        );

        let clk = entries_for(SystemCornerKind::Clock);
        assert_eq!(clk.len(), 2);
        assert_eq!(
            (clk[0].glyph, clk[0].label, clk[0].target),
            (Some('\u{E713}'), "调整日期和时间", "ms-settings:dateandtime")
        );
        assert_eq!(
            (clk[1].glyph, clk[1].label, clk[1].target),
            (Some('\u{E713}'), "通知设置", "ms-settings:notifications")
        );

        let bat = entries_for(SystemCornerKind::Battery);
        assert_eq!(bat.len(), 1);
        assert_eq!(
            (bat[0].glyph, bat[0].label, bat[0].target),
            (Some('\u{E713}'), "电源和睡眠设置", "ms-settings:powersleep")
        );
    }

    #[test]
    fn command_id_maps_cleanly_and_volume_reserves_icon_gutter() {
        assert_eq!(
            target_for_command(SystemCornerKind::Network, 2),
            Some("https://www.bing.com/tools/speedtest")
        );
        assert_eq!(target_for_command(SystemCornerKind::Network, 0), None);
        assert_eq!(target_for_command(SystemCornerKind::Battery, 2), None);

        let rows = rows_for(SystemCornerKind::Volume);
        assert!(rows[0].icon.is_none());
        assert!(matches!(rows[1].icon, Some(MenuIcon::FluentGlyph('\u{E713}'))));
        let fonts = crate::fonts::menu_fonts(crate::config::UiFontPreset::Auto, 400);
        let measured =
            measure(&rows, &fonts, 1.5, crate::theme::menu_spacing()).expect("measure volume menu");
        assert!(
            measured.icon_gutter > 0,
            "volume menu must reserve icon_gutter so iconless row 0 aligns with rows 1-2"
        );
    }
}

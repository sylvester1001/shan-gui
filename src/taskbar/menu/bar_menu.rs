//! Bar settings menu (alignment, combine mode, fonts, shell actions).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED,
};

use super::popup::{append_menu_text, spawn_isolated_popup_menu};
use crate::config::{
    BarConfig, CombineMode, InactiveCardStyle, ResolvedAlignment, ResolvedCombineMode,
    SystemTaskbarSettings, TaskbarAlignment, UiFontPreset,
};

static BAR_CONFIG_DIRTY: AtomicBool = AtomicBool::new(false);

static BAR_TOGGLE_TAKEOVER_REQUESTED: AtomicBool = AtomicBool::new(false);

static BAR_QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);

pub fn take_bar_config_dirty() -> bool {
    BAR_CONFIG_DIRTY.swap(false, Ordering::AcqRel)
}

pub fn mark_bar_config_dirty() {
    BAR_CONFIG_DIRTY.store(true, Ordering::Release);
}

pub fn take_bar_menu_actions() -> (bool, bool) {
    (
        BAR_TOGGLE_TAKEOVER_REQUESTED.swap(false, Ordering::AcqRel),
        BAR_QUIT_REQUESTED.swap(false, Ordering::AcqRel),
    )
}

/// Show quick taskbar alignment, combine mode, idle pill style, and shell actions menu.
pub fn request_bar_settings_menu(
    config_path: PathBuf,
    current: BarConfig,
    sys: SystemTaskbarSettings,
    takeover_active: bool,
) {
    const CMD_ALIGN_INHERIT: usize = 10;
    const CMD_ALIGN_CENTER: usize = 11;
    const CMD_ALIGN_LEFT: usize = 12;
    const CMD_COMBINE_INHERIT: usize = 20;
    const CMD_COMBINE_ALWAYS: usize = 21;
    const CMD_COMBINE_WHEN_FULL: usize = 22;
    const CMD_COMBINE_NEVER: usize = 23;
    const CMD_STYLE_CHARCOAL: usize = 30;
    const CMD_STYLE_MIST: usize = 31;
    const CMD_FONT_AUTO: usize = 35;
    const CMD_FONT_GOOGLE_SANS: usize = 34;
    const CMD_FONT_INTER: usize = 39;
    const CMD_FONT_MISANS: usize = 36;
    const CMD_FONT_NOTO: usize = 37;
    const CMD_FONT_SYSTEM: usize = 38;
    const CMD_CJK_W_400: usize = 45;
    const CMD_CJK_W_450: usize = 46;
    const CMD_CJK_W_500: usize = 47;
    const CMD_TOGGLE_TAKEOVER: usize = 40;
    const CMD_QUIT_BAR: usize = 41;

    let sys_align_label = match sys.alignment {
        ResolvedAlignment::Center => "居中",
        ResolvedAlignment::Left => "靠左",
    };
    let sys_combine_label = match sys.combine_mode {
        ResolvedCombineMode::Always => "始终",
        ResolvedCombineMode::WhenFull => "已满时",
        ResolvedCombineMode::Never => "从不",
    };

    let build_cfg = current.clone();
    spawn_isolated_popup_menu(
        "taskbar-bar-menu",
        move |menu| {
            let checked = |on: bool| MF_STRING | if on { MF_CHECKED } else { MF_UNCHECKED };
            append_menu_text(menu, MF_STRING | MF_GRAYED, 0, "任务栏对齐 (Alignment)");
            append_menu_text(
                menu,
                checked(build_cfg.alignment == TaskbarAlignment::Inherit),
                CMD_ALIGN_INHERIT,
                &format!("跟随系统 ({sys_align_label})"),
            );
            append_menu_text(
                menu,
                checked(build_cfg.alignment == TaskbarAlignment::Center),
                CMD_ALIGN_CENTER,
                "居中 (Center)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.alignment == TaskbarAlignment::Left),
                CMD_ALIGN_LEFT,
                "靠左 (Left)",
            );

            unsafe {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            }

            append_menu_text(
                menu,
                MF_STRING | MF_GRAYED,
                0,
                "合并按钮并隐藏标签 (Combine)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.combine_mode == CombineMode::Inherit),
                CMD_COMBINE_INHERIT,
                &format!("跟随系统 ({sys_combine_label})"),
            );
            append_menu_text(
                menu,
                checked(build_cfg.combine_mode == CombineMode::Always),
                CMD_COMBINE_ALWAYS,
                "始终 (仅图标)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.combine_mode == CombineMode::WhenFull),
                CMD_COMBINE_WHEN_FULL,
                "任务栏已满时",
            );
            append_menu_text(
                menu,
                checked(build_cfg.combine_mode == CombineMode::Never),
                CMD_COMBINE_NEVER,
                "从不 (图标 + 标题)",
            );

            unsafe {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            }

            append_menu_text(menu, MF_STRING | MF_GRAYED, 0, "未激活标题底衬 (对比预览)");
            append_menu_text(
                menu,
                checked(build_cfg.inactive_card_style == InactiveCardStyle::SoftCharcoal),
                CMD_STYLE_CHARCOAL,
                "柔和深炭小胶囊",
            );
            append_menu_text(
                menu,
                checked(build_cfg.inactive_card_style == InactiveCardStyle::ClearMist),
                CMD_STYLE_MIST,
                "极淡暗雾通透",
            );

            unsafe {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            }

            append_menu_text(menu, MF_STRING | MF_GRAYED, 0, "界面字体");
            append_menu_text(
                menu,
                checked(build_cfg.font_preset == UiFontPreset::Auto),
                CMD_FONT_AUTO,
                "自动探测 (优先 MiSans)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.font_preset == UiFontPreset::GoogleSans),
                CMD_FONT_GOOGLE_SANS,
                "Google Sans Flex (英文 + MiSans 中文)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.font_preset == UiFontPreset::Inter),
                CMD_FONT_INTER,
                "Inter (开源现代英文 + MiSans 中文)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.font_preset == UiFontPreset::MiSans),
                CMD_FONT_MISANS,
                "MiSans (中英统一)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.font_preset == UiFontPreset::NotoSansSC),
                CMD_FONT_NOTO,
                "Noto Sans SC (中英统一)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.font_preset == UiFontPreset::System),
                CMD_FONT_SYSTEM,
                "系统原生 (Segoe UI Variable)",
            );

            unsafe {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            }

            append_menu_text(menu, MF_STRING | MF_GRAYED, 0, "中文字重 (CJK Weight)");
            append_menu_text(
                menu,
                checked(build_cfg.cjk_font_weight <= 425),
                CMD_CJK_W_400,
                "较轻 400 (-100 / Regular)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.cjk_font_weight > 425 && build_cfg.cjk_font_weight < 475),
                CMD_CJK_W_450,
                "适中 450 (MiSans Medium)",
            );
            append_menu_text(
                menu,
                checked(build_cfg.cjk_font_weight >= 475),
                CMD_CJK_W_500,
                "同英文 500",
            );

            unsafe {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            }

            let takeover_label = if takeover_active {
                "切换显示原生任务栏"
            } else {
                "接管并隐藏原生任务栏"
            };
            append_menu_text(menu, MF_STRING, CMD_TOGGLE_TAKEOVER, takeover_label);
            append_menu_text(menu, MF_STRING, CMD_QUIT_BAR, "退出任务栏 (Quit)");
            true
        },
        move |cmd| {
            let mut next = current.clone();
            match cmd {
                CMD_ALIGN_INHERIT => next.alignment = TaskbarAlignment::Inherit,
                CMD_ALIGN_CENTER => next.alignment = TaskbarAlignment::Center,
                CMD_ALIGN_LEFT => next.alignment = TaskbarAlignment::Left,
                CMD_COMBINE_INHERIT => next.combine_mode = CombineMode::Inherit,
                CMD_COMBINE_ALWAYS => next.combine_mode = CombineMode::Always,
                CMD_COMBINE_WHEN_FULL => next.combine_mode = CombineMode::WhenFull,
                CMD_COMBINE_NEVER => next.combine_mode = CombineMode::Never,
                CMD_STYLE_CHARCOAL => next.inactive_card_style = InactiveCardStyle::SoftCharcoal,
                CMD_STYLE_MIST => next.inactive_card_style = InactiveCardStyle::ClearMist,
                CMD_FONT_AUTO => next.font_preset = UiFontPreset::Auto,
                CMD_FONT_GOOGLE_SANS => next.font_preset = UiFontPreset::GoogleSans,
                CMD_FONT_INTER => next.font_preset = UiFontPreset::Inter,
                CMD_FONT_MISANS => next.font_preset = UiFontPreset::MiSans,
                CMD_FONT_NOTO => next.font_preset = UiFontPreset::NotoSansSC,
                CMD_FONT_SYSTEM => next.font_preset = UiFontPreset::System,
                CMD_CJK_W_400 => next.cjk_font_weight = 400,
                CMD_CJK_W_450 => next.cjk_font_weight = 450,
                CMD_CJK_W_500 => next.cjk_font_weight = 500,
                CMD_TOGGLE_TAKEOVER => {
                    BAR_TOGGLE_TAKEOVER_REQUESTED.store(true, Ordering::Release);
                    return;
                }
                CMD_QUIT_BAR => {
                    BAR_QUIT_REQUESTED.store(true, Ordering::Release);
                    return;
                }
                _ => return,
            }
            if next != current {
                if let Err(err) = next.save(&config_path) {
                    eprintln!("[bar-config] save failed: {err}");
                } else {
                    BAR_CONFIG_DIRTY.store(true, Ordering::Release);
                }
            }
        },
    );
}

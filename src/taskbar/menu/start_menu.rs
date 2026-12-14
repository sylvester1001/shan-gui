//! Start button right-click menu (Windows 11 Win+X Quick Link menu) with an in-place
//! Liquid Glass power submenu (`关机或注销`).

use std::os::windows::process::CommandExt;
use std::process::Command;

use windows::{
    Win32::{
        System::Power::SetSuspendState,
        UI::{
            Input::KeyboardAndMouse::{VK_D, VK_LWIN},
            Shell::ShellExecuteW,
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    },
    core::{PCWSTR, w},
};

use super::host;
use super::model::GlassRow;
use crate::{
    taskbar::{
        pinned::{send_key_chord, trigger_search},
        popup::MenuAnchor,
    },
    theme::MenuLook,
    win32::{com::ComGuard, wstr::encode_wide},
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const CMD_INSTALLED_APPS: usize = 1;
const CMD_POWER_OPTIONS: usize = 2;
const CMD_EVENT_VIEWER: usize = 3;
const CMD_SYSTEM: usize = 4;
const CMD_DEVICE_MANAGER: usize = 5;
const CMD_NETWORK_CONNECTIONS: usize = 6;
const CMD_DISK_MANAGEMENT: usize = 7;
const CMD_COMPUTER_MANAGEMENT: usize = 8;
const CMD_TERMINAL: usize = 9;
const CMD_TERMINAL_ADMIN: usize = 10;
const CMD_TASK_MANAGER: usize = 11;
const CMD_SETTINGS: usize = 12;
const CMD_EXPLORER: usize = 13;
const CMD_SEARCH: usize = 14;
const CMD_RUN: usize = 15;
const CMD_POWER_SUBMENU: usize = 16;
const CMD_DESKTOP: usize = 17;

const CMD_POWER_BACK: usize = 100;
const CMD_POWER_SIGN_OUT: usize = 101;
const CMD_POWER_SLEEP: usize = 102;
const CMD_POWER_SHUTDOWN: usize = 103;
const CMD_POWER_RESTART: usize = 104;

fn start_menu_rows() -> Vec<GlassRow> {
    vec![
        GlassRow::item(CMD_INSTALLED_APPS, "安装的应用", true, false),
        GlassRow::item(CMD_POWER_OPTIONS, "电源选项", true, false),
        GlassRow::item(CMD_EVENT_VIEWER, "事件查看器", true, false),
        GlassRow::item(CMD_SYSTEM, "系统", true, false),
        GlassRow::item(CMD_DEVICE_MANAGER, "设备管理器", true, false),
        GlassRow::item(CMD_NETWORK_CONNECTIONS, "网络连接", true, false),
        GlassRow::item(CMD_DISK_MANAGEMENT, "磁盘管理", true, false),
        GlassRow::item(CMD_COMPUTER_MANAGEMENT, "计算机管理", true, false),
        GlassRow::item(CMD_TERMINAL, "终端", true, false),
        GlassRow::item(CMD_TERMINAL_ADMIN, "终端管理员", true, false),
        GlassRow::separator(),
        GlassRow::item(CMD_TASK_MANAGER, "任务管理器", true, false),
        GlassRow::item(CMD_SETTINGS, "设置", true, false),
        GlassRow::item(CMD_EXPLORER, "文件资源管理器", true, false),
        GlassRow::item(CMD_SEARCH, "搜索", true, false),
        GlassRow::item(CMD_RUN, "运行", true, false),
        GlassRow::separator(),
        GlassRow::submenu_item(CMD_POWER_SUBMENU, "关机或注销"),
        GlassRow::item(CMD_DESKTOP, "桌面", true, false),
    ]
}

fn power_submenu_rows() -> Vec<GlassRow> {
    vec![
        GlassRow::item(CMD_POWER_BACK, "‹ 返回", true, false),
        GlassRow::separator(),
        GlassRow::item(CMD_POWER_SIGN_OUT, "注销", true, false),
        GlassRow::item(CMD_POWER_SLEEP, "睡眠", true, false),
        GlassRow::item(CMD_POWER_SHUTDOWN, "关机", true, false),
        GlassRow::item(CMD_POWER_RESTART, "重启", true, false),
    ]
}

fn compact_start_look(mut look: MenuLook) -> MenuLook {
    // Match Windows 11 Win+X's crisp compact row density so all 17 items fit comfortably
    // even on 1080p @ 150% DPI screens.
    look.spacing.row = 30.0;
    look.spacing.pad_y = 8.0;
    look.spacing.separator = 9.0;
    look
}

/// Opens the Liquid Glass Start button right-click menu (Windows 11 Win+X equivalent).
pub fn request_start_context_menu(anchor: MenuAnchor, look: MenuLook) {
    let menu_look = compact_start_look(look);
    let rows = start_menu_rows();
    let reopen_look = menu_look.clone();
    host::open_glass_menu(rows, anchor, menu_look, move |cmd| {
        dispatch_start_command(cmd, anchor, reopen_look);
    });
}

fn open_power_submenu(anchor: MenuAnchor, look: MenuLook) {
    let rows = power_submenu_rows();
    let reopen_look = look.clone();
    host::open_glass_menu(rows, anchor, look, move |cmd| {
        dispatch_power_command(cmd, anchor, reopen_look);
    });
}

fn dispatch_start_command(cmd: usize, anchor: MenuAnchor, look: MenuLook) {
    match cmd {
        CMD_INSTALLED_APPS => shell_open("ms-settings:appsfeatures", None),
        CMD_POWER_OPTIONS => shell_open("ms-settings:powersleep", None),
        CMD_EVENT_VIEWER => shell_open("eventvwr.msc", None),
        CMD_SYSTEM => shell_open("ms-settings:about", None),
        CMD_DEVICE_MANAGER => shell_open("devmgmt.msc", None),
        CMD_NETWORK_CONNECTIONS => shell_open("ms-settings:network", None),
        CMD_DISK_MANAGEMENT => shell_open("diskmgmt.msc", None),
        CMD_COMPUTER_MANAGEMENT => shell_open("compmgmt.msc", None),
        CMD_TERMINAL => open_terminal(false),
        CMD_TERMINAL_ADMIN => open_terminal(true),
        CMD_TASK_MANAGER => shell_open("taskmgr.exe", None),
        CMD_SETTINGS => shell_open("ms-settings:", None),
        CMD_EXPLORER => shell_open("explorer.exe", None),
        CMD_SEARCH => trigger_search(),
        CMD_RUN => shell_open(
            "explorer.exe",
            Some("shell:::{2559a1f3-21d7-11d4-bdaf-00c04f60b9f0}"),
        ),
        CMD_POWER_SUBMENU => open_power_submenu(anchor, look),
        CMD_DESKTOP => send_key_chord(&[VK_LWIN, VK_D]),
        _ => {}
    }
}

fn dispatch_power_command(cmd: usize, anchor: MenuAnchor, look: MenuLook) {
    match cmd {
        CMD_POWER_BACK => request_start_context_menu(anchor, look),
        CMD_POWER_SIGN_OUT => run_hidden_shutdown(&["/l"]),
        CMD_POWER_SLEEP => unsafe {
            let _ = SetSuspendState(false, false, false);
        },
        CMD_POWER_SHUTDOWN => run_hidden_shutdown(&["/s", "/t", "0"]),
        CMD_POWER_RESTART => run_hidden_shutdown(&["/r", "/t", "0"]),
        _ => {}
    }
}

fn shell_execute(verb: PCWSTR, target: &str, args: Option<&str>) -> bool {
    let _com = ComGuard::sta();
    let file_w = encode_wide(target);
    let args_w = args.map(encode_wide);
    let res = unsafe {
        ShellExecuteW(
            None,
            verb,
            PCWSTR(file_w.as_ptr()),
            args_w
                .as_ref()
                .map(|w| PCWSTR(w.as_ptr()))
                .unwrap_or(PCWSTR::null()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    (res.0 as isize) > 32
}

fn shell_open(target: &str, args: Option<&str>) {
    if !shell_execute(w!("open"), target, args) {
        log::warn!("[start_menu] ShellExecuteW open failed for {target:?}");
    }
}

fn open_terminal(elevated: bool) {
    let verb = if elevated { w!("runas") } else { w!("open") };
    if !shell_execute(verb, "wt.exe", None) {
        let _ = shell_execute(verb, "powershell.exe", None);
    }
}

fn run_hidden_shutdown(args: &[&str]) {
    if let Err(err) = Command::new("shutdown.exe")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    {
        log::warn!("[start_menu] shutdown.exe {:?} failed: {err}", args);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_menu_matches_native_win11_items_and_grouping() {
        let rows = start_menu_rows();
        let labels: Vec<&str> = rows
            .iter()
            .map(|r| if r.separator { "---" } else { r.label.as_str() })
            .collect();
        assert_eq!(
            labels,
            vec![
                "安装的应用",
                "电源选项",
                "事件查看器",
                "系统",
                "设备管理器",
                "网络连接",
                "磁盘管理",
                "计算机管理",
                "终端",
                "终端管理员",
                "---",
                "任务管理器",
                "设置",
                "文件资源管理器",
                "搜索",
                "运行",
                "---",
                "关机或注销",
                "桌面",
            ]
        );
        let power_row = rows.iter().find(|r| r.id == CMD_POWER_SUBMENU).unwrap();
        assert!(power_row.submenu);
    }

    #[test]
    fn power_submenu_includes_back_and_all_power_actions() {
        let rows = power_submenu_rows();
        let labels: Vec<&str> = rows
            .iter()
            .map(|r| if r.separator { "---" } else { r.label.as_str() })
            .collect();
        assert_eq!(labels, vec!["‹ 返回", "---", "注销", "睡眠", "关机", "重启"]);
    }
}

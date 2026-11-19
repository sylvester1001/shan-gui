//! Per-window context menu and grouped-window picker.

use std::sync::atomic::Ordering;

use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::WindowsAndMessaging::{
        AppendMenuW, IsIconic, IsWindow, IsZoomed, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING,
        MF_UNCHECKED, PostMessageW, SC_CLOSE, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE,
        SetForegroundWindow, ShowWindowAsync, WM_SYSCOMMAND,
    },
};

use super::popup::{append_menu_text, spawn_isolated_popup_menu, truncate_menu_label};
use crate::taskbar::tasks::{LAST_EXTERNAL_FG, activate_window_foreground};

pub fn request_window_context_menu(_owner_ui_hwnd_raw: isize, target_hwnd_raw: isize) {
    if target_hwnd_raw == 0 {
        return;
    }
    const CMD_RESTORE_OR_MAX: usize = 1;
    const CMD_MINIMIZE: usize = 2;
    const CMD_CLOSE: usize = 3;

    spawn_isolated_popup_menu(
        "taskbar-ctx-menu",
        move |menu| {
            let target = HWND(target_hwnd_raw as *mut _);
            unsafe {
                if !IsWindow(Some(target)).as_bool() {
                    return false;
                }
                let is_min = IsIconic(target).as_bool();
                let is_max = IsZoomed(target).as_bool();
                let restore_label = if is_min || is_max {
                    "还原 (Restore)"
                } else {
                    "最大化 (Maximize)"
                };
                append_menu_text(menu, MF_STRING, CMD_RESTORE_OR_MAX, restore_label);
                let min_flags = if is_min {
                    MF_STRING | MF_GRAYED
                } else {
                    MF_STRING
                };
                append_menu_text(menu, min_flags, CMD_MINIMIZE, "最小化 (Minimize)");
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                append_menu_text(menu, MF_STRING, CMD_CLOSE, "关闭窗口 (Close)");
            }
            true
        },
        move |cmd| {
            let target = HWND(target_hwnd_raw as *mut _);
            unsafe {
                if !IsWindow(Some(target)).as_bool() {
                    return;
                }
                match cmd {
                    CMD_RESTORE_OR_MAX => {
                        if IsIconic(target).as_bool() || IsZoomed(target).as_bool() {
                            let _ = ShowWindowAsync(target, SW_RESTORE);
                        } else {
                            let _ = ShowWindowAsync(target, SW_MAXIMIZE);
                        }
                        let _ = SetForegroundWindow(target);
                        LAST_EXTERNAL_FG.store(target_hwnd_raw, Ordering::Relaxed);
                    }
                    CMD_MINIMIZE => {
                        let _ = ShowWindowAsync(target, SW_MINIMIZE);
                        LAST_EXTERNAL_FG.store(0, Ordering::Relaxed);
                    }
                    CMD_CLOSE => {
                        let _ = PostMessageW(
                            Some(target),
                            WM_SYSCOMMAND,
                            WPARAM(SC_CLOSE as usize),
                            LPARAM(0),
                        );
                    }
                    _ => {}
                }
            }
        },
    );
}

/// Show a window switcher menu when clicking a grouped taskbar button with multiple windows.
pub fn request_group_window_picker(entries: Vec<(isize, String, bool)>) {
    if entries.is_empty() {
        return;
    }
    const CMD_WINDOW_BASE: usize = 100;
    const CMD_MINIMIZE_ALL: usize = 2;
    const CMD_CLOSE_ALL: usize = 3;

    let cmd_entries = entries.clone();
    spawn_isolated_popup_menu(
        "taskbar-group-picker",
        move |menu| {
            for (idx, (_, title, is_active)) in entries.iter().enumerate() {
                let flags = MF_STRING | if *is_active { MF_CHECKED } else { MF_UNCHECKED };
                let label = truncate_menu_label(title, 52);
                append_menu_text(menu, flags, CMD_WINDOW_BASE + idx, &label);
            }
            unsafe {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            }
            append_menu_text(
                menu,
                MF_STRING,
                CMD_MINIMIZE_ALL,
                "全部最小化 (Minimize all)",
            );
            append_menu_text(menu, MF_STRING, CMD_CLOSE_ALL, "全部关闭 (Close all)");
            true
        },
        move |cmd| match cmd {
            CMD_MINIMIZE_ALL => {
                unsafe {
                    for (hwnd_raw, _, _) in &cmd_entries {
                        let hwnd = HWND(*hwnd_raw as *mut _);
                        if IsWindow(Some(hwnd)).as_bool() {
                            let _ = ShowWindowAsync(hwnd, SW_MINIMIZE);
                        }
                    }
                }
                LAST_EXTERNAL_FG.store(0, Ordering::Relaxed);
            }
            CMD_CLOSE_ALL => unsafe {
                for (hwnd_raw, _, _) in &cmd_entries {
                    let hwnd = HWND(*hwnd_raw as *mut _);
                    if IsWindow(Some(hwnd)).as_bool() {
                        let _ = PostMessageW(
                            Some(hwnd),
                            WM_SYSCOMMAND,
                            WPARAM(SC_CLOSE as usize),
                            LPARAM(0),
                        );
                    }
                }
            },
            id if id >= CMD_WINDOW_BASE => {
                if let Some((hwnd_raw, _, _)) = cmd_entries.get(id - CMD_WINDOW_BASE) {
                    activate_window_foreground(*hwnd_raw);
                }
            }
            _ => {}
        },
    );
}

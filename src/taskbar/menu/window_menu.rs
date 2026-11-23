//! Per-window context menu and grouped-window picker.

use std::path::PathBuf;

use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{IsIconic, IsWindow, IsZoomed},
};

use super::bar_menu::mark_bar_config_dirty;
use super::glass_menu::{self, GlassRow};
use super::place::MenuAnchor;
use super::popup::truncate_menu_label;
use crate::config::{BarConfig, PinnedAppConfig};
use crate::taskbar::pins::{
    TrackMenuAction, apply_pin, apply_unpin, can_launch, track_menu_actions,
};
use crate::taskbar::tasks::{
    WindowAction, activate_window_foreground, clear_last_external_fg, perform_action,
    set_last_external_fg,
};
use crate::theme::MenuLook;

#[derive(Clone)]
pub struct AppContextMenu {
    pub config_path: PathBuf,
    pub config: BarConfig,
    pub pinned_id: Option<String>,
    pub launch: Option<PinnedAppConfig>,
    pub windows: Vec<(isize, String, bool)>,
}

/// Right-click menu for one unified-track slot.
///
/// Window rows call `perform_action`. Pin and unpin write `pinned_apps` and
/// mark the bar config dirty so the island hot-reloads.
pub fn request_app_context_menu(request: AppContextMenu, anchor: MenuAnchor, look: MenuLook) {
    let can_launch_app = request.launch.as_ref().is_some_and(can_launch);
    let pinned = request.pinned_id.is_some();
    let plan = track_menu_actions(pinned, can_launch_app, request.windows.len());
    let commands: Vec<TrackMenuAction> = plan
        .iter()
        .copied()
        .filter(|action| *action != TrackMenuAction::Separator)
        .collect();
    if commands.is_empty() {
        return;
    }

    let AppContextMenu {
        config_path,
        config,
        pinned_id,
        launch,
        windows,
    } = request;
    let commands_for_run = commands;
    let windows_for_run = windows.clone();
    let mut rows = Vec::new();
    let mut command_index = 0usize;
    for action in plan {
        if action == TrackMenuAction::Separator {
            rows.push(GlassRow::separator());
            continue;
        }
        if let Some(row) = planned_row(command_index, action, &windows) {
            rows.push(row);
            command_index += 1;
        }
    }

    glass_menu::open_glass_menu(rows, anchor, look, move |id| {
        let Some(action) = commands_for_run.get(id).copied() else {
            return;
        };
        run_menu_action(
            action,
            &windows_for_run,
            &config_path,
            config,
            pinned_id,
            launch,
        );
    });
}

fn planned_row(
    id: usize,
    action: TrackMenuAction,
    windows: &[(isize, String, bool)],
) -> Option<GlassRow> {
    let row = match action {
        TrackMenuAction::RestoreOrMaximize => {
            let label = match windows.first().and_then(|window| window_chrome(window.0)) {
                Some((iconic, zoomed)) if iconic || zoomed => "还原 (Restore)",
                _ => "最大化 (Maximize)",
            };
            GlassRow::item(id, label, true, false)
        }
        TrackMenuAction::Minimize => {
            let iconic = windows
                .first()
                .and_then(|window| window_chrome(window.0))
                .is_some_and(|(iconic, _)| iconic);
            GlassRow::item(id, "最小化 (Minimize)", !iconic, false)
        }
        TrackMenuAction::Close => GlassRow::item(id, "关闭窗口 (Close)", true, false),
        TrackMenuAction::OpenNew => GlassRow::item(id, "打开新窗口 (New window)", true, false),
        TrackMenuAction::Pin => GlassRow::item(id, "固定到任务栏 (Pin to taskbar)", true, false),
        TrackMenuAction::Unpin => {
            GlassRow::item(id, "从任务栏取消固定 (Unpin from taskbar)", true, false)
        }
        TrackMenuAction::MinimizeAll => {
            GlassRow::item(id, "全部最小化 (Minimize all)", true, false)
        }
        TrackMenuAction::CloseAll => GlassRow::item(id, "全部关闭 (Close all)", true, false),
        TrackMenuAction::ActivateWindow(index) => {
            let (_, title, is_active) = windows.get(index)?;
            GlassRow::item(id, truncate_menu_label(title, 52), true, *is_active)
        }
        TrackMenuAction::Separator => GlassRow::separator(),
    };
    Some(row)
}

fn run_menu_action(
    action: TrackMenuAction,
    windows: &[(isize, String, bool)],
    config_path: &PathBuf,
    mut config: BarConfig,
    pinned_id: Option<String>,
    launch: Option<PinnedAppConfig>,
) {
    match action {
        TrackMenuAction::RestoreOrMaximize => {
            let Some((hwnd_raw, _, _)) = windows.first() else {
                return;
            };
            let hwnd_raw = *hwnd_raw;
            let Some(action) = restore_or_maximize(hwnd_raw) else {
                return;
            };
            perform_action(hwnd_raw, action);
            set_last_external_fg(hwnd_raw);
        }
        TrackMenuAction::Minimize => {
            let Some((hwnd_raw, _, _)) = windows.first() else {
                return;
            };
            perform_action(*hwnd_raw, WindowAction::Minimize);
            clear_last_external_fg();
        }
        TrackMenuAction::Close => {
            let Some((hwnd_raw, _, _)) = windows.first() else {
                return;
            };
            perform_action(*hwnd_raw, WindowAction::Close);
        }
        TrackMenuAction::MinimizeAll => {
            for (hwnd_raw, _, _) in windows {
                perform_action(*hwnd_raw, WindowAction::Minimize);
            }
            clear_last_external_fg();
        }
        TrackMenuAction::CloseAll => {
            for (hwnd_raw, _, _) in windows {
                perform_action(*hwnd_raw, WindowAction::Close);
            }
        }
        TrackMenuAction::ActivateWindow(index) => {
            if let Some((hwnd_raw, _, _)) = windows.get(index) {
                activate_window_foreground(*hwnd_raw);
            }
        }
        TrackMenuAction::OpenNew => {
            if let Some(app) = launch {
                log::info!("[pins] launch new window {}", app.name);
                crate::taskbar::launch::launch(&app);
            }
        }
        TrackMenuAction::Pin => {
            let Some(app) = launch else {
                return;
            };
            let name = app.name.clone();
            let id = app.id.clone();
            if apply_pin(&mut config.pinned_apps, app) {
                save_pins(
                    config_path,
                    &config,
                    &format!("[pins] pinned {name} ({id})"),
                );
            }
        }
        TrackMenuAction::Unpin => {
            let Some(id) = pinned_id else {
                return;
            };
            if apply_unpin(&mut config.pinned_apps, &id) {
                save_pins(config_path, &config, &format!("[pins] unpinned {id}"));
            }
        }
        TrackMenuAction::Separator => {}
    }
}

fn save_pins(path: &PathBuf, config: &BarConfig, message: &str) {
    match config.save(path) {
        Ok(()) => {
            mark_bar_config_dirty();
            log::info!("{message}");
        }
        Err(err) => {
            log::warn!("[pins] save failed: {err}");
            eprintln!("[bar-config] save failed: {err}");
        }
    }
}

fn restore_or_maximize(hwnd_raw: isize) -> Option<WindowAction> {
    let (iconic, zoomed) = window_chrome(hwnd_raw)?;
    Some(if iconic || zoomed {
        WindowAction::Restore
    } else {
        WindowAction::Maximize
    })
}

/// `(iconic, zoomed)` when the hwnd still exists.
fn window_chrome(hwnd_raw: isize) -> Option<(bool, bool)> {
    if hwnd_raw == 0 {
        return None;
    }
    let target = HWND(hwnd_raw as *mut _);
    unsafe {
        if !IsWindow(Some(target)).as_bool() {
            return None;
        }
        Some((IsIconic(target).as_bool(), IsZoomed(target).as_bool()))
    }
}

/// Show a window switcher menu when clicking a grouped taskbar button with multiple windows.
pub fn request_group_window_picker(
    entries: Vec<(isize, String, bool)>,
    anchor: MenuAnchor,
    look: MenuLook,
) {
    if entries.is_empty() {
        return;
    }
    const CMD_WINDOW_BASE: usize = 100;
    const CMD_MINIMIZE_ALL: usize = 2;
    const CMD_CLOSE_ALL: usize = 3;

    let mut rows = Vec::with_capacity(entries.len() + 3);
    for (idx, (_, title, is_active)) in entries.iter().enumerate() {
        rows.push(GlassRow::item(
            CMD_WINDOW_BASE + idx,
            truncate_menu_label(title, 52),
            true,
            *is_active,
        ));
    }
    rows.push(GlassRow::separator());
    rows.push(GlassRow::item(
        CMD_MINIMIZE_ALL,
        "全部最小化 (Minimize all)",
        true,
        false,
    ));
    rows.push(GlassRow::item(
        CMD_CLOSE_ALL,
        "全部关闭 (Close all)",
        true,
        false,
    ));

    let cmd_entries = entries;
    glass_menu::open_glass_menu(rows, anchor, look, move |cmd| match cmd {
        CMD_MINIMIZE_ALL => {
            for (hwnd_raw, _, _) in &cmd_entries {
                perform_action(*hwnd_raw, WindowAction::Minimize);
            }
            clear_last_external_fg();
        }
        CMD_CLOSE_ALL => {
            for (hwnd_raw, _, _) in &cmd_entries {
                perform_action(*hwnd_raw, WindowAction::Close);
            }
        }
        id if id >= CMD_WINDOW_BASE => {
            if let Some((hwnd_raw, _, _)) = cmd_entries.get(id - CMD_WINDOW_BASE) {
                activate_window_foreground(*hwnd_raw);
            }
        }
        _ => {}
    });
}

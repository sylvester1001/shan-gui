//! Per-window context menu with native Windows Jump List sections.

use std::path::PathBuf;

use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{IsIconic, IsWindow, IsZoomed},
};

use super::bar_menu::mark_bar_config_dirty;
use super::glass_menu::{self, GlassRow, MenuIcon};
use super::place::MenuAnchor;
use super::popup::truncate_menu_label;
use crate::config::{BarConfig, PinnedAppConfig};
use crate::taskbar::jumplist::{self, JumpLaunchTarget};
use crate::taskbar::pins::{
    TrackMenuAction, apply_pin, apply_unpin, can_launch, track_menu_actions,
};
use crate::taskbar::preview::PreviewIcon;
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
    pub app_name: String,
    pub app_icon: Option<PreviewIcon>,
    pub aumid: Option<String>,
    pub exe_path: Option<String>,
    pub include_jump_list: bool,
}

enum MenuCommand {
    Track(TrackMenuAction),
    Jump(JumpLaunchTarget),
}

/// Right-click menu for one unified-track slot (with native Windows Jump List sections).
///
/// Jump List loading and icon resolution run lazily on `glass-menu-host` so the GPUI UI
/// thread never blocks on COM/filesystem reads.
pub fn request_app_context_menu(request: AppContextMenu, anchor: MenuAnchor, look: MenuLook) {
    glass_menu::open_glass_menu_lazy(anchor, look, move || build_app_menu(request))
}

fn build_app_menu(request: AppContextMenu) -> (Vec<GlassRow>, Box<dyn FnOnce(usize) + Send>) {
    let AppContextMenu {
        config_path,
        config,
        pinned_id,
        launch,
        windows,
        app_name,
        app_icon,
        aumid,
        exe_path,
        include_jump_list,
    } = request;

    let can_launch_app = launch.as_ref().is_some_and(can_launch);
    let pinned = pinned_id.is_some();

    let sections = if include_jump_list {
        jumplist::load_jump_list(aumid.as_deref(), exe_path.as_deref())
    } else {
        Vec::new()
    };

    let mut rows: Vec<GlassRow> = Vec::new();
    let mut commands: Vec<MenuCommand> = Vec::new();

    if !sections.is_empty() {
        for section in sections {
            if section.items.is_empty() {
                continue;
            }
            rows.push(GlassRow::header(section.title));
            for item in section.items {
                let id = commands.len();
                commands.push(MenuCommand::Jump(item.target));
                rows.push(GlassRow::item_with_icon(
                    id,
                    item.title,
                    true,
                    false,
                    item.icon.map(MenuIcon::Bitmap),
                ));
            }
        }
        rows.push(GlassRow::separator());

        // Native Windows 11 Jump List footer: [App Icon] <App Name>, [Pin/Unpin], [Close].
        if can_launch_app {
            let label = if app_name.trim().is_empty() {
                "打开新窗口".to_string()
            } else {
                app_name.clone()
            };
            let id = commands.len();
            commands.push(MenuCommand::Track(TrackMenuAction::OpenNew));
            rows.push(GlassRow::item_with_icon(
                id,
                label,
                true,
                false,
                app_icon.clone().map(MenuIcon::Bitmap),
            ));
        }
        if pinned {
            let id = commands.len();
            commands.push(MenuCommand::Track(TrackMenuAction::Unpin));
            rows.push(GlassRow::item_with_icon(
                id,
                "从任务栏取消固定",
                true,
                false,
                Some(MenuIcon::Unpin),
            ));
        } else if can_launch_app {
            let id = commands.len();
            commands.push(MenuCommand::Track(TrackMenuAction::Pin));
            rows.push(GlassRow::item_with_icon(
                id,
                "固定到任务栏",
                true,
                false,
                Some(MenuIcon::Pin),
            ));
        }
        if windows.len() == 1 {
            let id = commands.len();
            commands.push(MenuCommand::Track(TrackMenuAction::Close));
            rows.push(GlassRow::item_with_icon(
                id,
                "关闭窗口",
                true,
                false,
                Some(MenuIcon::Close),
            ));
        } else if windows.len() > 1 {
            let id = commands.len();
            commands.push(MenuCommand::Track(TrackMenuAction::CloseAll));
            rows.push(GlassRow::item_with_icon(
                id,
                "全部关闭",
                true,
                false,
                Some(MenuIcon::Close),
            ));
        }
    } else {
        let plan = track_menu_actions(pinned, can_launch_app, windows.len());
        for action in plan {
            if action == TrackMenuAction::Separator {
                rows.push(GlassRow::separator());
                continue;
            }
            let id = commands.len();
            if let Some(row) = planned_row(id, action, &windows, &app_name, app_icon.as_ref()) {
                commands.push(MenuCommand::Track(action));
                rows.push(row);
            }
        }
    }

    let callback: Box<dyn FnOnce(usize) + Send> = Box::new(move |id| {
        let Some(cmd) = commands.get(id) else {
            return;
        };
        match cmd {
            MenuCommand::Jump(target) => jumplist::launch_jump_target(target),
            MenuCommand::Track(action) => run_menu_action(
                *action,
                &windows,
                &config_path,
                config,
                pinned_id,
                launch,
            ),
        }
    });
    (rows, callback)
}

fn planned_row(
    id: usize,
    action: TrackMenuAction,
    windows: &[(isize, String, bool)],
    app_name: &str,
    app_icon: Option<&PreviewIcon>,
) -> Option<GlassRow> {
    let row = match action {
        TrackMenuAction::RestoreOrMaximize => {
            let (label, icon) = match windows.first().and_then(|window| window_chrome(window.0)) {
                Some((iconic, zoomed)) if iconic || zoomed => ("还原", MenuIcon::Restore),
                _ => ("最大化", MenuIcon::Maximize),
            };
            GlassRow::item_with_icon(id, label, true, false, Some(icon))
        }
        TrackMenuAction::Minimize => {
            let iconic = windows
                .first()
                .and_then(|window| window_chrome(window.0))
                .is_some_and(|(iconic, _)| iconic);
            GlassRow::item_with_icon(id, "最小化", !iconic, false, Some(MenuIcon::Minimize))
        }
        TrackMenuAction::Close => {
            GlassRow::item_with_icon(id, "关闭窗口", true, false, Some(MenuIcon::Close))
        }
        TrackMenuAction::OpenNew => {
            let label = if app_name.trim().is_empty() {
                "打开新窗口".to_string()
            } else {
                app_name.to_string()
            };
            GlassRow::item_with_icon(id, label, true, false, app_icon.cloned().map(MenuIcon::Bitmap))
        }
        TrackMenuAction::Pin => {
            GlassRow::item_with_icon(id, "固定到任务栏", true, false, Some(MenuIcon::Pin))
        }
        TrackMenuAction::Unpin => {
            GlassRow::item_with_icon(id, "从任务栏取消固定", true, false, Some(MenuIcon::Unpin))
        }
        TrackMenuAction::MinimizeAll => {
            GlassRow::item_with_icon(id, "全部最小化", true, false, Some(MenuIcon::Minimize))
        }
        TrackMenuAction::CloseAll => {
            GlassRow::item_with_icon(id, "全部关闭", true, false, Some(MenuIcon::Close))
        }
        TrackMenuAction::ActivateWindow(index) => {
            let (_, title, is_active) = windows.get(index)?;
            GlassRow::item_with_icon(
                id,
                truncate_menu_label(title, 52),
                true,
                *is_active,
                app_icon.cloned().map(MenuIcon::Bitmap),
            )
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

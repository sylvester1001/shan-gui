//! Per-window & taskbar app context menus with native Windows 11 Jump List sections
//! and a single unified footer (`<App Name>`, `Pin/Unpin`, `Close / CloseAll` always last).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use windows::Win32::{
    Foundation::HWND,
    UI::{
        Shell::{IShellItem, SHCreateItemFromParsingName, SIGDN_NORMALDISPLAY},
        WindowsAndMessaging::{IsIconic, IsWindow, IsZoomed},
    },
};
use windows::core::PCWSTR;

use super::bar_menu::mark_bar_config_dirty;
use super::host;
use super::model::{GlassRow, MenuIcon};
use crate::taskbar::popup::{IconBitmap, MenuAnchor};
use crate::config::{BarConfig, PinnedAppConfig};
use crate::taskbar::jumplist::{self, JumpLaunchTarget};
use crate::taskbar::pins::{
    TrackMenuAction, apply_pin, apply_unpin, can_launch, preview_window_menu_actions,
    track_menu_actions,
};
use crate::taskbar::tasks::{
    WindowAction, clear_last_external_fg, perform_action, set_last_external_fg,
};
use crate::theme::MenuLook;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextMenuKind {
    /// Right-clicking an app slot on the taskbar: Jump List (if any) + native Win11 footer.
    TaskbarApp,
    /// Right-clicking one thumbnail card inside the hover preview: Restore/Maximize, Minimize, Close.
    PreviewWindow,
}

#[derive(Clone)]
pub struct AppContextMenu {
    pub config_path: PathBuf,
    pub config: BarConfig,
    pub pinned_id: Option<String>,
    pub launch: Option<PinnedAppConfig>,
    pub windows: Vec<(isize, String, bool)>,
    pub app_name: String,
    pub app_icon: Option<IconBitmap>,
    pub aumid: Option<String>,
    pub exe_path: Option<String>,
    pub kind: ContextMenuKind,
}

enum MenuCommand {
    Track(TrackMenuAction),
    Jump(JumpLaunchTarget),
}

/// Right-click menu for one unified-track slot or preview window card.
///
/// Jump List loading and localized Shell display names run lazily on `glass-menu-host`
/// so the GPUI UI thread never blocks on COM/filesystem reads.
pub fn request_app_context_menu(request: AppContextMenu, anchor: MenuAnchor, look: MenuLook) {
    host::open_glass_menu_lazy(anchor, look, move || build_app_menu(request))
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
        kind,
    } = request;

    let can_launch_app = launch.as_ref().is_some_and(can_launch);
    let pinned = pinned_id.is_some();

    let display_name = aumid
        .as_deref()
        .and_then(resolve_shell_app_display_name)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(app_name);

    let mut rows: Vec<GlassRow> = Vec::new();
    let mut commands: Vec<MenuCommand> = Vec::new();

    if kind == ContextMenuKind::TaskbarApp {
        let sections = jumplist::load_jump_list_deferred(aumid.as_deref(), exe_path.as_deref());
        let mut added_jump_items = false;
        for section in sections {
            if section.items.is_empty() {
                continue;
            }
            rows.push(GlassRow::header(section.title));
            for item in section.items {
                let id = commands.len();
                commands.push(MenuCommand::Jump(item.target));
                let row_icon = match (item.icon, item.icon_spec) {
                    (Some(bmp), _) => Some(MenuIcon::Bitmap(bmp)),
                    (None, Some(spec)) => Some(MenuIcon::Pending(spec)),
                    (None, None) => None,
                };
                rows.push(GlassRow::item_with_icon(
                    id,
                    item.title,
                    true,
                    false,
                    row_icon,
                ));
                added_jump_items = true;
            }
        }
        let footer = track_menu_actions(pinned, can_launch_app, windows.len());
        if added_jump_items && !footer.is_empty() {
            rows.push(GlassRow::separator());
        }
        append_track_actions(
            &mut rows,
            &mut commands,
            &footer,
            &windows,
            &display_name,
            app_icon.as_ref(),
        );
    } else {
        let plan = preview_window_menu_actions();
        append_track_actions(
            &mut rows,
            &mut commands,
            &plan,
            &windows,
            &display_name,
            app_icon.as_ref(),
        );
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

fn append_track_actions(
    rows: &mut Vec<GlassRow>,
    commands: &mut Vec<MenuCommand>,
    plan: &[TrackMenuAction],
    windows: &[(isize, String, bool)],
    app_name: &str,
    app_icon: Option<&IconBitmap>,
) {
    for &action in plan {
        if action == TrackMenuAction::Separator {
            rows.push(GlassRow::separator());
            continue;
        }
        let id = commands.len();
        commands.push(MenuCommand::Track(action));
        rows.push(planned_row(id, action, windows, app_name, app_icon));
    }
}

fn planned_row(
    id: usize,
    action: TrackMenuAction,
    windows: &[(isize, String, bool)],
    app_name: &str,
    app_icon: Option<&IconBitmap>,
) -> GlassRow {
    match action {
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
        TrackMenuAction::CloseAll => {
            GlassRow::item_with_icon(id, "关闭所有窗口", true, false, Some(MenuIcon::Close))
        }
        TrackMenuAction::Separator => GlassRow::separator(),
    }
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
        TrackMenuAction::CloseAll => {
            for (hwnd_raw, _, _) in windows {
                perform_action(*hwnd_raw, WindowAction::Close);
            }
        }
        TrackMenuAction::OpenNew => {
            if let Some(app) = launch {
                log::debug!("[pins] launch new window {}", app.name);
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

/// Process-wide cache of localized Shell display names keyed by trimmed AUMID.
/// Avoids repeating `CoInitializeEx` + `SHCreateItemFromParsingName` + `CoUninitialize`
/// on every taskbar right-click.
static SHELL_DISPLAY_NAME_CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
const MAX_SHELL_DISPLAY_NAME_CACHE_ENTRIES: usize = 256;

/// Resolves the localized Windows Shell display name for an AUMID (e.g., `文件资源管理器`
/// for `Microsoft.Windows.Explorer`, `计算器` for `Microsoft.WindowsCalculator_...`).
pub(crate) fn resolve_shell_app_display_name(aumid: &str) -> Option<String> {
    let key = aumid.trim();
    if key.is_empty() {
        return None;
    }
    let cache = SHELL_DISPLAY_NAME_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(cached) = guard.get(key) {
            return cached.clone();
        }
    }
    let parsing_name = format!("shell:AppsFolder\\{key}");
    let wide = crate::win32::wstr::encode_wide(&parsing_name);
    let resolved = unsafe {
        let _com = crate::win32::com::ComGuard::sta();
        SHCreateItemFromParsingName::<PCWSTR, _, IShellItem>(PCWSTR(wide.as_ptr()), None)
            .ok()
            .and_then(|item| item.GetDisplayName(SIGDN_NORMALDISPLAY).ok())
            .map(crate::win32::wstr::take_pwstr)
            .filter(|s| !s.trim().is_empty())
    };
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= MAX_SHELL_DISPLAY_NAME_CACHE_ENTRIES {
            guard.clear();
        }
        guard.insert(key.to_owned(), resolved.clone());
    }
    resolved
}

/// Returns the localized Windows Shell display name for a pinned app when its saved `name`
/// is empty or matches an older auto-derived raw package fallback (e.g. `WindowsCalculator`,
/// `WindowsTerminal`, `File Explorer`), while preserving any custom user-edited name.
pub(crate) fn localized_pin_display_name(saved_name: &str, aumid: Option<&str>) -> String {
    let trimmed = saved_name.trim();
    let Some(aumid) = aumid.map(str::trim).filter(|s| !s.is_empty()) else {
        return trimmed.to_string();
    };
    if is_unlocalized_aumid_fallback(trimmed, aumid) {
        if let Some(localized) = resolve_shell_app_display_name(aumid) {
            return localized;
        }
    }
    trimmed.to_string()
}

fn is_unlocalized_aumid_fallback(saved_name: &str, aumid: &str) -> bool {
    if saved_name.is_empty() {
        return true;
    }
    if aumid.eq_ignore_ascii_case("Microsoft.Windows.Explorer")
        && saved_name.eq_ignore_ascii_case("File Explorer")
    {
        return true;
    }
    let pkg = aumid.split('!').next().unwrap_or(aumid);
    let base = pkg.rsplit_once('_').map(|(n, _)| n).unwrap_or(pkg);
    let short = base.rsplit('.').next().unwrap_or(base);
    saved_name.eq_ignore_ascii_case(short) || saved_name.eq_ignore_ascii_case(base)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_display_name_resolves_for_explorer_aumid() {
        let first = resolve_shell_app_display_name("Microsoft.Windows.Explorer");
        assert!(
            first.as_deref().is_some_and(|s| !s.is_empty()),
            "Explorer localized display name should resolve, got {first:?}"
        );
        let second = resolve_shell_app_display_name(" Microsoft.Windows.Explorer ");
        assert_eq!(second, first, "cached shell display name should match");
    }
}

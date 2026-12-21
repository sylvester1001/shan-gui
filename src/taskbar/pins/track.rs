//! Merge pinned apps with the running app groups.
//!
//! Pinned slots stay in their saved order and light up in place. A running app
//! that is not pinned is appended after them. That is the restart baseline.
//! The session order, including mixed pins and per-window drags, lives in
//! `order.rs`. Pin and unpin edit `pinned_apps` only; a running app stays on
//! the track until its windows close.

use std::path::Path;

use crate::config::PinnedAppConfig;
use crate::taskbar::launch::{is_packaged_aumid, is_virtual_shell_aumid, split_relaunch_command};
use crate::taskbar::tasks::{TaskAppGroup, TaskWindowItem};

#[derive(Clone)]
pub struct TrackEntry {
    pub key: String,
    pub pinned: Option<PinnedAppConfig>,
    pub windows: Vec<TaskWindowItem>,
}

pub fn merge_pinned_and_running(
    pinned: &[PinnedAppConfig],
    groups: &[TaskAppGroup],
) -> Vec<TrackEntry> {
    let mut claimed = vec![None; pinned.len()];
    let mut used = vec![false; groups.len()];

    for (pin_idx, pin) in pinned.iter().enumerate() {
        let Some(aumid) = pin.aumid.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(group_idx) = groups.iter().enumerate().position(|(idx, group)| {
            !used[idx]
                && group
                    .aumid
                    .as_deref()
                    .is_some_and(|group_aumid| same_aumid(group_aumid, aumid))
        }) else {
            continue;
        };
        used[group_idx] = true;
        claimed[pin_idx] = Some(group_idx);
    }

    for (pin_idx, pin) in pinned.iter().enumerate() {
        if claimed[pin_idx].is_some() {
            continue;
        }
        let Some(exe) = pin.exe_path.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        let want = normalize_exe_path(exe);
        let Some(group_idx) = groups.iter().enumerate().position(|(idx, group)| {
            !used[idx]
                && group
                    .exe_path
                    .as_deref()
                    .is_some_and(|group_exe| normalize_exe_path(group_exe) == want)
        }) else {
            continue;
        };
        used[group_idx] = true;
        claimed[pin_idx] = Some(group_idx);
    }

    let mut entries = Vec::with_capacity(pinned.len() + groups.len());
    for (pin_idx, pin) in pinned.iter().enumerate() {
        let windows = claimed[pin_idx]
            .map(|group_idx| groups[group_idx].windows.clone())
            .unwrap_or_default();
        entries.push(TrackEntry {
            key: pin.id.clone(),
            pinned: Some(pin.clone()),
            windows,
        });
    }
    for (group_idx, group) in groups.iter().enumerate() {
        if used[group_idx] {
            continue;
        }
        entries.push(TrackEntry {
            key: group.app_key.clone(),
            pinned: None,
            windows: group.windows.clone(),
        });
    }
    entries
}

fn same_aumid(left: &str, right: &str) -> bool {
    !left.is_empty() && left.eq_ignore_ascii_case(right)
}

fn normalize_exe_path(path: &str) -> String {
    let mut text = path.replace('/', "\\");
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        text = format!(r"\\{rest}");
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        text = rest.to_string();
    }
    let unc = text.starts_with(r"\\");
    let mut parts = Vec::new();
    for part in text.split('\\') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            parts.pop();
            continue;
        }
        parts.push(part);
    }
    let mut joined = parts.join("\\").to_ascii_lowercase();
    if unc {
        joined.insert_str(0, "\\\\");
    }
    joined
}

/// Context-menu rows for one track slot or single preview window card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackMenuAction {
    RestoreOrMaximize,
    Minimize,
    OpenNew,
    Pin,
    Unpin,
    Close,
    CloseAll,
    Separator,
}

/// Native Windows 11 taskbar app footer order:
/// `[App Name (OpenNew)]`, `[Pin / Unpin]`, `[Close / CloseAll]` (always at the very bottom).
pub fn track_menu_actions(
    pinned: bool,
    can_launch: bool,
    window_count: usize,
) -> Vec<TrackMenuAction> {
    let mut actions = Vec::new();
    if can_launch {
        actions.push(TrackMenuAction::OpenNew);
    }
    if pinned {
        actions.push(TrackMenuAction::Unpin);
    } else if can_launch {
        actions.push(TrackMenuAction::Pin);
    }
    if window_count == 1 {
        actions.push(TrackMenuAction::Close);
    } else if window_count > 1 {
        actions.push(TrackMenuAction::CloseAll);
    }
    actions
}

/// Native Windows 11 right-click menu on a single window thumbnail inside the hover preview:
/// `Restore/Maximize`, `Minimize`, separator, `Close` (always at the very bottom).
pub fn preview_window_menu_actions() -> Vec<TrackMenuAction> {
    vec![
        TrackMenuAction::RestoreOrMaximize,
        TrackMenuAction::Minimize,
        TrackMenuAction::Separator,
        TrackMenuAction::Close,
    ]
}

pub fn track_summary(track: &[TrackEntry]) -> String {
    if track.is_empty() {
        return "(empty)".to_string();
    }
    track
        .iter()
        .map(|entry| {
            let kind = if entry.pinned.is_some() { "pin" } else { "run" };
            format!("{}:{kind}:{}", entry.key, entry.windows.len())
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

pub fn can_launch(app: &PinnedAppConfig) -> bool {
    nonempty(app.aumid.as_deref()).is_some() || nonempty(app.exe_path.as_deref()).is_some()
}

/// Append a pin. A matching id, AUMID, or exe path is left as-is.
pub fn apply_pin(pins: &mut Vec<PinnedAppConfig>, app: PinnedAppConfig) -> bool {
    if app.id.trim().is_empty() || !can_launch(&app) {
        return false;
    }
    if pins.iter().any(|existing| same_pinned_app(existing, &app)) {
        return false;
    }
    pins.push(app);
    true
}

/// Drop a pin by id. Case does not matter. Running windows are not closed.
pub fn apply_unpin(pins: &mut Vec<PinnedAppConfig>, id: &str) -> bool {
    let id = id.trim();
    if id.is_empty() {
        return false;
    }
    let before = pins.len();
    pins.retain(|pin| !pin.id.eq_ignore_ascii_case(id));
    pins.len() != before
}

/// Identity used to pin a running app or to open another window of it.
///
/// Follows Windows's native taskbar pinning precedence:
/// 1. Packaged AppX/MSIX/SystemApps (`is_packaged`) and virtual Shell apps (`Explorer`)
///    store only `aumid` (`exe_path = None`) so they always activate via AppModel/Shell.
/// 2. Windows declaring `PKEY_AppUserModel_RelaunchCommand` (Chromium PWAs, Squirrel
///    auto-updaters, custom multi-profile launchers) preserve that exact target + args.
/// 3. Classic Win32/Electron apps retain their `exe_path` (plus optional `aumid` for
///    window grouping, localized naming, and fallback).
pub fn launch_config_from_windows(windows: &[TaskWindowItem]) -> Option<PinnedAppConfig> {
    let aumid = windows
        .iter()
        .find_map(|window| nonempty(window.aumid.as_deref()));
    let exe = windows
        .iter()
        .find_map(|window| nonempty(window.exe_path.as_deref()));
    let is_packaged = windows.iter().any(|window| window.is_packaged);
    let relaunch_command = windows
        .iter()
        .find_map(|window| nonempty(window.relaunch_command.as_deref()));
    let app_key = windows
        .first()
        .map(|window| window.app_key.as_str())
        .unwrap_or("");
    let label = windows
        .iter()
        .find(|window| window.is_active)
        .or_else(|| windows.first())
        .map(|window| window.title.as_str())
        .unwrap_or("");
    launch_config_from_parts(app_key, label, aumid, exe, is_packaged, relaunch_command)
}

fn launch_config_from_parts(
    app_key: &str,
    label: &str,
    aumid: Option<&str>,
    exe: Option<&str>,
    is_packaged: bool,
    relaunch_command: Option<&str>,
) -> Option<PinnedAppConfig> {
    let mut aumid = nonempty(aumid).map(str::to_string);
    let mut exe = nonempty(exe).map(str::to_string);
    let mut args = None;
    if aumid.is_none() && exe.is_none() {
        let key = app_key.trim();
        if key.contains('!') {
            aumid = Some(key.to_string());
        } else if looks_like_path(key) {
            exe = Some(key.to_string());
        }
    }
    if aumid.is_none() && exe.is_none() && relaunch_command.is_none() {
        return None;
    }

    let is_aumid_only_app = aumid.as_deref().is_some_and(|id| {
        is_packaged || is_packaged_aumid(id) || is_virtual_shell_aumid(id)
    });
    if is_aumid_only_app {
        exe = None;
    } else if let Some((cmd_target, cmd_args)) = relaunch_command.and_then(split_relaunch_command) {
        exe = Some(cmd_target);
        args = cmd_args;
    } else if aumid.is_some()
        && exe.as_deref().is_some_and(|p| {
            Path::new(p)
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("ApplicationFrameHost.exe"))
        })
    {
        exe = None;
    }

    if aumid.is_none() && exe.is_none() {
        return None;
    }
    let name = suggest_pin_name(aumid.as_deref(), exe.as_deref(), label);
    let id = match &aumid {
        Some(value) => value.to_ascii_lowercase(),
        None => exe.as_deref().unwrap_or("").to_ascii_lowercase(),
    };
    if id.is_empty() {
        return None;
    }
    Some(PinnedAppConfig {
        id,
        name,
        aumid,
        exe_path: exe,
        args,
    })
}

fn same_pinned_app(left: &PinnedAppConfig, right: &PinnedAppConfig) -> bool {
    let left_id = left.id.trim();
    let right_id = right.id.trim();
    if !left_id.is_empty() && left_id.eq_ignore_ascii_case(right_id) {
        return true;
    }
    if let (Some(left_aumid), Some(right_aumid)) = (
        nonempty(left.aumid.as_deref()),
        nonempty(right.aumid.as_deref()),
    ) {
        if left_aumid.eq_ignore_ascii_case(right_aumid) {
            return true;
        }
    }
    if let (Some(left_exe), Some(right_exe)) = (
        nonempty(left.exe_path.as_deref()),
        nonempty(right.exe_path.as_deref()),
    ) {
        if normalize_exe_path(left_exe) == normalize_exe_path(right_exe) {
            return true;
        }
    }
    false
}

fn suggest_pin_name(aumid: Option<&str>, exe: Option<&str>, label: &str) -> String {
    if let Some(aumid) = nonempty(aumid) {
        if aumid.contains('!') || aumid.eq_ignore_ascii_case("Microsoft.Windows.Explorer") {
            if let Some(localized) = crate::taskbar::menu::resolve_shell_app_display_name(aumid) {
                return localized;
            }
        }
    }
    if let Some(stem) = exe.and_then(exe_stem) {
        if !stem.eq_ignore_ascii_case("applicationframehost") {
            return stem;
        }
    }
    if let Some(aumid) = nonempty(aumid) {
        if let Some(localized) = crate::taskbar::menu::resolve_shell_app_display_name(aumid) {
            return localized;
        }
        let name = aumid_label(aumid);
        if !name.is_empty() {
            return name;
        }
    }
    let label = label.trim();
    if !label.is_empty() {
        return label.to_string();
    }
    "应用".to_string()
}

fn exe_stem(exe: &str) -> Option<String> {
    Path::new(exe)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::trim)
        .filter(|stem| !stem.is_empty())
        .map(str::to_string)
}

fn aumid_label(aumid: &str) -> String {
    let package = aumid.split('!').next().unwrap_or(aumid);
    package
        .rsplit_once('_')
        .map(|(name, _)| name)
        .unwrap_or(package)
        .to_string()
}

fn looks_like_path(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains('\\') || lower.contains('/') || lower.ends_with(".exe")
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(id: &str, aumid: Option<&str>, exe: Option<&str>) -> PinnedAppConfig {
        PinnedAppConfig {
            id: id.to_string(),
            name: id.to_string(),
            aumid: aumid.map(str::to_string),
            exe_path: exe.map(str::to_string),
            args: None,
        }
    }

    fn running(app_key: &str, aumid: Option<&str>, exe: Option<&str>, hwnd: isize) -> TaskAppGroup {
        let window = TaskWindowItem {
            hwnd_raw: hwnd,
            app_key: app_key.to_string(),
            aumid: aumid.map(str::to_string),
            exe_path: exe.map(str::to_string),
            is_packaged: false,
            relaunch_command: None,
            title: app_key.to_string(),
            is_active: false,
            is_minimized: false,
            is_uac: false,
            icon: None,
        };
        TaskAppGroup {
            app_key: app_key.to_string(),
            aumid: aumid.map(str::to_string),
            exe_path: exe.map(str::to_string),
            label: app_key.to_string(),
            is_active: false,
            any_minimized: false,
            all_minimized: false,
            has_uac: false,
            icon: None,
            windows: vec![window],
        }
    }

    #[test]
    fn pinned_app_lights_its_slot_and_unpinned_apps_append() {
        let pinned = vec![
            pin(
                "explorer",
                Some("Microsoft.Windows.Explorer"),
                Some(r"C:\Windows\explorer.exe"),
            ),
            pin(
                "terminal",
                Some("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App"),
                None,
            ),
            pin(
                "firefox",
                None,
                Some(r"C:\Program Files\Mozilla Firefox\..\Mozilla Firefox\firefox.exe"),
            ),
        ];
        let groups = vec![
            running(
                r"c:\program files\mozilla firefox\firefox.exe",
                None,
                Some(r"C:/Program Files/Mozilla Firefox/firefox.exe"),
                3,
            ),
            running(
                r"c:\windows\system32\notepad.exe",
                None,
                Some(r"C:\Windows\System32\notepad.exe"),
                4,
            ),
            running(
                "microsoft.windows.explorer",
                Some("microsoft.windows.explorer"),
                Some(r"\\?\C:\Windows\Explorer.exe"),
                1,
            ),
        ];

        let track = merge_pinned_and_running(&pinned, &groups);
        let keys: Vec<&str> = track.iter().map(|entry| entry.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "explorer",
                "terminal",
                "firefox",
                r"c:\windows\system32\notepad.exe"
            ]
        );
        assert_eq!(track[0].windows[0].hwnd_raw, 1);
        assert!(track[1].windows.is_empty());
        assert_eq!(track[2].windows[0].hwnd_raw, 3);
        assert_eq!(track[3].windows[0].hwnd_raw, 4);
        assert!(track[3].pinned.is_none());
        assert!(track.iter().filter(|entry| entry.key == "explorer").count() == 1);
        assert!(track_summary(&track).starts_with("explorer:pin:1"));
    }

    #[test]
    fn unpinned_running_app_stays_until_its_windows_close() {
        let explorer = pin(
            "explorer",
            Some("Microsoft.Windows.Explorer"),
            Some(r"C:\Windows\explorer.exe"),
        );
        let group = running(
            "microsoft.windows.explorer",
            Some("Microsoft.Windows.Explorer"),
            Some(r"C:\Windows\explorer.exe"),
            9,
        );

        let lit = merge_pinned_and_running(&[explorer], &[group.clone()]);
        assert_eq!(lit.len(), 1);
        assert!(lit[0].pinned.is_some());
        assert_eq!(lit[0].windows[0].hwnd_raw, 9);

        let still_open = merge_pinned_and_running(&[], &[group]);
        assert_eq!(still_open.len(), 1);
        assert!(still_open[0].pinned.is_none());
        assert_eq!(still_open[0].windows[0].hwnd_raw, 9);

        assert!(merge_pinned_and_running(&[], &[]).is_empty());
    }

    #[test]
    fn aumid_match_beats_an_exe_match() {
        let host = pin("host", None, Some(r"C:\Windows\explorer.exe"));
        let explorer = pin(
            "explorer",
            Some("Microsoft.Windows.Explorer"),
            Some(r"C:\Windows\explorer.exe"),
        );
        let group = running(
            "microsoft.windows.explorer",
            Some("Microsoft.Windows.Explorer"),
            Some(r"C:\Windows\explorer.exe"),
            7,
        );

        let track = merge_pinned_and_running(&[host, explorer], &[group]);
        assert_eq!(track.len(), 2);
        assert!(track[0].windows.is_empty());
        assert_eq!(track[1].key, "explorer");
        assert_eq!(track[1].windows[0].hwnd_raw, 7);
    }

    #[test]
    fn blank_identity_does_not_match_every_pin() {
        let pinned = pin("blank", Some(""), Some(""));
        let group = running("class:cabinet", Some(""), Some(""), 1);
        let track = merge_pinned_and_running(&[pinned], &[group]);
        assert!(track[0].windows.is_empty());
        assert_eq!(track.len(), 2);
        assert!(track[1].pinned.is_none());
    }

    #[test]
    fn unpin_keeps_a_running_window_until_it_closes() {
        let explorer = pin(
            "explorer",
            Some("Microsoft.Windows.Explorer"),
            Some(r"C:\Windows\explorer.exe"),
        );
        let group = running(
            "microsoft.windows.explorer",
            Some("Microsoft.Windows.Explorer"),
            Some(r"C:\Windows\explorer.exe"),
            9,
        );
        let mut pins = vec![explorer];
        let lit = merge_pinned_and_running(&pins, &[group.clone()]);
        assert_eq!(lit.len(), 1);
        assert!(lit[0].pinned.is_some());

        assert!(apply_unpin(&mut pins, "EXPLORER"));
        let still_open = merge_pinned_and_running(&pins, &[group]);
        assert_eq!(still_open.len(), 1);
        assert!(still_open[0].pinned.is_none());
        assert_eq!(still_open[0].windows[0].hwnd_raw, 9);
        assert!(merge_pinned_and_running(&pins, &[]).is_empty());
        assert!(!apply_unpin(&mut pins, "explorer"));
    }

    #[test]
    fn running_window_pin_uses_aumid_and_does_not_duplicate() {
        let terminal = running(
            "microsoft.windowsterminal_8wekyb3d8bbwe!app",
            Some("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App"),
            Some(r"C:\Windows\System32\ApplicationFrameHost.exe"),
            5,
        );
        let pinned = launch_config_from_windows(&terminal.windows).unwrap();
        assert_eq!(pinned.id, "microsoft.windowsterminal_8wekyb3d8bbwe!app");
        let expected_term = crate::taskbar::menu::resolve_shell_app_display_name(
            "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App",
        )
        .unwrap_or_else(|| "Microsoft.WindowsTerminal".to_string());
        assert_eq!(pinned.name, expected_term);
        assert!(can_launch(&pinned));

        let notepad = running(
            r"c:\windows\system32\notepad.exe",
            None,
            Some(r"C:\Windows\System32\notepad.exe"),
            6,
        );
        let notepad_pin = launch_config_from_windows(&notepad.windows).unwrap();
        assert_eq!(notepad_pin.id, r"c:\windows\system32\notepad.exe");
        assert_eq!(notepad_pin.name, "notepad");

        let explorer = running(
            "microsoft.windows.explorer",
            Some("microsoft.windows.explorer"),
            Some(r"C:\Windows\Explorer.exe"),
            4,
        );
        let again = launch_config_from_windows(&explorer.windows).unwrap();
        let mut pins = vec![pin(
            "explorer",
            Some("Microsoft.Windows.Explorer"),
            Some(r"C:\Windows\explorer.exe"),
        )];
        assert!(!apply_pin(&mut pins, again));
        assert!(apply_pin(&mut pins, notepad_pin.clone()));
        assert!(!apply_pin(&mut pins, notepad_pin));
        assert_eq!(pins.len(), 2);
        assert!(apply_pin(&mut pins, pinned));
        assert_eq!(pins.len(), 3);
    }

    #[test]
    fn packaged_apps_omit_exe_path_and_relaunch_command_preserves_target_and_args() {
        // Packaged Windows Settings: strips SystemSettings.exe so launch always uses AUMID.
        let mut settings = running(
            "windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel",
            Some("windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel"),
            Some(r"C:\Windows\ImmersiveControlPanel\SystemSettings.exe"),
            11,
        );
        settings.windows[0].is_packaged = true;
        let settings_pin = launch_config_from_windows(&settings.windows).unwrap();
        assert_eq!(
            settings_pin.aumid.as_deref(),
            Some("windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel")
        );
        assert_eq!(settings_pin.exe_path, None);
        assert_eq!(settings_pin.args, None);

        // Chrome PWA with PKEY_AppUserModel_RelaunchCommand keeps proxy exe + profile/app-id args.
        let mut pwa = running(
            "chrome._crx_abcdef",
            Some("Chrome._crx_abcdef"),
            Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            12,
        );
        pwa.windows[0].relaunch_command = Some(
            r#""C:\Program Files\Google\Chrome\Application\chrome_proxy.exe" --profile-directory=Default --app-id=abcdef"#.into(),
        );
        let pwa_pin = launch_config_from_windows(&pwa.windows).unwrap();
        assert_eq!(pwa_pin.aumid.as_deref(), Some("Chrome._crx_abcdef"));
        assert_eq!(
            pwa_pin.exe_path.as_deref(),
            Some(r"C:\Program Files\Google\Chrome\Application\chrome_proxy.exe")
        );
        assert_eq!(
            pwa_pin.args.as_deref(),
            Some("--profile-directory=Default --app-id=abcdef")
        );

        // Portable Win32/Electron app without relaunch_command retains direct exe_path.
        let grok = running(
            "com.anysphere.sand",
            Some("com.anysphere.sand"),
            Some(r"E:\Grok Bot\Grok Bot.exe"),
            13,
        );
        let grok_pin = launch_config_from_windows(&grok.windows).unwrap();
        assert_eq!(grok_pin.exe_path.as_deref(), Some(r"E:\Grok Bot\Grok Bot.exe"));
        assert_eq!(grok_pin.args, None);
    }

    #[test]
    fn class_only_window_is_not_pinnable() {
        let window = running("class:cabinet", Some(""), Some(""), 1);
        assert!(launch_config_from_windows(&window.windows).is_none());
        let mut pins = Vec::new();
        assert!(!apply_pin(
            &mut pins,
            PinnedAppConfig {
                id: String::new(),
                name: "x".to_string(),
                aumid: None,
                exe_path: None,
                args: None,
            }
        ));
        assert!(pins.is_empty());
    }

    #[test]
    fn track_menu_matches_native_win11_footer_with_close_always_last() {
        use TrackMenuAction::{
            Close, CloseAll, Minimize, OpenNew, Pin, RestoreOrMaximize, Separator, Unpin,
        };

        assert_eq!(track_menu_actions(true, true, 0), vec![OpenNew, Unpin]);
        assert_eq!(
            track_menu_actions(true, true, 1),
            vec![OpenNew, Unpin, Close]
        );
        assert_eq!(
            track_menu_actions(false, true, 1),
            vec![OpenNew, Pin, Close]
        );
        assert_eq!(track_menu_actions(false, false, 1), vec![Close]);
        assert_eq!(
            track_menu_actions(false, true, 2),
            vec![OpenNew, Pin, CloseAll]
        );
        assert_eq!(
            track_menu_actions(true, true, 3),
            vec![OpenNew, Unpin, CloseAll]
        );
        assert!(track_menu_actions(false, false, 0).is_empty());

        assert_eq!(
            preview_window_menu_actions(),
            vec![RestoreOrMaximize, Minimize, Separator, Close]
        );
    }
}

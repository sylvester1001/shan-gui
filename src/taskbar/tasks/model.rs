//! Pure task-window data model: grouping and stable ordering (no Win32 calls).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::RenderImage;

#[derive(Clone)]
pub struct TaskWindowItem {
    pub hwnd_raw: isize,
    pub app_key: String,
    pub aumid: Option<String>,
    pub exe_path: Option<String>,
    /// True when the process carries a Windows AppX/MSIX package identity (UWP, Store, or
    /// built-in Windows SystemApps such as Settings). Packaged apps must launch via AUMID.
    pub is_packaged: bool,
    /// Optional `PKEY_AppUserModel_RelaunchCommand` declared on the window (e.g. Chromium PWAs
    /// or Squirrel/auto-updating apps).
    pub relaunch_command: Option<String>,
    pub title: String,
    pub is_active: bool,
    pub is_minimized: bool,
    /// `consent.exe` UAC prompt waiting for confirmation (SYSTEM integrity).
    pub is_uac: bool,
    pub icon: Option<Arc<RenderImage>>,
}

#[derive(Clone)]
pub struct TaskAppGroup {
    pub app_key: String,
    pub aumid: Option<String>,
    pub exe_path: Option<String>,
    pub label: String,
    pub is_active: bool,
    pub any_minimized: bool,
    pub all_minimized: bool,
    pub has_uac: bool,
    pub icon: Option<Arc<RenderImage>>,
    pub windows: Vec<TaskWindowItem>,
}

/// Group taskbar windows by `app_key` while preserving first-seen taskbar order.
pub fn group_windows_by_app(items: &[TaskWindowItem]) -> Vec<TaskAppGroup> {
    let mut groups: Vec<TaskAppGroup> = Vec::with_capacity(items.len());
    let mut index_by_key: HashMap<&str, usize> = HashMap::with_capacity(items.len());

    for item in items {
        if let Some(&idx) = index_by_key.get(item.app_key.as_str()) {
            let group = &mut groups[idx];
            if item.is_active {
                group.is_active = true;
                group.label = item.title.clone();
                if item.icon.is_some() {
                    group.icon = item.icon.clone();
                }
            } else if group.icon.is_none() && item.icon.is_some() {
                group.icon = item.icon.clone();
            }
            group.any_minimized |= item.is_minimized;
            group.all_minimized &= item.is_minimized;
            group.has_uac |= item.is_uac;
            if group.aumid.is_none() {
                group.aumid.clone_from(&item.aumid);
            }
            if group.exe_path.is_none() {
                group.exe_path.clone_from(&item.exe_path);
            }
            group.windows.push(item.clone());
        } else {
            let idx = groups.len();
            index_by_key.insert(item.app_key.as_str(), idx);
            groups.push(TaskAppGroup {
                app_key: item.app_key.clone(),
                aumid: item.aumid.clone(),
                exe_path: item.exe_path.clone(),
                label: item.title.clone(),
                is_active: item.is_active,
                any_minimized: item.is_minimized,
                all_minimized: item.is_minimized,
                has_uac: item.is_uac,
                icon: item.icon.clone(),
                windows: vec![item.clone()],
            });
        }
    }

    groups
}

/// Keep existing keys in their original slots, drop disappeared keys, and append new ones.
fn stabilize_key_order<K: Eq + std::hash::Hash + Clone>(
    known_order: &mut Vec<K>,
    live_keys: impl IntoIterator<Item = K>,
) {
    let live_ordered: Vec<K> = live_keys.into_iter().collect();
    let live_set: HashSet<&K> = live_ordered.iter().collect();
    known_order.retain(|k| live_set.contains(k));

    let mut seen: HashSet<&K> = known_order.iter().collect();
    let mut to_add = Vec::new();
    for key in &live_ordered {
        if seen.insert(key) {
            to_add.push(key.clone());
        }
    }
    known_order.extend(to_add);
}

/// Preserve stable taskbar tab slots across Z-order changes when clicking windows.
pub fn stabilize_window_order(
    known_hwnds: &mut Vec<isize>,
    items: Vec<TaskWindowItem>,
) -> Vec<TaskWindowItem> {
    stabilize_key_order(known_hwnds, items.iter().map(|w| w.hwnd_raw));
    let mut by_hwnd: HashMap<isize, TaskWindowItem> =
        items.into_iter().map(|w| (w.hwnd_raw, w)).collect();
    known_hwnds
        .iter()
        .filter_map(|hwnd| by_hwnd.remove(hwnd))
        .collect()
}

/// Group windows by `app_key` while keeping compact app icon slots fixed across clicks.
///
/// The track no longer reads this. Session order in `pins::order` owns program
/// positions. The helper stays because slot stability is still tested here.
#[allow(dead_code)]
pub fn group_windows_by_app_ordered(
    items: &[TaskWindowItem],
    known_apps: &mut Vec<String>,
) -> Vec<TaskAppGroup> {
    let groups = group_windows_by_app(items);
    stabilize_key_order(known_apps, groups.iter().map(|g| g.app_key.clone()));
    let mut by_key: HashMap<String, TaskAppGroup> =
        groups.into_iter().map(|g| (g.app_key.clone(), g)).collect();
    known_apps
        .iter()
        .filter_map(|key| by_key.remove(key))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickOutcome {
    Activated,
    Minimized,
    Ignored,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_win(
        hwnd: isize,
        app_key: &str,
        title: &str,
        active: bool,
        minimized: bool,
    ) -> TaskWindowItem {
        TaskWindowItem {
            hwnd_raw: hwnd,
            app_key: app_key.to_string(),
            aumid: None,
            exe_path: None,
            is_packaged: false,
            relaunch_command: None,
            title: title.to_string(),
            is_active: active,
            is_minimized: minimized,
            is_uac: false,
            icon: None,
        }
    }

    #[test]
    fn groups_preserve_first_seen_order_and_track_state() {
        let mut first = fake_win(1, "c:\\app\\code.exe", "repo-a", false, true);
        first.exe_path = Some(r"C:\App\Code.exe".to_string());
        let items = vec![
            first,
            fake_win(2, "c:\\app\\chrome.exe", "Docs", false, false),
            {
                let mut active = fake_win(3, "c:\\app\\code.exe", "repo-b", true, false);
                active.aumid = Some("Code.Aumid".to_string());
                active
            },
        ];
        let groups = group_windows_by_app(&items);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].app_key, "c:\\app\\code.exe");
        assert_eq!(groups[0].aumid.as_deref(), Some("Code.Aumid"));
        assert_eq!(groups[0].exe_path.as_deref(), Some(r"C:\App\Code.exe"));
        assert_eq!(groups[0].windows.len(), 2);
        assert!(groups[0].is_active);
        assert_eq!(groups[0].label, "repo-b");
        assert!(groups[0].any_minimized);
        assert!(!groups[0].all_minimized);

        assert_eq!(groups[1].app_key, "c:\\app\\chrome.exe");
        assert_eq!(groups[1].windows.len(), 1);
        assert!(!groups[1].is_active);
    }

    #[test]
    fn stable_order_keeps_slots_when_z_order_flips_and_drops_closed() {
        let mut known_hwnds = vec![10, 20, 30];
        let reordered = vec![
            fake_win(30, "a", "A3", true, false),
            fake_win(40, "b", "B4", false, false),
            fake_win(10, "c", "C1", false, false),
        ];
        let out = stabilize_window_order(&mut known_hwnds, reordered);
        let ids: Vec<isize> = out.iter().map(|w| w.hwnd_raw).collect();
        assert_eq!(ids, vec![10, 30, 40]);

        let mut known_apps = vec!["app_a".to_string(), "app_b".to_string()];
        let items = vec![
            fake_win(2, "app_b", "B", true, false),
            fake_win(3, "app_c", "C", false, false),
            fake_win(1, "app_a", "A", false, false),
        ];
        let groups = group_windows_by_app_ordered(&items, &mut known_apps);
        let keys: Vec<&str> = groups.iter().map(|g| g.app_key.as_str()).collect();
        assert_eq!(keys, vec!["app_a", "app_b", "app_c"]);
    }
}

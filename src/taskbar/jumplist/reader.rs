//! Mtime-cached Jump List loader and section assembler for Windows applications.
//!
//! Performance & safety invariants:
//! - Never calls `IShellLinkW::Resolve` (zero disk search or network reconnect stalls).
//! - UNC network paths (`\\server\...`) and missing local paths use `SHGFI_USEFILEATTRIBUTES`
//!   so icon lookups complete in 0ms without touching the filesystem or SMB.
//! - Parsed Jump Lists are cached by `(hash_hex, auto_mtime, custom_mtime)` so repeated
//!   right-clicks hit memory in `< 1 ms`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use super::aumid_index::start_menu_aumid_for_exe;
use super::dest_list::{sort_frequent, sort_recent};
use super::hash::candidate_app_id_hashes;
use super::icons::{resolve_jump_icon, try_cached_icon};
use super::model::{JumpListItem, JumpListSection, KnownDirective};
use super::parse::{read_automatic_destinations, read_custom_destinations, resolve_auto_entry};
use crate::win32::com::ComGuard;

const EXPLORER_HASH: &str = "f01b4d95cf55d32a";

const MAX_PINNED_ITEMS: usize = 6;
const MAX_CATEGORY_ITEMS: usize = 7;
const MAX_TASK_ITEMS: usize = 6;
const MAX_TOTAL_JUMP_ITEMS: usize = 16;
const MAX_CACHED_APPS: usize = 32;

#[derive(Clone)]
struct CachedJumpList {
    auto_mtime: Option<SystemTime>,
    custom_mtime: Option<SystemTime>,
    sections: Vec<JumpListSection>,
}

static JUMP_CACHE: OnceLock<Mutex<HashMap<String, CachedJumpList>>> = OnceLock::new();

fn jump_cache() -> &'static Mutex<HashMap<String, CachedJumpList>> {
    JUMP_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn recent_dirs() -> Option<(PathBuf, PathBuf)> {
    let appdata = std::env::var_os("APPDATA")?;
    let recent = PathBuf::from(appdata)
        .join("Microsoft")
        .join("Windows")
        .join("Recent");
    Some((
        recent.join("AutomaticDestinations"),
        recent.join("CustomDestinations"),
    ))
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// Reads and caches the Jump List sections for an application identified by optional
/// `aumid` and/or `exe_path`, resolving all icons synchronously.
#[cfg(test)]
pub fn load_jump_list(aumid: Option<&str>, exe_path: Option<&str>) -> Vec<JumpListSection> {
    load_jump_list_inner(aumid, exe_path, true)
}

/// Reads and caches Jump List sections without blocking on uncached icon extraction.
///
/// Already-cached icons are returned immediately in O(1); uncached icons are returned as
/// `JumpListItem::icon_spec = Some(...)` so the menu renders text immediately at fixed icon
/// gutter geometry and fills icons asynchronously via [`resolve_jump_icon`].
pub fn load_jump_list_deferred(aumid: Option<&str>, exe_path: Option<&str>) -> Vec<JumpListSection> {
    load_jump_list_inner(aumid, exe_path, false)
}

fn load_jump_list_inner(
    aumid: Option<&str>,
    exe_path: Option<&str>,
    resolve_icons_now: bool,
) -> Vec<JumpListSection> {
    let Some((auto_dir, custom_dir)) = recent_dirs() else {
        return Vec::new();
    };
    let explicit_aumid = aumid.map(str::trim).filter(|s| !s.is_empty());
    let shortcut_aumid = exe_path.and_then(start_menu_aumid_for_exe);
    let effective_aumid = explicit_aumid.or(shortcut_aumid.as_deref());
    let mut candidates = candidate_app_id_hashes(explicit_aumid, exe_path);
    if let Some(sc_aumid) = shortcut_aumid.as_deref() {
        for h in candidate_app_id_hashes(Some(sc_aumid), None) {
            if !candidates.contains(&h) {
                candidates.push(h);
            }
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }

    // Find the first candidate hash that has either an Automatic or Custom destinations file.
    let mut chosen: Option<(String, PathBuf, PathBuf, Option<SystemTime>, Option<SystemTime>)> =
        None;
    for hash in candidates {
        let auto_path = auto_dir.join(format!("{hash}.automaticDestinations-ms"));
        let custom_path = custom_dir.join(format!("{hash}.customDestinations-ms"));
        let auto_mtime = file_mtime(&auto_path);
        let custom_mtime = file_mtime(&custom_path);
        if auto_mtime.is_some() || custom_mtime.is_some() {
            chosen = Some((hash, auto_path, custom_path, auto_mtime, custom_mtime));
            break;
        }
    }
    let Some((hash, auto_path, custom_path, auto_mtime, custom_mtime)) = chosen else {
        return Vec::new();
    };

    // Fast path: O(1) cache hit when neither file's mtime changed.
    // Hydrate any previously-deferred icons that have since landed in `ICON_CACHE`.
    if let Ok(mut cache) = jump_cache().lock() {
        if let Some(hit) = cache.get_mut(&hash) {
            if hit.auto_mtime == auto_mtime && hit.custom_mtime == custom_mtime {
                for sec in &mut hit.sections {
                    for item in &mut sec.items {
                        if item.icon.is_none() {
                            if let Some(spec) = item.icon_spec.as_ref() {
                                if let Some(cached_icon) = try_cached_icon(spec) {
                                    item.icon = cached_icon;
                                    item.icon_spec = None;
                                }
                            }
                        }
                    }
                }
                let mut sections = hit.sections.clone();
                drop(cache);
                if resolve_icons_now {
                    let _com = ComGuard::sta();
                    for sec in &mut sections {
                        for item in &mut sec.items {
                            if item.icon.is_none() {
                                if let Some(spec) = item.icon_spec.take() {
                                    item.icon = resolve_jump_icon(&spec);
                                }
                            }
                        }
                    }
                }
                return sections;
            }
        }
    }

    let sections = parse_app_jump_list(
        &hash,
        &auto_path,
        &custom_path,
        auto_mtime.is_some(),
        custom_mtime.is_some(),
        effective_aumid,
        resolve_icons_now,
    );

    if let Ok(mut cache) = jump_cache().lock() {
        if cache.len() >= MAX_CACHED_APPS {
            cache.clear();
        }
        cache.insert(
            hash,
            CachedJumpList {
                auto_mtime,
                custom_mtime,
                sections: sections.clone(),
            },
        );
    }

    sections
}

fn parse_app_jump_list(
    hash: &str,
    auto_path: &Path,
    custom_path: &Path,
    has_auto: bool,
    has_custom: bool,
    app_aumid: Option<&str>,
    resolve_icons_now: bool,
) -> Vec<JumpListSection> {
    let _com = ComGuard::sta();

    let custom = if has_custom {
        read_custom_destinations(custom_path, app_aumid, resolve_icons_now)
    } else {
        None
    };

    let auto = if has_auto {
        read_automatic_destinations(auto_path)
    } else {
        None
    };

    let mut sections: Vec<JumpListSection> = Vec::new();
    let mut total_items = 0usize;
    let mut seen_keys: Vec<String> = Vec::new();

    // 1. Pinned items from AutomaticDestinations ("已固定").
    if let Some((ref stg, ref dl)) = auto {
        if !dl.pinned.is_empty() {
            let mut items = Vec::new();
            for entry in dl.pinned.iter().take(MAX_PINNED_ITEMS) {
                if total_items >= MAX_TOTAL_JUMP_ITEMS {
                    break;
                }
                if let Some(item) = resolve_auto_entry(stg, entry, app_aumid, resolve_icons_now) {
                    let dedup = dedup_key(&item.title, &entry.path);
                    if !seen_keys.contains(&dedup) {
                        seen_keys.push(dedup);
                        items.push(item);
                        total_items += 1;
                    }
                }
            }
            if !items.is_empty() {
                sections.push(JumpListSection {
                    title: "已固定".to_string(),
                    items,
                });
            }
        }
    }

    // 2. Custom categories from CustomDestinations (e.g. "Recent Folders", "Frequent").
    if let Some(ref c) = custom {
        for cat in &c.categories {
            if total_items >= MAX_TOTAL_JUMP_ITEMS {
                break;
            }
            let budget = (MAX_TOTAL_JUMP_ITEMS - total_items).min(MAX_CATEGORY_ITEMS);
            let mut items = Vec::new();
            for item in cat.items.iter().take(budget) {
                let dedup = item.title.to_ascii_lowercase();
                if !seen_keys.contains(&dedup) {
                    seen_keys.push(dedup);
                    items.push(item.clone());
                    total_items += 1;
                }
            }
            if !items.is_empty() {
                sections.push(JumpListSection {
                    title: cat.title.clone(),
                    items,
                });
            }
        }
    }

    // 3. Known category ("常用" or "最近") from AutomaticDestinations.
    let known = custom
        .as_ref()
        .map(|c| c.known)
        .unwrap_or(KnownDirective::Unspecified);
    let (show_known, use_frequent, known_label) = match known {
        KnownDirective::Frequent => (true, true, "常用"),
        KnownDirective::Recent => (true, false, "最近"),
        KnownDirective::Hidden => (false, false, ""),
        KnownDirective::Unspecified => {
            if hash == EXPLORER_HASH {
                (true, true, "常用")
            } else {
                (true, false, "最近")
            }
        }
    };

    if show_known && total_items < MAX_TOTAL_JUMP_ITEMS {
        if let Some((ref stg, ref dl)) = auto {
            let ordered = if use_frequent {
                sort_frequent(&dl.unpinned)
            } else {
                sort_recent(&dl.unpinned)
            };
            let budget = (MAX_TOTAL_JUMP_ITEMS - total_items).min(MAX_CATEGORY_ITEMS);
            let mut items = Vec::new();
            for entry in &ordered {
                if items.len() >= budget {
                    break;
                }
                // Skip Explorer synthetic search-result entries (`&SC`).
                if entry.path.ends_with("&SC") {
                    continue;
                }
                if let Some(item) = resolve_auto_entry(stg, entry, app_aumid, resolve_icons_now) {
                    let dedup = dedup_key(&item.title, &entry.path);
                    if !seen_keys.contains(&dedup) {
                        seen_keys.push(dedup);
                        items.push(item);
                    }
                }
            }
            if !items.is_empty() {
                sections.push(JumpListSection {
                    title: known_label.to_string(),
                    items,
                });
            }
        }
    }

    // 4. Tasks ("任务") from CustomDestinations (always shown when present, e.g. New Window / Private Window).
    if let Some(c) = custom {
        if !c.tasks.is_empty() {
            let items: Vec<JumpListItem> = c.tasks.into_iter().take(MAX_TASK_ITEMS).collect();
            if !items.is_empty() {
                sections.push(JumpListSection {
                    title: "任务".to_string(),
                    items,
                });
            }
        }
    }

    sections
}

fn dedup_key(title: &str, path: &str) -> String {
    if !path.is_empty() {
        path.to_ascii_lowercase()
    } else {
        title.to_ascii_lowercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_jump_list_reads_pinned_and_frequent_on_this_machine() {
        let Some((auto_dir, _)) = recent_dirs() else {
            return;
        };
        if !auto_dir
            .join(format!("{EXPLORER_HASH}.automaticDestinations-ms"))
            .is_file()
        {
            return;
        }
        let sections = load_jump_list(Some("Microsoft.Windows.Explorer"), None);
        assert!(
            !sections.is_empty(),
            "Explorer Jump List should yield at least one section"
        );
        let total: usize = sections.iter().map(|s| s.items.len()).sum();
        assert!(total > 0, "Explorer Jump List should yield real items");
    }

    #[test]
    fn custom_destinations_parse_cleanly_across_installed_apps() {
        let Some((_, custom_dir)) = recent_dirs() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(custom_dir) else {
            return;
        };
        let _com = ComGuard::sta();
        let mut parsed_any = 0usize;
        for entry in entries.flatten().take(12) {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("customDestinations-ms") {
                continue;
            }
            if let Some(custom) = read_custom_destinations(&path, None, true) {
                if !custom.categories.is_empty() || !custom.tasks.is_empty() {
                    parsed_any += 1;
                }
            }
        }
        assert!(
            parsed_any > 0,
            "At least one installed app CustomDestinations file should yield categories or tasks"
        );
    }

    #[test]
    fn start_menu_aumid_lookup_loads_installed_app_jump_lists_cleanly() {
        // Exercise Start Menu `.lnk` -> AUMID resolution on installed apps if present on this machine.
        for exe in [r"E:\Cursor\cursor\Cursor.exe", r"D:\Zed\Zed.exe"] {
            if !Path::new(exe).is_file() {
                continue;
            }
            let aumid = start_menu_aumid_for_exe(exe);
            assert!(
                aumid.is_some(),
                "expected Start Menu shortcut AUMID for installed {exe}"
            );
            let sections = load_jump_list(None, Some(exe));
            assert!(
                !sections.is_empty(),
                "expected non-empty Jump List sections for {exe} (aumid={aumid:?})"
            );
            for sec in &sections {
                for item in &sec.items {
                    assert!(
                        !item.title.eq_ignore_ascii_case("zed.exe"),
                        "empty-title CustomDestination entry should never fall back to Zed.exe"
                    );
                    if sec.title == "Recent Folders" {
                        assert!(
                            item.icon.is_some(),
                            "Recent Folders item '{}' should resolve its icon",
                            item.title
                        );
                    }
                }
            }
        }
    }
}

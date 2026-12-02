//! COM-backed reader, safe icon extractor, mtime cache, and launcher for Windows Jump Lists
//! (`.automaticDestinations-ms` and `.customDestinations-ms`).
//!
//! Performance & safety invariants:
//! - Never calls `IShellLinkW::Resolve` (zero disk search or network reconnect stalls).
//! - UNC network paths (`\\server\...`) and missing local paths use `SHGFI_USEFILEATTRIBUTES`
//!   so icon lookups complete in 0ms without touching the filesystem or SMB.
//! - Parsed Jump Lists are cached by `(hash_hex, auto_mtime, custom_mtime)` so repeated
//!   right-clicks hit memory in `< 1 ms`.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use windows::{
    Win32::{
        Foundation::{HGLOBAL, MAX_PATH, PROPERTYKEY, SIZE},
        Graphics::Gdi::DeleteObject,
        Storage::{
            EnhancedStorage::PKEY_AppUserModel_ID,
            FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, SearchPathW},
        },
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize, IPersistFile, IPersistStream, IStream, STGM_READ,
                STGM_SHARE_DENY_WRITE, STGM_SHARE_EXCLUSIVE, STGM_TRANSACTED, STATFLAG_NONAME,
                STATSTG,
                StructuredStorage::{
                    CreateStreamOnHGlobal, IStorage, PropVariantClear, PropVariantToStringAlloc,
                    StgOpenStorage,
                },
            },
            Variant::VT_BOOL,
        },
        UI::{
            Shell::{
                Common::ITEMIDLIST,
                ExtractIconExW, IShellItem, IShellItemImageFactory, IShellLinkW,
                PropertiesSystem::IPropertyStore,
                SEE_MASK_IDLIST, SHCreateItemFromIDList, SHFILEINFOW, SHGFI_ICON,
                SHGFI_SMALLICON, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW, SHLoadIndirectString,
                SHELLEXECUTEINFOW, SIGDN_NORMALDISPLAY, SIIGBF_ICONONLY, SLGP_RAWPATH, ShellExecuteExW,
                ShellExecuteW, ShellLink,
            },
            WindowsAndMessaging::{DestroyIcon, HICON, SW_SHOWNORMAL},
        },
    },
    core::{GUID, Interface, PCWSTR, PWSTR, w},
};

use crate::taskbar::preview::PreviewIcon;
use crate::taskbar::tasks::icons::{hbitmap_to_bgra, hicon_to_bgra};

use super::dest_list::{DestEntry, ParsedDestList, parse_dest_list, sort_frequent, sort_recent};
use super::hash::candidate_app_id_hashes;

const CUSTOM_FOOTER_MAGIC: u32 = 0xBABF_FBAB;
const EXPLORER_HASH: &str = "f01b4d95cf55d32a";

const MAX_PINNED_ITEMS: usize = 6;
const MAX_CATEGORY_ITEMS: usize = 7;
const MAX_TASK_ITEMS: usize = 6;
const MAX_TOTAL_JUMP_ITEMS: usize = 16;
const MAX_CACHED_APPS: usize = 32;
const MAX_CACHED_ICONS: usize = 256;

/// `CLSID_ShellLink` = `{00021401-0000-0000-C000-000000000046}`
const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_C000_000000000046);
/// `CLSID_ShellItem` = `{9AC9FBE1-E0A2-4AD6-B4EE-E212013EA917}`
const CLSID_SHELL_ITEM: GUID = GUID::from_u128(0x9AC9FBE1_E0A2_4AD6_B4EE_E212013EA917);

/// `PKEY_Title` = `{F29F85E0-4FF9-1068-AB91-08002B27B3D9}, 2`
const PKEY_TITLE: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xF29F85E0_4FF9_1068_AB91_08002B27B3D9),
    pid: 2,
};

/// `PKEY_AppUserModel_IsDestListSeparator` = `{9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3}, 6`
const PKEY_IS_SEPARATOR: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3),
    pid: 6,
};

/// One grouped Jump List section (e.g. `已固定`, `常用`, `Recent Folders`, `最近`, `任务`).
#[derive(Clone)]
pub struct JumpListSection {
    pub title: String,
    pub items: Vec<JumpListItem>,
}

/// One executable Jump List row inside a section.
#[derive(Clone)]
pub struct JumpListItem {
    pub title: String,
    pub icon: Option<PreviewIcon>,
    pub target: JumpLaunchTarget,
}

/// Resolved launch payload for clicking a Jump List entry.
#[derive(Clone, Debug)]
pub enum JumpLaunchTarget {
    ShellLink {
        target_path: String,
        args: String,
        working_dir: String,
        pidl_bytes: Option<Vec<u8>>,
    },
    PathOrUri(String),
}

#[derive(Clone)]
struct CachedJumpList {
    auto_mtime: Option<SystemTime>,
    custom_mtime: Option<SystemTime>,
    sections: Vec<JumpListSection>,
}

static JUMP_CACHE: OnceLock<Mutex<HashMap<String, CachedJumpList>>> = OnceLock::new();
static ICON_CACHE: OnceLock<Mutex<HashMap<String, Option<PreviewIcon>>>> = OnceLock::new();

fn jump_cache() -> &'static Mutex<HashMap<String, CachedJumpList>> {
    JUMP_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn icon_cache() -> &'static Mutex<HashMap<String, Option<PreviewIcon>>> {
    ICON_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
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

const START_MENU_RESCAN_COOLDOWN: Duration = Duration::from_secs(300);

struct StartMenuAumidIndex {
    exe_to_aumid: HashMap<String, String>,
    last_scan: Option<Instant>,
    scanning: bool,
}

static START_MENU_AUMID_INDEX: OnceLock<Mutex<StartMenuAumidIndex>> = OnceLock::new();

fn aumid_index_lock() -> &'static Mutex<StartMenuAumidIndex> {
    START_MENU_AUMID_INDEX.get_or_init(|| {
        Mutex::new(StartMenuAumidIndex {
            exe_to_aumid: HashMap::new(),
            last_scan: None,
            scanning: false,
        })
    })
}

/// Pre-warms the Start Menu `.lnk -> AUMID` lookup table on a background thread so
/// even the very first right-click after startup or long idle never blocks on disk/COM I/O.
pub fn warm_aumid_index_async() {
    let lock = aumid_index_lock();
    let should_spawn = {
        let Ok(mut index) = lock.lock() else {
            return;
        };
        if index.scanning {
            false
        } else {
            index.scanning = true;
            true
        }
    };
    if !should_spawn {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("jumplist-aumid-index".to_string())
        .spawn(move || {
            let map = scan_start_menu_aumids();
            if let Ok(mut index) = aumid_index_lock().lock() {
                index.exe_to_aumid = map;
                index.last_scan = Some(Instant::now());
                index.scanning = false;
            }
        });
}

fn normalize_exe_lookup_key(path: &str) -> String {
    let trimmed = path.trim().trim_matches('"');
    let clean = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    clean.replace('/', "\\").to_ascii_lowercase()
}

/// Resolves the `PKEY_AppUserModel_ID` declared by a Win32 app's Start Menu `.lnk` shortcut
/// when its running HWND does not expose a window-level AUMID (e.g. Electron / GPUI apps using
/// `SetCurrentProcessExplicitAppUserModelID`).
///
/// After the initial population (pre-warmed asynchronously at startup), cache misses NEVER
/// block the right-click menu path: stale refreshes run asynchronously in the background.
fn start_menu_aumid_for_exe(exe_path: &str) -> Option<String> {
    let key = normalize_exe_lookup_key(exe_path);
    if key.is_empty() {
        return None;
    }
    let lock = aumid_index_lock();
    enum Action {
        Hit(String),
        SyncFirstScan,
        AsyncRefresh,
        Miss,
    }
    let action = {
        let Ok(mut index) = lock.lock() else {
            return None;
        };
        if let Some(hit) = index.exe_to_aumid.get(&key) {
            Action::Hit(hit.clone())
        } else if index.last_scan.is_none() && !index.scanning {
            index.scanning = true;
            Action::SyncFirstScan
        } else if !index.scanning
            && index
                .last_scan
                .is_some_and(|t| t.elapsed() >= START_MENU_RESCAN_COOLDOWN)
        {
            Action::AsyncRefresh
        } else {
            Action::Miss
        }
    };

    match action {
        Action::Hit(hit) => Some(hit),
        Action::SyncFirstScan => {
            let map = scan_start_menu_aumids();
            let hit = map.get(&key).cloned();
            if let Ok(mut index) = lock.lock() {
                index.exe_to_aumid = map;
                index.last_scan = Some(Instant::now());
                index.scanning = false;
            }
            hit
        }
        Action::AsyncRefresh => {
            warm_aumid_index_async();
            None
        }
        Action::Miss => None,
    }
}

fn scan_start_menu_aumids() -> HashMap<String, String> {
    let _com = ComStaGuard::enter();
    let mut map = HashMap::new();
    let mut roots = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        roots.push(
            PathBuf::from(appdata)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs"),
        );
    }
    if let Some(programdata) = std::env::var_os("ProgramData") {
        roots.push(
            PathBuf::from(programdata)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs"),
        );
    }
    for root in roots {
        collect_shortcut_aumids(&root, 0, &mut map);
    }
    map
}

fn collect_shortcut_aumids(dir: &Path, depth: usize, out: &mut HashMap<String, String>) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            collect_shortcut_aumids(&path, depth + 1, out);
        } else if ft.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
        {
            if let Some((exe_key, aumid)) = read_shortcut_exe_and_aumid(&path) {
                out.entry(exe_key).or_insert(aumid);
            }
        }
    }
}

fn read_shortcut_exe_and_aumid(lnk_path: &Path) -> Option<(String, String)> {
    let wide_lnk = encode_wide(lnk_path.to_str()?);
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistFile = link.cast().ok()?;
        persist.Load(PCWSTR(wide_lnk.as_ptr()), STGM_READ).ok()?;

        let store: IPropertyStore = link.cast().ok()?;
        let mut pv = store.GetValue(&PKEY_AppUserModel_ID).ok()?;
        let aumid = PropVariantToStringAlloc(&pv).ok().map(|p| take_pwstr(p));
        let _ = PropVariantClear(&mut pv);
        let aumid = aumid?.trim().to_string();
        if aumid.is_empty() {
            return None;
        }

        let mut path_buf = [0u16; MAX_PATH as usize];
        let _ = link.GetPath(&mut path_buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32);
        let target = expand_env_vars(&utf16_z_to_string(&path_buf));
        let exe_key = normalize_exe_lookup_key(&target);
        if exe_key.is_empty() {
            return None;
        }
        Some((exe_key, aumid))
    }
}

/// Reads and caches the Jump List sections for an application identified by optional
/// `aumid` and/or `exe_path`. Safe to call from `glass-menu-host` (COM STA initialized automatically).
pub fn load_jump_list(aumid: Option<&str>, exe_path: Option<&str>) -> Vec<JumpListSection> {
    let Some((auto_dir, custom_dir)) = recent_dirs() else {
        return Vec::new();
    };
    let explicit_aumid = aumid.map(str::trim).filter(|s| !s.is_empty());
    let shortcut_aumid = if explicit_aumid.is_none() {
        exe_path.and_then(start_menu_aumid_for_exe)
    } else {
        None
    };
    let effective_aumid = explicit_aumid.or(shortcut_aumid.as_deref());
    let candidates = candidate_app_id_hashes(effective_aumid, exe_path);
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
    if let Ok(cache) = jump_cache().lock() {
        if let Some(hit) = cache.get(&hash) {
            if hit.auto_mtime == auto_mtime && hit.custom_mtime == custom_mtime {
                return hit.sections.clone();
            }
        }
    }

    let sections = parse_app_jump_list(&hash, &auto_path, &custom_path, auto_mtime.is_some(), custom_mtime.is_some());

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

/// Executes a clicked Jump List item without blocking the UI or spawning a console window.
pub fn launch_jump_target(target: &JumpLaunchTarget) {
    let target = target.clone();
    std::thread::Builder::new()
        .name("jumplist-launch".to_string())
        .spawn(move || {
            let _com = ComStaGuard::enter();
            match target {
                JumpLaunchTarget::ShellLink {
                    target_path,
                    args,
                    working_dir,
                    pidl_bytes,
                } => {
                    if target_path.trim().is_empty() {
                        if let Some(bytes) = pidl_bytes.as_deref() {
                            exec_pidl(bytes);
                        }
                        return;
                    }
                    exec_path(&target_path, &args, &working_dir);
                }
                JumpLaunchTarget::PathOrUri(path) => {
                    exec_path(&path, "", "");
                }
            }
        })
        .ok();
}

struct ComStaGuard(bool);

impl ComStaGuard {
    fn enter() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KnownDirective {
    Unspecified,
    Frequent,
    Recent,
    Hidden,
}

struct ParsedCustom {
    categories: Vec<JumpListSection>,
    tasks: Vec<JumpListItem>,
    known: KnownDirective,
}

fn parse_app_jump_list(
    hash: &str,
    auto_path: &Path,
    custom_path: &Path,
    has_auto: bool,
    has_custom: bool,
) -> Vec<JumpListSection> {
    let _com = ComStaGuard::enter();

    let custom = if has_custom {
        read_custom_destinations(custom_path)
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
                if let Some(item) = resolve_auto_entry(stg, entry) {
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
                if let Some(item) = resolve_auto_entry(stg, entry) {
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

fn read_automatic_destinations(path: &Path) -> Option<(IStorage, ParsedDestList)> {
    let wide = encode_wide(path.to_str()?);
    unsafe {
        let stg: IStorage = StgOpenStorage(
            PCWSTR(wide.as_ptr()),
            None,
            STGM_READ | STGM_SHARE_DENY_WRITE | STGM_TRANSACTED,
            None,
            0,
        )
        .or_else(|_| {
            StgOpenStorage(
                PCWSTR(wide.as_ptr()),
                None,
                STGM_READ | STGM_SHARE_EXCLUSIVE,
                None,
                0,
            )
        })
        .ok()?;
        // OLE structured storage mandates `STGM_SHARE_EXCLUSIVE` when opening child streams.
        let dest_stream = stg
            .OpenStream(w!("DestList"), None, STGM_READ | STGM_SHARE_EXCLUSIVE, 0)
            .ok()?;
        let bytes = read_entire_stream(&dest_stream)?;
        let parsed = parse_dest_list(&bytes)?;
        Some((stg, parsed))
    }
}

fn resolve_auto_entry(stg: &IStorage, entry: &DestEntry) -> Option<JumpListItem> {
    let stream_name = format!("{:x}", entry.entry_id);
    let wide_name = encode_wide(&stream_name);
    let stream = unsafe {
        stg.OpenStream(
            PCWSTR(wide_name.as_ptr()),
            None,
            STGM_READ | STGM_SHARE_EXCLUSIVE,
            0,
        )
        .ok()
    };

    if let Some(stream) = stream {
        if let Some(mut item) = load_shell_link_from_stream(&stream, Some(&entry.path), false) {
            if item.title.is_empty() {
                item.title = fallback_title_from_path(&entry.path);
            }
            if !item.title.is_empty() {
                return Some(item);
            }
        }
    }

    // Fallback: use the DestList path directly if the embedded stream could not be loaded.
    if entry.path.is_empty() || entry.path.starts_with("knownfolder:") {
        return None;
    }
    let title = fallback_title_from_path(&entry.path);
    if title.is_empty() {
        return None;
    }
    let icon = icon_for_path(&entry.path, None, 0);
    Some(JumpListItem {
        title,
        icon,
        target: JumpLaunchTarget::PathOrUri(entry.path.clone()),
    })
}

fn read_custom_destinations(path: &Path) -> Option<ParsedCustom> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() < 12 {
        return None;
    }
    let stream = create_mem_stream(&bytes)?;

    let _version = stream_read_u32(&stream)?;
    let cat_count = stream_read_u32(&stream)?.min(32);
    let _reserved = stream_read_u32(&stream)?;

    let mut categories = Vec::new();
    let mut tasks = Vec::new();
    let mut known = KnownDirective::Unspecified;

    for _ in 0..cat_count {
        let Some(cat_type) = stream_read_u32(&stream) else {
            break;
        };
        match cat_type {
            // Custom named category
            0 => {
                let Some(title_chars) = stream_read_u16(&stream) else {
                    break;
                };
                let Some(raw_title) = stream_read_utf16(&stream, title_chars as usize) else {
                    break;
                };
                let title = resolve_indirect_string(&raw_title);
                let Some(item_count) = stream_read_u32(&stream) else {
                    break;
                };
                let mut items = Vec::new();
                for _ in 0..item_count.min(64) {
                    let Some(clsid) = stream_read_guid(&stream) else {
                        break;
                    };
                    if let Some(item) = load_custom_object(&stream, clsid) {
                        items.push(item);
                    }
                }
                if !items.is_empty() && !title.is_empty() {
                    categories.push(JumpListSection { title, items });
                }
                let footer = stream_read_u32(&stream).unwrap_or(0);
                if footer != CUSTOM_FOOTER_MAGIC {
                    break;
                }
            }
            // Known category directive (1 = Frequent, 2 = Recent, 0xFFFF_FFFF = Hidden/Custom)
            1 => {
                let Some(known_id) = stream_read_u32(&stream) else {
                    break;
                };
                known = match known_id {
                    1 => KnownDirective::Frequent,
                    2 => KnownDirective::Recent,
                    _ => KnownDirective::Hidden,
                };
                let footer = stream_read_u32(&stream).unwrap_or(0);
                if footer != CUSTOM_FOOTER_MAGIC {
                    break;
                }
            }
            // Tasks ("任务")
            2 => {
                let Some(item_count) = stream_read_u32(&stream) else {
                    break;
                };
                for _ in 0..item_count.min(32) {
                    let Some(clsid) = stream_read_guid(&stream) else {
                        break;
                    };
                    if let Some(item) = load_custom_object(&stream, clsid) {
                        tasks.push(item);
                    }
                }
                let footer = stream_read_u32(&stream).unwrap_or(0);
                if footer != CUSTOM_FOOTER_MAGIC {
                    break;
                }
            }
            _ => break,
        }
    }

    Some(ParsedCustom {
        categories,
        tasks,
        known,
    })
}

fn load_custom_object(stream: &IStream, clsid: GUID) -> Option<JumpListItem> {
    if clsid == CLSID_SHELL_LINK {
        load_shell_link_from_stream(stream, None, true)
    } else if clsid == CLSID_SHELL_ITEM {
        load_shell_item_from_stream(stream)
    } else {
        // Attempt generic `IPersistStream` load so the stream cursor still advances cleanly.
        unsafe {
            if let Ok(persist) = CoCreateInstance::<_, IPersistStream>(&clsid, None, CLSCTX_INPROC_SERVER) {
                let _ = persist.Load(stream);
            }
        }
        None
    }
}

fn load_shell_item_from_stream(stream: &IStream) -> Option<JumpListItem> {
    unsafe {
        let item: IShellItem =
            CoCreateInstance(&CLSID_SHELL_ITEM, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistStream = item.cast().ok()?;
        persist.Load(stream).ok()?;
        let title = item
            .GetDisplayName(SIGDN_NORMALDISPLAY)
            .ok()
            .map(|p| take_pwstr(p))
            .unwrap_or_default();
        let path = item
            .GetDisplayName(windows::Win32::UI::Shell::SIGDN_FILESYSPATH)
            .ok()
            .map(|p| take_pwstr(p))
            .unwrap_or_default();
        if title.is_empty() || path.is_empty() {
            return None;
        }
        let icon = icon_for_path(&path, None, 0);
        Some(JumpListItem {
            title,
            icon,
            target: JumpLaunchTarget::PathOrUri(path),
        })
    }
}

fn load_shell_link_from_stream(
    stream: &IStream,
    hint_path: Option<&str>,
    require_explicit_title: bool,
) -> Option<JumpListItem> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistStream = link.cast().ok()?;
        persist.Load(stream).ok()?;

        // Check `PKEY_AppUserModel_IsDestListSeparator` (task separator rows).
        if let Ok(store) = link.cast::<IPropertyStore>() {
            if let Ok(mut pv) = store.GetValue(&PKEY_IS_SEPARATOR) {
                let is_sep = pv.Anonymous.Anonymous.vt == VT_BOOL
                    && pv.Anonymous.Anonymous.Anonymous.boolVal.as_bool();
                let _ = PropVariantClear(&mut pv);
                if is_sep {
                    return None;
                }
            }
        }

        // 1. Read PKEY_Title (required by Windows Shell for CustomDestinations IShellLink entries).
        let prop_title = link
            .cast::<IPropertyStore>()
            .ok()
            .and_then(|store| {
                let mut pv = store.GetValue(&PKEY_TITLE).ok()?;
                let raw = PropVariantToStringAlloc(&pv).ok().map(|p| take_pwstr(p));
                let _ = PropVariantClear(&mut pv);
                raw
            })
            .map(|s| resolve_indirect_string(&s))
            .filter(|s| !s.trim().is_empty());

        if require_explicit_title && prop_title.is_none() {
            return None;
        }

        // 2. Read raw target path, arguments, working dir, icon location, and IDList.
        let mut path_buf = [0u16; MAX_PATH as usize];
        let _ = link.GetPath(&mut path_buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32);
        let raw_target_path = expand_env_vars(&utf16_z_to_string(&path_buf));

        let mut args_buf = [0u16; 1024];
        let _ = link.GetArguments(&mut args_buf);
        let args = utf16_z_to_string(&args_buf);

        let mut wd_buf = [0u16; MAX_PATH as usize];
        let _ = link.GetWorkingDirectory(&mut wd_buf);
        let working_dir = expand_env_vars(&utf16_z_to_string(&wd_buf));

        let mut icon_buf = [0u16; MAX_PATH as usize];
        let mut icon_index: i32 = 0;
        let _ = link.GetIconLocation(&mut icon_buf, &mut icon_index);
        let icon_path = expand_env_vars(&utf16_z_to_string(&icon_buf));

        let pidl_ptr = link.GetIDList().ok();
        let pidl_bytes = pidl_ptr.and_then(|p| clone_pidl_bytes(p));

        let hint = hint_path.unwrap_or("");
        let is_unc = is_network_path(&raw_target_path) || is_network_path(hint);
        let is_known_folder = hint.starts_with("knownfolder:");

        // 3. Localized display title & icon from PIDL for safe local/KnownFolder entries
        //    (gives "桌面", "下载", "文档", "图片", "音乐", "视频" + exact Win11 Fluent icons!).
        let mut pidl_title = None;
        let mut pidl_icon = None;
        if let Some(p) = pidl_ptr {
            if !is_unc && (is_known_folder || raw_target_path.is_empty() || Path::new(&raw_target_path).exists()) {
                if let Ok(item) = SHCreateItemFromIDList::<IShellItem>(p) {
                    if prop_title.is_none() {
                        pidl_title = item
                            .GetDisplayName(SIGDN_NORMALDISPLAY)
                            .ok()
                            .map(|pw| take_pwstr(pw))
                            .filter(|s| !s.is_empty());
                    }
                    if icon_path.is_empty() {
                        let key = if !hint.is_empty() {
                            format!("pidl:{}", hint.to_ascii_lowercase())
                        } else if !raw_target_path.is_empty() {
                            format!("pidl:{}", raw_target_path.to_ascii_lowercase())
                        } else {
                            String::new()
                        };
                        pidl_icon = extract_shell_item_icon(&item, &key);
                    }
                }
            }
            CoTaskMemFree(Some(p.cast()));
        }

        // 4. Final display title priority: PKEY_Title > PIDL localized display name > Description > filename.
        let title = prop_title
            .or(pidl_title)
            .or_else(|| {
                let mut desc_buf = [0u16; 260];
                let _ = link.GetDescription(&mut desc_buf);
                let d = resolve_indirect_string(&utf16_z_to_string(&desc_buf));
                (!d.is_empty()).then_some(d)
            })
            .or_else(|| {
                let src = if !raw_target_path.is_empty() {
                    raw_target_path.as_str()
                } else {
                    hint
                };
                let f = fallback_title_from_path(src);
                (!f.is_empty()).then_some(f)
            })?;

        // 5. Final icon priority: explicit icon_location > PIDL ShellItem icon > safe path/ext icon.
        let icon = if !icon_path.is_empty() {
            icon_for_path(
                if !raw_target_path.is_empty() {
                    &raw_target_path
                } else {
                    hint
                },
                Some(&icon_path),
                icon_index,
            )
            .or(pidl_icon)
        } else {
            pidl_icon.or_else(|| {
                let src = if !raw_target_path.is_empty() {
                    raw_target_path.as_str()
                } else {
                    hint
                };
                icon_for_path(src, None, 0)
            })
        };

        let target_path = if !raw_target_path.is_empty() {
            raw_target_path
        } else if !is_known_folder && !hint.is_empty() {
            hint.to_string()
        } else {
            String::new()
        };

        if target_path.is_empty() && pidl_bytes.is_none() {
            return None;
        }

        Some(JumpListItem {
            title,
            icon,
            target: JumpLaunchTarget::ShellLink {
                target_path,
                args,
                working_dir,
                pidl_bytes,
            },
        })
    }
}

fn extract_shell_item_icon(item: &IShellItem, cache_key: &str) -> Option<PreviewIcon> {
    if !cache_key.is_empty() {
        if let Ok(cache) = icon_cache().lock() {
            if let Some(hit) = cache.get(cache_key) {
                return hit.clone();
            }
        }
    }

    let extracted = unsafe {
        item.cast::<IShellItemImageFactory>().ok().and_then(|factory| {
            let hbmp = factory
                .GetImage(SIZE { cx: 32, cy: 32 }, SIIGBF_ICONONLY)
                .ok()?;
            let res = hbitmap_to_bgra(hbmp).map(|(w, h, bgra)| PreviewIcon {
                width: w,
                height: h,
                bgra: Arc::new(bgra),
            });
            let _ = DeleteObject(hbmp.into());
            res
        })
    };

    if !cache_key.is_empty() {
        if let Ok(mut cache) = icon_cache().lock() {
            if cache.len() >= MAX_CACHED_ICONS {
                cache.clear();
            }
            cache.insert(cache_key.to_string(), extracted.clone());
        }
    }
    extracted
}

fn icon_for_path(path: &str, explicit_icon: Option<&str>, icon_index: i32) -> Option<PreviewIcon> {
    let cache_key = if let Some(icon_p) = explicit_icon {
        format!("res:{}#{}", icon_p.to_ascii_lowercase(), icon_index)
    } else if is_network_path(path) || (!path.is_empty() && !Path::new(path).exists()) {
        // Group all offline/UNC paths by extension or folder sentinel so we never hit disk/SMB.
        let ext = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{}", e.to_ascii_lowercase()))
            .unwrap_or_else(|| "<dir>".to_string());
        format!("attr:{ext}")
    } else {
        format!("path:{}", path.to_ascii_lowercase())
    };

    if let Ok(cache) = icon_cache().lock() {
        if let Some(hit) = cache.get(&cache_key) {
            return hit.clone();
        }
    }

    let extracted = if let Some(icon_p) = explicit_icon {
        resolve_icon_resource_path(icon_p)
            .and_then(|resolved| extract_resource_icon(&resolved, icon_index))
    } else if !path.is_empty() {
        extract_shell_file_icon(path)
    } else {
        None
    };

    if let Ok(mut cache) = icon_cache().lock() {
        if cache.len() >= MAX_CACHED_ICONS {
            cache.clear();
        }
        cache.insert(cache_key, extracted.clone());
    }
    extracted
}

/// Resolves an explicit icon resource path for `ExtractIconExW`, expanding bare system
/// filenames (like `"explorer.exe"` or `"shell32.dll"`) via Win32 `SearchPathW`.
fn resolve_icon_resource_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty() || is_network_path(trimmed) {
        return None;
    }
    if trimmed.contains('\\') || trimmed.contains('/') {
        return Path::new(trimmed).is_file().then(|| trimmed.to_string());
    }
    let wide = encode_wide(trimmed);
    let mut buf = [0u16; MAX_PATH as usize];
    let len = unsafe { SearchPathW(None, PCWSTR(wide.as_ptr()), None, Some(&mut buf), None) };
    if len == 0 || (len as usize) >= buf.len() {
        return None;
    }
    let found = String::from_utf16_lossy(&buf[..len as usize]);
    Path::new(&found).is_file().then_some(found)
}

fn extract_resource_icon(file_path: &str, index: i32) -> Option<PreviewIcon> {
    let wide = encode_wide(file_path);
    unsafe {
        let mut small = HICON::default();
        let mut large = HICON::default();
        let count = ExtractIconExW(
            PCWSTR(wide.as_ptr()),
            index,
            Some(&mut large),
            Some(&mut small),
            1,
        );
        if count == 0 {
            return None;
        }
        // Prefer 32px icon for crisp bilinear downscale at 150%+ DPI; fall back to 16px small.
        let chosen = if !large.is_invalid() { large } else { small };
        let res = hicon_to_bgra(chosen).map(|(w, h, bgra)| PreviewIcon {
            width: w,
            height: h,
            bgra: Arc::new(bgra),
        });
        if !large.is_invalid() {
            let _ = DestroyIcon(large);
        }
        if !small.is_invalid() {
            let _ = DestroyIcon(small);
        }
        res
    }
}

fn extract_shell_file_icon(path: &str) -> Option<PreviewIcon> {
    let unc_or_missing = is_network_path(path) || !Path::new(path).exists();
    let (lookup_str, attrs, flags) = if unc_or_missing {
        let ext = Path::new(path).extension().and_then(|e| e.to_str());
        match ext {
            Some(e) if !e.is_empty() => (
                format!("dummy.{e}"),
                FILE_ATTRIBUTE_NORMAL,
                SHGFI_ICON | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
            ),
            _ => (
                "folder".to_string(),
                FILE_ATTRIBUTE_DIRECTORY,
                SHGFI_ICON | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
            ),
        }
    } else {
        (
            path.to_string(),
            FILE_ATTRIBUTE_NORMAL,
            SHGFI_ICON | SHGFI_SMALLICON,
        )
    };

    let wide = encode_wide(&lookup_str);
    unsafe {
        let mut shfi = SHFILEINFOW::default();
        let ok = SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            attrs,
            Some(&mut shfi),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            flags,
        );
        if ok == 0 || shfi.hIcon.is_invalid() {
            return None;
        }
        let res = hicon_to_bgra(shfi.hIcon).map(|(w, h, bgra)| PreviewIcon {
            width: w,
            height: h,
            bgra: Arc::new(bgra),
        });
        let _ = DestroyIcon(shfi.hIcon);
        res
    }
}

fn resolve_indirect_string(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.starts_with('@') {
        return trimmed.to_string();
    }
    let wide = encode_wide(trimmed);
    let mut out = [0u16; 512];
    unsafe {
        if SHLoadIndirectString(PCWSTR(wide.as_ptr()), &mut out, None).is_ok() {
            let resolved = utf16_z_to_string(&out);
            if !resolved.is_empty() {
                return resolved;
            }
        }
    }
    trimmed.to_string()
}

fn expand_env_vars(input: &str) -> String {
    if !input.contains('%') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let var = &after[..end];
            if !var.is_empty() {
                if let Ok(val) = std::env::var(var) {
                    out.push_str(&val);
                } else {
                    out.push('%');
                    out.push_str(var);
                    out.push('%');
                }
            }
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

fn is_network_path(path: &str) -> bool {
    path.starts_with(r"\\") && !path.starts_with(r"\\?\")
}

fn fallback_title_from_path(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.len() == 2 && trimmed.ends_with(':') {
        return format!("{trimmed}\\");
    }
    Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| trimmed.to_string())
}

fn clone_pidl_bytes(pidl: *const ITEMIDLIST) -> Option<Vec<u8>> {
    if pidl.is_null() {
        return None;
    }
    unsafe {
        let mut total = 0usize;
        let mut cur = pidl as *const u8;
        // Walk SHITEMID linked array terminated by `cb == 0` (cap at 64 KiB for safety).
        while total < 65_536 {
            let cb = u16::from_le_bytes([*cur, *cur.add(1)]) as usize;
            if cb == 0 {
                total += 2;
                break;
            }
            if cb < 2 {
                return None;
            }
            total += cb;
            cur = cur.add(cb);
        }
        if total <= 2 || total >= 65_536 {
            return None;
        }
        Some(std::slice::from_raw_parts(pidl as *const u8, total).to_vec())
    }
}

fn exec_pidl(pidl_bytes: &[u8]) {
    if pidl_bytes.len() < 4 {
        return;
    }
    unsafe {
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_IDLIST,
            lpVerb: w!("open"),
            lpIDList: pidl_bytes.as_ptr() as *mut core::ffi::c_void,
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        let _ = ShellExecuteExW(&mut sei);
    }
}

fn exec_path(target_path: &str, args: &str, working_dir: &str) {
    let file_w = encode_wide(target_path);
    let args_w = (!args.trim().is_empty()).then(|| encode_wide(args));
    let dir_w = (!working_dir.trim().is_empty()).then(|| encode_wide(working_dir));
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(file_w.as_ptr()),
            args_w
                .as_ref()
                .map(|w| PCWSTR(w.as_ptr()))
                .unwrap_or(PCWSTR::null()),
            dir_w
                .as_ref()
                .map(|w| PCWSTR(w.as_ptr()))
                .unwrap_or(PCWSTR::null()),
            SW_SHOWNORMAL,
        );
    }
}

fn create_mem_stream(bytes: &[u8]) -> Option<IStream> {
    unsafe {
        let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true).ok()?;
        let mut written = 0u32;
        stream
            .Write(bytes.as_ptr().cast(), bytes.len() as u32, Some(&mut written))
            .ok()
            .ok()?;
        stream
            .Seek(0, windows::Win32::System::Com::STREAM_SEEK_SET, None)
            .ok()?;
        Some(stream)
    }
}

fn read_entire_stream(stream: &IStream) -> Option<Vec<u8>> {
    unsafe {
        let mut stat = STATSTG::default();
        stream.Stat(&mut stat, STATFLAG_NONAME).ok()?;
        let len = (stat.cbSize as usize).min(2 * 1024 * 1024);
        let mut buf = vec![0u8; len];
        let mut read = 0u32;
        let _ = stream.Read(buf.as_mut_ptr().cast(), len as u32, Some(&mut read));
        buf.truncate(read as usize);
        Some(buf)
    }
}

fn stream_read_exact(stream: &IStream, dst: &mut [u8]) -> bool {
    let mut read = 0u32;
    let hr = unsafe { stream.Read(dst.as_mut_ptr().cast(), dst.len() as u32, Some(&mut read)) };
    hr.is_ok() && read as usize == dst.len()
}

fn stream_read_u16(stream: &IStream) -> Option<u16> {
    let mut buf = [0u8; 2];
    stream_read_exact(stream, &mut buf).then(|| u16::from_le_bytes(buf))
}

fn stream_read_u32(stream: &IStream) -> Option<u32> {
    let mut buf = [0u8; 4];
    stream_read_exact(stream, &mut buf).then(|| u32::from_le_bytes(buf))
}

fn stream_read_guid(stream: &IStream) -> Option<GUID> {
    let mut buf = [0u8; 16];
    if !stream_read_exact(stream, &mut buf) {
        return None;
    }
    Some(GUID::from_values(
        u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
        u16::from_le_bytes([buf[4], buf[5]]),
        u16::from_le_bytes([buf[6], buf[7]]),
        [
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ],
    ))
}

fn stream_read_utf16(stream: &IStream, chars: usize) -> Option<String> {
    if chars > 4096 {
        return None;
    }
    let mut bytes = vec![0u8; chars * 2];
    if !stream_read_exact(stream, &mut bytes) {
        return None;
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    Some(String::from_utf16_lossy(&units))
}

fn encode_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn utf16_z_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

unsafe fn take_pwstr(ptr: PWSTR) -> String {
    if ptr.0.is_null() {
        return String::new();
    }
    let s = unsafe { ptr.to_string().unwrap_or_default() };
    unsafe {
        CoTaskMemFree(Some(ptr.0.cast()));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_and_env_helpers_behave_safely() {
        assert!(is_network_path(r"\\192.168.8.245\share\file.txt"));
        assert!(!is_network_path(r"\\?\C:\Users\admin\file.txt"));
        assert!(!is_network_path(r"C:\Users\admin\file.txt"));
        assert_eq!(fallback_title_from_path(r"F:\projects\shan-gui\"), "shan-gui");
        assert_eq!(fallback_title_from_path(r"D:\"), r"D:\");
    }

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
        let _com = ComStaGuard::enter();
        let mut parsed_any = 0usize;
        for entry in entries.flatten().take(12) {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("customDestinations-ms") {
                continue;
            }
            if let Some(custom) = read_custom_destinations(&path) {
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
    fn bare_system_icon_name_resolves_via_search_path() {
        let resolved = resolve_icon_resource_path("explorer.exe");
        assert!(
            resolved
                .as_deref()
                .is_some_and(|p| p.to_ascii_lowercase().ends_with(r"\explorer.exe")),
            "expected SearchPathW to resolve explorer.exe, got {resolved:?}"
        );
        let icon = icon_for_path("", Some("explorer.exe"), 0);
        assert!(icon.is_some(), "bare explorer.exe icon 0 should extract cleanly");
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

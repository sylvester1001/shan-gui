//! Background Start Menu `.lnk -> AUMID` index for Win32/Electron apps whose running
//! HWNDs do not expose a window-level `AppUserModelID`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::{
    Win32::{
        Foundation::MAX_PATH,
        Storage::EnhancedStorage::PKEY_AppUserModel_ID,
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile, STGM_READ},
        UI::Shell::{IShellLinkW, PropertiesSystem::IPropertyStore, SLGP_RAWPATH, ShellLink},
    },
    core::{Interface, PCWSTR},
};

use super::parse::expand_env_vars;
use crate::win32::{
    com::{ComGuard, read_prop_string},
    wstr::{encode_wide, utf16_z_to_string},
};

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
pub(super) fn start_menu_aumid_for_exe(exe_path: &str) -> Option<String> {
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
    let _com = ComGuard::sta();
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
        let aumid = read_prop_string(&store, &PKEY_AppUserModel_ID)?;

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

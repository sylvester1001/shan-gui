//! Standard Windows application data paths and atomic file writes.
//!
//! Layout:
//! - Config directory (`%APPDATA%\ShanGui`, overrideable via `SHAN_GUI_CONFIG_DIR`):
//!   - `config.toml` — user preferences and pinned apps
//!   - `glass_params.toml` — optional advanced glass tuning override (not auto-generated)
//! - Local data directory (`%LOCALAPPDATA%\ShanGui`, overrideable via `SHAN_GUI_LOCAL_DATA_DIR`):
//!   - reserved for machine-local runtime state, caches, and logs

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const APP_DIR_NAME: &str = "ShanGui";
const CONFIG_DIR_ENV: &str = "SHAN_GUI_CONFIG_DIR";
const LOCAL_DATA_DIR_ENV: &str = "SHAN_GUI_LOCAL_DATA_DIR";
const CONFIG_FILE_NAME: &str = "config.toml";
const GLASS_PARAMS_FILE_NAME: &str = "glass_params.toml";
const TAKEOVER_STATE_FILE_NAME: &str = "takeover_state.toml";
const LOG_DIR_NAME: &str = "logs";
const LOG_FILE_NAME: &str = "shan-gui.log";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn non_empty_path(raw: Option<OsString>) -> Option<PathBuf> {
    let value = raw?;
    if value.to_string_lossy().trim().is_empty() {
        return None;
    }
    Some(PathBuf::from(value))
}

fn resolve_app_dir(
    override_env: Option<OsString>,
    known_folder: Option<PathBuf>,
    fallback_env: Option<OsString>,
) -> PathBuf {
    if let Some(dir) = non_empty_path(override_env) {
        return dir;
    }
    if let Some(base) = known_folder {
        return base.join(APP_DIR_NAME);
    }
    if let Some(base) = non_empty_path(fallback_env) {
        return base.join(APP_DIR_NAME);
    }
    PathBuf::from(".")
}

/// Directory storing user configuration (`%APPDATA%\ShanGui`).
pub fn config_dir() -> PathBuf {
    #[cfg(windows)]
    let known = crate::win32::known_folders::roaming_app_data_dir();
    #[cfg(not(windows))]
    let known = None;

    resolve_app_dir(
        std::env::var_os(CONFIG_DIR_ENV),
        known,
        std::env::var_os("APPDATA"),
    )
}

/// Directory storing machine-local runtime data (`%LOCALAPPDATA%\ShanGui`).
pub fn local_data_dir() -> PathBuf {
    #[cfg(windows)]
    let known = crate::win32::known_folders::local_app_data_dir();
    #[cfg(not(windows))]
    let known = None;

    resolve_app_dir(
        std::env::var_os(LOCAL_DATA_DIR_ENV),
        known,
        std::env::var_os("LOCALAPPDATA"),
    )
}

/// Path to the primary user configuration file (`%APPDATA%\ShanGui\config.toml`).
pub fn config_file_path() -> PathBuf {
    config_dir().join(CONFIG_FILE_NAME)
}

/// Path to the optional advanced glass parameter override (`%APPDATA%\ShanGui\glass_params.toml`).
pub fn glass_params_path() -> PathBuf {
    config_dir().join(GLASS_PARAMS_FILE_NAME)
}

/// Path to the persisted native-taskbar takeover record (`%LOCALAPPDATA%\ShanGui\takeover_state.toml`).
pub fn takeover_state_path() -> PathBuf {
    local_data_dir().join(TAKEOVER_STATE_FILE_NAME)
}

/// Directory storing rotating runtime log files (`%LOCALAPPDATA%\ShanGui\logs`).
pub fn log_dir_path() -> PathBuf {
    local_data_dir().join(LOG_DIR_NAME)
}

/// Path to the active runtime log file (`%LOCALAPPDATA%\ShanGui\logs\shan-gui.log`).
pub fn log_file_path() -> PathBuf {
    log_dir_path().join(LOG_FILE_NAME)
}

#[cfg(windows)]
fn is_transient_replace_conflict(err: &io::Error) -> bool {
    // ERROR_ACCESS_DENIED (5) or ERROR_SHARING_VIOLATION (32) when a reader holds the file briefly.
    matches!(err.raw_os_error(), Some(5 | 32))
}

#[cfg(not(windows))]
fn is_transient_replace_conflict(_err: &io::Error) -> bool {
    false
}

/// Writes `content` to `path` atomically by writing and syncing a sibling temporary file
/// before renaming it into place. Creates parent directories if needed.
pub fn atomic_write(path: &Path, content: &[u8]) -> io::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            fs::create_dir_all(p)?;
            p
        }
        _ => Path::new("."),
    };

    let stem = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let pid = std::process::id();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{stem}.tmp.{pid}.{seq}"));

    let write_res = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(content)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    const MAX_RENAME_ATTEMPTS: usize = 32;
    let mut last_err = None;
    for attempt in 0..MAX_RENAME_ATTEMPTS {
        match fs::rename(&tmp_path, path) {
            Ok(()) => return Ok(()),
            Err(err) if attempt + 1 < MAX_RENAME_ATTEMPTS && is_transient_replace_conflict(&err) => {
                last_err = Some(err);
                std::thread::yield_now();
            }
            Err(err) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(err);
            }
        }
    }

    let _ = fs::remove_file(&tmp_path);
    Err(last_err.unwrap_or_else(|| io::Error::other("atomic rename failed")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_app_dir_honors_priority_and_ignores_blank_overrides() {
        let custom = resolve_app_dir(
            Some(OsString::from(r"D:\Custom\ShanGui")),
            Some(PathBuf::from(r"C:\Users\Alice\AppData\Roaming")),
            Some(OsString::from(r"C:\Fallback")),
        );
        assert_eq!(custom, PathBuf::from(r"D:\Custom\ShanGui"));

        let blank_override = resolve_app_dir(
            Some(OsString::from("   ")),
            Some(PathBuf::from(r"C:\Users\Alice\AppData\Roaming")),
            Some(OsString::from(r"C:\Fallback")),
        );
        assert_eq!(
            blank_override,
            PathBuf::from(r"C:\Users\Alice\AppData\Roaming").join(APP_DIR_NAME)
        );

        let fallback = resolve_app_dir(None, None, Some(OsString::from(r"C:\Fallback")));
        assert_eq!(fallback, PathBuf::from(r"C:\Fallback").join(APP_DIR_NAME));

        let cwd = resolve_app_dir(None, None, None);
        assert_eq!(cwd, PathBuf::from("."));
    }

    #[test]
    fn atomic_write_creates_dirs_replaces_existing_and_leaves_no_temp_files() {
        let base = std::env::temp_dir().join(format!(
            "shan_gui_paths_test_{}_{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let target = base.join("nested").join("config.toml");

        atomic_write(&target, b"first = 1\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "first = 1\n");

        atomic_write(&target, b"second = 2\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "second = 2\n");

        let entries: Vec<_> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.toml".to_string()]);

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn windows_known_folder_paths_resolve_to_absolute_shangui_dirs() {
        let roaming = crate::win32::known_folders::roaming_app_data_dir()
            .expect("FOLDERID_RoamingAppData should resolve on Windows");
        assert!(roaming.is_absolute());
        assert_eq!(
            resolve_app_dir(None, Some(roaming.clone()), None),
            roaming.join(APP_DIR_NAME)
        );

        let local = crate::win32::known_folders::local_app_data_dir()
            .expect("FOLDERID_LocalAppData should resolve on Windows");
        assert!(local.is_absolute());
        assert_eq!(
            resolve_app_dir(None, Some(local.clone()), None),
            local.join(APP_DIR_NAME)
        );
    }

    #[test]
    fn log_paths_nest_under_local_data_dir() {
        let local = local_data_dir();
        assert_eq!(log_dir_path(), local.join(LOG_DIR_NAME));
        assert_eq!(log_file_path(), local.join(LOG_DIR_NAME).join(LOG_FILE_NAME));
    }
}

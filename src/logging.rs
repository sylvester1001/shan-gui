//! Runtime logging and global panic recovery for ShanGui (山鬼).
//!
//! - In debug builds, or whenever `RUST_LOG` is explicitly set, delegates to `env_logger`
//!   so developers keep full console logging ergonomics.
//! - In release builds when `RUST_LOG` is unset, installs a lightweight rotating file logger
//!   writing `info` (for ShanGui lifecycle events) and `warn`/`error` to
//!   `%LOCALAPPDATA%\ShanGui\logs\shan-gui.log`, rotating to `shan-gui.prev.log` at 1 MiB.
//! - Installs a global panic hook that logs the panic details, flushes the logger,
//!   and restores the native Windows taskbar + removes the tray icon behind an atomic
//!   re-entrancy guard before chaining to the default hook.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use log::{Level, LevelFilter, Log, Metadata, Record};

use crate::config::BarConfig;
use crate::layout::{MonitorSpec, ResolvedGeometry};

/// Maximum size in bytes of the active log file before rotating to `.prev.log` (1 MiB).
pub const DEFAULT_MAX_LOG_BYTES: u64 = 1024 * 1024;

static PANIC_RESTORE_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

fn has_explicit_rust_log() -> bool {
    std::env::var_os("RUST_LOG")
        .map(|v| !v.to_string_lossy().trim().is_empty())
        .unwrap_or(false)
}

/// Initializes process logging.
///
/// Uses `env_logger` in debug builds or when `RUST_LOG` is explicitly set; otherwise
/// initializes the bounded rotating file logger under `%LOCALAPPDATA%\ShanGui\logs\shan-gui.log`.
pub fn init() {
    if cfg!(debug_assertions) || has_explicit_rust_log() {
        env_logger::init();
        return;
    }

    init_file_logger(crate::paths::log_file_path(), DEFAULT_MAX_LOG_BYTES);
}

fn init_file_logger(path: PathBuf, max_bytes: u64) {
    let logger = RotatingFileLogger::new(path, max_bytes);
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(LevelFilter::Info);
    }
}

/// Installs the global panic hook for taskbar mode.
///
/// Logs panic payload, location, and thread name, flushes the logger, safely restores
/// the native Windows taskbar and shuts down the tray icon with re-entrancy protection,
/// then chains to the previous (default) panic hook.
pub fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread_name = std::thread::current()
            .name()
            .unwrap_or("<unnamed>")
            .to_string();
        let payload = panic_payload_message(info);
        let location = info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
            .unwrap_or_else(|| "<unknown location>".to_string());

        log::error!("PANIC on thread '{thread_name}' at {location}: {payload}");
        log::logger().flush();

        if !PANIC_RESTORE_IN_PROGRESS.swap(true, Ordering::AcqRel) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::taskbar::shell::shell_bar::restore_native_taskbar();
            }));
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::taskbar::shell::tray_icon::shutdown_tray_icon();
            }));
            PANIC_RESTORE_IN_PROGRESS.store(false, Ordering::Release);
            log::logger().flush();
        }

        default_hook(info);
    }));
}

fn panic_payload_message(info: &std::panic::PanicHookInfo<'_>) -> String {
    if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

/// Derives the rotated backup log path (`shan-gui.log` -> `shan-gui.prev.log`).
pub fn prev_log_path(path: &Path) -> PathBuf {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "shan-gui".to_string());
    let file_name = match path.extension().and_then(|e| e.to_str()) {
        Some(ext) if !ext.is_empty() => format!("{stem}.prev.{ext}"),
        _ => format!("{stem}.prev.log"),
    };
    path.with_file_name(file_name)
}

fn is_own_crate_target(target: &str) -> bool {
    target == "ShanGui"
        || target.starts_with("ShanGui::")
        || target == "shan_gui"
        || target.starts_with("shan_gui::")
}

struct FileState {
    file: Option<File>,
    current_bytes: u64,
}

/// Bounded two-file rotating logger (`active` + `.prev`) that silently degrades on I/O errors.
pub struct RotatingFileLogger {
    path: PathBuf,
    prev_path: PathBuf,
    max_bytes: u64,
    state: Mutex<FileState>,
}

impl RotatingFileLogger {
    pub fn new(path: PathBuf, max_bytes: u64) -> Self {
        let prev_path = prev_log_path(&path);
        Self {
            path,
            prev_path,
            max_bytes: max_bytes.max(1),
            state: Mutex::new(FileState {
                file: None,
                current_bytes: 0,
            }),
        }
    }

    fn ensure_open(&self, state: &mut FileState) -> bool {
        if state.file.is_some() {
            return true;
        }
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
            && fs::create_dir_all(parent).is_err()
        {
            return false;
        }
        let Ok(file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        else {
            return false;
        };
        state.current_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        state.file = Some(file);
        true
    }

    fn rotate(&self, state: &mut FileState) {
        if let Some(mut file) = state.file.take() {
            let _ = file.flush();
        }

        // Remove any stale backup before renaming; ignore errors so logging never panics.
        let _ = fs::remove_file(&self.prev_path);
        if fs::rename(&self.path, &self.prev_path).is_ok() {
            if let Ok(file) = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&self.path)
            {
                state.current_bytes = 0;
                state.file = Some(file);
            }
        } else if let Ok(file) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)
        {
            // Fallback if rename is blocked (e.g. another reader holds the file): truncate in place
            // so log disk usage stays strictly bounded.
            state.current_bytes = 0;
            state.file = Some(file);
        }
    }

    fn write_formatted_line(&self, line: &str, force_flush: bool) {
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        let state = &mut *guard;
        if !self.ensure_open(state) {
            return;
        }

        let bytes = line.as_bytes();
        let incoming = bytes.len() as u64;
        if state.current_bytes > 0 && state.current_bytes.saturating_add(incoming) > self.max_bytes
        {
            self.rotate(state);
        }

        if let Some(file) = state.file.as_mut() {
            if file.write_all(bytes).is_ok() {
                if force_flush {
                    let _ = file.flush();
                }
                state.current_bytes = state.current_bytes.saturating_add(incoming);
            } else {
                // Drop handle on I/O failure so a subsequent log can attempt a clean reopen.
                state.file = None;
            }
        }
    }
}

impl Log for RotatingFileLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        match metadata.level() {
            Level::Error | Level::Warn => true,
            Level::Info => is_own_crate_target(metadata.target()),
            Level::Debug | Level::Trace => false,
        }
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format_log_record(record);
        let force_flush = matches!(record.level(), Level::Error | Level::Warn);
        self.write_formatted_line(&line, force_flush);
    }

    fn flush(&self) {
        if let Ok(mut state) = self.state.lock()
            && let Some(file) = state.file.as_mut()
        {
            let _ = file.flush();
        }
    }
}

/// Logs concise, privacy-safe OS, display topology, bar geometry, and config details once at
/// startup so user-submitted log files carry enough context to diagnose environment-specific bugs.
pub fn log_startup_environment(config: &BarConfig, is_first_run: bool, geom: &ResolvedGeometry) {
    let os = current_os_label();
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let elevated = crate::taskbar::tasks::self_is_elevated();
    log::info!(
        "[env] os=\"{os}\" arch={} elevated={elevated} first_run={is_first_run} profile={profile}",
        std::env::consts::ARCH,
    );

    let monitors = crate::layout::enumerate_monitors();
    log::info!(
        "[env] {} | bar=({},{})-({},{}) ui=({},{})-({},{}) scale={:.0}%",
        format_monitors_summary(&monitors),
        geom.bar_phys.left,
        geom.bar_phys.top,
        geom.bar_phys.right,
        geom.bar_phys.bottom,
        geom.ui_phys.left,
        geom.ui_phys.top,
        geom.ui_phys.right,
        geom.ui_phys.bottom,
        geom.scale_factor * 100.0,
    );

    log::info!("[env] {}", format_config_summary(config));
}

fn format_windows_os_label(
    build: Option<u32>,
    ubr: Option<u32>,
    display_version: Option<&str>,
    edition_id: Option<&str>,
) -> String {
    let base = match build {
        Some(b) if b >= 22000 => "Windows 11",
        Some(_) => "Windows 10",
        None => "Windows",
    };
    let mut out = String::from(base);
    if let Some(dv) = display_version.map(str::trim).filter(|s| !s.is_empty()) {
        out.push(' ');
        out.push_str(dv);
    }

    let mut details = Vec::new();
    if let Some(b) = build {
        match ubr {
            Some(u) => details.push(format!("build {b}.{u}")),
            None => details.push(format!("build {b}")),
        }
    }
    if let Some(ed) = edition_id.map(str::trim).filter(|s| !s.is_empty()) {
        details.push(ed.to_string());
    }
    if !details.is_empty() {
        out.push_str(" (");
        out.push_str(&details.join(", "));
        out.push(')');
    }
    out
}

fn format_monitors_summary(monitors: &[MonitorSpec]) -> String {
    if monitors.is_empty() {
        return "monitors=0".to_string();
    }
    let parts: Vec<String> = monitors
        .iter()
        .enumerate()
        .map(|(idx, m)| {
            let role = if m.is_primary { " primary" } else { "" };
            let scale_pct = (m.scale_factor * 100.0).round() as u32;
            format!(
                "[{idx}] {}x{} @{scale_pct}%{role} pos=({},{}) wa=({},{})-({},{})",
                m.bounds_phys.width(),
                m.bounds_phys.height(),
                m.bounds_phys.left,
                m.bounds_phys.top,
                m.work_area_phys.left,
                m.work_area_phys.top,
                m.work_area_phys.right,
                m.work_area_phys.bottom,
            )
        })
        .collect();
    format!("monitors={}: {}", monitors.len(), parts.join("; "))
}

fn format_config_summary(config: &BarConfig) -> String {
    format!(
        "cfg replace={} mode={:?} align={:?} combine={:?} theme={:?} magnify={}/{:?} click_fx={:?} pins={} tray_pins={}",
        config.replace_taskbar,
        config.bar_mode,
        config.alignment,
        config.combine_mode,
        config.theme,
        config.dock_magnify,
        config.dock_magnify_size,
        config.click_effect,
        config.pinned_apps.len(),
        config.pinned_tray_icons.len(),
    )
}

#[cfg(windows)]
fn current_os_label() -> String {
    let build = read_hklm_current_version_sz("CurrentBuildNumber")
        .and_then(|s| s.trim().parse::<u32>().ok());
    let ubr = read_hklm_current_version_dword("UBR");
    let display_version = read_hklm_current_version_sz("DisplayVersion");
    let edition_id = read_hklm_current_version_sz("EditionID");
    format_windows_os_label(
        build,
        ubr,
        display_version.as_deref(),
        edition_id.as_deref(),
    )
}

#[cfg(not(windows))]
fn current_os_label() -> String {
    std::env::consts::OS.to_string()
}

#[cfg(windows)]
fn read_hklm_current_version_sz(value_name: &str) -> Option<String> {
    use windows::{
        Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW},
        core::{PCWSTR, w},
    };

    let mut name_utf16: Vec<u16> = value_name.encode_utf16().collect();
    name_utf16.push(0);
    let mut buf = [0u16; 128];
    let mut byte_len = std::mem::size_of_val(&buf) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
            PCWSTR(name_utf16.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            Some(&mut byte_len),
        )
    };
    if status.is_err() {
        return None;
    }
    let u16_len = (byte_len as usize) / 2;
    let slice = &buf[..u16_len.min(buf.len())];
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    let s = String::from_utf16_lossy(&slice[..end]);
    (!s.trim().is_empty()).then_some(s)
}

#[cfg(windows)]
fn read_hklm_current_version_dword(value_name: &str) -> Option<u32> {
    use windows::{
        Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW},
        core::{PCWSTR, w},
    };

    let mut name_utf16: Vec<u16> = value_name.encode_utf16().collect();
    name_utf16.push(0);
    let mut val = 0u32;
    let mut byte_len = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
            PCWSTR(name_utf16.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut val as *mut u32 as *mut core::ffi::c_void),
            Some(&mut byte_len),
        )
    };
    status.is_ok().then_some(val)
}

/// Formats a single log record with local timestamp, padded level, target, and newline.
pub fn format_log_record(record: &Record<'_>) -> String {
    let ts = format_timestamp();
    let level = match record.level() {
        Level::Error => "ERROR",
        Level::Warn => "WARN ",
        Level::Info => "INFO ",
        Level::Debug => "DEBUG",
        Level::Trace => "TRACE",
    };
    format!("{ts} [{level}] [{}] {}\n", record.target(), record.args())
}

#[cfg(windows)]
fn format_timestamp() -> String {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
    )
}

#[cfg(not(windows))]
fn format_timestamp() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};

    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs();
    let millis = dur.subsec_millis();
    let days = (total_secs / 86_400) as i64;
    let sod = total_secs % 86_400;
    let hour = sod / 3600;
    let min = (sod % 3600) / 60;
    let sec = sod % 60;

    // Howard Hinnant civil-from-days algorithm (UTC).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    format!("{y:04}-{m:02}-{d:02} {hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_log_dir(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "shan_gui_logging_test_{tag}_{}_{}",
            std::process::id(),
            seq
        ))
    }

    #[test]
    fn prev_log_path_inserts_prev_before_extension() {
        assert_eq!(
            prev_log_path(Path::new(r"C:\Logs\shan-gui.log")),
            PathBuf::from(r"C:\Logs\shan-gui.prev.log")
        );
        assert_eq!(
            prev_log_path(Path::new(r"C:\Logs\custom")),
            PathBuf::from(r"C:\Logs\custom.prev.log")
        );
    }

    #[test]
    fn level_filtering_allows_warn_error_and_own_crate_info_only() {
        let logger = RotatingFileLogger::new(PathBuf::from("unused.log"), 1024);

        let err_ext = Metadata::builder()
            .level(Level::Error)
            .target("gpui::platform")
            .build();
        let warn_ext = Metadata::builder()
            .level(Level::Warn)
            .target("wgpu::backend")
            .build();
        let info_ext = Metadata::builder()
            .level(Level::Info)
            .target("gpui::window")
            .build();
        let info_own = Metadata::builder()
            .level(Level::Info)
            .target("ShanGui::logging")
            .build();
        let debug_own = Metadata::builder()
            .level(Level::Debug)
            .target("ShanGui::logging")
            .build();
        let trace_own = Metadata::builder()
            .level(Level::Trace)
            .target("ShanGui::logging")
            .build();

        assert!(logger.enabled(&err_ext));
        assert!(logger.enabled(&warn_ext));
        assert!(!logger.enabled(&info_ext));
        assert!(logger.enabled(&info_own));
        assert!(!logger.enabled(&debug_own));
        assert!(!logger.enabled(&trace_own));
    }

    #[test]
    fn format_log_record_includes_timestamp_level_target_and_message() {
        let record = Record::builder()
            .args(format_args!("hello {}", 42))
            .level(Level::Warn)
            .target("ShanGui::lifecycle")
            .build();
        let formatted = format_log_record(&record);

        assert!(formatted.ends_with('\n'));
        assert!(formatted.contains("[WARN ]"));
        assert!(formatted.contains("[ShanGui::lifecycle]"));
        assert!(formatted.contains("hello 42"));
        // Leading YYYY-MM-DD HH:MM:SS.mmm timestamp sanity check
        assert_eq!(formatted.as_bytes()[4], b'-');
        assert_eq!(formatted.as_bytes()[7], b'-');
        assert_eq!(formatted.as_bytes()[10], b' ');
        assert_eq!(formatted.as_bytes()[13], b':');
        assert_eq!(formatted.as_bytes()[16], b':');
        assert_eq!(formatted.as_bytes()[19], b'.');
    }

    #[test]
    fn rotating_file_logger_rotates_to_prev_log_when_exceeding_max_bytes() {
        let dir = temp_log_dir("rotate");
        let log_path = dir.join("shan-gui.log");
        let prev_path = prev_log_path(&log_path);

        // Each formatted line with a 40-char payload is ~102 bytes; 230 bytes holds 2 lines
        // and triggers rotation on the 3rd.
        let logger = RotatingFileLogger::new(log_path.clone(), 230);
        let log_msg = |level: Level, msg: &str| {
            logger.log(
                &Record::builder()
                    .args(format_args!("{msg}"))
                    .level(level)
                    .target("ShanGui::test")
                    .build(),
            );
        };

        let m1 = format!("first-entry-{}", "A".repeat(40));
        let m2 = format!("second-entry-{}", "B".repeat(40));
        let m3 = format!("third-entry-{}", "C".repeat(40));

        log_msg(Level::Info, &m1);
        log_msg(Level::Warn, &m2);
        assert!(
            !prev_path.exists(),
            "should not rotate while total bytes fit within max_bytes"
        );

        log_msg(Level::Error, &m3);
        logger.flush();

        assert!(prev_path.exists(), "expected shan-gui.prev.log after rotation");
        let prev_text = fs::read_to_string(&prev_path).unwrap();
        let active_text = fs::read_to_string(&log_path).unwrap();

        assert!(prev_text.contains("first-entry-"));
        assert!(prev_text.contains("second-entry-"));
        assert!(!prev_text.contains("third-entry-"));
        assert!(active_text.contains("third-entry-"));
        assert!(!active_text.contains("first-entry-"));

        // Trigger a second rotation and confirm .prev.log is replaced rather than growing unbounded.
        let m4 = format!("fourth-entry-{}", "D".repeat(160));
        log_msg(Level::Error, &m4);
        logger.flush();

        let prev_text_2 = fs::read_to_string(&prev_path).unwrap();
        let active_text_2 = fs::read_to_string(&log_path).unwrap();
        assert!(prev_text_2.contains("third-entry-"));
        assert!(!prev_text_2.contains("first-entry-"));
        assert!(active_text_2.contains("fourth-entry-"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotating_file_logger_silently_degrades_when_path_is_unopenable() {
        let dir = temp_log_dir("unopenable");
        fs::create_dir_all(&dir).unwrap();
        // Passing an existing directory as the log file path guarantees OpenOptions::open fails.
        let logger = RotatingFileLogger::new(dir.clone(), 1024);
        let rec = Record::builder()
            .args(format_args!("should not panic"))
            .level(Level::Error)
            .target("ShanGui::test")
            .build();
        logger.log(&rec);
        logger.flush();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_windows_os_label_distinguishes_win11_by_build_number() {
        assert_eq!(
            format_windows_os_label(Some(26200), Some(8875), Some("25H2"), Some("Professional")),
            "Windows 11 25H2 (build 26200.8875, Professional)"
        );
        assert_eq!(
            format_windows_os_label(Some(22000), None, Some("21H2"), None),
            "Windows 11 21H2 (build 22000)"
        );
        assert_eq!(
            format_windows_os_label(Some(19045), Some(5011), Some("22H2"), Some("Core")),
            "Windows 10 22H2 (build 19045.5011, Core)"
        );
        assert_eq!(format_windows_os_label(None, None, None, None), "Windows");
    }

    #[test]
    fn format_monitors_summary_includes_resolution_scale_role_and_workarea() {
        use crate::layout::PhysRect;
        let monitors = vec![
            MonitorSpec {
                hmon_raw: 1,
                bounds_phys: PhysRect {
                    left: 0,
                    top: 0,
                    right: 3840,
                    bottom: 2160,
                },
                work_area_phys: PhysRect {
                    left: 0,
                    top: 0,
                    right: 3840,
                    bottom: 2088,
                },
                scale_factor: 1.5,
                is_primary: true,
            },
            MonitorSpec {
                hmon_raw: 2,
                bounds_phys: PhysRect {
                    left: 3840,
                    top: 0,
                    right: 5760,
                    bottom: 1080,
                },
                work_area_phys: PhysRect {
                    left: 3840,
                    top: 0,
                    right: 5760,
                    bottom: 1032,
                },
                scale_factor: 1.0,
                is_primary: false,
            },
        ];
        assert_eq!(
            format_monitors_summary(&monitors),
            "monitors=2: [0] 3840x2160 @150% primary pos=(0,0) wa=(0,0)-(3840,2088); [1] 1920x1080 @100% pos=(3840,0) wa=(3840,0)-(5760,1032)"
        );
    }
}

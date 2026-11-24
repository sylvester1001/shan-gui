//! Opt-in file-backed diagnostics and stall watchdog for menu/bar troubleshooting.
//!
//! Disabled by default (zero background threads, zero file I/O, zero formatting
//! overhead). Set `TEST_BAR_MENU_DIAG=1` to write lifecycle traces and >1.5s
//! thread-stall reports to `%TEMP%\test-bar-menu.log` (rotating the prior run
//! to `%TEMP%\test-bar-menu.prev.log`).

use std::fmt::Display;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const MAX_LOG_BYTES: u64 = 512 * 1024;
const STALL_THRESHOLD_MS: u64 = 1500;
const STALL_LOG_COOLDOWN_MS: u64 = 2000;

static ENABLED: OnceLock<bool> = OnceLock::new();
static LOGGER: OnceLock<Mutex<DiagLogger>> = OnceLock::new();
static EPOCH: OnceLock<Instant> = OnceLock::new();
static WATCHDOG_STARTED: AtomicBool = AtomicBool::new(false);

struct DiagLogger {
    started: Instant,
    path: PathBuf,
    file: Option<File>,
    written: u64,
}

struct Heartbeat {
    last_ms: AtomicU64,
    phase: AtomicUsize,
}

impl Heartbeat {
    const fn new() -> Self {
        Self {
            last_ms: AtomicU64::new(0),
            phase: AtomicUsize::new(0),
        }
    }

    fn touch(&self, phase: usize) {
        self.phase.store(phase, Ordering::Relaxed);
        self.last_ms.store(now_ms(), Ordering::Release);
    }
}

static UI_HB: Heartbeat = Heartbeat::new();
static GLASS_HB: Heartbeat = Heartbeat::new();

pub(crate) const UI_PHASE_IDLE: usize = 1;
pub(crate) const UI_PHASE_POLL: usize = 2;
pub(crate) const UI_PHASE_INPUT: usize = 3;

pub(crate) const GLASS_PHASE_LOOP: usize = 1;
pub(crate) const GLASS_PHASE_PLATE: usize = 2;
pub(crate) const GLASS_PHASE_CAPTURE: usize = 3;
pub(crate) const GLASS_PHASE_BACKDROP: usize = 4;

fn ui_phase_name(phase: usize) -> &'static str {
    match phase {
        UI_PHASE_IDLE => "idle",
        UI_PHASE_POLL => "poll",
        UI_PHASE_INPUT => "input",
        _ => "unknown",
    }
}

fn glass_phase_name(phase: usize) -> &'static str {
    match phase {
        GLASS_PHASE_LOOP => "loop",
        GLASS_PHASE_PLATE => "plate",
        GLASS_PHASE_CAPTURE => "capture",
        GLASS_PHASE_BACKDROP => "backdrop",
        _ => "unknown",
    }
}

pub(crate) fn is_enabled() -> bool {
    *ENABLED.get_or_init(|| {
        std::env::var("TEST_BAR_MENU_DIAG")
            .map(|v| {
                let v = v.trim();
                v == "1" || v.eq_ignore_ascii_case("true")
            })
            .unwrap_or(false)
    })
}

fn now_ms() -> u64 {
    let start = EPOCH.get_or_init(Instant::now);
    start.elapsed().as_millis().max(1) as u64
}

pub(crate) fn ui_heartbeat(phase: usize) {
    if !is_enabled() {
        return;
    }
    UI_HB.touch(phase);
    ensure_watchdog();
}

pub(crate) fn glass_heartbeat(phase: usize) {
    if !is_enabled() {
        return;
    }
    GLASS_HB.touch(phase);
    ensure_watchdog();
}

fn ensure_watchdog() {
    if WATCHDOG_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("bar-stall-watchdog".into())
        .spawn(|| {
            let mut last_ui_report = 0u64;
            let mut last_glass_report = 0u64;
            loop {
                std::thread::sleep(Duration::from_millis(500));
                let now = now_ms();

                let ui_last = UI_HB.last_ms.load(Ordering::Acquire);
                if ui_last != 0 {
                    let age = now.saturating_sub(ui_last);
                    if age >= STALL_THRESHOLD_MS
                        && now.saturating_sub(last_ui_report) >= STALL_LOG_COOLDOWN_MS
                    {
                        last_ui_report = now;
                        let phase = UI_HB.phase.load(Ordering::Relaxed);
                        write_line(
                            "watchdog",
                            format!(
                                "UI thread stalled {age}ms in phase={}",
                                ui_phase_name(phase)
                            ),
                        );
                    }
                }

                let glass_last = GLASS_HB.last_ms.load(Ordering::Acquire);
                if glass_last != 0 {
                    let age = now.saturating_sub(glass_last);
                    if age >= STALL_THRESHOLD_MS
                        && now.saturating_sub(last_glass_report) >= STALL_LOG_COOLDOWN_MS
                    {
                        last_glass_report = now;
                        let phase = GLASS_HB.phase.load(Ordering::Relaxed);
                        write_line(
                            "watchdog",
                            format!(
                                "glass thread stalled {age}ms in phase={}",
                                glass_phase_name(phase)
                            ),
                        );
                    }
                }
            }
        });
}

fn init_logger() -> Mutex<DiagLogger> {
    let dir = std::env::temp_dir();
    let path = dir.join("test-bar-menu.log");
    let prev = dir.join("test-bar-menu.prev.log");
    if path.exists() {
        let _ = std::fs::copy(&path, &prev);
    }
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&path)
        .ok();
    let mut logger = DiagLogger {
        started: *EPOCH.get_or_init(Instant::now),
        path,
        file,
        written: 0,
    };
    if let Some(f) = logger.file.as_mut() {
        let header = format!(
            "=== test-bar menu diag started pid={} ===\n",
            std::process::id()
        );
        if f.write_all(header.as_bytes()).is_ok() {
            let _ = f.flush();
            logger.written = header.len() as u64;
        }
    }
    Mutex::new(logger)
}

/// Logs `msg()` to `%TEMP%\test-bar-menu.log` only when `TEST_BAR_MENU_DIAG=1`.
#[inline]
pub(crate) fn trace<M: Display>(tag: &str, msg: impl FnOnce() -> M) {
    if !is_enabled() {
        return;
    }
    write_line(tag, msg());
}

fn write_line(tag: &str, msg: impl Display) {
    log::info!("[menu:{tag}] {msg}");
    let mutex = LOGGER.get_or_init(init_logger);
    let Ok(mut guard) = mutex.lock() else {
        return;
    };
    if guard.written >= MAX_LOG_BYTES {
        if let Ok(reopened) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&guard.path)
        {
            guard.file = Some(reopened);
            guard.written = 0;
        } else {
            return;
        }
    }
    let elapsed_ms = guard.started.elapsed().as_millis();
    let line = format!("[+{elapsed_ms:>8}ms] [{tag}] {msg}\n");
    if let Some(file) = guard.file.as_mut() {
        if file.write_all(line.as_bytes()).is_ok() {
            let _ = file.flush();
            guard.written = guard.written.saturating_add(line.len() as u64);
        }
    }
}

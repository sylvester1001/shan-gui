//! Universal medium-integrity GUI process launch detector for WGC launch-yield.
//!
//! Why this exists:
//! - Full-monitor 4K Windows Graphics Capture with window exclusion forces DWM to maintain
//!   ~130 MB of offscreen composition surfaces. On entry-level discrete GPUs with a 256 MB
//!   PCIe BAR0 aperture, keeping that 4K capture session active while a newly launched GUI
//!   application initializes its GPU context can briefly stall DWM.
//! - Kernel ETW process-creation tracing requires Administrator privileges, while WinEvent
//!   window hooks fire only *after* a window is created (too late for early GPU init).
//!
//! Policy (100% app-agnostic, zero per-app names or file-size magic numbers):
//! - Active ONLY while WGC is `Live` or `Yield` (zero polling while `Asleep`).
//! - Qualifies any newly started executable whose PE optional header declares
//!   `IMAGE_SUBSYSTEM_WINDOWS_GUI`, excluding this process itself and OS system binaries
//!   under `%SystemRoot%` (`C:\Windows\...`).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use windows::{
    Win32::{
        Foundation::CloseHandle,
        System::{
            ProcessStatus::EnumProcesses,
            Threading::{
                OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
        },
    },
    core::PWSTR,
};

use crate::win32::{PeSubsystem, read_pe_subsystem};

const POLL_INTERVAL: Duration = Duration::from_millis(100);
const MAX_PATH_CACHE_ENTRIES: usize = 256;

pub(crate) struct LaunchWatcher {
    own_pid: u32,
    own_exe_lower: String,
    system_root_prefix: String,
    /// Maps live PID -> lowercased image basename (empty if inaccessible).
    known_pids: HashMap<u32, String>,
    /// Memoized GUI-app classification keyed by lowercased full image path.
    path_candidate_cache: HashMap<String, bool>,
    pid_buf: Vec<u32>,
    live_scratch: HashSet<u32>,
    last_poll: Instant,
    initialized: bool,
}

impl LaunchWatcher {
    pub(crate) fn new() -> Self {
        let own_exe_lower = std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(normalize_win_path))
            .unwrap_or_default();
        let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        let mut system_root_prefix = normalize_win_path(&sys_root);
        if !system_root_prefix.ends_with('\\') {
            system_root_prefix.push('\\');
        }

        Self {
            own_pid: std::process::id(),
            own_exe_lower,
            system_root_prefix,
            known_pids: HashMap::with_capacity(512),
            path_candidate_cache: HashMap::with_capacity(64),
            pid_buf: vec![0u32; 2048],
            live_scratch: HashSet::with_capacity(512),
            last_poll: Instant::now() - POLL_INTERVAL,
            initialized: false,
        }
    }

    /// Snapshots currently running PIDs and their image basenames without triggering a yield.
    pub(crate) fn sync_baseline(&mut self) {
        let count = self.read_pids();
        self.live_scratch.clear();
        for idx in 0..count {
            let pid = self.pid_buf[idx];
            if pid != 0 {
                self.live_scratch.insert(pid);
            }
        }
        self.known_pids
            .retain(|pid, _| self.live_scratch.contains(pid));
        for &pid in &self.live_scratch {
            self.known_pids.entry(pid).or_insert_with(|| {
                query_process_image_path(pid)
                    .map(|p| basename_lower(&p))
                    .unwrap_or_default()
            });
        }
        self.last_poll = Instant::now();
        self.initialized = true;
    }

    /// Polls for a newly spawned user GUI process at most once per `POLL_INTERVAL`.
    /// When `allow_existing_app` is `false` (normal `Live` state), spawns whose executable
    /// basename is already running are ignored so background worker processes of an open
    /// app do not re-trigger `Yield`. When `true` (active `Yield`), child spawns extend it.
    pub(crate) fn poll_new_gui_process(
        &mut self,
        now: Instant,
        allow_existing_app: bool,
    ) -> Option<String> {
        if !self.initialized {
            self.sync_baseline();
            return None;
        }
        if now.saturating_duration_since(self.last_poll) < POLL_INTERVAL {
            return None;
        }
        self.check_now(now, allow_existing_app)
    }

    /// Immediately scans for a newly spawned user GUI process without waiting for
    /// `POLL_INTERVAL` (used on wake events while WGC is `Asleep`).
    pub(crate) fn check_now(
        &mut self,
        now: Instant,
        allow_existing_app: bool,
    ) -> Option<String> {
        if !self.initialized {
            self.sync_baseline();
            return None;
        }
        self.last_poll = now;

        let count = self.read_pids();
        self.live_scratch.clear();
        let mut new_pids: Vec<u32> = Vec::new();
        for idx in 0..count {
            let pid = self.pid_buf[idx];
            if pid == 0 {
                continue;
            }
            self.live_scratch.insert(pid);
            if pid != self.own_pid && !self.known_pids.contains_key(&pid) {
                new_pids.push(pid);
            }
        }

        // Prune exited processes first so relaunching a recently closed app counts as brand-new.
        self.known_pids
            .retain(|pid, _| self.live_scratch.contains(pid));

        let mut detected: Option<String> = None;
        for pid in new_pids {
            let Some(path) = query_process_image_path(pid) else {
                self.known_pids.insert(pid, String::new());
                continue;
            };
            let name_lower = basename_lower(&path);
            let already_running = !name_lower.is_empty()
                && self.known_pids.values().any(|existing| existing == &name_lower);

            if detected.is_none()
                && (allow_existing_app || !already_running)
                && self.is_user_gui_executable(&path)
            {
                let display_name = Path::new(&path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&path)
                    .to_string();
                detected = Some(display_name);
            }

            self.known_pids.insert(pid, name_lower);
        }

        detected
    }

    fn is_user_gui_executable(&mut self, path: &str) -> bool {
        let key = normalize_win_path(path);
        if let Some(&cached) = self.path_candidate_cache.get(&key) {
            return cached;
        }
        let subsystem = read_pe_subsystem(Path::new(path));
        let qualified = classify_user_gui_exe(
            &key,
            &self.own_exe_lower,
            &self.system_root_prefix,
            subsystem,
        );
        if self.path_candidate_cache.len() >= MAX_PATH_CACHE_ENTRIES {
            self.path_candidate_cache.clear();
        }
        self.path_candidate_cache.insert(key, qualified);
        qualified
    }

    fn read_pids(&mut self) -> usize {
        loop {
            let mut bytes_returned = 0u32;
            let buf_bytes = (self.pid_buf.len() * std::mem::size_of::<u32>()) as u32;
            let ok = unsafe {
                EnumProcesses(self.pid_buf.as_mut_ptr(), buf_bytes, &mut bytes_returned)
            };
            if ok.is_err() {
                return 0;
            }
            let count = (bytes_returned as usize) / std::mem::size_of::<u32>();
            if count < self.pid_buf.len() || self.pid_buf.len() >= 16_384 {
                return count.min(self.pid_buf.len());
            }
            self.pid_buf.resize(self.pid_buf.len() * 2, 0);
        }
    }
}

fn normalize_win_path(path: &str) -> String {
    path.trim_start_matches(r"\\?\")
        .replace('/', "\\")
        .to_ascii_lowercase()
}

fn basename_lower(path: &str) -> String {
    path.rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn query_process_image_path(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        (ok && len > 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
}

fn classify_user_gui_exe(
    normalized_path: &str,
    own_exe_lower: &str,
    system_root_prefix: &str,
    subsystem: Option<PeSubsystem>,
) -> bool {
    if subsystem != Some(PeSubsystem::WindowsGui) {
        return false;
    }
    if normalized_path.is_empty() {
        return false;
    }
    if !own_exe_lower.is_empty() && normalized_path == own_exe_lower {
        return false;
    }
    !normalized_path.starts_with(system_root_prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualifies_any_non_system_gui_app_without_name_or_size_heuristics() {
        let own = r"f:\projects\shan-gui\target\release\shangui.exe";
        let sys = r"c:\windows\";

        // User GUI apps of any framework or file size qualify universally.
        assert!(classify_user_gui_exe(
            r"c:\program files\mozilla firefox\firefox.exe",
            own,
            sys,
            Some(PeSubsystem::WindowsGui),
        ));
        assert!(classify_user_gui_exe(
            r"d:\tools\tiny_qt_utility.exe",
            own,
            sys,
            Some(PeSubsystem::WindowsGui),
        ));
        assert!(classify_user_gui_exe(
            r"e:\apps\studio.exe",
            own,
            sys,
            Some(PeSubsystem::WindowsGui),
        ));

        // Console / CLI tools are rejected universally via PE subsystem.
        assert!(!classify_user_gui_exe(
            r"c:\program files\nodejs\node.exe",
            own,
            sys,
            Some(PeSubsystem::WindowsCui),
        ));

        // OS system binaries under %SystemRoot% and our own helper binary are excluded.
        assert!(!classify_user_gui_exe(
            r"c:\windows\system32\runtimebroker.exe",
            own,
            sys,
            Some(PeSubsystem::WindowsGui),
        ));
        assert!(!classify_user_gui_exe(
            r"c:\windows\systemapps\shellexperiencehost_cw5n1h2txyewy\shellexperiencehost.exe",
            own,
            sys,
            Some(PeSubsystem::WindowsGui),
        ));
        assert!(!classify_user_gui_exe(
            own,
            own,
            sys,
            Some(PeSubsystem::WindowsGui),
        ));
    }
}

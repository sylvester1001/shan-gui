//! Single-instance mutex guard and per-user Windows startup registration (`HKCU\...\Run`).

use std::path::Path;

use anyhow::{Context, Result};
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, GetLastError, HANDLE},
        System::{
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
                REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW,
                RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
            },
            Threading::{CreateMutexW, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
        },
    },
    core::{PCWSTR, w},
};

const SINGLE_INSTANCE_MUTEX: PCWSTR = w!("Local\\ShanGui.SingleInstance");
const RUN_SUBKEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE_NAME: PCWSTR = w!("ShanGui");
const RELAUNCH_WAIT_PID_TIMEOUT_MS: u32 = 4_000;

/// Holds the process-wide single-instance mutex handle for the lifetime of `main()`.
pub struct SingleInstanceGuard(HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Acquires the per-session single-instance mutex. Returns `None` when another ShanGui
/// taskbar instance is already running so the duplicate process can exit cleanly.
pub fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    unsafe {
        let Ok(handle) = CreateMutexW(None, false, SINGLE_INSTANCE_MUTEX) else {
            return Some(SingleInstanceGuard(HANDLE::default()));
        };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            return None;
        }
        Some(SingleInstanceGuard(handle))
    }
}

pub(crate) fn parse_wait_pid_from_args<I, S>(args: I) -> Option<u32>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let arg = arg.as_ref();
        if arg == "--wait-pid" {
            let pid_str = iter.next()?;
            return pid_str.as_ref().parse::<u32>().ok().filter(|&pid| pid != 0);
        }
        if let Some(pid_str) = arg.strip_prefix("--wait-pid=") {
            return pid_str.parse::<u32>().ok().filter(|&pid| pid != 0);
        }
    }
    None
}

/// When launched with `--wait-pid <pid>` during a clean display-change self-relaunch,
/// waits up to 4 seconds for the exiting parent process to terminate and release its
/// single-instance mutex before this instance acquires `acquire_single_instance()`.
pub fn wait_for_relaunch_parent_if_requested() {
    let Some(pid) = parse_wait_pid_from_args(std::env::args()) else {
        return;
    };
    if pid == std::process::id() {
        return;
    }
    log::info!(
        "[relaunch] waiting up to {}ms for previous ShanGui pid={} to exit",
        RELAUNCH_WAIT_PID_TIMEOUT_MS,
        pid
    );
    unsafe {
        if let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            let _ = WaitForSingleObject(handle, RELAUNCH_WAIT_PID_TIMEOUT_MS);
            let _ = CloseHandle(handle);
        }
    }
}

/// Spawns a fresh instance of `exe` passing `--wait-pid <own_pid>` so the new process
/// waits for this instance to finish exiting before taking over the single-instance mutex.
pub fn spawn_self_relaunch_with_exe(exe: &Path) -> Result<()> {
    let own_pid = std::process::id();
    std::process::Command::new(exe)
        .arg("--wait-pid")
        .arg(own_pid.to_string())
        .spawn()
        .with_context(|| format!("spawn relaunch executable {:?}", exe))?;
    Ok(())
}

pub(crate) fn format_autostart_command(exe_path: &Path) -> String {
    format!("\"{}\"", exe_path.display())
}

fn encode_utf16_nul(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn read_autostart_value() -> Option<String> {
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            RUN_SUBKEY,
            Some(0),
            KEY_QUERY_VALUE,
            &mut hkey,
        )
        .is_err()
        {
            return None;
        }
        let mut kind = REG_VALUE_TYPE::default();
        let mut bytes: u32 = 0;
        let query_ok = RegQueryValueExW(
            hkey,
            RUN_VALUE_NAME,
            None,
            Some(&mut kind),
            None,
            Some(&mut bytes),
        )
        .is_ok();
        if !query_ok || kind != REG_SZ || bytes < 2 {
            let _ = RegCloseKey(hkey);
            return None;
        }
        let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
        let mut read_bytes = (buf.len() * 2) as u32;
        let ok = RegQueryValueExW(
            hkey,
            RUN_VALUE_NAME,
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut read_bytes),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        if !ok || kind != REG_SZ {
            return None;
        }
        let len = (read_bytes as usize / 2).min(buf.len());
        let nul_pos = buf[..len].iter().position(|&c| c == 0).unwrap_or(len);
        let text = String::from_utf16_lossy(&buf[..nul_pos]).trim().to_string();
        (!text.is_empty()).then_some(text)
    }
}

/// Returns `true` when ShanGui is currently registered in the current user's Windows `Run` key.
pub fn is_autostart_enabled() -> bool {
    read_autostart_value().is_some()
}

/// Registers or unregisters ShanGui in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
/// Only called from explicit user toggles — exiting the app intentionally preserves autostart.
pub fn set_autostart_enabled(enabled: bool) -> Result<()> {
    if enabled {
        let exe = std::env::current_exe().context("resolve current ShanGui.exe path")?;
        let cmd = format_autostart_command(&exe);
        write_autostart_value(&cmd)
    } else {
        delete_autostart_value()
    }
}

/// If the user has already opted into autostart, keeps the registered executable path synced
/// with the running `ShanGui.exe` (e.g. after moving folders). Never enables autostart itself.
pub fn sync_autostart_exe_path_if_enabled() {
    let Some(existing) = read_autostart_value() else {
        return;
    };
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let desired = format_autostart_command(&exe);
    if !existing.eq_ignore_ascii_case(&desired) {
        if let Err(err) = write_autostart_value(&desired) {
            log::warn!("[autostart] failed to refresh Run path: {err:#}");
        }
    }
}

fn write_autostart_value(command: &str) -> Result<()> {
    let wide = encode_utf16_nul(command);
    let bytes = unsafe {
        std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * std::mem::size_of::<u16>())
    };
    unsafe {
        let mut hkey = HKEY::default();
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            RUN_SUBKEY,
            Some(0),
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
        .ok()
        .context("open HKCU Run key")?;
        let res = RegSetValueExW(hkey, RUN_VALUE_NAME, Some(0), REG_SZ, Some(bytes)).ok();
        let _ = RegCloseKey(hkey);
        res.context("write ShanGui Run value")?;
    }
    Ok(())
}

fn delete_autostart_value() -> Result<()> {
    unsafe {
        let mut hkey = HKEY::default();
        let open = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            RUN_SUBKEY,
            Some(0),
            KEY_SET_VALUE,
            &mut hkey,
        );
        if open == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        open.ok().context("open HKCU Run key for delete")?;
        let del = RegDeleteValueW(hkey, RUN_VALUE_NAME);
        let _ = RegCloseKey(hkey);
        if del == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        del.ok().context("delete ShanGui Run value")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn format_autostart_command_quotes_paths_with_spaces() {
        let path = PathBuf::from(r"C:\Program Files\ShanGui\ShanGui.exe");
        assert_eq!(
            format_autostart_command(&path),
            r#""C:\Program Files\ShanGui\ShanGui.exe""#
        );
    }

    #[test]
    fn encode_utf16_nul_terminates_cleanly() {
        let encoded = encode_utf16_nul("ShanGui");
        assert_eq!(encoded.last(), Some(&0));
        assert_eq!(encoded.len(), 8);
    }

    #[test]
    fn parse_wait_pid_supports_separate_and_equals_forms() {
        assert_eq!(
            parse_wait_pid_from_args(["ShanGui.exe", "--wait-pid", "12345"]),
            Some(12345)
        );
        assert_eq!(
            parse_wait_pid_from_args(["ShanGui.exe", "--wait-pid=67890"]),
            Some(67890)
        );
        assert_eq!(parse_wait_pid_from_args(["ShanGui.exe", "--wait-pid", "0"]), None);
        assert_eq!(
            parse_wait_pid_from_args(["ShanGui.exe", "--wait-pid", "not-a-pid"]),
            None
        );
        assert_eq!(parse_wait_pid_from_args(["ShanGui.exe"]), None);
    }
}

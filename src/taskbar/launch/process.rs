//! Isolated Win32 `CreateProcessW` spawning with fresh user environment block and Job breakaway.

use std::path::Path;

use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE, WIN32_ERROR},
        Security::{TOKEN_DUPLICATE, TOKEN_QUERY},
        System::{
            Console::GetConsoleWindow,
            Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
            JobObjects::{
                IsProcessInJob, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
                JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JobObjectExtendedLimitInformation, QueryInformationJobObject,
            },
            Threading::{
                CREATE_BREAKAWAY_FROM_JOB, CREATE_DEFAULT_ERROR_MODE, CREATE_NEW_CONSOLE,
                CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS, GetCurrentProcess,
                OpenProcessToken, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
                STARTF_FORCEOFFFEEDBACK, STARTF_USESHOWWINDOW, STARTUPINFOW,
            },
        },
        UI::WindowsAndMessaging::SW_SHOWNORMAL,
    },
    core::{BOOL, PCWSTR, PWSTR},
};

use super::plan::{PeSubsystem, quote_win32_arg, read_pe_subsystem};
use crate::win32::wstr::encode_wide;

pub(super) struct SpawnedProcess {
    pub(super) pid: u32,
    pub(super) handle: HANDLE,
}

impl Drop for SpawnedProcess {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

pub(super) fn current_process_has_console() -> bool {
    unsafe { !GetConsoleWindow().is_invalid() }
}

pub(super) fn spawn_direct_exe(
    exe: &str,
    args: Option<&str>,
    cwd: Option<&str>,
) -> Result<u32, u32> {
    let mut cmdline = quote_win32_arg(exe);
    if let Some(extra) = args {
        cmdline.push(' ');
        cmdline.push_str(extra);
    }
    let flags = direct_exe_creation_flags(read_pe_subsystem(Path::new(exe)));
    create_process_isolated(exe, &cmdline, cwd, flags).map(|proc| proc.pid)
}

fn direct_exe_creation_flags(subsystem: Option<PeSubsystem>) -> PROCESS_CREATION_FLAGS {
    match subsystem {
        // GUI binaries (e.g. Electron, Chromium, Win32 GUI apps) should never inherit or allocate
        // a console; detaching prevents console log bleed into debug shells.
        Some(PeSubsystem::WindowsGui) => DETACHED_PROCESS | CREATE_DEFAULT_ERROR_MODE,
        // Console apps and unknown targets get their own console so Ctrl+C works normally.
        _ => CREATE_NEW_CONSOLE | CREATE_DEFAULT_ERROR_MODE,
    }
}

/// Spawn `app_path` with `bInheritHandles = FALSE`, a fresh user environment block,
/// and Job breakaway probing when the parent runs inside a Job Object.
pub(super) fn create_process_isolated(
    app_path: &str,
    cmdline: &str,
    cwd: Option<&str>,
    base_flags: PROCESS_CREATION_FLAGS,
) -> Result<SpawnedProcess, u32> {
    let app_w = encode_wide(app_path);
    let cwd_w = cwd.map(encode_wide);
    let env_block = UserEnvBlock::create_current_user();

    let mut flags = base_flags;
    let env_ptr = if let Some(ref block) = env_block {
        flags |= CREATE_UNICODE_ENVIRONMENT;
        Some(block.as_ptr())
    } else {
        None
    };

    if current_process_can_breakaway_from_job() {
        match call_create_process(
            &app_w,
            cmdline,
            cwd_w.as_deref(),
            env_ptr,
            flags | CREATE_BREAKAWAY_FROM_JOB,
        ) {
            Ok(proc) => return Ok(proc),
            Err(code) if code == ERROR_ACCESS_DENIED.0 => {
                // Nested/outer job denied breakaway; retry cleanly without the flag.
            }
            Err(code) => return Err(code),
        }
    }
    call_create_process(&app_w, cmdline, cwd_w.as_deref(), env_ptr, flags)
}

fn call_create_process(
    app_w: &[u16],
    cmdline: &str,
    cwd_w: Option<&[u16]>,
    env_ptr: Option<*const core::ffi::c_void>,
    flags: PROCESS_CREATION_FLAGS,
) -> Result<SpawnedProcess, u32> {
    // CreateProcessW may mutate lpCommandLine in place; allocate a dedicated writable buffer.
    let mut cmd_w = encode_wide(cmdline);
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESHOWWINDOW | STARTF_FORCEOFFFEEDBACK,
        wShowWindow: SW_SHOWNORMAL.0 as u16,
        ..Default::default()
    };
    let mut proc_info = PROCESS_INFORMATION::default();
    let res = unsafe {
        CreateProcessW(
            PCWSTR(app_w.as_ptr()),
            Some(PWSTR(cmd_w.as_mut_ptr())),
            None,
            None,
            false,
            flags,
            env_ptr,
            cwd_w
                .map(|c| PCWSTR(c.as_ptr()))
                .unwrap_or_else(PCWSTR::null),
            &startup,
            &mut proc_info,
        )
    };
    match res {
        Ok(()) => {
            unsafe {
                let _ = CloseHandle(proc_info.hThread);
            }
            Ok(SpawnedProcess {
                pid: proc_info.dwProcessId,
                handle: proc_info.hProcess,
            })
        }
        Err(err) => {
            let win32 = WIN32_ERROR::from_error(&err)
                .map(|e| e.0)
                .unwrap_or(err.code().0 as u32);
            Err(win32)
        }
    }
}

/// Returns `true` only when this process is inside a Job Object whose limit flags
/// explicitly allow breaking away, avoiding a wasted failing `CreateProcessW` call
/// on large executables when the parent shell's Job forbids breakaway.
fn current_process_can_breakaway_from_job() -> bool {
    let mut in_job = BOOL(0);
    let inside = unsafe { IsProcessInJob(GetCurrentProcess(), None, &mut in_job) }.is_ok()
        && in_job.as_bool();
    if !inside {
        return false;
    }
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    let ok = unsafe {
        QueryInformationJobObject(
            None,
            JobObjectExtendedLimitInformation,
            (&raw mut info).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            None,
        )
    }
    .is_ok();
    if !ok {
        return false;
    }
    let limit_flags = info.BasicLimitInformation.LimitFlags;
    limit_flags.contains(JOB_OBJECT_LIMIT_BREAKAWAY_OK)
        || limit_flags.contains(JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK)
}

struct UserEnvBlock(*mut core::ffi::c_void);

impl UserEnvBlock {
    /// Build a fresh environment block from the current user's token (NOT `None`, which would
    /// omit user `PATH`, `APPDATA`, and `LOCALAPPDATA`), excluding stale dev/cargo variables.
    fn create_current_user() -> Option<Self> {
        let mut token = HANDLE::default();
        let opened = unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY | TOKEN_DUPLICATE,
                &mut token,
            )
        };
        if opened.is_err() {
            return None;
        }
        let mut env: *mut core::ffi::c_void = std::ptr::null_mut();
        let created = unsafe { CreateEnvironmentBlock(&mut env, Some(token), false) };
        unsafe {
            let _ = CloseHandle(token);
        }
        if created.is_ok() && !env.is_null() {
            Some(Self(env))
        } else {
            None
        }
    }

    fn as_ptr(&self) -> *const core::ffi::c_void {
        self.0.cast_const()
    }
}

impl Drop for UserEnvBlock {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = DestroyEnvironmentBlock(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_user_environment_block_creates_and_destroys_cleanly() {
        let block = UserEnvBlock::create_current_user();
        assert!(block.is_some(), "current user env block should succeed");
    }
}

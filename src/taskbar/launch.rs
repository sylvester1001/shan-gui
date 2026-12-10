//! Application launcher with process, handle, and Shell-DLL isolation.
//!
//! Architecture:
//! - Direct fast path: existing absolute Win32 `.exe` targets (outside `\WindowsApps\`) are
//!   launched directly via `CreateProcessW` with `bInheritHandles = FALSE`, a fresh user
//!   environment block (`CreateEnvironmentBlock`), `CREATE_NEW_CONSOLE`, Job breakaway probing,
//!   and `AllowSetForegroundWindow(pid)`. Zero COM, zero Shell DLLs loaded into the bar, zero
//!   console log bleed, and `Ctrl+C` stays functional in launched terminals.
//! - Short-lived helper path (`ShanGui.exe --launch-aumid` / `--launch-shell`): AUMID/UWP apps,
//!   Win32/Electron AppsFolder pins, `.lnk`/folders/App Paths aliases, and `ERROR_ELEVATION_REQUIRED`
//!   (740) UAC fallbacks run inside a detached short-lived copy of `ShanGui.exe` that exits at the
//!   top of `main()` before initializing GPUI/D3D11/WGC. All heavy Shell/XAML/StateRepository DLLs
//!   vanish immediately when the helper exits, keeping the main taskbar process at +0 MB growth.

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_ELEVATION_REQUIRED, HANDLE, WAIT_OBJECT_0,
            WIN32_ERROR,
        },
        Security::{TOKEN_DUPLICATE, TOKEN_QUERY},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize,
            },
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
                GetExitCodeProcess, OpenProcessToken, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
                STARTF_FORCEOFFFEEDBACK, STARTF_USESHOWWINDOW, STARTUPINFOW, WaitForSingleObject,
            },
        },
        UI::{
            Shell::{
                AO_NONE, ApplicationActivationManager, IApplicationActivationManager,
                SEE_MASK_FLAG_NO_UI, SEE_MASK_NO_CONSOLE, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW,
                ShellExecuteExW,
            },
            WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, SW_SHOWNORMAL},
        },
    },
    core::{BOOL, PCWSTR, PWSTR, w},
};

use crate::config::PinnedAppConfig;

const FLAG_LAUNCH_AUMID: &str = "--launch-aumid";
const FLAG_LAUNCH_SHELL: &str = "--launch-shell";
const FLAG_LAUNCH_EXE: &str = "--launch-exe";
const FLAG_CWD: &str = "--cwd";
const FLAG_ARGS: &str = "--args";

#[derive(Clone, Debug, PartialEq, Eq)]
enum LaunchPlan {
    DirectExe {
        exe: String,
        args: Option<String>,
        cwd: Option<String>,
    },
    HelperAumid {
        aumid: String,
        args: Option<String>,
    },
    HelperShell {
        target: String,
        args: Option<String>,
        cwd: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum HelperCommand {
    Aumid {
        aumid: String,
        args: Option<String>,
    },
    Shell {
        target: String,
        args: Option<String>,
        cwd: Option<String>,
    },
    Exe {
        exe: String,
        args: Option<String>,
        cwd: Option<String>,
    },
}

/// Entry point checked at the very start of `main()`.
/// Returns `Some(exit_code)` if this process was invoked as a short-lived launch helper.
pub fn maybe_run_launch_helper() -> Option<i32> {
    let args: Vec<OsString> = std::env::args_os().collect();
    let cmd = parse_helper_args(&args)?;
    let ok = execute_helper_command(&cmd);
    Some(if ok { 0 } else { 1 })
}

pub fn launch(app: &PinnedAppConfig) {
    let name = app.name.clone();
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("pin-launch".into())
        .spawn(move || launch_blocking(&app));
    if spawned.is_err() {
        log::warn!("[pins] failed to start launch thread for {name}");
    }
}

fn launch_blocking(app: &PinnedAppConfig) {
    let Some(plan) = decide_launch_plan(app, |p| p.is_file()) else {
        log::warn!("[pins] {} has no launch target", app.name);
        return;
    };
    match plan {
        LaunchPlan::DirectExe { exe, args, cwd } => {
            // When the taskbar itself is attached to a console (e.g. `cargo run` or `RUST_LOG`),
            // GUI apps that call `AttachConsole(ATTACH_PARENT_PROCESS)` (such as Electron) would
            // otherwise attach to our terminal and bleed logs into it. Routing through a 1 ms
            // console-free detached helper severs parent-console inheritance completely.
            let is_gui = read_pe_subsystem(Path::new(&exe)) == Some(PeSubsystem::WindowsGui);
            if is_gui && current_process_has_console() {
                spawn_launch_helper(&HelperCommand::Exe { exe, args, cwd });
                return;
            }
            match spawn_direct_exe(&exe, args.as_deref(), cwd.as_deref()) {
                Ok(pid) => {
                    let _ = unsafe { AllowSetForegroundWindow(pid) };
                }
                Err(code) if code == ERROR_ELEVATION_REQUIRED.0 => {
                    // Target requires UAC elevation (740): hand off to isolated helper so
                    // ShellExecuteExW triggers the UAC prompt without loading Shell DLLs here.
                    spawn_launch_helper(&HelperCommand::Shell {
                        target: exe,
                        args,
                        cwd,
                    });
                }
                Err(code) => {
                    log::warn!("[pins] direct launch failed for {exe} (win32 error {code})");
                }
            }
        }
        LaunchPlan::HelperAumid { aumid, args } => {
            spawn_launch_helper(&HelperCommand::Aumid { aumid, args });
        }
        LaunchPlan::HelperShell { target, args, cwd } => {
            spawn_launch_helper(&HelperCommand::Shell { target, args, cwd });
        }
    }
}

fn decide_launch_plan(
    app: &PinnedAppConfig,
    path_is_file: impl Fn(&Path) -> bool,
) -> Option<LaunchPlan> {
    let aumid = nonempty(app.aumid.as_deref()).map(str::to_string);
    let exe = nonempty(app.exe_path.as_deref()).map(str::to_string);
    let args = nonempty(app.args.as_deref()).map(str::to_string);

    // Prefer AUMID activation when no custom CLI args override it (matches UWP/MSIX/AppsFolder).
    if let Some(aumid_val) = aumid.as_ref()
        && args.is_none()
    {
        return Some(LaunchPlan::HelperAumid {
            aumid: aumid_val.clone(),
            args: None,
        });
    }

    if let Some(exe_val) = exe {
        let path = Path::new(&exe_val);
        let cwd = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .and_then(|p| p.to_str())
            .map(str::to_string);
        if is_direct_win32_exe(path, &path_is_file) {
            return Some(LaunchPlan::DirectExe {
                exe: exe_val,
                args,
                cwd,
            });
        }
        // Packaged `\WindowsApps\` executables must keep their package identity via AUMID.
        if let Some(aumid_val) = aumid {
            return Some(LaunchPlan::HelperAumid {
                aumid: aumid_val,
                args,
            });
        }
        return Some(LaunchPlan::HelperShell {
            target: exe_val,
            args,
            cwd,
        });
    }

    aumid.map(|aumid_val| LaunchPlan::HelperAumid {
        aumid: aumid_val,
        args,
    })
}

fn is_direct_win32_exe(path: &Path, path_is_file: impl Fn(&Path) -> bool) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let is_exe = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return false;
    }
    // MSIX / Store executables under `\WindowsApps\` lose package identity under raw CreateProcess.
    if contains_windows_apps_segment(path) {
        return false;
    }
    path_is_file(path)
}

fn contains_windows_apps_segment(path: &Path) -> bool {
    path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|seg| seg.eq_ignore_ascii_case("WindowsApps"))
    })
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

fn spawn_direct_exe(exe: &str, args: Option<&str>, cwd: Option<&str>) -> Result<u32, u32> {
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
        Some(PeSubsystem::WindowsGui) => {
            DETACHED_PROCESS | CREATE_DEFAULT_ERROR_MODE
        }
        // Console apps and unknown targets get their own console so Ctrl+C works normally.
        _ => CREATE_NEW_CONSOLE | CREATE_DEFAULT_ERROR_MODE,
    }
}

fn spawn_launch_helper(cmd: &HelperCommand) {
    let Ok(self_exe) = std::env::current_exe() else {
        log::warn!("[pins] cannot resolve current_exe for launch helper");
        return;
    };
    let Some(self_exe_str) = self_exe.to_str() else {
        log::warn!("[pins] non-UTF-8 current_exe path");
        return;
    };
    let cmdline = build_helper_cmdline(self_exe_str, cmd);
    // Allow the helper and the target app it activates to claim foreground focus cleanly.
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    let flags = DETACHED_PROCESS | CREATE_DEFAULT_ERROR_MODE;
    match create_process_isolated(self_exe_str, &cmdline, None, flags) {
        Ok(proc) => {
            let _ = unsafe { AllowSetForegroundWindow(proc.pid) };
            // Wait on this background `pin-launch` thread (never the UI thread) so launch
            // failures from the detached helper surface cleanly in main process logs.
            let wait = unsafe { WaitForSingleObject(proc.handle, 10_000) };
            if wait == WAIT_OBJECT_0 {
                let mut exit_code = 0u32;
                if unsafe { GetExitCodeProcess(proc.handle, &mut exit_code) }.is_ok()
                    && exit_code != 0
                {
                    log::warn!("[pins] launch helper failed (exit {exit_code}) for {cmd:?}");
                }
            }
        }
        Err(code) => {
            log::warn!("[pins] failed to spawn launch helper (win32 error {code})");
        }
    }
}

fn build_helper_cmdline(self_exe: &str, cmd: &HelperCommand) -> String {
    let mut parts = vec![quote_win32_arg(self_exe)];
    match cmd {
        HelperCommand::Aumid { aumid, args } => {
            parts.push(FLAG_LAUNCH_AUMID.to_string());
            parts.push(quote_win32_arg(aumid));
            if let Some(a) = args {
                parts.push(FLAG_ARGS.to_string());
                parts.push(quote_win32_arg(a));
            }
        }
        HelperCommand::Shell { target, args, cwd } => {
            parts.push(FLAG_LAUNCH_SHELL.to_string());
            parts.push(quote_win32_arg(target));
            if let Some(d) = cwd {
                parts.push(FLAG_CWD.to_string());
                parts.push(quote_win32_arg(d));
            }
            if let Some(a) = args {
                parts.push(FLAG_ARGS.to_string());
                parts.push(quote_win32_arg(a));
            }
        }
        HelperCommand::Exe { exe, args, cwd } => {
            parts.push(FLAG_LAUNCH_EXE.to_string());
            parts.push(quote_win32_arg(exe));
            if let Some(d) = cwd {
                parts.push(FLAG_CWD.to_string());
                parts.push(quote_win32_arg(d));
            }
            if let Some(a) = args {
                parts.push(FLAG_ARGS.to_string());
                parts.push(quote_win32_arg(a));
            }
        }
    }
    parts.join(" ")
}

fn parse_helper_args(args: &[OsString]) -> Option<HelperCommand> {
    let mut i = 1usize;
    let mut mode: Option<&str> = None;
    let mut primary: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut extra_args: Option<String> = None;

    while i < args.len() {
        let token = args[i].to_str();
        match token {
            Some(FLAG_LAUNCH_AUMID) if i + 1 < args.len() => {
                mode = Some(FLAG_LAUNCH_AUMID);
                primary = Some(args[i + 1].to_string_lossy().into_owned());
                i += 2;
            }
            Some(FLAG_LAUNCH_SHELL) if i + 1 < args.len() => {
                mode = Some(FLAG_LAUNCH_SHELL);
                primary = Some(args[i + 1].to_string_lossy().into_owned());
                i += 2;
            }
            Some(FLAG_LAUNCH_EXE) if i + 1 < args.len() => {
                mode = Some(FLAG_LAUNCH_EXE);
                primary = Some(args[i + 1].to_string_lossy().into_owned());
                i += 2;
            }
            Some(FLAG_CWD) if i + 1 < args.len() => {
                cwd = Some(args[i + 1].to_string_lossy().into_owned());
                i += 2;
            }
            Some(FLAG_ARGS) if i + 1 < args.len() => {
                extra_args = Some(args[i + 1].to_string_lossy().into_owned());
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }

    match (mode, primary) {
        (Some(FLAG_LAUNCH_AUMID), Some(aumid)) => Some(HelperCommand::Aumid {
            aumid,
            args: extra_args,
        }),
        (Some(FLAG_LAUNCH_SHELL), Some(target)) => Some(HelperCommand::Shell {
            target,
            args: extra_args,
            cwd,
        }),
        (Some(FLAG_LAUNCH_EXE), Some(exe)) => Some(HelperCommand::Exe {
            exe,
            args: extra_args,
            cwd,
        }),
        _ => None,
    }
}

fn current_process_has_console() -> bool {
    unsafe { !GetConsoleWindow().is_invalid() }
}

fn execute_helper_command(cmd: &HelperCommand) -> bool {
    match cmd {
        HelperCommand::Exe { exe, args, cwd } => {
            match spawn_direct_exe(exe, args.as_deref(), cwd.as_deref()) {
                Ok(pid) => {
                    let _ = unsafe { AllowSetForegroundWindow(pid) };
                    true
                }
                Err(code) if code == ERROR_ELEVATION_REQUIRED.0 => {
                    let _com = com_apartment();
                    shell_execute_sync(exe, args.as_deref(), cwd.as_deref())
                }
                Err(_) => false,
            }
        }
        HelperCommand::Aumid { aumid, args } => {
            let _com = com_apartment();
            // Packaged UWP/MSIX apps activate cleanly via IApplicationActivationManager,
            // giving us an explicit HRESULT and process PID.
            if let Ok(pid) = activate_packaged_aumid(aumid, args.as_deref()) {
                if pid != 0 {
                    let _ = unsafe { AllowSetForegroundWindow(pid) };
                }
                return true;
            }
            // Win32 / Electron AUMIDs (e.g. `electron.app.Antigravity`) are not packaged apps;
            // fall back to synchronous ShellExecuteExW inside this disposable helper process.
            let target = format!(r"shell:AppsFolder\{aumid}");
            shell_execute_sync(&target, args.as_deref(), None)
        }
        HelperCommand::Shell { target, args, cwd } => {
            let _com = com_apartment();
            shell_execute_sync(target, args.as_deref(), cwd.as_deref())
        }
    }
}

fn activate_packaged_aumid(aumid: &str, args: Option<&str>) -> windows::core::Result<u32> {
    let aumid_w = wide(aumid);
    let args_w = args.map(wide);
    unsafe {
        let mgr: IApplicationActivationManager =
            CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_INPROC_SERVER)?;
        mgr.ActivateApplication(
            PCWSTR(aumid_w.as_ptr()),
            args_w
                .as_ref()
                .map(|w| PCWSTR(w.as_ptr()))
                .unwrap_or_else(PCWSTR::null),
            AO_NONE,
        )
    }
}

fn shell_execute_sync(target: &str, args: Option<&str>, cwd: Option<&str>) -> bool {
    let target_w = wide(target);
    let args_w = args.map(wide);
    let cwd_w = cwd.map(wide);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        // SEE_MASK_NOASYNC keeps this short-lived helper alive until Shell activation completes;
        // SEE_MASK_NO_CONSOLE detaches any console app; SEE_MASK_FLAG_NO_UI suppresses modal
        // error boxes on invalid/uninstalled AUMIDs without suppressing UAC prompts.
        fMask: SEE_MASK_NOASYNC | SEE_MASK_NO_CONSOLE | SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("open"),
        lpFile: PCWSTR(target_w.as_ptr()),
        lpParameters: args_w
            .as_ref()
            .map(|w| PCWSTR(w.as_ptr()))
            .unwrap_or_else(PCWSTR::null),
        lpDirectory: cwd_w
            .as_ref()
            .map(|w| PCWSTR(w.as_ptr()))
            .unwrap_or_else(PCWSTR::null),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    let res = unsafe { ShellExecuteExW(&mut info) };
    if let Err(err) = res {
        log::warn!("[pins] helper ShellExecuteExW failed for {target}: {err}");
        return false;
    }
    true
}

struct SpawnedProcess {
    pid: u32,
    handle: HANDLE,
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

/// Spawn `app_path` with `bInheritHandles = FALSE`, a fresh user environment block,
/// and Job breakaway probing when the parent runs inside a Job Object.
fn create_process_isolated(
    app_path: &str,
    cmdline: &str,
    cwd: Option<&str>,
    base_flags: PROCESS_CREATION_FLAGS,
) -> Result<SpawnedProcess, u32> {
    let app_w = wide(app_path);
    let cwd_w = cwd.map(wide);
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
    let mut cmd_w = wide(cmdline);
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
            cwd_w.map(|c| PCWSTR(c.as_ptr())).unwrap_or_else(PCWSTR::null),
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

fn com_apartment() -> impl Drop {
    struct Guard(bool);
    impl Drop for Guard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    Guard(hr.is_ok())
}

/// Quote a single Windows command-line argument according to `CommandLineToArgvW` rules.
fn quote_win32_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

fn wide(text: &str) -> Vec<u16> {
    OsStr::new(text).encode_wide().chain(Some(0)).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PeSubsystem {
    WindowsGui,
    WindowsCui,
    Other(u16),
}

/// Reads the PE optional-header `Subsystem` field of a Windows executable without loading it.
/// Returns `None` if the file cannot be opened or is not a valid PE32/PE32+ image.
fn read_pe_subsystem(path: &Path) -> Option<PeSubsystem> {
    let mut file = std::fs::File::open(path).ok()?;
    parse_pe_subsystem(&mut file)
}

fn parse_pe_subsystem<R: std::io::Read + std::io::Seek>(reader: &mut R) -> Option<PeSubsystem> {
    use std::io::SeekFrom;

    let mut dos = [0u8; 64];
    reader.read_exact(&mut dos).ok()?;
    if &dos[0..2] != b"MZ" {
        return None;
    }
    let pe_offset = u32::from_le_bytes([dos[60], dos[61], dos[62], dos[63]]) as u64;
    if pe_offset < 64 {
        return None;
    }

    // 4-byte "PE\0\0" + 20-byte COFF header + first 70 bytes of Optional Header
    // (`Subsystem` sits at offset 68 in both PE32 and PE32+ optional headers -> 24 + 68 = 92).
    reader.seek(SeekFrom::Start(pe_offset)).ok()?;
    let mut pe = [0u8; 94];
    reader.read_exact(&mut pe).ok()?;
    if &pe[0..4] != b"PE\0\0" {
        return None;
    }
    let magic = u16::from_le_bytes([pe[24], pe[25]]);
    if magic != 0x010b && magic != 0x020b {
        return None;
    }
    let subsystem = u16::from_le_bytes([pe[92], pe[93]]);
    Some(match subsystem {
        2 => PeSubsystem::WindowsGui,
        3 => PeSubsystem::WindowsCui,
        other => PeSubsystem::Other(other),
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn synthetic_pe(magic: u16, subsystem: u16) -> Vec<u8> {
        let pe_off = 0x80usize;
        let mut buf = vec![0u8; pe_off + 96];
        buf[0..2].copy_from_slice(b"MZ");
        buf[60..64].copy_from_slice(&(pe_off as u32).to_le_bytes());
        buf[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");
        buf[pe_off + 24..pe_off + 26].copy_from_slice(&magic.to_le_bytes());
        buf[pe_off + 92..pe_off + 94].copy_from_slice(&subsystem.to_le_bytes());
        buf
    }

    #[test]
    fn parses_pe32_and_pe32_plus_subsystems() {
        assert_eq!(
            parse_pe_subsystem(&mut Cursor::new(synthetic_pe(0x020b, 2))),
            Some(PeSubsystem::WindowsGui)
        );
        assert_eq!(
            parse_pe_subsystem(&mut Cursor::new(synthetic_pe(0x010b, 3))),
            Some(PeSubsystem::WindowsCui)
        );
        assert_eq!(
            parse_pe_subsystem(&mut Cursor::new(b"not a pe file".as_slice())),
            None
        );
    }

    fn pin(exe: Option<&str>, aumid: Option<&str>, args: Option<&str>) -> PinnedAppConfig {
        PinnedAppConfig {
            id: "test".into(),
            name: "Test".into(),
            exe_path: exe.map(str::to_string),
            aumid: aumid.map(str::to_string),
            args: args.map(str::to_string),
        }
    }

    #[test]
    fn routes_aumid_without_args_to_disposable_helper() {
        let app = pin(
            Some(r"C:\Users\admin\AppData\Local\Programs\Antigravity\Antigravity.exe"),
            Some("electron.app.Antigravity"),
            None,
        );
        assert_eq!(
            decide_launch_plan(&app, |_| true),
            Some(LaunchPlan::HelperAumid {
                aumid: "electron.app.Antigravity".into(),
                args: None,
            })
        );
    }

    #[test]
    fn routes_plain_win32_exe_to_direct_create_process_with_cwd() {
        let app = pin(
            Some(r"C:\Program Files\Grok Bot\GrokBot.exe"),
            None,
            Some("--minimized"),
        );
        assert_eq!(
            decide_launch_plan(&app, |_| true),
            Some(LaunchPlan::DirectExe {
                exe: r"C:\Program Files\Grok Bot\GrokBot.exe".into(),
                args: Some("--minimized".into()),
                cwd: Some(r"C:\Program Files\Grok Bot".into()),
            })
        );
    }

    #[test]
    fn keeps_windows_apps_exe_on_aumid_helper_even_with_args() {
        let app = pin(
            Some(r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal_1.0\wt.exe"),
            Some("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App"),
            Some("-p PowerShell"),
        );
        assert_eq!(
            decide_launch_plan(&app, |_| true),
            Some(LaunchPlan::HelperAumid {
                aumid: "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App".into(),
                args: Some("-p PowerShell".into()),
            })
        );
    }

    #[test]
    fn routes_bare_app_paths_and_lnk_shortcuts_to_shell_helper() {
        let bare = pin(Some("chrome.exe"), None, None);
        assert_eq!(
            decide_launch_plan(&bare, |_| false),
            Some(LaunchPlan::HelperShell {
                target: "chrome.exe".into(),
                args: None,
                cwd: None,
            })
        );

        let shortcut = pin(Some(r"C:\Users\admin\Desktop\MyApp.lnk"), None, None);
        assert_eq!(
            decide_launch_plan(&shortcut, |_| true),
            Some(LaunchPlan::HelperShell {
                target: r"C:\Users\admin\Desktop\MyApp.lnk".into(),
                args: None,
                cwd: Some(r"C:\Users\admin\Desktop".into()),
            })
        );
    }

    #[test]
    fn quote_win32_arg_escapes_quotes_and_trailing_backslashes() {
        assert_eq!(
            quote_win32_arg(r"C:\Program Files\App\"),
            r#""C:\Program Files\App\\""#
        );
        assert_eq!(
            quote_win32_arg(r#"foo "bar" baz"#),
            r#""foo \"bar\" baz""#
        );
    }

    #[test]
    fn parse_helper_args_round_trips_aumid_and_shell_commands() {
        let aumid_args: Vec<OsString> = vec![
            "ShanGui.exe".into(),
            FLAG_LAUNCH_AUMID.into(),
            "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App".into(),
        ];
        assert_eq!(
            parse_helper_args(&aumid_args),
            Some(HelperCommand::Aumid {
                aumid: "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App".into(),
                args: None,
            })
        );

        let shell_args: Vec<OsString> = vec![
            "ShanGui.exe".into(),
            FLAG_LAUNCH_SHELL.into(),
            r"C:\Tools\regedit.exe".into(),
            FLAG_CWD.into(),
            r"C:\Tools".into(),
            FLAG_ARGS.into(),
            "/m".into(),
        ];
        assert_eq!(
            parse_helper_args(&shell_args),
            Some(HelperCommand::Shell {
                target: r"C:\Tools\regedit.exe".into(),
                cwd: Some(r"C:\Tools".into()),
                args: Some("/m".into()),
            })
        );
    }

    #[test]
    fn fresh_user_environment_block_creates_and_destroys_cleanly() {
        let block = UserEnvBlock::create_current_user();
        assert!(block.is_some(), "current user env block should succeed");
    }
}

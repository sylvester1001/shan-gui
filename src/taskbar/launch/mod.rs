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

mod plan;
mod process;

use std::ffi::OsString;
use std::path::Path;

use windows::{
    Win32::{
        Foundation::{ERROR_ELEVATION_REQUIRED, WAIT_OBJECT_0},
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            Threading::{
                CREATE_DEFAULT_ERROR_MODE, DETACHED_PROCESS, GetExitCodeProcess,
                WaitForSingleObject,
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
    core::{PCWSTR, w},
};

use self::plan::{
    HelperCommand, LaunchPlan, PeSubsystem, build_helper_cmdline, decide_launch_plan,
    parse_helper_args, read_pe_subsystem,
};
pub(crate) use self::plan::{is_packaged_aumid, is_virtual_shell_aumid, split_relaunch_command};
use self::process::{create_process_isolated, current_process_has_console, spawn_direct_exe};
use crate::config::PinnedAppConfig;
use crate::win32::wstr::encode_wide;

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
            let direct_ok = if is_gui && current_process_has_console() {
                spawn_launch_helper(&HelperCommand::Exe {
                    exe: exe.clone(),
                    args: args.clone(),
                    cwd: cwd.clone(),
                })
            } else {
                match spawn_direct_exe(&exe, args.as_deref(), cwd.as_deref()) {
                    Ok(pid) => {
                        let _ = unsafe { AllowSetForegroundWindow(pid) };
                        true
                    }
                    Err(code) if code == ERROR_ELEVATION_REQUIRED.0 => {
                        // Target requires UAC elevation (740): hand off to isolated helper so
                        // ShellExecuteExW triggers the UAC prompt without loading Shell DLLs here.
                        spawn_launch_helper(&HelperCommand::Shell {
                            target: exe.clone(),
                            args: args.clone(),
                            cwd: cwd.clone(),
                        })
                    }
                    Err(code) => {
                        log::warn!("[pins] direct launch failed for {exe} (win32 error {code})");
                        false
                    }
                }
            };
            if !direct_ok {
                if let Some(aumid) = app.aumid.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    spawn_launch_helper(&HelperCommand::Aumid {
                        aumid: aumid.to_string(),
                        args,
                    });
                }
            }
        }
        LaunchPlan::HelperAumid { aumid, args } => {
            let ok = spawn_launch_helper(&HelperCommand::Aumid {
                aumid,
                args: args.clone(),
            });
            if !ok {
                if let Some(exe) = app
                    .exe_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let cwd = Path::new(exe)
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .and_then(|p| p.to_str())
                        .map(str::to_string);
                    spawn_launch_helper(&HelperCommand::Shell {
                        target: exe.to_string(),
                        args,
                        cwd,
                    });
                }
            }
        }
        LaunchPlan::HelperShell { target, args, cwd } => {
            spawn_launch_helper(&HelperCommand::Shell { target, args, cwd });
        }
    }
}

fn spawn_launch_helper(cmd: &HelperCommand) -> bool {
    let Ok(self_exe) = std::env::current_exe() else {
        log::warn!("[pins] cannot resolve current_exe for launch helper");
        return false;
    };
    let Some(self_exe_str) = self_exe.to_str() else {
        log::warn!("[pins] non-UTF-8 current_exe path");
        return false;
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
                if unsafe { GetExitCodeProcess(proc.handle, &mut exit_code) }.is_ok() {
                    if exit_code != 0 {
                        log::warn!("[pins] launch helper failed (exit {exit_code}) for {cmd:?}");
                        return false;
                    }
                    return true;
                }
            }
            true
        }
        Err(code) => {
            log::warn!("[pins] failed to spawn launch helper (win32 error {code})");
            false
        }
    }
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
                    let _com = crate::win32::com::ComGuard::sta();
                    shell_execute_sync(exe, args.as_deref(), cwd.as_deref())
                }
                Err(_) => false,
            }
        }
        HelperCommand::Aumid { aumid, args } => {
            let _com = crate::win32::com::ComGuard::sta();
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
            let _com = crate::win32::com::ComGuard::sta();
            shell_execute_sync(target, args.as_deref(), cwd.as_deref())
        }
    }
}

fn activate_packaged_aumid(aumid: &str, args: Option<&str>) -> windows::core::Result<u32> {
    let aumid_w = encode_wide(aumid);
    let args_w = args.map(encode_wide);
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
    let target_w = encode_wide(target);
    let args_w = args.map(encode_wide);
    let cwd_w = cwd.map(encode_wide);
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

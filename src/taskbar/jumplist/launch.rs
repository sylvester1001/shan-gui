//! PIDL cloning and background ShellExecute launcher for clicked Jump List targets.

use windows::{
    Win32::UI::{
        Shell::{
            Common::ITEMIDLIST, SEE_MASK_IDLIST, SHELLEXECUTEINFOW, ShellExecuteExW, ShellExecuteW,
        },
        WindowsAndMessaging::SW_SHOWNORMAL,
    },
    core::{PCWSTR, w},
};

use super::model::JumpLaunchTarget;
use crate::win32::{com::ComGuard, wstr::encode_wide};

/// Executes a clicked Jump List item without blocking the UI or spawning a console window.
pub fn launch_jump_target(target: &JumpLaunchTarget) {
    let target = target.clone();
    std::thread::Builder::new()
        .name("jumplist-launch".to_string())
        .spawn(move || {
            let _com = ComGuard::sta();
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

pub(super) fn clone_pidl_bytes(pidl: *const ITEMIDLIST) -> Option<Vec<u8>> {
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

//! Enumerates top-level windows that should appear as taskbar entries.

use std::collections::HashSet;

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, RECT},
        Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        System::Threading::GetCurrentProcessId,
        UI::WindowsAndMessaging::{
            EnumWindows, GW_OWNER, GWL_EXSTYLE, GetForegroundWindow, GetWindow, GetWindowLongPtrW,
            GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
            WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        },
    },
    core::BOOL,
};

use super::foreground::{last_external_fg, set_last_external_fg};
use super::icons::IconCache;
use super::model::TaskWindowItem;
use super::uac::is_uac_window;
use super::win_util::{get_window_class, get_window_title, is_own_process_window};

pub fn enumerate_taskbar_windows(
    self_ui_hwnd_raw: isize,
    cache: &mut IconCache,
) -> Vec<TaskWindowItem> {
    let self_pid = unsafe { GetCurrentProcessId() };
    let fg = unsafe { GetForegroundWindow() };

    if !fg.is_invalid() && !is_own_process_window(fg) {
        set_last_external_fg(fg.0 as isize);
    }

    // Only highlight a window as active if it is currently foreground, OR our own bar
    // momentarily took focus while clicking and the last external foreground points to it.
    let active_hwnd_raw = if !fg.is_invalid() && (fg.0 as isize) == self_ui_hwnd_raw {
        let last = last_external_fg();
        let last_hwnd = HWND(last as *mut _);
        if last != 0 && unsafe { IsWindow(Some(last_hwnd)) }.as_bool() {
            last
        } else {
            0
        }
    } else {
        fg.0 as isize
    };

    struct CollectCtx {
        self_pid: u32,
        found: Vec<(HWND, String, String)>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = unsafe { &mut *(lparam.0 as *mut CollectCtx) };
        if !is_taskbar_window(hwnd, ctx.self_pid) {
            return BOOL(1);
        }
        let title = get_window_title(hwnd);
        if title.is_empty() {
            return BOOL(1);
        }
        let class_name = get_window_class(hwnd);
        if is_ignored_shell_window(&class_name) {
            return BOOL(1);
        }
        ctx.found.push((hwnd, title, class_name));
        BOOL(1)
    }

    let mut ctx = CollectCtx {
        self_pid,
        found: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut _ as isize));
    }

    let live_set: HashSet<isize> = ctx.found.iter().map(|(h, _, _)| h.0 as isize).collect();

    ctx.found
        .into_iter()
        .map(|(hwnd, title, class_name)| {
            let hwnd_raw = hwnd.0 as isize;
            let is_minimized = unsafe { IsIconic(hwnd) }.as_bool();
            let is_active = hwnd_raw == active_hwnd_raw && !is_minimized;
            let (app_key, icon) = cache.resolve_app_key_and_icon(hwnd, &class_name, &live_set);
            let ident = cache.resolve_identity(hwnd, &class_name, &live_set);
            let is_uac = is_uac_window(ident.exe_path.as_deref(), &class_name, &title);
            TaskWindowItem {
                hwnd_raw,
                app_key,
                aumid: ident.aumid,
                exe_path: ident.exe_path,
                title,
                is_active,
                is_minimized,
                is_uac,
                icon,
            }
        })
        .collect()
}

/// A window the broker may act on: visible taskbar entry, non-empty title,
/// not this process, and not a shell desktop window.
pub(crate) fn is_valid_task_window(hwnd: HWND, self_pid: u32) -> bool {
    if !is_taskbar_window(hwnd, self_pid) {
        return false;
    }
    if get_window_title(hwnd).is_empty() {
        return false;
    }
    !is_ignored_shell_window(&get_window_class(hwnd))
}

fn is_taskbar_window(hwnd: HWND, self_pid: u32) -> bool {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return false;
        }

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == self_pid {
            return false;
        }

        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 || (ex_style & WS_EX_NOACTIVATE.0) != 0 {
            return false;
        }

        let has_owner = GetWindow(hwnd, GW_OWNER)
            .map(|h| !h.is_invalid())
            .unwrap_or(false);
        if has_owner && (ex_style & WS_EX_APPWINDOW.0) == 0 {
            return false;
        }

        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return false;
        }

        // Minimized windows may report degenerate rects; only filter zero-size visible ones.
        let mut rc = RECT::default();
        if !IsIconic(hwnd).as_bool()
            && GetWindowRect(hwnd, &mut rc).is_ok()
            && ((rc.right - rc.left) <= 0 || (rc.bottom - rc.top) <= 0)
        {
            return false;
        }

        true
    }
}

fn is_ignored_shell_window(class_name: &str) -> bool {
    matches!(
        class_name,
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Progman"
            | "WorkerW"
            | "Windows.UI.Core.CoreWindow"
            | "ApplicationManager_ImmersiveShellWindow"
            | "TopLevelWindowForOverflowXamlIsland"
    )
}

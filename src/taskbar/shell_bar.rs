use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU64, Ordering};
use std::time::Duration;

use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, RECT, WPARAM},
        System::SystemInformation::GetTickCount64,
        UI::WindowsAndMessaging::{
            EnumWindows, FindWindowW, GWL_EXSTYLE, GetClassNameW, GetLayeredWindowAttributes,
            GetWindowLongPtrW, GetWindowThreadProcessId, IsWindowVisible, LWA_ALPHA,
            SPI_GETWORKAREA, SPI_SETWORKAREA, SW_HIDE, SW_SHOWNA, SWP_FRAMECHANGED,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendNotifyMessageW, SetLayeredWindowAttributes,
            SetWindowLongPtrW, SetWindowPos, ShowWindow, SystemParametersInfoW, WM_SETTINGCHANGE,
            WS_EX_LAYERED, WS_EX_TRANSPARENT,
        },
    },
    core::{BOOL, w},
};

use crate::layout::PhysRect;

static LAST_RENOTIFY_TICK: AtomicU64 = AtomicU64::new(0);
static ORIG_TRAY_EXSTYLE_VALID: AtomicBool = AtomicBool::new(false);
static ORIG_TRAY_EXSTYLE: AtomicIsize = AtomicIsize::new(0);

static TAKEOVER_ACTIVE: AtomicBool = AtomicBool::new(false);
static GUARD_THREAD_RUNNING: AtomicBool = AtomicBool::new(false);
static ORIG_WA_VALID: AtomicBool = AtomicBool::new(false);
static ORIG_WA_L: AtomicI32 = AtomicI32::new(0);
static ORIG_WA_T: AtomicI32 = AtomicI32::new(0);
static ORIG_WA_R: AtomicI32 = AtomicI32::new(0);
static ORIG_WA_B: AtomicI32 = AtomicI32::new(0);
static TARGET_WA_L: AtomicI32 = AtomicI32::new(0);
static TARGET_WA_T: AtomicI32 = AtomicI32::new(0);
static TARGET_WA_R: AtomicI32 = AtomicI32::new(0);
static TARGET_WA_B: AtomicI32 = AtomicI32::new(0);
static HOOKS_INSTALLED: AtomicBool = AtomicBool::new(false);

pub struct ShellTakeoverGuard;

impl Drop for ShellTakeoverGuard {
    fn drop(&mut self) {
        restore_native_taskbar();
    }
}

pub fn install_restore_hooks() {
    if HOOKS_INSTALLED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_native_taskbar();
        prev_hook(info);
    }));

    unsafe {
        let _ = windows::Win32::System::Console::SetConsoleCtrlHandler(
            Some(console_ctrl_handler),
            true,
        );
    }
}

unsafe extern "system" fn console_ctrl_handler(_ctrl_type: u32) -> BOOL {
    restore_native_taskbar();
    // Return FALSE so default handler terminates the process after restoration.
    BOOL(0)
}

pub fn takeover_bottom_taskbar(target_workarea: PhysRect) {
    if std::env::var_os("SHAN_GUI_NO_SHELL_TAKEOVER").is_some() {
        return;
    }

    install_restore_hooks();

    TARGET_WA_L.store(target_workarea.left, Ordering::Relaxed);
    TARGET_WA_T.store(target_workarea.top, Ordering::Relaxed);
    TARGET_WA_R.store(target_workarea.right, Ordering::Relaxed);
    TARGET_WA_B.store(target_workarea.bottom, Ordering::Relaxed);

    unsafe {
        if !ORIG_WA_VALID.load(Ordering::Acquire) {
            let mut orig = RECT::default();
            if SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                Some(&mut orig as *mut _ as *mut _),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
            .is_ok()
            {
                ORIG_WA_L.store(orig.left, Ordering::Relaxed);
                ORIG_WA_T.store(orig.top, Ordering::Relaxed);
                ORIG_WA_R.store(orig.right, Ordering::Relaxed);
                ORIG_WA_B.store(orig.bottom, Ordering::Relaxed);
                ORIG_WA_VALID.store(true, Ordering::Release);
            }
        }

        hide_native_taskbar_windows();
        apply_workarea_quiet(target_workarea);
        TAKEOVER_ACTIVE.store(true, Ordering::Release);
    }

    // Asynchronously notify existing non-tray windows once so maximized apps adjust.
    spawn_workarea_notify("takeover");
    crate::taskbar::flyout::lift_start_menu_if_needed(target_workarea.bottom);

    spawn_takeover_guard_thread();
}

/// Bottom edge of our reserved work area (== bar top minus gap) while takeover is active.
pub fn target_workarea_bottom() -> Option<i32> {
    TAKEOVER_ACTIVE
        .load(Ordering::Acquire)
        .then(|| TARGET_WA_B.load(Ordering::Relaxed))
}

pub fn is_takeover_active() -> bool {
    TAKEOVER_ACTIVE.load(Ordering::Acquire)
}

pub fn toggle_takeover(target_workarea: Option<PhysRect>) {
    if is_takeover_active() {
        restore_native_taskbar();
    } else if let Some(wa) = target_workarea {
        takeover_bottom_taskbar(wa);
    }
}

fn spawn_workarea_notify(reason: &'static str) {
    std::thread::Builder::new()
        .name("workarea-notify".into())
        .spawn(move || {
            notify_workarea_changed_except_tray(reason);
        })
        .ok();
}

fn spawn_takeover_guard_thread() {
    if GUARD_THREAD_RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    std::thread::Builder::new()
        .name("shell-takeover-guard".into())
        .spawn(|| {
            let mut ticks: u32 = 0;
            while TAKEOVER_ACTIVE.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(12));
                if !TAKEOVER_ACTIVE.load(Ordering::Acquire) {
                    break;
                }
                let target = PhysRect {
                    left: TARGET_WA_L.load(Ordering::Relaxed),
                    top: TARGET_WA_T.load(Ordering::Relaxed),
                    right: TARGET_WA_R.load(Ordering::Relaxed),
                    bottom: TARGET_WA_B.load(Ordering::Relaxed),
                };
                crate::taskbar::flyout::fast_lift_cached_flyouts(target.bottom);
                if ticks % 80 == 0 {
                    crate::taskbar::flyout::lift_start_menu_if_needed(target.bottom);
                    ensure_takeover_active_quiet(target);
                }
                ticks = ticks.wrapping_add(1);
            }
            GUARD_THREAD_RUNNING.store(false, Ordering::Release);
        })
        .ok();
}

fn ensure_takeover_active_quiet(target_workarea: PhysRect) {
    if !TAKEOVER_ACTIVE.load(Ordering::Acquire)
        || crate::taskbar::fullscreen::is_fullscreen_hidden()
    {
        return;
    }

    unsafe {
        hide_native_taskbar_windows();

        let mut cur = RECT::default();
        if SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut cur as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
            && (cur.bottom != target_workarea.bottom
                || cur.top != target_workarea.top
                || cur.left != target_workarea.left
                || cur.right != target_workarea.right)
        {
            log::warn!(
                "Work area drifted to ({},{},{},{}); re-applying ({},{},{},{})",
                cur.left,
                cur.top,
                cur.right,
                cur.bottom,
                target_workarea.left,
                target_workarea.top,
                target_workarea.right,
                target_workarea.bottom
            );
            apply_workarea_quiet(target_workarea);

            // Re-sync Explorer's cached work area, but rate-limit so that if something in
            // Explorer keeps resetting it we never fall back into a notify/reset ping-pong.
            let now = GetTickCount64();
            let last = LAST_RENOTIFY_TICK.load(Ordering::Relaxed);
            if now.saturating_sub(last) >= 10_000 {
                LAST_RENOTIFY_TICK.store(now, Ordering::Relaxed);
                spawn_workarea_notify("drift");
            }
        }
    }
}

pub fn restore_native_taskbar() {
    crate::taskbar::fullscreen::set_fullscreen_hidden(false);
    if TAKEOVER_ACTIVE
        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    crate::taskbar::flyout::restore_start_menu_position();

    unsafe {
        if let Ok(tray) = FindWindowW(w!("Shell_TrayWnd"), None) {
            if !tray.is_invalid() {
                let _ = SetLayeredWindowAttributes(tray, COLORREF(0), 255, LWA_ALPHA);
                if ORIG_TRAY_EXSTYLE_VALID.swap(false, Ordering::AcqRel) {
                    SetWindowLongPtrW(tray, GWL_EXSTYLE, ORIG_TRAY_EXSTYLE.load(Ordering::Relaxed));
                } else {
                    let cur_ex = GetWindowLongPtrW(tray, GWL_EXSTYLE);
                    let cleaned = cur_ex & !(WS_EX_TRANSPARENT.0 as isize);
                    SetWindowLongPtrW(tray, GWL_EXSTYLE, cleaned);
                }
                let _ = SetWindowPos(
                    tray,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
                let _ = ShowWindow(tray, SW_SHOWNA);
            }
        }
        if let Ok(sys_tray) = FindWindowW(w!("System_TrayWnd"), None) {
            if !sys_tray.is_invalid() {
                let _ = ShowWindow(sys_tray, SW_SHOWNA);
            }
        }

        if ORIG_WA_VALID.load(Ordering::Acquire) {
            let orig = PhysRect {
                left: ORIG_WA_L.load(Ordering::Relaxed),
                top: ORIG_WA_T.load(Ordering::Relaxed),
                right: ORIG_WA_R.load(Ordering::Relaxed),
                bottom: ORIG_WA_B.load(Ordering::Relaxed),
            };
            apply_workarea_quiet(orig);
            let _ = SendNotifyMessageW(
                HWND(-1isize as *mut _), // HWND_BROADCAST
                WM_SETTINGCHANGE,
                WPARAM(SPI_SETWORKAREA.0 as usize),
                LPARAM(0),
            );
        }
    }
}

/// Immediately re-asserts `Shell_TrayWnd` transparency when returning from fullscreen so
/// Explorer cannot flash the native taskbar underneath our transparent bar.
pub fn ensure_tray_hidden_on_resume() {
    if !TAKEOVER_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    unsafe {
        hide_native_taskbar_windows();
    }
}

/// Option A tray-probe experiment: keep `Shell_TrayWnd` logically visible (`SW_SHOWNA`) with
/// `WS_EX_LAYERED` (alpha=0) + `WS_EX_TRANSPARENT` so clicks pass through while UIA keeps
/// the Windows 11 XAML system tray tree alive.
unsafe fn hide_native_taskbar_windows() {
    unsafe {
        if let Ok(tray) = FindWindowW(w!("Shell_TrayWnd"), None) {
            if !tray.is_invalid() {
                let cur_ex = GetWindowLongPtrW(tray, GWL_EXSTYLE);
                let mask = (WS_EX_LAYERED | WS_EX_TRANSPARENT).0 as isize;
                if (cur_ex & (WS_EX_TRANSPARENT.0 as isize)) == 0
                    && ORIG_TRAY_EXSTYLE_VALID
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    ORIG_TRAY_EXSTYLE.store(cur_ex, Ordering::Relaxed);
                }
                let mut alpha: u8 = 255;
                let got_alpha =
                    GetLayeredWindowAttributes(tray, None, Some(&mut alpha), None).is_ok();
                if (cur_ex & mask) != mask || !got_alpha || alpha != 0 {
                    SetWindowLongPtrW(tray, GWL_EXSTYLE, cur_ex | mask);
                    let lwa = SetLayeredWindowAttributes(tray, COLORREF(0), 0, LWA_ALPHA);
                    log::info!(
                        "Applied transparent Option A to Shell_TrayWnd (ex=0x{:X} -> 0x{:X}, lwa={:?})",
                        cur_ex,
                        cur_ex | mask,
                        lwa
                    );
                }
                if !IsWindowVisible(tray).as_bool() {
                    let _ = ShowWindow(tray, SW_SHOWNA);
                }
            }
        }
        if let Ok(sys_tray) = FindWindowW(w!("System_TrayWnd"), None) {
            if !sys_tray.is_invalid() && IsWindowVisible(sys_tray).as_bool() {
                let _ = ShowWindow(sys_tray, SW_HIDE);
            }
        }
    }
}

/// Updates the kernel desktop work-area rectangle without synchronous `SPIF_SENDCHANGE`.
/// Avoiding `HWND_BROADCAST` prevents both UI/OS input hangs and `Shell_TrayWnd` from
/// immediately resetting `SPI_SETWORKAREA` back to the native 48px taskbar height.
unsafe fn apply_workarea_quiet(area: PhysRect) {
    let mut rc = RECT {
        left: area.left,
        top: area.top,
        right: area.right,
        bottom: area.bottom,
    };
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_SETWORKAREA,
            0,
            Some(&mut rc as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
}

struct NotifyStats {
    total: u32,
    explorer: u32,
    explorer_pid: u32,
}

fn notify_workarea_changed_except_tray(reason: &str) {
    unsafe {
        let mut explorer_pid: u32 = 0;
        if let Ok(tray) = FindWindowW(w!("Shell_TrayWnd"), None) {
            if !tray.is_invalid() {
                GetWindowThreadProcessId(tray, Some(&mut explorer_pid));
            }
        }
        let mut stats = NotifyStats {
            total: 0,
            explorer: 0,
            explorer_pid,
        };
        let _ = EnumWindows(
            Some(enum_notify_proc),
            LPARAM(&mut stats as *mut NotifyStats as isize),
        );
        log::info!(
            "Work-area change notified ({reason}): {} windows, {} in explorer.exe (tray excluded)",
            stats.total,
            stats.explorer
        );
    }
}

unsafe extern "system" fn enum_notify_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let stats = unsafe { &mut *(lparam.0 as *mut NotifyStats) };
    unsafe {
        let mut class_buf = [0u16; 64];
        let len = GetClassNameW(hwnd, &mut class_buf);
        if len > 0 {
            let class_name = String::from_utf16_lossy(&class_buf[..len as usize]);
            // Only the native tray windows recompute & reset the work area on this message.
            if matches!(
                class_name.as_str(),
                "Shell_TrayWnd" | "System_TrayWnd" | "Shell_SecondaryTrayWnd"
            ) {
                return BOOL(1);
            }
        }

        let mut hwnd_pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut hwnd_pid));
        if stats.explorer_pid != 0 && hwnd_pid == stats.explorer_pid {
            stats.explorer += 1;
        }
        stats.total += 1;

        let _ = SendNotifyMessageW(
            hwnd,
            WM_SETTINGCHANGE,
            WPARAM(SPI_SETWORKAREA.0 as usize),
            LPARAM(0),
        );
    }
    BOOL(1)
}

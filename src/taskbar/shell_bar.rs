use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::time::Duration;

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, RECT, WPARAM},
        System::SystemInformation::GetTickCount64,
        UI::WindowsAndMessaging::{
            EnumWindows, FindWindowW, GetClassNameW, GetWindowThreadProcessId, IsWindowVisible,
            SPI_GETWORKAREA, SPI_SETWORKAREA, SW_HIDE, SW_SHOWNA,
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendNotifyMessageW, ShowWindow,
            SystemParametersInfoW, WM_SETTINGCHANGE,
        },
    },
    core::{BOOL, w},
};

use crate::layout::PhysRect;

static LAST_RENOTIFY_TICK: AtomicU64 = AtomicU64::new(0);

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
    if std::env::var_os("TEST_BAR_NO_SHELL_TAKEOVER").is_some() {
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
                std::thread::sleep(Duration::from_millis(200));
                if !TAKEOVER_ACTIVE.load(Ordering::Acquire) {
                    break;
                }
                let target = PhysRect {
                    left: TARGET_WA_L.load(Ordering::Relaxed),
                    top: TARGET_WA_T.load(Ordering::Relaxed),
                    right: TARGET_WA_R.load(Ordering::Relaxed),
                    bottom: TARGET_WA_B.load(Ordering::Relaxed),
                };
                crate::taskbar::flyout::lift_start_menu_if_needed(target.bottom);
                if ticks % 5 == 0 {
                    ensure_takeover_active_quiet(target);
                }
                ticks = ticks.wrapping_add(1);
            }
            GUARD_THREAD_RUNNING.store(false, Ordering::Release);
        })
        .ok();
}

fn ensure_takeover_active_quiet(target_workarea: PhysRect) {
    if !TAKEOVER_ACTIVE.load(Ordering::Acquire) {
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

unsafe fn hide_native_taskbar_windows() {
    unsafe {
        if let Ok(tray) = FindWindowW(w!("Shell_TrayWnd"), None) {
            if !tray.is_invalid() && IsWindowVisible(tray).as_bool() {
                let _ = ShowWindow(tray, SW_HIDE);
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

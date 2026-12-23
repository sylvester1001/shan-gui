use anyhow::{Context, Result};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::{
            LibraryLoader::GetModuleHandleW,
            RemoteDesktop::{
                NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
                WTSUnRegisterSessionNotification,
            },
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND,
            PBT_APMSUSPEND, RegisterClassW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SetWindowPos, WM_DISPLAYCHANGE, WM_POWERBROADCAST, WM_WTSSESSION_CHANGE,
            WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
            WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
            WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT, WTS_REMOTE_CONNECT, WTS_REMOTE_DISCONNECT,
            WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
        },
    },
    core::{PCWSTR, w},
};

use crate::layout::PhysRect;

unsafe extern "system" fn glass_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_WTSSESSION_CHANGE => match wparam.0 as u32 {
            WTS_SESSION_LOCK | WTS_CONSOLE_DISCONNECT | WTS_REMOTE_DISCONNECT => {
                crate::taskbar::preview::hide_now();
                super::control::notify_session_lock();
            }
            WTS_SESSION_UNLOCK | WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT => {
                super::control::notify_session_unlock();
                crate::layout::notify_display_topology_changed();
            }
            _ => {}
        },
        WM_POWERBROADCAST => match wparam.0 as u32 {
            PBT_APMSUSPEND => {
                crate::taskbar::preview::hide_now();
                super::control::notify_session_lock();
            }
            PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                super::control::notify_session_unlock();
                crate::layout::notify_display_topology_changed();
            }
            _ => {}
        },
        WM_DISPLAYCHANGE => {
            super::control::notify_desktop_switch();
            crate::layout::notify_display_topology_changed();
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

pub fn unregister_session_notification(hwnd: HWND) {
    unsafe {
        let _ = WTSUnRegisterSessionNotification(hwnd);
    }
}

pub fn create_glass_window(rect: PhysRect, ui_hwnd: HWND) -> Result<HWND> {
    unsafe {
        let h_inst = GetModuleHandleW(None).context("GetModuleHandleW failed")?;
        let class_name = w!("LiquidGlassLayerWindow");

        let wc = WNDCLASSW {
            lpfnWndProc: Some(glass_wndproc),
            hInstance: h_inst.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);

        // WS_EX_LAYERED is required alongside WS_EX_TRANSPARENT so Windows passes
        // mouse hits through the shadow margin to windows belonging to other processes.
        let ex_style = WS_EX_TOPMOST
            | WS_EX_TOOLWINDOW
            | WS_EX_NOACTIVATE
            | WS_EX_NOREDIRECTIONBITMAP
            | WS_EX_LAYERED
            | WS_EX_TRANSPARENT;

        let hwnd = CreateWindowExW(
            ex_style,
            class_name,
            w!("LiquidGlassBackdrop"),
            WS_POPUP | WS_VISIBLE,
            rect.left,
            rect.top,
            rect.width(),
            rect.height(),
            None,
            None,
            Some(h_inst.into()),
            None,
        )
        .context("CreateWindowExW for glass window failed")?;

        crate::win32::dwm::disable_dwm_frame(hwnd);
        // Register & immediately cloak if the bar is awaiting its synchronized startup reveal
        // so the glass window never flashes blank before its first real WGC frame is presented.
        crate::taskbar::fullscreen::register_glass_hwnd(hwnd.0 as isize);

        // Capture exclusion is applied by the active backend. WGC leaves this at
        // WDA_NONE; Desktop Duplication sets WDA_EXCLUDEFROMCAPTURE before it acquires.
        crate::bar_windows::register_bar_hwnd(hwnd.0 as isize);

        // Place glass_hwnd immediately below ui_hwnd in Z-order
        let _ = SetWindowPos(
            hwnd,
            Some(ui_hwnd),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );

        if let Err(err) = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) {
            log::warn!("WTSRegisterSessionNotification failed: {err:?}");
        }

        Ok(hwnd)
    }
}

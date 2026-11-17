use gpui::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

#[cfg(target_os = "windows")]
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::{
        Dwm::{
            DWMNCRP_DISABLED, DWMWCP_DONOTROUND, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE,
            DWMWA_NCRENDERING_POLICY, DWMWA_WINDOW_CORNER_PREFERENCE, DwmSetWindowAttribute,
        },
        Gdi::{ClientToScreen, CreateRoundRectRgn, DeleteObject, SetWindowRgn},
    },
    UI::{
        Shell::{DefSubclassProc, SetWindowSubclass},
        WindowsAndMessaging::{
            GWL_EXSTYLE, GetClientRect, GetWindowLongPtrW, GetWindowRect, HWND_TOPMOST,
            SWP_FRAMECHANGED, SWP_NOACTIVATE, SetWindowDisplayAffinity, SetWindowLongPtrW,
            SetWindowPos, WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WM_MOUSEMOVE, WS_EX_TOOLWINDOW,
            WS_EX_TOPMOST,
        },
    },
};

use crate::layout::PhysRect;

#[cfg(target_os = "windows")]
const WM_ACTIVATE: u32 = 0x0006;
#[cfg(target_os = "windows")]
const WM_MOUSELEAVE: u32 = 0x02A3;

#[cfg(target_os = "windows")]
pub fn hwnd_from_gpui_window(window: &Window) -> Option<HWND> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return None;
    };
    Some(HWND(win32.hwnd.get() as *mut core::ffi::c_void))
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn ui_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid: usize,
    _ref_data: usize,
) -> LRESULT {
    match msg {
        WM_ACTIVATE => {
            // Capture the previously active external window before our bar took focus.
            if (wparam.0 & 0xFFFF) != 0 && lparam.0 != 0 {
                crate::taskbar::win_list::record_external_foreground(lparam.0);
            }
        }
        WM_MOUSELEAVE => {
            // GPUI Windows backend does not move mouse_position offscreen on WM_MOUSELEAVE;
            // send an offscreen WM_MOUSEMOVE so button hover states reset cleanly.
            let offscreen =
                LPARAM(((-4000i16 as u16 as usize) | ((-4000i16 as u16 as usize) << 16)) as isize);
            unsafe {
                let _ = DefSubclassProc(hwnd, WM_MOUSEMOVE, WPARAM(0), offscreen);
            }
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Configures the GPUI UI window as a topmost, Alt-Tab-hidden overlay,
/// excludes it from desktop capture, and aligns its client area to `bar_phys`.
/// Must be called outside any active `RefCell<App>` borrow (e.g. from `foreground_executor`).
#[cfg(target_os = "windows")]
pub fn configure_ui_hwnd(hwnd_raw: isize, bar_phys: PhysRect, corner_radius_phys: i32) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);

    unsafe {
        let ex_style = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        let new_ex = ex_style | WS_EX_TOPMOST | WS_EX_TOOLWINDOW;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex.0 as isize);

        // Disable Windows 11 DWM outer rectangular frame/border/rounding
        let policy = DWMNCRP_DISABLED;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY,
            &policy as *const _ as *const _,
            std::mem::size_of_val(&policy) as u32,
        );
        let border_none = DWMWA_COLOR_NONE;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &border_none as *const _ as *const _,
            std::mem::size_of_val(&border_none) as u32,
        );
        let no_round = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &no_round as *const _ as *const _,
            std::mem::size_of_val(&no_round) as u32,
        );

        // Exclude from capture (required for Stage 2+ DXGI Desktop Duplication)
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);

        // Align exact Client Area to bar_phys (compensating for any GPUI WM_NCCALCSIZE insets)
        let mut win_rect = RECT::default();
        let mut client_rect = RECT::default();
        let _ = GetWindowRect(hwnd, &mut win_rect);
        let _ = GetClientRect(hwnd, &mut client_rect);
        let mut client_tl = POINT { x: 0, y: 0 };
        let _ = ClientToScreen(hwnd, &mut client_tl);

        let ox = client_tl.x - win_rect.left;
        let oy = client_tl.y - win_rect.top;
        let border_w = (win_rect.right - win_rect.left) - (client_rect.right - client_rect.left);
        let border_h = (win_rect.bottom - win_rect.top) - (client_rect.bottom - client_rect.top);

        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            bar_phys.left - ox,
            bar_phys.top - oy,
            bar_phys.width() + border_w,
            bar_phys.height() + border_h,
            SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );

        // Clip GPUI's outer WM_NCCALCSIZE resize frame and rounded corners outside the bar pill
        // so clicks right above/around the visible bar pass cleanly to underlying apps.
        let diam = (corner_radius_phys.max(0) * 2).max(1);
        let rgn = CreateRoundRectRgn(
            ox,
            oy,
            ox + bar_phys.width() + 1,
            oy + bar_phys.height() + 1,
            diam,
            diam,
        );
        if !rgn.is_invalid() && SetWindowRgn(hwnd, Some(rgn), true) == 0 {
            let _ = DeleteObject(rgn.into());
        }

        let _ = SetWindowSubclass(hwnd, Some(ui_subclass_proc), 3001, 0);
    }
}

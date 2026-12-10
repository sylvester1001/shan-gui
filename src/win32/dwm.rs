//! Desktop Window Manager (DWM) attribute helpers.

use windows::{
    Win32::{
        Foundation::HWND,
        Graphics::Dwm::{
            DWMNCRP_DISABLED, DWMWA_BORDER_COLOR, DWMWA_CLOAK, DWMWA_CLOAKED, DWMWA_COLOR_NONE,
            DWMWA_NCRENDERING_POLICY, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
            DwmGetWindowAttribute, DwmSetWindowAttribute,
        },
        UI::WindowsAndMessaging::IsWindow,
    },
    core::BOOL,
};

/// Disables Windows 11 DWM non-client rendering, border color, and automatic rounding
/// on a custom frameless overlay window.
pub fn disable_dwm_frame(hwnd: HWND) {
    unsafe {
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
    }
}

/// Cloaks or uncloaks a window at the DWM compositor level without `SW_HIDE`/`SW_SHOW`
/// or cross-thread `WndProc` re-entrancy (`RefCell` safe).
pub fn set_window_cloaked(hwnd_raw: isize, cloaked: bool) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    let val = BOOL::from(cloaked);
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_CLOAK,
                &val as *const _ as *const _,
                std::mem::size_of_val(&val) as u32,
            );
        }
    }
}

/// Returns true when DWM reports `hwnd` as cloaked (e.g. inactive UWP/shell hosts).
pub fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
    }
}

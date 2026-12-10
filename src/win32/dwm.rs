//! Desktop Window Manager (DWM) attribute helpers.

use windows::{
    Win32::{
        Foundation::HWND,
        Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute},
        UI::WindowsAndMessaging::IsWindow,
    },
    core::BOOL,
};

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

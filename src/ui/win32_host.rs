//! Win32 subclassing and HWND framing for the GPUI bar window (`ui_hwnd`).

use std::sync::OnceLock;

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{ClientToScreen, CreateRectRgn, DeleteObject, SetWindowRgn},
        UI::{
            Shell::{DefSubclassProc, SetWindowSubclass},
            WindowsAndMessaging::{
                GWL_EXSTYLE, GetClientRect, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect,
                HTTRANSPARENT, HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOPMOST, IsWindow, MA_NOACTIVATE,
                PostMessageW, RegisterWindowMessageW, SWP_FRAMECHANGED, SWP_NOACTIVATE,
                SetWindowLongPtrW, SetWindowPos, WINDOW_EX_STYLE, WM_ENDSESSION, WM_LBUTTONDOWN,
                WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCHITTEST, WM_NCRBUTTONUP, WM_RBUTTONUP,
                WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
            },
        },
    },
    core::w,
};

use crate::{
    bar_windows::register_bar_hwnd,
    layout::PhysRect,
    taskbar::shell::flyout::capture_shell_flyout_before_dismiss,
    win32::{
        dwm::disable_dwm_frame,
        window::{has_topmost_style, set_window_zorder},
    },
};

const WM_ACTIVATE: u32 = 0x0006;
const WM_MOUSELEAVE: u32 = 0x02A3;

fn taskbar_created_msg() -> u32 {
    static MSG: OnceLock<u32> = OnceLock::new();
    *MSG.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) })
}

fn sync_bar_and_glass_zorder(hwnd: HWND) {
    let phase = crate::taskbar::fullscreen::yield_phase();
    apply_ui_fullscreen_zorder(hwnd, phase);
    let glass_raw = crate::taskbar::fullscreen::glass_hwnd_raw();
    if glass_raw != 0 {
        let glass_hwnd = HWND(glass_raw as *mut core::ffi::c_void);
        unsafe {
            if IsWindow(Some(glass_hwnd)).as_bool() {
                let _ = PostMessageW(
                    Some(glass_hwnd),
                    crate::taskbar::fullscreen::WM_APP_FULLSCREEN_SYNC,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

unsafe extern "system" fn ui_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid: usize,
    _ref_data: usize,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => {
            let sx = (lparam.0 & 0xffff) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
            if let Some(glass_top) = crate::glass::bridge::bar_glass_top_phys() {
                if sy < glass_top {
                    let hit_overflow = crate::glass::bridge::bar_overflow_hit_rect_phys()
                        .is_some_and(|r| {
                            sx >= r.left && sx < r.right && sy >= r.top && sy < r.bottom
                        });
                    if !hit_overflow {
                        return LRESULT(HTTRANSPARENT as isize);
                    }
                    return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
                }
            }
            if let Some((left, right)) = crate::glass::bridge::bar_hit_span_phys() {
                if sx < left || sx >= right {
                    return LRESULT(HTTRANSPARENT as isize);
                }
            }
        }
        WM_MOUSEACTIVATE => {
            // Only left-clicks on Start/Search/Quick Settings need pre-dismiss flyout capture;
            // skipping right-clicks prevents unnecessary desktop window scans on context menus.
            let trigger_msg = ((lparam.0 >> 16) as u16) as u32;
            if trigger_msg == WM_LBUTTONDOWN {
                capture_shell_flyout_before_dismiss();
            }
            return LRESULT(MA_NOACTIVATE as isize);
        }
        WM_RBUTTONUP | WM_NCRBUTTONUP => {
            crate::diag::trace("win32", || {
                let x = (lparam.0 as u32 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 as u32 >> 16) & 0xFFFF) as i16 as i32;
                let kind = if msg == WM_RBUTTONUP {
                    "WM_RBUTTONUP"
                } else {
                    "WM_NCRBUTTONUP"
                };
                format!(
                    "{kind} pt=({x},{y}) fg={:#x} fs_hidden={}",
                    unsafe { GetForegroundWindow().0 as isize },
                    crate::taskbar::fullscreen::is_fullscreen_hidden()
                )
            });
        }
        WM_ACTIVATE => {
            // Capture the previously active external window before our bar took focus.
            if (wparam.0 & 0xFFFF) != 0 && lparam.0 != 0 {
                crate::taskbar::tasks::record_external_foreground(lparam.0);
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
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                crate::taskbar::shell::shell_bar::restore_native_taskbar();
            }
        }
        m if m == crate::taskbar::fullscreen::WM_APP_FULLSCREEN_SYNC => {
            // Read live authoritative phase instead of queued message params so rapid
            // fullscreen / Alt+Tab transitions can never apply a stale Z-order.
            sync_bar_and_glass_zorder(hwnd);
            return LRESULT(0);
        }
        m if m != 0 && m == taskbar_created_msg() => {
            if crate::taskbar::shell::shell_bar::handle_explorer_recreated() {
                sync_bar_and_glass_zorder(hwnd);
            }
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Configures the GPUI UI window as a topmost, non-activating, Alt-Tab-hidden overlay,
/// excludes it from desktop capture, and aligns its client area to `ui_phys` (which extends
/// above `bar_phys` by the transparent magnification overflow headroom).
/// Must be called outside any active `RefCell<App>` borrow (e.g. from `foreground_executor`).
pub(super) fn configure_ui_hwnd(hwnd_raw: isize, ui_phys: PhysRect, bar_phys: PhysRect) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    crate::glass::bridge::set_bar_glass_top_phys(bar_phys.top);

    unsafe {
        let ex_style = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        let new_ex = ex_style | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex.0 as isize);

        disable_dwm_frame(hwnd);

        // Capture exclusion is chosen later. WGC keeps WDA_NONE so screenshots show
        // the bar. Desktop Duplication sets WDA_EXCLUDEFROMCAPTURE before DuplicateOutput.
        register_bar_hwnd(hwnd_raw);

        // Align exact Client Area to ui_phys (compensating for any GPUI WM_NCCALCSIZE insets)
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
            ui_phys.left - ox,
            ui_phys.top - oy,
            ui_phys.width() + border_w,
            ui_phys.height() + border_h,
            SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );

        // Clip only GPUI's outer WM_NCCALCSIZE resize frame; keep the full `ui_phys` client rect
        // unclipped at the top so magnified icons can protrude above the 60dp glass rim while
        // `WM_NCHITTEST` passes clicks through everywhere outside the active pill / icon heads.
        let rgn = CreateRectRgn(ox, oy, ox + ui_phys.width(), oy + ui_phys.height());
        if !rgn.is_invalid() && SetWindowRgn(hwnd, Some(rgn), true) == 0 {
            let _ = DeleteObject(rgn.into());
        }

        let _ = SetWindowSubclass(hwnd, Some(ui_subclass_proc), 3001, 0);
    }
}

/// Places `ui_hwnd` behind the active fullscreen window or back on `HWND_TOPMOST`.
fn apply_ui_fullscreen_zorder(hwnd: HWND, phase: crate::taskbar::fullscreen::YieldPhase) {
    unsafe {
        match phase {
            crate::taskbar::fullscreen::YieldPhase::Yielded { fg_hwnd, .. } => {
                set_window_zorder(hwnd, HWND_NOTOPMOST);
                if fg_hwnd != 0 {
                    let fg = HWND(fg_hwnd as *mut core::ffi::c_void);
                    if IsWindow(Some(fg)).as_bool() && !has_topmost_style(fg) {
                        set_window_zorder(hwnd, fg);
                    }
                } else {
                    set_window_zorder(hwnd, HWND_BOTTOM);
                }
            }
            crate::taskbar::fullscreen::YieldPhase::Visible
            | crate::taskbar::fullscreen::YieldPhase::PendingUncloak => {
                set_window_zorder(hwnd, HWND_TOPMOST);
                crate::taskbar::shell::shell_bar::ensure_tray_hidden_on_resume();
            }
        }
    }
}

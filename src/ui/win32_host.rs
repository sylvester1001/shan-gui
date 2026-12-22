//! Win32 subclassing and HWND framing for the GPUI bar window (`ui_hwnd`).

use std::sync::{Mutex, OnceLock};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            ClientToScreen, CombineRgn, CreateRectRgn, DeleteObject, RGN_OR, SetWindowRgn,
        },
        UI::{
            Shell::{DefSubclassProc, SetWindowSubclass},
            WindowsAndMessaging::{
                GWL_EXSTYLE, GetClientRect, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect,
                HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOPMOST, IsWindow, MA_NOACTIVATE, PostMessageW,
                RegisterWindowMessageW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SetWindowLongPtrW,
                SetWindowPos, WINDOW_EX_STYLE, WM_ENDSESSION, WM_LBUTTONDOWN, WM_MOUSEACTIVATE,
                WM_MOUSEMOVE, WM_NCRBUTTONUP, WM_RBUTTONUP, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
                WS_EX_TOPMOST,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UiRegionFrame {
    hwnd_raw: isize,
    ox: i32,
    oy: i32,
    ui_left: i32,
    ui_top: i32,
    ui_w: i32,
    ui_h: i32,
    overflow_top_phys: i32,
}

type UiRegionKey = (Option<(i32, i32)>, Option<PhysRect>);

static UI_REGION_FRAME: OnceLock<UiRegionFrame> = OnceLock::new();
static LAST_UI_REGION: Mutex<Option<UiRegionKey>> = Mutex::new(None);

/// Computes window-local GDI region rects `(bar_rect, optional_overflow_head_rect)` for `ui_hwnd`.
///
/// Using `SetWindowRgn` instead of relying on `WM_NCHITTEST -> HTTRANSPARENT` is essential on
/// Windows because `HTTRANSPARENT` only passes clicks through to same-thread windows, whereas
/// kernel window regions pass hover, scroll, and clicks cleanly to maximized apps of other
/// processes underneath the `42dp` magnification headroom and outside a centered Dock pill.
fn compute_ui_region_rects(
    frame: UiRegionFrame,
    hit_span_phys: Option<(i32, i32)>,
    overflow_hit_phys: Option<PhysRect>,
) -> (PhysRect, Option<PhysRect>) {
    let (bar_l, bar_r) = match hit_span_phys {
        Some((l, r)) if r > l => {
            let cl = (l - frame.ui_left).clamp(0, frame.ui_w);
            let cr = (r - frame.ui_left).clamp(cl, frame.ui_w);
            if cr > cl { (cl, cr) } else { (0, frame.ui_w) }
        }
        _ => (0, frame.ui_w),
    };
    let bar_rect = PhysRect {
        left: frame.ox + bar_l,
        top: frame.oy + frame.overflow_top_phys,
        right: frame.ox + bar_r,
        bottom: frame.oy + frame.ui_h,
    };

    let overflow_rect = overflow_hit_phys.and_then(|ov| {
        let ol = (ov.left - frame.ui_left).clamp(0, frame.ui_w);
        let or = (ov.right - frame.ui_left).clamp(ol, frame.ui_w);
        let ot = (ov.top - frame.ui_top).clamp(0, frame.overflow_top_phys);
        let ob = (ov.bottom - frame.ui_top).clamp(ot, frame.ui_h);
        (or > ol && ob > ot).then_some(PhysRect {
            left: frame.ox + ol,
            top: frame.oy + ot,
            right: frame.ox + or,
            bottom: frame.oy + ob,
        })
    });

    (bar_rect, overflow_rect)
}

/// Updates `ui_hwnd`'s Win32 window region to cover ONLY the live interactive bar pill plus
/// any actively protruding magnified icon heads, keeping all transparent headroom and wings
/// genuinely click-through across processes with zero SwapChain resize.
pub(super) fn sync_ui_window_region(
    hit_span_phys: Option<(i32, i32)>,
    overflow_hit_phys: Option<PhysRect>,
) {
    let Some(&frame) = UI_REGION_FRAME.get() else {
        return;
    };
    let key: UiRegionKey = (hit_span_phys, overflow_hit_phys);
    if let Ok(mut last) = LAST_UI_REGION.lock() {
        if *last == Some(key) {
            return;
        }
        *last = Some(key);
    }

    let hwnd = HWND(frame.hwnd_raw as *mut core::ffi::c_void);
    let (bar_rect, overflow_rect) =
        compute_ui_region_rects(frame, hit_span_phys, overflow_hit_phys);

    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return;
        }
        let rgn = CreateRectRgn(bar_rect.left, bar_rect.top, bar_rect.right, bar_rect.bottom);
        if rgn.is_invalid() {
            return;
        }
        if let Some(ov) = overflow_rect {
            let ov_rgn = CreateRectRgn(ov.left, ov.top, ov.right, ov.bottom);
            if !ov_rgn.is_invalid() {
                let _ = CombineRgn(Some(rgn), Some(rgn), Some(ov_rgn), RGN_OR);
                let _ = DeleteObject(ov_rgn.into());
            }
        }
        // `bRedraw = false` updates kernel hit-testing and DWM composition clip without
        // forcing a redundant synchronous WM_PAINT. On success the OS owns `rgn`.
        if SetWindowRgn(hwnd, Some(rgn), false) == 0 {
            let _ = DeleteObject(rgn.into());
        }
    }
}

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

        // Clip `ui_hwnd` initially to ONLY the `60dp` glass bar band (excluding both GPUI's
        // outer WM_NCCALCSIZE frame AND the `42dp` transparent top overflow headroom) so
        // maximized apps above the bar are 100% interactive across processes. When hover wave
        // magnification actually protrudes above `bar_phys.top`, `sync_ui_window_region` unions
        // in only the tight protruding icon-head rect on that exact frame.
        let frame = UiRegionFrame {
            hwnd_raw,
            ox,
            oy,
            ui_left: ui_phys.left,
            ui_top: ui_phys.top,
            ui_w: ui_phys.width(),
            ui_h: ui_phys.height(),
            overflow_top_phys: (bar_phys.top - ui_phys.top).clamp(0, ui_phys.height()),
        };
        let _ = UI_REGION_FRAME.set(frame);
        sync_ui_window_region(None, None);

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resting_region_excludes_top_overflow_headroom_and_dock_wings() {
        let frame = UiRegionFrame {
            hwnd_raw: 1,
            ox: 8,
            oy: 0,
            ui_left: 24,
            ui_top: 1996,
            ui_w: 3792,
            ui_h: 204,
            overflow_top_phys: 84,
        };

        // Full-width resting: excludes the 84px top overflow band completely.
        let (bar, ov) = compute_ui_region_rects(frame, None, None);
        assert_eq!(
            bar,
            PhysRect {
                left: 8,
                top: 84,
                right: 3800,
                bottom: 204,
            }
        );
        assert_eq!(ov, None);

        // Compact Dock resting: excludes both the 84px top band AND left/right transparent wings.
        let (bar, ov) = compute_ui_region_rects(frame, Some((1200, 2640)), None);
        assert_eq!(
            bar,
            PhysRect {
                left: 8 + (1200 - 24),
                top: 84,
                right: 8 + (2640 - 24),
                bottom: 204,
            }
        );
        assert_eq!(ov, None);

        // Active magnification wave: unions in only the tight protruding icon-head rect.
        let head = PhysRect {
            left: 1500,
            top: 2040,
            right: 1700,
            bottom: 2082,
        };
        let (_, ov) = compute_ui_region_rects(frame, Some((1200, 2640)), Some(head));
        assert_eq!(
            ov,
            Some(PhysRect {
                left: 8 + (1500 - 24),
                top: 2040 - 1996,
                right: 8 + (1700 - 24),
                bottom: 2082 - 1996,
            })
        );
    }
}

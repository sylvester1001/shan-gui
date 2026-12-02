use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{DWMWCP_ROUND, DWMWA_WINDOW_CORNER_PREFERENCE, DwmSetWindowAttribute},
            Gdi::{
                BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush,
                DEFAULT_CHARSET, DEFAULT_PITCH, DT_CALCRECT, DT_CENTER, DT_NOPREFIX, DT_SINGLELINE,
                DT_VCENTER, DeleteObject, DrawTextW, EndPaint, FF_DONTCARE, FW_NORMAL, FillRect,
                GetDC, GetMonitorInfoW, HFONT, InvalidateRect, MONITOR_DEFAULTTONEAREST,
                MONITORINFO, MonitorFromPoint, OUT_DEFAULT_PRECIS, PAINTSTRUCT, ReleaseDC,
                SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
            },
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::GetDpiForWindow,
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DispatchMessageW, GetCursorPos, GetMessageW,
                KillTimer, LWA_ALPHA, MSG, PostMessageW, RegisterClassW, SW_HIDE, SW_SHOWNA,
                SWP_NOACTIVATE, SetLayeredWindowAttributes, SetTimer, SetWindowPos, ShowWindow,
                TranslateMessage, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
                WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
            },
        },
    },
    core::w,
};

const WM_APP_SYNC: u32 = 0x8001;
const WM_APP_HIDE_NOW: u32 = 0x8002;
const TIMER_SHOW: usize = 1;
const TIMER_HIDE: usize = 2;
/// Matches Windows 11 native taskbar hover delay (`SPI_GETMOUSEHOVERTIME` = 400ms).
const SHOW_DELAY_MS: u32 = 400;
const HIDE_GRACE_MS: u32 = 90;

#[derive(Default)]
struct TipState {
    hovered: bool,
    visible: bool,
    text: String,
    bar_top_phys: i32,
    anchor_x_phys: i32,
}

static TIP_HWND: AtomicIsize = AtomicIsize::new(0);
static TIP_STATE: OnceLock<Mutex<TipState>> = OnceLock::new();
static THREAD_STARTED: OnceLock<()> = OnceLock::new();

fn state_lock() -> &'static Mutex<TipState> {
    TIP_STATE.get_or_init(|| Mutex::new(TipState::default()))
}

fn ensure_started() {
    THREAD_STARTED.get_or_init(|| {
        std::thread::Builder::new()
            .name("taskbar-hover-tip".into())
            .spawn(run_tip_thread)
            .ok();
    });
}

/// Update hover tooltip state when entering/leaving a taskbar button.
pub fn set_hovered(hovered: bool, label: &str, bar_top_phys: i32) {
    ensure_started();

    let mut pt = POINT::default();
    if hovered {
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
    }

    if let Ok(mut st) = state_lock().lock() {
        if hovered {
            st.hovered = true;
            st.text = label.to_string();
            st.bar_top_phys = bar_top_phys;
            st.anchor_x_phys = pt.x;
        } else {
            st.hovered = false;
        }
    }

    let hwnd_raw = TIP_HWND.load(Ordering::Acquire);
    if hwnd_raw != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd_raw as *mut _)),
                WM_APP_SYNC,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

/// Immediately dismiss any visible hover tooltip (e.g., on button click).
pub fn hide_now() {
    if let Ok(mut st) = state_lock().lock() {
        st.hovered = false;
        st.visible = false;
    }
    let hwnd_raw = TIP_HWND.load(Ordering::Acquire);
    if hwnd_raw != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd_raw as *mut _)),
                WM_APP_HIDE_NOW,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

fn encode_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

unsafe fn create_tip_font(dpi: u32) -> HFONT {
    let height = -((12.0 * (dpi as f32 / 96.0)).round() as i32).max(12);
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            w!("Microsoft YaHei UI"),
        )
    }
}

unsafe fn show_or_reposition_tip(hwnd: HWND) {
    let (text, bar_top_phys, anchor_x_phys) = {
        let Ok(mut st) = state_lock().lock() else {
            return;
        };
        if !st.hovered || st.text.is_empty() {
            return;
        }
        st.visible = true;
        (st.text.clone(), st.bar_top_phys, st.anchor_x_phys)
    };

    unsafe {
        let dpi = GetDpiForWindow(hwnd).max(96);
        let scale = dpi as f32 / 96.0;
        let font = create_tip_font(dpi);

        let hdc = GetDC(Some(hwnd));
        let old_font = SelectObject(hdc, font.into());
        let mut wide = encode_wide(&text);
        let mut calc = RECT::default();
        DrawTextW(
            hdc,
            &mut wide,
            &mut calc,
            DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
        );
        let _ = SelectObject(hdc, old_font);
        let _ = ReleaseDC(Some(hwnd), hdc);
        let _ = DeleteObject(font.into());

        let pad_x = (12.0 * scale).round() as i32;
        let pad_y = (7.0 * scale).round() as i32;
        let gap = (8.0 * scale).round() as i32;
        let tip_w = (calc.right - calc.left) + pad_x * 2;
        let tip_h = (calc.bottom - calc.top) + pad_y * 2;

        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mon = MonitorFromPoint(
            POINT {
                x: anchor_x_phys,
                y: bar_top_phys,
            },
            MONITOR_DEFAULTTONEAREST,
        );
        let mut min_x = anchor_x_phys - tip_w / 2;
        let mut max_x = min_x + tip_w;
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            let edge = (8.0 * scale).round() as i32;
            min_x = mi.rcMonitor.left + edge;
            max_x = (mi.rcMonitor.right - edge - tip_w).max(min_x);
        }

        let x = (anchor_x_phys - tip_w / 2).clamp(min_x, max_x);
        let y = (bar_top_phys - tip_h - gap).max(0);

        let _ = SetWindowPos(hwnd, None, x, y, tip_w, tip_h, SWP_NOACTIVATE);
        let _ = InvalidateRect(Some(hwnd), None, true);
        let _ = ShowWindow(hwnd, SW_SHOWNA);
    }
}

unsafe extern "system" fn tip_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_APP_SYNC => unsafe {
            let (hovered, visible) = state_lock()
                .lock()
                .map(|s| (s.hovered, s.visible))
                .unwrap_or((false, false));
            if hovered {
                let _ = KillTimer(Some(hwnd), TIMER_HIDE);
                if visible {
                    show_or_reposition_tip(hwnd);
                } else {
                    let _ = SetTimer(Some(hwnd), TIMER_SHOW, SHOW_DELAY_MS, None);
                }
            } else {
                let _ = KillTimer(Some(hwnd), TIMER_SHOW);
                if visible {
                    let _ = SetTimer(Some(hwnd), TIMER_HIDE, HIDE_GRACE_MS, None);
                }
            }
            LRESULT(0)
        },
        WM_APP_HIDE_NOW => unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_SHOW);
            let _ = KillTimer(Some(hwnd), TIMER_HIDE);
            let _ = ShowWindow(hwnd, SW_HIDE);
            LRESULT(0)
        },
        WM_TIMER => unsafe {
            match wparam.0 {
                TIMER_SHOW => {
                    let _ = KillTimer(Some(hwnd), TIMER_SHOW);
                    show_or_reposition_tip(hwnd);
                }
                TIMER_HIDE => {
                    let _ = KillTimer(Some(hwnd), TIMER_HIDE);
                    let still_hovered = state_lock().lock().map(|s| s.hovered).unwrap_or(false);
                    if !still_hovered {
                        if let Ok(mut st) = state_lock().lock() {
                            st.visible = false;
                        }
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                }
                _ => {}
            }
            LRESULT(0)
        },
        WM_PAINT => unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let text = state_lock()
                .lock()
                .map(|s| s.text.clone())
                .unwrap_or_default();

            let bg_brush = CreateSolidBrush(COLORREF(0x00261e18)); // RGB(24, 30, 38)
            let _ = FillRect(hdc, &ps.rcPaint, bg_brush);
            let _ = DeleteObject(bg_brush.into());

            if !text.is_empty() {
                let dpi = GetDpiForWindow(hwnd).max(96);
                let font = create_tip_font(dpi);
                let old_font = SelectObject(hdc, font.into());
                SetBkMode(hdc, TRANSPARENT);
                SetTextColor(hdc, COLORREF(0x00fcfaf8)); // RGB(248, 250, 252)

                let mut wide = encode_wide(&text);
                let mut rc = ps.rcPaint;
                DrawTextW(
                    hdc,
                    &mut wide,
                    &mut rc,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );
                let _ = SelectObject(hdc, old_font);
                let _ = DeleteObject(font.into());
            }

            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn run_tip_thread() {
    unsafe {
        let Ok(h_inst) = GetModuleHandleW(None) else {
            return;
        };
        let class_name = w!("TestBarHoverTip");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tip_wnd_proc),
            hInstance: h_inst.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE
                | WS_EX_TRANSPARENT
                | WS_EX_LAYERED,
            class_name,
            w!(""),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(h_inst.into()),
            None,
        ) else {
            return;
        };

        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 236, LWA_ALPHA);
        let corner_pref = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner_pref as *const _ as *const _,
            std::mem::size_of_val(&corner_pref) as u32,
        );

        TIP_HWND.store(hwnd.0 as isize, Ordering::Release);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

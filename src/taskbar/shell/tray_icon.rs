//! Persistent Windows notification-area (system tray) icon for ShanGui (山鬼).
//!
//! - Uses a hidden non-visible top-level tool window (`WS_POPUP`, `WS_EX_TOOLWINDOW`, never
//!   `WS_VISIBLE`) so it stays invisible to DWM/WGC/Alt+Tab while still receiving
//!   `TaskbarCreated` broadcasts when `explorer.exe` restarts and supporting
//!   `SetForegroundWindow` to cleanly dismiss Win11's tray overflow flyout on right-click.
//! - Left-click directly opens/focuses the native Settings window.
//! - Right-click dismisses the overflow flyout and opens ShanGui's own Liquid Glass menu
//!   anchored at the cursor.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
            DeleteObject, HBITMAP, HGDIOBJ, MONITOR_DEFAULTTONEAREST, MonitorFromPoint,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            Shell::{
                NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_SETVERSION,
                NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, NOTIFYICONDATAW_0,
                Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                ASFW_ANY, AllowSetForegroundWindow, CreateIconIndirect, CreateWindowExW,
                DefWindowProcW, DestroyIcon, DestroyWindow, DispatchMessageW, GetCursorPos,
                GetMessageW, HICON, ICONINFO, IsWindow, MSG, PostMessageW, PostQuitMessage,
                RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, TranslateMessage,
                WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
                WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
            },
        },
    },
    core::w,
};

use crate::{
    config::BarConfig,
    glass::bridge,
    layout::PhysRect,
    taskbar::{menu::request_bar_settings_menu, popup::MenuAnchor},
};

const TRAY_ICON_UID: u32 = 1;
const WM_APP_TRAY: u32 = WM_APP + 41;
/// Win32 `shellapi.h`: `NIN_KEYSELECT = NIN_SELECT | NINF_KEY = WM_USER + 1`.
const NIN_KEYSELECT: u32 = NIN_SELECT + 1;
const TRAY_TOOLTIP: &str = "山鬼";

static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static TRAY_STARTED: AtomicBool = AtomicBool::new(false);
static TRAY_STOPPED: AtomicBool = AtomicBool::new(false);

struct TrayState {
    hwnd: HWND,
    hicon: HICON,
    taskbar_created_msg: u32,
    last_context_menu: Option<Instant>,
}

thread_local! {
    static TRAY_STATE: RefCell<Option<TrayState>> = const { RefCell::new(None) };
    static ICON_ADDED: Cell<bool> = const { Cell::new(false) };
}

/// Spawns the background system-tray host thread once. Safe to call repeatedly.
pub fn spawn_tray_icon_once() {
    if TRAY_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    TRAY_STOPPED.store(false, Ordering::Release);
    let _ = std::thread::Builder::new()
        .name("tray-icon-host".into())
        .spawn(run_tray_thread);
}

/// Removes the notification-area icon and stops the tray host thread cleanly before exit.
pub fn shutdown_tray_icon() {
    let raw = TRAY_HWND.swap(0, Ordering::AcqRel);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
    let deadline = Instant::now() + Duration::from_millis(180);
    while !TRAY_STOPPED.load(Ordering::Acquire) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn run_tray_thread() {
    unsafe {
        let Ok(h_inst) = GetModuleHandleW(None) else {
            TRAY_STOPPED.store(true, Ordering::Release);
            return;
        };
        let class_name = w!("LiquidGlassTrayHost");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(tray_wndproc),
            hInstance: h_inst.into(),
            lpszClassName: class_name,
            ..Default::default()
        });
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name,
            w!("ShanGuiTrayHost"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(h_inst.into()),
            None,
        ) else {
            TRAY_STOPPED.store(true, Ordering::Release);
            return;
        };

        let taskbar_created_msg = RegisterWindowMessageW(w!("TaskbarCreated"));
        let hicon = create_placeholder_tray_icon().unwrap_or_default();

        TRAY_STATE.with(|slot| {
            *slot.borrow_mut() = Some(TrayState {
                hwnd,
                hicon,
                taskbar_created_msg,
                last_context_menu: None,
            });
        });

        add_notify_icon(hwnd, hicon);
        TRAY_HWND.store(hwnd.0 as isize, Ordering::Release);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        remove_notify_icon(hwnd);
        TRAY_STATE.with(|slot| {
            if let Some(state) = slot.borrow_mut().take() {
                if !state.hicon.is_invalid() {
                    let _ = DestroyIcon(state.hicon);
                }
            }
        });
        TRAY_HWND.store(0, Ordering::Release);
        TRAY_STOPPED.store(true, Ordering::Release);
    }
}

fn make_notify_data(hwnd: HWND, hicon: HICON) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_UID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
        uCallbackMessage: WM_APP_TRAY,
        hIcon: hicon,
        Anonymous: NOTIFYICONDATAW_0 {
            uVersion: NOTIFYICON_VERSION_4,
        },
        ..Default::default()
    };
    let max_tip = data.szTip.len().saturating_sub(1);
    for (dst, src) in data
        .szTip
        .iter_mut()
        .zip(TRAY_TOOLTIP.encode_utf16().take(max_tip))
    {
        *dst = src;
    }
    data
}

unsafe fn add_notify_icon(hwnd: HWND, hicon: HICON) {
    let mut data = make_notify_data(hwnd, hicon);
    let added = unsafe { Shell_NotifyIconW(NIM_ADD, &data).as_bool() };
    if added {
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        let _ = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) };
        ICON_ADDED.with(|flag| flag.set(true));
    } else {
        log::warn!("[tray_icon] Shell_NotifyIconW(NIM_ADD) failed");
    }
}

unsafe fn remove_notify_icon(hwnd: HWND) {
    let was_added = ICON_ADDED.with(|flag| flag.replace(false));
    if !was_added {
        return;
    }
    let data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_UID,
        ..Default::default()
    };
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
}

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let is_taskbar_created = TRAY_STATE.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|s| s.taskbar_created_msg != 0 && msg == s.taskbar_created_msg)
    });
    if is_taskbar_created {
        TRAY_STATE.with(|slot| {
            if let Some(state) = slot.borrow().as_ref() {
                unsafe { add_notify_icon(state.hwnd, state.hicon) };
            }
        });
        return LRESULT(0);
    }

    match msg {
        WM_APP_TRAY => {
            let event = (lparam.0 & 0xffff) as u32;
            match event {
                NIN_SELECT | NIN_KEYSELECT | WM_LBUTTONUP => {
                    unsafe {
                        let _ = AllowSetForegroundWindow(ASFW_ANY);
                    }
                    crate::ui::settings::open_or_focus_any_thread();
                }
                WM_CONTEXTMENU | WM_RBUTTONUP => {
                    let allow = TRAY_STATE.with(|slot| {
                        let mut borrow = slot.borrow_mut();
                        let Some(state) = borrow.as_mut() else {
                            return false;
                        };
                        let now = Instant::now();
                        if state
                            .last_context_menu
                            .is_some_and(|prev| now.saturating_duration_since(prev) < Duration::from_millis(120))
                        {
                            return false;
                        }
                        state.last_context_menu = Some(now);
                        true
                    });
                    if allow {
                        open_tray_liquid_menu(hwnd);
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                remove_notify_icon(hwnd);
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn open_tray_liquid_menu(tray_hwnd: HWND) {
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        return;
    }
    let scale = monitor_scale_at(pt);

    // Dismiss Win11's tray overflow XAML flyout cleanly via standard Win32 foreground transfer
    // so the overflow panel closes immediately and cannot overlap our Liquid Glass menu.
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = SetForegroundWindow(tray_hwnd);
        let _ = PostMessageW(Some(tray_hwnd), WM_NULL, WPARAM(0), LPARAM(0));
    }

    let cfg = BarConfig::load_or_default(crate::paths::config_file_path());
    let theme = bridge::current_theme();
    let look = crate::theme::menu_look(cfg.font_preset, cfg.cjk_font_weight, theme);
    let takeover_active = super::shell_bar::is_takeover_active();
    let anchor = MenuAnchor {
        button: PhysRect {
            left: pt.x - 1,
            top: pt.y - 1,
            right: pt.x + 1,
            bottom: pt.y + 1,
        },
        bar_left: pt.x,
        bar_right: pt.x,
        bar_top: pt.y,
        scale,
    };
    request_bar_settings_menu(takeover_active, anchor, look);
}

fn monitor_scale_at(pt: POINT) -> f32 {
    unsafe {
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok() && dpi_x >= 96
        {
            return (dpi_x as f32 / 96.0).clamp(1.0, 4.0);
        }
    }
    1.0
}

/// Renders a crisp 32×32 placeholder tray icon (dark glass squircle with luminous rim and
/// minimalist twin-peak mountain silhouette) visible on both dark and light Windows trays.
/// Replace this function once the final `.ico` logo asset is ready.
fn create_placeholder_tray_icon() -> Option<HICON> {
    const SIZE: i32 = 32;
    let pixels = rasterize_placeholder_icon_bgra(SIZE as usize);

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIZE,
            biHeight: -SIZE, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    unsafe {
        let mut bits_ptr: *mut core::ffi::c_void = core::ptr::null_mut();
        let Ok(hbm_color) = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
        else {
            return None;
        };
        if bits_ptr.is_null() {
            let _ = DeleteObject(HGDIOBJ(hbm_color.0));
            return None;
        }
        std::ptr::copy_nonoverlapping(
            pixels.as_ptr(),
            bits_ptr as *mut u8,
            pixels.len(),
        );

        let hbm_mask: HBITMAP = CreateBitmap(SIZE, SIZE, 1, 1, None);
        if hbm_mask.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(hbm_color.0));
            return None;
        }

        let info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let icon = CreateIconIndirect(&info).ok();
        let _ = DeleteObject(HGDIOBJ(hbm_color.0));
        let _ = DeleteObject(HGDIOBJ(hbm_mask.0));
        icon
    }
}

fn sdf_rounded_box(px: f32, py: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = px.abs() - (hx - r);
    let qy = py.abs() - (hy - r);
    let out_d = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let in_d = qx.max(qy).min(0.0);
    out_d + in_d - r
}

fn rasterize_placeholder_icon_bgra(size: usize) -> Vec<u8> {
    let mut out = vec![0u8; size * size * 4];
    let center = size as f32 * 0.5;
    let half = size as f32 * 0.5 - 1.5;
    let radius = size as f32 * 0.28;

    for y in 0..size {
        for x in 0..size {
            let fx = x as f32 + 0.5 - center;
            let fy = y as f32 + 0.5 - center;
            let d = sdf_rounded_box(fx, fy, half, half, radius);
            let outer_a = (0.5 - d).clamp(0.0, 1.0);
            if outer_a <= 0.001 {
                continue;
            }

            // Deep obsidian-glass gradient base so it reads clearly on both light & dark trays.
            let t_y = ((y as f32) / (size as f32)).clamp(0.0, 1.0);
            let mut r = 24.0 + (1.0 - t_y) * 28.0;
            let mut g = 32.0 + (1.0 - t_y) * 44.0;
            let mut b = 52.0 + (1.0 - t_y) * 64.0;

            // Luminous Liquid Glass rim highlight along the rounded contour.
            let rim = (1.0 - (d + 1.0).abs() / 1.35).clamp(0.0, 1.0);
            let spec_dir = (0.68 - (fx + fy) / (size as f32 * 1.1)).clamp(0.28, 1.0);
            let rim_boost = rim * spec_dir * 0.62;
            r = r * (1.0 - rim_boost) + 225.0 * rim_boost;
            g = g * (1.0 - rim_boost) + 242.0 * rim_boost;
            b = b * (1.0 - rim_boost) + 255.0 * rim_boost;

            // Minimalist centered twin-peak ("山") + bottom Dock pill bar in crisp white.
            let nx = fx / (size as f32);
            let ny = fy / (size as f32);
            let peak_main = ((nx.abs() * 1.30 - 0.22) - ny).max(ny - 0.13);
            let peak_side = (((nx - 0.15).abs() * 1.35 - 0.09) - ny).max(ny - 0.13);
            let mountain_d = peak_main.min(peak_side);
            let mountain_a = ((-mountain_d) / 0.045).clamp(0.0, 1.0);
            let bar_d =
                sdf_rounded_box(fx, fy - size as f32 * 0.24, size as f32 * 0.25, 1.3, 1.3);
            let bar_a = (0.5 - bar_d).clamp(0.0, 1.0);
            let glyph_a = mountain_a.max(bar_a) * 0.94;

            r = r * (1.0 - glyph_a) + 248.0 * glyph_a;
            g = g * (1.0 - glyph_a) + 250.0 * glyph_a;
            b = b * (1.0 - glyph_a) + 255.0 * glyph_a;

            let a = (outer_a * 255.0).round().clamp(0.0, 255.0) as u8;
            let idx = (y * size + x) * 4;
            // Straight BGRA for 32-bit GDI alpha HICON.
            out[idx] = b.round().clamp(0.0, 255.0) as u8;
            out[idx + 1] = g.round().clamp(0.0, 255.0) as u8;
            out[idx + 2] = r.round().clamp(0.0, 255.0) as u8;
            out[idx + 3] = a;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_tray_icon_has_transparent_corners_and_opaque_center() {
        let px = rasterize_placeholder_icon_bgra(32);
        assert_eq!(px.len(), 32 * 32 * 4);
        // Corner pixel (0, 0) must stay transparent for the rounded squircle.
        assert_eq!(px[3], 0);
        // Center pixel (16, 16) must be fully opaque.
        let center_idx = (16 * 32 + 16) * 4;
        assert_eq!(px[center_idx + 3], 255);
    }
}

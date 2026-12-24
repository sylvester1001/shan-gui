//! Low-level Win32 window handle, Z-order, process/window introspection, and monitor geometry.

use gpui::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HWND, POINT},
        Graphics::Gdi::{
            ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO,
            MonitorFromPoint,
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            Threading::OpenProcess,
            Threading::{PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
        },
        UI::WindowsAndMessaging::{
            GWL_EXSTYLE, GetClassNameW, GetWindowLongPtrW, GetWindowTextW, HICON, IMAGE_ICON,
            IsWindow, LR_DEFAULTSIZE, LR_SHARED, LoadImageW, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SetWindowPos, WS_EX_TOPMOST,
        },
    },
    core::{PCWSTR, PWSTR},
};

use crate::layout::PhysRect;

pub fn hwnd_from_gpui_window(window: &Window) -> Option<HWND> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return None;
    };
    Some(HWND(win32.hwnd.get() as *mut core::ffi::c_void))
}

pub fn has_topmost_style(hwnd: HWND) -> bool {
    let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    (ex & WS_EX_TOPMOST.0) != 0
}

/// Moves `hwnd` immediately after `insert_after` in Z-order without activating or resizing.
pub fn set_window_zorder(hwnd: HWND, insert_after: HWND) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(insert_after),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// Live screen coordinates of a window's client origin `(0, 0)` in physical pixels.
pub fn client_origin_phys(hwnd_raw: isize) -> Option<(i32, i32)> {
    if hwnd_raw == 0 {
        return None;
    }
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() && ClientToScreen(hwnd, &mut pt).as_bool() {
            Some((pt.x, pt.y))
        } else {
            None
        }
    }
}

/// Work area of the monitor that contains `(x, y)`, in physical pixels.
pub fn work_area_at(x: i32, y: i32) -> Option<PhysRect> {
    unsafe {
        let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if monitor.is_invalid() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let work = info.rcWork;
        Some(PhysRect {
            left: work.left,
            top: work.top,
            right: work.right,
            bottom: work.bottom,
        })
    }
}

/// Loads the embedded ShanGui application icon (resource ID `1` from `assets/shan-gui.rc`).
///
/// Pass `size_px = 0` to let Windows pick the default system icon size (`LR_DEFAULTSIZE`),
/// or an explicit pixel size (e.g. `16`, `20`, `24`, `32`) for crisp DPI-matched tray icons.
/// Uses `LR_SHARED`, so callers must not pass the returned `HICON` to `DestroyIcon`.
pub fn load_app_icon(size_px: i32) -> Option<HICON> {
    unsafe {
        let h_inst = GetModuleHandleW(None).ok()?;
        let flags = if size_px <= 0 {
            LR_DEFAULTSIZE | LR_SHARED
        } else {
            LR_SHARED
        };
        let (cx, cy) = if size_px <= 0 {
            (0, 0)
        } else {
            (size_px, size_px)
        };
        LoadImageW(
            Some(h_inst.into()),
            PCWSTR(1 as *const u16),
            IMAGE_ICON,
            cx,
            cy,
            flags,
        )
        .ok()
        .map(|h| HICON(h.0))
    }
}

/// Lowercased executable basename (e.g. `"explorer.exe"`) for `pid`.
pub fn process_exe_name(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 260];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        Some(
            path.rsplit(['\\', '/'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase(),
        )
    }
}

/// Returns `(class_name, window_text)` for `hwnd`.
pub fn window_text_and_class(hwnd: HWND) -> (String, String) {
    unsafe {
        let mut class_buf = [0u16; 96];
        let clen = GetClassNameW(hwnd, &mut class_buf).max(0) as usize;
        let mut title_buf = [0u16; 96];
        let tlen = GetWindowTextW(hwnd, &mut title_buf).max(0) as usize;
        (
            String::from_utf16_lossy(&class_buf[..clen]),
            String::from_utf16_lossy(&title_buf[..tlen]),
        )
    }
}

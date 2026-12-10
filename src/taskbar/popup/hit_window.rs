//! Win32 invisible 1/255-alpha hit-carrier surface and pointer-tracking helpers
//! shared by `menu` and `preview` popups.

use windows::Win32::{
    Foundation::{COLORREF, HWND, LPARAM, POINT, SIZE},
    Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
        CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
    },
    UI::{
        Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent},
        WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow},
    },
};

/// Gives an input-only layered popup HWND a 1/255 premultiplied-black surface so it
/// receives full-rect mouse/keyboard input while drawing zero visible pixels over `GlassPlate`.
pub(crate) unsafe fn apply_hit_surface(hwnd: HWND, x: i32, y: i32, width: i32, height: i32) {
    if width <= 0 || height <= 0 {
        return;
    }
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        if let Ok(bitmap) = CreateDIBSection(Some(mem), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
            if !bits.is_null() {
                let count = (width as usize).saturating_mul(height as usize);
                let slice = std::slice::from_raw_parts_mut(bits as *mut u32, count);
                slice.fill(0x0100_0000);
            }
            let prev = SelectObject(mem, bitmap.into());
            let pos = POINT { x, y };
            let size = SIZE {
                cx: width,
                cy: height,
            };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                hwnd,
                Some(screen),
                Some(&pos),
                Some(&size),
                Some(mem),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            let _ = SelectObject(mem, prev);
            let _ = DeleteObject(bitmap.into());
        }
        let _ = DeleteDC(mem);
        let _ = ReleaseDC(None, screen);
    }
}

pub(crate) fn track_leave(hwnd: HWND) {
    let mut event = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe {
        let _ = TrackMouseEvent(&mut event);
    }
}

pub(crate) fn point_of(lparam: LPARAM) -> (i32, i32) {
    let packed = lparam.0 as u32;
    (packed as i16 as i32, (packed >> 16) as i16 as i32)
}

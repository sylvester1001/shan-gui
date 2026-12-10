//! GDI `HBITMAP` / `HICON` to 32-bit top-down BGRA pixel extraction.

use windows::Win32::{
    Graphics::Gdi::{
        BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
        DeleteObject, GetDC, GetDIBits, GetObjectW, HBITMAP, ReleaseDC,
    },
    UI::WindowsAndMessaging::{GetIconInfo, HICON, ICONINFO},
};

pub fn hbitmap_to_bgra(hbm_color: HBITMAP) -> Option<(u32, u32, Vec<u8>)> {
    if hbm_color.is_invalid() {
        return None;
    }
    unsafe { extract_bitmap_bgra(hbm_color, None) }
}

pub fn hicon_to_bgra(hicon: HICON) -> Option<(u32, u32, Vec<u8>)> {
    if hicon.is_invalid() {
        return None;
    }
    unsafe {
        let mut info = ICONINFO::default();
        if GetIconInfo(hicon, &mut info).is_err() {
            return None;
        }
        let mask = (!info.hbmMask.is_invalid()).then_some(info.hbmMask);
        let result = extract_bitmap_bgra(info.hbmColor, mask);
        if !info.hbmColor.is_invalid() {
            let _ = DeleteObject(info.hbmColor.into());
        }
        if !info.hbmMask.is_invalid() {
            let _ = DeleteObject(info.hbmMask.into());
        }
        result
    }
}

unsafe fn extract_bitmap_bgra(
    hbm_color: HBITMAP,
    hbm_mask: Option<HBITMAP>,
) -> Option<(u32, u32, Vec<u8>)> {
    if hbm_color.is_invalid() {
        return None;
    }

    let mut bmp = BITMAP::default();
    let got = unsafe {
        GetObjectW(
            hbm_color.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bmp as *mut _ as *mut _),
        )
    };
    if got == 0 || bmp.bmWidth <= 0 || bmp.bmHeight <= 0 {
        return None;
    }

    let w = bmp.bmWidth as u32;
    let h = bmp.bmHeight as u32;

    let screen_dc = unsafe { GetDC(None) };
    let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };

    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w as i32,
        biHeight: -(h as i32), // top-down scanlines
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };

    let mut bgra = vec![0u8; (w * h * 4) as usize];
    let lines = unsafe {
        GetDIBits(
            mem_dc,
            hbm_color,
            0,
            h,
            Some(bgra.as_mut_ptr() as *mut _),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };

    let has_alpha = bgra.chunks_exact(4).any(|px| px[3] != 0);
    if !has_alpha {
        if let Some(mask) = hbm_mask {
            let mut mask_bgra = vec![0u8; (w * h * 4) as usize];
            let mask_lines = unsafe {
                GetDIBits(
                    mem_dc,
                    mask,
                    0,
                    h,
                    Some(mask_bgra.as_mut_ptr() as *mut _),
                    &mut bmi,
                    DIB_RGB_COLORS,
                )
            };
            if mask_lines > 0 {
                for (px, mpx) in bgra.chunks_exact_mut(4).zip(mask_bgra.chunks_exact(4)) {
                    px[3] = if mpx[0] == 0 { 255 } else { 0 };
                }
            }
        } else if bgra
            .chunks_exact(4)
            .any(|px| px[0] != 0 || px[1] != 0 || px[2] != 0)
        {
            for px in bgra.chunks_exact_mut(4) {
                px[3] = 255;
            }
        }
    }

    unsafe {
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
    }

    if lines > 0 { Some((w, h, bgra)) } else { None }
}

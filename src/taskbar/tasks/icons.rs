//! Application icon extraction (HICON / AUMID / file icons) and caching.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::RenderImage;
use image::{Frame, ImageBuffer, Rgba};
use smallvec::SmallVec;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, SIZE, WPARAM},
        Graphics::Gdi::{
            BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS,
            DeleteDC, DeleteObject, GetDC, GetDIBits, GetObjectW, HBITMAP, ReleaseDC,
        },
        Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES,
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize, IBindCtx},
        UI::{
            Shell::{
                ExtractIconExW, IShellItemImageFactory, SHCreateItemFromParsingName, SHFILEINFOW,
                SHGFI_ICON, SHGFI_LARGEICON, SHGetFileInfoW, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
            },
            WindowsAndMessaging::{
                DestroyIcon, GCLP_HICON, GCLP_HICONSM, GetClassLongPtrW, GetIconInfo, HICON,
                ICON_BIG, ICON_SMALL, ICON_SMALL2, ICONINFO, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
                WM_GETICON,
            },
        },
    },
    core::PCWSTR,
};

use super::identity::{WindowIdentity, query_window_identity};

const HICON_REPROBE_DELAY: Duration = Duration::from_millis(1_500);
const WM_GETICON_TIMEOUT_MS: u32 = 8;

#[derive(Clone)]
struct CachedWindowHicon {
    hicon_raw: usize,
    image: Option<Arc<RenderImage>>,
    first_seen: Instant,
    reprobed: bool,
}

#[derive(Default)]
pub struct IconCache {
    by_hwnd_hicon: HashMap<isize, CachedWindowHicon>,
    by_exe: HashMap<String, Option<Arc<RenderImage>>>,
    by_aumid: HashMap<String, Option<Arc<RenderImage>>>,
    by_icon_spec: HashMap<String, Option<Arc<RenderImage>>>,
    identity_by_hwnd: HashMap<isize, WindowIdentity>,
}

impl IconCache {
    pub(super) fn resolve_identity(
        &mut self,
        hwnd: HWND,
        class_name: &str,
        live_hwnds: &HashSet<isize>,
    ) -> WindowIdentity {
        let hwnd_raw = hwnd.0 as isize;
        if let Some(cached) = self.identity_by_hwnd.get(&hwnd_raw) {
            return cached.clone();
        }

        let ident = query_window_identity(hwnd, class_name);
        // UWP `ApplicationFrameWindow` can briefly report `ApplicationFrameHost.exe`
        // before its hosted CoreWindow finishes attaching; avoid pinning that transient state.
        let is_transient_host = class_name == "ApplicationFrameWindow"
            && !ident.is_packaged
            && ident.aumid.is_none()
            && ident
                .exe_path
                .as_deref()
                .map(|p| p.to_ascii_lowercase().ends_with("applicationframehost.exe"))
                .unwrap_or(false);

        if !is_transient_host {
            self.identity_by_hwnd.retain(|h, _| live_hwnds.contains(h));
            self.identity_by_hwnd.insert(hwnd_raw, ident.clone());
        }
        ident
    }

    pub fn resolve_app_key_and_icon(
        &mut self,
        hwnd: HWND,
        class_name: &str,
        live_hwnds: &HashSet<isize>,
    ) -> (String, Option<Arc<RenderImage>>) {
        let ident = self.resolve_identity(hwnd, class_name, live_hwnds);
        let app_key = ident.app_key.clone();

        // 1. Explicit window relaunch icon resource (PWAs, custom Shell shortcuts).
        if let Some(ref icon_spec) = ident.relaunch_icon {
            if let Some(img) = self.cached_relaunch_icon(icon_spec) {
                return (app_key, Some(img));
            }
        }

        // 2. Packaged UWP / MSIX apps (Settings, Terminal, Store, Notepad) get modern
        // unplated icons via `shell:AppsFolder\<AUMID>` rather than legacy `.exe` icons.
        let prefer_aumid = ident.is_packaged || class_name == "ApplicationFrameWindow";
        if prefer_aumid {
            if let Some(ref aumid) = ident.aumid {
                if let Some(img) = self.cached_aumid_icon(aumid) {
                    return (app_key, Some(img));
                }
            }
        }

        // 3. Classic Win32 per-window HICON, cached per HWND (including negative results)
        // so the 150 ms UI poll never sends repeated cross-process WM_GETICON messages.
        if let Some(img) = self.cached_window_hicon(hwnd, live_hwnds) {
            return (app_key, Some(img));
        }

        // 4. Non-packaged AUMID fallback (if window set PKEY_AppUserModel_ID without HICON).
        if !prefer_aumid {
            if let Some(ref aumid) = ident.aumid {
                if let Some(img) = self.cached_aumid_icon(aumid) {
                    return (app_key, Some(img));
                }
            }
        }

        // 5. Fallback to executable file icon.
        if let Some(ref exe_path) = ident.exe_path {
            if let Some(cached) = self.by_exe.get(exe_path) {
                if cached.is_some() {
                    return (app_key, cached.clone());
                }
            } else {
                let extracted = extract_file_icon(exe_path);
                if self.by_exe.len() > 64 {
                    self.by_exe.clear();
                }
                self.by_exe.insert(exe_path.clone(), extracted.clone());
                if extracted.is_some() {
                    return (app_key, extracted);
                }
            }
        }

        (app_key, None)
    }

    fn cached_window_hicon(
        &mut self,
        hwnd: HWND,
        live_hwnds: &HashSet<isize>,
    ) -> Option<Arc<RenderImage>> {
        let hwnd_raw = hwnd.0 as isize;
        let now = Instant::now();
        if let Some(entry) = self.by_hwnd_hicon.get(&hwnd_raw) {
            // Re-probe at most once after startup settle in case a newly created window
            // assigned its WM_GETICON shortly after CreateWindowExW; otherwise O(1) hit.
            let should_reprobe = !entry.reprobed
                && entry.image.is_none()
                && now.saturating_duration_since(entry.first_seen) >= HICON_REPROBE_DELAY;
            if !should_reprobe {
                return entry.image.clone();
            }
        }

        let prev_first_seen = self.by_hwnd_hicon.get(&hwnd_raw).map(|e| e.first_seen);
        let prev_hicon = self.by_hwnd_hicon.get(&hwnd_raw).map(|e| e.hicon_raw);
        let hicon = query_window_hicon(hwnd);
        let hicon_raw = hicon.map(|h| h.0 as usize).unwrap_or(0);
        let image = if prev_hicon == Some(hicon_raw) && hicon_raw != 0 {
            self.by_hwnd_hicon
                .get(&hwnd_raw)
                .and_then(|e| e.image.clone())
        } else {
            hicon.and_then(hicon_to_render_image)
        };

        self.by_hwnd_hicon.retain(|h, _| live_hwnds.contains(h));
        self.by_hwnd_hicon.insert(
            hwnd_raw,
            CachedWindowHicon {
                hicon_raw,
                image: image.clone(),
                first_seen: prev_first_seen.unwrap_or(now),
                reprobed: prev_first_seen.is_some(),
            },
        );
        image
    }

    fn cached_aumid_icon(&mut self, aumid: &str) -> Option<Arc<RenderImage>> {
        if let Some(cached) = self.by_aumid.get(aumid) {
            return cached.clone();
        }
        let img = extract_aumid_icon(aumid);
        if self.by_aumid.len() > 64 {
            self.by_aumid.clear();
        }
        self.by_aumid.insert(aumid.to_string(), img.clone());
        img
    }

    fn cached_relaunch_icon(&mut self, spec: &str) -> Option<Arc<RenderImage>> {
        if let Some(cached) = self.by_icon_spec.get(spec) {
            return cached.clone();
        }
        let img = extract_icon_resource(spec);
        if self.by_icon_spec.len() > 64 {
            self.by_icon_spec.clear();
        }
        self.by_icon_spec.insert(spec.to_string(), img.clone());
        img
    }
}

/// Extract modern Shell / AppX icon via `IShellItemImageFactory` for an `AUMID`.
pub fn extract_aumid_icon(aumid: &str) -> Option<Arc<RenderImage>> {
    if aumid.is_empty() {
        return None;
    }
    let parsing_name = format!("shell:AppsFolder\\{aumid}");
    let wide: Vec<u16> = OsStr::new(&parsing_name)
        .encode_wide()
        .chain(Some(0))
        .collect();

    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        struct ComUninit(bool);
        impl Drop for ComUninit {
            fn drop(&mut self) {
                if self.0 {
                    unsafe { CoUninitialize() };
                }
            }
        }
        let _com = ComUninit(hr.is_ok());

        let factory: IShellItemImageFactory = SHCreateItemFromParsingName::<
            _,
            Option<&IBindCtx>,
            IShellItemImageFactory,
        >(PCWSTR(wide.as_ptr()), None)
        .ok()?;

        let hbmp = factory
            .GetImage(
                SIZE { cx: 48, cy: 48 },
                SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK,
            )
            .ok()?;

        let img = hbitmap_to_render_image(hbmp);
        let _ = DeleteObject(hbmp.into());
        img
    }
}

fn extract_icon_resource(spec: &str) -> Option<Arc<RenderImage>> {
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed.starts_with('@') {
        return None;
    }
    let (raw_path, index) = match trimmed.rsplit_once(',') {
        Some((p, idx_str)) => (p.trim(), idx_str.trim().parse::<i32>().unwrap_or(0)),
        None => (trimmed, 0),
    };
    let clean_path = raw_path.trim_matches('"');
    if clean_path.is_empty() {
        return None;
    }

    let wide: Vec<u16> = OsStr::new(clean_path)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut large_icon = HICON::default();
    let count =
        unsafe { ExtractIconExW(PCWSTR(wide.as_ptr()), index, Some(&mut large_icon), None, 1) };
    if count > 0 && !large_icon.is_invalid() {
        let img = hicon_to_render_image(large_icon);
        unsafe {
            let _ = DestroyIcon(large_icon);
        }
        return img;
    }
    extract_file_icon(clean_path)
}

pub fn extract_file_icon(path: &str) -> Option<Arc<RenderImage>> {
    let wide: Vec<u16> = OsStr::new(path).encode_wide().chain(Some(0)).collect();
    let mut sfi = SHFILEINFOW::default();
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut sfi),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        )
    };
    if ok == 0 || sfi.hIcon.is_invalid() {
        return None;
    }
    let img = hicon_to_render_image(sfi.hIcon);
    unsafe {
        let _ = DestroyIcon(sfi.hIcon);
    }
    img
}

fn query_window_hicon(hwnd: HWND) -> Option<HICON> {
    unsafe {
        for msg_arg in [ICON_BIG, ICON_SMALL2, ICON_SMALL] {
            let mut result: usize = 0;
            let sent = SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                WPARAM(msg_arg as usize),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                WM_GETICON_TIMEOUT_MS,
                Some(&mut result),
            );
            if sent.0 != 0 && result != 0 {
                return Some(HICON(result as *mut _));
            }
        }

        let big = GetClassLongPtrW(hwnd, GCLP_HICON);
        if big != 0 {
            return Some(HICON(big as *mut _));
        }
        let small = GetClassLongPtrW(hwnd, GCLP_HICONSM);
        if small != 0 {
            return Some(HICON(small as *mut _));
        }
    }
    None
}

fn bgra_to_render_image(w: u32, h: u32, bgra: Vec<u8>) -> Option<Arc<RenderImage>> {
    let buf = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(w, h, bgra)?;
    Some(Arc::new(RenderImage::new(SmallVec::from_elem(
        Frame::new(buf),
        1,
    ))))
}

pub(crate) fn hbitmap_to_bgra(hbm_color: HBITMAP) -> Option<(u32, u32, Vec<u8>)> {
    if hbm_color.is_invalid() {
        return None;
    }
    unsafe { extract_bitmap_bgra(hbm_color, None) }
}

pub(crate) fn hicon_to_bgra(hicon: HICON) -> Option<(u32, u32, Vec<u8>)> {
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

fn hbitmap_to_render_image(hbm_color: HBITMAP) -> Option<Arc<RenderImage>> {
    let (w, h, bgra) = hbitmap_to_bgra(hbm_color)?;
    bgra_to_render_image(w, h, bgra)
}

fn hicon_to_render_image(hicon: HICON) -> Option<Arc<RenderImage>> {
    let (w, h, bgra) = hicon_to_bgra(hicon)?;
    bgra_to_render_image(w, h, bgra)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_aumid_extracts_modern_shell_icon() {
        let img = extract_aumid_icon(
            "windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel",
        );
        assert!(
            img.is_some(),
            "Windows Settings AUMID icon should resolve via IShellItemImageFactory"
        );
    }
}

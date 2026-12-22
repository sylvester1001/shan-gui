//! Application icon extraction (HICON / AUMID / file icons) and caching.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::RenderImage;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, SIZE, WPARAM},
        Graphics::Gdi::{DeleteObject, HBITMAP},
        Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES,
        System::Com::IBindCtx,
        UI::{
            Shell::{
                ExtractIconExW, IShellItemImageFactory, SHCreateItemFromParsingName, SHFILEINFOW,
                SHGFI_ICON, SHGFI_LARGEICON, SHGetFileInfoW, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
            },
            WindowsAndMessaging::{
                DestroyIcon, GCLP_HICON, GCLP_HICONSM, GetClassLongPtrW, HICON, ICON_BIG,
                ICON_SMALL, ICON_SMALL2, PrivateExtractIconsW, SMTO_ABORTIFHUNG,
                SendMessageTimeoutW, WM_GETICON,
            },
        },
    },
    core::PCWSTR,
};

use super::identity::{WindowIdentity, query_window_identity};
use crate::win32::{
    com::ComGuard,
    icon::{hbitmap_to_bgra, hicon_to_bgra},
    wstr::encode_wide,
};

const HICON_REPROBE_DELAY: Duration = Duration::from_millis(1_500);
const WM_GETICON_TIMEOUT_MS: u32 = 8;
/// Target resolution for extracted desktop / UWP icons (`96x96` keeps 4K 200% Dock icons
/// sharp at both `60px` resting and `84px` wave peak without >2x downscale aliasing in
/// GPUI's `MipLevels: 1` atlas).
const HIGH_RES_ICON_PX: i32 = 96;
/// Maximum 8x8 premultiplied-RGBA Mean Absolute Difference (0..255) for upgrading a
/// low-res per-window `WM_GETICON` (`32x32` / `48x48`) to its `.exe`'s `96x96` Shell icon.
/// Empirically, identical icons across resolutions score ~0..15 while custom per-window
/// icons or generic `.exe` placeholders score ~45..80.
const ICON_MATCH_MAX_MAD: f32 = 24.0;

#[derive(Clone)]
struct CachedWindowHicon {
    hicon_raw: usize,
    image: Option<Arc<RenderImage>>,
    first_seen: Instant,
    reprobed: bool,
}

#[derive(Clone)]
struct CachedExeIcon {
    image: Arc<RenderImage>,
    min_dim: u32,
    thumb8: [f32; 8 * 8 * 4],
}

#[derive(Default)]
pub struct IconCache {
    by_hwnd_hicon: HashMap<isize, CachedWindowHicon>,
    by_exe: HashMap<String, Option<CachedExeIcon>>,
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
        // When a window supplies a low-res HICON (e.g. 32x32 / 48x48 from Electron/Win32)
        // that visually matches its `.exe`'s 96x96 Shell icon, seamlessly upgrade to 96x96
        // while preserving genuinely distinct per-window custom icons.
        if let Some(img) = self.cached_window_hicon(hwnd, ident.exe_path.as_deref(), live_hwnds) {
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
            if let Some(cached) = self.cached_exe_icon(exe_path) {
                return (app_key, Some(cached.image));
            }
        }

        (app_key, None)
    }

    fn cached_exe_icon(&mut self, exe_path: &str) -> Option<CachedExeIcon> {
        if let Some(cached) = self.by_exe.get(exe_path) {
            return cached.clone();
        }
        let extracted = extract_file_icon_bgra(exe_path).and_then(|(w, h, bgra)| {
            let thumb8 = compute_thumb8(&bgra, w, h);
            let image = bgra_to_render_image(w, h, bgra)?;
            Some(CachedExeIcon {
                image,
                min_dim: w.min(h),
                thumb8,
            })
        });
        if self.by_exe.len() > 64 {
            self.by_exe.clear();
        }
        self.by_exe.insert(exe_path.to_string(), extracted.clone());
        extracted
    }

    fn cached_window_hicon(
        &mut self,
        hwnd: HWND,
        exe_path: Option<&str>,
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
        } else if let Some((w, h, bgra)) = hicon.and_then(hicon_to_bgra) {
            let upgraded = if w.min(h) < HIGH_RES_ICON_PX as u32 {
                exe_path.and_then(|exe| {
                    let exe_icon = self.cached_exe_icon(exe)?;
                    if exe_icon.min_dim <= w.min(h) {
                        return None;
                    }
                    let win_thumb = compute_thumb8(&bgra, w, h);
                    (thumb8_mad(&win_thumb, &exe_icon.thumb8) <= ICON_MATCH_MAX_MAD)
                        .then_some(exe_icon.image)
                })
            } else {
                None
            };
            upgraded.or_else(|| bgra_to_render_image(w, h, bgra))
        } else {
            None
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
    let wide = encode_wide(&parsing_name);

    unsafe {
        let _com = ComGuard::sta();

        let factory: IShellItemImageFactory = SHCreateItemFromParsingName::<
            _,
            Option<&IBindCtx>,
            IShellItemImageFactory,
        >(PCWSTR(wide.as_ptr()), None)
        .ok()?;

        let hbmp = factory
            .GetImage(
                SIZE {
                    cx: HIGH_RES_ICON_PX,
                    cy: HIGH_RES_ICON_PX,
                },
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

    if index == 0 {
        if let Some(img) = extract_file_icon(clean_path) {
            return Some(img);
        }
    }

    if let Some(img) = extract_private_icon(clean_path, index, HIGH_RES_ICON_PX) {
        return Some(img);
    }

    let wide = encode_wide(clean_path);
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

fn extract_private_icon(path: &str, index: i32, size_px: i32) -> Option<Arc<RenderImage>> {
    let wide = encode_wide(path);
    if wide.len() > 260 {
        return None;
    }
    let mut buf = [0u16; 260];
    buf[..wide.len()].copy_from_slice(&wide);
    let mut icons = [HICON::default(); 1];
    let mut icon_id = 0u32;
    let count = unsafe {
        PrivateExtractIconsW(
            &buf,
            index,
            size_px,
            size_px,
            Some(&mut icons),
            Some(&mut icon_id),
            0,
        )
    };
    if count == 0 || count == u32::MAX || icons[0].is_invalid() {
        return None;
    }
    let img = hicon_to_render_image(icons[0]);
    unsafe {
        let _ = DestroyIcon(icons[0]);
    }
    img
}

fn extract_shell_file_icon_bgra(path: &str) -> Option<(u32, u32, Vec<u8>)> {
    if path.is_empty() {
        return None;
    }
    let wide = encode_wide(path);
    unsafe {
        let _com = ComGuard::sta();
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName::<
            _,
            Option<&IBindCtx>,
            IShellItemImageFactory,
        >(PCWSTR(wide.as_ptr()), None)
        .ok()?;
        let hbmp = factory
            .GetImage(
                SIZE {
                    cx: HIGH_RES_ICON_PX,
                    cy: HIGH_RES_ICON_PX,
                },
                SIIGBF_ICONONLY,
            )
            .ok()?;
        let bgra = hbitmap_to_bgra(hbmp);
        let _ = DeleteObject(hbmp.into());
        bgra
    }
}

fn extract_file_icon_bgra(path: &str) -> Option<(u32, u32, Vec<u8>)> {
    if let Some(bgra) = extract_shell_file_icon_bgra(path) {
        return Some(bgra);
    }
    let wide = encode_wide(path);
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
    let bgra = hicon_to_bgra(sfi.hIcon);
    unsafe {
        let _ = DestroyIcon(sfi.hIcon);
    }
    bgra
}

pub fn extract_file_icon(path: &str) -> Option<Arc<RenderImage>> {
    let (w, h, bgra) = extract_file_icon_bgra(path)?;
    bgra_to_render_image(w, h, bgra)
}

/// Downsamples a straight-alpha BGRA icon to an 8x8 premultiplied-BGRA fingerprint so
/// visually identical icons across resolutions (`32x32`/`48x48` vs `96x96`) match reliably
/// while transparent-pixel RGB differences never skew the score.
fn compute_thumb8(bgra: &[u8], w: u32, h: u32) -> [f32; 8 * 8 * 4] {
    let mut out = [0.0f32; 8 * 8 * 4];
    let w = w as usize;
    let h = h as usize;
    if w == 0 || h == 0 || bgra.len() < w * h * 4 {
        return out;
    }
    for ty in 0..8 {
        let y0 = ty * h / 8;
        let y1 = ((ty + 1) * h / 8).max(y0 + 1).min(h);
        for tx in 0..8 {
            let x0 = tx * w / 8;
            let x1 = ((tx + 1) * w / 8).max(x0 + 1).min(w);
            let mut sum = [0.0f32; 4];
            let mut count = 0u32;
            for y in y0..y1 {
                for x in x0..x1 {
                    let i = (y * w + x) * 4;
                    let a = bgra[i + 3] as f32;
                    let af = a / 255.0;
                    sum[0] += bgra[i] as f32 * af;
                    sum[1] += bgra[i + 1] as f32 * af;
                    sum[2] += bgra[i + 2] as f32 * af;
                    sum[3] += a;
                    count += 1;
                }
            }
            if count > 0 {
                let inv = 1.0 / count as f32;
                let dst = (ty * 8 + tx) * 4;
                out[dst] = sum[0] * inv;
                out[dst + 1] = sum[1] * inv;
                out[dst + 2] = sum[2] * inv;
                out[dst + 3] = sum[3] * inv;
            }
        }
    }
    out
}

fn thumb8_mad(a: &[f32; 8 * 8 * 4], b: &[f32; 8 * 8 * 4]) -> f32 {
    let total: f32 = a.iter().zip(b.iter()).map(|(x, y)| (x - y).abs()).sum();
    total / a.len() as f32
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
    crate::atlas_image::bgra_to_atlas_image(w, h, bgra)
}

fn hbitmap_to_render_image(hbm_color: HBITMAP) -> Option<Arc<RenderImage>> {
    let (w, h, bgra) = hbitmap_to_bgra(hbm_color)?;
    bgra_to_render_image(w, h, bgra)
}

fn hicon_to_render_image(hicon: HICON) -> Option<Arc<RenderImage>> {
    let (w, h, bgra) = hicon_to_bgra(hicon)?;
    bgra_to_render_image(w, h, bgra)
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

    #[test]
    fn extract_file_icon_resolves_high_res_shell_icon_for_explorer() {
        let img = extract_file_icon("C:\\Windows\\explorer.exe").expect("explorer icon");
        let sz = img.size(0);
        // 96x96 icon + 2px atlas gutter = 98x98.
        assert!(
            sz.width.0 >= HIGH_RES_ICON_PX && sz.height.0 >= HIGH_RES_ICON_PX,
            "expected high-res shell icon (>= {HIGH_RES_ICON_PX}px), got {}x{}",
            sz.width.0,
            sz.height.0
        );
    }

    #[test]
    fn thumb8_mad_matches_same_icon_across_resolutions_and_rejects_different_icons() {
        let make_square = |size: u32, color: [u8; 4]| {
            let mut bgra = vec![0u8; (size * size * 4) as usize];
            let pad = size / 4;
            for y in pad..(size - pad) {
                for x in pad..(size - pad) {
                    let i = ((y * size + x) * 4) as usize;
                    bgra[i..i + 4].copy_from_slice(&color);
                }
            }
            bgra
        };

        let blue_48 = compute_thumb8(&make_square(48, [240, 120, 20, 255]), 48, 48);
        let blue_96 = compute_thumb8(&make_square(96, [240, 120, 20, 255]), 96, 96);
        let red_96 = compute_thumb8(&make_square(96, [20, 40, 240, 255]), 96, 96);

        assert!(
            thumb8_mad(&blue_48, &blue_96) <= ICON_MATCH_MAX_MAD,
            "same icon at 48px vs 96px should match"
        );
        assert!(
            thumb8_mad(&blue_48, &red_96) > ICON_MATCH_MAX_MAD,
            "distinct icon color should not match"
        );
    }
}

//! Safe, cached icon resolution for Jump List entries (deferred & synchronous paths).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use windows::{
    Win32::{
        Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, MAX_PATH, SIZE},
        Graphics::Gdi::DeleteObject,
        Storage::{
            FileSystem::{
                FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
                GetDriveTypeW, SearchPathW,
            },
            Packaging::Appx::{GetPackagePathByFullName, GetPackagesByPackageFamily},
        },
        UI::{
            Shell::{
                Common::ITEMIDLIST, ExtractIconExW, IShellItem, IShellItemImageFactory,
                SHCreateItemFromIDList, SHFILEINFOW, SHGFI_FLAGS, SHGFI_ICON, SHGFI_LARGEICON,
                SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW, SIIGBF_ICONONLY,
            },
            WindowsAndMessaging::{DestroyIcon, HICON},
        },
    },
    core::{Interface, PCWSTR, PWSTR},
};

use super::model::JumpIconSpec;
use super::parse::is_network_path;
use crate::taskbar::popup::IconBitmap;
use crate::win32::{
    icon::{hbitmap_to_bgra, hicon_to_bgra},
    wstr::encode_wide,
};

const MAX_CACHED_ICONS: usize = 256;
const DRIVE_FIXED: u32 = 3;
const DRIVE_RAMDISK: u32 = 6;

static ICON_CACHE: OnceLock<Mutex<HashMap<String, Option<IconBitmap>>>> = OnceLock::new();

fn icon_cache() -> &'static Mutex<HashMap<String, Option<IconBitmap>>> {
    ICON_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn menu_uses_dark_bg() -> bool {
    !crate::glass::bridge::current_theme().uses_dark_ink()
}

fn resource_cache_key(icon_path: &str, icon_index: i32, app_aumid: Option<&str>) -> String {
    let lower_path = icon_path.to_ascii_lowercase();
    if lower_path.starts_with("ms-appx:") || lower_path.starts_with("ms-appdata:") {
        let theme_tag = if menu_uses_dark_bg() { "d" } else { "l" };
        match app_aumid.map(str::trim).filter(|s| !s.is_empty()) {
            Some(aumid) => format!(
                "res:{theme_tag}:{}|{}#{}",
                aumid.to_ascii_lowercase(),
                lower_path,
                icon_index
            ),
            None => format!("res:{theme_tag}:{}#{}", lower_path, icon_index),
        }
    } else {
        format!("res:{}#{}", lower_path, icon_index)
    }
}

/// Pure in-memory O(1) lookup in `ICON_CACHE` for a `JumpIconSpec` (never touches disk or Shell).
/// Returns `Some(cached_result)` on hit (including cached `None`), or `None` on cache miss.
pub(super) fn try_cached_icon(spec: &JumpIconSpec) -> Option<Option<IconBitmap>> {
    let key = match spec {
        JumpIconSpec::Resource {
            icon_path,
            icon_index,
            app_aumid,
            ..
        } => resource_cache_key(icon_path, *icon_index, app_aumid.as_deref()),
        JumpIconSpec::Pidl { cache_key, .. } => {
            if cache_key.is_empty() {
                return None;
            }
            cache_key.clone()
        }
        JumpIconSpec::Path { path, is_dir } => {
            if path.is_empty() {
                return Some(None);
            }
            let dir = infer_is_dir(path, *is_dir);
            if (!dir && needs_per_file_icon(path)) || is_drive_root(path) {
                format!("path:{}", path.to_ascii_lowercase())
            } else {
                attr_icon_spec(path, dir).0
            }
        }
    };
    icon_cache().lock().ok()?.get(&key).cloned()
}

pub(super) fn resolve_or_defer_icon(
    spec: JumpIconSpec,
    resolve_icons_now: bool,
) -> (Option<IconBitmap>, Option<JumpIconSpec>) {
    if let Some(cached) = try_cached_icon(&spec) {
        return (cached, None);
    }
    if resolve_icons_now {
        (resolve_jump_icon(&spec), None)
    } else {
        (None, Some(spec))
    }
}

/// Resolves a deferred [`JumpIconSpec`] on a background COM STA thread, populating `ICON_CACHE`
/// so subsequent menu opens receive the icon synchronously on frame 0.
pub fn resolve_jump_icon(spec: &JumpIconSpec) -> Option<IconBitmap> {
    if let Some(cached) = try_cached_icon(spec) {
        return cached;
    }
    match spec {
        JumpIconSpec::Resource {
            icon_path,
            icon_index,
            app_aumid,
            fallback_path,
        } => icon_for_path_with_hint(
            fallback_path,
            Some(icon_path),
            *icon_index,
            app_aumid.as_deref(),
            None,
        ),
        JumpIconSpec::Pidl {
            pidl_bytes,
            cache_key,
            fallback_path,
            is_dir,
        } => {
            let pidl_icon = if pidl_bytes.len() >= 4 {
                unsafe {
                    SHCreateItemFromIDList::<IShellItem>(pidl_bytes.as_ptr().cast::<ITEMIDLIST>())
                        .ok()
                        .and_then(|item| extract_shell_item_icon(&item, cache_key))
                }
            } else {
                None
            };
            pidl_icon.or_else(|| {
                (!fallback_path.is_empty())
                    .then(|| icon_for_path_with_hint(fallback_path, None, 0, None, *is_dir))
                    .flatten()
            })
        }
        JumpIconSpec::Path { path, is_dir } => {
            let icon = icon_for_path_with_hint(path, None, 0, None, *is_dir);
            // Also record fallback results under the per-file path key so missing/removable
            // `.exe`/`.lnk` entries hit `try_cached_icon` in O(1) on subsequent opens.
            let dir = infer_is_dir(path, *is_dir);
            if (!dir && needs_per_file_icon(path)) || is_drive_root(path) {
                let path_key = format!("path:{}", path.to_ascii_lowercase());
                if let Ok(mut cache) = icon_cache().lock() {
                    if !cache.contains_key(&path_key) {
                        if cache.len() >= MAX_CACHED_ICONS {
                            cache.clear();
                        }
                        cache.insert(path_key, icon.clone());
                    }
                }
            }
            icon
        }
    }
}

pub(super) fn extract_shell_item_icon(item: &IShellItem, cache_key: &str) -> Option<IconBitmap> {
    if !cache_key.is_empty() {
        if let Ok(cache) = icon_cache().lock() {
            if let Some(hit) = cache.get(cache_key) {
                return hit.clone();
            }
        }
    }

    let extracted = unsafe {
        item.cast::<IShellItemImageFactory>().ok().and_then(|factory| {
            let hbmp = factory
                .GetImage(SIZE { cx: 32, cy: 32 }, SIIGBF_ICONONLY)
                .ok()?;
            let res = hbitmap_to_bgra(hbmp).map(|(w, h, bgra)| IconBitmap {
                width: w,
                height: h,
                bgra: Arc::new(bgra),
            });
            let _ = DeleteObject(hbmp.into());
            res
        })
    };

    if !cache_key.is_empty() {
        if let Ok(mut cache) = icon_cache().lock() {
            if cache.len() >= MAX_CACHED_ICONS {
                cache.clear();
            }
            cache.insert(cache_key.to_string(), extracted.clone());
        }
    }
    extracted
}

/// Extracts a normalized Win32 drive root (`"C:\\"`) from a local filesystem path,
/// stripping any `\\?\` verbatim prefix. Returns `None` for UNC paths, URIs, and relative paths.
fn drive_root_from_path(path: &str) -> Option<[u16; 4]> {
    let trimmed = path.trim();
    if trimmed.is_empty() || is_network_path(trimmed) {
        return None;
    }
    let clean = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    let bytes = clean.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some([
            bytes[0].to_ascii_uppercase() as u16,
            b':' as u16,
            b'\\' as u16,
            0,
        ])
    } else {
        None
    }
}

/// Returns `true` only when `path` resides on a mounted fixed or RAM disk (`GetDriveTypeW`),
/// ensuring removable, optical, and network/mapped drives are never probed or woken from sleep.
fn is_safe_local_drive(path: &str) -> bool {
    let Some(root) = drive_root_from_path(path) else {
        return false;
    };
    let kind = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
    kind == DRIVE_FIXED || kind == DRIVE_RAMDISK
}

fn is_drive_root(path: &str) -> bool {
    let clean = path.trim().strip_prefix(r"\\?\").unwrap_or(path.trim());
    let b = clean.as_bytes();
    (b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
        || (b.len() == 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && (b[2] == b'\\' || b[2] == b'/'))
}

/// Extensions whose icon can differ per file and therefore warrant a real-path lookup on
/// safe local fixed drives. Ordinary files & folders reuse icons by extension/attribute.
fn needs_per_file_icon(path: &str) -> bool {
    let Some(ext) = Path::new(path).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "exe" | "lnk" | "ico" | "cur" | "ani" | "scr" | "cpl" | "url" | "appref-ms"
    )
}

fn infer_is_dir(path: &str, is_dir_hint: Option<bool>) -> bool {
    if let Some(dir) = is_dir_hint {
        return dir;
    }
    path.ends_with(['\\', '/']) || Path::new(path).extension().is_none()
}

fn attr_icon_spec(path: &str, is_dir: bool) -> (String, String, FILE_FLAGS_AND_ATTRIBUTES) {
    if is_dir {
        (
            "attr:<dir>".to_string(),
            "folder".to_string(),
            FILE_ATTRIBUTE_DIRECTORY,
        )
    } else if let Some(ext) = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty())
    {
        let lower = ext.to_ascii_lowercase();
        (
            format!("attr:.{lower}"),
            format!("dummy.{lower}"),
            FILE_ATTRIBUTE_NORMAL,
        )
    } else {
        (
            "attr:<file>".to_string(),
            "file".to_string(),
            FILE_ATTRIBUTE_NORMAL,
        )
    }
}

#[cfg(test)]
fn icon_for_path(path: &str, explicit_icon: Option<&str>, icon_index: i32) -> Option<IconBitmap> {
    icon_for_path_with_hint(path, explicit_icon, icon_index, None, None)
}

fn icon_for_path_with_hint(
    path: &str,
    explicit_icon: Option<&str>,
    icon_index: i32,
    app_aumid: Option<&str>,
    is_dir_hint: Option<bool>,
) -> Option<IconBitmap> {
    enum Lookup {
        Resource(String, i32, Option<String>),
        RealPath(String),
        Attributes(String, FILE_FLAGS_AND_ATTRIBUTES),
    }

    let (cache_key, lookup) = if let Some(icon_p) = explicit_icon {
        (
            resource_cache_key(icon_p, icon_index, app_aumid),
            Lookup::Resource(
                icon_p.to_string(),
                icon_index,
                app_aumid.map(str::to_string),
            ),
        )
    } else if path.is_empty() {
        return None;
    } else {
        let is_dir = infer_is_dir(path, is_dir_hint);
        let want_real_path = !is_dir && needs_per_file_icon(path) || is_drive_root(path);
        if want_real_path && is_safe_local_drive(path) {
            let key = format!("path:{}", path.to_ascii_lowercase());
            if let Ok(cache) = icon_cache().lock() {
                if let Some(hit) = cache.get(&key) {
                    return hit.clone();
                }
            }
            if Path::new(path).exists() {
                (key, Lookup::RealPath(path.to_string()))
            } else {
                let (attr_key, dummy, attrs) = attr_icon_spec(path, is_dir);
                (attr_key, Lookup::Attributes(dummy, attrs))
            }
        } else {
            let (attr_key, dummy, attrs) = attr_icon_spec(path, is_dir);
            (attr_key, Lookup::Attributes(dummy, attrs))
        }
    };

    if let Ok(cache) = icon_cache().lock() {
        if let Some(hit) = cache.get(&cache_key) {
            return hit.clone();
        }
    }

    let extracted = match lookup {
        Lookup::Resource(icon_p, idx, aumid) => {
            let primary = resolve_icon_resource_path(&icon_p, aumid.as_deref())
                .and_then(|resolved| extract_resource_or_image_icon(&resolved, idx));
            primary.or_else(|| {
                (!path.is_empty())
                    .then(|| icon_for_path_with_hint(path, None, 0, None, is_dir_hint))
                    .flatten()
            })
        }
        Lookup::RealPath(real) => {
            extract_shell_file_icon_with(&real, FILE_ATTRIBUTE_NORMAL, SHGFI_ICON | SHGFI_LARGEICON)
        }
        Lookup::Attributes(dummy, attrs) => extract_shell_file_icon_with(
            &dummy,
            attrs,
            SHGFI_ICON | SHGFI_LARGEICON | SHGFI_USEFILEATTRIBUTES,
        ),
    };

    if let Ok(mut cache) = icon_cache().lock() {
        if cache.len() >= MAX_CACHED_ICONS {
            cache.clear();
        }
        cache.insert(cache_key, extracted.clone());
    }
    extracted
}

static PACKAGE_ROOT_CACHE: OnceLock<Mutex<HashMap<String, Option<PathBuf>>>> = OnceLock::new();

fn package_family_from_aumid(aumid: &str) -> Option<&str> {
    let family = aumid.trim().split('!').next()?.trim();
    (family.contains('_') && !family.is_empty()).then_some(family)
}

/// Resolves the on-disk install root (`C:\Program Files\WindowsApps\<PackageFullName>`) for an
/// MSIX/UWP package family name using Win32 Appx APIs, cached in memory.
fn msix_package_root(package_family: &str) -> Option<PathBuf> {
    let key = package_family.to_ascii_lowercase();
    let cache = PACKAGE_ROOT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(&key) {
            return hit.clone();
        }
    }

    let resolved = unsafe {
        let wide_family = encode_wide(package_family);
        let mut count: u32 = 0;
        let mut buf_len: u32 = 0;
        let rc = GetPackagesByPackageFamily(
            PCWSTR(wide_family.as_ptr()),
            &mut count,
            None,
            &mut buf_len,
            None,
        );
        if (rc == ERROR_INSUFFICIENT_BUFFER || rc == ERROR_SUCCESS) && count > 0 && buf_len > 0 {
            let mut ptrs = vec![PWSTR::null(); count as usize];
            let mut buf = vec![0u16; buf_len as usize];
            let rc2 = GetPackagesByPackageFamily(
                PCWSTR(wide_family.as_ptr()),
                &mut count,
                Some(ptrs.as_mut_ptr()),
                &mut buf_len,
                Some(PWSTR(buf.as_mut_ptr())),
            );
            if rc2 == ERROR_SUCCESS && count > 0 && !ptrs[0].is_null() {
                let mut path_len: u32 = 0;
                let prc = GetPackagePathByFullName(PCWSTR(ptrs[0].0), &mut path_len, None);
                if (prc == ERROR_INSUFFICIENT_BUFFER || prc == ERROR_SUCCESS) && path_len > 1 {
                    let mut pbuf = vec![0u16; path_len as usize];
                    if GetPackagePathByFullName(
                        PCWSTR(ptrs[0].0),
                        &mut path_len,
                        Some(PWSTR(pbuf.as_mut_ptr())),
                    ) == ERROR_SUCCESS
                    {
                        let s = String::from_utf16_lossy(&pbuf)
                            .trim_end_matches('\0')
                            .to_string();
                        (!s.is_empty()).then(|| PathBuf::from(s))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        }
    };

    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 128 {
            guard.clear();
        }
        guard.insert(key, resolved.clone());
    }
    resolved
}

/// Scores a Windows MRT qualifier suffix (the substring between `<stem>.` and `.<ext>`)
/// so any combination of `scale-*`, `targetsize-*`, `contrast-black/white`, `theme-dark/light`,
/// and `altform-*` picks the sharpest, theme-appropriate asset automatically.
fn score_mrt_qualifiers(qualifiers_lower: &str, dark_bg: bool) -> i32 {
    let mut score = 0i32;

    if qualifiers_lower.contains("targetsize-32") || qualifiers_lower.contains("scale-200") {
        score += 40;
    } else if qualifiers_lower.contains("targetsize-24") || qualifiers_lower.contains("scale-150") {
        score += 36;
    } else if qualifiers_lower.contains("targetsize-48")
        || qualifiers_lower.contains("targetsize-64")
        || qualifiers_lower.contains("scale-400")
    {
        score += 30;
    } else if qualifiers_lower.contains("targetsize-20") || qualifiers_lower.contains("scale-125") {
        score += 26;
    } else if qualifiers_lower.contains("targetsize-16") || qualifiers_lower.contains("scale-100") {
        score += 20;
    }

    let is_for_dark_bg = qualifiers_lower.contains("contrast-black")
        || qualifiers_lower.contains("theme-dark");
    let is_for_light_bg = qualifiers_lower.contains("contrast-white")
        || qualifiers_lower.contains("theme-light")
        || qualifiers_lower.contains("altform-lightunplated");

    if dark_bg {
        if is_for_dark_bg {
            score += 25;
        } else if is_for_light_bg {
            score -= 25;
        } else {
            score += 15;
        }
    } else if is_for_light_bg {
        score += 25;
    } else if is_for_dark_bg {
        score -= 25;
    } else {
        score += 15;
    }

    if qualifiers_lower.contains("altform-unplated") {
        score += 5;
    }
    score
}

/// Resolves Windows MRT qualified asset filenames (e.g. `ProfileIcons/{guid}.png` ->
/// `ProfileIcons/{guid}.scale-200.png`, or `Assets/Standard.png` ->
/// `Assets/Standard.targetsize-32_contrast-black.png`).
fn find_mrt_qualified_file(base: &Path) -> Option<PathBuf> {
    if base.is_file() {
        return Some(base.to_path_buf());
    }
    let parent = base.parent()?;
    let stem_lower = base.file_stem()?.to_str()?.to_ascii_lowercase();
    let ext_lower = base.extension()?.to_str()?.to_ascii_lowercase();
    let prefix = format!("{stem_lower}.");
    let suffix = format!(".{ext_lower}");
    let dark_bg = menu_uses_dark_bg();

    let mut best: Option<(i32, PathBuf)> = None;
    for entry in std::fs::read_dir(parent).ok()?.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let lower = name_str.to_ascii_lowercase();
        if !lower.starts_with(&prefix) || !lower.ends_with(&suffix) {
            continue;
        }
        if lower.len() <= prefix.len() + suffix.len() {
            continue;
        }
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let qualifiers = &lower[prefix.len()..lower.len() - suffix.len()];
        let score = score_mrt_qualifiers(qualifiers, dark_bg);
        if best.as_ref().is_none_or(|(best_score, _)| score > *best_score) {
            best = Some((score, path));
        }
    }
    best.map(|(_, path)| path)
}

fn decode_uri_percent(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn resolve_ms_uri_path(uri: &str, app_aumid: Option<&str>) -> Option<String> {
    let lower = uri.to_ascii_lowercase();
    if lower.starts_with("ms-appx://") {
        let rest = &uri["ms-appx://".len()..];
        let (host, rel) = rest.split_once('/')?;
        let rel = decode_uri_percent(rel.trim_start_matches('/')).replace('/', "\\");
        let family = if !host.is_empty() && host.contains('_') {
            host
        } else {
            package_family_from_aumid(app_aumid?)?
        };
        let root = msix_package_root(family)?;
        let found = find_mrt_qualified_file(&root.join(rel))?;
        return Some(found.to_string_lossy().into_owned());
    }
    if lower.starts_with("ms-appdata:///local/") {
        let rel = decode_uri_percent(&uri["ms-appdata:///local/".len()..]).replace('/', "\\");
        let family = package_family_from_aumid(app_aumid?)?;
        let local_appdata = std::env::var_os("LOCALAPPDATA")?;
        let base = PathBuf::from(local_appdata)
            .join("Packages")
            .join(family)
            .join("LocalState")
            .join(rel);
        let found = find_mrt_qualified_file(&base)?;
        return Some(found.to_string_lossy().into_owned());
    }
    if lower.starts_with("file:///") {
        let local = decode_uri_percent(&uri["file:///".len()..]).replace('/', "\\");
        if is_safe_local_drive(&local) {
            return find_mrt_qualified_file(Path::new(&local))
                .map(|p| p.to_string_lossy().into_owned());
        }
    }
    None
}

/// Resolves an explicit icon resource path (`ms-appx:///`, `ms-appdata:///`, `file:///`,
/// local path, or bare system filename like `"explorer.exe"` via `SearchPathW`).
fn resolve_icon_resource_path(raw: &str, app_aumid: Option<&str>) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty() || is_network_path(trimmed) {
        return None;
    }
    if let Some(uri_resolved) = resolve_ms_uri_path(trimmed, app_aumid) {
        return Some(uri_resolved);
    }
    if trimmed.contains('\\') || trimmed.contains('/') {
        if !is_safe_local_drive(trimmed) {
            return None;
        }
        return find_mrt_qualified_file(Path::new(trimmed))
            .map(|p| p.to_string_lossy().into_owned());
    }
    let wide = encode_wide(trimmed);
    let mut buf = [0u16; MAX_PATH as usize];
    let len = unsafe { SearchPathW(None, PCWSTR(wide.as_ptr()), None, Some(&mut buf), None) };
    if len == 0 || (len as usize) >= buf.len() {
        return None;
    }
    let found = String::from_utf16_lossy(&buf[..len as usize]);
    Path::new(&found).is_file().then_some(found)
}

fn is_raster_image_path(file_path: &str) -> bool {
    let Some(ext) = Path::new(file_path).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "bmp" | "webp" | "gif"
    )
}

fn extract_resource_or_image_icon(file_path: &str, index: i32) -> Option<IconBitmap> {
    if is_raster_image_path(file_path) {
        return load_image_file_icon(Path::new(file_path));
    }
    extract_resource_icon(file_path, index).or_else(|| {
        Path::new(file_path)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("ico"))
            .then(|| load_image_file_icon(Path::new(file_path)))
            .flatten()
    })
}

fn load_image_file_icon(path: &Path) -> Option<IconBitmap> {
    let img = image::open(path).ok()?;
    let rgba = if img.width() > 32 || img.height() > 32 {
        img.resize(32, 32, image::imageops::FilterType::Lanczos3)
            .into_rgba8()
    } else {
        img.into_rgba8()
    };
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let mut bgra = rgba.into_raw();
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    Some(IconBitmap {
        width: w,
        height: h,
        bgra: Arc::new(bgra),
    })
}

fn extract_resource_icon(file_path: &str, index: i32) -> Option<IconBitmap> {
    let wide = encode_wide(file_path);
    unsafe {
        let mut small = HICON::default();
        let mut large = HICON::default();
        let count = ExtractIconExW(
            PCWSTR(wide.as_ptr()),
            index,
            Some(&mut large),
            Some(&mut small),
            1,
        );
        if count == 0 {
            return None;
        }
        // Prefer 32px icon for crisp bilinear downscale at 150%+ DPI; fall back to 16px small.
        let chosen = if !large.is_invalid() { large } else { small };
        let res = hicon_to_bgra(chosen).map(|(w, h, bgra)| IconBitmap {
            width: w,
            height: h,
            bgra: Arc::new(bgra),
        });
        if !large.is_invalid() {
            let _ = DestroyIcon(large);
        }
        if !small.is_invalid() {
            let _ = DestroyIcon(small);
        }
        res
    }
}

fn extract_shell_file_icon_with(
    lookup_str: &str,
    attrs: FILE_FLAGS_AND_ATTRIBUTES,
    flags: SHGFI_FLAGS,
) -> Option<IconBitmap> {
    let wide = encode_wide(lookup_str);
    unsafe {
        let mut shfi = SHFILEINFOW::default();
        let ok = SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            attrs,
            Some(&mut shfi),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            flags,
        );
        if ok == 0 || shfi.hIcon.is_invalid() {
            None
        } else {
            let res = hicon_to_bgra(shfi.hIcon).map(|(w, h, bgra)| IconBitmap {
                width: w,
                height: h,
                bgra: Arc::new(bgra),
            });
            let _ = DestroyIcon(shfi.hIcon);
            res
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_type_and_per_file_icon_classification() {
        assert!(drive_root_from_path(r"C:\Windows\notepad.exe").is_some());
        assert!(drive_root_from_path(r"\\?\D:\Projects\foo").is_some());
        assert!(drive_root_from_path(r"\\server\share\doc.txt").is_none());
        assert!(
            drive_root_from_path("knownfolder:{374DE290-123F-4565-9164-39C4925E467B}").is_none()
        );
        assert!(is_safe_local_drive(r"C:\Windows"));
        assert!(!is_safe_local_drive(r"\\server\share\file.vmx"));
        assert!(!is_safe_local_drive("ms-settings:display"));

        assert!(is_drive_root(r"C:\"));
        assert!(is_drive_root(r"\\?\F:\"));
        assert!(!is_drive_root(r"F:\projects"));

        assert!(needs_per_file_icon(r"C:\App\tool.exe"));
        assert!(needs_per_file_icon(r"C:\App\shortcut.LNK"));
        assert!(needs_per_file_icon(r"C:\App\custom.ico"));
        assert!(!needs_per_file_icon(r"E:\VMs\Ubuntu.vmx"));
        assert!(!needs_per_file_icon(r"F:\projects\shan-gui\src\main.rs"));
        assert!(!needs_per_file_icon(r"F:\projects\shan-gui"));
    }

    #[test]
    fn bare_system_icon_name_resolves_via_search_path() {
        let resolved = resolve_icon_resource_path("explorer.exe", None);
        assert!(
            resolved
                .as_deref()
                .is_some_and(|p| p.to_ascii_lowercase().ends_with(r"\explorer.exe")),
            "expected SearchPathW to resolve explorer.exe, got {resolved:?}"
        );
        let icon = icon_for_path("", Some("explorer.exe"), 0);
        assert!(icon.is_some(), "bare explorer.exe icon 0 should extract cleanly");
    }

    #[test]
    fn ms_appx_uri_resolves_mrt_qualified_png_when_package_installed() {
        // Windows Terminal ships on Windows 11 with MRT `.scale-200.png` ProfileIcons.
        let wt_aumid = "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App";
        if let Some(resolved) = resolve_icon_resource_path(
            "ms-appx:///ProfileIcons/{61c54bbd-c2c6-5271-96e7-009a87ff44bf}.png",
            Some(wt_aumid),
        ) {
            let icon = extract_resource_or_image_icon(&resolved, 0);
            assert!(
                icon.is_some(),
                "expected PNG icon at {resolved} to decode cleanly"
            );
        }

        // Windows Calculator ships with `.targetsize-32_contrast-black/white.png` Jump List icons.
        let calc_aumid = "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App";
        if let Some(resolved) =
            resolve_icon_resource_path("ms-appx:///Assets/Standard.png", Some(calc_aumid))
        {
            let icon = extract_resource_or_image_icon(&resolved, 0);
            assert!(
                icon.is_some(),
                "expected Calculator MRT icon at {resolved} to decode cleanly"
            );
        }
    }
}

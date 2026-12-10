//! Safe, cached icon resolution for Jump List entries (deferred & synchronous paths).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use windows::{
    Win32::{
        Foundation::{MAX_PATH, SIZE},
        Graphics::Gdi::DeleteObject,
        Storage::FileSystem::{
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
            GetDriveTypeW, SearchPathW,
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
    core::{Interface, PCWSTR},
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

/// Pure in-memory O(1) lookup in `ICON_CACHE` for a `JumpIconSpec` (never touches disk or Shell).
/// Returns `Some(cached_result)` on hit (including cached `None`), or `None` on cache miss.
pub(super) fn try_cached_icon(spec: &JumpIconSpec) -> Option<Option<IconBitmap>> {
    let key = match spec {
        JumpIconSpec::Resource {
            icon_path,
            icon_index,
        } => format!("res:{}#{}", icon_path.to_ascii_lowercase(), icon_index),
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
        } => icon_for_path_with_hint("", Some(icon_path), *icon_index, None),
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
                    .then(|| icon_for_path_with_hint(fallback_path, None, 0, *is_dir))
                    .flatten()
            })
        }
        JumpIconSpec::Path { path, is_dir } => {
            let icon = icon_for_path_with_hint(path, None, 0, *is_dir);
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
    icon_for_path_with_hint(path, explicit_icon, icon_index, None)
}

fn icon_for_path_with_hint(
    path: &str,
    explicit_icon: Option<&str>,
    icon_index: i32,
    is_dir_hint: Option<bool>,
) -> Option<IconBitmap> {
    enum Lookup {
        Resource(String, i32),
        RealPath(String),
        Attributes(String, FILE_FLAGS_AND_ATTRIBUTES),
    }

    let (cache_key, lookup) = if let Some(icon_p) = explicit_icon {
        (
            format!("res:{}#{}", icon_p.to_ascii_lowercase(), icon_index),
            Lookup::Resource(icon_p.to_string(), icon_index),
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
        Lookup::Resource(icon_p, idx) => {
            resolve_icon_resource_path(&icon_p).and_then(|r| extract_resource_icon(&r, idx))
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

/// Resolves an explicit icon resource path for `ExtractIconExW`, expanding bare system
/// filenames (like `"explorer.exe"` or `"shell32.dll"`) via Win32 `SearchPathW`.
fn resolve_icon_resource_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty() || is_network_path(trimmed) {
        return None;
    }
    if trimmed.contains('\\') || trimmed.contains('/') {
        if !is_safe_local_drive(trimmed) {
            return None;
        }
        return Path::new(trimmed).is_file().then(|| trimmed.to_string());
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
        let resolved = resolve_icon_resource_path("explorer.exe");
        assert!(
            resolved
                .as_deref()
                .is_some_and(|p| p.to_ascii_lowercase().ends_with(r"\explorer.exe")),
            "expected SearchPathW to resolve explorer.exe, got {resolved:?}"
        );
        let icon = icon_for_path("", Some("explorer.exe"), 0);
        assert!(icon.is_some(), "bare explorer.exe icon 0 should extract cleanly");
    }
}

//! OLE structured-storage & COM stream parsers for `.automaticDestinations-ms` and
//! `.customDestinations-ms` Jump List files.

use std::path::Path;

use windows::{
    Win32::{
        Foundation::{HGLOBAL, MAX_PATH, PROPERTYKEY},
        Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, WIN32_FIND_DATAW},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IPersistStream, IStream,
                STGM_READ, STGM_SHARE_EXCLUSIVE, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET,
                StructuredStorage::{
                    CreateILockBytesOnHGlobal, CreateStreamOnHGlobal, IStorage, PropVariantClear,
                    PropVariantToStringAlloc, StgOpenStorageOnILockBytes,
                },
            },
            SystemServices::SFGAO_FLAGS,
            Variant::VT_BOOL,
        },
        UI::Shell::{
            IShellItem, IShellLinkW, PropertiesSystem::IPropertyStore, SHCreateItemFromIDList,
            SHLoadIndirectString, SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY, SLGP_RAWPATH, ShellLink,
        },
    },
    core::{GUID, Interface, PCWSTR, w},
};

use super::dest_list::{DestEntry, ParsedDestList, parse_dest_list};
use super::icons::{extract_shell_item_icon, resolve_or_defer_icon};
use super::launch::clone_pidl_bytes;
use super::model::{
    JumpIconSpec, JumpLaunchTarget, JumpListItem, JumpListSection, KnownDirective, ParsedCustom,
};
use crate::win32::wstr::{encode_wide, take_pwstr, utf16_z_to_string};

const CUSTOM_FOOTER_MAGIC: u32 = 0xBABF_FBAB;

/// `CLSID_ShellLink` = `{00021401-0000-0000-C000-000000000046}`
const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_C000_000000000046);
/// `CLSID_ShellItem` = `{9AC9FBE1-E0A2-4AD6-B4EE-E212013EA917}`
const CLSID_SHELL_ITEM: GUID = GUID::from_u128(0x9AC9FBE1_E0A2_4AD6_B4EE_E212013EA917);

/// `PKEY_Title` = `{F29F85E0-4FF9-1068-AB91-08002B27B3D9}, 2`
const PKEY_TITLE: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xF29F85E0_4FF9_1068_AB91_08002B27B3D9),
    pid: 2,
};

/// `PKEY_AppUserModel_IsDestListSeparator` = `{9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3}, 6`
/// `PKEY_AppUserModel_ID` = `{9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3}, 5`
const PKEY_APP_USER_MODEL_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3),
    pid: 5,
};

/// `PKEY_AppUserModel_IsDestListSeparator` = `{9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3}, 6`
const PKEY_IS_SEPARATOR: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3),
    pid: 6,
};

/// `PKEY_AppUserModel_DestListLogoUri` = `{9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3}, 29`
/// Stores `ms-appx:///...png` / image URIs for WinRT & MSIX Jump List entries (Windows Terminal,
/// Muse, Microsoft Store, etc.).
const PKEY_DEST_LIST_LOGO_URI: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3),
    pid: 29,
};

pub(super) fn read_automatic_destinations(path: &Path) -> Option<(IStorage, ParsedDestList)> {
    // Read the compound file sequentially into RAM (full Win32 read/write/delete sharing)
    // and open OLE structured storage on an in-memory `ILockBytes`, avoiding `STGM_TRANSACTED`
    // scratch snapshots and Explorer share-violation retries.
    let bytes = std::fs::read(path).ok()?;
    unsafe {
        let lock_bytes = CreateILockBytesOnHGlobal(None, true).ok()?;
        let mut written = 0u32;
        lock_bytes
            .WriteAt(0, bytes.as_ptr().cast(), bytes.len() as u32, Some(&mut written))
            .ok()?;
        let stg: IStorage = StgOpenStorageOnILockBytes(
            &lock_bytes,
            None,
            STGM_READ | STGM_SHARE_EXCLUSIVE,
            None,
            None,
        )
        .ok()?;
        // OLE structured storage mandates `STGM_SHARE_EXCLUSIVE` when opening child streams.
        let dest_stream = stg
            .OpenStream(w!("DestList"), None, STGM_READ | STGM_SHARE_EXCLUSIVE, 0)
            .ok()?;
        let dest_bytes = read_entire_stream(&dest_stream)?;
        let parsed = parse_dest_list(&dest_bytes)?;
        Some((stg, parsed))
    }
}

pub(super) fn resolve_auto_entry(
    stg: &IStorage,
    entry: &DestEntry,
    app_aumid: Option<&str>,
    resolve_icons_now: bool,
) -> Option<JumpListItem> {
    let stream_name = format!("{:x}", entry.entry_id);
    let wide_name = encode_wide(&stream_name);
    let stream = unsafe {
        stg.OpenStream(
            PCWSTR(wide_name.as_ptr()),
            None,
            STGM_READ | STGM_SHARE_EXCLUSIVE,
            0,
        )
        .ok()
    };

    if let Some(stream) = stream {
        if let Some(mut item) = load_shell_link_from_stream(
            &stream,
            Some(&entry.path),
            app_aumid,
            false,
            resolve_icons_now,
        ) {
            if item.title.is_empty() {
                item.title = fallback_title_from_path(&entry.path);
            }
            if !item.title.is_empty() {
                return Some(item);
            }
        }
    }

    // Fallback: use the DestList path directly if the embedded stream could not be loaded.
    if entry.path.is_empty() || entry.path.starts_with("knownfolder:") {
        return None;
    }
    let title = fallback_title_from_path(&entry.path);
    if title.is_empty() {
        return None;
    }
    let spec = JumpIconSpec::Path {
        path: entry.path.clone(),
        is_dir: None,
    };
    let (icon, icon_spec) = resolve_or_defer_icon(spec, resolve_icons_now);
    Some(JumpListItem {
        title,
        icon,
        icon_spec,
        target: JumpLaunchTarget::PathOrUri(entry.path.clone()),
    })
}

pub(super) fn read_custom_destinations(
    path: &Path,
    app_aumid: Option<&str>,
    resolve_icons_now: bool,
) -> Option<ParsedCustom> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() < 12 {
        return None;
    }
    let stream = create_mem_stream(&bytes)?;

    let _version = stream_read_u32(&stream)?;
    let cat_count = stream_read_u32(&stream)?.min(32);
    let _reserved = stream_read_u32(&stream)?;

    let mut categories = Vec::new();
    let mut tasks = Vec::new();
    let mut known = KnownDirective::Unspecified;

    for _ in 0..cat_count {
        let Some(cat_type) = stream_read_u32(&stream) else {
            break;
        };
        match cat_type {
            // Custom named category
            0 => {
                let Some(title_chars) = stream_read_u16(&stream) else {
                    break;
                };
                let Some(raw_title) = stream_read_utf16(&stream, title_chars as usize) else {
                    break;
                };
                let title = resolve_indirect_string(&raw_title);
                let Some(item_count) = stream_read_u32(&stream) else {
                    break;
                };
                let mut items = Vec::new();
                for _ in 0..item_count.min(64) {
                    let Some(clsid) = stream_read_guid(&stream) else {
                        break;
                    };
                    if let Some(item) =
                        load_custom_object(&stream, clsid, app_aumid, resolve_icons_now)
                    {
                        items.push(item);
                    }
                }
                if !items.is_empty() && !title.is_empty() {
                    categories.push(JumpListSection { title, items });
                }
                let footer = stream_read_u32(&stream).unwrap_or(0);
                if footer != CUSTOM_FOOTER_MAGIC {
                    break;
                }
            }
            // Known category directive (1 = Frequent, 2 = Recent, 0xFFFF_FFFF = Hidden/Custom)
            1 => {
                let Some(known_id) = stream_read_u32(&stream) else {
                    break;
                };
                known = match known_id {
                    1 => KnownDirective::Frequent,
                    2 => KnownDirective::Recent,
                    _ => KnownDirective::Hidden,
                };
                let footer = stream_read_u32(&stream).unwrap_or(0);
                if footer != CUSTOM_FOOTER_MAGIC {
                    break;
                }
            }
            // Tasks ("任务")
            2 => {
                let Some(item_count) = stream_read_u32(&stream) else {
                    break;
                };
                for _ in 0..item_count.min(32) {
                    let Some(clsid) = stream_read_guid(&stream) else {
                        break;
                    };
                    if let Some(item) =
                        load_custom_object(&stream, clsid, app_aumid, resolve_icons_now)
                    {
                        tasks.push(item);
                    }
                }
                let footer = stream_read_u32(&stream).unwrap_or(0);
                if footer != CUSTOM_FOOTER_MAGIC {
                    break;
                }
            }
            _ => break,
        }
    }

    Some(ParsedCustom {
        categories,
        tasks,
        known,
    })
}

fn load_custom_object(
    stream: &IStream,
    clsid: GUID,
    app_aumid: Option<&str>,
    resolve_icons_now: bool,
) -> Option<JumpListItem> {
    if clsid == CLSID_SHELL_LINK {
        load_shell_link_from_stream(stream, None, app_aumid, true, resolve_icons_now)
    } else if clsid == CLSID_SHELL_ITEM {
        load_shell_item_from_stream(stream, resolve_icons_now)
    } else {
        // Attempt generic `IPersistStream` load so the stream cursor still advances cleanly.
        unsafe {
            if let Ok(persist) =
                CoCreateInstance::<_, IPersistStream>(&clsid, None, CLSCTX_INPROC_SERVER)
            {
                let _ = persist.Load(stream);
            }
        }
        None
    }
}

fn load_shell_item_from_stream(
    stream: &IStream,
    resolve_icons_now: bool,
) -> Option<JumpListItem> {
    let (title, path, is_dir) = unsafe {
        let item: IShellItem =
            CoCreateInstance(&CLSID_SHELL_ITEM, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistStream = item.cast().ok()?;
        persist.Load(stream).ok()?;
        let title = item
            .GetDisplayName(SIGDN_NORMALDISPLAY)
            .ok()
            .map(|p| take_pwstr(p))
            .unwrap_or_default();
        let path = item
            .GetDisplayName(SIGDN_FILESYSPATH)
            .ok()
            .map(|p| take_pwstr(p))
            .unwrap_or_default();
        let sfgao_folder = SFGAO_FLAGS(0x2000_0000);
        let is_dir = item
            .GetAttributes(sfgao_folder)
            .map(|attrs| (attrs.0 & sfgao_folder.0) != 0)
            .unwrap_or(false);
        (title, path, is_dir)
    };
    if title.is_empty() || path.is_empty() {
        return None;
    }
    let spec = JumpIconSpec::Path {
        path: path.clone(),
        is_dir: Some(is_dir),
    };
    let (icon, icon_spec) = resolve_or_defer_icon(spec, resolve_icons_now);
    Some(JumpListItem {
        title,
        icon,
        icon_spec,
        target: JumpLaunchTarget::PathOrUri(path),
    })
}

fn prop_string(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    unsafe {
        let mut pv = store.GetValue(key).ok()?;
        let raw = PropVariantToStringAlloc(&pv).ok().map(take_pwstr);
        let _ = PropVariantClear(&mut pv);
        raw.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }
}

fn load_shell_link_from_stream(
    stream: &IStream,
    hint_path: Option<&str>,
    app_aumid: Option<&str>,
    require_explicit_title: bool,
    resolve_icons_now: bool,
) -> Option<JumpListItem> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistStream = link.cast().ok()?;
        persist.Load(stream).ok()?;

        let prop_store = link.cast::<IPropertyStore>().ok();

        // Check `PKEY_AppUserModel_IsDestListSeparator` (task separator rows).
        if let Some(ref store) = prop_store {
            if let Ok(mut pv) = store.GetValue(&PKEY_IS_SEPARATOR) {
                let is_sep = pv.Anonymous.Anonymous.vt == VT_BOOL
                    && pv.Anonymous.Anonymous.Anonymous.boolVal.as_bool();
                let _ = PropVariantClear(&mut pv);
                if is_sep {
                    return None;
                }
            }
        }

        // 1. Read PKEY_Title, PKEY_AppUserModel_DestListLogoUri, and PKEY_AppUserModel_ID.
        let prop_title = prop_store
            .as_ref()
            .and_then(|store| prop_string(store, &PKEY_TITLE))
            .map(|s| resolve_indirect_string(&s))
            .filter(|s| !s.trim().is_empty());
        let logo_uri = prop_store
            .as_ref()
            .and_then(|store| prop_string(store, &PKEY_DEST_LIST_LOGO_URI))
            .map(|s| expand_env_vars(&s));
        let item_aumid = prop_store
            .as_ref()
            .and_then(|store| prop_string(store, &PKEY_APP_USER_MODEL_ID))
            .or_else(|| app_aumid.map(str::to_string));

        if require_explicit_title && prop_title.is_none() {
            return None;
        }

        // 2. Read raw target path, stored file attributes, arguments, working dir, icon location, and IDList.
        let mut path_buf = [0u16; MAX_PATH as usize];
        let mut find_data = WIN32_FIND_DATAW::default();
        let _ = link.GetPath(&mut path_buf, &mut find_data, SLGP_RAWPATH.0 as u32);
        let raw_target_path = expand_env_vars(&utf16_z_to_string(&path_buf));
        let link_is_dir = if find_data.dwFileAttributes != 0 {
            Some((find_data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0)
        } else {
            None
        };

        let mut args_buf = [0u16; 1024];
        let _ = link.GetArguments(&mut args_buf);
        let args = utf16_z_to_string(&args_buf);

        let mut wd_buf = [0u16; MAX_PATH as usize];
        let _ = link.GetWorkingDirectory(&mut wd_buf);
        let working_dir = expand_env_vars(&utf16_z_to_string(&wd_buf));

        let mut icon_buf = [0u16; MAX_PATH as usize];
        let mut icon_index: i32 = 0;
        let _ = link.GetIconLocation(&mut icon_buf, &mut icon_index);
        let icon_path = expand_env_vars(&utf16_z_to_string(&icon_buf));

        let pidl_ptr = link.GetIDList().ok();
        let pidl_bytes = pidl_ptr.and_then(|p| clone_pidl_bytes(p));

        let hint = hint_path.unwrap_or("");
        let is_unc = is_network_path(&raw_target_path) || is_network_path(hint);
        let is_known_folder = hint.starts_with("knownfolder:");

        // 3. Resolve localized display title from PIDL ONLY for KnownFolders
        //    (Desktop/Downloads/Documents/Pictures/Music/Videos) and virtual Shell items.
        //    Icon extraction is deferred via `JumpIconSpec` when `resolve_icons_now` is false.
        let mut pidl_title = None;
        let mut pidl_icon = None;
        let is_special_pidl = !is_unc && (is_known_folder || raw_target_path.is_empty());
        let pidl_cache_key = if is_special_pidl {
            if !hint.is_empty() {
                format!("pidl:{}", hint.to_ascii_lowercase())
            } else if !raw_target_path.is_empty() {
                format!("pidl:{}", raw_target_path.to_ascii_lowercase())
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        if let Some(p) = pidl_ptr {
            if is_special_pidl
                && (prop_title.is_none() || (resolve_icons_now && icon_path.is_empty()))
            {
                let item = SHCreateItemFromIDList::<IShellItem>(p).ok();
                if let Some(ref item) = item {
                    if prop_title.is_none() {
                        pidl_title = item
                            .GetDisplayName(SIGDN_NORMALDISPLAY)
                            .ok()
                            .map(|pw| take_pwstr(pw))
                            .filter(|s| !s.is_empty());
                    }
                }
                if resolve_icons_now {
                    if let Some(item) = item {
                        if icon_path.is_empty() {
                            pidl_icon = extract_shell_item_icon(&item, &pidl_cache_key);
                        }
                    }
                }
            }
            CoTaskMemFree(Some(p.cast()));
        }

        // 4. Final display title priority: PKEY_Title > PIDL localized display name > Description > filename.
        let title = prop_title
            .or(pidl_title)
            .or_else(|| {
                let mut desc_buf = [0u16; 260];
                let _ = link.GetDescription(&mut desc_buf);
                let d = resolve_indirect_string(&utf16_z_to_string(&desc_buf));
                (!d.is_empty()).then_some(d)
            })
            .or_else(|| {
                let src = if !raw_target_path.is_empty() {
                    raw_target_path.as_str()
                } else {
                    hint
                };
                let f = fallback_title_from_path(src);
                (!f.is_empty()).then_some(f)
            })?;

        // 5. Final icon priority: DestListLogoUri (ms-appx:/image) > explicit icon_location >
        //    PIDL ShellItem icon > safe path/ext icon.
        let src_path = if !raw_target_path.is_empty() {
            raw_target_path.as_str()
        } else {
            hint
        };
        let (icon, icon_spec) = if let Some(uri) = logo_uri {
            let fallback_path = if !icon_path.is_empty() {
                icon_path
            } else {
                src_path.to_string()
            };
            let spec = JumpIconSpec::Resource {
                icon_path: uri,
                icon_index: 0,
                app_aumid: item_aumid,
                fallback_path,
            };
            resolve_or_defer_icon(spec, resolve_icons_now)
        } else if !icon_path.is_empty() {
            let spec = JumpIconSpec::Resource {
                icon_path,
                icon_index,
                app_aumid: item_aumid,
                fallback_path: src_path.to_string(),
            };
            resolve_or_defer_icon(spec, resolve_icons_now)
        } else if pidl_icon.is_some() {
            (pidl_icon, None)
        } else if is_special_pidl {
            if let Some(bytes) = pidl_bytes.clone() {
                let spec = JumpIconSpec::Pidl {
                    pidl_bytes: bytes,
                    cache_key: pidl_cache_key,
                    fallback_path: src_path.to_string(),
                    is_dir: link_is_dir,
                };
                resolve_or_defer_icon(spec, resolve_icons_now)
            } else if !src_path.is_empty() {
                let spec = JumpIconSpec::Path {
                    path: src_path.to_string(),
                    is_dir: link_is_dir,
                };
                resolve_or_defer_icon(spec, resolve_icons_now)
            } else {
                (None, None)
            }
        } else if !src_path.is_empty() {
            let spec = JumpIconSpec::Path {
                path: src_path.to_string(),
                is_dir: link_is_dir,
            };
            resolve_or_defer_icon(spec, resolve_icons_now)
        } else {
            (None, None)
        };

        let target_path = if !raw_target_path.is_empty() {
            raw_target_path
        } else if !is_known_folder && !hint.is_empty() {
            hint.to_string()
        } else {
            String::new()
        };

        if target_path.is_empty() && pidl_bytes.is_none() {
            return None;
        }

        Some(JumpListItem {
            title,
            icon,
            icon_spec,
            target: JumpLaunchTarget::ShellLink {
                target_path,
                args,
                working_dir,
                pidl_bytes,
            },
        })
    }
}

fn resolve_indirect_string(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.starts_with('@') {
        return trimmed.to_string();
    }
    let wide = encode_wide(trimmed);
    let mut out = [0u16; 512];
    unsafe {
        if SHLoadIndirectString(PCWSTR(wide.as_ptr()), &mut out, None).is_ok() {
            let resolved = utf16_z_to_string(&out);
            if !resolved.is_empty() {
                return resolved;
            }
        }
    }
    trimmed.to_string()
}

pub(super) fn expand_env_vars(input: &str) -> String {
    if !input.contains('%') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let var = &after[..end];
            if !var.is_empty() {
                if let Ok(val) = std::env::var(var) {
                    out.push_str(&val);
                } else {
                    out.push('%');
                    out.push_str(var);
                    out.push('%');
                }
            }
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

pub(super) fn is_network_path(path: &str) -> bool {
    path.starts_with(r"\\") && !path.starts_with(r"\\?\")
}

fn fallback_title_from_path(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.len() == 2 && trimmed.ends_with(':') {
        return format!("{trimmed}\\");
    }
    Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| trimmed.to_string())
}

fn create_mem_stream(bytes: &[u8]) -> Option<IStream> {
    unsafe {
        let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true).ok()?;
        let mut written = 0u32;
        stream
            .Write(bytes.as_ptr().cast(), bytes.len() as u32, Some(&mut written))
            .ok()
            .ok()?;
        stream.Seek(0, STREAM_SEEK_SET, None).ok()?;
        Some(stream)
    }
}

fn read_entire_stream(stream: &IStream) -> Option<Vec<u8>> {
    unsafe {
        let mut stat = STATSTG::default();
        stream.Stat(&mut stat, STATFLAG_NONAME).ok()?;
        let len = (stat.cbSize as usize).min(2 * 1024 * 1024);
        let mut buf = vec![0u8; len];
        let mut read = 0u32;
        let _ = stream.Read(buf.as_mut_ptr().cast(), len as u32, Some(&mut read));
        buf.truncate(read as usize);
        Some(buf)
    }
}

fn stream_read_exact(stream: &IStream, dst: &mut [u8]) -> bool {
    let mut read = 0u32;
    let hr = unsafe { stream.Read(dst.as_mut_ptr().cast(), dst.len() as u32, Some(&mut read)) };
    hr.is_ok() && read as usize == dst.len()
}

fn stream_read_u16(stream: &IStream) -> Option<u16> {
    let mut buf = [0u8; 2];
    stream_read_exact(stream, &mut buf).then(|| u16::from_le_bytes(buf))
}

fn stream_read_u32(stream: &IStream) -> Option<u32> {
    let mut buf = [0u8; 4];
    stream_read_exact(stream, &mut buf).then(|| u32::from_le_bytes(buf))
}

fn stream_read_guid(stream: &IStream) -> Option<GUID> {
    let mut buf = [0u8; 16];
    if !stream_read_exact(stream, &mut buf) {
        return None;
    }
    Some(GUID::from_values(
        u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
        u16::from_le_bytes([buf[4], buf[5]]),
        u16::from_le_bytes([buf[6], buf[7]]),
        [
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ],
    ))
}

fn stream_read_utf16(stream: &IStream, chars: usize) -> Option<String> {
    if chars > 4096 {
        return None;
    }
    let mut bytes = vec![0u8; chars * 2];
    if !stream_read_exact(stream, &mut bytes) {
        return None;
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    Some(String::from_utf16_lossy(&units))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_and_env_helpers_behave_safely() {
        assert!(is_network_path(r"\\192.168.8.245\share\file.txt"));
        assert!(!is_network_path(r"\\?\C:\Users\admin\file.txt"));
        assert!(!is_network_path(r"C:\Users\admin\file.txt"));
        assert_eq!(fallback_title_from_path(r"F:\projects\shan-gui\"), "shan-gui");
        assert_eq!(fallback_title_from_path(r"D:\"), r"D:\");
    }
}

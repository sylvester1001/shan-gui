//! Reads Windows 11 promoted notification-area icon preferences from
//! `HKCU\Control Panel\NotifyIconSettings` so ShanGui respects which tray icons the user
//! chose to display directly on the taskbar next to `^`.

use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW,
    RegGetValueW, RegOpenKeyExW,
};
use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::{GUID, PCWSTR, PWSTR, w};

use super::protocol::WireGuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromotedRule {
    pub icon_guid: Option<String>,
    pub exe_path_lower: Option<String>,
    pub uid: Option<u32>,
}

/// Reads all `IsPromoted == 1` entries from `HKCU\Control Panel\NotifyIconSettings`.
pub fn load_promoted_rules() -> Vec<PromotedRule> {
    let mut rules = Vec::new();
    unsafe {
        let mut root = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!(r"Control Panel\NotifyIconSettings"),
            Some(0),
            KEY_READ,
            &mut root,
        )
        .is_err()
        {
            return rules;
        }

        let mut index = 0u32;
        let mut name_buf = [0u16; 256];
        loop {
            let mut name_len = name_buf.len() as u32;
            let status = RegEnumKeyExW(
                root,
                index,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            );
            index += 1;
            if status.is_err() {
                break;
            }
            if name_len == 0 {
                continue;
            }
            let mut sub = HKEY::default();
            if RegOpenKeyExW(
                root,
                PCWSTR(name_buf.as_ptr()),
                Some(0),
                KEY_READ,
                &mut sub,
            )
            .is_err()
            {
                continue;
            }

            if reg_read_u32(sub, w!("IsPromoted")) == Some(1) {
                let icon_guid = reg_read_string(sub, w!("IconGuid"))
                    .map(|s| s.trim().to_ascii_uppercase())
                    .filter(|s| !s.is_empty());
                let exe_path_lower = reg_read_string(sub, w!("ExecutablePath"))
                    .map(|raw| normalize_tray_exe_path(&resolve_known_folder_prefix(&raw)))
                    .filter(|s| !s.is_empty());
                let uid = reg_read_u32(sub, w!("UID"));
                if icon_guid.is_some() || exe_path_lower.is_some() {
                    rules.push(PromotedRule {
                        icon_guid,
                        exe_path_lower,
                        uid,
                    });
                }
            }
            let _ = RegCloseKey(sub);
        }
        let _ = RegCloseKey(root);
    }
    rules
}

/// Checks whether a captured tray icon matches any promoted `NotifyIconSettings` rule.
pub fn is_icon_promoted(
    guid: Option<WireGuid>,
    exe_path: Option<&str>,
    uid: u32,
    rules: &[PromotedRule],
) -> bool {
    if let Some(g) = guid {
        let braced = g.to_braced_upper();
        if rules
            .iter()
            .any(|r| r.icon_guid.as_deref() == Some(braced.as_str()))
        {
            return true;
        }
    }

    let Some(exe_norm) = exe_path
        .map(normalize_tray_exe_path)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };

    rules.iter().any(|r| {
        if r.exe_path_lower.as_deref() != Some(exe_norm.as_str()) {
            return false;
        }
        match r.uid {
            Some(want_uid) => want_uid == uid,
            None => r.icon_guid.is_none(),
        }
    })
}

fn normalize_tray_exe_path(path: &str) -> String {
    let trimmed = path.trim().replace('/', "\\");
    let stripped = trimmed.strip_prefix(r"\\?\").unwrap_or(&trimmed);
    stripped.to_ascii_lowercase()
}

/// Resolves Windows `NotifyIconSettings` KnownFolder prefixes like
/// `{6D809377-6AF0-444B-8957-A3773F02200E}\Microsoft OneDrive\OneDrive.exe`.
fn resolve_known_folder_prefix(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix('{') else {
        return trimmed.to_string();
    };
    let Some(close) = rest.find('}') else {
        return trimmed.to_string();
    };
    let guid_str = &rest[..close];
    let suffix = &rest[close + 1..];
    let Some(guid) = parse_guid_inner(guid_str) else {
        return trimmed.to_string();
    };
    unsafe {
        if let Ok(pw) = SHGetKnownFolderPath(&guid, KF_FLAG_DEFAULT, None) {
            let base = pw.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pw.0 as *const _));
            if !base.is_empty() {
                return format!("{base}{suffix}");
            }
        }
    }
    trimmed.to_string()
}

fn parse_guid_inner(s: &str) -> Option<GUID> {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 5 {
        return None;
    }
    let data1 = u32::from_str_radix(parts[0], 16).ok()?;
    let data2 = u16::from_str_radix(parts[1], 16).ok()?;
    let data3 = u16::from_str_radix(parts[2], 16).ok()?;
    let p3 = u16::from_str_radix(parts[3], 16).ok()?;
    let p4 = u64::from_str_radix(parts[4], 16).ok()?;
    if parts[3].len() != 4 || parts[4].len() != 12 {
        return None;
    }
    let data4 = [
        (p3 >> 8) as u8,
        p3 as u8,
        (p4 >> 40) as u8,
        (p4 >> 32) as u8,
        (p4 >> 24) as u8,
        (p4 >> 16) as u8,
        (p4 >> 8) as u8,
        p4 as u8,
    ];
    Some(GUID::from_values(data1, data2, data3, data4))
}

unsafe fn reg_read_u32(key: HKEY, name: PCWSTR) -> Option<u32> {
    let mut val: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let ok = unsafe {
        RegGetValueW(
            key,
            PCWSTR::null(),
            name,
            RRF_RT_REG_DWORD,
            None,
            Some(&mut val as *mut u32 as *mut _),
            Some(&mut size),
        )
    }
    .is_ok();
    ok.then_some(val)
}

unsafe fn reg_read_string(key: HKEY, name: PCWSTR) -> Option<String> {
    let mut size = 0u32;
    unsafe {
        RegGetValueW(
            key,
            PCWSTR::null(),
            name,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    }
    .ok()
    .ok()?;
    if size < 2 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    unsafe {
        RegGetValueW(
            key,
            PCWSTR::null(),
            name,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
    }
    .ok()
    .ok()?;
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_promoted_icons_by_guid_or_exe_and_uid() {
        let guid = WireGuid {
            data1: 0x1DBD_CF9B,
            data2: 0x3DE2,
            data3: 0x6248,
            data4: [0x57, 0xA3, 0x4E, 0xDF, 0xC7, 0xFD, 0xE2, 0x9D],
        };
        let rules = vec![
            PromotedRule {
                icon_guid: Some("{1DBDCF9B-3DE2-6248-57A3-4EDFC7FDE29D}".into()),
                exe_path_lower: Some(r"c:\program files\onedrive\onedrive.exe".into()),
                uid: None,
            },
            PromotedRule {
                icon_guid: None,
                exe_path_lower: Some(r"c:\program files\tencent\wechat\wechat.exe".into()),
                uid: Some(3),
            },
            PromotedRule {
                icon_guid: None,
                exe_path_lower: Some(r"c:\tools\toolbox.exe".into()),
                uid: None,
            },
        ];

        assert!(is_icon_promoted(Some(guid), None, 0, &rules));
        assert!(is_icon_promoted(
            None,
            Some(r"C:\Program Files\Tencent\WeChat\WeChat.exe"),
            3,
            &rules
        ));
        assert!(!is_icon_promoted(
            None,
            Some(r"C:\Program Files\Tencent\WeChat\WeChat.exe"),
            99,
            &rules
        ));
        assert!(is_icon_promoted(
            None,
            Some(r"\\?\C:\Tools\Toolbox.exe"),
            1,
            &rules
        ));
        // GUID-scoped rule should not falsely promote a non-GUID icon from the same exe.
        assert!(!is_icon_promoted(
            None,
            Some(r"C:\Program Files\OneDrive\OneDrive.exe"),
            1,
            &rules
        ));
    }

    #[test]
    fn parses_known_folder_guid_string() {
        let g = parse_guid_inner("6D809377-6AF0-444B-8957-A3773F02200E").expect("valid guid");
        assert_eq!(g.data1, 0x6D80_9377);
        assert_eq!(g.data2, 0x6AF0);
        assert_eq!(g.data3, 0x444B);
        assert_eq!(g.data4, [0x89, 0x57, 0xA3, 0x77, 0x3F, 0x02, 0x20, 0x0E]);
    }
}

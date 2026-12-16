//! Windows Jump List AppID CRC-64 hash and candidate ID derivation.
//!
//! Windows maps an application's AppUserModelID (or Known-Folder-normalized executable path)
//! to its Jump List files (`<hash>.automaticDestinations-ms` and `<hash>.customDestinations-ms`)
//! using CRC-64/ECMA (reflected polynomial `0x92C64265D32139A4`, init `0xFFFFFFFFFFFFFFFF`)
//! over the UTF-16LE bytes of the uppercased AppID string.

use std::sync::OnceLock;

const CRC64_POLY: u64 = 0x92C6_4265_D321_39A4;
const EXPLORER_APP_ID: &str = "Microsoft.Windows.Explorer";

fn crc64_table() -> &'static [u64; 256] {
    static TABLE: OnceLock<[u64; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [0u64; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            let mut v = i as u64;
            for _ in 0..8 {
                v = if (v & 1) != 0 {
                    (v >> 1) ^ CRC64_POLY
                } else {
                    v >> 1
                };
            }
            *slot = v;
        }
        table
    })
}

fn app_id_hash_u64(app_id: &str) -> u64 {
    let table = crc64_table();
    let mut hash = u64::MAX;
    for unit in app_id.to_uppercase().encode_utf16() {
        let lo = (unit & 0xff) as u8;
        let hi = (unit >> 8) as u8;
        hash = (hash >> 8) ^ table[((hash ^ lo as u64) & 0xff) as usize];
        hash = (hash >> 8) ^ table[((hash ^ hi as u64) & 0xff) as usize];
    }
    hash
}

/// Computes the 16-character zero-padded lowercase hex Jump List AppID hash for `app_id`.
pub fn app_id_hash_hex(app_id: &str) -> String {
    format!("{:016x}", app_id_hash_u64(app_id))
}

/// Computes the unpadded lowercase hex Jump List AppID filename stem (`%I64x`) that Windows
/// actually writes on disk (stripping leading zeroes, e.g. `4d58a04e691b191`).
pub fn app_id_hash_unpadded(app_id: &str) -> String {
    format!("{:x}", app_id_hash_u64(app_id))
}

/// Replaces standard Windows Known Folder prefixes with their Shell `{GUID}` form
/// so executable paths without an explicit AUMID match Windows' default AppID hash.
pub fn normalize_known_folder_path(exe_path: &str) -> Option<String> {
    let trimmed = exe_path.trim().trim_matches('"');
    let clean = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    let upper = clean.to_ascii_uppercase();

    // Order matters: check more specific prefixes (`Program Files (x86)`, `System32`, `SysWOW64`)
    // before their parents (`Program Files`, `Windows`).
    const PREFIXES: &[(&str, &str)] = &[
        (r"C:\PROGRAM FILES (X86)\", "{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}\\"),
        (r"C:\PROGRAM FILES\", "{6D809377-6AF0-444B-8957-A3773F02200E}\\"),
        (r"C:\WINDOWS\SYSTEM32\", "{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\"),
        (r"C:\WINDOWS\SYSWOW64\", "{D65231B0-B2F1-4857-A4CE-A8E7C6EA7D27}\\"),
        (r"C:\WINDOWS\", "{F38BF404-1D43-42F2-9305-67DE0B28FC23}\\"),
    ];

    for (prefix, guid_prefix) in PREFIXES {
        if upper.starts_with(prefix) && clean.len() > prefix.len() {
            return Some(format!("{guid_prefix}{}", &clean[prefix.len()..]));
        }
    }
    None
}

/// Returns ordered, deduplicated candidate Jump List AppID filename hashes for an application.
/// Includes Windows' real unpadded `%I64x` format first (stripping leading zeroes) and the
/// 16-char zero-padded form as fallback.
pub fn candidate_app_id_hashes(aumid: Option<&str>, exe_path: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_id = |id: &str| {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return;
        }
        let unpadded = app_id_hash_unpadded(trimmed);
        if !out.contains(&unpadded) {
            out.push(unpadded.clone());
        }
        if unpadded.len() < 16 {
            let padded = app_id_hash_hex(trimmed);
            if !out.contains(&padded) {
                out.push(padded);
            }
        }
    };

    if let Some(aumid) = aumid {
        push_id(aumid);
    }

    if let Some(exe) = exe_path {
        let trimmed = exe.trim().trim_matches('"');
        let clean = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
        let lower = clean.to_ascii_lowercase();
        if lower.ends_with(r"\explorer.exe") || lower == "explorer.exe" {
            push_id(EXPLORER_APP_ID);
        }
        if let Some(norm) = normalize_known_folder_path(clean) {
            push_id(&norm);
        }
        push_id(clean);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_app_id_matches_windows_11_hash() {
        assert_eq!(app_id_hash_hex("Microsoft.Windows.Explorer"), "f01b4d95cf55d32a");
        // Case-insensitive by specification.
        assert_eq!(app_id_hash_hex("microsoft.windows.explorer"), "f01b4d95cf55d32a");
    }

    #[test]
    fn known_folder_normalization_handles_x86_before_x64() {
        assert_eq!(
            normalize_known_folder_path(r"C:\Program Files (x86)\App\app.exe").as_deref(),
            Some(r"{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}\App\app.exe")
        );
        assert_eq!(
            normalize_known_folder_path(r"C:\Program Files\Mozilla Firefox\firefox.exe").as_deref(),
            Some(r"{6D809377-6AF0-444B-8957-A3773F02200E}\Mozilla Firefox\firefox.exe")
        );
        assert_eq!(
            normalize_known_folder_path(r"C:\Windows\System32\notepad.exe").as_deref(),
            Some(r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\notepad.exe")
        );
        assert_eq!(normalize_known_folder_path(r"D:\Portable\tool.exe"), None);
    }

    #[test]
    fn explorer_exe_includes_explorer_app_id_hash() {
        let hashes = candidate_app_id_hashes(None, Some(r"C:\Windows\explorer.exe"));
        assert!(hashes.contains(&"f01b4d95cf55d32a".to_string()));
    }

    #[test]
    fn leading_zero_hash_emits_windows_unpadded_filename_first() {
        // `E:\Rebased\bin\idea64.exe` hashes to `0x04d58a04e691b191`; Windows stores it as
        // `4d58a04e691b191.automaticDestinations-ms` (without leading zero).
        let hashes = candidate_app_id_hashes(None, Some(r"E:\Rebased\bin\idea64.exe"));
        assert_eq!(hashes.first().map(String::as_str), Some("4d58a04e691b191"));
        assert!(hashes.contains(&"04d58a04e691b191".to_string()));
    }
}

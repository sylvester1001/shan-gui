//! Tray icon identity matching and first-run import from Windows 11
//! `HKCU\Control Panel\NotifyIconSettings`.
//!
//! Matching priority for promoted bar icons (preserving `config.toml` array order):
//! 1. Exact `NIF_GUID` match (most stable across restarts and exe updates).
//! 2. Exact `(normalized_exe_path, uID)` match for non-GUID icons.
//! 3. Single-icon `normalized_exe_path` fallback when a non-GUID app randomizes its `uID`
//!    on restart (only triggers when both the live process and unclaimed config rules have
//!    strictly one icon for that executable, avoiding false matches on multi-icon apps).

use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW,
    RegGetValueW, RegOpenKeyExW,
};
use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::{GUID, PCWSTR, PWSTR, w};

use super::SUPPRESSED_SYSTEM_GUIDS;
use super::protocol::WireGuid;
use crate::config::PinnedTrayIconConfig;

/// Lightweight descriptor of a live visible tray icon used for 3-tier matching.
#[derive(Clone, Debug)]
pub struct TrayMatchCandidate {
    pub guid_upper: Option<String>,
    pub exe_norm: Option<String>,
    pub uid: u32,
}

impl TrayMatchCandidate {
    pub fn new(guid: Option<WireGuid>, exe_path: Option<&str>, uid: u32) -> Self {
        Self {
            guid_upper: guid.map(WireGuid::to_braced_upper),
            exe_norm: exe_path
                .map(normalize_tray_exe_path)
                .filter(|s| !s.is_empty()),
            uid,
        }
    }
}

/// Normalizes a Win32 executable path for stable case-insensitive comparison.
pub fn normalize_tray_exe_path(path: &str) -> String {
    let trimmed = path.trim().replace('/', "\\");
    let stripped = trimmed.strip_prefix(r"\\?\").unwrap_or(&trimmed);
    stripped.to_ascii_lowercase()
}

/// Compares two normalized exe strings. Uses strict full-path equality when both contain
/// directory separators, and falls back to filename equality when either side is a bare
/// executable name (e.g. `"taskmgr.exe"` obtained via Toolhelp for an elevated process).
fn exe_matches(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if a.contains('\\') && b.contains('\\') {
        return false;
    }
    let base_a = a.rsplit('\\').next().unwrap_or(a);
    let base_b = b.rsplit('\\').next().unwrap_or(b);
    !base_a.is_empty() && base_a == base_b
}

fn opt_exe_matches(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => exe_matches(x, y),
        _ => false,
    }
}

/// Normalizes a braced GUID string to uppercase `{XXXXXXXX-...}`.
pub fn normalize_guid_str(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_uppercase();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Imports all `IsPromoted == 1` entries from `HKCU\Control Panel\NotifyIconSettings`
/// as an initial ordered `Vec<PinnedTrayIconConfig>` for first-run migration.
pub fn import_native_promoted_tray_icons() -> Vec<PinnedTrayIconConfig> {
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
                let guid = reg_read_string(sub, w!("IconGuid"))
                    .and_then(|s| normalize_guid_str(&s));
                if guid
                    .as_deref()
                    .is_some_and(|g| SUPPRESSED_SYSTEM_GUIDS.contains(&g))
                {
                    let _ = RegCloseKey(sub);
                    continue;
                }
                let exe_path = reg_read_string(sub, w!("ExecutablePath"))
                    .map(|raw| normalize_tray_exe_path(&resolve_known_folder_prefix(&raw)))
                    .filter(|s| !s.is_empty());
                let uid = if guid.is_some() {
                    None
                } else {
                    reg_read_u32(sub, w!("UID"))
                };
                let label = reg_read_string(sub, w!("InitialTooltip"))
                    .map(|s| s.lines().next().unwrap_or("").trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        exe_path.as_deref().and_then(|p| {
                            std::path::Path::new(p)
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .map(str::to_string)
                        })
                    });

                if guid.is_some() || exe_path.is_some() {
                    let dup = rules.iter().any(|existing: &PinnedTrayIconConfig| {
                        if let (Some(a), Some(b)) = (&existing.guid, &guid) {
                            return a == b;
                        }
                        existing.guid.is_none()
                            && guid.is_none()
                            && existing.exe_path == exe_path
                            && existing.uid == uid
                    });
                    if !dup {
                        rules.push(PinnedTrayIconConfig {
                            guid,
                            exe_path,
                            uid,
                            label,
                        });
                    }
                }
            }
            let _ = RegCloseKey(sub);
        }
        let _ = RegCloseKey(root);
    }

    // Sort deterministically on first import so the initial config order is predictable.
    rules.sort_by(|a, b| {
        let la = a
            .label
            .as_deref()
            .or(a.exe_path.as_deref())
            .unwrap_or("")
            .to_ascii_lowercase();
        let lb = b
            .label
            .as_deref()
            .or(b.exe_path.as_deref())
            .unwrap_or("")
            .to_ascii_lowercase();
        la.cmp(&lb).then_with(|| a.uid.cmp(&b.uid))
    });
    rules
}

/// Matches each live visible tray icon against ordered `rules`, returning `Some(rule_index)`
/// for promoted icons and `None` for overflow icons.
///
/// Uses 3-tier priority:
/// 1. Exact `guid` match.
/// 2. Exact `(exe_path, uid)` match (only for non-GUID rules).
/// 3. Single-icon `exe_path` fallback for non-GUID icons whose `uID` changed across restarts.
pub fn match_promoted_indices(
    candidates: &[TrayMatchCandidate],
    rules: &[PinnedTrayIconConfig],
) -> Vec<Option<usize>> {
    struct NormRule {
        guid: Option<String>,
        exe: Option<String>,
        uid: Option<u32>,
    }

    let norm_rules: Vec<NormRule> = rules
        .iter()
        .map(|r| NormRule {
            guid: r.guid.as_deref().and_then(normalize_guid_str),
            exe: r
                .exe_path
                .as_deref()
                .map(normalize_tray_exe_path)
                .filter(|s| !s.is_empty()),
            uid: r.uid,
        })
        .collect();

    let mut matched: Vec<Option<usize>> = vec![None; candidates.len()];
    let mut rule_claimed = vec![false; norm_rules.len()];

    // Pass 1: Tier 1 (GUID exact) and Tier 2 (non-GUID exe + uID exact).
    for (ci, cand) in candidates.iter().enumerate() {
        if let Some(ref g) = cand.guid_upper {
            if let Some(ri) = norm_rules
                .iter()
                .enumerate()
                .find(|(ri, r)| !rule_claimed[*ri] && r.guid.as_deref() == Some(g.as_str()))
                .map(|(ri, _)| ri)
            {
                matched[ci] = Some(ri);
                rule_claimed[ri] = true;
            }
            continue;
        }

        let Some(ref exe) = cand.exe_norm else {
            continue;
        };
        if let Some(ri) = norm_rules
            .iter()
            .enumerate()
            .find(|(ri, r)| {
                !rule_claimed[*ri]
                    && r.guid.is_none()
                    && opt_exe_matches(r.exe.as_deref(), Some(exe.as_str()))
                    && match r.uid {
                        Some(want_uid) => want_uid == cand.uid,
                        None => true,
                    }
            })
            .map(|(ri, _)| ri)
        {
            matched[ci] = Some(ri);
            rule_claimed[ri] = true;
        }
    }

    // Pass 2: Tier 3 single-icon exe fallback for non-GUID apps whose `uID` changed on restart.
    for (ci, cand) in candidates.iter().enumerate() {
        if matched[ci].is_some() || cand.guid_upper.is_some() {
            continue;
        }
        let Some(ref exe) = cand.exe_norm else {
            continue;
        };

        let live_same_exe = candidates
            .iter()
            .filter(|c| {
                c.guid_upper.is_none() && opt_exe_matches(c.exe_norm.as_deref(), Some(exe.as_str()))
            })
            .count();
        if live_same_exe != 1 {
            continue;
        }

        let mut matching_rules = norm_rules.iter().enumerate().filter(|(ri, r)| {
            !rule_claimed[*ri]
                && r.guid.is_none()
                && opt_exe_matches(r.exe.as_deref(), Some(exe.as_str()))
        });
        if let Some((ri, _)) = matching_rules.next() {
            if matching_rules.next().is_none() {
                matched[ci] = Some(ri);
                rule_claimed[ri] = true;
            }
        }
    }

    matched
}

/// Inserts or moves `entry` into `rules` so it appears directly before
/// `visible_promoted[insert_before_visible_idx]` on the bar (or after the last visible
/// promoted icon if `insert_before_visible_idx >= visible_promoted.len()`).
///
/// Works identically for promoting an icon from `^` overflow AND reordering an existing
/// bar icon while keeping offline rules in `config.toml` untouched.
pub fn promote_or_reorder_tray_icon(
    rules: &mut Vec<PinnedTrayIconConfig>,
    entry_cand: &TrayMatchCandidate,
    entry_cfg: PinnedTrayIconConfig,
    visible_promoted: &[TrayMatchCandidate],
    insert_before_visible_idx: usize,
) -> bool {
    let orig = rules.clone();

    // Match all currently visible promoted icons plus the dragged entry to locate exact rule indices.
    let mut all_cands = Vec::with_capacity(visible_promoted.len() + 1);
    all_cands.extend_from_slice(visible_promoted);
    let existing_vis_pos = visible_promoted.iter().position(|c| {
        if let (Some(a), Some(b)) = (&c.guid_upper, &entry_cand.guid_upper) {
            a == b
        } else {
            c.guid_upper.is_none()
                && entry_cand.guid_upper.is_none()
                && opt_exe_matches(c.exe_norm.as_deref(), entry_cand.exe_norm.as_deref())
                && c.uid == entry_cand.uid
        }
    });
    if existing_vis_pos.is_none() {
        all_cands.push(entry_cand.clone());
    }
    let matched = match_promoted_indices(&all_cands, rules);

    let dragged_rule_idx = match existing_vis_pos {
        Some(pos) => matched[pos],
        None => *matched.last().unwrap_or(&None),
    };

    // Determine the anchor rule index *before* removing the dragged rule.
    let anchor_rule_idx = if insert_before_visible_idx < visible_promoted.len() {
        matched[insert_before_visible_idx]
    } else {
        None
    };
    let last_visible_rule_idx = matched[..visible_promoted.len()]
        .iter()
        .filter_map(|&idx| idx)
        .max();

    // If reordering the same icon onto its own adjacent slot (no-op), return early.
    if let Some(old_pos) = existing_vis_pos {
        if insert_before_visible_idx == old_pos || insert_before_visible_idx == old_pos + 1 {
            return false;
        }
    }

    let mut rule_to_insert = if let Some(ri) = dragged_rule_idx {
        let mut existing = rules.remove(ri);
        // Refresh label / exe_path if newly available while preserving GUID priority.
        if existing.guid.is_none() && entry_cfg.guid.is_some() {
            existing.guid = entry_cfg.guid;
            existing.uid = None;
        }
        if entry_cfg.label.is_some() {
            existing.label = entry_cfg.label;
        }
        if entry_cfg.exe_path.is_some() {
            existing.exe_path = entry_cfg.exe_path;
        }
        existing
    } else {
        entry_cfg
    };

    // Ensure normalized guid/exe_path.
    rule_to_insert.guid = rule_to_insert
        .guid
        .as_deref()
        .and_then(normalize_guid_str);
    rule_to_insert.exe_path = rule_to_insert
        .exe_path
        .as_deref()
        .map(normalize_tray_exe_path)
        .filter(|s| !s.is_empty());

    let adjust = |idx: usize| -> usize {
        if let Some(removed) = dragged_rule_idx {
            if idx > removed {
                idx - 1
            } else {
                idx
            }
        } else {
            idx
        }
    };

    let target_pos = if let Some(anchor_ri) = anchor_rule_idx {
        adjust(anchor_ri).min(rules.len())
    } else if let Some(last_ri) = last_visible_rule_idx {
        (adjust(last_ri) + 1).min(rules.len())
    } else {
        rules.len()
    };

    rules.insert(target_pos, rule_to_insert);
    *rules != orig
}

/// Removes the rule matching `entry_cand` from `rules` so the icon moves into `^` overflow.
/// Returns `true` if a rule was removed.
pub fn demote_tray_icon(
    rules: &mut Vec<PinnedTrayIconConfig>,
    entry_cand: &TrayMatchCandidate,
    all_live_candidates: &[TrayMatchCandidate],
) -> bool {
    let mut cands = Vec::with_capacity(all_live_candidates.len() + 1);
    cands.extend_from_slice(all_live_candidates);
    let target_pos = cands.iter().position(|c| {
        if let (Some(a), Some(b)) = (&c.guid_upper, &entry_cand.guid_upper) {
            a == b
        } else {
            c.guid_upper.is_none()
                && entry_cand.guid_upper.is_none()
                && opt_exe_matches(c.exe_norm.as_deref(), entry_cand.exe_norm.as_deref())
                && c.uid == entry_cand.uid
        }
    });
    let pos = match target_pos {
        Some(p) => p,
        None => {
            cands.push(entry_cand.clone());
            cands.len() - 1
        }
    };
    let matched = match_promoted_indices(&cands, rules);
    if let Some(rule_idx) = matched[pos] {
        rules.remove(rule_idx);
        true
    } else {
        false
    }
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
    fn three_tier_matching_prefers_guid_then_exe_uid_then_single_exe_fallback() {
        let muse_guid = WireGuid {
            data1: 0xD503_A734,
            data2: 0x5245,
            data3: 0xC6B1,
            data4: [0x00, 0xF6, 0x84, 0x9B, 0x08, 0xA6, 0xCC, 0x23],
        };
        let rules = vec![
            // Rule 0: GUID-based (Muse)
            PinnedTrayIconConfig {
                guid: Some("{D503A734-5245-C6B1-00F6-849B08A6CC23}".into()),
                exe_path: Some(r"c:\windowsapps\muse_old\muse.root.exe".into()),
                uid: None,
                label: Some("Muse".into()),
            },
            // Rule 1: Non-GUID with exact exe+uid (WeChat)
            PinnedTrayIconConfig {
                guid: None,
                exe_path: Some(r"c:\program files\tencent\wechat\wechat.exe".into()),
                uid: Some(3),
                label: Some("WeChat".into()),
            },
            // Rule 2: Non-GUID app whose uID changes across restarts (Clash)
            PinnedTrayIconConfig {
                guid: None,
                exe_path: Some(r"e:\clash\clash-verge.exe".into()),
                uid: Some(2),
                label: Some("Clash".into()),
            },
            // Rule 3: Multi-icon exe (Taskmgr uid=0 only)
            PinnedTrayIconConfig {
                guid: None,
                exe_path: Some(r"c:\windows\system32\taskmgr.exe".into()),
                uid: Some(0),
                label: Some("Taskmgr".into()),
            },
        ];

        let candidates = vec![
            // 0: Muse updated to a new package folder path -> still matched by GUID (Rule 0)
            TrayMatchCandidate::new(
                Some(muse_guid),
                Some(r"C:\WindowsApps\muse_new\Muse.Root.exe"),
                99,
            ),
            // 1: Clash restarted with a brand-new uID=77 -> matched by single-icon exe fallback (Rule 2)
            TrayMatchCandidate::new(None, Some(r"\\?\E:\Clash\clash-verge.exe"), 77),
            // 2: WeChat exact exe+uid=3 -> matched by Tier 2 (Rule 1)
            TrayMatchCandidate::new(None, Some(r"C:\Program Files\Tencent\WeChat\WeChat.exe"), 3),
            // 3 & 4: Two icons from Taskmgr -> uid=0 matches Rule 3; uid=999 must NOT match Rule 3
            TrayMatchCandidate::new(None, Some(r"C:\Windows\System32\Taskmgr.exe"), 0),
            TrayMatchCandidate::new(None, Some(r"C:\Windows\System32\Taskmgr.exe"), 999),
            // 5: Non-GUID icon from Muse's old exe must NOT falsely match GUID-scoped Rule 0
            TrayMatchCandidate::new(None, Some(r"c:\windowsapps\muse_old\muse.root.exe"), 1),
        ];

        let res = match_promoted_indices(&candidates, &rules);
        assert_eq!(res, vec![Some(0), Some(2), Some(1), Some(3), None, None]);
    }

    #[test]
    fn multi_icon_exe_never_falls_back_when_uid_differs() {
        let rules = vec![PinnedTrayIconConfig {
            guid: None,
            exe_path: Some(r"c:\tools\multi.exe".into()),
            uid: Some(1),
            label: None,
        }];
        let candidates = vec![
            TrayMatchCandidate::new(None, Some(r"C:\Tools\multi.exe"), 10),
            TrayMatchCandidate::new(None, Some(r"C:\Tools\multi.exe"), 11),
        ];
        assert_eq!(match_promoted_indices(&candidates, &rules), vec![None, None]);
    }

    #[test]
    fn parses_known_folder_guid_string() {
        let g = parse_guid_inner("6D809377-6AF0-444B-8957-A3773F02200E").expect("valid guid");
        assert_eq!(g.data1, 0x6D80_9377);
        assert_eq!(g.data2, 0x6AF0);
        assert_eq!(g.data3, 0x444B);
        assert_eq!(g.data4, [0x89, 0x57, 0xA3, 0x77, 0x3F, 0x02, 0x20, 0x0E]);
    }

    #[test]
    fn promote_reorder_and_demote_preserve_offline_rules_and_order() {
        let rule_a = PinnedTrayIconConfig {
            guid: None,
            exe_path: Some(r"c:\app\a.exe".into()),
            uid: Some(1),
            label: Some("A".into()),
        };
        let rule_offline = PinnedTrayIconConfig {
            guid: None,
            exe_path: Some(r"c:\app\offline.exe".into()),
            uid: Some(1),
            label: Some("Offline".into()),
        };
        let rule_b = PinnedTrayIconConfig {
            guid: None,
            exe_path: Some(r"c:\app\b.exe".into()),
            uid: Some(2),
            label: Some("B".into()),
        };
        let cand_a = TrayMatchCandidate::new(None, Some(r"C:\app\a.exe"), 1);
        let cand_b = TrayMatchCandidate::new(None, Some(r"C:\app\b.exe"), 2);
        let cand_c = TrayMatchCandidate::new(None, Some(r"C:\app\c.exe"), 3);
        let cfg_c = PinnedTrayIconConfig {
            guid: None,
            exe_path: Some(r"c:\app\c.exe".into()),
            uid: Some(3),
            label: Some("C".into()),
        };

        let mut rules = vec![rule_a.clone(), rule_offline.clone(), rule_b.clone()];
        // 1. Promote C between visible A (0) and B (1) -> inserts right before B's rule.
        assert!(promote_or_reorder_tray_icon(
            &mut rules,
            &cand_c,
            cfg_c.clone(),
            &[cand_a.clone(), cand_b.clone()],
            1
        ));
        let labels: Vec<&str> = rules.iter().filter_map(|r| r.label.as_deref()).collect();
        assert_eq!(labels, vec!["A", "Offline", "C", "B"]);

        // 2. Reorder B (visible idx 2) to front (insert_before = 0).
        assert!(promote_or_reorder_tray_icon(
            &mut rules,
            &cand_b,
            rule_b.clone(),
            &[cand_a.clone(), cand_c.clone(), cand_b.clone()],
            0
        ));
        let labels: Vec<&str> = rules.iter().filter_map(|r| r.label.as_deref()).collect();
        assert_eq!(labels, vec!["B", "A", "Offline", "C"]);

        // 3. No-op reorder onto own slot returns false.
        assert!(!promote_or_reorder_tray_icon(
            &mut rules,
            &cand_b,
            rule_b.clone(),
            &[cand_b.clone(), cand_a.clone(), cand_c.clone()],
            0
        ));

        // 4. Demote C removes only C and leaves Offline untouched.
        assert!(demote_tray_icon(
            &mut rules,
            &cand_c,
            &[cand_b.clone(), cand_a.clone(), cand_c.clone()]
        ));
        let labels: Vec<&str> = rules.iter().filter_map(|r| r.label.as_deref()).collect();
        assert_eq!(labels, vec!["B", "A", "Offline"]);
    }

    #[test]
    fn toolhelp_bare_exe_name_matches_elevated_and_full_path_rules() {
        let taskmgr_cand = TrayMatchCandidate::new(None, Some("Taskmgr.exe"), 1999);
        let full_path_rule = PinnedTrayIconConfig {
            guid: None,
            exe_path: Some(r"c:\windows\system32\taskmgr.exe".into()),
            uid: Some(1999),
            label: Some("Task Manager".into()),
        };
        assert_eq!(
            match_promoted_indices(&[taskmgr_cand.clone()], &[full_path_rule]),
            vec![Some(0)]
        );

        let mut rules = Vec::new();
        let cfg = PinnedTrayIconConfig {
            guid: None,
            exe_path: Some("taskmgr.exe".into()),
            uid: Some(1999),
            label: Some("Task Manager".into()),
        };
        assert!(promote_or_reorder_tray_icon(
            &mut rules,
            &taskmgr_cand,
            cfg,
            &[],
            0
        ));
        assert_eq!(
            match_promoted_indices(&[taskmgr_cand.clone()], &rules),
            vec![Some(0)]
        );
        assert!(demote_tray_icon(
            &mut rules,
            &taskmgr_cand,
            &[taskmgr_cand.clone()]
        ));
        assert!(rules.is_empty());
    }
}

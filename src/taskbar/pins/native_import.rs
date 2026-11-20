//! First-launch import of the Windows taskbar's pinned apps.
//!
//! Shortcut files supply the target, arguments, and AUMID. The undocumented
//! `Taskband\Favorites` blob supplies the on-screen order. A broken blob falls
//! back to the shortcut file names in dictionary order and never panics.

use std::path::{Path, PathBuf};

use crate::config::{BarConfigWatcher, PinnedAppConfig};

#[derive(Clone, Debug, PartialEq, Eq)]
enum TaskbandToken {
    Lnk(String),
    Aumid(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ShortcutRecord {
    file_name: String,
    exe_path: Option<String>,
    args: Option<String>,
    aumid: Option<String>,
}

/// Reads the native pins once. Later launches keep whatever was saved.
pub fn import_native_pins_if_needed(watcher: &mut BarConfigWatcher) {
    if watcher.config().pinned_apps_initialized {
        return;
    }
    let pins = read_native_taskbar_pins();
    if pins.is_empty() {
        log::warn!("[pins] no native pins found; keeping Start and Search only");
    } else {
        let names = pins
            .iter()
            .map(|pin| pin.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        log::info!(
            "[pins] imported {} from the Windows taskbar: {names}",
            pins.len()
        );
    }
    let mut next = watcher.config().clone();
    next.pinned_apps = pins;
    next.pinned_apps_initialized = true;
    watcher.update_and_save(next);
}

fn read_native_taskbar_pins() -> Vec<PinnedAppConfig> {
    let blob = read_taskband_favorites().unwrap_or_default();
    let tokens = parse_taskband_order(&blob);
    let shortcuts = read_taskbar_shortcuts();
    assemble_pins(&tokens, &shortcuts)
}

fn parse_taskband_order(blob: &[u8]) -> Vec<TaskbandToken> {
    let mut found = Vec::new();
    let mut index = 0;
    while index + 8 <= blob.len() {
        if utf16_ascii_eq(blob, index, b".lnk") {
            if let Some(name) = lnk_name_ending_at(blob, index) {
                found.push((index, TaskbandToken::Lnk(name)));
            }
            index += 8;
            continue;
        }
        index += 1;
    }
    let mut index = 0;
    while index + 2 <= blob.len() {
        if blob[index] == b'!' && blob[index + 1] == 0 {
            if let Some(aumid) = aumid_at_bang(blob, index) {
                found.push((index, TaskbandToken::Aumid(aumid)));
            }
        }
        index += 1;
    }
    found.sort_by_key(|(offset, _)| *offset);

    let mut tokens = Vec::new();
    for (_, token) in found {
        let duplicate = match &token {
            TaskbandToken::Lnk(name) => tokens.iter().any(|existing| {
                matches!(existing, TaskbandToken::Lnk(prior) if prior.eq_ignore_ascii_case(name))
            }),
            TaskbandToken::Aumid(aumid) => tokens.iter().any(|existing| {
                matches!(existing, TaskbandToken::Aumid(prior) if prior.eq_ignore_ascii_case(aumid))
            }),
        };
        if !duplicate {
            tokens.push(token);
        }
    }
    tokens
}

fn utf16_ascii_eq(blob: &[u8], at: usize, ascii: &[u8]) -> bool {
    if at + ascii.len() * 2 > blob.len() {
        return false;
    }
    ascii.iter().enumerate().all(|(offset, &ch)| {
        let lo = blob[at + offset * 2];
        let hi = blob[at + offset * 2 + 1];
        hi == 0 && lo.eq_ignore_ascii_case(&ch)
    })
}

fn lnk_name_ending_at(blob: &[u8], dot: usize) -> Option<String> {
    let mut start = dot;
    while start >= 2 {
        let unit = u16::from_le_bytes([blob[start - 2], blob[start - 1]]);
        if !is_filename_unit(unit) {
            break;
        }
        start -= 2;
    }
    if start == dot {
        return None;
    }
    let stem = utf16_slice(blob, start, dot)?;
    if stem.is_empty() {
        return None;
    }
    Some(format!("{stem}.lnk"))
}

fn aumid_at_bang(blob: &[u8], bang: usize) -> Option<String> {
    let mut start = bang;
    while start >= 2 {
        let unit = u16::from_le_bytes([blob[start - 2], blob[start - 1]]);
        if !is_pkg_char(unit) {
            break;
        }
        start -= 2;
    }
    let mut end = bang + 2;
    while end + 1 < blob.len() {
        let unit = u16::from_le_bytes([blob[end], blob[end + 1]]);
        if !is_app_char(unit) {
            break;
        }
        end += 2;
    }
    if start == bang || end == bang + 2 {
        return None;
    }
    let text = utf16_slice(blob, start, end)?;
    let (pkg, app) = text.split_once('!')?;
    if pkg.len() < 3 || !pkg.contains('_') || app.is_empty() {
        return None;
    }
    let pkg_ok = pkg
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '.' || ch == '_');
    let app_ok = app.chars().all(|ch| ch.is_ascii_alphanumeric());
    (pkg_ok && app_ok).then_some(text)
}

fn utf16_slice(blob: &[u8], start: usize, end: usize) -> Option<String> {
    if start > end || (end - start) % 2 != 0 || end > blob.len() {
        return None;
    }
    let mut units = Vec::with_capacity((end - start) / 2);
    let mut cursor = start;
    while cursor + 1 < end {
        units.push(u16::from_le_bytes([blob[cursor], blob[cursor + 1]]));
        cursor += 2;
    }
    String::from_utf16(&units).ok()
}

fn is_filename_unit(unit: u16) -> bool {
    unit >= 32
        && !matches!(
            unit,
            0x5C | 0x2F | 0x22 | 0x3A | 0x2A | 0x3F | 0x3C | 0x3E | 0x7C
        )
}

fn is_pkg_char(unit: u16) -> bool {
    matches!(unit as u8, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_') && unit < 128
}

fn is_app_char(unit: u16) -> bool {
    matches!(unit as u8, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9') && unit < 128
}

fn assemble_pins(tokens: &[TaskbandToken], shortcuts: &[ShortcutRecord]) -> Vec<PinnedAppConfig> {
    if tokens.is_empty() {
        let mut ordered: Vec<&ShortcutRecord> = shortcuts.iter().collect();
        ordered.sort_by(|left, right| {
            left.file_name
                .to_ascii_lowercase()
                .cmp(&right.file_name.to_ascii_lowercase())
        });
        return ordered.into_iter().filter_map(pin_from_shortcut).collect();
    }

    let mut used = vec![false; shortcuts.len()];
    let mut pins = Vec::new();
    for token in tokens {
        match token {
            TaskbandToken::Lnk(name) => {
                if let Some(index) = find_shortcut(name, shortcuts, &used) {
                    used[index] = true;
                    if let Some(pin) = pin_from_shortcut(&shortcuts[index]) {
                        push_unique(&mut pins, pin);
                    }
                }
            }
            TaskbandToken::Aumid(aumid) => {
                if let Some(index) = shortcuts.iter().enumerate().position(|(index, shortcut)| {
                    !used[index]
                        && shortcut
                            .aumid
                            .as_deref()
                            .is_some_and(|value| value.eq_ignore_ascii_case(aumid))
                }) {
                    used[index] = true;
                    if let Some(pin) = pin_from_shortcut(&shortcuts[index]) {
                        push_unique(&mut pins, pin);
                    }
                } else {
                    push_unique(&mut pins, pin_from_aumid(aumid));
                }
            }
        }
    }

    let mut rest: Vec<&ShortcutRecord> = shortcuts
        .iter()
        .enumerate()
        .filter(|(index, _)| !used[*index])
        .map(|(_, shortcut)| shortcut)
        .collect();
    rest.sort_by(|left, right| {
        left.file_name
            .to_ascii_lowercase()
            .cmp(&right.file_name.to_ascii_lowercase())
    });
    for shortcut in rest {
        if let Some(pin) = pin_from_shortcut(shortcut) {
            push_unique(&mut pins, pin);
        }
    }
    pins
}

fn find_shortcut(token: &str, shortcuts: &[ShortcutRecord], used: &[bool]) -> Option<usize> {
    let token_l = token.to_ascii_lowercase();
    if let Some(index) = shortcuts.iter().enumerate().position(|(index, shortcut)| {
        !used[index] && shortcut.file_name.eq_ignore_ascii_case(token)
    }) {
        return Some(index);
    }
    shortcuts
        .iter()
        .enumerate()
        .filter(|(index, shortcut)| {
            !used[*index] && token_l.ends_with(&shortcut.file_name.to_ascii_lowercase())
        })
        .max_by_key(|(_, shortcut)| shortcut.file_name.len())
        .map(|(index, _)| index)
}

fn pin_from_shortcut(shortcut: &ShortcutRecord) -> Option<PinnedAppConfig> {
    let name = file_stem(&shortcut.file_name);
    if name.is_empty() {
        return None;
    }
    Some(PinnedAppConfig {
        id: stable_id(
            shortcut.aumid.as_deref(),
            shortcut.exe_path.as_deref(),
            &name,
        ),
        name,
        aumid: shortcut.aumid.clone(),
        exe_path: shortcut.exe_path.clone(),
        args: empty_to_none(shortcut.args.clone()),
    })
}

fn pin_from_aumid(aumid: &str) -> PinnedAppConfig {
    PinnedAppConfig {
        id: aumid.to_ascii_lowercase(),
        name: aumid_label(aumid),
        aumid: Some(aumid.to_string()),
        exe_path: None,
        args: None,
    }
}

fn push_unique(pins: &mut Vec<PinnedAppConfig>, pin: PinnedAppConfig) {
    if pin.id.is_empty() {
        return;
    }
    if pins
        .iter()
        .any(|existing| existing.id.eq_ignore_ascii_case(&pin.id))
    {
        return;
    }
    pins.push(pin);
}

fn stable_id(aumid: Option<&str>, exe_path: Option<&str>, fallback: &str) -> String {
    if let Some(aumid) = aumid.map(str::trim).filter(|text| !text.is_empty()) {
        return aumid.to_ascii_lowercase();
    }
    if let Some(exe_path) = exe_path.map(str::trim).filter(|text| !text.is_empty()) {
        return exe_path.to_ascii_lowercase();
    }
    fallback.trim().to_ascii_lowercase()
}

fn file_stem(file_name: &str) -> String {
    match file_name.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("lnk") => stem.to_string(),
        _ => file_name.to_string(),
    }
}

fn aumid_label(aumid: &str) -> String {
    let package = aumid.split('!').next().unwrap_or(aumid);
    let name = package
        .rsplit_once('_')
        .map(|(name, _)| name)
        .unwrap_or(package);
    name.rsplit('.')
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(name)
        .to_string()
}

fn empty_to_none(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.trim().is_empty())
}

fn read_taskband_favorites() -> Option<Vec<u8>> {
    #[cfg(target_os = "windows")]
    {
        read_taskband_favorites_win()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

fn read_taskbar_shortcuts() -> Vec<ShortcutRecord> {
    #[cfg(target_os = "windows")]
    {
        read_taskbar_shortcuts_win()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Vec::new()
    }
}

#[cfg(target_os = "windows")]
fn read_taskband_favorites_win() -> Option<Vec<u8>> {
    use windows::{
        Win32::{
            Foundation::ERROR_MORE_DATA,
            System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_BINARY, RegGetValueW},
        },
        core::w,
    };

    unsafe {
        let mut size = 0u32;
        let status = RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Taskband"),
            w!("Favorites"),
            RRF_RT_REG_BINARY,
            None,
            None,
            Some(&mut size),
        );
        if (!status.is_ok() && status != ERROR_MORE_DATA) || size == 0 {
            log::warn!("[pins] Taskband Favorites unreadable ({status:?})");
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let mut got = size;
        let status = RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Taskband"),
            w!("Favorites"),
            RRF_RT_REG_BINARY,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut got),
        );
        if !status.is_ok() {
            log::warn!("[pins] Taskband Favorites read failed ({status:?})");
            return None;
        }
        buf.truncate(got as usize);
        Some(buf)
    }
}

#[cfg(target_os = "windows")]
fn read_taskbar_shortcuts_win() -> Vec<ShortcutRecord> {
    let Some(dir) = taskbar_pin_dir() else {
        return Vec::new();
    };
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) => {
            log::warn!("[pins] cannot read {}: {err}", dir.display());
            return Vec::new();
        }
    };
    let _com = com_guard();
    let mut shortcuts = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !file_name.to_ascii_lowercase().ends_with(".lnk") {
            continue;
        }
        let mut record = resolve_shortcut(&path).unwrap_or(ShortcutRecord {
            file_name: String::new(),
            exe_path: None,
            args: None,
            aumid: None,
        });
        record.file_name = file_name.to_string();
        shortcuts.push(record);
    }
    shortcuts
}

#[cfg(target_os = "windows")]
fn taskbar_pin_dir() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    let dir = PathBuf::from(appdata)
        .join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar");
    dir.is_dir().then_some(dir)
}

#[cfg(target_os = "windows")]
fn resolve_shortcut(path: &Path) -> Option<ShortcutRecord> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    use windows::{
        Win32::{
            Storage::EnhancedStorage::PKEY_AppUserModel_ID,
            System::Com::{
                CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IPersistFile, STGM_READ,
                StructuredStorage::{PropVariantClear, PropVariantToStringAlloc},
            },
            UI::Shell::PropertiesSystem::IPropertyStore,
            UI::Shell::{IShellLinkW, SLGP_RAWPATH, ShellLink},
        },
        core::{Interface, PCWSTR},
    };

    let wide: Vec<u16> = OsStr::new(path).encode_wide().chain(Some(0)).collect();
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistFile = link.cast().ok()?;
        persist.Load(PCWSTR(wide.as_ptr()), STGM_READ).ok()?;

        let mut path_buf = vec![0u16; 1024];
        let exe_path = link
            .GetPath(&mut path_buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
            .ok()
            .map(|_| utf16_buf_to_string(&path_buf))
            .filter(|text| !text.is_empty());

        let mut args_buf = vec![0u16; 1024];
        let args = link
            .GetArguments(&mut args_buf)
            .ok()
            .map(|_| utf16_buf_to_string(&args_buf))
            .filter(|text| !text.is_empty());

        let aumid = link.cast::<IPropertyStore>().ok().and_then(|store| {
            prop_store_string(&store, &PKEY_AppUserModel_ID, |pv| {
                let text = PropVariantToStringAlloc(pv).ok().map(|pw| {
                    let value = pw.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(pw.0 as *const _));
                    value
                });
                let _ = PropVariantClear(pv);
                text
            })
        });

        if exe_path.is_none() && aumid.is_none() {
            return None;
        }
        Some(ShortcutRecord {
            file_name: String::new(),
            exe_path,
            args,
            aumid,
        })
    }
}

#[cfg(target_os = "windows")]
fn prop_store_string<F>(
    store: &windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore,
    key: &windows::Win32::Foundation::PROPERTYKEY,
    finish: F,
) -> Option<String>
where
    F: FnOnce(&mut windows::Win32::System::Com::StructuredStorage::PROPVARIANT) -> Option<String>,
{
    let mut pv = unsafe { store.GetValue(key) }.ok()?;
    finish(&mut pv).filter(|text| !text.is_empty())
}

#[cfg(target_os = "windows")]
fn utf16_buf_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&unit| unit == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}

#[cfg(target_os = "windows")]
fn com_guard() -> impl Drop {
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    struct Guard(bool);
    impl Drop for Guard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    Guard(hr.is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shortcut(file_name: &str, aumid: Option<&str>, exe: Option<&str>) -> ShortcutRecord {
        ShortcutRecord {
            file_name: file_name.to_string(),
            exe_path: exe.map(str::to_string),
            args: None,
            aumid: aumid.map(str::to_string),
        }
    }

    #[test]
    fn fixture_preserves_the_native_taskbar_order() {
        let blob = include_bytes!("../../../tests/fixtures/taskband_favorites.bin");
        let tokens = parse_taskband_order(blob);
        assert_eq!(tokens.len(), 5);
        assert!(
            matches!(&tokens[0], TaskbandToken::Lnk(name) if name.eq_ignore_ascii_case("File Explorer.lnk"))
        );
        assert!(
            matches!(&tokens[1], TaskbandToken::Aumid(aumid) if aumid.eq_ignore_ascii_case("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App"))
        );
        assert!(
            matches!(&tokens[2], TaskbandToken::Lnk(name) if name.to_ascii_lowercase().ends_with("antigravity.lnk"))
        );
        assert!(
            matches!(&tokens[3], TaskbandToken::Aumid(aumid) if aumid.eq_ignore_ascii_case("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"))
        );
        assert!(
            matches!(&tokens[4], TaskbandToken::Lnk(name) if name.eq_ignore_ascii_case("Firefox.lnk"))
        );

        let shortcuts = vec![
            shortcut(
                "File Explorer.lnk",
                Some("Microsoft.Windows.Explorer"),
                Some(r"C:\Windows\explorer.exe"),
            ),
            shortcut(
                "Antigravity.lnk",
                Some("electron.app.Antigravity"),
                Some(r"D:\Apps\Antigravity.exe"),
            ),
            shortcut(
                "Firefox.lnk",
                None,
                Some(r"C:\Program Files\Mozilla Firefox\firefox.exe"),
            ),
        ];
        let pins = assemble_pins(&tokens, &shortcuts);
        let names: Vec<&str> = pins.iter().map(|pin| pin.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "File Explorer",
                "WindowsTerminal",
                "Antigravity",
                "WindowsCalculator",
                "Firefox"
            ]
        );
    }

    #[test]
    fn this_machine_taskband_registry_parses() {
        let Some(blob) = read_taskband_favorites() else {
            return;
        };
        assert!(
            parse_taskband_order(&blob).len() >= 3,
            "Favorites blob did not yield pinned apps"
        );
    }

    #[test]
    fn this_machine_shortcuts_resolve_a_target() {
        let shortcuts = read_taskbar_shortcuts();
        let Some(explorer) = shortcuts
            .iter()
            .find(|shortcut| shortcut.file_name.eq_ignore_ascii_case("File Explorer.lnk"))
        else {
            return;
        };
        assert!(
            explorer.exe_path.is_some() || explorer.aumid.is_some(),
            "File Explorer.lnk resolved to {explorer:?}"
        );
    }

    #[test]
    fn empty_and_garbage_taskband_yields_no_tokens() {
        assert!(parse_taskband_order(&[]).is_empty());
        assert!(parse_taskband_order(&[0, 1, 2, 3, b'.', 0]).is_empty());
        assert!(parse_taskband_order(&[0xFF; 64]).is_empty());
    }

    #[test]
    fn tokens_light_shortcuts_and_keep_aumid_only_apps() {
        let tokens = vec![
            TaskbandToken::Lnk("File Explorer.lnk".into()),
            TaskbandToken::Aumid("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App".into()),
            TaskbandToken::Lnk("IAntigravity.lnk".into()),
            TaskbandToken::Lnk("Firefox.lnk".into()),
        ];
        let shortcuts = vec![
            shortcut(
                "Firefox.lnk",
                None,
                Some(r"C:\Program Files\Mozilla Firefox\firefox.exe"),
            ),
            shortcut(
                "File Explorer.lnk",
                Some("Microsoft.Windows.Explorer"),
                Some(r"C:\Windows\explorer.exe"),
            ),
            shortcut(
                "Antigravity.lnk",
                Some("electron.app.Antigravity"),
                Some(r"D:\Apps\Antigravity.exe"),
            ),
            shortcut(
                "Notepad.lnk",
                None,
                Some(r"C:\Windows\System32\notepad.exe"),
            ),
        ];
        let pins = assemble_pins(&tokens, &shortcuts);
        let names: Vec<&str> = pins.iter().map(|pin| pin.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "File Explorer",
                "WindowsTerminal",
                "Antigravity",
                "Firefox",
                "Notepad"
            ]
        );
        assert_eq!(pins[0].id, "microsoft.windows.explorer");
        assert_eq!(
            pins[1].aumid.as_deref(),
            Some("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App")
        );
        assert!(pins[1].exe_path.is_none());
        assert_eq!(pins[2].name, "Antigravity");
    }

    #[test]
    fn missing_taskband_order_falls_back_to_shortcut_names() {
        let shortcuts = vec![
            shortcut("Firefox.lnk", None, Some(r"C:\Firefox\firefox.exe")),
            shortcut("Antigravity.lnk", None, Some(r"D:\Antigravity.exe")),
            shortcut("File Explorer.lnk", None, Some(r"C:\Windows\explorer.exe")),
        ];
        let pins = assemble_pins(&[], &shortcuts);
        let names: Vec<&str> = pins.iter().map(|pin| pin.name.as_str()).collect();
        assert_eq!(names, vec!["Antigravity", "File Explorer", "Firefox"]);
    }
}

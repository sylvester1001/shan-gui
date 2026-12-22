//! UAC prompt detection and native `Shell_TrayWnd` button matching.

use windows::Win32::Foundation::HWND;

use super::identity::query_window_identity;
use super::win_util::{get_window_class, get_window_title};

/// Detects the UAC consent prompt (`consent.exe`, SYSTEM integrity). When the process path is
/// unreadable we fall back to the dialog class + localized title.
pub(super) fn is_uac_window(exe_path: Option<&str>, class_name: &str, title: &str) -> bool {
    if let Some(path) = exe_path {
        return path.to_ascii_lowercase().ends_with("\\consent.exe");
    }
    let uac_title = UAC_TITLES.iter().any(|t| title.contains(t));
    uac_title && matches!(class_name, "#32770" | "Credential Dialog Xaml Host")
}

const UAC_TITLES: [&str; 2] = ["用户帐户控制", "User Account Control"];

/// Target description used to find the matching button on the native `Shell_TrayWnd`.
#[derive(Clone, Debug)]
pub struct NativeButtonTarget {
    pub hwnd_raw: isize,
    pub title: String,
    pub exe_file_name: Option<String>,
    pub aumid: Option<String>,
    pub is_uac: bool,
}

/// Win11 native per-window task buttons expose `AutomationId = "Window: 0x<hwnd>"`.
pub fn native_button_exact(auto_id: &str, target: &NativeButtonTarget) -> bool {
    auto_id.eq_ignore_ascii_case(&format!("Window: 0x{:x}", target.hwnd_raw))
}

/// Fuzzy fallback: decide whether a native taskbar button (UIA `Name` / `AutomationId`)
/// belongs to `target` when the exact window id is not exposed (e.g. grouped buttons).
pub fn native_button_matches(name: &str, auto_id: &str, target: &NativeButtonTarget) -> bool {
    let name_l = name.to_lowercase();
    let id_l = auto_id.to_lowercase();
    if target.is_uac {
        return UAC_TITLES
            .iter()
            .any(|t| name_l.contains(&t.to_lowercase()))
            || id_l.contains("consent");
    }
    let title_l = target.title.to_lowercase();
    if !title_l.is_empty() && (name_l == title_l || name_l.starts_with(&format!("{title_l} - "))) {
        return true;
    }
    if let Some(aumid) = target.aumid.as_deref() {
        if !aumid.is_empty() && id_l.contains(&aumid.to_lowercase()) {
            return true;
        }
    }
    if let Some(file) = target.exe_file_name.as_deref() {
        if !file.is_empty() && id_l.contains(&file.to_lowercase()) {
            return true;
        }
    }
    false
}

/// Fast UI-thread UAC check that avoids `SHGetPropertyStoreForWindow` COM overhead on
/// normal taskbar clicks. UAC consent prompts always use `#32770` or `Credential Dialog Xaml Host`.
pub(super) fn is_uac_hwnd_fast(hwnd: HWND) -> bool {
    let class_name = get_window_class(hwnd);
    if !matches!(class_name.as_str(), "#32770" | "Credential Dialog Xaml Host") {
        return false;
    }
    let title = get_window_title(hwnd);
    let mut pid = 0u32;
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if let Some(exe_name) = crate::win32::window::process_exe_name(pid) {
        return exe_name == "consent.exe";
    }
    is_uac_window(None, &class_name, &title)
}

pub(super) fn build_native_target(hwnd: HWND) -> NativeButtonTarget {
    let class_name = get_window_class(hwnd);
    let title = get_window_title(hwnd);
    let ident = query_window_identity(hwnd, &class_name);
    let exe_file_name = ident
        .exe_path
        .as_deref()
        .and_then(|p| p.rsplit('\\').next())
        .map(str::to_string);
    let is_uac = is_uac_window(ident.exe_path.as_deref(), &class_name, &title);
    NativeButtonTarget {
        hwnd_raw: hwnd.0 as isize,
        title,
        exe_file_name,
        aumid: ident.aumid,
        is_uac,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uac_window_detection_by_exe_or_dialog_title() {
        assert!(is_uac_window(
            Some(r"C:\Windows\System32\consent.exe"),
            "",
            ""
        ));
        assert!(!is_uac_window(
            Some(r"C:\Windows\System32\taskmgr.exe"),
            "#32770",
            "用户帐户控制"
        ));
        assert!(is_uac_window(
            None,
            "Credential Dialog Xaml Host",
            "用户帐户控制"
        ));
        assert!(is_uac_window(None, "#32770", "User Account Control"));
        assert!(!is_uac_window(None, "#32770", "Properties"));
    }

    #[test]
    fn native_button_matching_prefers_uac_then_title_then_exe() {
        let uac = NativeButtonTarget {
            hwnd_raw: 0x1,
            title: "用户帐户控制".into(),
            exe_file_name: Some("consent.exe".into()),
            aumid: None,
            is_uac: true,
        };
        assert!(native_button_matches(
            "用户帐户控制 - 1 个运行窗口",
            "Appid: x",
            &uac
        ));
        assert!(!native_button_matches(
            "Firefox",
            "Appid: firefox.exe",
            &uac
        ));

        let tm = NativeButtonTarget {
            hwnd_raw: 0x110886,
            title: "Task Manager".into(),
            exe_file_name: Some("Taskmgr.exe".into()),
            aumid: None,
            is_uac: false,
        };
        assert!(native_button_exact("Window: 0x110886", &tm));
        assert!(!native_button_exact("Window: 0x30c12", &tm));
        assert!(native_button_matches(
            "Task Manager - 1 running window",
            "",
            &tm
        ));
        assert!(native_button_matches(
            "任务管理器",
            "Appid: C:\\Windows\\System32\\taskmgr.exe",
            &tm
        ));
        assert!(!native_button_matches("Firefox", "Appid: firefox.exe", &tm));

        // "PowerShell" must not fuzzy-match the elevated "管理员:PowerShell" button.
        let ps = NativeButtonTarget {
            hwnd_raw: 0x30c12,
            title: "PowerShell".into(),
            exe_file_name: None,
            aumid: None,
            is_uac: false,
        };
        assert!(native_button_matches(
            "PowerShell - 2 个运行窗口",
            "Window: 0x30c12",
            &ps
        ));
        assert!(!native_button_matches(
            "管理员:PowerShell - 2 个运行窗口",
            "Window: 0xa12ea",
            &ps
        ));
    }
}

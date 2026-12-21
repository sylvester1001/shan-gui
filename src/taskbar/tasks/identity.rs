//! Window → application identity (AUMID / exe path / packaged-app detection).

use windows::{
    Win32::{
        Foundation::{ERROR_SUCCESS, HWND, LPARAM, PROPERTYKEY},
        Storage::{
            EnhancedStorage::{
                PKEY_AppUserModel_ID, PKEY_AppUserModel_RelaunchCommand,
                PKEY_AppUserModel_RelaunchIconResource,
            },
            Packaging::Appx::GetApplicationUserModelId,
        },
        System::{
            Com::{
                CoTaskMemFree,
                StructuredStorage::{PropVariantClear, PropVariantToStringAlloc},
            },
            Threading::{
                OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
        },
        UI::{
            Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
            WindowsAndMessaging::{EnumChildWindows, GetWindowThreadProcessId},
        },
    },
    core::{BOOL, PWSTR},
};

#[derive(Clone)]
pub(super) struct WindowIdentity {
    pub(super) app_key: String,
    pub(super) aumid: Option<String>,
    pub(super) relaunch_command: Option<String>,
    pub(super) relaunch_icon: Option<String>,
    pub(super) exe_path: Option<String>,
    pub(super) is_packaged: bool,
}

fn resolve_effective_pid(hwnd: HWND, class_name: &str) -> u32 {
    let mut parent_pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut parent_pid));
    }
    if class_name != "ApplicationFrameWindow" {
        return parent_pid;
    }

    struct ChildPid {
        parent_pid: u32,
        child_pid: u32,
    }
    unsafe extern "system" fn find_core_window(child: HWND, lparam: LPARAM) -> BOOL {
        let state = unsafe { &mut *(lparam.0 as *mut ChildPid) };
        let mut cpid = 0u32;
        unsafe { GetWindowThreadProcessId(child, Some(&mut cpid)) };
        if cpid != 0 && cpid != state.parent_pid {
            state.child_pid = cpid;
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut state = ChildPid {
        parent_pid,
        child_pid: 0,
    };
    unsafe {
        let _ = EnumChildWindows(
            Some(hwnd),
            Some(find_core_window),
            LPARAM(&mut state as *mut _ as isize),
        );
    }
    if state.child_pid != 0 {
        state.child_pid
    } else {
        parent_pid
    }
}

fn prop_store_string(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    unsafe {
        let mut pv = store.GetValue(key).ok()?;
        let res = PropVariantToStringAlloc(&pv).ok().map(|pw| {
            let s = pw.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pw.0 as *const _));
            s
        });
        let _ = PropVariantClear(&mut pv);
        res.filter(|s| !s.is_empty())
    }
}

pub(super) fn query_window_identity(hwnd: HWND, class_name: &str) -> WindowIdentity {
    let (prop_aumid, relaunch_command, relaunch_icon) = unsafe {
        match SHGetPropertyStoreForWindow::<IPropertyStore>(hwnd) {
            Ok(store) => (
                prop_store_string(&store, &PKEY_AppUserModel_ID),
                prop_store_string(&store, &PKEY_AppUserModel_RelaunchCommand),
                prop_store_string(&store, &PKEY_AppUserModel_RelaunchIconResource),
            ),
            Err(_) => (None, None, None),
        }
    };

    let pid = resolve_effective_pid(hwnd, class_name);
    let (exe_path, proc_aumid) = query_process_identity(pid);
    let aumid = canonicalize_aumid(
        prop_aumid.or_else(|| proc_aumid.clone()),
        class_name,
        exe_path.as_deref(),
    );
    let is_packaged =
        proc_aumid.is_some() || (class_name == "ApplicationFrameWindow" && aumid.is_some());

    let app_key = aumid
        .as_deref()
        .map(str::to_lowercase)
        .or_else(|| exe_path.as_deref().map(str::to_lowercase))
        .unwrap_or_else(|| format!("class:{}", class_name.to_lowercase()));

    WindowIdentity {
        app_key,
        aumid,
        relaunch_command,
        relaunch_icon,
        exe_path,
        is_packaged,
    }
}

const EXPLORER_AUMID: &str = "Microsoft.Windows.Explorer";

/// Synthesizes Windows's canonical Shell AUMID for built-in hosts (notably File Explorer
/// `CabinetWClass` windows) that omit `PKEY_AppUserModel_ID` on their HWND so they always
/// match their pinned slot in place instead of spawning a duplicate trailing entry.
fn canonicalize_aumid(
    aumid: Option<String>,
    class_name: &str,
    exe_path: Option<&str>,
) -> Option<String> {
    if aumid.is_some() {
        return aumid;
    }
    let is_explorer_class = class_name.eq_ignore_ascii_case("CabinetWClass");
    let is_explorer_exe = exe_path.is_some_and(|p| {
        let lower = p.replace('/', "\\").to_ascii_lowercase();
        lower == "explorer.exe" || lower.ends_with(r"\explorer.exe")
    });
    if is_explorer_class || is_explorer_exe {
        return Some(EXPLORER_AUMID.to_string());
    }
    None
}

fn query_process_identity(pid: u32) -> (Option<String>, Option<String>) {
    if pid == 0 {
        return (None, None);
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return (None, None);
        };

        let mut path_buf = vec![0u16; 512];
        let mut path_len = path_buf.len() as u32;
        let path_ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(path_buf.as_mut_ptr()),
            &mut path_len,
        )
        .is_ok();
        let exe_path = (path_ok && path_len > 0)
            .then(|| String::from_utf16_lossy(&path_buf[..path_len as usize]));

        let mut aumid_len: u32 = 0;
        let probe = GetApplicationUserModelId(handle, &mut aumid_len, None);
        let proc_aumid = if aumid_len > 1 && probe != ERROR_SUCCESS {
            let mut aumid_buf = vec![0u16; aumid_len as usize];
            let err = GetApplicationUserModelId(
                handle,
                &mut aumid_len,
                Some(PWSTR(aumid_buf.as_mut_ptr())),
            );
            if err == ERROR_SUCCESS {
                let text = String::from_utf16_lossy(&aumid_buf[..aumid_len as usize])
                    .trim_end_matches('\0')
                    .to_string();
                (!text.is_empty()).then_some(text)
            } else {
                None
            }
        } else {
            None
        };

        let _ = windows::Win32::Foundation::CloseHandle(handle);
        (exe_path, proc_aumid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalize_aumid_assigns_explorer_for_cabinet_windows_without_aumid() {
        assert_eq!(
            canonicalize_aumid(None, "CabinetWClass", Some(r"C:\Windows\explorer.exe")),
            Some("Microsoft.Windows.Explorer".to_string())
        );
        assert_eq!(
            canonicalize_aumid(None, "CabinetWClass", None),
            Some("Microsoft.Windows.Explorer".to_string())
        );
        assert_eq!(
            canonicalize_aumid(
                Some("Custom.App".to_string()),
                "CabinetWClass",
                Some(r"C:\Windows\explorer.exe"),
            ),
            Some("Custom.App".to_string())
        );
        assert_eq!(
            canonicalize_aumid(None, "Notepad", Some(r"C:\Windows\notepad.exe")),
            None
        );
    }
}

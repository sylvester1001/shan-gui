//! The only place that starts an application.
//!
//! The bar process stays at medium integrity, so a launched app does too.
//! If the bar itself was started from an elevated terminal, the child inherits
//! that elevation.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::{
    Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    core::{PCWSTR, w},
};

use crate::config::PinnedAppConfig;

pub fn launch(app: &PinnedAppConfig) {
    let name = app.name.clone();
    let app = app.clone();
    // ShellExecute pumps window messages. Calling it inside a click handler
    // re-enters GPUI while the UI lock is held and panics with
    // "RefCell already borrowed".
    let spawned = std::thread::Builder::new()
        .name("pin-launch".into())
        .spawn(move || launch_blocking(&app));
    if spawned.is_err() {
        log::warn!("[pins] failed to start launch thread for {name}");
    }
}

fn launch_blocking(app: &PinnedAppConfig) {
    let _com = com_apartment();
    if let Some(aumid) = nonempty(app.aumid.as_deref()) {
        let target = format!(r"shell:AppsFolder\{aumid}");
        shell_open(&target, None, None);
        return;
    }
    if let Some(exe) = nonempty(app.exe_path.as_deref()) {
        let dir = Path::new(exe).parent().and_then(|path| path.to_str());
        shell_open(exe, nonempty(app.args.as_deref()), dir);
        return;
    }
    log::warn!("[pins] {} has no launch target", app.name);
}

fn com_apartment() -> impl Drop {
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

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

fn shell_open(file: &str, params: Option<&str>, cwd: Option<&str>) {
    let file_w = wide(file);
    let params_w = params.map(wide);
    let cwd_w = cwd.map(wide);
    let code = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(file_w.as_ptr()),
            params_w
                .as_ref()
                .map(|text| PCWSTR(text.as_ptr()))
                .unwrap_or_else(PCWSTR::null),
            cwd_w
                .as_ref()
                .map(|text| PCWSTR(text.as_ptr()))
                .unwrap_or_else(PCWSTR::null),
            SW_SHOWNORMAL,
        )
    };
    if (code.0 as isize) <= 32 {
        log::warn!("[pins] launch failed for {file} (code {})", code.0 as isize);
    }
}

fn wide(text: &str) -> Vec<u16> {
    OsStr::new(text).encode_wide().chain(Some(0)).collect()
}

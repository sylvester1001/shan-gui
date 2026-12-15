//! Application-level registry of ShanGui's own bar/plate HWNDs for capture exclusion.

#[cfg(windows)]
use std::sync::Mutex;

#[cfg(windows)]
use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{
        IsWindow, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
    },
};

#[cfg(windows)]
static BAR_HWNDS: Mutex<Vec<isize>> = Mutex::new(Vec::new());

/// Records a UI or glass HWND so every capture session can exclude the whole bar.
#[cfg(windows)]
pub fn register_bar_hwnd(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    let mut hwnds = BAR_HWNDS.lock().unwrap_or_else(|err| err.into_inner());
    if !hwnds.contains(&hwnd_raw) {
        hwnds.push(hwnd_raw);
    }
}

/// Removes a closed/temporary window (such as the Settings window) from capture exclusion.
#[cfg(windows)]
pub fn unregister_bar_hwnd(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    let mut hwnds = BAR_HWNDS.lock().unwrap_or_else(|err| err.into_inner());
    hwnds.retain(|&raw| raw != hwnd_raw);
}

#[cfg(windows)]
pub fn bar_hwnds() -> Vec<HWND> {
    let hwnds = BAR_HWNDS.lock().unwrap_or_else(|err| err.into_inner());
    hwnds
        .iter()
        .copied()
        .map(|raw| HWND(raw as *mut core::ffi::c_void))
        .filter(|hwnd| unsafe { IsWindow(Some(*hwnd)) }.as_bool())
        .collect()
}

/// `exclude` selects `WDA_EXCLUDEFROMCAPTURE` for Desktop Duplication.
/// WGC passes `false`, which is `WDA_NONE`, so screenshots and recordings show the bar.
/// Call this before `DuplicateOutput` when falling back, after the windows exist.
#[cfg(windows)]
pub fn set_bar_capture_exclusion(exclude: bool) {
    let affinity = if exclude {
        WDA_EXCLUDEFROMCAPTURE
    } else {
        WDA_NONE
    };
    for hwnd in bar_hwnds() {
        let _ = unsafe { SetWindowDisplayAffinity(hwnd, affinity) };
    }
}

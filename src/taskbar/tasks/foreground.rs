//! Tracks the last non-bar foreground window so clicks on the bar keep the right target.

use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::HWND;

use super::win_util::is_own_process_window;

pub(crate) static LAST_EXTERNAL_FG: AtomicIsize = AtomicIsize::new(0);

pub fn record_external_foreground(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut _);
    if is_own_process_window(hwnd) {
        return;
    }
    LAST_EXTERNAL_FG.store(hwnd_raw, Ordering::Relaxed);
}

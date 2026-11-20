//! Tracks the last non-bar foreground window so clicks on the bar keep the right target.

use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::HWND;

use super::win_util::is_own_process_window;

static LAST_EXTERNAL_FG: AtomicIsize = AtomicIsize::new(0);

pub fn last_external_fg() -> isize {
    LAST_EXTERNAL_FG.load(Ordering::Relaxed)
}

pub fn set_last_external_fg(hwnd_raw: isize) {
    LAST_EXTERNAL_FG.store(hwnd_raw, Ordering::Relaxed);
}

pub fn clear_last_external_fg() {
    LAST_EXTERNAL_FG.store(0, Ordering::Relaxed);
}

pub fn record_external_foreground(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut _);
    if is_own_process_window(hwnd) {
        return;
    }
    set_last_external_fg(hwnd_raw);
}

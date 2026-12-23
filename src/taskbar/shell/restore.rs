//! Native taskbar takeover persistence, startup self-healing, and low-level restore primitives.
//!
//! All low-level restore helpers (`restore_tray_style`, `restore_system_tray_window`,
//! `restore_workarea_and_broadcast`) are shared between normal exit, startup self-healing,
//! `--restore-taskbar`, and the lock-free unhandled-exception filter so restoration behavior
//! stays consistent and single-sourced.

use std::path::Path;

use serde::{Deserialize, Serialize};
use windows::{
    Win32::{
        Foundation::{
            COLORREF, CloseHandle, FILETIME, HWND, LPARAM, POINT, RECT, STILL_ACTIVE, WPARAM,
        },
        Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
            MonitorFromPoint, MonitorFromWindow,
        },
        System::Threading::{
            GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess,
            PROCESS_QUERY_LIMITED_INFORMATION,
        },
        UI::WindowsAndMessaging::{
            FindWindowExW, FindWindowW, GWL_EXSTYLE, GetClassNameW, GetWindowLongPtrW,
            GetWindowRect, IsWindow, IsWindowVisible, LWA_ALPHA, MONITORINFOF_PRIMARY,
            SPI_SETWORKAREA, SW_SHOWNA, SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE,
            SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
            SendNotifyMessageW, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos,
            ShowWindow, ShowWindowAsync, SystemParametersInfoW, WM_SETTINGCHANGE, WS_EX_LAYERED,
            WS_EX_TRANSPARENT,
        },
    },
    core::w,
};

use crate::layout::PhysRect;

pub(crate) const TAKEOVER_TRAY_EXSTYLE_MASK: u32 = WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl From<PhysRect> for SavedRect {
    fn from(r: PhysRect) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

impl From<SavedRect> for PhysRect {
    fn from(r: SavedRect) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

/// Per-secondary-monitor native taskbar (`Shell_SecondaryTrayWnd`) state recorded during
/// takeover so normal exit, crash recovery, and `--restore-taskbar` restore both the
/// window style and the secondary monitor's original work area symmetrically.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecondaryTrayState {
    pub hwnd_raw: isize,
    pub orig_exstyle: isize,
    pub added_exstyle: u32,
    pub monitor_rect: SavedRect,
    pub orig_workarea: SavedRect,
}

/// Minimal state persisted while ShanGui owns the native taskbar so a hard termination
/// can be healed cleanly on the next launch or via `--restore-taskbar`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeoverState {
    pub owner_pid: u32,
    pub owner_start_time_100ns: u64,
    pub tray_hwnd: isize,
    pub added_ex_style: u32,
    pub orig_workarea: SavedRect,
    #[serde(default)]
    pub secondary_trays: Vec<SecondaryTrayState>,
}

/// Computes the exact subset of `WS_EX_LAYERED | WS_EX_TRANSPARENT` bits that ShanGui
/// actually adds on top of `Shell_TrayWnd`'s original extended style.
pub(crate) fn compute_added_ex_style(orig_ex: isize) -> u32 {
    TAKEOVER_TRAY_EXSTYLE_MASK & !(orig_ex as u32)
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

/// Returns `(pid, creation_time_100ns)` for the current process so PID reuse can never
/// fool stale-owner detection.
pub(crate) fn current_process_identity() -> (u32, u64) {
    let pid = std::process::id();
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let start_time = unsafe {
        if GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
        .is_ok()
        {
            filetime_to_u64(created)
        } else {
            0
        }
    };
    (pid, start_time)
}

/// Returns `true` only if `pid` is still running AND its process creation timestamp
/// matches `expected_start_100ns` (when non-zero).
pub(crate) fn is_same_process_alive(pid: u32, expected_start_100ns: u64) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut exit_code: u32 = 0;
        let still_running =
            GetExitCodeProcess(handle, &mut exit_code).is_ok() && exit_code == STILL_ACTIVE.0 as u32;
        let same_instance = if still_running && expected_start_100ns != 0 {
            let mut created = FILETIME::default();
            let mut exited = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user).is_ok()
                && filetime_to_u64(created) == expected_start_100ns
        } else {
            still_running
        };
        let _ = CloseHandle(handle);
        same_instance
    }
}

/// Validates `orig` against the current primary monitor bounds. If display resolution or
/// DPI changed while ShanGui was active, derives a valid work area from `monitor` minus
/// the current native taskbar rect (`tray_rect`) so restored windows never collapse into
/// a stale corner.
pub(crate) fn resolve_safe_workarea(
    orig: PhysRect,
    monitor: PhysRect,
    tray_rect: Option<PhysRect>,
) -> PhysRect {
    let mon_w = monitor.width();
    let mon_h = monitor.height();
    let orig_w = orig.width();
    let orig_h = orig.height();

    let orig_fits_monitor = mon_w > 0
        && mon_h > 0
        && orig_w >= mon_w / 2
        && orig_h >= mon_h / 2
        && orig.left >= monitor.left
        && orig.top >= monitor.top
        && orig.right <= monitor.right
        && orig.bottom <= monitor.bottom;
    if orig_fits_monitor {
        return orig;
    }

    derive_workarea_from_monitor_and_tray(monitor, tray_rect)
}

fn derive_workarea_from_monitor_and_tray(
    monitor: PhysRect,
    tray_rect: Option<PhysRect>,
) -> PhysRect {
    let Some(tray) = tray_rect else {
        return monitor;
    };
    let mon_w = monitor.width();
    let mon_h = monitor.height();
    if mon_w <= 0 || mon_h <= 0 || tray.width() <= 0 || tray.height() <= 0 {
        return monitor;
    }

    let mut candidate = monitor;
    let is_horizontal = tray.width() >= tray.height();
    if is_horizontal {
        let tray_h = tray.height();
        if tray_h > 0 && tray_h < mon_h / 2 {
            let dist_bottom = (monitor.bottom - tray.bottom).abs();
            let dist_top = (tray.top - monitor.top).abs();
            if dist_bottom <= dist_top {
                candidate.bottom = tray.top.clamp(monitor.top + mon_h / 2, monitor.bottom);
            } else {
                candidate.top = tray.bottom.clamp(monitor.top, monitor.bottom - mon_h / 2);
            }
        }
    } else {
        let tray_w = tray.width();
        if tray_w > 0 && tray_w < mon_w / 2 {
            let dist_left = (tray.left - monitor.left).abs();
            let dist_right = (monitor.right - tray.right).abs();
            if dist_left <= dist_right {
                candidate.left = tray.right.clamp(monitor.left, monitor.right - mon_w / 2);
            } else {
                candidate.right = tray.left.clamp(monitor.left + mon_w / 2, monitor.right);
            }
        }
    }

    if candidate.width() > 0 && candidate.height() > 0 {
        candidate
    } else {
        monitor
    }
}

/// Computes the target expanded work area for a secondary monitor whose native
/// `Shell_SecondaryTrayWnd` is hidden. Returns `Some(monitor_rect)` only when expansion is
/// actually needed so already-full monitors avoid redundant `SPI_SETWORKAREA` calls.
pub(crate) fn compute_secondary_expanded_workarea(
    monitor_rect: PhysRect,
    current_workarea: PhysRect,
) -> Option<PhysRect> {
    if monitor_rect.right <= monitor_rect.left || monitor_rect.bottom <= monitor_rect.top {
        return None;
    }
    (current_workarea != monitor_rect).then_some(monitor_rect)
}

/// Resolves the safe work area to restore on a secondary monitor. Keeps `orig_workarea`
/// verbatim when the monitor bounds match `saved_monitor`; if the secondary monitor was
/// resized or repositioned while hidden, derives a fresh work area from `current_monitor`
/// minus `tray_rect`.
pub(crate) fn resolve_secondary_restore_workarea(
    saved_monitor: PhysRect,
    orig_workarea: PhysRect,
    current_monitor: PhysRect,
    tray_rect: Option<PhysRect>,
) -> PhysRect {
    if saved_monitor == current_monitor {
        resolve_safe_workarea(orig_workarea, current_monitor, tray_rect)
    } else {
        derive_workarea_from_monitor_and_tray(current_monitor, tray_rect)
    }
}

const SECONDARY_TRAY_CLASS_UTF16: &[u16] = &[
    b'S' as u16,
    b'h' as u16,
    b'e' as u16,
    b'l' as u16,
    b'l' as u16,
    b'_' as u16,
    b'S' as u16,
    b'e' as u16,
    b'c' as u16,
    b'o' as u16,
    b'n' as u16,
    b'd' as u16,
    b'a' as u16,
    b'r' as u16,
    b'y' as u16,
    b'T' as u16,
    b'r' as u16,
    b'a' as u16,
    b'y' as u16,
    b'W' as u16,
    b'n' as u16,
    b'd' as u16,
];

/// Verifies that `hwnd` is a live `Shell_SecondaryTrayWnd` window without heap allocation
/// so it is safe to call from both normal restore paths and the crash exception filter.
pub(crate) unsafe fn is_secondary_tray_hwnd(hwnd: HWND) -> bool {
    if hwnd.is_invalid() {
        return false;
    }
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return false;
        }
        let mut buf = [0u16; 32];
        let len = GetClassNameW(hwnd, &mut buf) as usize;
        len == SECONDARY_TRAY_CLASS_UTF16.len() && buf[..len] == *SECONDARY_TRAY_CLASS_UTF16
    }
}

/// Enumerates all top-level `Shell_SecondaryTrayWnd` windows currently owned by Explorer.
pub(crate) unsafe fn enumerate_secondary_tray_hwnds() -> Vec<HWND> {
    let mut trays = Vec::new();
    let mut prev = HWND::default();
    for _ in 0..64 {
        let next = unsafe { FindWindowExW(None, Some(prev), w!("Shell_SecondaryTrayWnd"), None) };
        match next {
            Ok(hwnd) if !hwnd.is_invalid() && hwnd != prev => {
                trays.push(hwnd);
                prev = hwnd;
            }
            _ => break,
        }
    }
    trays
}

/// Returns `(monitor_rect, work_area)` for the **non-primary** monitor hosting `hwnd`.
/// Returns `None` if the monitor cannot be queried or resolves to the primary monitor.
pub(crate) unsafe fn secondary_monitor_rects_for_hwnd(hwnd: HWND) -> Option<(PhysRect, PhysRect)> {
    if hwnd.is_invalid() {
        return None;
    }
    unsafe {
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if hmon.is_invalid() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut info).as_bool() {
            return None;
        }
        if (info.dwFlags & MONITORINFOF_PRIMARY) != 0 {
            return None;
        }
        let mon = PhysRect {
            left: info.rcMonitor.left,
            top: info.rcMonitor.top,
            right: info.rcMonitor.right,
            bottom: info.rcMonitor.bottom,
        };
        let work = PhysRect {
            left: info.rcWork.left,
            top: info.rcWork.top,
            right: info.rcWork.right,
            bottom: info.rcWork.bottom,
        };
        Some((mon, work))
    }
}

/// Restores all recorded secondary taskbar windows and their monitors' original work areas.
/// Returns `true` if at least one secondary tray or secondary monitor work area was restored.
pub(crate) unsafe fn restore_secondary_trays(entries: &[SecondaryTrayState]) -> bool {
    if entries.is_empty() {
        return false;
    }
    let live_trays = unsafe { enumerate_secondary_tray_hwnds() };
    let live_monitors = crate::layout::enumerate_monitors();
    let mut restored_any = false;

    for entry in entries {
        let saved_mon: PhysRect = entry.monitor_rect.into();
        let orig_wa: PhysRect = entry.orig_workarea.into();

        let matched_tray = live_trays
            .iter()
            .copied()
            .find(|h| h.0 as isize == entry.hwnd_raw);
        if let Some(tray) = matched_tray {
            unsafe {
                restore_tray_style(tray, entry.added_exstyle, false);
            }
            restored_any = true;
        }

        let current_mon = matched_tray
            .and_then(|tray| unsafe { secondary_monitor_rects_for_hwnd(tray) }.map(|(m, _)| m))
            .or_else(|| {
                live_monitors
                    .iter()
                    .find(|m| !m.is_primary && m.bounds_phys == saved_mon)
                    .map(|m| m.bounds_phys)
            });

        if let Some(cur_mon) = current_mon {
            let tray_rect = matched_tray.and_then(tray_window_rect).or_else(|| {
                live_trays.iter().copied().find_map(|h| {
                    let (m, _) = unsafe { secondary_monitor_rects_for_hwnd(h) }?;
                    (m == cur_mon).then(|| tray_window_rect(h)).flatten()
                })
            });
            let safe_wa = resolve_secondary_restore_workarea(saved_mon, orig_wa, cur_mon, tray_rect);
            unsafe {
                apply_workarea_quiet(safe_wa);
            }
            restored_any = true;
        }
    }

    restored_any
}

/// Fallback secondary-tray restoration for `--restore-taskbar` when no saved takeover state
/// exists on disk. Only touches visible or click-through secondary trays so users who
/// disabled secondary taskbars in Windows Settings are unaffected.
pub(crate) unsafe fn restore_all_secondary_trays_fallback() -> bool {
    let live_trays = unsafe { enumerate_secondary_tray_hwnds() };
    let mut restored_any = false;
    for tray in live_trays {
        let should_restore = unsafe {
            let ex = GetWindowLongPtrW(tray, GWL_EXSTYLE) as u32;
            IsWindowVisible(tray).as_bool() || (ex & WS_EX_TRANSPARENT.0) != 0
        };
        if !should_restore {
            continue;
        }
        unsafe {
            restore_tray_style(tray, TAKEOVER_TRAY_EXSTYLE_MASK, false);
            if let Some((mon_rect, _)) = secondary_monitor_rects_for_hwnd(tray) {
                let safe_wa =
                    derive_workarea_from_monitor_and_tray(mon_rect, tray_window_rect(tray));
                apply_workarea_quiet(safe_wa);
            }
        }
        restored_any = true;
    }
    restored_any
}

/// Broadcasts a single asynchronous `WM_SETTINGCHANGE(SPI_SETWORKAREA)` so maximized windows
/// across all monitors re-layout after work-area changes. Lock-free and allocation-free.
pub(crate) unsafe fn broadcast_workarea_change() {
    unsafe {
        let _ = SendNotifyMessageW(
            HWND(-1isize as *mut _), // HWND_BROADCAST
            WM_SETTINGCHANGE,
            WPARAM(SPI_SETWORKAREA.0 as usize),
            LPARAM(0),
        );
    }
}

pub(crate) fn primary_monitor_rect() -> Option<PhysRect> {
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        if hmon.is_invalid() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut info).as_bool() {
            return None;
        }
        let rc = info.rcMonitor;
        Some(PhysRect {
            left: rc.left,
            top: rc.top,
            right: rc.right,
            bottom: rc.bottom,
        })
    }
}

pub(crate) fn tray_window_rect(tray: HWND) -> Option<PhysRect> {
    if tray.is_invalid() {
        return None;
    }
    let mut rc = RECT::default();
    unsafe { GetWindowRect(tray, &mut rc).ok()? };
    Some(PhysRect {
        left: rc.left,
        top: rc.top,
        right: rc.right,
        bottom: rc.bottom,
    })
}

pub(crate) fn save_state_to(path: &Path, state: &TakeoverState) -> std::io::Result<()> {
    let body = toml::to_string_pretty(state).map_err(std::io::Error::other)?;
    crate::paths::atomic_write(path, body.as_bytes())
}

pub(crate) fn load_state_from(path: &Path) -> Option<TakeoverState> {
    let text = std::fs::read_to_string(path).ok()?;
    match toml::from_str::<TakeoverState>(&text) {
        Ok(state) => Some(state),
        Err(err) => {
            log::warn!("Ignoring invalid takeover state at {:?}: {err}", path);
            None
        }
    }
}

pub(crate) fn save_state(state: &TakeoverState) {
    let path = crate::paths::takeover_state_path();
    if let Err(err) = save_state_to(&path, state) {
        log::warn!("Failed to persist takeover state to {:?}: {err}", path);
    }
}

pub(crate) fn clear_state() {
    let path = crate::paths::takeover_state_path();
    if let Err(err) = std::fs::remove_file(&path) {
        if err.kind() != std::io::ErrorKind::NotFound {
            log::warn!("Failed to remove takeover state {:?}: {err}", path);
        }
    }
}

/// Restores opacity and removes only the extended style bits ShanGui added without altering
/// the window's visibility state (`SW_SHOW`/`SW_HIDE`).
pub(crate) unsafe fn clear_tray_transparency_style(
    tray: HWND,
    added_ex_style: u32,
    async_ops: bool,
) {
    if tray.is_invalid() {
        return;
    }
    unsafe {
        let _ = SetLayeredWindowAttributes(tray, COLORREF(0), 255, LWA_ALPHA);
        let cur_ex = GetWindowLongPtrW(tray, GWL_EXSTYLE);
        let bits_to_clear = if added_ex_style != 0 {
            added_ex_style as isize
        } else {
            WS_EX_TRANSPARENT.0 as isize
        };
        let cleaned = cur_ex & !bits_to_clear;
        if cleaned != cur_ex {
            SetWindowLongPtrW(tray, GWL_EXSTYLE, cleaned);
        }
        let mut flags =
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED;
        if async_ops {
            flags |= SWP_ASYNCWINDOWPOS;
        }
        let _ = SetWindowPos(tray, None, 0, 0, 0, 0, flags);
    }
}

/// Restores `Shell_TrayWnd` opacity and removes only the extended style bits ShanGui added.
///
/// Order matters: `SetLayeredWindowAttributes(alpha = 255)` MUST run before stripping
/// `WS_EX_LAYERED` so the window is guaranteed opaque even when Explorer originally owned
/// `WS_EX_LAYERED`.
///
/// When `async_ops` is `true` (used from the unhandled-exception filter), all cross-process
/// window operations are strictly asynchronous, lock-free, and allocation-free.
pub(crate) unsafe fn restore_tray_style(tray: HWND, added_ex_style: u32, async_ops: bool) {
    if tray.is_invalid() {
        return;
    }
    unsafe {
        clear_tray_transparency_style(tray, added_ex_style, async_ops);
        if async_ops {
            let _ = ShowWindowAsync(tray, SW_SHOWNA);
        } else {
            let _ = ShowWindow(tray, SW_SHOWNA);
        }
    }
}

/// Restores `System_TrayWnd` visibility if present. Lock-free and allocation-free.
pub(crate) unsafe fn restore_system_tray_window(async_ops: bool) {
    unsafe {
        if let Ok(sys_tray) = FindWindowW(w!("System_TrayWnd"), None) {
            if !sys_tray.is_invalid() {
                if async_ops {
                    let _ = ShowWindowAsync(sys_tray, SW_SHOWNA);
                } else {
                    let _ = ShowWindow(sys_tray, SW_SHOWNA);
                }
            }
        }
    }
}

/// Updates the kernel desktop work-area rectangle without synchronous `SPIF_SENDCHANGE`.
/// Lock-free and allocation-free.
pub(crate) unsafe fn apply_workarea_quiet(area: PhysRect) {
    let mut rc = RECT {
        left: area.left,
        top: area.top,
        right: area.right,
        bottom: area.bottom,
    };
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_SETWORKAREA,
            0,
            Some(&mut rc as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
}

/// Writes `area` to `SPI_SETWORKAREA` and emits a single asynchronous `WM_SETTINGCHANGE`
/// broadcast so maximized windows adjust immediately. Lock-free and allocation-free.
pub(crate) unsafe fn restore_workarea_and_broadcast(area: PhysRect) {
    unsafe {
        apply_workarea_quiet(area);
        broadcast_workarea_change();
    }
}

/// Heals a leftover native-taskbar takeover if a previous ShanGui process exited hard
/// without running its cleanup hooks. Returns `true` when recovery ran.
///
/// Safe to call before `resolve_geometry` and even when `SHAN_GUI_NO_SHELL_TAKEOVER` is set.
pub fn restore_if_stale_owner_exited() -> bool {
    let path = crate::paths::takeover_state_path();
    let Some(state) = load_state_from(&path) else {
        return false;
    };

    if is_same_process_alive(state.owner_pid, state.owner_start_time_100ns) {
        log::debug!(
            "[restore] takeover state belongs to live pid={}; skipping stale recovery",
            state.owner_pid
        );
        return false;
    }

    log::warn!(
        "[restore] detected stale takeover state from exited pid={}; restoring native taskbar",
        state.owner_pid
    );

    unsafe {
        let current_tray = super::tray_host::find_native_shell_tray_hwnd();
        if let Some(tray) = current_tray {
            if tray.0 as isize == state.tray_hwnd {
                restore_tray_style(tray, state.added_ex_style, false);
            } else {
                log::info!(
                    "[restore] Shell_TrayWnd handle changed ({:#x} -> {:#x}); leaving new Explorer tray style untouched",
                    state.tray_hwnd,
                    tray.0 as isize
                );
            }
        }
        restore_system_tray_window(false);
        let _ = restore_secondary_trays(&state.secondary_trays);

        let orig: PhysRect = state.orig_workarea.into();
        let safe_wa = match primary_monitor_rect() {
            Some(mon) => resolve_safe_workarea(orig, mon, current_tray.and_then(tray_window_rect)),
            None => orig,
        };
        restore_workarea_and_broadcast(safe_wa);
    }

    clear_state();
    true
}

/// Standalone emergency recovery entry point for `ShanGui.exe --restore-taskbar`.
pub fn run_cli_restore_taskbar() {
    if restore_if_stale_owner_exited() {
        log::info!("[restore] restored native taskbar from saved takeover state");
        return;
    }

    // Fallback when no stale state file exists: remove click-through transparency on the
    // current tray windows and derive clean work areas from each monitor & tray rect.
    unsafe {
        let current_tray = super::tray_host::find_native_shell_tray_hwnd();
        if let Some(tray) = current_tray {
            restore_tray_style(tray, TAKEOVER_TRAY_EXSTYLE_MASK, false);
        }
        restore_system_tray_window(false);
        let restored_secondary = restore_all_secondary_trays_fallback();

        if let Some(mon) = primary_monitor_rect() {
            let safe_wa =
                derive_workarea_from_monitor_and_tray(mon, current_tray.and_then(tray_window_rect));
            restore_workarea_and_broadcast(safe_wa);
        } else if restored_secondary {
            broadcast_workarea_change();
        }
    }
    clear_state();
    log::info!("[restore] completed fallback native taskbar restore");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_added_ex_style_preserves_preexisting_layered_bit() {
        assert_eq!(compute_added_ex_style(0), TAKEOVER_TRAY_EXSTYLE_MASK);
        assert_eq!(
            compute_added_ex_style(WS_EX_LAYERED.0 as isize),
            WS_EX_TRANSPARENT.0
        );
        assert_eq!(
            compute_added_ex_style((WS_EX_LAYERED | WS_EX_TRANSPARENT).0 as isize),
            0
        );
    }

    #[test]
    fn resolve_safe_workarea_keeps_valid_orig_and_adapts_after_resolution_change() {
        let mon_4k = PhysRect {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2160,
        };
        let orig_4k = PhysRect {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2088,
        };
        let tray_4k = PhysRect {
            left: 0,
            top: 2088,
            right: 3840,
            bottom: 2160,
        };
        // Same monitor dimensions -> keep exact saved workarea
        assert_eq!(resolve_safe_workarea(orig_4k, mon_4k, Some(tray_4k)), orig_4k);

        // Monitor switched from 1080p to 4K -> stale 1080p orig is discarded in favor of 4K - tray
        let stale_1080p = PhysRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        };
        assert_eq!(
            resolve_safe_workarea(stale_1080p, mon_4k, Some(tray_4k)),
            PhysRect {
                left: 0,
                top: 0,
                right: 3840,
                bottom: 2088,
            }
        );

        // Monitor shrunk from 4K to 1080p -> stale 4K orig exceeds monitor, adapt to 1080p - tray
        let mon_1080p = PhysRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let tray_1080p = PhysRect {
            left: 0,
            top: 1032,
            right: 1920,
            bottom: 1080,
        };
        assert_eq!(
            resolve_safe_workarea(orig_4k, mon_1080p, Some(tray_1080p)),
            PhysRect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1032,
            }
        );

        // Top-docked taskbar fallback
        let top_tray = PhysRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 48,
        };
        assert_eq!(
            resolve_safe_workarea(orig_4k, mon_1080p, Some(top_tray)),
            PhysRect {
                left: 0,
                top: 48,
                right: 1920,
                bottom: 1080,
            }
        );
    }

    #[test]
    fn takeover_state_round_trips_on_disk() {
        let base = std::env::temp_dir().join(format!(
            "shan_gui_takeover_state_test_{}",
            std::process::id()
        ));
        let path = base.join("takeover_state.toml");
        let _ = std::fs::remove_dir_all(&base);

        let state = TakeoverState {
            owner_pid: 4242,
            owner_start_time_100ns: 133_000_000_000_000_000,
            tray_hwnd: 0x10040,
            added_ex_style: WS_EX_TRANSPARENT.0,
            orig_workarea: SavedRect {
                left: 0,
                top: 0,
                right: 3840,
                bottom: 1368,
            },
            secondary_trays: vec![SecondaryTrayState {
                hwnd_raw: 0x20080,
                orig_exstyle: WS_EX_LAYERED.0 as isize,
                added_exstyle: WS_EX_TRANSPARENT.0,
                monitor_rect: SavedRect {
                    left: 3840,
                    top: 0,
                    right: 5760,
                    bottom: 1080,
                },
                orig_workarea: SavedRect {
                    left: 3840,
                    top: 0,
                    right: 5760,
                    bottom: 1032,
                },
            }],
        };
        save_state_to(&path, &state).unwrap();
        assert_eq!(load_state_from(&path), Some(state));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn takeover_state_deserializes_legacy_toml_without_secondary_trays() {
        let legacy_toml = r#"
owner_pid = 9001
owner_start_time_100ns = 133456789000000000
tray_hwnd = 65600
added_ex_style = 32

[orig_workarea]
left = 0
top = 0
right = 1920
bottom = 1032
"#;
        let parsed: TakeoverState = toml::from_str(legacy_toml).expect("legacy TOML must parse");
        assert_eq!(parsed.owner_pid, 9001);
        assert_eq!(parsed.tray_hwnd, 65600);
        assert!(parsed.secondary_trays.is_empty());
        assert_eq!(
            parsed.orig_workarea,
            SavedRect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1032,
            }
        );
    }

    #[test]
    fn secondary_workarea_expansion_and_restoration_logic() {
        let sec_mon = PhysRect {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1080,
        };
        let sec_wa = PhysRect {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1032,
        };
        let sec_tray = PhysRect {
            left: 1920,
            top: 1032,
            right: 3840,
            bottom: 1080,
        };

        // Needs expansion when secondary taskbar reserved 48px at bottom
        assert_eq!(
            compute_secondary_expanded_workarea(sec_mon, sec_wa),
            Some(sec_mon)
        );
        // No-op when already expanded to full monitor bounds
        assert_eq!(compute_secondary_expanded_workarea(sec_mon, sec_mon), None);

        // Unchanged secondary monitor restores exact original work area
        assert_eq!(
            resolve_secondary_restore_workarea(sec_mon, sec_wa, sec_mon, Some(sec_tray)),
            sec_wa
        );

        // Negative-origin left secondary monitor restores cleanly
        let left_mon = PhysRect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let left_wa = PhysRect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1032,
        };
        let left_tray = PhysRect {
            left: -1920,
            top: 1032,
            right: 0,
            bottom: 1080,
        };
        assert_eq!(
            compute_secondary_expanded_workarea(left_mon, left_wa),
            Some(left_mon)
        );
        assert_eq!(
            resolve_secondary_restore_workarea(left_mon, left_wa, left_mon, Some(left_tray)),
            left_wa
        );

        // Secondary monitor resized from 1080p -> 1440p while hidden -> derives fresh work area
        let sec_mon_1440 = PhysRect {
            left: 1920,
            top: 0,
            right: 4480,
            bottom: 1440,
        };
        let sec_tray_1440 = PhysRect {
            left: 1920,
            top: 1380,
            right: 4480,
            bottom: 1440,
        };
        assert_eq!(
            resolve_secondary_restore_workarea(
                sec_mon,
                sec_wa,
                sec_mon_1440,
                Some(sec_tray_1440)
            ),
            PhysRect {
                left: 1920,
                top: 0,
                right: 4480,
                bottom: 1380,
            }
        );
    }

    #[test]
    fn current_process_identity_reports_alive_and_rejects_mismatched_start_time() {
        let (pid, start) = current_process_identity();
        assert_ne!(pid, 0);
        assert_ne!(start, 0);
        assert!(is_same_process_alive(pid, start));
        assert!(!is_same_process_alive(pid, start.wrapping_add(1)));
        assert!(!is_same_process_alive(0, 0));
    }
}

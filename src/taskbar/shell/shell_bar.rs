use std::sync::{Condvar, Mutex, OnceLock};
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicIsize, AtomicPtr, AtomicU32, AtomicU64, Ordering,
};
use std::time::{Duration, Instant};

use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, RECT, WPARAM},
        System::{
            Diagnostics::Debug::{
                EXCEPTION_POINTERS, LPTOP_LEVEL_EXCEPTION_FILTER, SetUnhandledExceptionFilter,
            },
            SystemInformation::GetTickCount64,
        },
        UI::WindowsAndMessaging::{
            EnumWindows, FindWindowW, GWL_EXSTYLE, GetClassNameW, GetLayeredWindowAttributes,
            GetWindowLongPtrW, GetWindowThreadProcessId, IsWindow, IsWindowVisible, LWA_ALPHA,
            PostMessageW, SPI_GETWORKAREA, SPI_SETWORKAREA, SW_HIDE, SW_SHOWNA,
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendNotifyMessageW, SetLayeredWindowAttributes,
            SetWindowLongPtrW, ShowWindow, SystemParametersInfoW, WM_SETTINGCHANGE,
        },
    },
    core::{BOOL, w},
};

use super::restore::{
    self, SecondaryTrayState, TAKEOVER_TRAY_EXSTYLE_MASK, TakeoverState, apply_workarea_quiet,
    broadcast_workarea_change, clear_state, clear_tray_transparency_style, compute_added_ex_style,
    compute_secondary_expanded_workarea, current_process_identity, enumerate_secondary_tray_hwnds,
    is_secondary_tray_hwnd, primary_monitor_rect, resolve_safe_workarea,
    resolve_secondary_restore_workarea, restore_secondary_trays, restore_system_tray_window,
    restore_tray_style, restore_workarea_and_broadcast, save_state,
    secondary_monitor_rects_for_hwnd, tray_window_rect,
};
use crate::layout::PhysRect;

static TRAY_STATE_LOCK: Mutex<Vec<SecondaryTrayState>> = Mutex::new(Vec::new());
static LAST_RENOTIFY_TICK: AtomicU64 = AtomicU64::new(0);
static LAST_TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static ADDED_TRAY_EXSTYLE: AtomicU32 = AtomicU32::new(0);

const MAX_CRASH_SECONDARY_SLOTS: usize = 8;

struct CrashSecondarySlot {
    hwnd_raw: AtomicIsize,
    added_exstyle: AtomicU32,
    wa_valid: AtomicBool,
    wa_l: AtomicI32,
    wa_t: AtomicI32,
    wa_r: AtomicI32,
    wa_b: AtomicI32,
}

impl CrashSecondarySlot {
    const fn new() -> Self {
        Self {
            hwnd_raw: AtomicIsize::new(0),
            added_exstyle: AtomicU32::new(0),
            wa_valid: AtomicBool::new(false),
            wa_l: AtomicI32::new(0),
            wa_t: AtomicI32::new(0),
            wa_r: AtomicI32::new(0),
            wa_b: AtomicI32::new(0),
        }
    }
}

static CRASH_SECONDARY_SLOTS: [CrashSecondarySlot; MAX_CRASH_SECONDARY_SLOTS] = [
    CrashSecondarySlot::new(),
    CrashSecondarySlot::new(),
    CrashSecondarySlot::new(),
    CrashSecondarySlot::new(),
    CrashSecondarySlot::new(),
    CrashSecondarySlot::new(),
    CrashSecondarySlot::new(),
    CrashSecondarySlot::new(),
];

fn sync_crash_secondary_slots(entries: &[SecondaryTrayState]) {
    for (idx, slot) in CRASH_SECONDARY_SLOTS.iter().enumerate() {
        if let Some(entry) = entries.get(idx) {
            slot.wa_valid.store(false, Ordering::Release);
            slot.wa_l.store(entry.orig_workarea.left, Ordering::Relaxed);
            slot.wa_t.store(entry.orig_workarea.top, Ordering::Relaxed);
            slot.wa_r.store(entry.orig_workarea.right, Ordering::Relaxed);
            slot.wa_b.store(entry.orig_workarea.bottom, Ordering::Relaxed);
            slot.added_exstyle
                .store(entry.added_exstyle, Ordering::Relaxed);
            slot.hwnd_raw.store(entry.hwnd_raw, Ordering::Release);
            slot.wa_valid.store(true, Ordering::Release);
        } else {
            slot.hwnd_raw.store(0, Ordering::Release);
            slot.added_exstyle.store(0, Ordering::Relaxed);
            slot.wa_valid.store(false, Ordering::Release);
        }
    }
}

static TAKEOVER_ACTIVE: AtomicBool = AtomicBool::new(false);
static GUARD_THREAD_RUNNING: AtomicBool = AtomicBool::new(false);
static ORIG_WA_VALID: AtomicBool = AtomicBool::new(false);
static ORIG_WA_L: AtomicI32 = AtomicI32::new(0);
static ORIG_WA_T: AtomicI32 = AtomicI32::new(0);
static ORIG_WA_R: AtomicI32 = AtomicI32::new(0);
static ORIG_WA_B: AtomicI32 = AtomicI32::new(0);
static TARGET_WA_L: AtomicI32 = AtomicI32::new(0);
static TARGET_WA_T: AtomicI32 = AtomicI32::new(0);
static TARGET_WA_R: AtomicI32 = AtomicI32::new(0);
static TARGET_WA_B: AtomicI32 = AtomicI32::new(0);
static HOOKS_INSTALLED: AtomicBool = AtomicBool::new(false);
static PREV_EXCEPTION_FILTER: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(core::ptr::null_mut());
const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

pub struct ShellTakeoverGuard;

impl Drop for ShellTakeoverGuard {
    fn drop(&mut self) {
        restore_native_taskbar();
    }
}

pub fn install_restore_hooks() {
    if HOOKS_INSTALLED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_native_taskbar();
        prev_hook(info);
    }));

    unsafe {
        let _ = windows::Win32::System::Console::SetConsoleCtrlHandler(
            Some(console_ctrl_handler),
            true,
        );
        let prev: LPTOP_LEVEL_EXCEPTION_FILTER =
            SetUnhandledExceptionFilter(Some(unhandled_exception_filter));
        if let Some(prev_fn) = prev {
            PREV_EXCEPTION_FILTER.store(prev_fn as *mut core::ffi::c_void, Ordering::Release);
        }
    }
}

unsafe extern "system" fn console_ctrl_handler(_ctrl_type: u32) -> BOOL {
    restore_native_taskbar();
    // Return FALSE so default handler terminates the process after restoration.
    BOOL(0)
}

/// Lock-free, allocation-free, file-I/O-free emergency restoration on fatal native exceptions
/// (e.g. access violations in D3D/COM/FFI). Chains to any previously installed filter.
unsafe extern "system" fn unhandled_exception_filter(info: *const EXCEPTION_POINTERS) -> i32 {
    unsafe {
        emergency_restore_on_crash();
    }
    let prev_ptr = PREV_EXCEPTION_FILTER.load(Ordering::Acquire);
    if !prev_ptr.is_null() {
        let prev_fn: unsafe extern "system" fn(*const EXCEPTION_POINTERS) -> i32 =
            unsafe { core::mem::transmute(prev_ptr) };
        return unsafe { prev_fn(info) };
    }
    EXCEPTION_CONTINUE_SEARCH
}

/// Minimal async Win32-only restoration safe to invoke when process memory/locks are untrusted.
unsafe fn emergency_restore_on_crash() {
    if !TAKEOVER_ACTIVE.swap(false, Ordering::AcqRel) {
        return;
    }

    let tracked_tray = LAST_TRAY_HWND.swap(0, Ordering::AcqRel);
    let added_bits = ADDED_TRAY_EXSTYLE.swap(0, Ordering::AcqRel);

    unsafe {
        if let Some(tray) = super::tray_host::find_native_shell_tray_hwnd() {
            if tracked_tray == 0 || tray.0 as isize == tracked_tray {
                restore_tray_style(tray, added_bits, true);
            }
        }
        restore_system_tray_window(true);

        let mut restored_secondary = false;
        for slot in &CRASH_SECONDARY_SLOTS {
            let raw = slot.hwnd_raw.swap(0, Ordering::AcqRel);
            let added = slot.added_exstyle.swap(0, Ordering::AcqRel);
            let wa_ok = slot.wa_valid.swap(false, Ordering::AcqRel);
            if raw != 0 {
                let hwnd = HWND(raw as *mut _);
                if is_secondary_tray_hwnd(hwnd) {
                    restore_tray_style(hwnd, added, true);
                }
            }
            if wa_ok {
                let orig_sec = PhysRect {
                    left: slot.wa_l.load(Ordering::Relaxed),
                    top: slot.wa_t.load(Ordering::Relaxed),
                    right: slot.wa_r.load(Ordering::Relaxed),
                    bottom: slot.wa_b.load(Ordering::Relaxed),
                };
                apply_workarea_quiet(orig_sec);
                restored_secondary = true;
            }
        }

        if ORIG_WA_VALID.load(Ordering::Acquire) {
            let orig = PhysRect {
                left: ORIG_WA_L.load(Ordering::Relaxed),
                top: ORIG_WA_T.load(Ordering::Relaxed),
                right: ORIG_WA_R.load(Ordering::Relaxed),
                bottom: ORIG_WA_B.load(Ordering::Relaxed),
            };
            restore_workarea_and_broadcast(orig);
        } else if restored_secondary {
            broadcast_workarea_change();
        }
    }
}

pub fn takeover_bottom_taskbar(target_workarea: PhysRect) {
    // Always heal any stale takeover record from a previously hard-exited ShanGui
    // before sampling the native work area (even if takeover is disabled for this run).
    restore::restore_if_stale_owner_exited();

    if std::env::var_os("SHAN_GUI_NO_SHELL_TAKEOVER").is_some() {
        return;
    }

    install_restore_hooks();

    TARGET_WA_L.store(target_workarea.left, Ordering::Relaxed);
    TARGET_WA_T.store(target_workarea.top, Ordering::Relaxed);
    TARGET_WA_R.store(target_workarea.right, Ordering::Relaxed);
    TARGET_WA_B.store(target_workarea.bottom, Ordering::Relaxed);

    unsafe {
        if !ORIG_WA_VALID.load(Ordering::Acquire) {
            let mut orig = RECT::default();
            if SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                Some(&mut orig as *mut _ as *mut _),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
            .is_ok()
            {
                ORIG_WA_L.store(orig.left, Ordering::Relaxed);
                ORIG_WA_T.store(orig.top, Ordering::Relaxed);
                ORIG_WA_R.store(orig.right, Ordering::Relaxed);
                ORIG_WA_B.store(orig.bottom, Ordering::Relaxed);
                ORIG_WA_VALID.store(true, Ordering::Release);
            }
        }

        let _ = hide_native_taskbar_windows();
        apply_workarea_quiet(target_workarea);
        let _ = apply_secondary_workareas_quiet();
        TAKEOVER_ACTIVE.store(true, Ordering::Release);
    }

    persist_current_takeover_state();

    // Asynchronously notify existing non-tray windows once so maximized apps adjust.
    spawn_workarea_notify("takeover");
    super::flyout::lift_start_menu_if_needed(target_workarea.bottom);

    spawn_takeover_guard_thread();
}

fn saved_orig_workarea() -> Option<PhysRect> {
    ORIG_WA_VALID.load(Ordering::Acquire).then(|| PhysRect {
        left: ORIG_WA_L.load(Ordering::Relaxed),
        top: ORIG_WA_T.load(Ordering::Relaxed),
        right: ORIG_WA_R.load(Ordering::Relaxed),
        bottom: ORIG_WA_B.load(Ordering::Relaxed),
    })
}

fn persist_current_takeover_state() {
    let Some(orig_wa) = saved_orig_workarea() else {
        return;
    };
    let secondary_trays = TRAY_STATE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let (owner_pid, owner_start_time_100ns) = current_process_identity();
    let state = TakeoverState {
        owner_pid,
        owner_start_time_100ns,
        tray_hwnd: LAST_TRAY_HWND.load(Ordering::Acquire),
        added_ex_style: ADDED_TRAY_EXSTYLE.load(Ordering::Acquire),
        orig_workarea: orig_wa.into(),
        secondary_trays,
    };
    save_state(&state);
}

/// Bottom edge of our reserved work area (== bar top minus gap) while takeover is active.
pub fn target_workarea_bottom() -> Option<i32> {
    TAKEOVER_ACTIVE
        .load(Ordering::Acquire)
        .then(|| TARGET_WA_B.load(Ordering::Relaxed))
}

pub fn is_takeover_active() -> bool {
    TAKEOVER_ACTIVE.load(Ordering::Acquire)
}

pub fn toggle_takeover(target_workarea: Option<PhysRect>) {
    if is_takeover_active() {
        restore_native_taskbar();
    } else if let Some(wa) = target_workarea {
        takeover_bottom_taskbar(wa);
    }
}

fn spawn_workarea_notify(reason: &'static str) {
    std::thread::Builder::new()
        .name("workarea-notify".into())
        .spawn(move || {
            notify_workarea_changed_except_tray(reason);
        })
        .ok();
}

const GUARD_ACTIVE_POLL: Duration = Duration::from_millis(12);
const GUARD_IDLE_POLL: Duration = Duration::from_millis(250);
const GUARD_PAUSED_POLL: Duration = Duration::from_millis(500);
const GUARD_PERIODIC_CHECK: Duration = Duration::from_millis(1_000);
const GUARD_BURST_MS: u64 = 1_500;

static GUARD_BURST_UNTIL_TICK: AtomicU64 = AtomicU64::new(0);

fn guard_wake_signal() -> &'static (Mutex<u64>, Condvar) {
    static WAKE: OnceLock<(Mutex<u64>, Condvar)> = OnceLock::new();
    WAKE.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

/// Wakes `shell-takeover-guard` into its 12ms burst window for 1.5s so Start Menu /
/// Quick Settings openings (via click, `Win`, `Win+A`, or Dock resize) align on frame 0
/// while keeping idle CPU near zero between interactions.
pub fn notify_flyout_activity() {
    let until = unsafe { GetTickCount64() }.saturating_add(GUARD_BURST_MS);
    GUARD_BURST_UNTIL_TICK.store(until, Ordering::Release);
    if !GUARD_THREAD_RUNNING.load(Ordering::Acquire) {
        return;
    }
    let (lock, cv) = guard_wake_signal();
    let mut seq = lock.lock().unwrap_or_else(|e| e.into_inner());
    *seq = seq.wrapping_add(1);
    cv.notify_one();
}

fn spawn_takeover_guard_thread() {
    if GUARD_THREAD_RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    std::thread::Builder::new()
        .name("shell-takeover-guard".into())
        .spawn(|| {
            let (lock, cv) = guard_wake_signal();
            let mut seen_seq = *lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut last_periodic = Instant::now() - GUARD_PERIODIC_CHECK;

            while TAKEOVER_ACTIVE.load(Ordering::Acquire) {
                let paused = crate::glass::control::is_desktop_paused()
                    || crate::taskbar::fullscreen::is_fullscreen_hidden();
                let wait_dur = if paused {
                    GUARD_PAUSED_POLL
                } else {
                    let now_tick = unsafe { GetTickCount64() };
                    let in_burst = now_tick < GUARD_BURST_UNTIL_TICK.load(Ordering::Acquire);
                    if in_burst || super::flyout::any_cached_flyout_shown() {
                        GUARD_ACTIVE_POLL
                    } else {
                        GUARD_IDLE_POLL
                    }
                };

                {
                    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if *guard == seen_seq {
                        let (after, _) = cv
                            .wait_timeout(guard, wait_dur)
                            .unwrap_or_else(|e| e.into_inner());
                        seen_seq = *after;
                    } else {
                        seen_seq = *guard;
                    }
                }

                if !TAKEOVER_ACTIVE.load(Ordering::Acquire) {
                    break;
                }
                if crate::glass::control::is_desktop_paused()
                    || crate::taskbar::fullscreen::is_fullscreen_hidden()
                {
                    continue;
                }

                let target = PhysRect {
                    left: TARGET_WA_L.load(Ordering::Relaxed),
                    top: TARGET_WA_T.load(Ordering::Relaxed),
                    right: TARGET_WA_R.load(Ordering::Relaxed),
                    bottom: TARGET_WA_B.load(Ordering::Relaxed),
                };
                super::flyout::fast_lift_cached_flyouts(target.bottom);
                if last_periodic.elapsed() >= GUARD_PERIODIC_CHECK {
                    last_periodic = Instant::now();
                    super::flyout::lift_start_menu_if_needed(target.bottom);
                    ensure_takeover_active_quiet(target);
                }
            }
            GUARD_THREAD_RUNNING.store(false, Ordering::Release);
        })
        .ok();
}

fn saved_target_workarea() -> PhysRect {
    PhysRect {
        left: TARGET_WA_L.load(Ordering::Relaxed),
        top: TARGET_WA_T.load(Ordering::Relaxed),
        right: TARGET_WA_R.load(Ordering::Relaxed),
        bottom: TARGET_WA_B.load(Ordering::Relaxed),
    }
}

/// Reapplies native taskbar hiding, work area, flyout lifting, and persisted state when
/// Explorer recreates `Shell_TrayWnd` (triggered by `TaskbarCreated`).
/// Returns `true` when takeover is active so the UI host can re-sync window Z-order.
pub fn handle_explorer_recreated() -> bool {
    if !TAKEOVER_ACTIVE.load(Ordering::Acquire) {
        return false;
    }
    if super::tray_host::is_recent_self_taskbar_broadcast() {
        return false;
    }

    let target = saved_target_workarea();
    log::info!("Explorer recreated the taskbar (TaskbarCreated); reapplying takeover");
    reapply_after_explorer_restart(target, "explorer-restart");
    true
}

fn reapply_after_explorer_restart(target: PhysRect, reason: &'static str) {
    super::flyout::clear_cached_flyouts();
    unsafe {
        let _ = hide_native_taskbar_windows();
    }
    persist_current_takeover_state();

    if !crate::taskbar::fullscreen::is_fullscreen_hidden() {
        unsafe {
            apply_workarea_quiet(target);
            let _ = apply_secondary_workareas_quiet();
        }
        spawn_workarea_notify(reason);
        super::flyout::lift_start_menu_if_needed(target.bottom);
    }
}

/// Re-scans secondary monitor `Shell_SecondaryTrayWnd` windows and expands their work areas
/// without disturbing the primary bar. Intended for secondary-only display hot-plug events.
pub fn sync_secondary_trays() {
    if !TAKEOVER_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let trays_changed = {
        let mut tracked = TRAY_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { hide_secondary_tray_windows_locked(&mut tracked) }
    };
    if trays_changed {
        persist_current_takeover_state();
    }
    if !crate::taskbar::fullscreen::is_fullscreen_hidden() {
        let wa_expanded = unsafe { apply_secondary_workareas_quiet() };
        if trays_changed || wa_expanded {
            spawn_workarea_notify("secondary-display-change");
        }
    }
}

fn request_bar_zorder_sync() {
    let ui_raw = crate::taskbar::fullscreen::ui_hwnd_raw();
    if ui_raw == 0 {
        return;
    }
    let ui_hwnd = HWND(ui_raw as *mut _);
    unsafe {
        if IsWindow(Some(ui_hwnd)).as_bool() {
            let _ = PostMessageW(
                Some(ui_hwnd),
                crate::taskbar::fullscreen::WM_APP_FULLSCREEN_SYNC,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

fn ensure_takeover_active_quiet(target_workarea: PhysRect) {
    if !TAKEOVER_ACTIVE.load(Ordering::Acquire)
        || crate::taskbar::fullscreen::is_fullscreen_hidden()
    {
        return;
    }

    let (primary_changed, secondary_changed) = unsafe { hide_native_taskbar_windows() };
    if primary_changed {
        log::info!(
            "Detected recreated Shell_TrayWnd via guard check; reapplying takeover and Z-order"
        );
        super::flyout::clear_cached_flyouts();
        persist_current_takeover_state();
        unsafe {
            apply_workarea_quiet(target_workarea);
            let _ = apply_secondary_workareas_quiet();
        }
        spawn_workarea_notify("explorer-restart-fallback");
        super::flyout::lift_start_menu_if_needed(target_workarea.bottom);
        request_bar_zorder_sync();
        return;
    }
    if secondary_changed {
        persist_current_takeover_state();
        unsafe {
            let _ = apply_secondary_workareas_quiet();
        }
        spawn_workarea_notify("secondary-guard");
    }

    unsafe {
        let secondary_wa_drifted = apply_secondary_workareas_quiet();
        let mut cur = RECT::default();
        let primary_wa_drifted = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut cur as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
            && (cur.bottom != target_workarea.bottom
                || cur.top != target_workarea.top
                || cur.left != target_workarea.left
                || cur.right != target_workarea.right);

        if primary_wa_drifted {
            log::warn!(
                "Work area drifted to ({},{},{},{}); re-applying ({},{},{},{})",
                cur.left,
                cur.top,
                cur.right,
                cur.bottom,
                target_workarea.left,
                target_workarea.top,
                target_workarea.right,
                target_workarea.bottom
            );
            apply_workarea_quiet(target_workarea);
        }

        if primary_wa_drifted || secondary_wa_drifted {
            // Re-sync Explorer's cached work area, but rate-limit so that if something in
            // Explorer keeps resetting it we never fall back into a notify/reset ping-pong.
            let now = GetTickCount64();
            let last = LAST_RENOTIFY_TICK.load(Ordering::Relaxed);
            if now.saturating_sub(last) >= 10_000 {
                LAST_RENOTIFY_TICK.store(now, Ordering::Relaxed);
                spawn_workarea_notify("drift");
            }
        }
    }
}

pub fn restore_native_taskbar() {
    crate::taskbar::fullscreen::set_fullscreen_hidden(false);
    if TAKEOVER_ACTIVE
        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    super::tray_overflow::close_now();
    super::tray_host::shutdown_tray_host();
    super::flyout::restore_start_menu_position();

    let mut tracked_secondary_guard = TRAY_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tracked_secondary = std::mem::take(&mut *tracked_secondary_guard);
    sync_crash_secondary_slots(&[]);
    let tracked_tray = LAST_TRAY_HWND.swap(0, Ordering::AcqRel);
    let added_bits = ADDED_TRAY_EXSTYLE.swap(0, Ordering::AcqRel);

    unsafe {
        let current_tray = super::tray_host::find_native_shell_tray_hwnd();
        if let Some(tray) = current_tray {
            if tracked_tray == 0 || tray.0 as isize == tracked_tray {
                restore_tray_style(tray, added_bits, false);
            } else {
                log::info!(
                    "Shell_TrayWnd changed before restore ({:#x} -> {:#x}); leaving new Explorer tray untouched",
                    tracked_tray,
                    tray.0 as isize
                );
            }
        }
        restore_system_tray_window(false);
        let restored_secondary = restore_secondary_trays(&tracked_secondary);

        if let Some(orig) = saved_orig_workarea() {
            let safe_wa = match primary_monitor_rect() {
                Some(mon) => {
                    resolve_safe_workarea(orig, mon, current_tray.and_then(tray_window_rect))
                }
                None => orig,
            };
            restore_workarea_and_broadcast(safe_wa);
        } else if restored_secondary {
            broadcast_workarea_change();
        }
    }
    drop(tracked_secondary_guard);

    clear_state();
}

/// Immediately re-asserts `Shell_TrayWnd` and `Shell_SecondaryTrayWnd` transparency when
/// returning from fullscreen so Explorer cannot flash native taskbars underneath our bar.
pub fn ensure_tray_hidden_on_resume() {
    if !TAKEOVER_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let (primary_changed, secondary_changed) = unsafe { hide_native_taskbar_windows() };
    if primary_changed || secondary_changed {
        persist_current_takeover_state();
    }
}

unsafe fn apply_option_a_transparency(hwnd: HWND, label: &str) {
    unsafe {
        let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let mask = TAKEOVER_TRAY_EXSTYLE_MASK as isize;
        let mut alpha: u8 = 255;
        let got_alpha =
            GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), None).is_ok();
        if (cur_ex & mask) != mask || !got_alpha || alpha != 0 {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, cur_ex | mask);
            let lwa = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
            log::info!(
                "Applied transparent Option A to {label} (hwnd={:#x}, ex=0x{:X} -> 0x{:X}, lwa={:?})",
                hwnd.0 as isize,
                cur_ex,
                cur_ex | mask,
                lwa
            );
        }
    }
}

/// Hides all currently visible `Shell_SecondaryTrayWnd` windows using Option A transparency
/// and reconciles `tracked` against live secondary trays. Returns `true` when the tracked
/// secondary tray set or any secondary monitor rect changed.
unsafe fn hide_secondary_tray_windows_locked(tracked: &mut Vec<SecondaryTrayState>) -> bool {
    let live_trays = unsafe { enumerate_secondary_tray_hwnds() };
    let prev = std::mem::take(tracked);
    let mut next: Vec<SecondaryTrayState> = Vec::with_capacity(live_trays.len());
    let mut changed = false;

    for tray in live_trays {
        let raw = tray.0 as isize;
        let existing = prev.iter().find(|e| e.hwnd_raw == raw);

        if let Some(prev_entry) = existing {
            if !unsafe { IsWindowVisible(tray) }.as_bool() {
                // User turned off secondary taskbars in Windows Settings; clear our style bits
                // without re-showing the hidden window, then stop tracking it.
                unsafe {
                    clear_tray_transparency_style(tray, prev_entry.added_exstyle, false);
                }
                changed = true;
                continue;
            }
            let mut updated = prev_entry.clone();
            if let Some((cur_mon, _)) = unsafe { secondary_monitor_rects_for_hwnd(tray) } {
                let prev_mon: PhysRect = updated.monitor_rect.into();
                if cur_mon != prev_mon {
                    let adjusted_orig = resolve_secondary_restore_workarea(
                        prev_mon,
                        updated.orig_workarea.into(),
                        cur_mon,
                        tray_window_rect(tray),
                    );
                    updated.monitor_rect = cur_mon.into();
                    updated.orig_workarea = adjusted_orig.into();
                    changed = true;
                }
            }
            unsafe {
                apply_option_a_transparency(tray, "Shell_SecondaryTrayWnd");
            }
            next.push(updated);
        } else {
            if !unsafe { IsWindowVisible(tray) }.as_bool() {
                continue;
            }
            let Some((mon_rect, cur_workarea)) =
                (unsafe { secondary_monitor_rects_for_hwnd(tray) })
            else {
                continue;
            };
            let orig_exstyle = unsafe { GetWindowLongPtrW(tray, GWL_EXSTYLE) };
            let added_exstyle = compute_added_ex_style(orig_exstyle);
            // If Explorer restarted while we already had this secondary monitor expanded to
            // full bounds, preserve the original pre-expansion work area for the same rect.
            let orig_workarea = if cur_workarea == mon_rect {
                prev.iter()
                    .find(|p| {
                        PhysRect::from(p.monitor_rect) == mon_rect
                            && PhysRect::from(p.orig_workarea) != mon_rect
                    })
                    .map(|p| PhysRect::from(p.orig_workarea))
                    .unwrap_or(cur_workarea)
            } else {
                cur_workarea
            };
            unsafe {
                apply_option_a_transparency(tray, "Shell_SecondaryTrayWnd");
            }
            next.push(SecondaryTrayState {
                hwnd_raw: raw,
                orig_exstyle,
                added_exstyle,
                monitor_rect: mon_rect.into(),
                orig_workarea: orig_workarea.into(),
            });
            changed = true;
        }
    }

    // Any previously tracked secondary tray that disappeared (monitor unplugged / destroyed).
    if prev.len() != next.len()
        || prev
            .iter()
            .any(|p| !next.iter().any(|n| n.hwnd_raw == p.hwnd_raw))
    {
        changed = true;
    }

    sync_crash_secondary_slots(&next);
    *tracked = next;
    changed
}

/// Expands each tracked secondary monitor's work area to its full `monitor_rect` so
/// maximized apps on secondary displays have no empty 48px taskbar gap.
unsafe fn apply_secondary_workareas_quiet() -> bool {
    let entries = TRAY_STATE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let mut updated_any = false;
    for entry in entries {
        let hwnd = HWND(entry.hwnd_raw as *mut _);
        let Some((mon_rect, cur_wa)) = (unsafe { secondary_monitor_rects_for_hwnd(hwnd) }) else {
            continue;
        };
        if let Some(expanded) = compute_secondary_expanded_workarea(mon_rect, cur_wa) {
            unsafe {
                apply_workarea_quiet(expanded);
            }
            updated_any = true;
        }
    }
    updated_any
}

/// Option A tray-probe experiment: keep `Shell_TrayWnd` (and any visible
/// `Shell_SecondaryTrayWnd`) logically visible (`SW_SHOWNA`) with `WS_EX_LAYERED` (alpha=0)
/// + `WS_EX_TRANSPARENT` so clicks pass through while UIA keeps the Windows 11 XAML system
/// tray tree alive.
///
/// Returns `(primary_changed, secondary_changed)` when `Shell_TrayWnd` or tracked
/// `Shell_SecondaryTrayWnd` handles changed.
unsafe fn hide_native_taskbar_windows() -> (bool, bool) {
    let mut tracked_secondary = TRAY_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut primary_changed = false;

    unsafe {
        if let Some(tray) = super::tray_host::find_native_shell_tray_hwnd() {
            let raw = tray.0 as isize;
            let cur_ex = GetWindowLongPtrW(tray, GWL_EXSTYLE);
            let prev = LAST_TRAY_HWND.load(Ordering::Acquire);
            if prev != raw {
                let added = compute_added_ex_style(cur_ex);
                ADDED_TRAY_EXSTYLE.store(added, Ordering::Release);
                LAST_TRAY_HWND.store(raw, Ordering::Release);
                primary_changed = true;
            }

            apply_option_a_transparency(tray, "Shell_TrayWnd");
            if !IsWindowVisible(tray).as_bool() {
                let _ = ShowWindow(tray, SW_SHOWNA);
            }
        }
        if let Ok(sys_tray) = FindWindowW(w!("System_TrayWnd"), None) {
            if !sys_tray.is_invalid() && IsWindowVisible(sys_tray).as_bool() {
                let _ = ShowWindow(sys_tray, SW_HIDE);
            }
        }
    }

    let secondary_changed = unsafe { hide_secondary_tray_windows_locked(&mut tracked_secondary) };
    (primary_changed, secondary_changed)
}

struct NotifyStats {
    total: u32,
    explorer: u32,
    explorer_pid: u32,
}

fn notify_workarea_changed_except_tray(reason: &str) {
    unsafe {
        let mut explorer_pid: u32 = 0;
        if let Some(tray) = super::tray_host::find_native_shell_tray_hwnd() {
            GetWindowThreadProcessId(tray, Some(&mut explorer_pid));
        }
        let mut stats = NotifyStats {
            total: 0,
            explorer: 0,
            explorer_pid,
        };
        let _ = EnumWindows(
            Some(enum_notify_proc),
            LPARAM(&mut stats as *mut NotifyStats as isize),
        );
        log::info!(
            "Work-area change notified ({reason}): {} windows, {} in explorer.exe (tray excluded)",
            stats.total,
            stats.explorer
        );
    }
}

unsafe extern "system" fn enum_notify_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let stats = unsafe { &mut *(lparam.0 as *mut NotifyStats) };
    unsafe {
        let mut class_buf = [0u16; 64];
        let len = GetClassNameW(hwnd, &mut class_buf);
        if len > 0 {
            let class_name = String::from_utf16_lossy(&class_buf[..len as usize]);
            // Only the native tray windows recompute & reset the work area on this message.
            if matches!(
                class_name.as_str(),
                "Shell_TrayWnd" | "System_TrayWnd" | "Shell_SecondaryTrayWnd"
            ) {
                return BOOL(1);
            }
        }

        let mut hwnd_pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut hwnd_pid));
        if stats.explorer_pid != 0 && hwnd_pid == stats.explorer_pid {
            stats.explorer += 1;
        }
        stats.total += 1;

        let _ = SendNotifyMessageW(
            hwnd,
            WM_SETTINGCHANGE,
            WPARAM(SPI_SETWORKAREA.0 as usize),
            LPARAM(0),
        );
    }
    BOOL(1)
}

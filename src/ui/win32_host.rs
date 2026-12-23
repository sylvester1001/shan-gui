//! Win32 subclassing and HWND framing for the GPUI bar window (`ui_hwnd`).

use std::cell::Cell;
use std::sync::{Mutex, OnceLock};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{ClientToScreen, CreateRectRgn, DeleteObject, SetWindowRgn},
        System::Threading::GetCurrentThreadId,
        UI::{
            Shell::{DefSubclassProc, SetWindowSubclass},
            WindowsAndMessaging::{
                CBT_CREATEWNDW, CallNextHookEx, GWL_EXSTYLE, GetClientRect, GetForegroundWindow,
                GetWindowLongPtrW, GetWindowRect, HCBT_CREATEWND, HHOOK, HWND_BOTTOM,
                HWND_NOTOPMOST, HWND_TOPMOST, IsWindow, MA_NOACTIVATE, PostMessageW,
                RegisterWindowMessageW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SetWindowLongPtrW,
                SetWindowPos, SetWindowsHookExW, UnhookWindowsHookEx, WH_CBT, WINDOW_EX_STYLE,
                WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ENDSESSION, WM_LBUTTONDOWN, WM_MOUSEACTIVATE,
                WM_MOUSEMOVE, WM_NCRBUTTONUP, WM_RBUTTONUP, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
                WS_EX_TOPMOST,
            },
        },
    },
    core::{PCWSTR, w},
};

use crate::{
    bar_windows::register_bar_hwnd,
    layout::PhysRect,
    taskbar::shell::flyout::capture_shell_flyout_before_dismiss,
    win32::{
        dwm::disable_dwm_frame,
        window::{has_topmost_style, set_window_zorder},
    },
};

const WM_ACTIVATE: u32 = 0x0006;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// Async UI-thread message to apply a coalesced `SetWindowRgn` update outside GPUI's `paint()`
/// callback (since `SetWindowRgn` synchronously dispatches `WM_WINDOWPOSCHANGING/CHANGED`).
const WM_APP_REGION_SYNC: u32 = 0x8000 + 0x41;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UiRegionMode {
    /// Resting bar/Dock: tightly clipped to the `60dp` glass band (and resting pill width in
    /// Dock mode), keeping the `42dp` top headroom and transparent Dock wings click-through.
    Resting { bar_span_phys: Option<(i32, i32)> },
    /// Active hover wave, Dock width transition, or drag animation: expanded once to the full
    /// `ui_hwnd` client rect so 120Hz animations make zero `SetWindowRgn` calls per frame.
    Expanded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UiRegionFrame {
    hwnd_raw: isize,
    ox: i32,
    oy: i32,
    ui_left: i32,
    ui_top: i32,
    ui_w: i32,
    ui_h: i32,
    overflow_top_phys: i32,
}

static UI_REGION_FRAME: OnceLock<UiRegionFrame> = OnceLock::new();
static DESIRED_UI_REGION: Mutex<Option<UiRegionMode>> = Mutex::new(None);
static APPLIED_UI_REGION: Mutex<Option<UiRegionMode>> = Mutex::new(None);

/// Computes the window-local GDI region rect for `ui_hwnd`.
///
/// Using `SetWindowRgn` instead of `WM_NCHITTEST -> HTTRANSPARENT` is essential on Windows
/// because `HTTRANSPARENT` only passes clicks through to same-thread windows, whereas kernel
/// window regions pass hover, scroll, and clicks cleanly to maximized apps of other processes
/// underneath the `42dp` magnification headroom and outside a centered Dock pill.
///
/// To avoid hammering `win32k`/DWM with synchronous `SetWindowRgn` calls at 120 Hz during hover
/// wave or width animations (which causes animation stutter and DWM/cursor stalls), `ui_hwnd`
/// switches only on discrete `Resting <-> Expanded` state transitions.
fn compute_ui_region_rect(frame: UiRegionFrame, mode: UiRegionMode) -> PhysRect {
    match mode {
        UiRegionMode::Expanded => PhysRect {
            left: frame.ox,
            top: frame.oy,
            right: frame.ox + frame.ui_w,
            bottom: frame.oy + frame.ui_h,
        },
        UiRegionMode::Resting { bar_span_phys } => {
            let (bar_l, bar_r) = match bar_span_phys {
                Some((l, r)) if r > l => {
                    let cl = (l - frame.ui_left).clamp(0, frame.ui_w);
                    let cr = (r - frame.ui_left).clamp(cl, frame.ui_w);
                    if cr > cl { (cl, cr) } else { (0, frame.ui_w) }
                }
                _ => (0, frame.ui_w),
            };
            PhysRect {
                left: frame.ox + bar_l,
                top: frame.oy + frame.overflow_top_phys,
                right: frame.ox + bar_r,
                bottom: frame.oy + frame.ui_h,
            }
        }
    }
}

/// Schedules a coalesced `ui_hwnd` region update whenever the discrete `UiRegionMode` changes.
/// Safe to call from inside GPUI's `paint()` callback because the actual `SetWindowRgn` runs
/// asynchronously on `WM_APP_REGION_SYNC` at top-level message dispatch.
pub(super) fn sync_ui_window_region(mode: UiRegionMode) {
    let Some(&frame) = UI_REGION_FRAME.get() else {
        return;
    };
    let should_post = if let Ok(mut desired) = DESIRED_UI_REGION.lock() {
        if *desired == Some(mode) {
            false
        } else {
            *desired = Some(mode);
            true
        }
    } else {
        false
    };
    if !should_post {
        return;
    }

    let hwnd = HWND(frame.hwnd_raw as *mut core::ffi::c_void);
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = PostMessageW(Some(hwnd), WM_APP_REGION_SYNC, WPARAM(0), LPARAM(0));
        }
    }
}

fn apply_ui_window_region_now(frame: UiRegionFrame, mode: UiRegionMode) {
    if let Ok(mut applied) = APPLIED_UI_REGION.lock() {
        if *applied == Some(mode) {
            return;
        }
        *applied = Some(mode);
    }

    let hwnd = HWND(frame.hwnd_raw as *mut core::ffi::c_void);
    let rect = compute_ui_region_rect(frame, mode);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return;
        }
        let rgn = CreateRectRgn(rect.left, rect.top, rect.right, rect.bottom);
        if rgn.is_invalid() {
            return;
        }
        // `bRedraw = false` updates kernel hit-testing and DWM composition clip without
        // forcing a redundant synchronous WM_PAINT. On success the OS owns `rgn`.
        if SetWindowRgn(hwnd, Some(rgn), false) == 0 {
            let _ = DeleteObject(rgn.into());
        }
    }
}

fn taskbar_created_msg() -> u32 {
    static MSG: OnceLock<u32> = OnceLock::new();
    *MSG.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) })
}

fn sync_bar_and_glass_zorder(hwnd: HWND) {
    let phase = crate::taskbar::fullscreen::yield_phase();
    apply_ui_fullscreen_zorder(hwnd, phase);
    let glass_raw = crate::taskbar::fullscreen::glass_hwnd_raw();
    if glass_raw != 0 {
        let glass_hwnd = HWND(glass_raw as *mut core::ffi::c_void);
        unsafe {
            if IsWindow(Some(glass_hwnd)).as_bool() {
                let _ = PostMessageW(
                    Some(glass_hwnd),
                    crate::taskbar::fullscreen::WM_APP_FULLSCREEN_SYNC,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

unsafe extern "system" fn ui_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid: usize,
    _ref_data: usize,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => {
            // Only left-clicks on Start/Search/Quick Settings need pre-dismiss flyout capture;
            // skipping right-clicks prevents unnecessary desktop window scans on context menus.
            let trigger_msg = ((lparam.0 >> 16) as u16) as u32;
            if trigger_msg == WM_LBUTTONDOWN {
                capture_shell_flyout_before_dismiss();
            }
            return LRESULT(MA_NOACTIVATE as isize);
        }
        WM_RBUTTONUP | WM_NCRBUTTONUP => {
            crate::diag::trace("win32", || {
                let x = (lparam.0 as u32 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 as u32 >> 16) & 0xFFFF) as i16 as i32;
                let kind = if msg == WM_RBUTTONUP {
                    "WM_RBUTTONUP"
                } else {
                    "WM_NCRBUTTONUP"
                };
                format!(
                    "{kind} pt=({x},{y}) fg={:#x} fs_hidden={}",
                    unsafe { GetForegroundWindow().0 as isize },
                    crate::taskbar::fullscreen::is_fullscreen_hidden()
                )
            });
        }
        WM_ACTIVATE => {
            // Capture the previously active external window before our bar took focus.
            if (wparam.0 & 0xFFFF) != 0 && lparam.0 != 0 {
                crate::taskbar::tasks::record_external_foreground(lparam.0);
            }
        }
        WM_MOUSELEAVE => {
            // GPUI Windows backend does not move mouse_position offscreen on WM_MOUSELEAVE;
            // send an offscreen WM_MOUSEMOVE so button hover states reset cleanly.
            let offscreen =
                LPARAM(((-4000i16 as u16 as usize) | ((-4000i16 as u16 as usize) << 16)) as isize);
            unsafe {
                let _ = DefSubclassProc(hwnd, WM_MOUSEMOVE, WPARAM(0), offscreen);
            }
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                crate::taskbar::shell::shell_bar::restore_native_taskbar();
            }
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            crate::layout::notify_display_topology_changed();
        }
        m if m == WM_APP_REGION_SYNC => {
            if let (Some(&frame), Some(mode)) = (
                UI_REGION_FRAME.get(),
                DESIRED_UI_REGION.lock().ok().and_then(|g| *g),
            ) {
                apply_ui_window_region_now(frame, mode);
            }
            return LRESULT(0);
        }
        m if m == crate::taskbar::fullscreen::WM_APP_FULLSCREEN_SYNC => {
            // Read live authoritative phase instead of queued message params so rapid
            // fullscreen / Alt+Tab transitions can never apply a stale Z-order.
            sync_bar_and_glass_zorder(hwnd);
            return LRESULT(0);
        }
        m if m != 0 && m == taskbar_created_msg() => {
            if crate::taskbar::shell::shell_bar::handle_explorer_recreated() {
                sync_bar_and_glass_zorder(hwnd);
            }
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Configures the GPUI UI window as a topmost, non-activating, Alt-Tab-hidden overlay,
/// excludes it from desktop capture, and aligns its client area to `ui_phys` (which extends
/// above `bar_phys` by the transparent magnification overflow headroom).
/// Must be called outside any active `RefCell<App>` borrow (e.g. from `foreground_executor`).
pub(super) fn configure_ui_hwnd(hwnd_raw: isize, ui_phys: PhysRect, bar_phys: PhysRect) {
    if hwnd_raw == 0 {
        return;
    }
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);

    unsafe {
        let ex_style = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        let new_ex = ex_style | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex.0 as isize);

        disable_dwm_frame(hwnd);

        // Capture exclusion is chosen later. WGC keeps WDA_NONE so screenshots show
        // the bar. Desktop Duplication sets WDA_EXCLUDEFROMCAPTURE before DuplicateOutput.
        register_bar_hwnd(hwnd_raw);

        // Align exact Client Area to ui_phys (compensating for any GPUI WM_NCCALCSIZE insets)
        let mut win_rect = RECT::default();
        let mut client_rect = RECT::default();
        let _ = GetWindowRect(hwnd, &mut win_rect);
        let _ = GetClientRect(hwnd, &mut client_rect);
        let mut client_tl = POINT { x: 0, y: 0 };
        let _ = ClientToScreen(hwnd, &mut client_tl);

        let ox = client_tl.x - win_rect.left;
        let oy = client_tl.y - win_rect.top;
        let border_w = (win_rect.right - win_rect.left) - (client_rect.right - client_rect.left);
        let border_h = (win_rect.bottom - win_rect.top) - (client_rect.bottom - client_rect.top);

        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            ui_phys.left - ox,
            ui_phys.top - oy,
            ui_phys.width() + border_w,
            ui_phys.height() + border_h,
            SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );

        // Clip `ui_hwnd` initially to ONLY the `60dp` glass bar band (excluding both GPUI's
        // outer WM_NCCALCSIZE frame AND the `42dp` transparent top overflow headroom) so
        // maximized apps above the bar are 100% interactive across processes. When hover wave
        // magnification actually protrudes above `bar_phys.top`, `sync_ui_window_region` unions
        // in only the tight protruding icon-head rect on that exact frame.
        let frame = UiRegionFrame {
            hwnd_raw,
            ox,
            oy,
            ui_left: ui_phys.left,
            ui_top: ui_phys.top,
            ui_w: ui_phys.width(),
            ui_h: ui_phys.height(),
            overflow_top_phys: (bar_phys.top - ui_phys.top).clamp(0, ui_phys.height()),
        };
        let _ = UI_REGION_FRAME.set(frame);
        let initial_mode = UiRegionMode::Resting {
            bar_span_phys: None,
        };
        if let Ok(mut desired) = DESIRED_UI_REGION.lock() {
            *desired = Some(initial_mode);
        }
        apply_ui_window_region_now(frame, initial_mode);

        let _ = SetWindowSubclass(hwnd, Some(ui_subclass_proc), 3001, 0);
    }
}

/// Places `ui_hwnd` behind the active fullscreen window or back on `HWND_TOPMOST`.
fn apply_ui_fullscreen_zorder(hwnd: HWND, phase: crate::taskbar::fullscreen::YieldPhase) {
    unsafe {
        match phase {
            crate::taskbar::fullscreen::YieldPhase::Yielded { fg_hwnd, .. } => {
                set_window_zorder(hwnd, HWND_NOTOPMOST);
                if fg_hwnd != 0 {
                    let fg = HWND(fg_hwnd as *mut core::ffi::c_void);
                    if IsWindow(Some(fg)).as_bool() && !has_topmost_style(fg) {
                        set_window_zorder(hwnd, fg);
                    }
                } else {
                    set_window_zorder(hwnd, HWND_BOTTOM);
                }
            }
            crate::taskbar::fullscreen::YieldPhase::Visible
            | crate::taskbar::fullscreen::YieldPhase::PendingUncloak => {
                set_window_zorder(hwnd, HWND_TOPMOST);
                crate::taskbar::shell::shell_bar::ensure_tray_hidden_on_resume();
            }
        }
    }
}

const GPUI_WINDOW_CLASS_UTF16: &[u16] = &[
    b'Z' as u16,
    b'e' as u16,
    b'd' as u16,
    b':' as u16,
    b':' as u16,
    b'W' as u16,
    b'i' as u16,
    b'n' as u16,
    b'd' as u16,
    b'o' as u16,
    b'w' as u16,
];

thread_local! {
    static PENDING_GPUI_INITIAL_BOUNDS: Cell<Option<PhysRect>> = const { Cell::new(None) };
}

fn pcwstr_matches_gpui_class(class: PCWSTR) -> bool {
    let ptr = class.0;
    // Win32 `lpszClass` may be an integer ATOM (`<= 0xFFFF`) rather than a string pointer.
    if ptr.is_null() || (ptr as usize) <= 0xFFFF {
        return false;
    }
    let expected = GPUI_WINDOW_CLASS_UTF16;
    unsafe {
        for (idx, &ch) in expected.iter().enumerate() {
            if *ptr.add(idx) != ch {
                return false;
            }
        }
        *ptr.add(expected.len()) == 0
    }
}

unsafe extern "system" fn cbt_gpui_create_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code == HCBT_CREATEWND as i32 && lparam.0 != 0 {
        let cbt = unsafe { &*(lparam.0 as *const CBT_CREATEWNDW) };
        if !cbt.lpcs.is_null() {
            let cs = unsafe { &mut *cbt.lpcs };
            if pcwstr_matches_gpui_class(cs.lpszClass) {
                if let Some(rect) = PENDING_GPUI_INITIAL_BOUNDS.with(|cell| cell.take()) {
                    cs.x = rect.left;
                    cs.y = rect.top;
                    cs.cx = rect.width().max(1);
                    cs.cy = rect.height().max(1);
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Thread-local RAII guard around `gpui::App::open_window()` that replaces `CW_USEDEFAULT`
/// with the taskbar's real physical bounds before `WM_CREATE`/`WM_SIZE` run.
///
/// `gpui-0.2.2` creates its `"Zed::Window"` with `CW_USEDEFAULT` (~75% of the 4K screen) and
/// only shrinks it afterwards via `SetWindowPlacement`. On AMD WDDM drivers, the throwaway
/// 4x MSAA `DirectXRenderer` target (~69 MB) and staging slab (~32 MB) allocated during that
/// 1ms `CW_USEDEFAULT` `WM_SIZE` stay pinned in `PAGE_WRITECOMBINE` VRAM for the entire
/// process lifetime even after `Release()`/`Trim()`. Overriding `CREATESTRUCTW` via a
/// thread-local `WH_CBT` hook avoids the phantom allocation cleanly with zero GPUI fork.
pub struct ScopedGpuiInitialBoundsGuard {
    hook: Option<HHOOK>,
}

impl ScopedGpuiInitialBoundsGuard {
    pub fn install(rect: PhysRect) -> Self {
        PENDING_GPUI_INITIAL_BOUNDS.with(|cell| cell.set(Some(rect)));
        let hook = unsafe {
            SetWindowsHookExW(
                WH_CBT,
                Some(cbt_gpui_create_proc),
                None,
                GetCurrentThreadId(),
            )
            .ok()
        };
        if hook.is_none() {
            PENDING_GPUI_INITIAL_BOUNDS.with(|cell| cell.set(None));
        }
        Self { hook }
    }
}

impl Drop for ScopedGpuiInitialBoundsGuard {
    fn drop(&mut self) {
        PENDING_GPUI_INITIAL_BOUNDS.with(|cell| cell.set(None));
        if let Some(hook) = self.hook.take() {
            unsafe {
                let _ = UnhookWindowsHookEx(hook);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpui_window_class_matcher_identifies_only_zed_window() {
        let exact_nul: Vec<u16> = "Zed::Window\0".encode_utf16().collect();
        let extra_nul: Vec<u16> = "Zed::Window2\0".encode_utf16().collect();
        let ime_nul: Vec<u16> = "MSCTFIME UI\0".encode_utf16().collect();

        assert!(pcwstr_matches_gpui_class(PCWSTR(exact_nul.as_ptr())));
        assert!(!pcwstr_matches_gpui_class(PCWSTR(extra_nul.as_ptr())));
        assert!(!pcwstr_matches_gpui_class(PCWSTR(ime_nul.as_ptr())));
        assert!(!pcwstr_matches_gpui_class(PCWSTR(std::ptr::null())));
        assert!(!pcwstr_matches_gpui_class(PCWSTR(0xC012 as *const u16)));
    }

    #[test]
    fn resting_region_excludes_top_overflow_headroom_and_dock_wings() {
        let frame = UiRegionFrame {
            hwnd_raw: 1,
            ox: 8,
            oy: 0,
            ui_left: 24,
            ui_top: 1996,
            ui_w: 3792,
            ui_h: 204,
            overflow_top_phys: 84,
        };

        // Full-width resting: excludes the 84px top overflow band completely.
        let full = compute_ui_region_rect(
            frame,
            UiRegionMode::Resting {
                bar_span_phys: None,
            },
        );
        assert_eq!(
            full,
            PhysRect {
                left: 8,
                top: 84,
                right: 3800,
                bottom: 204,
            }
        );

        // Compact Dock resting: excludes both the 84px top band AND left/right transparent wings.
        let dock = compute_ui_region_rect(
            frame,
            UiRegionMode::Resting {
                bar_span_phys: Some((1200, 2640)),
            },
        );
        assert_eq!(
            dock,
            PhysRect {
                left: 8 + (1200 - 24),
                top: 84,
                right: 8 + (2640 - 24),
                bottom: 204,
            }
        );

        // Active animation / magnification wave: single stable expanded rect covering full client.
        let expanded = compute_ui_region_rect(frame, UiRegionMode::Expanded);
        assert_eq!(
            expanded,
            PhysRect {
                left: 8,
                top: 0,
                right: 3800,
                bottom: 204,
            }
        );
    }
}

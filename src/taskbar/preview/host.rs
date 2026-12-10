//! Persistent Win32 message thread hosting the hover live-thumbnail preview.
//!
//! Architecture & Z-order (bottom to top):
//! 1. `LiquidGlassMenuPlate` (`GlassPlate`, D3D11 DirectComposition): renders the
//!    Liquid Glass outer capsule (exact same `MenuLook` as `glass_menu`) + overlay
//!    UI (card hover squircles, 16px icons, DirectWrite titles + Clear Gaussian
//!    shadows, hover-only Option A red `×` buttons, and minimized icon fallbacks).
//! 2. `LiquidGlassPreviewHit` (`WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOPMOST`):
//!    invisible 1/255 alpha hit-test carrier that receives hover and clicks without
//!    ever stealing foreground focus. `GlassPlate` anchors directly beneath it.
//! 3. `LiquidGlassPreviewThumb` pool (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE`):
//!    one lightweight click-through window per live `DwmRegisterThumbnail`, sized to
//!    the exact aspect-fitted thumbnail rect with Win11 `DWMWCP_ROUND` (8px corners)
//!    and `WDA_EXCLUDEFROMCAPTURE` so thumbnails never feed back into WGC blur.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::{
            Dwm::{
                DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION,
                DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE, DWMWA_BORDER_COLOR,
                DWMWA_COLOR_NONE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
                DwmQueryThumbnailSourceSize, DwmRegisterThumbnail, DwmSetWindowAttribute,
                DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
            },
            Gdi::{
                AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
                BeginPaint, CreateCompatibleDC, CreateDIBSection, CreateSolidBrush, DIB_RGB_COLORS,
                DeleteDC, DeleteObject, EndPaint, FillRect, GetDC, GetMonitorInfoW,
                MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, PAINTSTRUCT, ReleaseDC,
                SelectObject,
            },
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE,
                VK_LBUTTON, VK_RBUTTON,
            },
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DispatchMessageW, GW_HWNDPREV, GetCursorPos,
                GetMessageW, GetWindow, HTCLIENT, HTTRANSPARENT, HWND_MESSAGE, HWND_TOPMOST,
                IDC_ARROW, IsWindow, KillTimer, LWA_ALPHA, LoadCursorW, MSG, PostMessageW,
                RegisterClassW, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
                SWP_SHOWWINDOW, SetCursor, SetLayeredWindowAttributes, SetTimer,
                SetWindowDisplayAffinity, SetWindowPos, ShowWindow, TranslateMessage, ULW_ALPHA,
                UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_LBUTTONUP, WM_MBUTTONUP,
                WM_MOUSEMOVE, WM_NCHITTEST, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER,
                WNDCLASSW, WINDOW_EX_STYLE, WINDOW_STYLE, WS_EX_LAYERED, WS_EX_NOACTIVATE,
                WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
            },
        },
    },
    core::w,
};

use crate::config::{BarConfig, PinnedAppConfig};
use crate::glass::bridge::{self, HoverGlowTarget, PlateRequest};
use crate::layout::PhysRect;
use crate::taskbar::popup::{
    IconBitmap,
    place::{MenuAnchor, inflate},
};
use crate::taskbar::menu::{AppContextMenu, ContextMenuKind, request_app_context_menu};
use crate::taskbar::tasks::{WindowAction, activate_window_foreground, perform_action};
use crate::theme::MenuLook;

use super::layout::{
    LocalRect, PreviewHit, PreviewLayout, PreviewMode, compute_layout, cursor_in_bridge_zone,
    fit_thumbnail_rect, hit_test,
};
use super::render::{RenderItem, rasterize_preview};

const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_APP_COMMAND: u32 = WM_APP + 0x31;

const TIMER_OPEN: usize = 1;
const TIMER_HIDE: usize = 2;
const TIMER_TICK: usize = 3;

/// Matches Windows 11 native taskbar thumbnail hover delay (`SPI_GETMOUSEHOVERTIME` = 400ms).
const OPEN_DELAY_MS: u32 = 400;
const HIDE_GRACE_MS: u32 = 180;
const TICK_INTERVAL_MS: u32 = 16;
const CLOSE_MAX_MS: u64 = 260;

/// One window entry displayed inside a hover preview card or compact list row.
#[derive(Clone)]
pub struct PreviewWindow {
    pub hwnd_raw: isize,
    pub title: String,
    pub is_active: bool,
    pub icon: Option<IconBitmap>,
}

/// Decoupled description of a taskbar slot or dock group to preview.
#[derive(Clone)]
pub struct PreviewTarget {
    pub key: String,
    pub anchor: MenuAnchor,
    pub look: MenuLook,
    pub windows: Vec<PreviewWindow>,
    pub pinned: Option<PinnedAppConfig>,
    pub launch: Option<PinnedAppConfig>,
    pub config_path: PathBuf,
    pub config: BarConfig,
}

pub(super) enum PreviewCommand {
    HoverEnter(PreviewTarget),
    HoverLeave(String),
    ToggleClick(PreviewTarget),
    SyncLive {
        windows: Vec<(isize, String, bool, Option<IconBitmap>)>,
        look: MenuLook,
    },
    HideNow,
    HandoffToMenu,
}

static HOST_HWND: OnceLock<isize> = OnceLock::new();
static COMMAND_QUEUE: Mutex<Vec<PreviewCommand>> = Mutex::new(Vec::new());
static PREVIEW_OPEN: AtomicBool = AtomicBool::new(false);

pub(super) fn is_open() -> bool {
    PREVIEW_OPEN.load(Ordering::Acquire)
}

pub(super) fn post_command(cmd: PreviewCommand) {
    let Some(host) = ensure_host_hwnd() else {
        return;
    };
    if let Ok(mut q) = COMMAND_QUEUE.lock() {
        // Coalesce redundant commands to keep UI responsiveness crisp under rapid mouse sweeps.
        match &cmd {
            PreviewCommand::HideNow | PreviewCommand::HandoffToMenu => q.clear(),
            PreviewCommand::HoverEnter(_) => {
                q.retain(|existing| {
                    !matches!(
                        existing,
                        PreviewCommand::HoverEnter(_) | PreviewCommand::HoverLeave(_)
                    )
                });
            }
            PreviewCommand::SyncLive { .. } => {
                q.retain(|existing| !matches!(existing, PreviewCommand::SyncLive { .. }));
            }
            _ => {}
        }
        q.push(cmd);
    }
    unsafe {
        let _ = PostMessageW(Some(host), WM_APP_COMMAND, WPARAM(0), LPARAM(0));
    }
}

fn ensure_host_hwnd() -> Option<HWND> {
    let raw = *HOST_HWND.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<isize>(1);
        let spawned = std::thread::Builder::new()
            .name("glass-preview-host".to_string())
            .spawn(move || run_host_thread(tx));
        if spawned.is_err() {
            return 0;
        }
        rx.recv().unwrap_or(0)
    });
    if raw == 0 {
        None
    } else {
        Some(HWND(raw as *mut core::ffi::c_void))
    }
}

struct ThumbWindow {
    hwnd: HWND,
    hthum: isize,
    src_hwnd: isize,
    visible: bool,
    last_alpha: u8,
    screen_rect: PhysRect,
}

impl ThumbWindow {
    fn create(h_inst: windows::Win32::Foundation::HINSTANCE) -> Option<Self> {
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_TRANSPARENT
                    | WS_EX_LAYERED,
                w!("LiquidGlassPreviewThumb"),
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(h_inst),
                None,
            )
            .ok()?;

            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);

            let corner_pref = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &corner_pref as *const _ as *const _,
                std::mem::size_of_val(&corner_pref) as u32,
            );
            let border_none = DWMWA_COLOR_NONE;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                &border_none as *const _ as *const _,
                std::mem::size_of_val(&border_none) as u32,
            );

            Some(Self {
                hwnd,
                hthum: 0,
                src_hwnd: 0,
                visible: false,
                last_alpha: 0,
                screen_rect: PhysRect {
                    left: 0,
                    top: 0,
                    right: 1,
                    bottom: 1,
                },
            })
        }
    }

    fn detach(&mut self) {
        unsafe {
            // Hide the carrier window BEFORE unregistering its DWM thumbnail so the
            // dark GDI paint brush can never flash for a composition frame.
            if self.visible {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                self.visible = false;
            }
            if self.hthum != 0 {
                let _ = DwmUnregisterThumbnail(self.hthum);
                self.hthum = 0;
            }
            self.src_hwnd = 0;
            self.last_alpha = 0;
        }
    }

    /// Registers (or reuses) `src_hwnd` onto this pooled carrier and queries its live DWM size
    /// without showing or positioning the window yet.
    fn probe_source(&mut self, src_hwnd_raw: isize) -> Option<(i32, i32)> {
        let src = HWND(src_hwnd_raw as *mut core::ffi::c_void);
        if src_hwnd_raw == 0 || unsafe { !IsWindow(Some(src)).as_bool() } {
            self.detach();
            return None;
        }

        if self.src_hwnd != src_hwnd_raw || self.hthum == 0 {
            if self.hthum != 0 {
                unsafe {
                    let _ = DwmUnregisterThumbnail(self.hthum);
                }
                self.hthum = 0;
            }
            match unsafe { DwmRegisterThumbnail(self.hwnd, src) } {
                Ok(h) => {
                    self.hthum = h;
                    self.src_hwnd = src_hwnd_raw;
                }
                Err(_) => {
                    self.detach();
                    return None;
                }
            }
        }

        let size = match unsafe { DwmQueryThumbnailSourceSize(self.hthum) } {
            Ok(sz) if sz.cx > 0 && sz.cy > 0 => sz,
            _ => {
                self.detach();
                return None;
            }
        };
        Some((size.cx, size.cy))
    }

    /// Fits the already-probed DWM thumbnail inside `well_local` and shows the carrier window.
    fn place_in_well(
        &mut self,
        source_size: Option<(i32, i32)>,
        well_local: LocalRect,
        content_origin: (i32, i32),
        initial_alpha: u8,
    ) -> bool {
        let Some((src_w, src_h)) = source_size else {
            self.detach();
            return false;
        };
        if self.hthum == 0 {
            self.detach();
            return false;
        }
        let Some(fit_local) = fit_thumbnail_rect(well_local, src_w, src_h) else {
            self.detach();
            return false;
        };
        let screen_rect = fit_local.offset(content_origin.0, content_origin.1);
        let w = screen_rect.width().max(1);
        let h = screen_rect.height().max(1);

        unsafe {
            let props = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION
                    | DWM_TNP_OPACITY
                    | DWM_TNP_VISIBLE
                    | DWM_TNP_SOURCECLIENTAREAONLY,
                rcDestination: RECT {
                    left: 0,
                    top: 0,
                    right: w,
                    bottom: h,
                },
                rcSource: RECT::default(),
                opacity: 255,
                fVisible: true.into(),
                fSourceClientAreaOnly: false.into(),
            };
            if DwmUpdateThumbnailProperties(self.hthum, &props).is_err() {
                self.detach();
                return false;
            }
            self.screen_rect = screen_rect;
            let _ = SetLayeredWindowAttributes(self.hwnd, COLORREF(0), initial_alpha, LWA_ALPHA);
            self.last_alpha = initial_alpha;
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                screen_rect.left,
                screen_rect.top,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            self.visible = true;
        }
        true
    }

    fn set_alpha(&mut self, alpha: u8) {
        if !self.visible || self.last_alpha == alpha {
            return;
        }
        unsafe {
            let _ = SetLayeredWindowAttributes(self.hwnd, COLORREF(0), alpha, LWA_ALPHA);
        }
        self.last_alpha = alpha;
    }

    fn bring_to_topmost(&self) {
        if !self.visible {
            return;
        }
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}

/// Ensures every visible thumbnail carrier sits above `hit_hwnd` in Z-order without
/// issuing redundant `SetWindowPos` calls when they are already stacked above it.
fn ensure_thumbs_above_hit(thumbs: &[ThumbWindow], hit_hwnd: HWND) {
    let any_visible = thumbs.iter().any(|t| t.visible);
    if !any_visible {
        return;
    }
    let mut above_hit = Vec::with_capacity(thumbs.len());
    unsafe {
        let mut cur = hit_hwnd;
        for _ in 0..32 {
            let Ok(prev) = GetWindow(cur, GW_HWNDPREV) else {
                break;
            };
            if prev.0.is_null() {
                break;
            }
            above_hit.push(prev.0 as isize);
            cur = prev;
        }
    }
    for thumb in thumbs {
        if thumb.visible && !above_hit.contains(&(thumb.hwnd.0 as isize)) {
            thumb.bring_to_topmost();
        }
    }
}

struct ActivePreview {
    target: PreviewTarget,
    layout: PreviewLayout,
    generation: u64,
    hover: PreviewHit,
    live_thumbs: Vec<bool>,
    opened_by_click: bool,
    hide_armed: bool,
    closing_since: Option<Instant>,
    handoff_since: Option<Instant>,
    prev_lbtn: bool,
    prev_rbtn: bool,
}

struct HostState {
    h_inst: windows::Win32::Foundation::HINSTANCE,
    host_hwnd: HWND,
    hit_hwnd: HWND,
    thumbs: Vec<ThumbWindow>,
    pending_open: Option<PreviewTarget>,
    active: Option<ActivePreview>,
}

thread_local! {
    static HOST_STATE: RefCell<Option<HostState>> = const { RefCell::new(None) };
}

fn run_host_thread(ready_tx: std::sync::mpsc::SyncSender<isize>) {
    unsafe {
        let Ok(h_inst) = GetModuleHandleW(None) else {
            let _ = ready_tx.send(0);
            return;
        };
        let h_inst: windows::Win32::Foundation::HINSTANCE = h_inst.into();

        let host_class = w!("LiquidGlassPreviewHost");
        let host_wc = WNDCLASSW {
            lpfnWndProc: Some(host_wndproc),
            hInstance: h_inst,
            lpszClassName: host_class,
            ..Default::default()
        };
        RegisterClassW(&host_wc);

        let hit_class = w!("LiquidGlassPreviewHit");
        let hit_wc = WNDCLASSW {
            lpfnWndProc: Some(hit_wndproc),
            hInstance: h_inst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: hit_class,
            ..Default::default()
        };
        RegisterClassW(&hit_wc);

        let thumb_class = w!("LiquidGlassPreviewThumb");
        let thumb_wc = WNDCLASSW {
            lpfnWndProc: Some(thumb_wndproc),
            hInstance: h_inst,
            lpszClassName: thumb_class,
            ..Default::default()
        };
        RegisterClassW(&thumb_wc);

        let Ok(host_hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            host_class,
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(h_inst),
            None,
        ) else {
            let _ = ready_tx.send(0);
            return;
        };

        let Ok(hit_hwnd) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE,
            hit_class,
            w!(""),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(h_inst),
            None,
        ) else {
            let _ = ready_tx.send(0);
            return;
        };
        let _ = SetWindowDisplayAffinity(hit_hwnd, WDA_EXCLUDEFROMCAPTURE);

        HOST_STATE.with(|slot| {
            *slot.borrow_mut() = Some(HostState {
                h_inst,
                host_hwnd,
                hit_hwnd,
                thumbs: Vec::new(),
                pending_open: None,
                active: None,
            });
        });

        let _ = ready_tx.send(host_hwnd.0 as isize);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn thumb_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_PAINT => unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let brush = CreateSolidBrush(COLORREF(0x00161412));
            let _ = FillRect(hdc, &ps.rcPaint, brush);
            let _ = DeleteObject(brush.into());
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn host_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_APP_COMMAND => {
            let commands = COMMAND_QUEUE
                .lock()
                .map(|mut q| std::mem::take(&mut *q))
                .unwrap_or_default();
            HOST_STATE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    for cmd in commands {
                        handle_command(state, cmd);
                    }
                }
            });
            LRESULT(0)
        }
        WM_TIMER => {
            HOST_STATE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    handle_timer(state, wparam.0);
                }
            });
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn hit_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_SETCURSOR && ((lparam.0 & 0xffff) as u32) == HTCLIENT {
        unsafe {
            if let Ok(arrow) = LoadCursorW(None, IDC_ARROW) {
                SetCursor(Some(arrow));
            }
        }
        return LRESULT(1);
    }
    match msg {
        WM_NCHITTEST => {
            let closing = HOST_STATE.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .and_then(|s| s.active.as_ref())
                    .is_some_and(|a| a.closing_since.is_some())
            });
            if closing {
                LRESULT(HTTRANSPARENT as isize)
            } else {
                LRESULT(HTCLIENT as isize)
            }
        }
        WM_MOUSEMOVE => {
            track_leave(hwnd);
            let (lx, ly) = point_of(lparam);
            HOST_STATE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    on_hit_mouse_move(state, lx, ly);
                }
            });
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            HOST_STATE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    on_hit_mouse_leave(state);
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (lx, ly) = point_of(lparam);
            let deferred = HOST_STATE.with(|slot| {
                slot.borrow_mut()
                    .as_mut()
                    .and_then(|state| on_hit_left_click(state, lx, ly))
            });
            if let Some(action) = deferred {
                run_deferred_action(action);
            }
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            let (lx, ly) = point_of(lparam);
            HOST_STATE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    on_hit_middle_click(state, lx, ly);
                }
            });
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let (lx, ly) = point_of(lparam);
            let deferred = HOST_STATE.with(|slot| {
                slot.borrow_mut()
                    .as_mut()
                    .and_then(|state| on_hit_right_click(state, lx, ly))
            });
            if let Some(action) = deferred {
                run_deferred_action(action);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

enum DeferredAction {
    ActivateWindow(isize),
    OpenContextMenu {
        menu: AppContextMenu,
        anchor: MenuAnchor,
        look: MenuLook,
    },
}

fn run_deferred_action(action: DeferredAction) {
    match action {
        DeferredAction::ActivateWindow(hwnd_raw) => {
            activate_window_foreground(hwnd_raw);
        }
        DeferredAction::OpenContextMenu { menu, anchor, look } => {
            request_app_context_menu(menu, anchor, look);
        }
    }
}

fn handle_command(state: &mut HostState, cmd: PreviewCommand) {
    match cmd {
        PreviewCommand::HoverEnter(target) => {
            if target.windows.is_empty()
                || crate::taskbar::menu::is_open()
                || crate::taskbar::fullscreen::is_fullscreen_hidden()
            {
                return;
            }
            crate::taskbar::hover_tip::hide_now();
            unsafe {
                let _ = KillTimer(Some(state.host_hwnd), TIMER_HIDE);
            }
            if let Some(active) = state.active.as_mut() {
                active.hide_armed = false;
                if active.closing_since.is_some() || active.target.key != target.key {
                    // Already visible (or fading out): 0ms seamless switch!
                    open_or_switch(state, target, false);
                } else {
                    // Same slot re-entered: refresh anchor/windows silently if needed.
                    active.target.anchor = target.anchor;
                }
            } else {
                state.pending_open = Some(target);
                unsafe {
                    let _ = SetTimer(Some(state.host_hwnd), TIMER_OPEN, OPEN_DELAY_MS, None);
                }
            }
        }
        PreviewCommand::HoverLeave(key) => {
            if state
                .pending_open
                .as_ref()
                .is_some_and(|pending| pending.key == key)
            {
                state.pending_open = None;
                unsafe {
                    let _ = KillTimer(Some(state.host_hwnd), TIMER_OPEN);
                }
            }
            if let Some(active) = state.active.as_mut() {
                if active.target.key == key && active.closing_since.is_none() && !active.opened_by_click
                {
                    // Arm grace timer; `TIMER_TICK` cancels it immediately if cursor enters preview.
                    arm_hide_timer(state.host_hwnd, active);
                }
            }
        }
        PreviewCommand::ToggleClick(target) => {
            if target.windows.is_empty()
                || crate::taskbar::fullscreen::is_fullscreen_hidden()
            {
                return;
            }
            crate::taskbar::hover_tip::hide_now();
            unsafe {
                let _ = KillTimer(Some(state.host_hwnd), TIMER_OPEN);
                let _ = KillTimer(Some(state.host_hwnd), TIMER_HIDE);
            }
            state.pending_open = None;
            let same_open = state
                .active
                .as_ref()
                .is_some_and(|a| a.closing_since.is_none() && a.target.key == target.key);
            if same_open {
                start_fade_close(state);
            } else {
                open_or_switch(state, target, true);
            }
        }
        PreviewCommand::SyncLive { windows, look } => {
            sync_live_windows(state, &windows, look);
        }
        PreviewCommand::HideNow => {
            hide_immediately(state);
        }
        PreviewCommand::HandoffToMenu => {
            start_handoff_fade(state);
        }
    }
}

fn handle_timer(state: &mut HostState, id: usize) {
    match id {
        TIMER_OPEN => {
            unsafe {
                let _ = KillTimer(Some(state.host_hwnd), TIMER_OPEN);
            }
            let Some(target) = state.pending_open.take() else {
                return;
            };
            if crate::taskbar::menu::is_open() || crate::taskbar::fullscreen::is_fullscreen_hidden() {
                return;
            }
            open_or_switch(state, target, false);
        }
        TIMER_HIDE => {
            unsafe {
                let _ = KillTimer(Some(state.host_hwnd), TIMER_HIDE);
            }
            let should_close = state.active.as_ref().is_some_and(|active| {
                if active.closing_since.is_some() {
                    return false;
                }
                let mut pt = POINT::default();
                if unsafe { GetCursorPos(&mut pt) }.is_ok() {
                    !cursor_in_bridge_zone(
                        (pt.x, pt.y),
                        active.target.anchor.button,
                        active.layout.content,
                        active.target.anchor.bar_top,
                    )
                } else {
                    true
                }
            });
            if should_close {
                start_fade_close(state);
            } else if let Some(active) = state.active.as_mut() {
                active.hide_armed = false;
            }
        }
        TIMER_TICK => {
            on_tick(state);
        }
        _ => {}
    }
}

fn open_or_switch(state: &mut HostState, target: PreviewTarget, opened_by_click: bool) {
    if target.windows.is_empty() {
        hide_immediately(state);
        return;
    }

    // Probe each window's live DWM source size first so every card adapts its width
    // to match the window's real aspect ratio without gray letterbox margins.
    ensure_thumb_pool(state, target.windows.len());
    let mut source_sizes = Vec::with_capacity(target.windows.len());
    for (i, win) in target.windows.iter().enumerate() {
        let sz = state
            .thumbs
            .get_mut(i)
            .and_then(|thumb| thumb.probe_source(win.hwnd_raw));
        source_sizes.push(sz);
    }
    for thumb in state.thumbs.iter_mut().skip(target.windows.len()) {
        thumb.detach();
    }

    let work = work_area(&target.anchor);
    let Some(layout) = compute_layout(
        &source_sizes,
        target.anchor.button,
        target.anchor.bar_top,
        work,
        target.anchor.scale,
        target.look.corners,
        target.look.spacing,
    ) else {
        hide_immediately(state);
        return;
    };

    let already_opaque = state
        .active
        .as_ref()
        .is_some_and(|a| a.closing_since.is_none())
        && bridge::opacity() >= 0.95;
    let initial_alpha: u8 = if already_opaque {
        255
    } else {
        (bridge::opacity() * 255.0).round().clamp(0.0, 255.0) as u8
    };

    let content = layout.content;
    let width = content.width().max(1);
    let height = content.height().max(1);

    // 1. Resize and show the invisible hit-test carrier BEFORE publishing `GlassPlate`
    //    so `GlassPlate::place_under_menu` anchors cleanly beneath it.
    apply_hit_surface(state.hit_hwnd, content.left, content.top, width, height);
    unsafe {
        let _ = ShowWindow(state.hit_hwnd, SW_SHOWNA);
        let _ = SetWindowPos(
            state.hit_hwnd,
            Some(HWND_TOPMOST),
            content.left,
            content.top,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }

    // 2. Position probed DWM thumbnail windows in `Cards` mode, or detach all in `CompactList` mode.
    let mut live_thumbs = vec![false; layout.items.len()];
    if layout.mode == PreviewMode::Cards {
        for (i, item_layout) in layout.items.iter().enumerate() {
            if let (Some(well), Some(thumb)) = (item_layout.thumb_well, state.thumbs.get_mut(i)) {
                let src_sz = source_sizes.get(i).copied().flatten();
                live_thumbs[i] =
                    thumb.place_in_well(src_sz, well, (content.left, content.top), initial_alpha);
            }
        }
    } else {
        for thumb in &mut state.thumbs {
            thumb.detach();
        }
    }

    // 3. Initial hover state if pointer is already inside the newly placed rect.
    let mut initial_hover = PreviewHit::None;
    let mut initial_cursor_local: Option<(i32, i32)> = None;
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_ok() {
        let lx = pt.x - content.left;
        let ly = pt.y - content.top;
        if lx >= 0 && lx < width && ly >= 0 && ly < height {
            initial_hover = hit_test(&layout, lx, ly);
            initial_cursor_local = Some((lx, ly));
        }
    }

    // 4. Rasterize overlay and publish atomically to the shared `GlassPlate`.
    let render_items = build_render_items(&target.windows, &live_thumbs);
    let pixels = rasterize_preview(
        &layout,
        &render_items,
        initial_hover,
        target.look.material,
        &target.look.fonts,
    );

    let pad = crate::theme::plate_outset_px(target.look.material, layout.scale);
    let plate = inflate(content, pad);
    let generation = bridge::publish_open_with_overlay(
        PlateRequest {
            plate,
            content,
            corner_px: layout.outer_corner_px,
            corner_power: layout.corner_power,
            scale: layout.scale,
            material: target.look.material,
            content_hwnd: state.hit_hwnd.0 as isize,
            kind: bridge::PopupKind::Preview,
            anchor: Some(target.anchor.button),
        },
        width,
        height,
        pixels,
    );
    if let Some((lx, ly)) = initial_cursor_local {
        bridge::publish_hover_glow(generation, hover_glow_for_hit(&layout, initial_hover, lx, ly));
    }

    let (prev_lbtn, prev_rbtn) = unsafe {
        (
            GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0,
            GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0,
        )
    };

    state.active = Some(ActivePreview {
        target,
        layout,
        generation,
        hover: initial_hover,
        live_thumbs,
        opened_by_click,
        hide_armed: false,
        closing_since: None,
        handoff_since: None,
        prev_lbtn,
        prev_rbtn,
    });
    PREVIEW_OPEN.store(true, Ordering::Release);
    unsafe {
        let _ = SetTimer(Some(state.host_hwnd), TIMER_TICK, TICK_INTERVAL_MS, None);
    }
}

fn ensure_thumb_pool(state: &mut HostState, needed: usize) {
    while state.thumbs.len() < needed {
        let Some(tw) = ThumbWindow::create(state.h_inst) else {
            break;
        };
        state.thumbs.push(tw);
    }
}

fn build_render_items<'a>(
    windows: &'a [PreviewWindow],
    live_thumbs: &[bool],
) -> Vec<RenderItem<'a>> {
    windows
        .iter()
        .enumerate()
        .map(|(i, w)| RenderItem {
            title: &w.title,
            icon: w.icon.as_ref(),
            has_live_thumb: live_thumbs.get(i).copied().unwrap_or(false),
        })
        .collect()
}

fn republish_overlay(active: &ActivePreview) {
    if active.generation == 0 || active.closing_since.is_some() {
        return;
    }
    let render_items = build_render_items(&active.target.windows, &active.live_thumbs);
    let pixels = rasterize_preview(
        &active.layout,
        &render_items,
        active.hover,
        active.target.look.material,
        &active.target.look.fonts,
    );
    bridge::publish_overlay_for(
        active.generation,
        active.layout.content.width().max(1),
        active.layout.content.height().max(1),
        pixels,
    );
}

fn hover_glow_for_hit(
    layout: &PreviewLayout,
    hit: PreviewHit,
    lx: i32,
    ly: i32,
) -> Option<HoverGlowTarget> {
    if layout.mode != PreviewMode::Cards {
        return None;
    }
    let idx = match hit {
        PreviewHit::Item(i) | PreviewHit::CloseButton(i) => i,
        PreviewHit::None => return None,
    };
    let item = layout.items.get(idx)?;
    // Anchor vertically on the thumbnail well's center so the flowing ribbon stays
    // lush along the thumbnail's bottom and side margins while gently feathering off
    // before the top title band so title text stays razor-sharp in Clear/Light themes.
    let cx = (item.bounds.left + item.bounds.right) as f32 * 0.5;
    let cy = item
        .thumb_well
        .map(|w| (w.top + w.bottom) as f32 * 0.5)
        .unwrap_or_else(|| layout.content.height() as f32 * 0.58);
    let half_w = (item.bounds.width() as f32 * 0.5).max(32.0);
    let half_h = (layout.content.height() as f32 * 0.46).max(32.0);
    Some(HoverGlowTarget {
        center: [cx, cy],
        half_size: [half_w, half_h],
        cursor: [lx as f32, ly as f32],
    })
}

fn on_hit_mouse_move(state: &mut HostState, lx: i32, ly: i32) {
    let Some(active) = state.active.as_mut() else {
        return;
    };
    if active.closing_since.is_some() {
        return;
    }
    if active.hide_armed {
        active.hide_armed = false;
        unsafe {
            let _ = KillTimer(Some(state.host_hwnd), TIMER_HIDE);
        }
    }
    let next = hit_test(&active.layout, lx, ly);
    bridge::publish_hover_glow(
        active.generation,
        hover_glow_for_hit(&active.layout, next, lx, ly),
    );
    if next != active.hover {
        active.hover = next;
        republish_overlay(active);
    }
}

fn on_hit_mouse_leave(state: &mut HostState) {
    let Some(active) = state.active.as_mut() else {
        return;
    };
    if active.closing_since.is_some() {
        return;
    }
    bridge::publish_hover_glow(active.generation, None);
    if active.hover != PreviewHit::None {
        active.hover = PreviewHit::None;
        republish_overlay(active);
    }
    if !active.opened_by_click {
        arm_hide_timer(state.host_hwnd, active);
    }
}

fn on_hit_left_click(state: &mut HostState, lx: i32, ly: i32) -> Option<DeferredAction> {
    let hit = state
        .active
        .as_ref()
        .filter(|a| a.closing_since.is_none())
        .map(|a| hit_test(&a.layout, lx, ly))?;

    match hit {
        PreviewHit::None => None,
        PreviewHit::CloseButton(idx) => {
            close_window_in_preview(state, idx);
            None
        }
        PreviewHit::Item(idx) => {
            let hwnd_raw = state
                .active
                .as_ref()
                .and_then(|a| a.target.windows.get(idx))
                .map(|w| w.hwnd_raw)?;
            hide_immediately(state);
            Some(DeferredAction::ActivateWindow(hwnd_raw))
        }
    }
}

fn on_hit_middle_click(state: &mut HostState, lx: i32, ly: i32) {
    let Some(hit) = state
        .active
        .as_ref()
        .filter(|a| a.closing_since.is_none())
        .map(|a| hit_test(&a.layout, lx, ly))
    else {
        return;
    };
    match hit {
        PreviewHit::Item(idx) | PreviewHit::CloseButton(idx) => {
            close_window_in_preview(state, idx);
        }
        PreviewHit::None => {}
    }
}

fn on_hit_right_click(state: &mut HostState, lx: i32, ly: i32) -> Option<DeferredAction> {
    let hit = state
        .active
        .as_ref()
        .filter(|a| a.closing_since.is_none())
        .map(|a| hit_test(&a.layout, lx, ly))?;
    let idx = match hit {
        PreviewHit::Item(i) | PreviewHit::CloseButton(i) => i,
        PreviewHit::None => return None,
    };

    let active = state.active.as_ref()?;
    let win = active.target.windows.get(idx)?.clone();
    let pinned = active.target.pinned.clone();
    let app_name = pinned
        .as_ref()
        .map(|p| p.name.clone())
        .or_else(|| active.target.launch.as_ref().map(|l| l.name.clone()))
        .unwrap_or_else(|| "打开新窗口".to_string());
    let menu = AppContextMenu {
        config_path: active.target.config_path.clone(),
        config: active.target.config.clone(),
        pinned_id: pinned.map(|p| p.id),
        launch: active.target.launch.clone(),
        windows: vec![(win.hwnd_raw, win.title, win.is_active)],
        app_name,
        app_icon: win.icon,
        aumid: None,
        exe_path: None,
        kind: ContextMenuKind::PreviewWindow,
    };
    let anchor = active.target.anchor;
    let look = active.target.look.clone();

    // Let `glass_menu` hand off atomically once the context menu is rasterized so
    // thumbnails never vanish ahead of the glass plate (no empty-frame flash).
    Some(DeferredAction::OpenContextMenu { menu, anchor, look })
}

fn close_window_in_preview(state: &mut HostState, idx: usize) {
    let Some(active) = state.active.as_ref() else {
        return;
    };
    let Some(win) = active.target.windows.get(idx) else {
        return;
    };
    let hwnd_raw = win.hwnd_raw;
    perform_action(hwnd_raw, WindowAction::Close);

    // Optimistically remove this window from the preview in-place (or close if last).
    let mut next_target = active.target.clone();
    let opened_by_click = active.opened_by_click;
    next_target.windows.retain(|w| w.hwnd_raw != hwnd_raw);
    if next_target.windows.is_empty() {
        start_fade_close(state);
    } else {
        open_or_switch(state, next_target, opened_by_click);
    }
}

fn sync_live_windows(
    state: &mut HostState,
    live: &[(isize, String, bool, Option<IconBitmap>)],
    look: MenuLook,
) {
    let Some(active) = state.active.as_ref() else {
        return;
    };
    if active.closing_since.is_some() {
        return;
    }

    let mut changed = false;
    let mut next_target = active.target.clone();
    let opened_by_click = active.opened_by_click;

    if (next_target.look.material.tint[3] - look.material.tint[3]).abs() > 1e-4
        || next_target.look.material.text != look.material.text
        || next_target.look.material.text_shadow != look.material.text_shadow
        || next_target.look.material.hover_fill != look.material.hover_fill
    {
        next_target.look = look;
        changed = true;
    }

    let mut updated_windows = Vec::with_capacity(next_target.windows.len());
    for win in &next_target.windows {
        if let Some((_, title, is_active, icon)) = live.iter().find(|(h, _, _, _)| *h == win.hwnd_raw)
        {
            let mut next_win = win.clone();
            if next_win.title != *title || next_win.is_active != *is_active {
                next_win.title = title.clone();
                next_win.is_active = *is_active;
                changed = true;
            }
            if next_win.icon.is_none() && icon.is_some() {
                next_win.icon = icon.clone();
                changed = true;
            }
            updated_windows.push(next_win);
        } else {
            changed = true;
        }
    }

    if updated_windows.is_empty() {
        start_fade_close(state);
        return;
    }
    if changed {
        next_target.windows = updated_windows;
        open_or_switch(state, next_target, opened_by_click);
    }
}

fn on_tick(state: &mut HostState) {
    let Some(active) = state.active.as_mut() else {
        unsafe {
            let _ = KillTimer(Some(state.host_hwnd), TIMER_TICK);
        }
        return;
    };

    // Immediate preemption if right-click menu took over or fullscreen activated.
    if crate::taskbar::fullscreen::is_fullscreen_hidden() {
        hide_immediately(state);
        return;
    }

    if let Some(since) = active.handoff_since {
        // Fast, silky 65ms thumbnail dissolve synced with the morph's 0%->25% old-content exit
        // so the preview interior never pops abruptly into an empty transparent hole.
        const HANDOFF_FADE_MS: f32 = 65.0;
        let t = (since.elapsed().as_secs_f32() * 1000.0 / HANDOFF_FADE_MS).clamp(0.0, 1.0);
        let alpha = ((1.0 - t) * (1.0 - t) * 255.0).round().clamp(0.0, 255.0) as u8;
        for thumb in &mut state.thumbs {
            thumb.set_alpha(alpha);
        }
        if t >= 1.0 {
            finish_hide(state);
        }
        return;
    }

    // If `GlassPlate` generation was superseded by another popup (e.g. a context menu
    // finished rasterizing and took over the plate), smoothly dissolve thumbnails without
    // sending a stale close signal back to `GlassPlate`.
    if active.closing_since.is_none() && bridge::is_closing_for(active.generation) {
        start_handoff_fade(state);
        return;
    }

    let opacity = bridge::opacity();
    let alpha = (opacity * 255.0).round().clamp(0.0, 255.0) as u8;
    for thumb in &mut state.thumbs {
        thumb.set_alpha(alpha);
    }

    if let Some(closing_since) = active.closing_since {
        if opacity <= 0.005 || closing_since.elapsed() >= Duration::from_millis(CLOSE_MAX_MS) {
            finish_hide(state);
        }
        return;
    }
    ensure_thumbs_above_hit(&state.thumbs, state.hit_hwnd);

    // Escape key dismisses immediately.
    if unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) < 0 } {
        start_fade_close(state);
        return;
    }

    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_ok() {
        let cursor = (pt.x, pt.y);
        let content = active.layout.content;
        let in_content = cursor.0 >= content.left
            && cursor.0 < content.right
            && cursor.1 >= content.top
            && cursor.1 < content.bottom;
        let in_bridge = cursor_in_bridge_zone(
            cursor,
            active.target.anchor.button,
            content,
            active.target.anchor.bar_top,
        );

        // Dismiss immediately on any mouse click outside both preview & anchor button.
        let lbtn = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 };
        let rbtn = unsafe { GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0 };
        let outside_click = (!in_bridge) && ((lbtn && !active.prev_lbtn) || (rbtn && !active.prev_rbtn));
        active.prev_lbtn = lbtn;
        active.prev_rbtn = rbtn;
        if outside_click {
            start_fade_close(state);
            return;
        }

        if in_content {
            if active.hide_armed {
                active.hide_armed = false;
                unsafe {
                    let _ = KillTimer(Some(state.host_hwnd), TIMER_HIDE);
                }
            }
            let lx = cursor.0 - content.left;
            let ly = cursor.1 - content.top;
            let next = hit_test(&active.layout, lx, ly);
            bridge::publish_hover_glow(
                active.generation,
                hover_glow_for_hit(&active.layout, next, lx, ly),
            );
            if next != active.hover {
                active.hover = next;
                republish_overlay(active);
            }
        } else {
            bridge::publish_hover_glow(active.generation, None);
            if active.hover != PreviewHit::None {
                active.hover = PreviewHit::None;
                republish_overlay(active);
            }
            if in_bridge {
                if active.hide_armed {
                    active.hide_armed = false;
                    unsafe {
                        let _ = KillTimer(Some(state.host_hwnd), TIMER_HIDE);
                    }
                }
            } else if !active.opened_by_click {
                arm_hide_timer(state.host_hwnd, active);
            }
        }
    }
}

fn arm_hide_timer(host_hwnd: HWND, active: &mut ActivePreview) {
    if !active.hide_armed {
        active.hide_armed = true;
        unsafe {
            let _ = SetTimer(Some(host_hwnd), TIMER_HIDE, HIDE_GRACE_MS, None);
        }
    }
}

fn start_fade_close(state: &mut HostState) {
    state.pending_open = None;
    unsafe {
        let _ = KillTimer(Some(state.host_hwnd), TIMER_OPEN);
        let _ = KillTimer(Some(state.host_hwnd), TIMER_HIDE);
    }
    let Some(active) = state.active.as_mut() else {
        return;
    };
    if active.closing_since.is_some() {
        return;
    }
    active.closing_since = Some(Instant::now());
    bridge::publish_close_if_gen(active.generation);
    // Keep `hit_hwnd` alive (click-through via `WM_NCHITTEST -> HTTRANSPARENT`) until
    // `finish_hide` so `GlassPlate` never loses its Z-order anchor mid-fade.
    PREVIEW_OPEN.store(false, Ordering::Release);
}

fn start_handoff_fade(state: &mut HostState) {
    state.pending_open = None;
    unsafe {
        let _ = KillTimer(Some(state.host_hwnd), TIMER_OPEN);
        let _ = KillTimer(Some(state.host_hwnd), TIMER_HIDE);
        let _ = ShowWindow(state.hit_hwnd, SW_HIDE);
    }
    PREVIEW_OPEN.store(false, Ordering::Release);
    let Some(active) = state.active.as_mut() else {
        return;
    };
    if active.handoff_since.is_some() {
        return;
    }
    if state.thumbs.iter().all(|t| !t.visible) {
        finish_hide(state);
        return;
    }
    active.handoff_since = Some(Instant::now());
    unsafe {
        let _ = SetTimer(Some(state.host_hwnd), TIMER_TICK, 8, None);
    }
}

fn hide_immediately(state: &mut HostState) {
    state.pending_open = None;
    unsafe {
        let _ = KillTimer(Some(state.host_hwnd), TIMER_OPEN);
        let _ = KillTimer(Some(state.host_hwnd), TIMER_HIDE);
    }
    if let Some(active) = state.active.as_ref() {
        bridge::publish_close_if_gen(active.generation);
    }
    finish_hide(state);
}

fn finish_hide(state: &mut HostState) {
    unsafe {
        let _ = KillTimer(Some(state.host_hwnd), TIMER_TICK);
        let _ = ShowWindow(state.hit_hwnd, SW_HIDE);
    }
    for thumb in &mut state.thumbs {
        thumb.detach();
    }
    state.active = None;
    PREVIEW_OPEN.store(false, Ordering::Release);
}

fn work_area(anchor: &MenuAnchor) -> PhysRect {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let pt = POINT {
        x: anchor.button.left + anchor.button.width() / 2,
        y: anchor.bar_top,
    };
    unsafe {
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            return PhysRect {
                left: info.rcMonitor.left,
                top: info.rcMonitor.top,
                right: info.rcMonitor.right,
                bottom: info.rcMonitor.bottom,
            };
        }
    }
    PhysRect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    }
}

/// Gives `hit_hwnd` a 1/255 alpha layered surface so it receives pointer input without
/// visually obscuring `LiquidGlassMenuPlate` underneath it.
fn apply_hit_surface(hwnd: HWND, x: i32, y: i32, width: i32, height: i32) {
    if width <= 0 || height <= 0 {
        return;
    }
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        if let Ok(bitmap) = CreateDIBSection(Some(mem), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
            if !bits.is_null() {
                let count = (width as usize).saturating_mul(height as usize);
                let slice = std::slice::from_raw_parts_mut(bits as *mut u32, count);
                // 1/255 alpha makes the full client area hit-testable yet visually invisible.
                slice.fill(0x0100_0000);
            }
            let prev = SelectObject(mem, bitmap.into());
            let pos = POINT { x, y };
            let size = SIZE {
                cx: width,
                cy: height,
            };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                hwnd,
                Some(screen),
                Some(&pos),
                Some(&size),
                Some(mem),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            let _ = SelectObject(mem, prev);
            let _ = DeleteObject(bitmap.into());
        }
        let _ = DeleteDC(mem);
        let _ = ReleaseDC(None, screen);
    }
}

fn track_leave(hwnd: HWND) {
    let mut event = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe {
        let _ = TrackMouseEvent(&mut event);
    }
}

fn point_of(lparam: LPARAM) -> (i32, i32) {
    let raw = lparam.0 as u32;
    ((raw & 0xffff) as i16 as i32, ((raw >> 16) & 0xffff) as i16 as i32)
}

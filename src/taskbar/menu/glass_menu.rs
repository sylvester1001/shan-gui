//! One glass menu for an icon's right-click and a group's window list.
//!
//! Visuals (Liquid Glass + hover pill + separators + crisp DirectWrite text) are
//! composited in a single D3D11 swap chain on the pre-registered `LiquidGlassMenuPlate`
//! window so text can never feed back into WGC desktop capture. This module runs a
//! single persistent `glass-menu-host` message thread that creates/destroys the
//! invisible 1/255 hit-target and keyboard focus carrier synchronously on demand,
//! eliminating per-click thread spawn races and polling waits.

use std::cell::RefCell;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use anyhow::{Context, Result};
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::Gdi::{
            AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
            CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC,
            ReleaseDC, ScreenToClient, SelectObject,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::Input::KeyboardAndMouse::{
            GetAsyncKeyState, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_DOWN, VK_ESCAPE,
            VK_LBUTTON, VK_RBUTTON, VK_RETURN, VK_UP,
        },
        UI::WindowsAndMessaging::{
            ASFW_ANY, AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DestroyWindow,
            DispatchMessageW, GetCursorPos, GetForegroundWindow, GetMessageW, HTCLIENT,
            HWND_MESSAGE, HWND_TOPMOST, IDC_ARROW, IsWindow, KillTimer, LoadCursorW, MSG,
            PM_NOREMOVE, PeekMessageW, PostMessageW, RegisterClassW, SW_HIDE, SW_SHOWNA,
            SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SetCursor, SetForegroundWindow, SetTimer, SetWindowDisplayAffinity,
            SetWindowPos, ShowWindow, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow,
            WA_INACTIVE, WDA_EXCLUDEFROMCAPTURE, WM_ACTIVATE, WM_APP, WM_CLOSE, WM_DESTROY,
            WM_KEYDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER,
            WNDCLASSW, WINDOW_EX_STYLE, WINDOW_STYLE, WS_EX_LAYERED, WS_EX_TOOLWINDOW,
            WS_EX_TOPMOST, WS_POPUP,
        },
    },
    core::w,
};

use crate::diag;
use super::hit::{HitRow, RowKind, hover_row};
use super::place::{MenuAnchor, gap_px, inflate, place_menu};
use super::popup::{claim_menu_token, is_current_token, release_menu_token};
use super::text::{self, LabelPaint};
use crate::glass::bridge::{self, PlateRequest};
use crate::layout::PhysRect;
use crate::taskbar::preview::PreviewIcon;

const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_APP_OPEN_MENU: u32 = WM_APP + 0x21;
const WM_APP_MENU_ICONS: u32 = WM_APP + 0x22;

use crate::taskbar::jumplist::JumpIconSpec;
use crate::theme::{CornerShape, Material, MenuLook, MenuSpacing};
use crate::ui::typography::MenuFonts;

const TIMER_TICK: usize = 1;

static HOST_HWND: OnceLock<isize> = OnceLock::new();
static PENDING_OPEN: Mutex<Option<OpenRequest>> = Mutex::new(None);
static PENDING_ICON_UPDATES: Mutex<Vec<IconUpdate>> = Mutex::new(Vec::new());
static ICON_WORKER: OnceLock<std::sync::mpsc::Sender<IconJob>> = OnceLock::new();

struct IconJob {
    token: u64,
    host_hwnd: isize,
    items: Vec<(usize, JumpIconSpec)>,
}

struct IconUpdate {
    token: u64,
    row_index: usize,
    icon: Option<PreviewIcon>,
}

type LazyMenuBuilder =
    Box<dyn FnOnce() -> (Vec<GlassRow>, Box<dyn FnOnce(usize) + Send>) + Send + 'static>;

enum OpenPayload {
    Ready {
        rows: Vec<GlassRow>,
        on_select: Box<dyn FnOnce(usize) + Send + 'static>,
    },
    Lazy(LazyMenuBuilder),
}

struct OpenRequest {
    token: u64,
    anchor: MenuAnchor,
    look: MenuLook,
    payload: OpenPayload,
}

#[derive(Clone)]
pub(super) enum MenuIcon {
    Bitmap(PreviewIcon),
    /// Fixed-width icon slot reserved while the Jump List icon resolves asynchronously.
    Pending(JumpIconSpec),
    Pin,
    Unpin,
    Close,
    Restore,
    Maximize,
    Minimize,
}

#[derive(Clone)]
pub(super) struct GlassRow {
    pub id: usize,
    pub label: String,
    pub enabled: bool,
    pub checked: bool,
    pub separator: bool,
    pub header: bool,
    pub icon: Option<MenuIcon>,
}

impl GlassRow {
    pub(super) fn item(id: usize, label: impl Into<String>, enabled: bool, checked: bool) -> Self {
        Self {
            id,
            label: label.into(),
            enabled,
            checked,
            separator: false,
            header: false,
            icon: None,
        }
    }

    pub(super) fn item_with_icon(
        id: usize,
        label: impl Into<String>,
        enabled: bool,
        checked: bool,
        icon: Option<MenuIcon>,
    ) -> Self {
        Self {
            id,
            label: label.into(),
            enabled,
            checked,
            separator: false,
            header: false,
            icon,
        }
    }

    pub(super) fn header(label: impl Into<String>) -> Self {
        Self {
            id: 0,
            label: label.into(),
            enabled: false,
            checked: false,
            separator: false,
            header: true,
            icon: None,
        }
    }

    pub(super) fn separator() -> Self {
        Self {
            id: 0,
            label: String::new(),
            enabled: false,
            checked: false,
            separator: true,
            header: false,
            icon: None,
        }
    }
}

struct MenuState {
    rows: Vec<GlassRow>,
    tops: Vec<i32>,
    row_h: i32,
    header_h: i32,
    sep_h: i32,
    pad_x: i32,
    icon_sz: i32,
    icon_gutter: i32,
    width: i32,
    height: i32,
    origin_x: i32,
    origin_y: i32,
    scale: f32,
    hot: Option<usize>,
    rendered_hot: Option<usize>,
    last_cursor: (i32, i32),
    pointer_inside: bool,
    callback: Option<Box<dyn FnOnce(usize) + Send>>,
    seen_active: bool,
    baseline_fg: isize,
    token: u64,
    generation: u64,
    opened_at: Instant,
    armed: bool,
    dirty: bool,
    /// Static foreground layer (separators + icons + text + Clear text shadow), without hover pill.
    content_pixels: Vec<u32>,
    /// Composited display buffer (hover pill under `content_pixels`).
    pixels: Vec<u32>,
    material: Material,
    fonts: MenuFonts,
    corners: CornerShape,
    spacing: MenuSpacing,
}

struct ActiveMenu {
    hwnd: HWND,
    state: MenuState,
}

impl Drop for ActiveMenu {
    fn drop(&mut self) {
        if self.state.generation != 0 {
            bridge::publish_close_if_gen(self.state.generation);
        }
        release_menu_token(self.state.token);
    }
}

thread_local! {
    static CURRENT_MENU: RefCell<Option<ActiveMenu>> = const { RefCell::new(None) };
}

fn ensure_host_hwnd() -> Option<HWND> {
    let raw = *HOST_HWND.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<isize>(1);
        let spawned = std::thread::Builder::new()
            .name("glass-menu-host".to_string())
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

fn run_host_thread(ready_tx: std::sync::mpsc::SyncSender<isize>) {
    unsafe {
        let Ok(h_inst) = GetModuleHandleW(None) else {
            let _ = ready_tx.send(0);
            return;
        };
        let host_class = w!("LiquidGlassMenuHost");
        let host_wc = WNDCLASSW {
            lpfnWndProc: Some(host_wndproc),
            hInstance: h_inst.into(),
            lpszClassName: host_class,
            ..Default::default()
        };
        RegisterClassW(&host_wc);

        let menu_class = w!("LiquidGlassMenu");
        let menu_wc = WNDCLASSW {
            lpfnWndProc: Some(menu_wndproc),
            hInstance: h_inst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: menu_class,
            ..Default::default()
        };
        RegisterClassW(&menu_wc);

        let Ok(host) = CreateWindowExW(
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
            Some(h_inst.into()),
            None,
        ) else {
            let _ = ready_tx.send(0);
            return;
        };
        let _ = ready_tx.send(host.0 as isize);
        // Pre-initialize COM + DirectWrite on the menu host thread while idle at startup.
        text::warm_draw_context();

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Pre-spawns `glass-menu-host` and initializes its DirectWrite context in the background
/// at startup so the very first right-click never pays thread/DirectWrite cold start.
pub(crate) fn warm_host_async() {
    let _ = std::thread::Builder::new()
        .name("glass-menu-warm".to_string())
        .spawn(|| {
            let _ = ensure_host_hwnd();
        });
}

unsafe extern "system" fn host_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_APP_OPEN_MENU => {
            let req = PENDING_OPEN
                .lock()
                .ok()
                .and_then(|mut slot| slot.take());
            if let Some(req) = req {
                handle_open_request(req);
            }
            LRESULT(0)
        }
        WM_APP_MENU_ICONS => {
            apply_pending_icon_updates();
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn enqueue_icon_job(token: u64, items: Vec<(usize, JumpIconSpec)>) {
    let Some(host_hwnd) = HOST_HWND.get().copied().filter(|&h| h != 0) else {
        return;
    };
    let tx = ICON_WORKER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<IconJob>();
        let _ = std::thread::Builder::new()
            .name("glass-menu-icons".to_string())
            .spawn(move || run_icon_worker(rx));
        tx
    });
    let _ = tx.send(IconJob {
        token,
        host_hwnd,
        items,
    });
}

fn run_icon_worker(rx: std::sync::mpsc::Receiver<IconJob>) {
    let com_ok = unsafe {
        windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
        )
        .is_ok()
    };
    while let Ok(mut job) = rx.recv() {
        // Always jump straight to the newest open menu if a newer job is queued.
        while let Ok(newer) = rx.try_recv() {
            job = newer;
        }
        if !is_current_token(job.token) {
            continue;
        }
        let host = HWND(job.host_hwnd as *mut core::ffi::c_void);
        for (row_index, spec) in job.items {
            if !is_current_token(job.token) {
                break;
            }
            let icon = crate::taskbar::jumplist::resolve_jump_icon(&spec);
            if !is_current_token(job.token) {
                break;
            }
            let should_post = if let Ok(mut queue) = PENDING_ICON_UPDATES.lock() {
                let was_empty = queue.is_empty();
                queue.push(IconUpdate {
                    token: job.token,
                    row_index,
                    icon,
                });
                was_empty
            } else {
                false
            };
            if should_post {
                unsafe {
                    let _ = PostMessageW(Some(host), WM_APP_MENU_ICONS, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
    if com_ok {
        unsafe {
            windows::Win32::System::Com::CoUninitialize();
        }
    }
}

fn apply_pending_icon_updates() {
    let updates = PENDING_ICON_UPDATES
        .lock()
        .map(|mut q| std::mem::take(&mut *q))
        .unwrap_or_default();
    if updates.is_empty() {
        return;
    }
    CURRENT_MENU.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(active) = guard.as_mut() else {
            return;
        };
        let state = &mut active.state;
        let icon_sz = state.icon_sz.max(1);
        let mut dirty_bands: Vec<(u32, u32)> = Vec::new();
        for update in updates {
            if update.token != state.token {
                continue;
            }
            let Some(row) = state.rows.get_mut(update.row_index) else {
                continue;
            };
            if !matches!(row.icon, Some(MenuIcon::Pending(_))) {
                continue;
            }
            let enabled = row.enabled;
            row.icon = update.icon.clone().map(MenuIcon::Bitmap);
            if let Some(bmp) = update.icon {
                if let Some(top) = state.tops.get(update.row_index).copied() {
                    let icon_y = top + (state.row_h - icon_sz) / 2;
                    let opacity = if enabled { 1.0 } else { 0.55 };
                    blit_icon_bilinear(
                        &mut state.content_pixels,
                        state.width,
                        state.height,
                        &bmp,
                        state.pad_x,
                        icon_y,
                        icon_sz,
                        icon_sz,
                        opacity,
                    );
                    if let Some(band) =
                        composite_row_band(state, update.row_index, state.rendered_hot == Some(update.row_index))
                    {
                        dirty_bands.push(band);
                    }
                }
            }
        }
        if !dirty_bands.is_empty() && state.generation != 0 {
            publish_dirty_bands(state, &dirty_bands);
        }
    });
}

pub(super) fn open_glass_menu<F>(
    rows: Vec<GlassRow>,
    anchor: MenuAnchor,
    look: MenuLook,
    on_select: F,
) where
    F: FnOnce(usize) + Send + 'static,
{
    if !rows.iter().any(|row| !row.separator && !row.header) {
        diag::trace("glass_menu", || "skip open: no enabled/item rows");
        return;
    }
    enqueue_open_request(
        anchor,
        look,
        OpenPayload::Ready {
            rows,
            on_select: Box::new(on_select),
        },
    );
}

/// Opens a glass menu whose rows (such as Windows Jump List entries) are resolved
/// asynchronously on `glass-menu-host` so the GPUI UI thread never blocks on COM/file I/O.
pub(super) fn open_glass_menu_lazy<F>(anchor: MenuAnchor, look: MenuLook, build: F)
where
    F: FnOnce() -> (Vec<GlassRow>, Box<dyn FnOnce(usize) + Send>) + Send + 'static,
{
    enqueue_open_request(anchor, look, OpenPayload::Lazy(Box::new(build)));
}

fn enqueue_open_request(anchor: MenuAnchor, look: MenuLook, payload: OpenPayload) {
    let token = claim_menu_token();
    diag::trace("glass_menu", || {
        format!(
            "request token={token} bar_top={} fs_hidden={}",
            anchor.bar_top,
            crate::taskbar::fullscreen::is_fullscreen_hidden()
        )
    });
    let Some(host) = ensure_host_hwnd() else {
        diag::trace("glass_menu", || format!("token={token} host thread unavailable"));
        release_menu_token(token);
        return;
    };
    if let Ok(mut pending) = PENDING_OPEN.lock() {
        *pending = Some(OpenRequest {
            token,
            anchor,
            look,
            payload,
        });
    } else {
        release_menu_token(token);
        return;
    }
    unsafe {
        if PostMessageW(Some(host), WM_APP_OPEN_MENU, WPARAM(0), LPARAM(0)).is_err() {
            release_menu_token(token);
        }
    }
}

fn handle_open_request(req: OpenRequest) {
    // Tear down any prior input carrier without emitting a premature `LiquidClose` so
    // switching directly from Menu A -> Menu B stays steady during lazy Jump List load
    // and morphs continuously into Menu B.
    let superseded_gen = close_active_menu_for_handoff();
    match show_menu(req) {
        Ok(true) => {}
        Ok(false) => {
            if let Some(menu_gen) = superseded_gen {
                bridge::publish_close_if_gen(menu_gen);
            }
        }
        Err(err) => {
            if let Some(menu_gen) = superseded_gen {
                bridge::publish_close_if_gen(menu_gen);
            }
            diag::trace("glass_menu", || format!("show_menu error: {err:#}"));
            log::warn!("glass menu failed: {err:#}");
        }
    }
}

fn show_menu(req: OpenRequest) -> Result<bool> {
    let OpenRequest {
        token,
        anchor,
        look,
        payload,
    } = req;
    if !is_current_token(token) {
        release_menu_token(token);
        return Ok(false);
    }
    crate::taskbar::hover_tip::hide_now();

    let (rows, on_select) = match payload {
        OpenPayload::Ready { rows, on_select } => (rows, on_select),
        OpenPayload::Lazy(build) => build(),
    };
    if !rows.iter().any(|row| !row.separator && !row.header) || !is_current_token(token) {
        release_menu_token(token);
        return Ok(false);
    }

    let scale = anchor.scale.max(1.0);
    let work = work_area(&anchor);
    let max_menu_h = (anchor.bar_top - gap_px(scale) - work.top - (16.0 * scale).round() as i32)
        .max((160.0 * scale).round() as i32);
    let rows = trim_rows_to_height(rows, max_menu_h, scale, look.spacing);
    let measured = match measure(&rows, &look.fonts, scale, look.spacing) {
        Ok(m) => m,
        Err(err) => {
            release_menu_token(token);
            return Err(err);
        }
    };
    let content = place_menu(
        anchor.button,
        measured.width,
        measured.height,
        work,
        anchor.bar_top,
        gap_px(scale),
    );
    // The plate is the capture exclusion. Its pad is the shadow, including the
    // part that may rest on the bar, so the bar's lens does not bend that shadow.
    let pad = crate::theme::plate_outset_px(look.material, scale);
    let plate = inflate(content, pad);
    let corner = (look.corners.radius * scale)
        .round()
        .min(content.width() as f32 * 0.5)
        .min(content.height() as f32 * 0.5);
    let mut initial_cursor = POINT::default();
    let has_cursor = unsafe { GetCursorPos(&mut initial_cursor) }.is_ok();
    let last_cursor = if has_cursor {
        (initial_cursor.x, initial_cursor.y)
    } else {
        (i32::MIN, i32::MIN)
    };
    let pointer_inside = has_cursor
        && point_in_rect(
            last_cursor,
            (
                content.left,
                content.top,
                content.left + content.width().max(1),
                content.top + content.height().max(1),
            ),
        );
    let mut state = MenuState {
        rows,
        tops: measured.tops,
        row_h: measured.row_h,
        header_h: measured.header_h,
        sep_h: measured.sep_h,
        pad_x: measured.pad_x,
        icon_sz: measured.icon_sz,
        icon_gutter: measured.icon_gutter,
        width: content.width().max(1),
        height: content.height().max(1),
        origin_x: content.left,
        origin_y: content.top,
        scale,
        hot: None,
        rendered_hot: None,
        last_cursor,
        pointer_inside,
        callback: Some(on_select),
        seen_active: false,
        baseline_fg: 0,
        token,
        generation: 0,
        opened_at: Instant::now(),
        armed: false,
        dirty: true,
        content_pixels: Vec::new(),
        pixels: Vec::new(),
        material: look.material,
        fonts: look.fonts,
        corners: look.corners,
        spacing: look.spacing,
    };
    if pointer_inside {
        state.hot = row_hover(&state, last_cursor.1 - state.origin_y);
    }

    unsafe {
        if !is_current_token(token) {
            release_menu_token(token);
            return Ok(false);
        }
        let h_inst = match GetModuleHandleW(None).context("GetModuleHandleW") {
            Ok(h) => h,
            Err(err) => {
                release_menu_token(token);
                return Err(err);
            }
        };
        let hwnd = match CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            w!("LiquidGlassMenu"),
            w!(""),
            WS_POPUP,
            state.origin_x,
            state.origin_y,
            state.width,
            state.height,
            None,
            None,
            Some(h_inst.into()),
            None,
        )
        .context("CreateWindowExW glass menu")
        {
            Ok(h) => h,
            Err(err) => {
                release_menu_token(token);
                return Err(err);
            }
        };
        let raw_hwnd = hwnd.0 as isize;
        // Input-only invisible hit carrier: exclude from capture via affinity too so
        // it never affects WGC even before any list refresh (the visible menu is on
        // `LiquidGlassMenuPlate`, which stays `WDA_NONE` and visible to screenshots).
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        apply_hit_surface(hwnd, state.origin_x, state.origin_y, state.width, state.height);

        // Capture the prior foreground window before showing so focus-loss detection
        // stays accurate even when Windows foreground lock refuses activation.
        state.baseline_fg = GetForegroundWindow().0 as isize;

        let baseline_fg = state.baseline_fg;
        let rect = (
            state.origin_x,
            state.origin_y,
            state.origin_x + state.width,
            state.origin_y + state.height,
        );
        let width = state.width;
        let height = state.height;
        let corner_power = state.corners.power;
        let material = state.material;
        init_layered_pixels(&mut state);
        let initial_pixels = state.pixels.clone();

        // Publish into thread-local storage BEFORE `ShowWindow`/`SetForegroundWindow`
        // so synchronous `WM_ACTIVATE` notifications see the live menu state cleanly.
        CURRENT_MENU.with(|slot| {
            *slot.borrow_mut() = Some(ActiveMenu { hwnd, state });
        });

        // Show without activating first so `LiquidGlassMenu` is visible & topmost before
        // `GlassPlate` anchors beneath it.
        let _ = ShowWindow(hwnd, SW_SHOWNA);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );

        // Publish the new menu onto the shared `GlassPlate` FIRST so any active hover
        // preview stays live (`prev_opacity == 1.0`) and triggers a continuous liquid
        // morph, then dissolve preview thumbnails without sending a stale close signal.
        let generation = bridge::publish_open_with_overlay(
            PlateRequest {
                plate,
                content,
                corner_px: corner,
                corner_power,
                scale,
                content_hwnd: raw_hwnd,
                material,
                kind: bridge::PopupKind::Menu,
                anchor: Some(anchor.button),
            },
            width,
            height,
            initial_pixels,
        );
        crate::taskbar::preview::handoff_to_menu();

        // Publish `generation` and kick off deferred Jump List icon resolution BEFORE
        // `SetForegroundWindow` so icons load in parallel with activation and never block frame 0.
        let mut pending_icons: Vec<(usize, JumpIconSpec)> = Vec::new();
        CURRENT_MENU.with(|slot| {
            if let Some(active) = slot.borrow_mut().as_mut() {
                if active.hwnd == hwnd {
                    active.state.generation = generation;
                    for (idx, row) in active.state.rows.iter().enumerate() {
                        if let Some(MenuIcon::Pending(spec)) = row.icon.as_ref() {
                            pending_icons.push((idx, spec.clone()));
                        }
                    }
                }
            }
        });
        if !pending_icons.is_empty() {
            enqueue_icon_job(token, pending_icons);
        }

        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let set_fg_ret = SetForegroundWindow(hwnd).as_bool();
        let fg_after = GetForegroundWindow();
        let seen_active = fg_after == hwnd;
        CURRENT_MENU.with(|slot| {
            if let Some(active) = slot.borrow_mut().as_mut() {
                if active.hwnd == hwnd {
                    active.state.seen_active = seen_active;
                }
            }
        });
        diag::trace("glass_menu", || {
            format!(
                "shown token={token} gen={generation} hwnd={raw_hwnd:#x} rect=({},{},{},{}) fg_before={baseline_fg:#x} set_fg={set_fg_ret} fg_after={:#x} seen_active={seen_active}",
                rect.0,
                rect.1,
                rect.2,
                rect.3,
                fg_after.0 as isize,
            )
        });
        let _ = SetTimer(Some(hwnd), TIMER_TICK, 16, None);
    }
    Ok(true)
}

struct Measured {
    width: i32,
    height: i32,
    tops: Vec<i32>,
    row_h: i32,
    header_h: i32,
    sep_h: i32,
    pad_x: i32,
    icon_sz: i32,
    icon_gutter: i32,
}

fn row_height_for(row: &GlassRow, row_h: i32, header_h: i32, sep_h: i32) -> i32 {
    if row.separator {
        sep_h
    } else if row.header {
        header_h
    } else {
        row_h
    }
}

/// Keeps the bottom standard actions (after the final separator) intact while
/// trimming overflow Jump List rows if a tall menu would exceed screen height.
fn trim_rows_to_height(
    rows: Vec<GlassRow>,
    max_height: i32,
    scale: f32,
    spacing: MenuSpacing,
) -> Vec<GlassRow> {
    let pad_y = (spacing.pad_y * scale).round().max(1.0) as i32;
    let row_h = (spacing.row * scale).round().max(1.0) as i32;
    let header_h = (26.0 * scale).round().max(1.0) as i32;
    let sep_h = (spacing.separator * scale).round().max(1.0) as i32;

    let total_h = |list: &[GlassRow]| -> i32 {
        pad_y * 2
            + list
                .iter()
                .map(|r| row_height_for(r, row_h, header_h, sep_h))
                .sum::<i32>()
    };
    if total_h(&rows) <= max_height {
        return rows;
    }

    let Some(last_sep) = rows.iter().rposition(|r| r.separator) else {
        return rows;
    };
    let mut top_part = rows[..last_sep].to_vec();
    let tail_part = &rows[last_sep..];

    while !top_part.is_empty() && (total_h(&top_part) + total_h(tail_part) - pad_y * 2) > max_height
    {
        top_part.pop();
        // Drop any trailing orphan section header left behind after trimming its items.
        while top_part.last().is_some_and(|r| r.header || r.separator) {
            top_part.pop();
        }
    }

    if top_part.is_empty() {
        // Drop the leading separator when no Jump List items fit.
        tail_part[1..].to_vec()
    } else {
        top_part.extend_from_slice(tail_part);
        top_part
    }
}

fn measure(
    rows: &[GlassRow],
    fonts: &MenuFonts,
    scale: f32,
    spacing: MenuSpacing,
) -> Result<Measured> {
    let has_icons = rows.iter().any(|row| row.icon.is_some());
    let icon_sz = (16.0 * scale).round().max(1.0) as i32;
    let icon_gutter = if has_icons {
        icon_sz + (10.0 * scale).round().max(1.0) as i32
    } else {
        0
    };

    let mut max_text = 0i32;
    for row in rows {
        if row.separator {
            continue;
        }
        let (width, _) = text::text_size(&display_label(row), fonts, scale)?;
        let row_need = if row.header {
            width
        } else {
            width + icon_gutter
        };
        max_text = max_text.max(row_need);
    }
    let pad_x = (spacing.pad_x * scale).round().max(1.0) as i32;
    let pad_y = (spacing.pad_y * scale).round().max(1.0) as i32;
    let row_h = (spacing.row * scale).round().max(1.0) as i32;
    let header_h = (26.0 * scale).round().max(1.0) as i32;
    let sep_h = (spacing.separator * scale).round().max(1.0) as i32;
    let min_w = (if has_icons { 248.0 } else { 220.0 } * scale).round() as i32;
    let max_w = (if has_icons { 336.0 } else { 420.0 } * scale).round() as i32;
    let width = (max_text + pad_x * 2).clamp(min_w, max_w.max(min_w));
    let mut height = pad_y;
    let mut tops = Vec::with_capacity(rows.len());
    for row in rows {
        tops.push(height);
        height += row_height_for(row, row_h, header_h, sep_h);
    }
    height += pad_y;
    Ok(Measured {
        width,
        height: height.max(1),
        tops,
        row_h,
        header_h,
        sep_h,
        pad_x,
        icon_sz,
        icon_gutter,
    })
}

fn work_area(anchor: &MenuAnchor) -> PhysRect {
    let x = anchor.button.left + anchor.button.width() / 2;
    crate::win32::window::work_area_at(x, anchor.bar_top).unwrap_or(PhysRect {
        left: anchor.button.left - 4000,
        top: anchor.bar_top - 4000,
        right: anchor.button.right + 4000,
        bottom: anchor.bar_top.max(anchor.button.bottom),
    })
}

fn display_label(row: &GlassRow) -> String {
    if row.checked {
        format!("✓  {}", row.label)
    } else {
        row.label.clone()
    }
}

fn close_active_menu(reason: &str) {
    let _ = close_active_menu_inner(reason, true);
}

fn close_active_menu_for_handoff() -> Option<u64> {
    close_active_menu_inner("superseded", false)
}

fn close_active_menu_inner(reason: &str, publish_close: bool) -> Option<u64> {
    let active = CURRENT_MENU.with(|slot| slot.borrow_mut().take());
    let mut active = active?;
    let hwnd = active.hwnd;
    let menu_gen = active.state.generation;
    diag::trace("glass_menu", || {
        format!(
            "close token={} gen={} reason={reason} age_ms={} seen_active={}",
            active.state.token,
            menu_gen,
            active.state.opened_at.elapsed().as_millis(),
            active.state.seen_active
        )
    });
    if !publish_close {
        // Suppress `ActiveMenu::drop`'s close publication so the shared glass plate stays
        // steady during handoff and morphs directly into the incoming menu.
        active.state.generation = 0;
    }
    // Drop `ActiveMenu` before destroying the HWND so `bridge::publish_close_if_gen`
    // and `release_menu_token` run cleanly with no RefCell borrow held.
    drop(active);
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = KillTimer(Some(hwnd), TIMER_TICK);
            let _ = ShowWindow(hwnd, SW_HIDE);
            let _ = DestroyWindow(hwnd);
        }
    }
    (menu_gen != 0).then_some(menu_gen)
}

fn take_activation(state: &mut MenuState) -> Option<(usize, Box<dyn FnOnce(usize) + Send>)> {
    let index = state.hot?;
    let row = &state.rows[index];
    if row.separator || row.header || !row.enabled {
        return None;
    }
    let id = row.id;
    let callback = state.callback.take()?;
    Some((id, callback))
}

fn dispatch_menu_callback(id: usize, callback: Box<dyn FnOnce(usize) + Send>) {
    let _ = std::thread::Builder::new()
        .name("glass-menu-action".to_string())
        .spawn(move || callback(id));
}

fn move_hot(state: &mut MenuState, dir: i32) {
    let count = state.rows.len() as i32;
    if count == 0 {
        return;
    }
    let mut index = state
        .hot
        .map(|hot| hot as i32)
        .unwrap_or(if dir > 0 { -1 } else { count });
    for _ in 0..count {
        index = (index + dir).rem_euclid(count);
        let row = &state.rows[index as usize];
        if !row.separator && !row.header && row.enabled {
            state.hot = Some(index as usize);
            state.dirty = true;
            return;
        }
    }
}

fn hit_rows(state: &MenuState) -> Vec<HitRow> {
    state
        .rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let top = state.tops.get(index).copied().unwrap_or(0);
            let height = row_height_for(row, state.row_h, state.header_h, state.sep_h);
            HitRow {
                top,
                bottom: top + height,
                kind: if row.separator {
                    RowKind::Separator
                } else if row.header {
                    RowKind::Header
                } else {
                    RowKind::Item
                },
                enabled: row.enabled,
            }
        })
        .collect()
}

fn row_hover(state: &MenuState, y: i32) -> Option<usize> {
    hover_row(&hit_rows(state), y)
}

fn point_of(lparam: LPARAM) -> (i32, i32) {
    let packed = lparam.0 as u32;
    let x = packed as i16 as i32;
    let y = (packed >> 16) as i16 as i32;
    (x, y)
}

fn outside_pressed(state: &MenuState) -> bool {
    let left = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 };
    let right = unsafe { GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0 };
    if !left && !right {
        return false;
    }
    let mut cursor = POINT::default();
    if unsafe { GetCursorPos(&mut cursor) }.is_err() {
        return false;
    }
    let rect = RECT {
        left: state.origin_x,
        top: state.origin_y,
        right: state.origin_x + state.width,
        bottom: state.origin_y + state.height,
    };
    cursor.x < rect.left || cursor.x >= rect.right || cursor.y < rect.top || cursor.y >= rect.bottom
}

fn sync_overlay(state: &mut MenuState) {
    let expected = (state.width.max(1) as usize).saturating_mul(state.height.max(1) as usize);
    if state.content_pixels.len() != expected || state.pixels.len() != expected {
        init_layered_pixels(state);
        bridge::publish_overlay_for(
            state.generation,
            state.width,
            state.height,
            state.pixels.clone(),
        );
        return;
    }
    if !state.dirty && state.rendered_hot == state.hot {
        return;
    }
    let old_hot = state.rendered_hot;
    let new_hot = state.hot;
    let mut dirty_bands: Vec<(u32, u32)> = Vec::with_capacity(2);
    if old_hot != new_hot {
        if let Some(old) = old_hot {
            if let Some(band) = composite_row_band(state, old, false) {
                dirty_bands.push(band);
            }
        }
        if let Some(new) = new_hot {
            if let Some(band) = composite_row_band(state, new, true) {
                dirty_bands.push(band);
            }
        }
        state.rendered_hot = new_hot;
    }
    state.dirty = false;
    if !dirty_bands.is_empty() {
        publish_dirty_bands(state, &dirty_bands);
    }
}

fn publish_dirty_bands(state: &MenuState, bands: &[(u32, u32)]) {
    let w = state.width.max(1) as usize;
    let mut slices: Vec<(u32, u32, &[u32])> = Vec::with_capacity(bands.len());
    for &(y0, y1) in bands {
        if y0 >= y1 {
            continue;
        }
        let start = (y0 as usize).saturating_mul(w);
        let end = (y1 as usize).saturating_mul(w);
        if end <= state.pixels.len() {
            slices.push((y0, y1, &state.pixels[start..end]));
        }
    }
    if !slices.is_empty() {
        if !bridge::publish_overlay_bands(state.generation, state.width, state.height, &slices) {
            bridge::publish_overlay_for(
                state.generation,
                state.width,
                state.height,
                state.pixels.clone(),
            );
        }
    }
}

fn init_layered_pixels(state: &mut MenuState) {
    state.content_pixels = rasterize_static_content(state);
    state.pixels = state.content_pixels.clone();
    state.rendered_hot = state.hot;
    if let Some(hot) = state.hot {
        let _ = composite_row_band(state, hot, true);
    }
    state.dirty = false;
}

/// Computes the exact pixel bounds of a row's hover pill `(left, top, right, bottom)`.
fn hover_pill_bounds(state: &MenuState, row_idx: usize) -> Option<(i32, i32, i32, i32)> {
    let top = state.tops.get(row_idx).copied()?;
    let inset_x = (state.spacing.hover_inset_x * state.scale).round() as i32;
    let inset_y = (state.spacing.hover_inset_y * state.scale).round() as i32;
    Some((inset_x, top + inset_y, state.width - inset_x, top + state.row_h - inset_y))
}

/// Conservative vertical pixel band `[y0, y1)` enclosing both the row and its hover pill
/// (plus 2px AA safety margin) so restoring/compositing a row can never leave edge residue.
fn row_dirty_band(state: &MenuState, row_idx: usize) -> Option<(u32, u32)> {
    let top = state.tops.get(row_idx).copied()?;
    let (_, pill_top, _, pill_bottom) = hover_pill_bounds(state, row_idx)?;
    let pad = 2i32;
    let y0 = (top.min(pill_top) - pad).clamp(0, state.height.max(1)) as u32;
    let y1 = ((top + state.row_h).max(pill_bottom) + pad).clamp(0, state.height.max(1)) as u32;
    (y0 < y1).then_some((y0, y1))
}

#[cfg(test)]
fn draw_hover_pill_for_row(pixels: &mut [u32], state: &MenuState, row_idx: usize) {
    let Some((left, top, right, bottom)) = hover_pill_bounds(state, row_idx) else {
        return;
    };
    let corner_radius =
        hover_corner_radius(state.corners, state.spacing) * state.scale.max(1.0);
    fill_glass_pill(
        pixels,
        state.width.max(1),
        state.height.max(1),
        left,
        top,
        right,
        bottom,
        corner_radius,
        state.corners.power,
        state.material.hover_fill,
    );
}

/// Updates only `row_idx`'s horizontal band in `state.pixels` by restoring from
/// `state.content_pixels` (`with_pill = false`) or drawing the hover pill underneath
/// `state.content_pixels` (`with_pill = true`). Zero DirectWrite or Gaussian blur work.
fn composite_row_band(state: &mut MenuState, row_idx: usize, with_pill: bool) -> Option<(u32, u32)> {
    let (y0, y1) = row_dirty_band(state, row_idx)?;
    let w = state.width.max(1) as usize;
    let start = (y0 as usize).saturating_mul(w);
    let end = (y1 as usize).saturating_mul(w);
    if end > state.pixels.len() || end > state.content_pixels.len() {
        return None;
    }
    if !with_pill {
        state.pixels[start..end].copy_from_slice(&state.content_pixels[start..end]);
    } else {
        let pill = hover_pill_bounds(state, row_idx);
        let width = state.width.max(1);
        let height = state.height.max(1);
        let corner_radius =
            hover_corner_radius(state.corners, state.spacing) * state.scale.max(1.0);
        let corner_power = state.corners.power;
        let hover_fill = state.material.hover_fill;
        state.pixels[start..end].fill(0);
        if let Some((left, top, right, bottom)) = pill {
            fill_glass_pill(
                &mut state.pixels,
                width,
                height,
                left,
                top,
                right,
                bottom,
                corner_radius,
                corner_power,
                hover_fill,
            );
        }
        for i in start..end {
            let fg = state.content_pixels[i];
            if fg != 0 {
                state.pixels[i] = over_rounded(fg, state.pixels[i]);
            }
        }
    }
    Some((y0, y1))
}

/// Gives the input-only menu HWND a 1/255 premultiplied black layered surface so
/// it receives all mouse/keyboard hits across the menu rect while drawing zero
/// visible pixels (and zero bright halo even if a capture backend sees it).
unsafe fn apply_hit_surface(hwnd: HWND, x: i32, y: i32, width: i32, height: i32) {
    let width = width.max(1);
    let height = height.max(1);
    let len = (width * height) as usize;
    let hit_pixels = vec![0x0100_0000u32; len];
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let info = dib_info(width, height);
        let Ok(dib) = CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0)
        else {
            let _ = DeleteDC(mem);
            ReleaseDC(None, screen);
            return;
        };
        if !bits.is_null() {
            std::ptr::copy_nonoverlapping(hit_pixels.as_ptr(), bits as *mut u32, len);
        }
        let old = SelectObject(mem, dib.into());
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = UpdateLayeredWindow(
            hwnd,
            None,
            Some(&POINT { x, y }),
            Some(&SIZE {
                cx: width,
                cy: height,
            }),
            Some(mem),
            Some(&POINT { x: 0, y: 0 }),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
        let _ = SelectObject(mem, old);
        let _ = DeleteObject(dib.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
    }
}

fn dib_info(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [windows::Win32::Graphics::Gdi::RGBQUAD::default()],
    }
}

/// Renders the static menu foreground layer (separators + icons + text + Clear text shadow)
/// without the dynamic hover pill so pointer hover updates never rerun DirectWrite or blur.
fn rasterize_static_content(state: &MenuState) -> Vec<u32> {
    let width = state.width.max(1);
    let height = state.height.max(1);
    let mut pixels = vec![0u32; (width * height) as usize];
    rasterize_content_onto(&mut pixels, state);
    pixels
}

fn rasterize_content_onto(pixels: &mut [u32], state: &MenuState) {
    let width = state.width.max(1);
    let height = state.height.max(1);
    let sep = premultiply(state.material.separator);
    for (index, row) in state.rows.iter().enumerate() {
        if !row.separator {
            continue;
        }
        let Some(top) = state.tops.get(index).copied() else {
            continue;
        };
        let y = top + state.sep_h / 2;
        fill_rect(
            pixels,
            width,
            height,
            state.pad_x,
            y,
            width - state.pad_x,
            y + (state.scale).round().max(1.0) as i32,
            sep,
        );
    }

    // Draw bitmap icons directly onto `pixels` (full-color Jump List & app icons).
    let icon_sz = state.icon_sz.max(1);
    for (index, row) in state.rows.iter().enumerate() {
        if row.separator || row.header {
            continue;
        }
        let Some(top) = state.tops.get(index).copied() else {
            continue;
        };
        if let Some(MenuIcon::Bitmap(bmp)) = row.icon.as_ref() {
            let icon_y = top + (state.row_h - icon_sz) / 2;
            let opacity = if row.enabled { 1.0 } else { 0.55 };
            blit_icon_bilinear(
                pixels,
                width,
                height,
                bmp,
                state.pad_x,
                icon_y,
                icon_sz,
                icon_sz,
                opacity,
            );
        }
    }

    let line_h = text::text_size("Mg", &state.fonts, state.scale)
        .map(|(_, height)| height)
        .unwrap_or(state.row_h);
    let mut labels = Vec::new();
    let mut vector_icons: Vec<(i32, i32, MenuIcon, u32)> = Vec::new();
    for (index, row) in state.rows.iter().enumerate() {
        if row.separator {
            continue;
        }
        let Some(top) = state.tops.get(index).copied() else {
            continue;
        };
        if row.header {
            let max_w = (width - state.pad_x * 2).max(1);
            let text = fit_menu_label(&row.label, max_w, &state.fonts, state.scale);
            let y = top + (state.header_h - line_h).max(0) / 2;
            labels.push(LabelPaint {
                text,
                x: state.pad_x as f32,
                y: y as f32,
                color: state.material.text_secondary,
            });
            continue;
        }

        let color = if row.enabled {
            state.material.text
        } else {
            state.material.text_disabled
        };
        if let Some(icon) = row.icon.as_ref() {
            if !matches!(icon, MenuIcon::Bitmap(_) | MenuIcon::Pending(_)) {
                let icon_y = top + (state.row_h - icon_sz) / 2;
                vector_icons.push((state.pad_x, icon_y, icon.clone(), color));
            }
        }
        let text_x = state.pad_x + state.icon_gutter;
        let max_w = (width - state.pad_x - text_x).max(1);
        let text = fit_menu_label(&display_label(row), max_w, &state.fonts, state.scale);
        let y = top + (state.row_h - line_h).max(0) / 2;
        labels.push(LabelPaint {
            text,
            x: text_x as f32,
            y: y as f32,
            color,
        });
    }

    if state.material.text_shadow {
        let mut text_layer = vec![0u32; (width * height) as usize];
        for (ix, iy, icon, color) in &vector_icons {
            draw_vector_menu_icon(
                &mut text_layer,
                width,
                height,
                *ix,
                *iy,
                icon_sz,
                icon,
                *color,
                state.scale,
            );
        }
        if let Err(err) = text::paint_labels(
            &mut text_layer,
            width,
            height,
            &labels,
            &state.fonts,
            state.scale,
        ) {
            log::warn!("menu text failed: {err:#}");
        } else {
            crate::ui::text_shadow::composite_clear_text_layer_bgra(
                pixels,
                &text_layer,
                width as usize,
                height as usize,
                state.scale,
            );
        }
    } else {
        for (ix, iy, icon, color) in &vector_icons {
            draw_vector_menu_icon(
                pixels,
                width,
                height,
                *ix,
                *iy,
                icon_sz,
                icon,
                *color,
                state.scale,
            );
        }
        if let Err(err) = text::paint_labels(
            pixels,
            width,
            height,
            &labels,
            &state.fonts,
            state.scale,
        ) {
            log::warn!("menu text failed: {err:#}");
        }
    }
}

fn fit_menu_label(label: &str, max_px: i32, fonts: &MenuFonts, scale: f32) -> String {
    if let Ok((w, _)) = text::text_size(label, fonts, scale) {
        if w <= max_px {
            return label.to_string();
        }
    }
    let chars: Vec<char> = label.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect::<String>() + "…";
        let fits = text::text_size(&candidate, fonts, scale)
            .map(|(w, _)| w <= max_px)
            .unwrap_or(false);
        if fits {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        "…".to_string()
    } else {
        chars[..lo].iter().collect::<String>() + "…"
    }
}

#[allow(clippy::too_many_arguments)]
fn blit_icon_bilinear(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    icon: &PreviewIcon,
    dst_x: i32,
    dst_y: i32,
    dst_w: i32,
    dst_h: i32,
    opacity: f32,
) {
    let sw = icon.width as i32;
    let sh = icon.height as i32;
    if sw <= 0 || sh <= 0 || dst_w <= 0 || dst_h <= 0 {
        return;
    }
    if icon.bgra.len() < (sw as usize) * (sh as usize) * 4 {
        return;
    }
    let l = dst_x.max(0);
    let t = dst_y.max(0);
    let r = (dst_x + dst_w).min(width);
    let b = (dst_y + dst_h).min(height);

    let sample = |ix: i32, iy: i32| -> [f32; 4] {
        let cx = ix.clamp(0, sw - 1) as usize;
        let cy = iy.clamp(0, sh - 1) as usize;
        let off = (cy * sw as usize + cx) * 4;
        let sb = icon.bgra[off] as f32;
        let sg = icon.bgra[off + 1] as f32;
        let sr = icon.bgra[off + 2] as f32;
        let sa = icon.bgra[off + 3] as f32 / 255.0;
        [sr * sa, sg * sa, sb * sa, sa]
    };

    for y in t..b {
        let v = ((y - dst_y) as f32 + 0.5) * (sh as f32 / dst_h as f32) - 0.5;
        let y0 = v.floor() as i32;
        let fy = v - y0 as f32;
        for x in l..r {
            let u = ((x - dst_x) as f32 + 0.5) * (sw as f32 / dst_w as f32) - 0.5;
            let x0 = u.floor() as i32;
            let fx = u - x0 as f32;

            let p00 = sample(x0, y0);
            let p10 = sample(x0 + 1, y0);
            let p01 = sample(x0, y0 + 1);
            let p11 = sample(x0 + 1, y0 + 1);

            let mut out = [0.0f32; 4];
            for c in 0..4 {
                let top = p00[c] + (p10[c] - p00[c]) * fx;
                let bot = p01[c] + (p11[c] - p01[c]) * fx;
                out[c] = (top + (bot - top) * fy) * opacity;
            }
            let a = (out[3] * 255.0).round().clamp(0.0, 255.0) as u32;
            if a == 0 {
                continue;
            }
            let pr = out[0].round().clamp(0.0, 255.0) as u32;
            let pg = out[1].round().clamp(0.0, 255.0) as u32;
            let pb = out[2].round().clamp(0.0, 255.0) as u32;
            let src = pb | (pg << 8) | (pr << 16) | (a << 24);
            let idx = (y * width + x) as usize;
            pixels[idx] = over(src, pixels[idx]);
        }
    }
}

#[inline]
fn sd_seg(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let pa = [p[0] - a[0], p[1] - a[1]];
    let ba = [b[0] - a[0], b[1] - a[1]];
    let denom = ba[0] * ba[0] + ba[1] * ba[1];
    let h = if denom > 1e-6 {
        ((pa[0] * ba[0] + pa[1] * ba[1]) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = pa[0] - ba[0] * h;
    let dy = pa[1] - ba[1] * h;
    (dx * dx + dy * dy).sqrt()
}

/// Renders crisp anti-aliased Fluent-style monochrome action icons (Pin, Unpin, Close, etc.).
#[allow(clippy::too_many_arguments)]
fn draw_vector_menu_icon(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    x0: i32,
    y0: i32,
    size: i32,
    icon: &MenuIcon,
    color_rgba: u32,
    scale: f32,
) {
    let cr = ((color_rgba >> 24) & 0xff) as f32;
    let cg = ((color_rgba >> 16) & 0xff) as f32;
    let cb = ((color_rgba >> 8) & 0xff) as f32;
    let base_a = (color_rgba & 0xff) as f32 / 255.0;
    let cx = x0 as f32 + size as f32 * 0.5;
    let cy = y0 as f32 + size as f32 * 0.5;
    let s = size as f32;
    let stroke = (0.65 * scale).max(0.65);

    let l = (x0 - 1).max(0);
    let t = (y0 - 1).max(0);
    let r = (x0 + size + 1).min(width);
    let b = (y0 + size + 1).min(height);

    for y in t..b {
        let py = (y as f32 + 0.5 - cy) / s;
        for x in l..r {
            let px = (x as f32 + 0.5 - cx) / s;
            let p = [px, py];
            let d_norm = match icon {
                MenuIcon::Close => {
                    let a = 0.28;
                    sd_seg(p, [-a, -a], [a, a]).min(sd_seg(p, [a, -a], [-a, a]))
                }
                MenuIcon::Minimize => sd_seg(p, [-0.28, 0.04], [0.28, 0.04]),
                MenuIcon::Maximize => {
                    let a = 0.28;
                    sd_seg(p, [-a, -a], [a, -a])
                        .min(sd_seg(p, [a, -a], [a, a]))
                        .min(sd_seg(p, [a, a], [-a, a]))
                        .min(sd_seg(p, [-a, a], [-a, -a]))
                }
                MenuIcon::Restore => {
                    let b1 = sd_seg(p, [-0.30, -0.14], [0.14, -0.14])
                        .min(sd_seg(p, [0.14, -0.14], [0.14, 0.30]))
                        .min(sd_seg(p, [0.14, 0.30], [-0.30, 0.30]))
                        .min(sd_seg(p, [-0.30, 0.30], [-0.30, -0.14]));
                    let b2 = sd_seg(p, [-0.12, -0.30], [0.30, -0.30])
                        .min(sd_seg(p, [0.30, -0.30], [0.30, 0.12]));
                    b1.min(b2)
                }
                MenuIcon::Pin => {
                    // Angled thumbtack: head + angled body + needle pointing bottom-left.
                    let head = sd_seg(p, [0.02, -0.34], [0.34, -0.02]);
                    let neck1 = sd_seg(p, [0.06, -0.26], [-0.14, -0.04]);
                    let neck2 = sd_seg(p, [0.26, -0.06], [0.04, 0.14]);
                    let collar = sd_seg(p, [-0.22, -0.10], [0.10, 0.22]);
                    let needle = sd_seg(p, [-0.06, 0.06], [-0.32, 0.32]);
                    head.min(neck1).min(neck2).min(collar).min(needle)
                }
                MenuIcon::Unpin => {
                    let head = sd_seg(p, [0.02, -0.34], [0.34, -0.02]);
                    let neck1 = sd_seg(p, [0.06, -0.26], [-0.14, -0.04]);
                    let neck2 = sd_seg(p, [0.26, -0.06], [0.04, 0.14]);
                    let collar = sd_seg(p, [-0.22, -0.10], [0.10, 0.22]);
                    let needle = sd_seg(p, [-0.06, 0.06], [-0.32, 0.32]);
                    let slash = sd_seg(p, [-0.34, -0.34], [0.34, 0.34]);
                    head.min(neck1).min(neck2).min(collar).min(needle).min(slash)
                }
                MenuIcon::Bitmap(_) | MenuIcon::Pending(_) => 10.0,
            };
            let d_px = d_norm * s - stroke;
            let cov = (0.5 - d_px).clamp(0.0, 1.0);
            if cov <= 0.001 {
                continue;
            }
            let alpha = base_a * cov;
            let a = (alpha * 255.0).round().clamp(0.0, 255.0) as u32;
            if a == 0 {
                continue;
            }
            let pr = (cr * alpha).round().clamp(0.0, 255.0) as u32;
            let pg = (cg * alpha).round().clamp(0.0, 255.0) as u32;
            let pb = (cb * alpha).round().clamp(0.0, 255.0) as u32;
            let src = pb | (pg << 8) | (pr << 16) | (a << 24);
            let idx = (y * width + x) as usize;
            pixels[idx] = over(src, pixels[idx]);
        }
    }
}

fn premultiply(rgba: u32) -> u32 {
    let r = (rgba >> 24) & 0xff;
    let g = (rgba >> 16) & 0xff;
    let b = (rgba >> 8) & 0xff;
    let a = rgba & 0xff;
    let b = b * a / 255;
    let g = g * a / 255;
    let r = r * a / 255;
    b | (g << 8) | (r << 16) | (a << 24)
}

fn over(src: u32, dst: u32) -> u32 {
    let sa = src >> 24;
    let inv = 255 - sa;
    let channel = |src_c: u32, dst_c: u32| src_c + dst_c * inv / 255;
    let b = channel(src & 0xff, dst & 0xff);
    let g = channel((src >> 8) & 0xff, (dst >> 8) & 0xff);
    let r = channel((src >> 16) & 0xff, (dst >> 16) & 0xff);
    let a = sa + ((dst >> 24) * inv / 255);
    b | (g << 8) | (r << 16) | (a << 24)
}

#[inline]
fn over_rounded(src: u32, dst: u32) -> u32 {
    let sa = src >> 24;
    let inv = 255 - sa;
    let b = ((src & 0xff) + ((dst & 0xff) * inv + 127) / 255).min(255);
    let g = (((src >> 8) & 0xff) + (((dst >> 8) & 0xff) * inv + 127) / 255).min(255);
    let r = (((src >> 16) & 0xff) + (((dst >> 16) & 0xff) * inv + 127) / 255).min(255);
    let a = (sa + ((dst >> 24) * inv + 127) / 255).min(255);
    b | (g << 8) | (r << 16) | (a << 24)
}

fn fill_rect(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    l: i32,
    t: i32,
    r: i32,
    b: i32,
    color: u32,
) {
    let l = l.max(0);
    let t = t.max(0);
    let r = r.min(width);
    let b = b.min(height);
    for y in t..b {
        for x in l..r {
            let dst = pixels[(y * width + x) as usize];
            pixels[(y * width + x) as usize] = over(color, dst);
        }
    }
}

/// Inner hover corner radius concentric with the menu's outer squircle.
fn hover_corner_radius(corners: CornerShape, spacing: MenuSpacing) -> f32 {
    let inset = spacing.hover_inset_x.max(spacing.pad_y + spacing.hover_inset_y);
    (corners.radius - inset).max(6.0)
}

fn sd_squircle_raw(p: [f32; 2], b: [f32; 2], r: f32, n: f32) -> f32 {
    let q = [p[0].abs() - b[0] + r, p[1].abs() - b[1] + r];
    let qp = [q[0].max(0.0), q[1].max(0.0)];
    let p_exp = n.clamp(2.0, 6.0);
    let sum = qp[0].powf(p_exp) + qp[1].powf(p_exp);
    let corner = if sum > 0.0 {
        sum.powf(1.0 / p_exp)
    } else {
        0.0
    };
    q[0].max(q[1]).min(0.0) + corner - r
}

fn sd_squircle_box(p: [f32; 2], b: [f32; 2], r: f32, n: f32) -> f32 {
    let d = sd_squircle_raw(p, b, r, n);
    let eps = 0.5;
    let gx =
        sd_squircle_raw([p[0] + eps, p[1]], b, r, n) - sd_squircle_raw([p[0] - eps, p[1]], b, r, n);
    let gy =
        sd_squircle_raw([p[0], p[1] + eps], b, r, n) - sd_squircle_raw([p[0], p[1] - eps], b, r, n);
    let g_len = (gx * gx + gy * gy).sqrt();
    if g_len > 1e-4 { d / g_len.max(0.5) } else { d }
}

/// Smooth anti-aliased borderless squircle highlight matching the menu's corner curve.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn fill_glass_pill(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    corner_radius: f32,
    corner_power: f32,
    fill_rgba: u32,
) {
    let l = left.max(0);
    let t = top.max(0);
    let r = right.min(width);
    let b = bottom.min(height);
    if r <= l || b <= t {
        return;
    }
    let lf = left as f32;
    let tf = top as f32;
    let rf = right as f32;
    let bf = bottom as f32;
    let half_x = (rf - lf) * 0.5;
    let half_y = (bf - tf) * 0.5;
    let cx = (lf + rf) * 0.5;
    let cy = (tf + bf) * 0.5;
    let radius = corner_radius.clamp(0.0, half_x.min(half_y));
    let cr = ((fill_rgba >> 24) & 0xff) as f32;
    let cg = ((fill_rgba >> 16) & 0xff) as f32;
    let cb = ((fill_rgba >> 8) & 0xff) as f32;
    let base_alpha = (fill_rgba & 0xff) as f32 / 255.0;

    for y in t..b {
        let py = y as f32 + 0.5;
        for x in l..r {
            let px = x as f32 + 0.5;
            let d = sd_squircle_box([px - cx, py - cy], [half_x, half_y], radius, corner_power);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov <= 0.001 {
                continue;
            }
            let alpha = base_alpha * cov;
            let a = (alpha * 255.0).round() as u32;
            if a == 0 {
                continue;
            }
            // Premultiplied BGRA borderless translucent highlight.
            let pr = (cr * alpha).round().min(255.0) as u32;
            let pg = (cg * alpha).round().min(255.0) as u32;
            let pb = (cb * alpha).round().min(255.0) as u32;
            let src = pb | (pg << 8) | (pr << 16) | (a << 24);
            let dst = pixels[(y * width + x) as usize];
            pixels[(y * width + x) as usize] = over(src, dst);
        }
    }
}

fn set_hover(state: &mut MenuState, next: Option<usize>) {
    if state.hot == next {
        return;
    }
    state.hot = next;
    state.dirty = true;
    sync_overlay(state);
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

fn point_in_rect((x, y): (i32, i32), (left, top, right, bottom): (i32, i32, i32, i32)) -> bool {
    x >= left && x < right && y >= top && y < bottom
}

/// Coordinates pointer hover with keyboard `Up`/`Down` selection.
///
/// Returns `Some(next_hot)` only when the pointer actually moved inside the menu
/// or left the menu after having been inside. Stationary pointers (or pointer
/// jitter outside the menu) return `None` so keyboard selection is never wiped
/// by the 16ms `WM_TIMER` tick or synthetic `WM_MOUSEMOVE` messages.
fn update_pointer_hover(
    last_cursor: &mut (i32, i32),
    pointer_inside: &mut bool,
    cursor: (i32, i32),
    rect: (i32, i32, i32, i32),
    row_at_y: impl FnOnce(i32) -> Option<usize>,
) -> Option<Option<usize>> {
    if cursor == *last_cursor {
        return None;
    }
    *last_cursor = cursor;
    let inside = point_in_rect(cursor, rect);
    if inside {
        *pointer_inside = true;
        Some(row_at_y(cursor.1 - rect.1))
    } else if *pointer_inside {
        *pointer_inside = false;
        Some(None)
    } else {
        None
    }
}

fn refresh_hover_from_cursor(hwnd: HWND, state: &mut MenuState) {
    let mut cursor = POINT::default();
    if unsafe { GetCursorPos(&mut cursor) }.is_err() {
        return;
    }
    let rect = (
        state.origin_x,
        state.origin_y,
        state.origin_x + state.width,
        state.origin_y + state.height,
    );
    let mut last_cursor = state.last_cursor;
    let mut pointer_inside = state.pointer_inside;
    let next = update_pointer_hover(
        &mut last_cursor,
        &mut pointer_inside,
        (cursor.x, cursor.y),
        rect,
        |_| {
            let mut client = cursor;
            unsafe {
                let _ = ScreenToClient(hwnd, &mut client);
            }
            row_hover(state, client.y)
        },
    );
    state.last_cursor = last_cursor;
    state.pointer_inside = pointer_inside;
    if let Some(next_hot) = next {
        set_hover(state, next_hot);
    }
}

enum WndAction {
    None,
    Close(String),
    Activate(usize, Box<dyn FnOnce(usize) + Send>),
}

unsafe extern "system" fn menu_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_DESTROY {
        return LRESULT(0);
    }
    if msg == WM_SETCURSOR && ((lparam.0 & 0xffff) as u32) == HTCLIENT {
        unsafe {
            if let Ok(arrow) = LoadCursorW(None, IDC_ARROW) {
                SetCursor(Some(arrow));
            }
        }
        return LRESULT(1);
    }
    let mut handled = true;
    let action = CURRENT_MENU.with(|slot| {
        let Ok(mut borrow) = slot.try_borrow_mut() else {
            handled = false;
            return WndAction::None;
        };
        let Some(active) = borrow.as_mut() else {
            handled = false;
            return WndAction::None;
        };
        if active.hwnd != hwnd {
            handled = false;
            return WndAction::None;
        }
        let state = &mut active.state;
        match msg {
            WM_MOUSEMOVE => {
                track_leave(hwnd);
                // Coalesce bursts of queued pointer moves so rapid sweeps only paint the latest row.
                let mut queued = MSG::default();
                let has_newer_move = unsafe {
                    PeekMessageW(&mut queued, Some(hwnd), WM_MOUSEMOVE, WM_MOUSEMOVE, PM_NOREMOVE)
                        .as_bool()
                };
                if !has_newer_move {
                    refresh_hover_from_cursor(hwnd, state);
                }
                WndAction::None
            }
            WM_MOUSELEAVE => {
                if state.pointer_inside {
                    state.pointer_inside = false;
                    set_hover(state, None);
                }
                WndAction::None
            }
            WM_LBUTTONUP | WM_RBUTTONUP => {
                let (_, y) = point_of(lparam);
                let next = row_hover(state, y);
                set_hover(state, next);
                if next.is_some() {
                    if let Some((id, cb)) = take_activation(state) {
                        return WndAction::Activate(id, cb);
                    }
                }
                WndAction::None
            }
            WM_KEYDOWN => match wparam.0 as u16 {
                value if value == VK_ESCAPE.0 => WndAction::Close("esc".to_string()),
                value if value == VK_UP.0 => {
                    move_hot(state, -1);
                    sync_overlay(state);
                    WndAction::None
                }
                value if value == VK_DOWN.0 => {
                    move_hot(state, 1);
                    sync_overlay(state);
                    WndAction::None
                }
                value if value == VK_RETURN.0 => match take_activation(state) {
                    Some((id, cb)) => WndAction::Activate(id, cb),
                    None => WndAction::None,
                },
                _ => WndAction::None,
            },
            WM_ACTIVATE => {
                let active_flag = (wparam.0 & 0xffff) as u16;
                if active_flag == WA_INACTIVE as u16 {
                    if state.seen_active && state.opened_at.elapsed().as_millis() > 150 {
                        return WndAction::Close("wm_activate_inactive".to_string());
                    }
                } else if unsafe { GetForegroundWindow() } == hwnd {
                    state.seen_active = true;
                }
                WndAction::None
            }
            WM_CLOSE => WndAction::Close("wm_close".to_string()),
            WM_TIMER => {
                if !is_current_token(state.token) {
                    return WndAction::Close("superseded".to_string());
                }
                if crate::taskbar::fullscreen::is_fullscreen_hidden() {
                    return WndAction::Close("fullscreen".to_string());
                }
                if state.generation != 0 && bridge::is_closing_for(state.generation) {
                    return WndAction::Close("bridge_closing".to_string());
                }
                let left = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 };
                let right = unsafe { GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0 };
                if !state.armed {
                    if !left && !right {
                        state.armed = true;
                    }
                } else if outside_pressed(state) {
                    return WndAction::Close("outside_pressed".to_string());
                }
                if !state.seen_active && unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) < 0 } {
                    return WndAction::Close("esc_unfocused".to_string());
                }
                if state.opened_at.elapsed().as_millis() > 200 {
                    let fg = unsafe { GetForegroundWindow() };
                    let fg_raw = fg.0 as isize;
                    let lost_focus = if state.seen_active {
                        fg_raw != 0 && fg != hwnd
                    } else {
                        fg_raw != 0 && fg_raw != hwnd.0 as isize && fg_raw != state.baseline_fg
                    };
                    if lost_focus {
                        return WndAction::Close(format!(
                            "lost_focus(fg={fg_raw:#x},base={:#x})",
                            state.baseline_fg
                        ));
                    }
                }
                if !crate::win32::window::has_topmost_style(hwnd) {
                    unsafe {
                        let _ = SetWindowPos(
                            hwnd,
                            Some(HWND_TOPMOST),
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                }
                refresh_hover_from_cursor(hwnd, state);
                WndAction::None
            }
            _ => {
                handled = false;
                WndAction::None
            }
        }
    });

    match action {
        WndAction::None => {
            if handled {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WndAction::Close(reason) => {
            close_active_menu(&reason);
            LRESULT(0)
        }
        WndAction::Activate(id, callback) => {
            close_active_menu("activate_row");
            dispatch_menu_callback(id, callback);
            LRESULT(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stationary_or_outside_pointer_preserves_keyboard_selection() {
        let rect = (100, 200, 320, 360);
        let mut last = (150, 400); // below the menu (on the taskbar tab)
        let mut inside = false;

        // Timer poll while pointer hasn't moved outside must not clear keyboard hot row.
        assert_eq!(
            update_pointer_hover(&mut last, &mut inside, (150, 400), rect, |_| Some(0)),
            None
        );
        assert!(!inside);

        // Minor pointer jitter while staying outside must also preserve keyboard hot row.
        assert_eq!(
            update_pointer_hover(&mut last, &mut inside, (151, 400), rect, |_| Some(0)),
            None
        );
        assert!(!inside);

        // Moving pointer inside takes over hover cleanly.
        assert_eq!(
            update_pointer_hover(&mut last, &mut inside, (160, 240), rect, |y| {
                Some((y / 32) as usize)
            }),
            Some(Some(1))
        );
        assert!(inside);

        // Stationary pointer inside (after user presses Down/Up) must NOT snap back.
        assert_eq!(
            update_pointer_hover(&mut last, &mut inside, (160, 240), rect, |_| Some(1)),
            None
        );
        assert!(inside);

        // Leaving the menu clears hover once.
        assert_eq!(
            update_pointer_hover(&mut last, &mut inside, (160, 400), rect, |_| Some(0)),
            Some(None)
        );
        assert!(!inside);

        // Continuing outside after leaving preserves any subsequent keyboard selection.
        assert_eq!(
            update_pointer_hover(&mut last, &mut inside, (165, 405), rect, |_| Some(0)),
            None
        );
    }

    #[test]
    fn hover_highlight_is_borderless_and_concentric_with_menu_corners() {
        let corners = crate::theme::menu_corners();
        let spacing = crate::theme::menu_spacing();
        let radius = hover_corner_radius(corners, spacing);
        let pill_half_h = (spacing.row - spacing.hover_inset_y * 2.0) * 0.5;
        assert!(radius < pill_half_h);
        assert!((radius - 10.0).abs() < 1e-4);

        let w = 160;
        let h = 40;
        let mut pixels = vec![0u32; (w * h) as usize];
        fill_glass_pill(
            &mut pixels,
            w,
            h,
            8,
            5,
            152,
            35,
            radius,
            corners.power,
            0xffffff24,
        );

        let center_a = pixels[(20 * w + 80) as usize] >> 24;
        assert!(center_a > 0);
        // Borderless fill: no pixel along the perimeter may be brighter than the center fill.
        for px in &pixels {
            assert!((px >> 24) <= center_a);
        }
    }

    #[test]
    fn pending_and_bitmap_icons_produce_identical_menu_geometry() {
        let fonts = crate::ui::typography::menu_fonts(crate::config::UiFontPreset::Auto, 400);
        let spacing = crate::theme::menu_spacing();
        let pending_rows = vec![
            GlassRow::header("最近"),
            GlassRow::item_with_icon(
                0,
                "Ubuntu.vmx",
                true,
                false,
                Some(MenuIcon::Pending(JumpIconSpec::Path {
                    path: r"E:\VMs\Ubuntu.vmx".to_string(),
                    is_dir: Some(false),
                })),
            ),
            GlassRow::separator(),
            GlassRow::item_with_icon(1, "关闭窗口", true, false, Some(MenuIcon::Close)),
        ];
        let dummy_bmp = PreviewIcon {
            width: 16,
            height: 16,
            bgra: std::sync::Arc::new(vec![255u8; 16 * 16 * 4]),
        };
        let resolved_rows = vec![
            GlassRow::header("最近"),
            GlassRow::item_with_icon(0, "Ubuntu.vmx", true, false, Some(MenuIcon::Bitmap(dummy_bmp))),
            GlassRow::separator(),
            GlassRow::item_with_icon(1, "关闭窗口", true, false, Some(MenuIcon::Close)),
        ];
        let m_pending = measure(&pending_rows, &fonts, 1.5, spacing).expect("measure pending");
        let m_resolved = measure(&resolved_rows, &fonts, 1.5, spacing).expect("measure resolved");
        assert_eq!(m_pending.width, m_resolved.width);
        assert_eq!(m_pending.height, m_resolved.height);
        assert_eq!(m_pending.icon_gutter, m_resolved.icon_gutter);
        assert_eq!(m_pending.tops, m_resolved.tops);
    }

    #[test]
    fn layered_hover_composite_matches_single_pass_within_1_lsb_and_leaves_no_residue() {
        let fonts = crate::ui::typography::menu_fonts(crate::config::UiFontPreset::Auto, 400);
        let spacing = crate::theme::menu_spacing();
        let corners = crate::theme::menu_corners();
        let material = crate::theme::menu_material(crate::theme::GlassThemeKind::Clear);
        assert!(material.text_shadow, "LightClear must exercise Clear Gaussian text shadow");

        let bmp = PreviewIcon {
            width: 16,
            height: 16,
            bgra: std::sync::Arc::new(
                (0..16 * 16)
                    .flat_map(|i| [(i % 255) as u8, 180, 90, 220])
                    .collect(),
            ),
        };
        let rows = vec![
            GlassRow::header("常用"),
            GlassRow::item_with_icon(0, "下载 Downloads", true, false, Some(MenuIcon::Bitmap(bmp))),
            GlassRow::item_with_icon(1, "文件资源管理器", true, false, Some(MenuIcon::Pin)),
            GlassRow::separator(),
            GlassRow::item_with_icon(2, "关闭窗口", true, false, Some(MenuIcon::Close)),
        ];
        let scale = 1.5f32;
        let measured = measure(&rows, &fonts, scale, spacing).expect("measure menu");
        let mut state = MenuState {
            rows,
            tops: measured.tops,
            row_h: measured.row_h,
            header_h: measured.header_h,
            sep_h: measured.sep_h,
            pad_x: measured.pad_x,
            icon_sz: measured.icon_sz,
            icon_gutter: measured.icon_gutter,
            width: measured.width,
            height: measured.height,
            origin_x: 0,
            origin_y: 0,
            scale,
            hot: Some(1),
            rendered_hot: None,
            last_cursor: (0, 0),
            pointer_inside: true,
            callback: None,
            seen_active: true,
            baseline_fg: 0,
            token: 0,
            generation: 0,
            opened_at: Instant::now(),
            armed: true,
            dirty: true,
            content_pixels: Vec::new(),
            pixels: Vec::new(),
            material,
            fonts,
            corners,
            spacing,
        };

        // Reference: single-pass full rasterize (hover pill first, then icons + text + shadow).
        let mut reference = vec![0u32; (state.width * state.height) as usize];
        draw_hover_pill_for_row(&mut reference, &state, 1);
        rasterize_content_onto(&mut reference, &state);

        // Layered: static content layer + per-row hover pill composite.
        init_layered_pixels(&mut state);
        assert_eq!(state.pixels.len(), reference.len());

        let mut max_channel_diff = 0i32;
        for (&a, &b) in state.pixels.iter().zip(reference.iter()) {
            for shift in [0, 8, 16, 24] {
                let da = ((a >> shift) & 0xff) as i32;
                let db = ((b >> shift) & 0xff) as i32;
                max_channel_diff = max_channel_diff.max((da - db).abs());
            }
        }
        assert!(
            max_channel_diff <= 1,
            "layered hover composite diverged from single-pass by {max_channel_diff} LSB (expected <= 1)"
        );

        // Sweep hover Row 1 -> Row 2 -> None and verify zero residual pixels anywhere.
        let _ = composite_row_band(&mut state, 1, false);
        let _ = composite_row_band(&mut state, 2, true);
        let mut ref_row2 = vec![0u32; (state.width * state.height) as usize];
        draw_hover_pill_for_row(&mut ref_row2, &state, 2);
        rasterize_content_onto(&mut ref_row2, &state);
        for (&a, &b) in state.pixels.iter().zip(ref_row2.iter()) {
            for shift in [0, 8, 16, 24] {
                let diff = (((a >> shift) & 0xff) as i32 - ((b >> shift) & 0xff) as i32).abs();
                assert!(diff <= 1, "row 1 -> row 2 transition left diff={diff} > 1");
            }
        }

        let _ = composite_row_band(&mut state, 2, false);
        assert_eq!(
            state.pixels, state.content_pixels,
            "unhovering must restore exact static content_pixels with zero residue"
        );
    }
}

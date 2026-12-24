//! Persistent `glass-menu-host` Win32 message thread and invisible input/focus carrier
//! for Liquid Glass popup menus.

use std::cell::{Cell, RefCell};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use anyhow::{Context, Result};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::ScreenToClient,
        System::LibraryLoader::GetModuleHandleW,
        UI::Input::KeyboardAndMouse::{
            GetAsyncKeyState, VK_DOWN, VK_ESCAPE, VK_LBUTTON, VK_LEFT, VK_RBUTTON, VK_RETURN,
            VK_RIGHT, VK_UP,
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DispatchMessageW, GetCursorPos, GetForegroundWindow,
            GetMessageW, HTCLIENT, HWND_MESSAGE, HWND_TOPMOST, IDC_ARROW, IsWindow, KillTimer,
            LoadCursorW, MA_NOACTIVATE, MSG, PM_NOREMOVE, PeekMessageW, PostMessageW,
            RegisterClassW, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetCursor,
            SetTimer, SetWindowDisplayAffinity, SetWindowPos, ShowWindow, TranslateMessage,
            WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONUP,
            WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER, WNDCLASSW,
            WINDOW_EX_STYLE, WINDOW_STYLE, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
            WS_EX_TOPMOST, WS_POPUP,
        },
    },
    core::w,
};

use super::icon_worker::{
    WM_APP_MENU_ICONS, apply_icon_updates, enqueue_icon_job, take_pending_icon_updates,
};
use super::model::{
    GlassRow, MenuIcon, MenuState, measure, move_hot, point_in_rect, row_hover, take_activation,
    trim_rows_to_height, update_pointer_hover,
};
use super::popup::{claim_menu_token, is_current_token, release_menu_token};
use super::render::{init_layered_pixels, set_hover, sync_overlay};
use crate::diag;
use crate::glass::bridge::{self, PlateRequest};
use crate::layout::PhysRect;
use crate::taskbar::jumplist::JumpIconSpec;
use crate::taskbar::popup::{
    hit_window::{apply_hit_surface, point_of, track_leave},
    place::{MenuAnchor, gap_px, inflate, place_menu},
    text,
};
use crate::theme::MenuLook;

const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_APP_OPEN_MENU: u32 = WM_APP + 0x21;
const TIMER_TICK: usize = 1;
const TIMER_SUBMENU: usize = 2;
const SUBMENU_HOVER_DELAY_MS: u32 = 120;
const SUBMENU_GAP_LOGICAL: f32 = 6.0;

static HOST_HWND: OnceLock<isize> = OnceLock::new();
static PENDING_OPEN: Mutex<Option<OpenRequest>> = Mutex::new(None);
static SECONDARY_MENU_RECT: Mutex<Option<PhysRect>> = Mutex::new(None);

fn set_secondary_rect(rect: Option<PhysRect>) {
    if let Ok(mut guard) = SECONDARY_MENU_RECT.lock() {
        *guard = rect;
    }
}

/// Returns the screen rect of a menu currently displayed on `PlateSlot::Secondary`
/// (e.g. ShanGui's tray context menu attached to an open `^` tray overflow panel).
pub(crate) fn active_secondary_rect() -> Option<PhysRect> {
    SECONDARY_MENU_RECT.lock().ok().and_then(|guard| *guard)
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
    owns_token: bool,
    plate_slot: bridge::PlateSlot,
    anchor: MenuAnchor,
    look: MenuLook,
    payload: OpenPayload,
}

struct ActiveSubmenu {
    parent_row: usize,
    hwnd: HWND,
    state: MenuState,
}

impl Drop for ActiveSubmenu {
    fn drop(&mut self) {
        if self.state.generation != 0 {
            bridge::publish_close_if_gen_in(bridge::PlateSlot::Secondary, self.state.generation);
        }
    }
}

struct ActiveMenu {
    hwnd: HWND,
    owns_token: bool,
    state: MenuState,
    work_area: PhysRect,
    pending_sub_row: Option<usize>,
    sub: Option<ActiveSubmenu>,
}

impl Drop for ActiveMenu {
    fn drop(&mut self) {
        self.sub = None;
        if self.state.plate_slot == bridge::PlateSlot::Secondary {
            set_secondary_rect(None);
        }
        if self.state.generation != 0 {
            bridge::publish_close_if_gen_in(self.state.plate_slot, self.state.generation);
        }
        if self.owns_token {
            release_menu_token(self.state.token);
        }
    }
}

thread_local! {
    static CURRENT_MENU: RefCell<Option<ActiveMenu>> = const { RefCell::new(None) };
    /// Persistent invisible hit-test carriers created & `WDA_EXCLUDEFROMCAPTURE`-configured once
    /// on `glass-menu-host` startup (matching `preview/host.rs`) so opening, switching, and
    /// closing context menus never calls `CreateWindowExW` / `SetWindowDisplayAffinity` /
    /// `DestroyWindow` and never triggers synchronous DWM WGC exclusion-tree stalls.
    static MAIN_HIT_HWND: Cell<HWND> = const { Cell::new(HWND(core::ptr::null_mut())) };
    static SUB_HIT_HWND: Cell<HWND> = const { Cell::new(HWND(core::ptr::null_mut())) };
}

unsafe fn create_persistent_hit_hwnd(
    h_inst: windows::Win32::Foundation::HMODULE,
) -> Result<HWND> {
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            w!("LiquidGlassMenu"),
            w!(""),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(h_inst.into()),
            None,
        )
    }
    .context("CreateWindowExW persistent glass menu carrier")?;
    let _ = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) };
    Ok(hwnd)
}

unsafe fn ensure_persistent_hit_hwnd(slot: &'static std::thread::LocalKey<Cell<HWND>>) -> Result<HWND> {
    let existing = slot.with(Cell::get);
    if !existing.is_invalid() && unsafe { IsWindow(Some(existing)).as_bool() } {
        return Ok(existing);
    }
    let h_inst = unsafe { GetModuleHandleW(None) }.context("GetModuleHandleW")?;
    let created = unsafe { create_persistent_hit_hwnd(h_inst)? };
    slot.with(|c| c.set(created));
    Ok(created)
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
        if let Ok(main_hit) = create_persistent_hit_hwnd(h_inst) {
            MAIN_HIT_HWND.with(|c| c.set(main_hit));
        }
        if let Ok(sub_hit) = create_persistent_hit_hwnd(h_inst) {
            SUB_HIT_HWND.with(|c| c.set(sub_hit));
        }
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

fn apply_pending_icon_updates() {
    let updates = take_pending_icon_updates();
    if updates.is_empty() {
        return;
    }
    CURRENT_MENU.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(active) = guard.as_mut() else {
            return;
        };
        apply_icon_updates(&mut active.state, updates);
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

/// Opens a Liquid Glass menu on `PlateSlot::Secondary` sharing an existing popup owner's
/// menu token (e.g. `^` tray overflow on `Primary`) so the parent glass panel stays open.
pub(super) fn open_glass_menu_attached<F>(
    rows: Vec<GlassRow>,
    anchor: MenuAnchor,
    look: MenuLook,
    shared_token: u64,
    on_select: F,
) where
    F: FnOnce(usize) + Send + 'static,
{
    if !rows.iter().any(|row| !row.separator && !row.header) {
        diag::trace("glass_menu", || "skip attached open: no enabled/item rows");
        return;
    }
    enqueue_open_request_with_slot(
        shared_token,
        false,
        bridge::PlateSlot::Secondary,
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
    enqueue_open_request_with_slot(token, true, bridge::PlateSlot::Primary, anchor, look, payload);
}

fn enqueue_open_request_with_slot(
    token: u64,
    owns_token: bool,
    plate_slot: bridge::PlateSlot,
    anchor: MenuAnchor,
    look: MenuLook,
    payload: OpenPayload,
) {
    diag::trace("glass_menu", || {
        format!(
            "request token={token} slot={plate_slot:?} bar_top={} fs_hidden={}",
            anchor.bar_top,
            crate::taskbar::fullscreen::is_fullscreen_hidden()
        )
    });
    let Some(host) = ensure_host_hwnd() else {
        diag::trace("glass_menu", || format!("token={token} host thread unavailable"));
        if owns_token {
            release_menu_token(token);
        }
        return;
    };
    if let Ok(mut pending) = PENDING_OPEN.lock() {
        *pending = Some(OpenRequest {
            token,
            owns_token,
            plate_slot,
            anchor,
            look,
            payload,
        });
    } else {
        if owns_token {
            release_menu_token(token);
        }
        return;
    }
    unsafe {
        if PostMessageW(Some(host), WM_APP_OPEN_MENU, WPARAM(0), LPARAM(0)).is_err() && owns_token {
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
            if let Some((slot, menu_gen)) = superseded_gen {
                bridge::publish_close_if_gen_in(slot, menu_gen);
            }
        }
        Err(err) => {
            if let Some((slot, menu_gen)) = superseded_gen {
                bridge::publish_close_if_gen_in(slot, menu_gen);
            }
            diag::trace("glass_menu", || format!("show_menu error: {err:#}"));
            log::warn!("glass menu failed: {err:#}");
        }
    }
}

fn show_menu(req: OpenRequest) -> Result<bool> {
    let OpenRequest {
        token,
        owns_token,
        plate_slot,
        anchor,
        look,
        payload,
    } = req;
    let release_if_owned = || {
        if owns_token {
            release_menu_token(token);
        }
    };
    if !is_current_token(token) {
        release_if_owned();
        return Ok(false);
    }
    if plate_slot == bridge::PlateSlot::Primary {
        crate::taskbar::hover_tip::hide_now();
    }

    let (rows, on_select) = match payload {
        OpenPayload::Ready { rows, on_select } => (rows, on_select),
        OpenPayload::Lazy(build) => build(),
    };
    if !rows.iter().any(|row| !row.separator && !row.header) || !is_current_token(token) {
        release_if_owned();
        return Ok(false);
    }

    let scale = anchor.scale.max(1.0);
    let work = anchor.clamp_work_x(work_area(&anchor));
    let max_menu_h = (anchor.bar_top - gap_px(scale) - work.top - (16.0 * scale).round() as i32)
        .max((160.0 * scale).round() as i32);
    let rows = trim_rows_to_height(rows, max_menu_h, scale, look.spacing);
    let measured = match measure(&rows, &look.fonts, scale, look.spacing) {
        Ok(m) => m,
        Err(err) => {
            release_if_owned();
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
        plate_slot,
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
            release_if_owned();
            return Ok(false);
        }
        let hwnd = match ensure_persistent_hit_hwnd(&MAIN_HIT_HWND) {
            Ok(h) => h,
            Err(err) => {
                release_if_owned();
                return Err(err);
            }
        };
        let raw_hwnd = hwnd.0 as isize;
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
            *slot.borrow_mut() = Some(ActiveMenu {
                hwnd,
                owns_token,
                state,
                work_area: work,
                pending_sub_row: None,
                sub: None,
            });
        });
        if plate_slot == bridge::PlateSlot::Secondary {
            set_secondary_rect(Some(content));
        }

        // Show without activating first so `LiquidGlassMenu` is visible & topmost before
        // `GlassPlate` anchors beneath it.
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            rect.0,
            rect.1,
            width,
            height,
            SWP_NOACTIVATE,
        );
        let _ = ShowWindow(hwnd, SW_SHOWNA);

        // Publish the new menu onto the target `GlassPlate` FIRST so any active hover
        // preview stays live (`prev_opacity == 1.0`) and triggers a continuous liquid
        // morph, then dissolve preview thumbnails without sending a stale close signal.
        let generation = bridge::publish_open_with_overlay_for(
            plate_slot,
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
        if plate_slot == bridge::PlateSlot::Primary {
            crate::taskbar::preview::handoff_to_menu();
        }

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
            if let Some(&host_hwnd) = HOST_HWND.get() {
                enqueue_icon_job(host_hwnd, token, pending_icons);
            }
        }

        // Never call `SetForegroundWindow` on the menu carrier: stealing foreground from an
        // unrelated active desktop window causes its titlebar and DWM drop-shadow to flash
        // inactive/active whenever menus open, close, or hand off between tags. Outside-click,
        // ESC, hover, click-activation, and foreground-change dismissal all run via `TIMER_TICK`
        // + `WS_EX_NOACTIVATE` + `MA_NOACTIVATE` without touching desktop window focus.
        diag::trace("glass_menu", || {
            format!(
                "shown token={token} gen={generation} hwnd={raw_hwnd:#x} rect=({},{},{},{}) fg_before={baseline_fg:#x} non_activating=true",
                rect.0,
                rect.1,
                rect.2,
                rect.3,
            )
        });
        let _ = SetTimer(Some(hwnd), TIMER_TICK, 16, None);
    }
    Ok(true)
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

fn close_active_menu(reason: &str) {
    let _ = close_active_menu_inner(reason, true);
}

fn close_active_menu_for_handoff() -> Option<(bridge::PlateSlot, u64)> {
    close_active_menu_inner("superseded", false)
}

fn close_active_menu_inner(
    reason: &str,
    publish_close: bool,
) -> Option<(bridge::PlateSlot, u64)> {
    let active = CURRENT_MENU.with(|slot| slot.borrow_mut().take());
    let mut active = active?;
    let hwnd = active.hwnd;
    let sub_hwnd = active.sub.as_ref().map(|s| s.hwnd);
    let menu_slot = active.state.plate_slot;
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
    // Drop `ActiveMenu` before destroying the HWNDs so `bridge::publish_close_if_gen`
    // and `release_menu_token` run cleanly with no RefCell borrow held.
    drop(active);
    unsafe {
        if let Some(sh) = sub_hwnd {
            if IsWindow(Some(sh)).as_bool() {
                let _ = ShowWindow(sh, SW_HIDE);
            }
        }
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = KillTimer(Some(hwnd), TIMER_TICK);
            let _ = KillTimer(Some(hwnd), TIMER_SUBMENU);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
    (menu_gen != 0).then_some((menu_slot, menu_gen))
}

/// Positions a cascading submenu flush to the right of `main_rect` aligned with the
/// triggering row's top edge, flipping to the left if the right monitor edge is tight.
fn place_submenu(
    main_rect: PhysRect,
    row_top_y: i32,
    pad_y: i32,
    sub_w: i32,
    sub_h: i32,
    work: PhysRect,
    scale: f32,
) -> PhysRect {
    let gap = (SUBMENU_GAP_LOGICAL * scale.max(1.0)).round() as i32;
    let top_edge = (8.0 * scale.max(1.0)).round() as i32;
    let right_candidate = main_rect.right + gap;
    let left = if right_candidate + sub_w <= work.right {
        right_candidate
    } else {
        (main_rect.left - gap - sub_w).max(work.left)
    };
    let min_top = work.top + top_edge;
    let max_top = (work.bottom - top_edge - sub_h).max(min_top);
    let top = (row_top_y - pad_y).clamp(min_top, max_top);
    PhysRect {
        left,
        top,
        right: left + sub_w,
        bottom: top + sub_h,
    }
}

fn close_active_submenu() {
    let sub_hwnd = CURRENT_MENU.with(|slot| {
        let mut borrow = slot.borrow_mut();
        let active = borrow.as_mut()?;
        active.pending_sub_row = None;
        let sub = active.sub.take()?;
        let sh = sub.hwnd;
        drop(sub);
        Some(sh)
    });
    if let Some(sh) = sub_hwnd {
        unsafe {
            if IsWindow(Some(sh)).as_bool() {
                let _ = ShowWindow(sh, SW_HIDE);
            }
        }
    }
}

fn open_submenu_for_row(row_idx: usize, select_first: bool) {
    let extracted = CURRENT_MENU.with(|slot| {
        let mut borrow = slot.borrow_mut();
        let active = borrow.as_mut()?;
        active.pending_sub_row = None;
        if active
            .sub
            .as_ref()
            .is_some_and(|sub| sub.parent_row == row_idx)
        {
            if select_first {
                if let Some(sub) = active.sub.as_mut() {
                    if sub.state.hot.is_none() {
                        move_hot(&mut sub.state, 1);
                        sync_overlay(&mut sub.state);
                    }
                }
            }
            return None;
        }
        let rows = active.state.rows.get(row_idx)?.submenu_rows.clone()?;
        let row_top = active.state.tops.get(row_idx).copied()?;
        let main_rect = PhysRect {
            left: active.state.origin_x,
            top: active.state.origin_y,
            right: active.state.origin_x + active.state.width,
            bottom: active.state.origin_y + active.state.height,
        };
        let row_anchor = PhysRect {
            left: main_rect.left,
            top: main_rect.top + row_top,
            right: main_rect.right,
            bottom: main_rect.top + row_top + active.state.row_h,
        };
        let look = MenuLook {
            material: active.state.material,
            fonts: active.state.fonts.clone(),
            corners: active.state.corners,
            spacing: active.state.spacing,
        };
        Some((
            rows,
            main_rect,
            row_anchor,
            active.state.scale,
            active.work_area,
            active.state.token,
            look,
        ))
    });

    let Some((rows, main_rect, row_anchor, scale, work, token, look)) = extracted else {
        return;
    };
    close_active_submenu();

    let Ok(measured) = measure(&rows, &look.fonts, scale, look.spacing) else {
        return;
    };
    let pad_y = (look.spacing.pad_y * scale).round().max(1.0) as i32;
    let content = place_submenu(
        main_rect,
        row_anchor.top,
        pad_y,
        measured.width,
        measured.height,
        work,
        scale,
    );
    let pad = crate::theme::plate_outset_px(look.material, scale);
    let plate = inflate(content, pad);
    let corner = (look.corners.radius * scale)
        .round()
        .min(content.width() as f32 * 0.5)
        .min(content.height() as f32 * 0.5);

    let mut sub_state = MenuState {
        plate_slot: bridge::PlateSlot::Secondary,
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
        last_cursor: (i32::MIN, i32::MIN),
        pointer_inside: false,
        callback: None,
        seen_active: false,
        baseline_fg: 0,
        token,
        generation: 0,
        opened_at: Instant::now(),
        armed: true,
        dirty: true,
        content_pixels: Vec::new(),
        pixels: Vec::new(),
        material: look.material,
        fonts: look.fonts,
        corners: look.corners,
        spacing: look.spacing,
    };
    if select_first {
        move_hot(&mut sub_state, 1);
    }

    let Ok(sub_hwnd) = (unsafe { ensure_persistent_hit_hwnd(&SUB_HIT_HWND) }) else {
        return;
    };
    unsafe {
        apply_hit_surface(
            sub_hwnd,
            sub_state.origin_x,
            sub_state.origin_y,
            sub_state.width,
            sub_state.height,
        );
        let _ = SetWindowPos(
            sub_hwnd,
            Some(HWND_TOPMOST),
            sub_state.origin_x,
            sub_state.origin_y,
            sub_state.width,
            sub_state.height,
            SWP_NOACTIVATE,
        );
        let _ = ShowWindow(sub_hwnd, SW_SHOWNA);
    }

    let width = sub_state.width;
    let height = sub_state.height;
    let corner_power = sub_state.corners.power;
    let material = sub_state.material;
    init_layered_pixels(&mut sub_state);
    let initial_pixels = sub_state.pixels.clone();

    let generation = bridge::publish_open_with_overlay_for(
        bridge::PlateSlot::Secondary,
        PlateRequest {
            plate,
            content,
            corner_px: corner,
            corner_power,
            scale,
            content_hwnd: sub_hwnd.0 as isize,
            material,
            kind: bridge::PopupKind::Menu,
            anchor: Some(row_anchor),
        },
        width,
        height,
        initial_pixels,
    );
    sub_state.generation = generation;

    let attached = CURRENT_MENU.with(|slot| {
        let mut borrow = slot.borrow_mut();
        let Some(active) = borrow.as_mut() else {
            return false;
        };
        if active.state.token != token {
            return false;
        }
        active.sub = Some(ActiveSubmenu {
            parent_row: row_idx,
            hwnd: sub_hwnd,
            state: sub_state,
        });
        set_hover(&mut active.state, Some(row_idx));
        true
    });
    if !attached {
        bridge::publish_close_if_gen_in(bridge::PlateSlot::Secondary, generation);
        unsafe {
            if IsWindow(Some(sub_hwnd)).as_bool() {
                let _ = ShowWindow(sub_hwnd, SW_HIDE);
            }
        }
    }
}

fn dispatch_menu_callback(id: usize, callback: Box<dyn FnOnce(usize) + Send>) {
    let _ = std::thread::Builder::new()
        .name("glass-menu-action".to_string())
        .spawn(move || callback(id));
}

fn outside_pressed(state: &MenuState, sub: Option<&ActiveSubmenu>) -> bool {
    let left = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 };
    let right = unsafe { GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0 };
    if !left && !right {
        return false;
    }
    let mut cursor = POINT::default();
    if unsafe { GetCursorPos(&mut cursor) }.is_err() {
        return false;
    }
    let in_main = point_in_rect(
        (cursor.x, cursor.y),
        (
            state.origin_x,
            state.origin_y,
            state.origin_x + state.width,
            state.origin_y + state.height,
        ),
    );
    let in_sub = sub.is_some_and(|s| {
        point_in_rect(
            (cursor.x, cursor.y),
            (
                s.state.origin_x,
                s.state.origin_y,
                s.state.origin_x + s.state.width,
                s.state.origin_y + s.state.height,
            ),
        )
    });
    !in_main && !in_sub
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

fn sync_submenu_intent_for_main_hover(active: &mut ActiveMenu) -> WndAction {
    if !active.state.pointer_inside {
        if let Some(sub) = active.sub.as_ref() {
            // Keep parent row highlighted while cursor is moving toward or inside the submenu.
            if active.state.hot != Some(sub.parent_row) {
                set_hover(&mut active.state, Some(sub.parent_row));
            }
        }
        return WndAction::None;
    }

    let hovered_sub_row = active
        .state
        .hot
        .filter(|&idx| active.state.rows.get(idx).is_some_and(|r| r.has_submenu()));

    if let Some(idx) = hovered_sub_row {
        if active.sub.as_ref().is_some_and(|s| s.parent_row == idx) {
            active.pending_sub_row = None;
            unsafe {
                let _ = KillTimer(Some(active.hwnd), TIMER_SUBMENU);
            }
        } else if active.pending_sub_row != Some(idx) {
            active.pending_sub_row = Some(idx);
            unsafe {
                let _ = SetTimer(Some(active.hwnd), TIMER_SUBMENU, SUBMENU_HOVER_DELAY_MS, None);
            }
        }
        WndAction::None
    } else {
        if active.pending_sub_row.take().is_some() {
            unsafe {
                let _ = KillTimer(Some(active.hwnd), TIMER_SUBMENU);
            }
        }
        if active.sub.is_some() && active.state.hot.is_some() {
            WndAction::CloseSubmenu
        } else {
            WndAction::None
        }
    }
}

enum WndAction {
    None,
    Close(String),
    Activate(usize, Box<dyn FnOnce(usize) + Send>),
    OpenSubmenu(usize, bool),
    CloseSubmenu,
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
    if msg == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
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

        // Route pointer messages belonging to the cascading submenu HWND.
        if active.sub.as_ref().is_some_and(|s| s.hwnd == hwnd) {
            match msg {
                WM_MOUSEMOVE => {
                    track_leave(hwnd);
                    let mut queued = MSG::default();
                    let has_newer_move = unsafe {
                        PeekMessageW(&mut queued, Some(hwnd), WM_MOUSEMOVE, WM_MOUSEMOVE, PM_NOREMOVE)
                            .as_bool()
                    };
                    if !has_newer_move {
                        if let Some(sub) = active.sub.as_mut() {
                            refresh_hover_from_cursor(hwnd, &mut sub.state);
                            let parent_row = sub.parent_row;
                            if active.state.hot != Some(parent_row) {
                                set_hover(&mut active.state, Some(parent_row));
                            }
                        }
                    }
                    return WndAction::None;
                }
                WM_MOUSELEAVE => {
                    if let Some(sub) = active.sub.as_mut() {
                        if sub.state.pointer_inside {
                            sub.state.pointer_inside = false;
                            set_hover(&mut sub.state, None);
                        }
                    }
                    return WndAction::None;
                }
                WM_LBUTTONUP | WM_RBUTTONUP => {
                    let (_, y) = point_of(lparam);
                    let picked_id = active.sub.as_mut().and_then(|sub| {
                        let next = row_hover(&sub.state, y);
                        set_hover(&mut sub.state, next);
                        let idx = next?;
                        let row = sub.state.rows.get(idx)?;
                        (row.enabled && !row.separator && !row.header).then_some(row.id)
                    });
                    if let Some(id) = picked_id {
                        if let Some(cb) = active.state.callback.take() {
                            return WndAction::Activate(id, cb);
                        }
                    }
                    return WndAction::None;
                }
                _ => {
                    handled = false;
                    return WndAction::None;
                }
            }
        }

        if active.hwnd != hwnd {
            handled = false;
            return WndAction::None;
        }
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
                    refresh_hover_from_cursor(hwnd, &mut active.state);
                    return sync_submenu_intent_for_main_hover(active);
                }
                WndAction::None
            }
            WM_MOUSELEAVE => {
                if active.state.pointer_inside {
                    active.state.pointer_inside = false;
                    if let Some(sub) = active.sub.as_ref() {
                        set_hover(&mut active.state, Some(sub.parent_row));
                    } else {
                        set_hover(&mut active.state, None);
                    }
                }
                WndAction::None
            }
            WM_LBUTTONUP | WM_RBUTTONUP => {
                let (_, y) = point_of(lparam);
                let next = row_hover(&active.state, y);
                set_hover(&mut active.state, next);
                if let Some(idx) = next {
                    if active.state.rows.get(idx).is_some_and(|r| r.has_submenu()) {
                        active.pending_sub_row = None;
                        unsafe {
                            let _ = KillTimer(Some(hwnd), TIMER_SUBMENU);
                        }
                        return WndAction::OpenSubmenu(idx, false);
                    }
                    if let Some((id, cb)) = take_activation(&mut active.state) {
                        return WndAction::Activate(id, cb);
                    }
                }
                WndAction::None
            }
            WM_KEYDOWN => match wparam.0 as u16 {
                value if value == VK_ESCAPE.0 => {
                    if active.sub.is_some() {
                        WndAction::CloseSubmenu
                    } else {
                        WndAction::Close("esc".to_string())
                    }
                }
                value if value == VK_LEFT.0 => {
                    if active.sub.is_some() {
                        WndAction::CloseSubmenu
                    } else {
                        WndAction::None
                    }
                }
                value if value == VK_RIGHT.0 => {
                    if active.sub.is_none() {
                        if let Some(idx) = active.state.hot {
                            if active.state.rows.get(idx).is_some_and(|r| r.has_submenu()) {
                                return WndAction::OpenSubmenu(idx, true);
                            }
                        }
                    }
                    WndAction::None
                }
                value if value == VK_UP.0 => {
                    if let Some(sub) = active.sub.as_mut() {
                        move_hot(&mut sub.state, -1);
                        sync_overlay(&mut sub.state);
                    } else {
                        move_hot(&mut active.state, -1);
                        sync_overlay(&mut active.state);
                    }
                    WndAction::None
                }
                value if value == VK_DOWN.0 => {
                    if let Some(sub) = active.sub.as_mut() {
                        move_hot(&mut sub.state, 1);
                        sync_overlay(&mut sub.state);
                    } else {
                        move_hot(&mut active.state, 1);
                        sync_overlay(&mut active.state);
                    }
                    WndAction::None
                }
                value if value == VK_RETURN.0 => {
                    if let Some(sub) = active.sub.as_ref() {
                        let picked_id = sub.state.hot.and_then(|idx| {
                            let row = sub.state.rows.get(idx)?;
                            (row.enabled && !row.separator && !row.header).then_some(row.id)
                        });
                        if let Some(id) = picked_id {
                            if let Some(cb) = active.state.callback.take() {
                                return WndAction::Activate(id, cb);
                            }
                        }
                        return WndAction::None;
                    }
                    if let Some(idx) = active.state.hot {
                        if active.state.rows.get(idx).is_some_and(|r| r.has_submenu()) {
                            return WndAction::OpenSubmenu(idx, true);
                        }
                    }
                    match take_activation(&mut active.state) {
                        Some((id, cb)) => WndAction::Activate(id, cb),
                        None => WndAction::None,
                    }
                }
                _ => WndAction::None,
            },
            WM_CLOSE => WndAction::Close("wm_close".to_string()),
            WM_TIMER if wparam.0 == TIMER_SUBMENU => {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_SUBMENU);
                }
                if let Some(idx) = active.pending_sub_row.take() {
                    if active.state.hot == Some(idx)
                        && active.state.rows.get(idx).is_some_and(|r| r.has_submenu())
                    {
                        return WndAction::OpenSubmenu(idx, false);
                    }
                }
                WndAction::None
            }
            WM_TIMER => {
                if !is_current_token(active.state.token) {
                    return WndAction::Close("superseded".to_string());
                }
                if crate::taskbar::fullscreen::is_fullscreen_hidden() {
                    return WndAction::Close("fullscreen".to_string());
                }
                if active.state.generation != 0
                    && bridge::is_closing_for_slot(active.state.plate_slot, active.state.generation)
                {
                    return WndAction::Close("bridge_closing".to_string());
                }
                let left = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 };
                let right = unsafe { GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0 };
                if !active.state.armed {
                    if !left && !right {
                        active.state.armed = true;
                    }
                } else if outside_pressed(&active.state, active.sub.as_ref()) {
                    return WndAction::Close("outside_pressed".to_string());
                }
                if !active.state.seen_active && unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) < 0 }
                {
                    return WndAction::Close("esc_unfocused".to_string());
                }
                if active.state.opened_at.elapsed().as_millis() > 200 {
                    let fg = unsafe { GetForegroundWindow() };
                    let fg_raw = fg.0 as isize;
                    let lost_focus = if active.state.seen_active {
                        fg_raw != 0 && fg != hwnd
                    } else {
                        fg_raw != 0
                            && fg_raw != hwnd.0 as isize
                            && fg_raw != active.state.baseline_fg
                    };
                    if lost_focus {
                        return WndAction::Close(format!(
                            "lost_focus(fg={fg_raw:#x},base={:#x})",
                            active.state.baseline_fg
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
                refresh_hover_from_cursor(hwnd, &mut active.state);
                if let Some(sub) = active.sub.as_mut() {
                    refresh_hover_from_cursor(sub.hwnd, &mut sub.state);
                }
                sync_submenu_intent_for_main_hover(active)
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
        WndAction::OpenSubmenu(idx, select_first) => {
            open_submenu_for_row(idx, select_first);
            LRESULT(0)
        }
        WndAction::CloseSubmenu => {
            close_active_submenu();
            LRESULT(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submenu_places_to_right_when_space_allows_and_flips_left_near_right_edge() {
        let work = PhysRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let left_main = PhysRect {
            left: 12,
            top: 420,
            right: 252,
            bottom: 1000,
        };
        let sub_r = place_submenu(left_main, 920, 8, 160, 140, work, 1.0);
        assert_eq!(sub_r.left, 252 + 6);
        assert!(sub_r.bottom <= work.bottom - 8);

        let right_main = PhysRect {
            left: 1660,
            top: 420,
            right: 1900,
            bottom: 1000,
        };
        let sub_l = place_submenu(right_main, 860, 8, 160, 140, work, 1.0);
        assert_eq!(sub_l.right, 1660 - 6);
        assert_eq!(sub_l.top, 860 - 8);
    }
}

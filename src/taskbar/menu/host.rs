//! Persistent `glass-menu-host` Win32 message thread and invisible input/focus carrier
//! for Liquid Glass popup menus.

use std::cell::RefCell;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use anyhow::{Context, Result};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::ScreenToClient,
        System::LibraryLoader::GetModuleHandleW,
        UI::Input::KeyboardAndMouse::{
            GetAsyncKeyState, VK_DOWN, VK_ESCAPE, VK_LBUTTON, VK_RBUTTON, VK_RETURN, VK_UP,
        },
        UI::WindowsAndMessaging::{
            ASFW_ANY, AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DestroyWindow,
            DispatchMessageW, GetCursorPos, GetForegroundWindow, GetMessageW, HTCLIENT,
            HWND_MESSAGE, HWND_TOPMOST, IDC_ARROW, IsWindow, KillTimer, LoadCursorW, MSG,
            PM_NOREMOVE, PeekMessageW, PostMessageW, RegisterClassW, SW_HIDE, SW_SHOWNA,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetCursor, SetForegroundWindow, SetTimer,
            SetWindowDisplayAffinity, SetWindowPos, ShowWindow, TranslateMessage, WA_INACTIVE,
            WDA_EXCLUDEFROMCAPTURE, WM_ACTIVATE, WM_APP, WM_CLOSE, WM_DESTROY, WM_KEYDOWN,
            WM_LBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER, WNDCLASSW,
            WINDOW_EX_STYLE, WINDOW_STYLE, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
            WS_POPUP,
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

static HOST_HWND: OnceLock<isize> = OnceLock::new();
static PENDING_OPEN: Mutex<Option<OpenRequest>> = Mutex::new(None);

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
            if let Some(&host_hwnd) = HOST_HWND.get() {
                enqueue_icon_job(host_hwnd, token, pending_icons);
            }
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

fn dispatch_menu_callback(id: usize, callback: Box<dyn FnOnce(usize) + Send>) {
    let _ = std::thread::Builder::new()
        .name("glass-menu-action".to_string())
        .spawn(move || callback(id));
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

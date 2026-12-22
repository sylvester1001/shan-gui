//! Unified cross-window drag-and-drop engine for ShanGui's system tray icons.
//!
//! Handles all three native Windows 11 gestures seamlessly across the GPUI bar window and
//! ShanGui's Win32 Liquid Glass `^` overflow popup:
//! - Dragging an icon from `^` overflow onto the bar -> promote at exact insertion slot
//! - Dragging a promoted bar icon left/right -> reorder within the bar
//! - Dragging a promoted bar icon onto `^` (or into the open `^` popup) -> hide into overflow
//!
//! Uses a lightweight on-demand 16ms polling timer only while a drag is armed/active
//! (0% CPU when idle) plus a click-through `WS_EX_TRANSPARENT` floating ghost window.

use std::cell::RefCell;
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Instant;

use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM},
        Graphics::Gdi::{
            AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
            CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC,
            ReleaseDC, SelectObject,
        },
        System::{LibraryLoader::GetModuleHandleW, SystemInformation::GetTickCount64},
        UI::{
            Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE, VK_LBUTTON},
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DispatchMessageW, GetCursorPos, GetMessageW,
                HWND_TOPMOST, KillTimer, MSG, PostMessageW, RegisterClassW, SW_HIDE, SW_SHOWNA,
                SWP_NOACTIVATE, SWP_NOSIZE, SetTimer, SetWindowDisplayAffinity, SetWindowPos,
                ShowWindow, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow,
                WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
                WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
            },
        },
    },
    core::w,
};

use super::tray_host::{
    TrayIconEntry, TrayIconKey, TrayRectSnapshot, commit_demote_tray_icon,
    commit_promote_or_reorder, tray_rect_snapshot,
};
use super::tray_overflow;
use crate::taskbar::popup::{
    IconBitmap, MenuAnchor,
    canvas::{blit_icon_bilinear, over_rounded},
};
use crate::theme::MenuLook;

const WM_APP_DRAG_CMD: u32 = WM_APP + 0x41;
const TIMER_DRAG_TICK: usize = 1;
const TICK_MS: u32 = 8;
const DRAG_THRESHOLD_LOG: f32 = 6.0;
const GHOST_SIZE_LOG: f32 = 40.0;
const GHOST_ICON_REST_LOG: f32 = 16.0;
const GHOST_ICON_LIFT_LOG: f32 = 21.0;
const GHOST_LIFT_TAU_S: f32 = 0.042;
const GHOST_OPACITY_TAU_S: f32 = 0.060;
const GHOST_OPACITY_VALID: f32 = 0.96;
const GHOST_OPACITY_CANCEL: f32 = 0.58;
const GHOST_SHADOW_SIGMA_LOG: f32 = 2.6;
const GHOST_SHADOW_DY_LOG: f32 = 2.2;
const GHOST_SHADOW_PEAK_ALPHA: f32 = 0.36;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayDragSource {
    Bar,
    Overflow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayDropTarget {
    None,
    BarInsert(usize),
    Overflow,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayDragVisual {
    pub source: TrayDragSource,
    pub dragged_key: TrayIconKey,
    pub target: TrayDropTarget,
}

enum DragCmd {
    Arm {
        source: TrayDragSource,
        entry: TrayIconEntry,
        start_x: i32,
        start_y: i32,
        scale: f32,
        overflow_open_ctx: Option<(MenuAnchor, MenuLook)>,
    },
    Cancel,
}

static HOST_HWND: OnceLock<isize> = OnceLock::new();
static PENDING_CMD: Mutex<Option<DragCmd>> = Mutex::new(None);
static DRAG_ARMED: AtomicBool = AtomicBool::new(false);
static DRAG_ACTIVE: AtomicBool = AtomicBool::new(false);
static DRAG_GEN: AtomicU64 = AtomicU64::new(0);
static LAST_DRAG_END_MS: AtomicU64 = AtomicU64::new(0);

fn visual_slot() -> &'static Mutex<Option<TrayDragVisual>> {
    static SLOT: OnceLock<Mutex<Option<TrayDragVisual>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Arms a potential tray icon drag on mouse-down. Transitions to active drag only once the
/// cursor moves at least 6dp while the left button stays held, leaving clicks untouched.
pub fn arm_drag(
    source: TrayDragSource,
    entry: TrayIconEntry,
    start_x: i32,
    start_y: i32,
    scale: f32,
    overflow_open_ctx: Option<(MenuAnchor, MenuLook)>,
) {
    if entry.is_self {
        return;
    }
    DRAG_ARMED.store(true, Ordering::Release);
    post_cmd(DragCmd::Arm {
        source,
        entry,
        start_x,
        start_y,
        scale: scale.max(1.0),
        overflow_open_ctx,
    });
}

#[allow(dead_code)]
pub fn cancel_drag() {
    DRAG_ARMED.store(false, Ordering::Release);
    post_cmd(DragCmd::Cancel);
}

/// Returns `true` only while an active drag (past the 6dp movement threshold) is in flight.
pub fn is_dragging() -> bool {
    DRAG_ACTIVE.load(Ordering::Acquire)
}

/// Returns `true` from the instant mouse-down arms a drag until the drag ends or cancels.
/// Used by `tray_overflow` so pressing a bar icon while `^` is already open does not
/// prematurely dismiss the `^` panel before the 6dp drag threshold is crossed.
pub fn is_armed_or_dragging() -> bool {
    DRAG_ARMED.load(Ordering::Acquire) || DRAG_ACTIVE.load(Ordering::Acquire)
}

/// Returns `true` right after a drag finished/cancelled so the trailing `WM_LBUTTONUP` does
/// not also trigger a normal tray click.
pub fn was_recent_drag_end() -> bool {
    let last = LAST_DRAG_END_MS.load(Ordering::Acquire);
    if last == 0 {
        return false;
    }
    unsafe { GetTickCount64() }.saturating_sub(last) < 260
}

pub fn drag_generation() -> u64 {
    DRAG_GEN.load(Ordering::Acquire)
}

pub fn active_drag_visual() -> Option<TrayDragVisual> {
    visual_slot().lock().ok().and_then(|g| g.clone())
}

fn publish_visual(next: Option<TrayDragVisual>) {
    let changed = if let Ok(mut guard) = visual_slot().lock() {
        if *guard == next {
            false
        } else {
            *guard = next;
            true
        }
    } else {
        false
    };
    if changed {
        DRAG_GEN.fetch_add(1, Ordering::AcqRel);
    }
}

fn post_cmd(cmd: DragCmd) {
    let Some(hwnd) = ensure_host_hwnd() else {
        return;
    };
    if let Ok(mut slot) = PENDING_CMD.lock() {
        *slot = Some(cmd);
    }
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_APP_DRAG_CMD, WPARAM(0), LPARAM(0));
    }
}

fn ensure_host_hwnd() -> Option<HWND> {
    let raw = *HOST_HWND.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<isize>(1);
        let spawned = std::thread::Builder::new()
            .name("tray-drag-host".into())
            .spawn(move || run_host_thread(tx));
        if spawned.is_err() {
            return 0;
        }
        rx.recv().unwrap_or(0)
    });
    (raw != 0).then_some(HWND(raw as *mut _))
}

enum Session {
    Idle,
    Armed {
        source: TrayDragSource,
        entry: TrayIconEntry,
        start_x: i32,
        start_y: i32,
        scale: f32,
        overflow_open_ctx: Option<(MenuAnchor, MenuLook)>,
    },
    Dragging {
        source: TrayDragSource,
        entry: TrayIconEntry,
        scale: f32,
        ghost_w: i32,
        ghost_h: i32,
        resting_rects: TrayRectSnapshot,
        target: TrayDropTarget,
        overflow_open_ctx: Option<(MenuAnchor, MenuLook)>,
        auto_opened_overflow: bool,
        lift_t: f32,
        opacity: f32,
        last_applied_alpha: u8,
        last_anim_tick: Instant,
    },
}

thread_local! {
    static SESSION: RefCell<Session> = const { RefCell::new(Session::Idle) };
}

fn run_host_thread(ready_tx: std::sync::mpsc::SyncSender<isize>) {
    unsafe {
        let Ok(h_inst) = GetModuleHandleW(None) else {
            let _ = ready_tx.send(0);
            return;
        };
        let cls = w!("LiquidGlassTrayDragGhost");
        let _ = RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(ghost_wndproc),
            hInstance: h_inst.into(),
            lpszClassName: cls,
            ..Default::default()
        });

        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE
                | WS_EX_LAYERED
                | WS_EX_TRANSPARENT,
            cls,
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
        ) else {
            let _ = ready_tx.send(0);
            return;
        };
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        let _ = ready_tx.send(hwnd.0 as isize);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn ghost_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_APP_DRAG_CMD => {
            let cmd = PENDING_CMD.lock().ok().and_then(|mut s| s.take());
            match cmd {
                Some(DragCmd::Arm {
                    source,
                    entry,
                    start_x,
                    start_y,
                    scale,
                    overflow_open_ctx,
                }) => {
                    SESSION.with(|slot| {
                        *slot.borrow_mut() = Session::Armed {
                            source,
                            entry,
                            start_x,
                            start_y,
                            scale,
                            overflow_open_ctx,
                        };
                    });
                    unsafe {
                        let _ = SetTimer(Some(hwnd), TIMER_DRAG_TICK, TICK_MS, None);
                    }
                }
                Some(DragCmd::Cancel) => finish_session(hwnd, false),
                None => {}
            }
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == TIMER_DRAG_TICK => {
            tick_drag(hwnd);
            return LRESULT(0);
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn tick_drag(hwnd: HWND) {
    let ldown = is_key_down(VK_LBUTTON.0 as i32);
    let esc = is_key_down(VK_ESCAPE.0 as i32);
    let (cx, cy) = cursor_screen_pos();

    enum Action {
        None,
        CancelSilent,
        FinishCommit,
        FinishCancel,
        StartGhost {
            x: i32,
            y: i32,
            size: i32,
            scale: f32,
            bmp: Option<IconBitmap>,
            lift_t: f32,
            alpha_u8: u8,
            visual: TrayDragVisual,
        },
        MoveGhost {
            x: i32,
            y: i32,
            size: i32,
            scale: f32,
            repaint_bmp: Option<(Option<IconBitmap>, f32)>,
            update_alpha: Option<u8>,
            alpha_u8: u8,
            visual: Option<TrayDragVisual>,
            open_overflow: Option<(MenuAnchor, MenuLook)>,
        },
    }

    let now = Instant::now();
    let action = SESSION.with(|slot| {
        let mut guard = slot.borrow_mut();
        match &mut *guard {
            Session::Idle => Action::CancelSilent,
            Session::Armed {
                source,
                entry,
                start_x,
                start_y,
                scale,
                overflow_open_ctx,
            } => {
                if esc || !ldown {
                    *guard = Session::Idle;
                    return Action::CancelSilent;
                }
                let dx = (cx - *start_x) as f32;
                let dy = (cy - *start_y) as f32;
                let thresh = DRAG_THRESHOLD_LOG * *scale;
                if dx * dx + dy * dy < thresh * thresh {
                    return Action::None;
                }
                let source_v = *source;
                let entry_v = entry.clone();
                let scale_v = *scale;
                let open_ctx_v = overflow_open_ctx.clone();
                let ghost_sz = (GHOST_SIZE_LOG * scale_v).round().max(32.0) as i32;
                let resting_rects = tray_rect_snapshot();
                let target = compute_drop_target(cx, cy, source_v, scale_v, &resting_rects);
                let visual = TrayDragVisual {
                    source: source_v,
                    dragged_key: entry_v.key.clone(),
                    target,
                };
                let bmp = entry_v.icon_bitmap.clone();
                let initial_lift = 0.25f32;
                let initial_opacity = GHOST_OPACITY_VALID;
                let initial_alpha = (initial_opacity * 255.0).round() as u8;
                *guard = Session::Dragging {
                    source: source_v,
                    entry: entry_v,
                    scale: scale_v,
                    ghost_w: ghost_sz,
                    ghost_h: ghost_sz,
                    resting_rects,
                    target,
                    overflow_open_ctx: open_ctx_v,
                    auto_opened_overflow: false,
                    lift_t: initial_lift,
                    opacity: initial_opacity,
                    last_applied_alpha: initial_alpha,
                    last_anim_tick: now,
                };
                Action::StartGhost {
                    x: cx - ghost_sz / 2,
                    y: cy - ghost_sz / 2,
                    size: ghost_sz,
                    scale: scale_v,
                    bmp,
                    lift_t: initial_lift,
                    alpha_u8: initial_alpha,
                    visual,
                }
            }
            Session::Dragging {
                source,
                entry,
                scale,
                ghost_w,
                ghost_h,
                resting_rects,
                target,
                overflow_open_ctx,
                auto_opened_overflow,
                lift_t,
                opacity,
                last_applied_alpha,
                last_anim_tick,
            } => {
                if esc {
                    return Action::FinishCancel;
                }
                if !ldown {
                    return Action::FinishCommit;
                }
                let dt = now
                    .saturating_duration_since(*last_anim_tick)
                    .as_secs_f32()
                    .clamp(0.001, 0.033);
                *last_anim_tick = now;

                // Keep bar/chevron rects frozen at drag-start resting coordinates so smooth
                // slot-parting animations can never feed back into hit-test oscillation.
                // Only refresh `overflow_popup_rect` in case `^` auto-opened mid-drag.
                resting_rects.overflow_popup_rect = tray_rect_snapshot().overflow_popup_rect;
                let next_target = compute_drop_target(cx, cy, *source, *scale, resting_rects);
                let visual = if next_target != *target {
                    *target = next_target;
                    Some(TrayDragVisual {
                        source: *source,
                        dragged_key: entry.key.clone(),
                        target: next_target,
                    })
                } else {
                    None
                };

                // When dragging a promoted icon off the bar (either onto `^` or upward past
                // the bar's top edge), auto-open the `^` Liquid Glass panel so the user gets
                // an immediate visual drop target without interfering with in-bar reordering.
                let mut open_overflow = None;
                if *source == TrayDragSource::Bar && !*auto_opened_overflow && !tray_overflow::is_open() {
                    let lifted_above_bar = resting_rects
                        .chevron_rect
                        .is_some_and(|c| cy < c.top - (6.0 * *scale).round() as i32);
                    if next_target == TrayDropTarget::Overflow || lifted_above_bar {
                        if let Some(ctx) = overflow_open_ctx.clone() {
                            *auto_opened_overflow = true;
                            open_overflow = Some(ctx);
                        }
                    }
                }

                // Gentle pickup lift animation (`16dp -> 21dp` + silhouette shadow bloom).
                let mut repaint_bmp = None;
                if *lift_t < 1.0 {
                    let lift_alpha = 1.0 - (-dt / GHOST_LIFT_TAU_S).exp();
                    let next_lift = *lift_t + (1.0 - *lift_t) * lift_alpha;
                    *lift_t = if 1.0 - next_lift < 0.01 { 1.0 } else { next_lift };
                    repaint_bmp = Some((entry.icon_bitmap.clone(), *lift_t));
                }

                // Subtle opacity fade when dragged over an invalid/cancel region.
                let target_opacity = if next_target == TrayDropTarget::None {
                    GHOST_OPACITY_CANCEL
                } else {
                    GHOST_OPACITY_VALID
                };
                if (*opacity - target_opacity).abs() > 0.004 {
                    let op_alpha = 1.0 - (-dt / GHOST_OPACITY_TAU_S).exp();
                    let next_op = *opacity + (target_opacity - *opacity) * op_alpha;
                    *opacity = if (target_opacity - next_op).abs() < 0.006 {
                        target_opacity
                    } else {
                        next_op
                    };
                } else {
                    *opacity = target_opacity;
                }
                let alpha_u8 = (*opacity * 255.0).round().clamp(0.0, 255.0) as u8;
                let update_alpha = if alpha_u8 != *last_applied_alpha {
                    *last_applied_alpha = alpha_u8;
                    Some(alpha_u8)
                } else {
                    None
                };

                Action::MoveGhost {
                    x: cx - *ghost_w / 2,
                    y: cy - *ghost_h / 2,
                    size: *ghost_w,
                    scale: *scale,
                    repaint_bmp,
                    update_alpha,
                    alpha_u8,
                    visual,
                    open_overflow,
                }
            }
        }
    });

    match action {
        Action::None => {}
        Action::CancelSilent => {
            DRAG_ARMED.store(false, Ordering::Release);
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_DRAG_TICK);
            }
        }
        Action::FinishCommit => finish_session(hwnd, true),
        Action::FinishCancel => finish_session(hwnd, false),
        Action::StartGhost {
            x,
            y,
            size,
            scale,
            bmp,
            lift_t,
            alpha_u8,
            visual,
        } => {
            DRAG_ACTIVE.store(true, Ordering::Release);
            publish_visual(Some(visual));
            unsafe {
                paint_ghost_surface(hwnd, x, y, size, scale, bmp.as_ref(), lift_t, alpha_u8);
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    x,
                    y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE,
                );
                let _ = ShowWindow(hwnd, SW_SHOWNA);
            }
        }
        Action::MoveGhost {
            x,
            y,
            size,
            scale,
            repaint_bmp,
            update_alpha,
            alpha_u8,
            visual,
            open_overflow,
        } => {
            if let Some((anchor, look)) = open_overflow {
                tray_overflow::open_for_drag(anchor, look);
            }
            if let Some(v) = visual {
                publish_visual(Some(v));
            }
            unsafe {
                if let Some((bmp, lift_t)) = repaint_bmp {
                    paint_ghost_surface(hwnd, x, y, size, scale, bmp.as_ref(), lift_t, alpha_u8);
                } else if let Some(next_alpha) = update_alpha {
                    update_ghost_alpha_and_pos(hwnd, x, y, next_alpha);
                } else {
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        x,
                        y,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
        }
    }
}

fn finish_session(hwnd: HWND, commit: bool) {
    let taken = SESSION.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), Session::Idle));
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_DRAG_TICK);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }

    // Commit reorder/promote/demote BEFORE clearing `DRAG_ACTIVE` and `VISUAL_STATE`, so
    // `tray_host`'s published snapshot is already updated on the exact frame the UI leaves
    // drag mode (preventing any 1-frame snap-back or Dock width shrink bounce).
    if let Session::Dragging {
        source,
        entry,
        target,
        auto_opened_overflow,
        ..
    } = taken
    {
        if !commit {
            if auto_opened_overflow {
                tray_overflow::close_now();
            }
        } else {
            match target {
                TrayDropTarget::BarInsert(idx) => {
                    let _ = commit_promote_or_reorder(&entry, idx);
                    if auto_opened_overflow {
                        tray_overflow::close_now();
                    }
                }
                TrayDropTarget::Overflow if source == TrayDragSource::Bar => {
                    let _ = commit_demote_tray_icon(&entry);
                }
                _ => {
                    if auto_opened_overflow {
                        tray_overflow::close_now();
                    }
                }
            }
        }
    }

    DRAG_ARMED.store(false, Ordering::Release);
    let was_dragging = DRAG_ACTIVE.swap(false, Ordering::AcqRel);
    if was_dragging {
        LAST_DRAG_END_MS.store(unsafe { GetTickCount64() }, Ordering::Release);
    }
    publish_visual(None);
}

/// Computes the active drop target from screen coordinates `(cx, cy)` and live physical rects.
pub fn compute_drop_target(
    cx: i32,
    cy: i32,
    source: TrayDragSource,
    scale: f32,
    rects: &TrayRectSnapshot,
) -> TrayDropTarget {
    let s = scale.max(1.0);
    let pad_y = (28.0 * s).round() as i32;

    if source == TrayDragSource::Bar {
        if let Some(pop) = rects.overflow_popup_rect {
            let pad = (8.0 * s).round() as i32;
            if cx >= pop.left - pad
                && cx < pop.right + pad
                && cy >= pop.top - pad
                && cy < pop.bottom + pad
            {
                return TrayDropTarget::Overflow;
            }
        }
    }

    let Some(chevron) = rects.chevron_rect else {
        return TrayDropTarget::None;
    };
    let bar_top = chevron.top - pad_y;
    let bar_bottom = chevron.bottom + pad_y;
    if cy < bar_top || cy > bar_bottom {
        return TrayDropTarget::None;
    }

    // Dropping a bar icon onto `^` (with generous left slack) hides it back into overflow.
    if source == TrayDragSource::Bar {
        let chev_left = chevron.left - (16.0 * s).round() as i32;
        let chev_right = chevron.right + (4.0 * s).round() as i32;
        if cx >= chev_left && cx <= chev_right {
            return TrayDropTarget::Overflow;
        }
    }

    // Bar promoted-tray strip insertion hit test.
    if rects.bar_icon_rects.is_empty() {
        let left = chevron.right - (4.0 * s).round() as i32;
        let right = chevron.right + (56.0 * s).round() as i32;
        if cx >= left && cx <= right {
            return TrayDropTarget::BarInsert(0);
        }
        return TrayDropTarget::None;
    }

    let first_left = rects.bar_icon_rects.first().map_or(chevron.right, |(_, r)| r.left);
    let last_right = rects.bar_icon_rects.last().map_or(chevron.right, |(_, r)| r.right);
    let strip_left = if source == TrayDragSource::Overflow {
        chevron.left.min(first_left - (10.0 * s).round() as i32)
    } else {
        chevron.right.min(first_left - (4.0 * s).round() as i32)
    };
    let strip_right = last_right + (26.0 * s).round() as i32;

    if cx < strip_left || cx > strip_right {
        return TrayDropTarget::None;
    }

    let mut insert_idx = 0usize;
    for (_, r) in &rects.bar_icon_rects {
        let mid_x = (r.left + r.right) / 2;
        if cx >= mid_x {
            insert_idx += 1;
        }
    }
    TrayDropTarget::BarInsert(insert_idx)
}

/// Renders a pure borderless floating icon with a soft Gaussian silhouette drop shadow
/// cast strictly from the icon's own alpha mask (zero background pill or box).
fn render_ghost_pixels(
    size: i32,
    scale: f32,
    icon: Option<&IconBitmap>,
    lift_t: f32,
) -> Vec<u32> {
    let count = (size.max(0) as usize).saturating_mul(size.max(0) as usize);
    let mut pixels = vec![0u32; count];
    let Some(bmp) = icon else {
        return pixels;
    };
    if size <= 0 {
        return pixels;
    }

    let lift = lift_t.clamp(0.0, 1.0);
    let icon_dp = GHOST_ICON_REST_LOG + (GHOST_ICON_LIFT_LOG - GHOST_ICON_REST_LOG) * lift;
    let icon_sz = (icon_dp * scale).round().clamp(12.0, size as f32) as i32;
    let offset_x = (size - icon_sz) / 2;
    let offset_y = (size - icon_sz) / 2;

    let mut icon_buf = vec![0u32; count];
    blit_icon_bilinear(
        &mut icon_buf,
        size,
        size,
        bmp,
        offset_x,
        offset_y,
        icon_sz,
        icon_sz,
        1.0,
        over_rounded,
    );

    // Build shifted alpha mask and apply a fast 2-pass separable Gaussian blur for a soft
    // macOS-style contact shadow that follows the icon's exact silhouette.
    let shadow_strength = GHOST_SHADOW_PEAK_ALPHA * (0.35 + 0.65 * lift);
    if shadow_strength > 0.01 {
        let dy = (GHOST_SHADOW_DY_LOG * scale * (0.4 + 0.6 * lift)).round() as i32;
        let sigma = (GHOST_SHADOW_SIGMA_LOG * scale * (0.65 + 0.35 * lift)).max(0.8);
        let radius = (sigma * 2.5).ceil() as i32;
        let mut kernel = Vec::with_capacity((radius * 2 + 1) as usize);
        let inv_2s2 = 1.0 / (2.0 * sigma * sigma);
        let mut ksum = 0.0f32;
        for d in -radius..=radius {
            let w = (-(d * d) as f32 * inv_2s2).exp();
            kernel.push(w);
            ksum += w;
        }
        if ksum > 0.0 {
            for w in &mut kernel {
                *w /= ksum;
            }
        }

        let w = size as usize;
        let mut src_a = vec![0.0f32; count];
        for y in 0..size {
            let sy = y - dy;
            if sy < 0 || sy >= size {
                continue;
            }
            let dst_row = (y as usize) * w;
            let src_row = (sy as usize) * w;
            for x in 0..w {
                src_a[dst_row + x] = ((icon_buf[src_row + x] >> 24) & 0xff) as f32 / 255.0;
            }
        }

        let mut tmp = vec![0.0f32; count];
        for y in 0..size {
            let row = (y as usize) * w;
            for x in 0..size {
                let mut acc = 0.0f32;
                for (ki, &kw) in kernel.iter().enumerate() {
                    let sx = x + ki as i32 - radius;
                    if sx >= 0 && sx < size {
                        acc += src_a[row + sx as usize] * kw;
                    }
                }
                tmp[row + x as usize] = acc;
            }
        }

        for y in 0..size {
            let row = (y as usize) * w;
            for x in 0..size {
                let mut acc = 0.0f32;
                for (ki, &kw) in kernel.iter().enumerate() {
                    let sy = y + ki as i32 - radius;
                    if sy >= 0 && sy < size {
                        acc += tmp[(sy as usize) * w + x as usize] * kw;
                    }
                }
                let a = (acc * shadow_strength * 255.0).round().clamp(0.0, 255.0) as u32;
                if a > 0 {
                    // Pure black premultiplied BGRA has B=G=R=0 and A=a.
                    pixels[row + x as usize] = a << 24;
                }
            }
        }
    }

    for i in 0..count {
        let src = icon_buf[i];
        if (src >> 24) != 0 {
            pixels[i] = over_rounded(src, pixels[i]);
        }
    }
    pixels
}

unsafe fn paint_ghost_surface(
    hwnd: HWND,
    x: i32,
    y: i32,
    size: i32,
    scale: f32,
    icon: Option<&IconBitmap>,
    lift_t: f32,
    alpha_u8: u8,
) {
    if size <= 0 {
        return;
    }
    let count = (size as usize).saturating_mul(size as usize);
    let pixels = render_ghost_pixels(size, scale, icon, lift_t);

    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        if let Ok(bitmap) = CreateDIBSection(Some(mem), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
            if !bits.is_null() {
                let dst = std::slice::from_raw_parts_mut(bits as *mut u32, count);
                dst.copy_from_slice(&pixels);
            }
            let prev = SelectObject(mem, bitmap.into());
            let pos = POINT { x, y };
            let sz = SIZE { cx: size, cy: size };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: alpha_u8,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                hwnd,
                Some(screen),
                Some(&pos),
                Some(&sz),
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

unsafe fn update_ghost_alpha_and_pos(hwnd: HWND, x: i32, y: i32, alpha_u8: u8) {
    let pos = POINT { x, y };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: alpha_u8,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    unsafe {
        let _ = UpdateLayeredWindow(
            hwnd,
            None,
            Some(&pos),
            None,
            None,
            None,
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
    }
}

fn cursor_screen_pos() -> (i32, i32) {
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_ok() {
        (pt.x, pt.y)
    } else {
        (0, 0)
    }
}

fn is_key_down(vk: i32) -> bool {
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::PhysRect;

    fn rect(l: i32, t: i32, w: i32, h: i32) -> PhysRect {
        PhysRect {
            left: l,
            top: t,
            right: l + w,
            bottom: t + h,
        }
    }

    fn key(uid: u32) -> TrayIconKey {
        TrayIconKey {
            hwnd_raw: 0x100,
            uid,
            guid: None,
        }
    }

    #[test]
    fn drop_target_maps_bar_slots_and_overflow_chevron_cleanly() {
        let rects = TrayRectSnapshot {
            chevron_rect: Some(rect(1000, 1020, 36, 42)),
            bar_icon_rects: vec![
                (key(1), rect(1040, 1020, 42, 42)), // center 1061
                (key(2), rect(1084, 1020, 42, 42)), // center 1105
            ],
            overflow_popup_rect: Some(rect(920, 860, 200, 140)),
        };

        // Dragging from bar onto `^` chevron -> Overflow (hide).
        assert_eq!(
            compute_drop_target(1018, 1040, TrayDragSource::Bar, 1.5, &rects),
            TrayDropTarget::Overflow
        );
        // Dragging from bar into open overflow popup -> Overflow.
        assert_eq!(
            compute_drop_target(960, 920, TrayDragSource::Bar, 1.5, &rects),
            TrayDropTarget::Overflow
        );
        // Dragging from overflow onto left half of icon 1 -> BarInsert(0).
        assert_eq!(
            compute_drop_target(1050, 1040, TrayDragSource::Overflow, 1.5, &rects),
            TrayDropTarget::BarInsert(0)
        );
        // Between icon 1 and icon 2 -> BarInsert(1).
        assert_eq!(
            compute_drop_target(1080, 1040, TrayDragSource::Overflow, 1.5, &rects),
            TrayDropTarget::BarInsert(1)
        );
        // Right of icon 2 -> BarInsert(2).
        assert_eq!(
            compute_drop_target(1130, 1040, TrayDragSource::Bar, 1.5, &rects),
            TrayDropTarget::BarInsert(2)
        );
        // Far away from bar and popup -> None (cancel).
        assert_eq!(
            compute_drop_target(400, 400, TrayDragSource::Overflow, 1.5, &rects),
            TrayDropTarget::None
        );
    }

    #[test]
    fn drop_target_supports_empty_bar_promotion() {
        let rects = TrayRectSnapshot {
            chevron_rect: Some(rect(1000, 1020, 36, 42)),
            bar_icon_rects: Vec::new(),
            overflow_popup_rect: None,
        };
        assert_eq!(
            compute_drop_target(1050, 1040, TrayDragSource::Overflow, 1.5, &rects),
            TrayDropTarget::BarInsert(0)
        );
    }

    #[test]
    fn ghost_surface_renders_borderless_icon_with_soft_silhouette_shadow() {
        // 16x16 solid white circle-like icon in BGRA.
        let mut bgra = vec![0u8; 16 * 16 * 4];
        for y in 2..14 {
            for x in 2..14 {
                let off = (y * 16 + x) * 4;
                bgra[off] = 255;
                bgra[off + 1] = 255;
                bgra[off + 2] = 255;
                bgra[off + 3] = 255;
            }
        }
        let icon = IconBitmap {
            width: 16,
            height: 16,
            bgra: std::sync::Arc::new(bgra),
        };
        let size = 80;
        let pixels = render_ghost_pixels(size, 2.0, Some(&icon), 1.0);
        assert_eq!(pixels.len(), (size * size) as usize);

        // Corners must be completely transparent (no gray background pill or border).
        assert_eq!(pixels[0], 0);
        assert_eq!(pixels[(size - 1) as usize], 0);
        assert_eq!(pixels[((size - 1) * size) as usize], 0);
        assert_eq!(pixels[(size * size - 1) as usize], 0);

        // Center pixel must contain the crisp opaque white icon.
        let center = pixels[((size / 2) * size + (size / 2)) as usize];
        assert_eq!(center, 0xFFFF_FFFF);

        // Just below the lifted icon (`42px` centered -> bottom edge at `y = 61`, icon inner
        // box ends around `y = 56`), silhouette drop shadow must have dark RGB=0 and non-zero alpha.
        let below = pixels[(60 * size + (size / 2)) as usize];
        let below_a = (below >> 24) & 0xff;
        assert!(below_a > 0 && below_a < 140, "expected soft shadow alpha, got {below_a}");
        assert_eq!(below & 0x00FF_FFFF, 0, "shadow RGB must be pure black");
    }
}

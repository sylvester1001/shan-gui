//! ShanGui's native Liquid Glass tray overflow (`^`) popup.
//!
//! Renders all non-promoted tray icons captured by single-host `tray_host` in a compact
//! 5-column Liquid Glass grid anchored directly above the `^` chevron button, reusing the
//! shared `GlassPlate` D3D11 compositor (`PlateSlot::Primary` for the grid and
//! `PlateSlot::Secondary` for the hovered icon tooltip).

use std::cell::{Cell, RefCell};
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Instant;

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        System::{LibraryLoader::GetModuleHandleW, SystemInformation::GetTickCount64},
        UI::{
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, GetDoubleClickTime, VK_ESCAPE, VK_LBUTTON, VK_RBUTTON,
            },
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DispatchMessageW, GetCursorPos,
                GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, HWND_MESSAGE,
                HWND_TOPMOST, IDC_ARROW, IsWindow, KillTimer, LoadCursorW, MA_NOACTIVATE, MSG,
                PostMessageW, RegisterClassW, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SetTimer,
                SetWindowDisplayAffinity, SetWindowPos, ShowWindow, TranslateMessage,
                WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONUP,
                WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_RBUTTONUP, WM_TIMER, WNDCLASSW,
                WINDOW_EX_STYLE, WINDOW_STYLE, WS_EX_LAYERED, WS_EX_NOACTIVATE,
                WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
    core::w,
};

use super::tray_drag::{self, TrayDragSource};
use super::tray_host::{
    TrayClickKind, TrayIconEntry, TrayIconKey, clear_overflow_icon_rects, dispatch_tray_click,
    dispatch_tray_hover, overflow_tray_icons, set_overflow_icon_rects, tray_host_generation,
};
use crate::{
    glass::bridge::{self, PlateRequest, PlateSlot, PopupKind},
    layout::PhysRect,
    taskbar::{
        menu::popup::{claim_menu_token, is_current_token, release_menu_token},
        popup::{
            canvas::{blit_icon_bilinear, fill_squircle, over_rounded},
            hit_window::{apply_hit_surface, point_of, track_leave},
            place::{MenuAnchor, gap_px, inflate, place_menu},
            text::{self, LabelPaint, fit_label_ellipsis},
        },
    },
    theme::{MenuLook, plate_outset_px},
    ui::text_shadow::composite_clear_text_layer_bgra,
};

const WM_MOUSELEAVE_MSG: u32 = 0x02A3;
const WM_APP_CMD: u32 = WM_APP + 0x35;
const TIMER_TICK: usize = 1;
const TIMER_TIP: usize = 2;
const TICK_MS: u32 = 32;
const TIP_DELAY_MS: u32 = 300;
const TOGGLE_DEBOUNCE_MS: u64 = 180;

const MAX_COLS: usize = 5;
const PAD_LOG: f32 = 8.0;
const CELL_LOG: f32 = 40.0;
const GAP_LOG: f32 = 2.0;
const ICON_LOG: f32 = 16.0;
const CELL_RADIUS_LOG: f32 = 10.0;
const EMPTY_W_LOG: f32 = 136.0;
const EMPTY_H_LOG: f32 = 38.0;

const TIP_PAD_X_LOG: f32 = 10.0;
const TIP_PAD_Y_LOG: f32 = 6.0;
const TIP_MIN_H_LOG: f32 = 28.0;
const TIP_MAX_W_LOG: f32 = 320.0;
const TIP_GAP_LOG: f32 = 6.0;

enum OverflowCmd {
    Open {
        token: u64,
        anchor: MenuAnchor,
        look: MenuLook,
    },
    Close,
}

static HOST_HWND: OnceLock<isize> = OnceLock::new();
static PENDING_CMD: Mutex<Option<OverflowCmd>> = Mutex::new(None);
static IS_OPEN: AtomicBool = AtomicBool::new(false);
static LAST_CLOSE_MS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
struct GridLayout {
    cols: usize,
    pad: i32,
    cell: i32,
    gap: i32,
    icon_sz: i32,
    width: i32,
    height: i32,
}

impl GridLayout {
    fn compute(count: usize, scale: f32) -> Self {
        let s = scale.max(1.0);
        let pad = (PAD_LOG * s).round().max(4.0) as i32;
        let cell = (CELL_LOG * s).round().max(28.0) as i32;
        let gap = (GAP_LOG * s).round().max(1.0) as i32;
        let icon_sz = (ICON_LOG * s).round().max(16.0) as i32;

        if count == 0 {
            return Self {
                cols: 1,
                pad,
                cell,
                gap,
                icon_sz,
                width: (EMPTY_W_LOG * s).round() as i32,
                height: (EMPTY_H_LOG * s).round() as i32,
            };
        }

        let cols = count.clamp(1, MAX_COLS);
        let rows = count.div_ceil(cols);
        let width = pad * 2 + cols as i32 * cell + (cols.saturating_sub(1) as i32) * gap;
        let height = pad * 2 + rows as i32 * cell + (rows.saturating_sub(1) as i32) * gap;
        Self {
            cols,
            pad,
            cell,
            gap,
            icon_sz,
            width,
            height,
        }
    }

    fn cell_local_rect(&self, idx: usize) -> (i32, i32, i32, i32) {
        let col = idx % self.cols.max(1);
        let row = idx / self.cols.max(1);
        let l = self.pad + col as i32 * (self.cell + self.gap);
        let t = self.pad + row as i32 * (self.cell + self.gap);
        (l, t, l + self.cell, t + self.cell)
    }

    fn hit_test(&self, count: usize, lx: i32, ly: i32) -> Option<usize> {
        if count == 0 {
            return None;
        }
        for idx in 0..count {
            let (l, t, r, b) = self.cell_local_rect(idx);
            if lx >= l && lx < r && ly >= t && ly < b {
                return Some(idx);
            }
        }
        None
    }
}

struct ActiveOverflow {
    hwnd: HWND,
    token: u64,
    generation: u64,
    tip_generation: u64,
    tip_idx: Option<usize>,
    anchor: MenuAnchor,
    work: PhysRect,
    look: MenuLook,
    scale: f32,
    layout: GridLayout,
    content: PhysRect,
    tray_gen: u64,
    drag_gen: u64,
    icons: Vec<TrayIconEntry>,
    hovered: Option<usize>,
    tracking_leave: bool,
    baseline_fg: isize,
    /// Foreground HWND opened by a hovered tray app (e.g. Feishu/WeChat unread-message
    /// hover card) while the overflow panel is open. Tracked separately from `baseline_fg`
    /// so closing that hover card and returning focus to `baseline_fg` does not dismiss `^`.
    hover_popup_fg: Option<isize>,
    /// Process ID of the tray icon most recently right-clicked inside `^` overflow so its
    /// native context menu taking foreground is adopted without dismissing the overflow panel.
    rclick_owner_pid: Option<u32>,
    opened_at: Instant,
    armed: bool,
    last_lclick_ms: u64,
    last_lclick_key: Option<TrayIconKey>,
}

thread_local! {
    static ACTIVE: RefCell<Option<ActiveOverflow>> = const { RefCell::new(None) };
    static HIT_HWND: Cell<HWND> = const { Cell::new(HWND(core::ptr::null_mut())) };
}

pub fn is_open() -> bool {
    IS_OPEN.load(Ordering::Acquire)
}

pub fn close_now() {
    if !is_open() {
        return;
    }
    post_cmd(OverflowCmd::Close);
}

/// Opens ShanGui's Liquid Glass `^` tray overflow popup when a bar tray icon is dragged
/// toward `^` or lifted above the bar (ignores toggle debounce and no-ops if already open).
pub fn open_for_drag(anchor: MenuAnchor, look: MenuLook) {
    if is_open() {
        return;
    }
    crate::taskbar::hover_tip::hide_now();
    let token = claim_menu_token();
    post_cmd(OverflowCmd::Open {
        token,
        anchor,
        look,
    });
}

/// Toggles ShanGui's Liquid Glass `^` tray overflow popup anchored above the chevron button.
pub fn toggle_tray_overflow(anchor: MenuAnchor, look: MenuLook) {
    if is_open() {
        post_cmd(OverflowCmd::Close);
        return;
    }
    let now = unsafe { GetTickCount64() };
    let last_close = LAST_CLOSE_MS.load(Ordering::Acquire);
    if last_close != 0 && now.saturating_sub(last_close) < TOGGLE_DEBOUNCE_MS {
        return;
    }
    crate::taskbar::hover_tip::hide_now();
    let token = claim_menu_token();
    post_cmd(OverflowCmd::Open {
        token,
        anchor,
        look,
    });
}

fn post_cmd(cmd: OverflowCmd) {
    let Some(host) = ensure_host_hwnd() else {
        if let OverflowCmd::Open { token, .. } = cmd {
            release_menu_token(token);
        }
        return;
    };
    if let Ok(mut slot) = PENDING_CMD.lock() {
        if let Some(OverflowCmd::Open { token, .. }) = slot.replace(cmd) {
            release_menu_token(token);
        }
    }
    unsafe {
        let _ = PostMessageW(Some(host), WM_APP_CMD, WPARAM(0), LPARAM(0));
    }
}

fn ensure_host_hwnd() -> Option<HWND> {
    let raw = *HOST_HWND.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<isize>(1);
        let spawned = std::thread::Builder::new()
            .name("glass-tray-overflow-host".into())
            .spawn(move || run_host_thread(tx));
        if spawned.is_err() {
            return 0;
        }
        rx.recv().unwrap_or(0)
    });
    (raw != 0).then_some(HWND(raw as *mut _))
}

unsafe fn create_hit_hwnd(h_inst: windows::Win32::Foundation::HMODULE) -> Option<HWND> {
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            w!("LiquidGlassTrayOverflow"),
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
    .ok()?;
    let _ = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) };
    Some(hwnd)
}

fn ensure_hit_hwnd() -> Option<HWND> {
    let existing = HIT_HWND.with(Cell::get);
    if !existing.is_invalid() && unsafe { IsWindow(Some(existing)).as_bool() } {
        return Some(existing);
    }
    let h_inst = unsafe { GetModuleHandleW(None) }.ok()?;
    let created = unsafe { create_hit_hwnd(h_inst)? };
    HIT_HWND.with(|c| c.set(created));
    Some(created)
}

fn run_host_thread(ready_tx: std::sync::mpsc::SyncSender<isize>) {
    let _com = crate::win32::com::ComGuard::sta();
    unsafe {
        let Ok(h_inst) = GetModuleHandleW(None) else {
            let _ = ready_tx.send(0);
            return;
        };
        let host_class = w!("LiquidGlassTrayOverflowHost");
        let _ = RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(host_wndproc),
            hInstance: h_inst.into(),
            lpszClassName: host_class,
            ..Default::default()
        });
        let hit_class = w!("LiquidGlassTrayOverflow");
        let _ = RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(hit_wndproc),
            hInstance: h_inst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: hit_class,
            ..Default::default()
        });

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
        if let Some(hit) = create_hit_hwnd(h_inst) {
            HIT_HWND.with(|c| c.set(hit));
        }
        let _ = ready_tx.send(host.0 as isize);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn host_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_APP_CMD {
        let cmd = PENDING_CMD.lock().ok().and_then(|mut s| s.take());
        match cmd {
            Some(OverflowCmd::Open {
                token,
                anchor,
                look,
            }) => open_overflow(token, anchor, look),
            Some(OverflowCmd::Close) => close_active(true),
            None => {}
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn monitor_work_area(anchor: &MenuAnchor) -> PhysRect {
    let pt = POINT {
        x: (anchor.button.left + anchor.button.right) / 2,
        y: anchor.bar_top,
    };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if GetMonitorInfoW(mon, &mut info).as_bool() {
            let r = info.rcWork;
            return PhysRect {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            };
        }
    }
    PhysRect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: anchor.bar_top,
    }
}

fn open_overflow(token: u64, anchor: MenuAnchor, look: MenuLook) {
    // Close any prior active overflow without premature GlassPlate close if morphing.
    close_active(false);
    if !is_current_token(token) {
        release_menu_token(token);
        return;
    }

    let Some(hwnd) = ensure_hit_hwnd() else {
        release_menu_token(token);
        return;
    };

    let scale = anchor.scale.max(1.0);
    let work = anchor.clamp_work_x(monitor_work_area(&anchor));
    let (tray_gen, icons) = overflow_tray_icons();
    let layout = GridLayout::compute(icons.len(), scale);
    let content = place_menu(
        anchor.button,
        layout.width,
        layout.height,
        work,
        anchor.bar_top,
        gap_px(scale),
    );
    let pad = plate_outset_px(look.material, scale);
    let plate = inflate(content, pad);
    let corner = (look.corners.radius * scale)
        .round()
        .min(content.width() as f32 * 0.5)
        .min(content.height() as f32 * 0.5);

    let pixels = rasterize_grid(&layout, &icons, None, None, &look, scale);
    let baseline_fg = unsafe { GetForegroundWindow().0 as isize };

    unsafe {
        apply_hit_surface(
            hwnd,
            content.left,
            content.top,
            content.width().max(1),
            content.height().max(1),
        );
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            content.left,
            content.top,
            content.width().max(1),
            content.height().max(1),
            SWP_NOACTIVATE,
        );
        let _ = ShowWindow(hwnd, SW_SHOWNA);
        let _ = SetTimer(Some(hwnd), TIMER_TICK, TICK_MS, None);
    }

    let generation = bridge::publish_open_with_overlay(
        PlateRequest {
            plate,
            content,
            corner_px: corner,
            corner_power: look.corners.power,
            scale,
            content_hwnd: hwnd.0 as isize,
            material: look.material,
            kind: PopupKind::Menu,
            anchor: Some(anchor.button),
        },
        content.width().max(1),
        content.height().max(1),
        pixels,
    );
    crate::taskbar::preview::handoff_to_menu();

    publish_cell_rects(&layout, content, &icons);

    ACTIVE.with(|slot| {
        *slot.borrow_mut() = Some(ActiveOverflow {
            hwnd,
            token,
            generation,
            tip_generation: 0,
            tip_idx: None,
            anchor,
            work,
            look,
            scale,
            layout,
            content,
            tray_gen,
            drag_gen: tray_drag::drag_generation(),
            icons,
            hovered: None,
            tracking_leave: false,
            baseline_fg,
            hover_popup_fg: None,
            rclick_owner_pid: None,
            opened_at: Instant::now(),
            armed: false,
            last_lclick_ms: 0,
            last_lclick_key: None,
        });
    });
    IS_OPEN.store(true, Ordering::Release);
}

fn close_active(emit_plate_close: bool) {
    let taken = ACTIVE.with(|slot| slot.borrow_mut().take());
    let Some(mut active) = taken else {
        IS_OPEN.store(false, Ordering::Release);
        return;
    };
    IS_OPEN.store(false, Ordering::Release);
    LAST_CLOSE_MS.store(unsafe { GetTickCount64() }, Ordering::Release);
    clear_overflow_icon_rects();

    if let Some(prev_idx) = active.hovered.take() {
        if let Some(entry) = active.icons.get(prev_idx) {
            let (sx, sy) = cursor_screen_pos();
            dispatch_tray_hover(entry, false, sx, sy);
        }
    }

    unsafe {
        let _ = KillTimer(Some(active.hwnd), TIMER_TICK);
        let _ = KillTimer(Some(active.hwnd), TIMER_TIP);
        let _ = ShowWindow(active.hwnd, SW_HIDE);
    }
    if active.tip_generation != 0 {
        bridge::publish_close_if_gen_in(PlateSlot::Secondary, active.tip_generation);
    }
    if emit_plate_close && active.generation != 0 {
        bridge::publish_close_if_gen(active.generation);
    }
    release_menu_token(active.token);
}

fn close_tip_only(active: &mut ActiveOverflow) {
    unsafe {
        let _ = KillTimer(Some(active.hwnd), TIMER_TIP);
    }
    if active.tip_generation != 0 {
        bridge::publish_close_if_gen_in(PlateSlot::Secondary, active.tip_generation);
        active.tip_generation = 0;
    }
    active.tip_idx = None;
}

fn show_tip_for_hovered(active: &mut ActiveOverflow) {
    let Some(idx) = active.hovered else {
        close_tip_only(active);
        return;
    };
    if crate::taskbar::menu::active_secondary_rect().is_some() {
        // `PlateSlot::Secondary` is currently owned by ShanGui's attached tray context menu.
        return;
    }
    let fg = unsafe { GetForegroundWindow().0 as isize };
    if fg != 0 && active.hover_popup_fg == Some(fg) {
        // The hovered tray app opened its own foreground hover card; keep our text
        // tooltip hidden so it does not overlap the app's popup.
        close_tip_only(active);
        return;
    }
    let Some(entry) = active.icons.get(idx) else {
        close_tip_only(active);
        return;
    };
    let raw_tip = entry.display_tooltip();
    let first_line = raw_tip.lines().next().unwrap_or("").trim();
    if first_line.is_empty() {
        close_tip_only(active);
        return;
    }

    let scale = active.scale;
    let pad_x = (TIP_PAD_X_LOG * scale).round() as i32;
    let pad_y = (TIP_PAD_Y_LOG * scale).round() as i32;
    let max_text_w = ((TIP_MAX_W_LOG * scale).round() as i32 - pad_x * 2).max(40);
    let label = fit_label_ellipsis(first_line, max_text_w, &active.look.fonts, scale);
    let (tw, th) = text::text_size(&label, &active.look.fonts, scale).unwrap_or((80, 18));
    let tip_w = (tw + pad_x * 2).max((36.0 * scale).round() as i32);
    let tip_h = (th + pad_y * 2).max((TIP_MIN_H_LOG * scale).round() as i32);

    let (cl, _, cr, _) = active.layout.cell_local_rect(idx);
    let cell_anchor = PhysRect {
        left: active.content.left + cl,
        top: active.content.top,
        right: active.content.left + cr,
        bottom: active.content.bottom,
    };
    let tip_gap = (TIP_GAP_LOG * scale).round().max(2.0) as i32;
    let tip_content = place_menu(
        cell_anchor,
        tip_w,
        tip_h,
        active.work,
        active.content.top,
        tip_gap,
    );
    let pad = plate_outset_px(active.look.material, scale);
    let tip_plate = inflate(tip_content, pad);
    let corner = (tip_content.height() as f32 * 0.5).min((12.0 * scale).round());

    let w = tip_content.width().max(1);
    let h = tip_content.height().max(1);
    let mut pixels = vec![0u32; (w as usize).saturating_mul(h as usize)];
    let labels = [LabelPaint {
        text: label,
        x: ((w - tw) / 2).max(pad_x) as f32,
        y: ((h - th) / 2).max(0) as f32,
        color: active.look.material.text,
    }];
    if active.look.material.text_shadow {
        let mut text_layer = vec![0u32; pixels.len()];
        if text::paint_labels(&mut text_layer, w, h, &labels, &active.look.fonts, scale).is_ok() {
            composite_clear_text_layer_bgra(&mut pixels, &text_layer, w as usize, h as usize, scale);
        }
    } else {
        let _ = text::paint_labels(&mut pixels, w, h, &labels, &active.look.fonts, scale);
    }

    let tip_gen = bridge::publish_open_with_overlay_for(
        PlateSlot::Secondary,
        PlateRequest {
            plate: tip_plate,
            content: tip_content,
            corner_px: corner,
            corner_power: active.look.corners.power,
            scale,
            content_hwnd: active.hwnd.0 as isize,
            material: active.look.material,
            kind: PopupKind::Tooltip,
            anchor: Some(cell_anchor),
        },
        w,
        h,
        pixels,
    );
    active.tip_generation = tip_gen;
    active.tip_idx = Some(idx);
}

fn publish_cell_rects(layout: &GridLayout, content: PhysRect, icons: &[TrayIconEntry]) {
    let mut rects = Vec::with_capacity(icons.len());
    for (idx, icon) in icons.iter().enumerate() {
        let (l, t, r, b) = layout.cell_local_rect(idx);
        rects.push((
            icon.key.clone(),
            PhysRect {
                left: content.left + l,
                top: content.top + t,
                right: content.left + r,
                bottom: content.top + b,
            },
        ));
    }
    set_overflow_icon_rects(content, rects);
}

fn rasterize_grid(
    layout: &GridLayout,
    icons: &[TrayIconEntry],
    hovered: Option<usize>,
    dragged_key: Option<&TrayIconKey>,
    look: &MenuLook,
    scale: f32,
) -> Vec<u32> {
    let w = layout.width.max(1);
    let h = layout.height.max(1);
    let mut pixels = vec![0u32; (w as usize).saturating_mul(h as usize)];

    if icons.is_empty() {
        let label = "没有隐藏的图标";
        let (tw, th) = text::text_size(label, &look.fonts, scale).unwrap_or((90, 18));
        let labels = [LabelPaint {
            text: label.to_string(),
            x: ((w - tw) / 2).max(4) as f32,
            y: ((h - th) / 2).max(0) as f32,
            color: look.material.text,
        }];
        if look.material.text_shadow {
            let mut text_layer = vec![0u32; pixels.len()];
            if text::paint_labels(&mut text_layer, w, h, &labels, &look.fonts, scale).is_ok() {
                composite_clear_text_layer_bgra(&mut pixels, &text_layer, w as usize, h as usize, scale);
            }
        } else {
            let _ = text::paint_labels(&mut pixels, w, h, &labels, &look.fonts, scale);
        }
        return pixels;
    }

    if let Some(hidx) = hovered {
        if hidx < icons.len() {
            let (l, t, r, b) = layout.cell_local_rect(hidx);
            fill_squircle(
                &mut pixels,
                w,
                h,
                l,
                t,
                r,
                b,
                (CELL_RADIUS_LOG * scale).round(),
                look.corners.power,
                look.material.hover_fill,
                over_rounded,
            );
        }
    }

    for (idx, entry) in icons.iter().enumerate() {
        let Some(ref bmp) = entry.icon_bitmap else {
            continue;
        };
        let opacity = if dragged_key.is_some_and(|k| k == &entry.key) {
            0.28
        } else {
            1.0
        };
        let (l, t, _, _) = layout.cell_local_rect(idx);
        let dx = l + (layout.cell - layout.icon_sz) / 2;
        let dy = t + (layout.cell - layout.icon_sz) / 2;
        blit_icon_bilinear(
            &mut pixels,
            w,
            h,
            bmp,
            dx,
            dy,
            layout.icon_sz,
            layout.icon_sz,
            opacity,
            over_rounded,
        );
    }
    pixels
}

fn republish_active_overlay(active: &ActiveOverflow) {
    let dragged = tray_drag::active_drag_visual();
    let dragged_key = dragged.as_ref().map(|v| &v.dragged_key);
    let pixels = rasterize_grid(
        &active.layout,
        &active.icons,
        active.hovered,
        dragged_key,
        &active.look,
        active.scale,
    );
    bridge::publish_overlay_for(
        active.generation,
        active.content.width().max(1),
        active.content.height().max(1),
        pixels,
    );
}

fn sync_live_tray_updates(active: &mut ActiveOverflow) {
    let latest_gen = tray_host_generation();
    if latest_gen == 0 || latest_gen == active.tray_gen {
        return;
    }
    let (sample_gen, icons) = overflow_tray_icons();
    active.tray_gen = sample_gen;
    let new_layout = GridLayout::compute(icons.len(), active.scale);
    let size_changed = new_layout.width != active.layout.width
        || new_layout.height != active.layout.height
        || new_layout.cols != active.layout.cols;
    active.icons = icons;
    if let Some(h) = active.hovered {
        if h >= active.icons.len() {
            active.hovered = None;
            close_tip_only(active);
        }
    }

    if size_changed {
        active.layout = new_layout;
        let content = place_menu(
            active.anchor.button,
            new_layout.width,
            new_layout.height,
            active.work,
            active.anchor.bar_top,
            gap_px(active.scale),
        );
        active.content = content;
        let pad = plate_outset_px(active.look.material, active.scale);
        let plate = inflate(content, pad);
        let corner = (active.look.corners.radius * active.scale)
            .round()
            .min(content.width() as f32 * 0.5)
            .min(content.height() as f32 * 0.5);
        let dragged = tray_drag::active_drag_visual();
        let dragged_key = dragged.as_ref().map(|v| &v.dragged_key);
        let pixels = rasterize_grid(
            &active.layout,
            &active.icons,
            active.hovered,
            dragged_key,
            &active.look,
            active.scale,
        );
        unsafe {
            apply_hit_surface(
                active.hwnd,
                content.left,
                content.top,
                content.width().max(1),
                content.height().max(1),
            );
            let _ = SetWindowPos(
                active.hwnd,
                Some(HWND_TOPMOST),
                content.left,
                content.top,
                content.width().max(1),
                content.height().max(1),
                SWP_NOACTIVATE,
            );
        }
        active.generation = bridge::publish_open_with_overlay(
            PlateRequest {
                plate,
                content,
                corner_px: corner,
                corner_power: active.look.corners.power,
                scale: active.scale,
                content_hwnd: active.hwnd.0 as isize,
                material: active.look.material,
                kind: PopupKind::Menu,
                anchor: Some(active.anchor.button),
            },
            content.width().max(1),
            content.height().max(1),
            pixels,
        );
        publish_cell_rects(&active.layout, active.content, &active.icons);
    } else {
        republish_active_overlay(active);
        publish_cell_rects(&active.layout, active.content, &active.icons);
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

fn hwnd_pid(hwnd_raw: isize) -> Option<u32> {
    if hwnd_raw == 0 {
        return None;
    }
    let mut pid = 0u32;
    unsafe {
        let _ = GetWindowThreadProcessId(HWND(hwnd_raw as *mut _), Some(&mut pid));
    }
    (pid != 0).then_some(pid)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ForegroundAction {
    Keep,
    AdoptHoverPopup,
    Dismiss,
}

fn evaluate_foreground_change(
    fg: isize,
    baseline_fg: isize,
    self_hwnd: isize,
    hover_popup_fg: Option<isize>,
    fg_pid: Option<u32>,
    hovered_pid: Option<u32>,
    rclick_owner_pid: Option<u32>,
) -> ForegroundAction {
    if fg == 0 || fg == baseline_fg || fg == self_hwnd || hover_popup_fg == Some(fg) {
        return ForegroundAction::Keep;
    }
    if fg_pid.is_some() && (fg_pid == hovered_pid || fg_pid == rclick_owner_pid) {
        return ForegroundAction::AdoptHoverPopup;
    }
    ForegroundAction::Dismiss
}

unsafe extern "system" fn hit_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            let (lx, ly) = point_of(lparam);
            let (sx, sy) = cursor_screen_pos();
            ACTIVE.with(|slot| {
                let mut guard = slot.borrow_mut();
                let Some(active) = guard.as_mut() else {
                    return;
                };
                if !active.tracking_leave {
                    track_leave(hwnd);
                    active.tracking_leave = true;
                }
                let hit = active.layout.hit_test(active.icons.len(), lx, ly);
                if hit != active.hovered {
                    if let Some(old) = active.hovered {
                        if let Some(old_entry) = active.icons.get(old) {
                            dispatch_tray_hover(old_entry, false, sx, sy);
                        }
                    }
                    active.hovered = hit;
                    republish_active_overlay(active);
                    if let Some(new_idx) = hit {
                        if let Some(new_entry) = active.icons.get(new_idx) {
                            dispatch_tray_hover(new_entry, true, sx, sy);
                        }
                        if crate::taskbar::menu::active_secondary_rect().is_none() {
                            if active.tip_generation != 0 {
                                show_tip_for_hovered(active);
                            } else {
                                unsafe {
                                    let _ = SetTimer(Some(hwnd), TIMER_TIP, TIP_DELAY_MS, None);
                                }
                            }
                        }
                    } else {
                        close_tip_only(active);
                    }
                }
            });
            return LRESULT(0);
        }
        WM_MOUSELEAVE_MSG => {
            let (sx, sy) = cursor_screen_pos();
            ACTIVE.with(|slot| {
                let mut guard = slot.borrow_mut();
                let Some(active) = guard.as_mut() else {
                    return;
                };
                active.tracking_leave = false;
                if let Some(old) = active.hovered.take() {
                    if let Some(old_entry) = active.icons.get(old) {
                        dispatch_tray_hover(old_entry, false, sx, sy);
                    }
                    republish_active_overlay(active);
                }
                close_tip_only(active);
            });
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let (lx, ly) = point_of(lparam);
            let (sx, sy) = cursor_screen_pos();
            ACTIVE.with(|slot| {
                let guard = slot.borrow();
                let Some(active) = guard.as_ref() else {
                    return;
                };
                let Some(idx) = active.layout.hit_test(active.icons.len(), lx, ly) else {
                    return;
                };
                let Some(entry) = active.icons.get(idx) else {
                    return;
                };
                if !entry.is_self {
                    tray_drag::arm_drag(
                        TrayDragSource::Overflow,
                        entry.clone(),
                        sx,
                        sy,
                        active.scale,
                        None,
                    );
                }
            });
            return LRESULT(0);
        }
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
            if msg == WM_LBUTTONUP
                && (tray_drag::is_dragging() || tray_drag::was_recent_drag_end())
            {
                return LRESULT(0);
            }
            let (lx, ly) = point_of(lparam);
            let (sx, sy) = cursor_screen_pos();
            let action = ACTIVE.with(|slot| {
                let mut guard = slot.borrow_mut();
                let active = guard.as_mut()?;
                let idx = active.layout.hit_test(active.icons.len(), lx, ly)?;
                let entry = active.icons.get(idx)?.clone();
                let kind = match msg {
                    WM_LBUTTONUP => {
                        let now = unsafe { GetTickCount64() };
                        let dbl_ms = unsafe { GetDoubleClickTime() } as u64;
                        let is_dbl = active.last_lclick_key.as_ref() == Some(&entry.key)
                            && now.saturating_sub(active.last_lclick_ms) <= dbl_ms;
                        active.last_lclick_ms = now;
                        active.last_lclick_key = Some(entry.key.clone());
                        if is_dbl {
                            TrayClickKind::DoubleLeft
                        } else {
                            TrayClickKind::Left
                        }
                    }
                    WM_RBUTTONUP => TrayClickKind::Right,
                    _ => TrayClickKind::Middle,
                };
                if kind == TrayClickKind::Right && entry.is_self {
                    // Hand off `PlateSlot::Secondary` directly from any visible hover tooltip
                    // to ShanGui's attached tray menu (zero 1-frame close flicker) while
                    // keeping `^` overflow open on `PlateSlot::Primary`.
                    unsafe {
                        let _ = KillTimer(Some(active.hwnd), TIMER_TIP);
                    }
                    active.tip_generation = 0;
                    active.tip_idx = None;
                    let menu_anchor = MenuAnchor {
                        button: PhysRect {
                            left: sx - 1,
                            top: sy - 1,
                            right: sx + 1,
                            bottom: sy + 1,
                        },
                        bar_left: sx,
                        bar_right: sx,
                        bar_top: sy,
                        scale: active.scale,
                    };
                    return Some((
                        entry,
                        kind,
                        Some((active.token, active.look.clone(), menu_anchor)),
                    ));
                }
                if kind == TrayClickKind::Right {
                    // Keep `^` overflow open while a third-party tray icon opens its own
                    // context menu (matching Windows 11 native tray): hide our text tooltip
                    // and record the icon's PID so its foreground context menu is adopted.
                    close_tip_only(active);
                    active.rclick_owner_pid = hwnd_pid(entry.key.hwnd_raw);
                }
                Some((entry, kind, None))
            });

            if let Some((entry, kind, attached_self)) = action {
                if let Some((token, look, menu_anchor)) = attached_self {
                    let takeover_active = super::shell_bar::is_takeover_active();
                    crate::taskbar::menu::request_tray_icon_menu_attached(
                        takeover_active,
                        menu_anchor,
                        look,
                        token,
                    );
                    return LRESULT(0);
                }
                match kind {
                    TrayClickKind::Left | TrayClickKind::DoubleLeft => {
                        close_active(true);
                    }
                    TrayClickKind::Right | TrayClickKind::Middle => {}
                }
                dispatch_tray_click(&entry, kind, sx, sy);
            }
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == TIMER_TIP => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_TIP);
            }
            ACTIVE.with(|slot| {
                if let Some(active) = slot.borrow_mut().as_mut() {
                    show_tip_for_hovered(active);
                }
            });
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == TIMER_TICK => {
            enum TickAction {
                None,
                CloseSilent,
                CloseAndHidePlate,
            }
            let act = ACTIVE.with(|slot| {
                let mut guard = slot.borrow_mut();
                let Some(active) = guard.as_mut() else {
                    return TickAction::None;
                };
                if !is_current_token(active.token) {
                    return TickAction::CloseSilent;
                }
                if is_key_down(VK_ESCAPE.0 as i32) {
                    return TickAction::CloseAndHidePlate;
                }
                let dragging = tray_drag::is_dragging();
                let armed_or_dragging = tray_drag::is_armed_or_dragging();
                if dragging {
                    close_tip_only(active);
                }
                let latest_drag_gen = tray_drag::drag_generation();
                if latest_drag_gen != active.drag_gen {
                    active.drag_gen = latest_drag_gen;
                    republish_active_overlay(active);
                }
                let ldown = is_key_down(VK_LBUTTON.0 as i32);
                let rdown = is_key_down(VK_RBUTTON.0 as i32);
                if !active.armed {
                    if !ldown && !rdown && active.opened_at.elapsed().as_millis() >= 60 {
                        active.armed = true;
                    }
                } else if !armed_or_dragging
                    && !tray_drag::was_recent_drag_end()
                    && (ldown || rdown)
                {
                    let (sx, sy) = cursor_screen_pos();
                    let inside = sx >= active.content.left
                        && sx < active.content.right
                        && sy >= active.content.top
                        && sy < active.content.bottom;
                    let in_attached_menu = crate::taskbar::menu::active_secondary_rect()
                        .is_some_and(|r| sx >= r.left && sx < r.right && sy >= r.top && sy < r.bottom);
                    if !inside && !in_attached_menu {
                        return TickAction::CloseAndHidePlate;
                    }
                }
                let fg = unsafe { GetForegroundWindow().0 as isize };
                if active.armed
                    && fg != 0
                    && fg != active.baseline_fg
                    && fg != active.hwnd.0 as isize
                    && active.hover_popup_fg != Some(fg)
                {
                    let fg_pid = hwnd_pid(fg);
                    let hovered_pid = active
                        .hovered
                        .and_then(|idx| active.icons.get(idx))
                        .and_then(|entry| hwnd_pid(entry.key.hwnd_raw));
                    match evaluate_foreground_change(
                        fg,
                        active.baseline_fg,
                        active.hwnd.0 as isize,
                        active.hover_popup_fg,
                        fg_pid,
                        hovered_pid,
                        active.rclick_owner_pid,
                    ) {
                        ForegroundAction::Keep => {}
                        ForegroundAction::AdoptHoverPopup => {
                            active.hover_popup_fg = Some(fg);
                            close_tip_only(active);
                        }
                        ForegroundAction::Dismiss => {
                            return TickAction::CloseAndHidePlate;
                        }
                    }
                }
                sync_live_tray_updates(active);
                TickAction::None
            });
            match act {
                TickAction::None => {}
                TickAction::CloseSilent => close_active(false),
                TickAction::CloseAndHidePlate => close_active(true),
            }
            return LRESULT(0);
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreground_policy_preserves_tray_when_hovered_app_opens_hover_card() {
        let baseline = 0x1000;
        let overflow = 0x2000;
        let feishu_popup = 0x3000;
        let other_app = 0x4000;

        // Unchanged foreground stays open.
        assert_eq!(
            evaluate_foreground_change(baseline, baseline, overflow, None, None, Some(42), None),
            ForegroundAction::Keep
        );

        // Hovered tray app (pid=42) opens its own message card and takes foreground -> adopt.
        assert_eq!(
            evaluate_foreground_change(
                feishu_popup,
                baseline,
                overflow,
                None,
                Some(42),
                Some(42),
                None,
            ),
            ForegroundAction::AdoptHoverPopup
        );

        // Right-clicked third-party tray app (pid=88) takes foreground even after cursor leaves
        // the tray grid into its context menu -> adopt without dismissing overflow.
        assert_eq!(
            evaluate_foreground_change(
                feishu_popup,
                baseline,
                overflow,
                None,
                Some(88),
                None,
                Some(88),
            ),
            ForegroundAction::AdoptHoverPopup
        );

        // Cursor moves into Feishu's message card (hovered becomes None) while card stays fg -> keep.
        assert_eq!(
            evaluate_foreground_change(
                feishu_popup,
                baseline,
                overflow,
                Some(feishu_popup),
                None,
                None,
                None,
            ),
            ForegroundAction::Keep
        );

        // User moves from Feishu to another tray icon; Feishu closes its card and Windows
        // restores focus to `baseline` -> still Keep (no premature tray close!).
        assert_eq!(
            evaluate_foreground_change(
                baseline,
                baseline,
                overflow,
                Some(feishu_popup),
                None,
                Some(99),
                Some(88),
            ),
            ForegroundAction::Keep
        );

        // Switching foreground to an unrelated third app -> Dismiss immediately.
        assert_eq!(
            evaluate_foreground_change(
                other_app,
                baseline,
                overflow,
                Some(feishu_popup),
                Some(777),
                Some(42),
                Some(88),
            ),
            ForegroundAction::Dismiss
        );
    }
}

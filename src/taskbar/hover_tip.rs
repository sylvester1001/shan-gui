//! Liquid Glass hover tooltip hosted on the shared `GlassPlate` D3D11 swap chain.
//!
//! Uses a lightweight `HWND_MESSAGE` timer thread (zero visible Win32/GDI windows and zero
//! extra GPU resources). Labels are rendered via the shared DirectWrite popup pipeline
//! (`Google Sans Flex` + CJK fallback + Clear dual-layer Gaussian text shadows) and
//! strictly centered above each taskbar button's physical anchor rect.

use std::collections::VecDeque;
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};

use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, HWND_MESSAGE,
            KillTimer, MSG, PostMessageW, RegisterClassW, SetTimer, TranslateMessage, WM_TIMER,
            WNDCLASSW, WINDOW_EX_STYLE, WINDOW_STYLE,
        },
    },
    core::w,
};

use crate::{
    glass::bridge::{self, PlateRequest, PopupKind},
    layout::PhysRect,
    taskbar::popup::{
        place::{MenuAnchor, gap_px, inflate},
        text::{self, LabelPaint},
    },
    theme::{MenuLook, plate_outset_px},
    ui::text_shadow::composite_clear_text_layer_bgra,
};

const WM_APP_COMMAND: u32 = 0x8001;
const TIMER_SHOW: usize = 1;
const TIMER_HIDE: usize = 2;

/// Matches Windows 11 native taskbar hover delay (`SPI_GETMOUSEHOVERTIME` = 400ms).
const SHOW_DELAY_MS: u32 = 400;
/// Grace window when crossing small inter-button gaps so adjacent tooltips morph seamlessly.
const HIDE_GRACE_MS: u32 = 90;

const PAD_X_LOGICAL: f32 = 12.0;
const PAD_Y_LOGICAL: f32 = 7.0;
const MULTI_PAD_X_LOGICAL: f32 = 14.0;
const MULTI_PAD_Y_LOGICAL: f32 = 10.0;
const LINE_GAP_LOGICAL: f32 = 2.0;
const PARA_GAP_LOGICAL: f32 = 10.0;
const MIN_HEIGHT_LOGICAL: f32 = 30.0;
const MAX_WIDTH_LOGICAL: f32 = 420.0;

#[derive(Clone)]
pub struct HoverTipTarget {
    pub key: String,
    pub text: String,
    pub anchor: MenuAnchor,
    pub look: MenuLook,
}

enum TipCommand {
    HoverEnter(HoverTipTarget),
    HoverLeave(String),
    HideNow,
    HandoffToPopup,
}

struct ActiveTip {
    key: String,
    generation: u64,
}

#[derive(Default)]
struct HostState {
    host_hwnd_raw: isize,
    pending: Option<HoverTipTarget>,
    active: Option<ActiveTip>,
}

impl HostState {
    fn host_hwnd(&self) -> HWND {
        HWND(self.host_hwnd_raw as *mut core::ffi::c_void)
    }
}

static HOST_HWND: OnceLock<isize> = OnceLock::new();
static COMMAND_QUEUE: Mutex<VecDeque<TipCommand>> = Mutex::new(VecDeque::new());
static TIP_VISIBLE: AtomicBool = AtomicBool::new(false);
static HOST_STATE: OnceLock<Mutex<HostState>> = OnceLock::new();

fn host_state() -> &'static Mutex<HostState> {
    HOST_STATE.get_or_init(|| Mutex::new(HostState::default()))
}

fn post_command(cmd: TipCommand) {
    let Some(host) = ensure_host_hwnd() else {
        return;
    };
    if let Ok(mut q) = COMMAND_QUEUE.lock() {
        q.push_back(cmd);
    }
    unsafe {
        let _ = PostMessageW(Some(host), WM_APP_COMMAND, WPARAM(0), LPARAM(0));
    }
}

fn ensure_host_hwnd() -> Option<HWND> {
    let raw = *HOST_HWND.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<isize>(1);
        let spawned = std::thread::Builder::new()
            .name("glass-hover-tip".to_string())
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

/// Schedules or morphs the Liquid Glass tooltip above `target.anchor`.
pub fn hover_enter(target: HoverTipTarget) {
    if target.text.trim().is_empty() {
        return;
    }
    post_command(TipCommand::HoverEnter(target));
}

/// Starts the short grace timer when leaving a hovered button.
pub fn hover_leave(key: &str) {
    post_command(TipCommand::HoverLeave(key.to_string()));
}

/// Immediately dismisses any pending or active tooltip and closes its glass plate if still owned.
pub fn hide_now() {
    TIP_VISIBLE.store(false, Ordering::Release);
    if HOST_HWND.get().is_none() {
        return;
    }
    post_command(TipCommand::HideNow);
}

/// Cancels tooltip state without sending a close to `GlassPlate` so an incoming preview or
/// context menu can take over the shared plate cleanly without a close/reopen flicker.
pub fn handoff_to_popup() {
    TIP_VISIBLE.store(false, Ordering::Release);
    if HOST_HWND.get().is_none() {
        return;
    }
    post_command(TipCommand::HandoffToPopup);
}

/// Returns `true` while a tooltip is actively shown on the shared glass plate.
pub fn is_visible() -> bool {
    TIP_VISIBLE.load(Ordering::Acquire)
}

fn run_host_thread(ready_tx: std::sync::mpsc::SyncSender<isize>) {
    unsafe {
        let Ok(h_inst) = GetModuleHandleW(None) else {
            let _ = ready_tx.send(0);
            return;
        };
        let h_inst: HINSTANCE = h_inst.into();
        let class_name = w!("LiquidGlassHoverTipHost");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(host_wndproc),
            hInstance: h_inst,
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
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

        if let Ok(mut st) = host_state().lock() {
            st.host_hwnd_raw = hwnd.0 as isize;
        }
        let _ = ready_tx.send(hwnd.0 as isize);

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
    match msg {
        WM_APP_COMMAND => {
            let cmds: Vec<TipCommand> = COMMAND_QUEUE
                .lock()
                .map(|mut q| q.drain(..).collect())
                .unwrap_or_default();
            if let Ok(mut state) = host_state().lock() {
                for cmd in cmds {
                    handle_command(&mut state, cmd);
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if let Ok(mut state) = host_state().lock() {
                handle_timer(&mut state, wparam.0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn handle_command(state: &mut HostState, cmd: TipCommand) {
    match cmd {
        TipCommand::HoverEnter(target) => {
            if crate::taskbar::menu::is_open()
                || crate::taskbar::fullscreen::is_fullscreen_hidden()
            {
                return;
            }
            unsafe {
                let _ = KillTimer(Some(state.host_hwnd()), TIMER_HIDE);
            }

            // If an active preview is open and the cursor's velocity vector is actively
            // aiming upward toward that preview, defer tooltip handoff briefly so diagonal
            // brushing never hijacks it (horizontal sweeps to neighbor icons stay 0ms).
            let handed_off_from_preview = crate::taskbar::preview::is_open();
            if handed_off_from_preview && crate::taskbar::preview::should_defer_neighbor_hover() {
                state.pending = Some(target);
                unsafe {
                    let _ = SetTimer(Some(state.host_hwnd()), TIMER_SHOW, 150, None);
                }
                return;
            }
            if handed_off_from_preview {
                crate::taskbar::preview::handoff_to_menu();
            }

            if let Some(active) = state.active.as_ref() {
                if active.key == target.key && !bridge::is_closing_for(active.generation) {
                    // Already showing this exact button; cancel any pending hide and stay put.
                    state.pending = None;
                    return;
                }
                // Adjacent button switch while tooltip is visible -> morph immediately (0ms).
                unsafe {
                    let _ = KillTimer(Some(state.host_hwnd()), TIMER_SHOW);
                }
                state.pending = None;
                publish_tooltip(state, target);
            } else if handed_off_from_preview {
                unsafe {
                    let _ = KillTimer(Some(state.host_hwnd()), TIMER_SHOW);
                }
                state.pending = None;
                publish_tooltip(state, target);
            } else {
                state.pending = Some(target);
                unsafe {
                    let _ = SetTimer(Some(state.host_hwnd()), TIMER_SHOW, SHOW_DELAY_MS, None);
                }
            }
        }
        TipCommand::HoverLeave(key) => {
            if state
                .pending
                .as_ref()
                .is_some_and(|pending| pending.key == key)
            {
                state.pending = None;
                unsafe {
                    let _ = KillTimer(Some(state.host_hwnd()), TIMER_SHOW);
                }
            }
            if state.active.as_ref().is_some_and(|active| active.key == key) {
                unsafe {
                    let _ = SetTimer(Some(state.host_hwnd()), TIMER_HIDE, HIDE_GRACE_MS, None);
                }
            }
        }
        TipCommand::HideNow => {
            dismiss_tooltip(state, true);
        }
        TipCommand::HandoffToPopup => {
            dismiss_tooltip(state, false);
        }
    }
}

fn handle_timer(state: &mut HostState, id: usize) {
    match id {
        TIMER_SHOW => {
            unsafe {
                let _ = KillTimer(Some(state.host_hwnd()), TIMER_SHOW);
            }
            let Some(target) = state.pending.take() else {
                return;
            };
            if crate::taskbar::menu::is_open()
                || crate::taskbar::fullscreen::is_fullscreen_hidden()
            {
                return;
            }
            if crate::taskbar::preview::is_open() {
                // Only hand off from an open preview if the cursor is genuinely still
                // resting on this tooltip's button and not inside the preview/anchor.
                if crate::taskbar::preview::cursor_in_active_direct_zone()
                    || !crate::taskbar::preview::cursor_in_rect(target.anchor.button)
                {
                    return;
                }
                crate::taskbar::preview::handoff_to_menu();
            }
            publish_tooltip(state, target);
        }
        TIMER_HIDE => {
            unsafe {
                let _ = KillTimer(Some(state.host_hwnd()), TIMER_HIDE);
            }
            dismiss_tooltip(state, true);
        }
        _ => {}
    }
}

fn dismiss_tooltip(state: &mut HostState, close_plate: bool) {
    state.pending = None;
    unsafe {
        let _ = KillTimer(Some(state.host_hwnd()), TIMER_SHOW);
        let _ = KillTimer(Some(state.host_hwnd()), TIMER_HIDE);
    }
    TIP_VISIBLE.store(false, Ordering::Release);
    if let Some(active) = state.active.take() {
        if close_plate {
            bridge::publish_close_if_gen(active.generation);
        }
    }
}

fn monitor_rect_for_anchor(anchor: &MenuAnchor) -> PhysRect {
    let cx = (anchor.button.left + anchor.button.right) / 2;
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let mon = unsafe {
        MonitorFromPoint(
            POINT {
                x: cx,
                y: anchor.bar_top,
            },
            MONITOR_DEFAULTTONEAREST,
        )
    };
    if unsafe { GetMonitorInfoW(mon, &mut mi) }.as_bool() {
        PhysRect {
            left: mi.rcMonitor.left,
            top: mi.rcMonitor.top,
            right: mi.rcMonitor.right,
            bottom: mi.rcMonitor.bottom,
        }
    } else {
        PhysRect {
            left: 0,
            top: 0,
            right: (anchor.button.right + 400).max(1920),
            bottom: (anchor.bar_top + 100).max(1080),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TipLine {
    pub text: String,
    pub x: i32,
    pub y: i32,
}

/// Computes the strictly button-centered physical content rect and line positions for
/// either a single-line centered tag or a Win11-style left-aligned multiline tooltip.
pub(crate) fn compute_multiline_tooltip_layout(
    measured: &[(Option<String>, i32, i32)],
    button: PhysRect,
    bar_top: i32,
    monitor: PhysRect,
    scale: f32,
) -> (PhysRect, Vec<TipLine>) {
    let scale = scale.max(1.0);
    let is_multiline = measured.len() > 1;
    let pad_x = ((if is_multiline {
        MULTI_PAD_X_LOGICAL
    } else {
        PAD_X_LOGICAL
    }) * scale)
        .round() as i32;
    let pad_y = ((if is_multiline {
        MULTI_PAD_Y_LOGICAL
    } else {
        PAD_Y_LOGICAL
    }) * scale)
        .round() as i32;
    let line_gap = (LINE_GAP_LOGICAL * scale).round() as i32;
    let para_gap = (PARA_GAP_LOGICAL * scale).round() as i32;
    let min_h = (MIN_HEIGHT_LOGICAL * scale).round() as i32;
    let gap = gap_px(scale);

    let max_text_w = measured
        .iter()
        .filter_map(|(txt, w, _)| txt.as_ref().map(|_| *w))
        .max()
        .unwrap_or(1)
        .max(1);

    let mut content_h = 0i32;
    let mut prev_was_text = false;
    let mut positioned = Vec::with_capacity(measured.len());

    for (line, w, h) in measured {
        if let Some(text) = line {
            if prev_was_text {
                content_h += line_gap;
            }
            positioned.push((text.clone(), *w, content_h));
            content_h += (*h).max(1);
            prev_was_text = true;
        } else if prev_was_text {
            content_h += para_gap;
            prev_was_text = false;
        }
    }

    let max_w = monitor
        .width()
        .max(1)
        .min((MAX_WIDTH_LOGICAL * scale).round() as i32);
    let w = (max_text_w + pad_x * 2).min(max_w).max(1);
    let h = (content_h + pad_y * 2).max(min_h);

    let center_x = (button.left + button.right) / 2;
    let min_x = monitor.left;
    let max_x = (monitor.right - w).max(min_x);
    let left = (center_x - w / 2).clamp(min_x, max_x);
    let top = (bar_top - h - gap).max(monitor.top + gap);

    let content = PhysRect {
        left,
        top,
        right: left + w,
        bottom: top + h,
    };

    let y_base = if is_multiline {
        pad_y
    } else {
        ((h - content_h) / 2).max(0)
    };
    let lines = positioned
        .into_iter()
        .map(|(text, line_w, rel_y)| {
            let x = if is_multiline {
                pad_x
            } else {
                ((w - line_w) / 2).max(pad_x / 2)
            };
            TipLine {
                text,
                x,
                y: y_base + rel_y,
            }
        })
        .collect();

    (content, lines)
}

fn rasterize_tooltip_lines(
    lines: &[TipLine],
    width: i32,
    height: i32,
    look: &MenuLook,
    scale: f32,
) -> Vec<u32> {
    let len = (width.max(0) as usize).saturating_mul(height.max(0) as usize);
    let mut pixels = vec![0u32; len];
    if len == 0 || lines.is_empty() {
        return pixels;
    }

    let labels: Vec<LabelPaint> = lines
        .iter()
        .map(|line| LabelPaint {
            text: line.text.clone(),
            x: line.x as f32,
            y: line.y as f32,
            color: look.material.text,
        })
        .collect();

    if look.material.text_shadow {
        let mut text_layer = vec![0u32; len];
        if let Err(err) =
            text::paint_labels(&mut text_layer, width, height, &labels, &look.fonts, scale)
        {
            log::warn!("[tooltip] text draw failed: {err:#}");
        } else {
            composite_clear_text_layer_bgra(
                &mut pixels,
                &text_layer,
                width as usize,
                height as usize,
                scale,
            );
        }
    } else if let Err(err) =
        text::paint_labels(&mut pixels, width, height, &labels, &look.fonts, scale)
    {
        log::warn!("[tooltip] text draw failed: {err:#}");
    }

    pixels
}

fn publish_tooltip(state: &mut HostState, target: HoverTipTarget) {
    let scale = target.anchor.scale.max(1.0);
    let monitor = target
        .anchor
        .clamp_work_x(monitor_rect_for_anchor(&target.anchor));
    let raw_lines: Vec<&str> = target.text.lines().collect();
    let is_multiline = raw_lines.len() > 1;
    let pad_x = ((if is_multiline {
        MULTI_PAD_X_LOGICAL
    } else {
        PAD_X_LOGICAL
    }) * scale)
        .round() as i32;
    let max_text_w = (monitor
        .width()
        .max(1)
        .min((MAX_WIDTH_LOGICAL * scale).round() as i32)
        - pad_x * 2)
        .max(24);

    let fallback_line_h = (16.0 * scale).round() as i32;
    let mut measured = Vec::with_capacity(raw_lines.len());
    for raw in raw_lines {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            measured.push((None, 0, 0));
        } else {
            let fitted = text::fit_label_ellipsis(trimmed, max_text_w, &target.look.fonts, scale);
            let (tw, th) = text::text_size(&fitted, &target.look.fonts, scale)
                .unwrap_or(((80.0 * scale).round() as i32, fallback_line_h));
            measured.push((Some(fitted), tw, th));
        }
    }

    let (content, lines) = compute_multiline_tooltip_layout(
        &measured,
        target.anchor.button,
        target.anchor.bar_top,
        monitor,
        scale,
    );
    let width = content.width().max(1);
    let height = content.height().max(1);
    let pixels = rasterize_tooltip_lines(&lines, width, height, &target.look, scale);

    let pad = plate_outset_px(target.look.material, scale);
    let plate = inflate(content, pad);
    let corner_px = (target.look.corners.radius * scale)
        .min(height as f32 * 0.45)
        .max(2.0);

    let request = PlateRequest {
        plate,
        content,
        corner_px,
        corner_power: target.look.corners.power,
        scale,
        material: target.look.material,
        content_hwnd: 0,
        kind: PopupKind::Tooltip,
        anchor: Some(target.anchor.button),
    };
    let generation = bridge::publish_open_with_overlay(request, width, height, pixels);
    state.active = Some(ActiveTip {
        key: target.key,
        generation,
    });
    TIP_VISIBLE.store(true, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tooltip_layout_centers_single_line_and_left_aligns_multiline_paragraphs() {
        let mon = PhysRect {
            left: 12,
            top: 0,
            right: 1908,
            bottom: 1080,
        };
        let mid_btn = PhysRect {
            left: 900,
            top: 1020,
            right: 950,
            bottom: 1070,
        };
        let single = [(Some("计算器".to_string()), 100, 16)];
        let (content, lines) = compute_multiline_tooltip_layout(&single, mid_btn, 1020, mon, 1.0);
        // Button center is 925; tooltip center must be exactly 925.
        assert_eq!((content.left + content.right) / 2, 925);
        assert_eq!(content.bottom, 1020 - 8);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].x, (content.width() - 100) / 2);
        assert_eq!(lines[0].y, (content.height() - 16) / 2);

        // Far-left Start button clamps flush with the floating bar's left edge (12px).
        let left_btn = PhysRect {
            left: 16,
            top: 1020,
            right: 56,
            bottom: 1070,
        };
        let wide = [(Some("长名称应用".to_string()), 140, 16)];
        let (left_content, _) = compute_multiline_tooltip_layout(&wide, left_btn, 1020, mon, 1.0);
        assert_eq!(left_content.left, 12);

        // Far-right Clock multiline tooltip clamps flush with the floating bar's right edge (1908px).
        let right_btn = PhysRect {
            left: 1850,
            top: 1020,
            right: 1904,
            bottom: 1070,
        };
        let multi = [
            (Some("2026年12月14日".to_string()), 110, 16),
            (None, 0, 0),
            (Some("周一 12:41 (本地时间)".to_string()), 160, 16),
        ];
        let (right_content, multi_lines) =
            compute_multiline_tooltip_layout(&multi, right_btn, 1020, mon, 1.0);
        assert_eq!(right_content.right, 1908);
        assert_eq!(multi_lines.len(), 2);
        assert_eq!(multi_lines[0].x, multi_lines[1].x);
        // Second paragraph sits below line 0 height (16) + paragraph gap (10)
        assert_eq!(multi_lines[1].y - multi_lines[0].y, 26);
    }
}

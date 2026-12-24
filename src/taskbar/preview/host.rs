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

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE, VK_LBUTTON, VK_RBUTTON},
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DispatchMessageW, GetCursorPos, GetMessageW,
                HWND_MESSAGE, HWND_TOPMOST, IDC_ARROW, KillTimer, LoadCursorW, MSG, PostMessageW,
                RegisterClassW, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetTimer,
                SetWindowDisplayAffinity, SetWindowPos, ShowWindow, TranslateMessage,
                WDA_EXCLUDEFROMCAPTURE, WM_TIMER, WNDCLASSW, WINDOW_EX_STYLE, WINDOW_STYLE,
                WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
    core::w,
};

use super::input::{build_render_items, hit_wndproc, hover_glow_for_hit, republish_overlay};
use super::layout::{
    PreviewHit, PreviewMode, compute_layout, cursor_in_bridge_zone, cursor_in_direct_zone,
    hit_test, is_cursor_aiming_at_preview,
};
use super::render::rasterize_preview;
use super::state::{
    AIM_SWITCH_DELAY_MS, ActiveBridgeZone, ActivePreview, CLOSE_MAX_MS, HIDE_GRACE_MS, HOST_STATE,
    HostState, OPEN_DELAY_MS, PreviewCommand, PreviewTarget, TICK_INTERVAL_MS, TIMER_HIDE,
    TIMER_OPEN, TIMER_TICK, WM_APP_COMMAND, enqueue_command, record_and_trail_origin,
    set_active_bridge, set_open, take_commands, update_active_anchor,
};
use super::thumbs::{ensure_thumb_pool, ensure_thumbs_above_hit, thumb_wndproc};
use crate::glass::bridge::{self, PlateRequest};
use crate::layout::PhysRect;
use crate::taskbar::popup::{
    IconBitmap,
    hit_window::apply_hit_surface,
    place::{MenuAnchor, inflate},
};
use crate::theme::MenuLook;

static HOST_HWND: OnceLock<isize> = OnceLock::new();

pub(super) fn post_command(cmd: PreviewCommand) {
    let Some(host) = ensure_host_hwnd() else {
        return;
    };
    enqueue_command(cmd);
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

fn run_host_thread(ready_tx: std::sync::mpsc::SyncSender<isize>) {
    unsafe {
        let Ok(h_inst) = GetModuleHandleW(None) else {
            let _ = ready_tx.send(0);
            return;
        };
        let h_inst: HINSTANCE = h_inst.into();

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

unsafe extern "system" fn host_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_APP_COMMAND => {
            let commands = take_commands();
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

fn handle_command(state: &mut HostState, cmd: PreviewCommand) {
    match cmd {
        PreviewCommand::HoverEnter(target) => {
            if target.windows.is_empty()
                || crate::taskbar::menu::is_open()
                || crate::taskbar::fullscreen::is_fullscreen_hidden()
            {
                return;
            }
            let handed_off_from_tip = crate::taskbar::hover_tip::is_visible();
            if handed_off_from_tip {
                crate::taskbar::hover_tip::handoff_to_popup();
            } else {
                crate::taskbar::hover_tip::hide_now();
            }
            unsafe {
                let _ = KillTimer(Some(state.host_hwnd), TIMER_HIDE);
            }
            if let Some(active) = state.active.as_mut() {
                if active.closing_since.is_none() && active.target.key != target.key {
                    if super::should_defer_neighbor_hover() {
                        // Cursor velocity is actively aiming upward toward the open preview:
                        // defer neighbor switch briefly so diagonal brushing never hijacks it,
                        // while horizontal sweeps remain 0ms instant.
                        state.pending_open = Some(target);
                        unsafe {
                            let _ = SetTimer(
                                Some(state.host_hwnd),
                                TIMER_OPEN,
                                AIM_SWITCH_DELAY_MS,
                                None,
                            );
                        }
                        return;
                    }
                }
                active.hide_armed = false;
                if active.closing_since.is_some() || active.target.key != target.key {
                    // Already visible (or fading out) and not aiming at the old preview:
                    // 0ms seamless horizontal switch!
                    open_or_switch(state, target, false);
                } else {
                    // Same slot re-entered: cancel any deferred neighbor switch and refresh anchor.
                    state.pending_open = None;
                    unsafe {
                        let _ = KillTimer(Some(state.host_hwnd), TIMER_OPEN);
                    }
                    active.target.anchor = target.anchor;
                    update_active_anchor(active.target.anchor.button, active.target.anchor.bar_top);
                }
            } else if handed_off_from_tip {
                open_or_switch(state, target, false);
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
                if active.target.key == key
                    && active.closing_since.is_none()
                    && !active.opened_by_click
                {
                    // Arm grace timer; `TIMER_TICK` cancels it immediately if cursor enters preview.
                    arm_hide_timer(state.host_hwnd, active);
                }
            }
        }
        PreviewCommand::ToggleClick(target) => {
            if target.windows.is_empty() || crate::taskbar::fullscreen::is_fullscreen_hidden() {
                return;
            }
            if crate::taskbar::hover_tip::is_visible() {
                crate::taskbar::hover_tip::handoff_to_popup();
            } else {
                crate::taskbar::hover_tip::hide_now();
            }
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
            if crate::taskbar::menu::is_open()
                || crate::taskbar::fullscreen::is_fullscreen_hidden()
            {
                return;
            }
            // If an active preview is already open for another slot, only switch when the
            // cursor is actually still resting on the deferred target button (and not inside
            // the active preview or its anchor button).
            if let Some(active) = state.active.as_ref() {
                if active.closing_since.is_none() && active.target.key != target.key {
                    let mut pt = POINT::default();
                    let still_on_target = unsafe { GetCursorPos(&mut pt) }.is_ok()
                        && pt.x >= target.anchor.button.left
                        && pt.x < target.anchor.button.right
                        && pt.y >= target.anchor.button.top
                        && pt.y < target.anchor.button.bottom
                        && !cursor_in_direct_zone(
                            (pt.x, pt.y),
                            active.target.anchor.button,
                            active.layout.content,
                        );
                    if !still_on_target {
                        return;
                    }
                }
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
                !super::should_keep_preview_open()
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

pub(super) fn open_or_switch(state: &mut HostState, target: PreviewTarget, opened_by_click: bool) {
    if target.windows.is_empty() {
        hide_immediately(state);
        return;
    }

    // Probe each window's live DWM source size first so every card adapts its width
    // to match the window's real aspect ratio without gray letterbox margins.
    ensure_thumb_pool(&mut state.thumbs, state.h_inst, target.windows.len());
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

    let work = target.anchor.clamp_work_x(work_area(&target.anchor));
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

    // Only inherit plate opacity when switching between already-active previews; when
    // opening fresh or handing off from a Tooltip/Menu, `GlassPlate` resets its fade clock
    // to 0.0 so thumbnails must start invisible instead of flashing opaque for a frame.
    let initial_alpha: u8 = match state.active.as_ref() {
        Some(active) if active.closing_since.is_none() && bridge::opacity() >= 0.95 => 255,
        Some(_) => (bridge::opacity() * 255.0).round().clamp(0.0, 255.0) as u8,
        None => 0,
    };

    let content = layout.content;
    let width = content.width().max(1);
    let height = content.height().max(1);

    // 1. Resize and show the invisible hit-test carrier BEFORE publishing `GlassPlate`
    //    so `GlassPlate::place_under_menu` anchors cleanly beneath it.
    unsafe { apply_hit_surface(state.hit_hwnd, content.left, content.top, width, height) };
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

    let mut init_pt = POINT::default();
    let initial_cursor = unsafe { GetCursorPos(&mut init_pt) }
        .ok()
        .map(|_| (init_pt.x, init_pt.y));
    let active_zone = ActiveBridgeZone::new(
        target.anchor.button,
        content,
        target.anchor.bar_top,
        initial_cursor,
    );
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
    set_active_bridge(Some(active_zone));
    set_open(true);
    unsafe {
        let _ = SetTimer(Some(state.host_hwnd), TIMER_TICK, TICK_INTERVAL_MS, None);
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
        let trail_origin = record_and_trail_origin(cursor);
        let in_content = cursor.0 >= content.left
            && cursor.0 < content.right
            && cursor.1 >= content.top
            && cursor.1 < content.bottom;
        let in_direct = cursor_in_direct_zone(cursor, active.target.anchor.button, content);
        let in_bridge = cursor_in_bridge_zone(
            cursor,
            active.target.anchor.button,
            content,
            active.target.anchor.bar_top,
        ) || trail_origin
            .is_some_and(|origin| is_cursor_aiming_at_preview(origin, cursor, content));

        // Dismiss immediately on any mouse click outside both preview & anchor button
        // (even if the click lands on a neighboring taskbar icon inside the diagonal bridge).
        let lbtn = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 };
        let rbtn = unsafe { GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0 };
        let outside_click =
            (!in_direct) && ((lbtn && !active.prev_lbtn) || (rbtn && !active.prev_rbtn));
        active.prev_lbtn = lbtn;
        active.prev_rbtn = rbtn;
        if outside_click {
            start_fade_close(state);
            return;
        }

        if in_content {
            if state.pending_open.is_some() {
                state.pending_open = None;
                unsafe {
                    let _ = KillTimer(Some(state.host_hwnd), TIMER_OPEN);
                }
            }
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

pub(super) fn arm_hide_timer(host_hwnd: HWND, active: &mut ActivePreview) {
    if !active.hide_armed {
        active.hide_armed = true;
        unsafe {
            let _ = SetTimer(Some(host_hwnd), TIMER_HIDE, HIDE_GRACE_MS, None);
        }
    }
}

pub(super) fn start_fade_close(state: &mut HostState) {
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
    set_open(false);
}

fn start_handoff_fade(state: &mut HostState) {
    state.pending_open = None;
    unsafe {
        let _ = KillTimer(Some(state.host_hwnd), TIMER_OPEN);
        let _ = KillTimer(Some(state.host_hwnd), TIMER_HIDE);
        let _ = ShowWindow(state.hit_hwnd, SW_HIDE);
    }
    set_open(false);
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

pub(super) fn hide_immediately(state: &mut HostState) {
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
    set_open(false);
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

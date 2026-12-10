//! Pointer hit-testing, click actions, hover glow publication, and overlay republishing
//! for the invisible `LiquidGlassPreviewHit` carrier window.

use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::WindowsAndMessaging::{
        DefWindowProcW, HTCLIENT, HTTRANSPARENT, IDC_ARROW, KillTimer, LoadCursorW, SetCursor,
        WM_LBUTTONUP, WM_MBUTTONUP, WM_MOUSEMOVE, WM_NCHITTEST, WM_RBUTTONUP, WM_SETCURSOR,
    },
};

use super::host::{arm_hide_timer, hide_immediately, open_or_switch, start_fade_close};
use super::layout::{PreviewHit, PreviewLayout, PreviewMode, hit_test};
use super::render::{RenderItem, rasterize_preview};
use super::state::{ActivePreview, HOST_STATE, HostState, PreviewWindow, TIMER_HIDE, WM_MOUSELEAVE};
use crate::glass::bridge::{self, HoverGlowTarget};
use crate::taskbar::menu::{AppContextMenu, ContextMenuKind, request_app_context_menu};
use crate::taskbar::popup::{
    hit_window::{point_of, track_leave},
    place::MenuAnchor,
};
use crate::taskbar::tasks::{WindowAction, activate_window_foreground, perform_action};
use crate::theme::MenuLook;

pub(super) enum DeferredAction {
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

pub(super) unsafe extern "system" fn hit_wndproc(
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

pub(super) fn build_render_items<'a>(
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

pub(super) fn republish_overlay(active: &ActivePreview) {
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

pub(super) fn hover_glow_for_hit(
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

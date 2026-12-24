//! App-track pointer gesture controller (short click activation, 1D horizontal drag reorder,
//! Escape cancellation, and pin order persistence).

use std::sync::Arc;
use std::time::Instant;

use gpui::{
    Bounds, Context, DispatchPhase, Entity, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Window,
};

use super::{IconPressKey, IslandUiView, SlotKey};
use crate::{
    config::PinnedAppConfig,
    taskbar::{
        hover_tip,
        menu::MenuAnchor,
        pinned::PinnedAction,
        pins::{
            ProgramRef, TrackMode, TrackOrder, index_at_pointer, merge_pinned_and_running,
            move_visual, order_pins, past_drag_threshold, pin_ids, prepare_drag,
        },
        preview,
        tasks::{TaskWindowItem, activate_or_toggle_minimize, group_windows_by_app},
    },
};

/// What a short click on a track slot does. A drag past the threshold never runs it.
#[derive(Clone)]
pub(super) enum SlotAction {
    Launch(PinnedAppConfig),
    Activate(isize),
    Preview {
        key: String,
        windows: Vec<TaskWindowItem>,
        pinned: Option<PinnedAppConfig>,
        fallback_icon: Option<Arc<gpui::RenderImage>>,
    },
}

#[derive(Clone)]
pub(super) struct SlotPress {
    pub(super) action: SlotAction,
    /// Group-mode icons and empty pin placeholders may rewrite `pinned_apps`.
    /// Window drags do not.
    pub(super) persist_pins: bool,
}

pub(super) struct TrackDrag {
    pub(super) key: SlotKey,
    pub(super) origin_bounds: Bounds<Pixels>,
    pub(super) press_x: f32,
    pub(super) press_y: f32,
    pub(super) index: usize,
    pub(super) dragging: bool,
    pub(super) prepared: bool,
    pub(super) persist_pins: bool,
    pub(super) snapshot: TrackOrder,
    pub(super) action: SlotAction,
    pub(super) mode: TrackMode,
    pub(super) fx_token: u64,
}

impl IslandUiView {
    /// Programs in pin-then-unpinned order. [`TrackOrder`] places them.
    pub(super) fn track_roster(&self) -> Vec<ProgramRef> {
        let groups = group_windows_by_app(&self.windows);
        merge_pinned_and_running(&self.pin_configs(), &groups)
            .into_iter()
            .map(|entry| ProgramRef {
                key: entry.key,
                app_key: entry
                    .windows
                    .first()
                    .map(|window| window.app_key.clone())
                    .unwrap_or_default(),
                pinned: entry.pinned.is_some(),
                hwnds: entry.windows.iter().map(|window| window.hwnd_raw).collect(),
            })
            .collect()
    }

    fn slot_spans(&self) -> Vec<(f32, f32)> {
        let Ok(slots) = self.slot_bounds.lock() else {
            return Vec::new();
        };
        slots
            .iter()
            .map(|slot| {
                (
                    f32::from(slot.bounds.origin.x),
                    f32::from(slot.bounds.origin.x + slot.bounds.size.width),
                )
            })
            .collect()
    }

    pub(super) fn track_x_extent(&self) -> (f32, f32) {
        let Ok(slots) = self.slot_bounds.lock() else {
            return (0.0, self.bar_logical_w);
        };
        let Some(first) = slots.first() else {
            return (0.0, self.bar_logical_w);
        };
        let Some(last) = slots.last() else {
            return (0.0, self.bar_logical_w);
        };
        (
            f32::from(first.bounds.origin.x),
            f32::from(last.bounds.origin.x + last.bounds.size.width),
        )
    }

    fn resting_x_for_key(&self, key: &SlotKey) -> Option<f32> {
        self.drag_motion.remembered_resting_x(key).or_else(|| {
            self.slot_bounds.lock().ok().and_then(|slots| {
                slots
                    .iter()
                    .find(|s| &s.key == key)
                    .map(|s| f32::from(s.bounds.origin.x))
            })
        })
    }

    pub(super) fn track_mouse_down(&mut self, ev: &MouseDownEvent, cx: &mut Context<Self>) {
        if ev.button != MouseButton::Left {
            return;
        }
        let Ok(slots) = self.slot_bounds.lock() else {
            return;
        };
        let Some(index) = slots
            .iter()
            .position(|slot| slot.bounds.contains(&ev.position))
        else {
            return;
        };
        let slot_key = slots[index].key.clone();
        let slot_bounds = slots[index].bounds;
        drop(slots);
        let Some(press) = self.slot_presses.get(index).cloned() else {
            return;
        };
        let card_h = self.card_height();
        let compact = self.effective_compact_icons();
        if compact {
            self.begin_icon_press(IconPressKey::Slot(slot_key.clone()), cx);
        }
        let (fx_rect, fx_click, borderless) = if compact {
            let cx_log = f32::from(slot_bounds.origin.x) + f32::from(slot_bounds.size.width) * 0.5;
            let cy_log = self.bar_height * 0.5;
            (
                [cx_log - card_h * 0.5, self.bar_inset(), card_h, card_h],
                [cx_log, cy_log],
                true,
            )
        } else {
            let fx_y = (f32::from(slot_bounds.origin.y) - self.overflow_top_logical).max(0.0);
            let fx_h = f32::from(slot_bounds.size.height);
            let click_y =
                (f32::from(ev.position.y) - self.overflow_top_logical).clamp(fx_y, fx_y + fx_h);
            (
                [
                    f32::from(slot_bounds.origin.x),
                    fx_y,
                    f32::from(slot_bounds.size.width),
                    fx_h,
                ],
                [f32::from(ev.position.x), click_y],
                false,
            )
        };
        let fx_token = crate::glass::fx::trigger_tab_click(
            self.config_watcher.config().click_effect,
            fx_rect,
            self.card_radius(),
            fx_click,
            borderless,
        );
        let mode = if compact {
            TrackMode::Group
        } else {
            TrackMode::Separate
        };
        self.drag = Some(TrackDrag {
            key: slot_key,
            origin_bounds: slot_bounds,
            press_x: f32::from(ev.position.x),
            press_y: f32::from(ev.position.y),
            index,
            dragging: false,
            prepared: false,
            persist_pins: press.persist_pins,
            snapshot: self.track_order.clone(),
            action: press.action,
            mode,
            fx_token,
        });
    }

    pub(super) fn track_mouse_move(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        if !ev.dragging() {
            self.release_icon_press(false, cx);
        }
        if self.drag.is_none() {
            return;
        }
        if !ev.dragging() {
            self.cancel_drag(cx);
            return;
        }
        if escape_down() {
            self.cancel_drag(cx);
            return;
        }
        let (press_x, press_y, already) = {
            let drag = self.drag.as_ref().unwrap();
            (drag.press_x, drag.press_y, drag.dragging)
        };
        let pointer_x = f32::from(ev.position.x);
        let dx = pointer_x - press_x;
        let dy = f32::from(ev.position.y) - press_y;
        if !already && !past_drag_threshold(dx, dy) {
            return;
        }
        let now = Instant::now();
        let (track_min_x, track_max_x) = self.track_x_extent();
        let mut just_started = None;
        if let Some(drag) = self.drag.as_mut() {
            if !drag.dragging {
                drag.dragging = true;
                crate::glass::fx::cancel_tab_click(drag.fx_token);
                hover_tip::hide_now();
                preview::hide_now();
                just_started = Some((drag.key.clone(), drag.origin_bounds, drag.press_x));
            }
        }
        if just_started.is_some() {
            self.release_icon_press(false, cx);
        }
        if let Some((key, origin_bounds, start_press_x)) = just_started {
            let mut live_bounds = origin_bounds;
            if let Ok(slots) = self.slot_bounds.lock() {
                if let Some(s) = slots.iter().find(|s| s.key == key) {
                    live_bounds = s.bounds;
                }
                let resting = slots
                    .iter()
                    .map(|s| {
                        (
                            s.key.clone(),
                            f32::from(s.bounds.origin.x),
                            f32::from(s.bounds.size.width),
                        )
                    })
                    .collect();
                self.drag_motion.sync_resting_snapshot(resting);
            }
            self.drag_motion.begin_drag(
                now,
                key,
                f32::from(live_bounds.origin.x),
                f32::from(live_bounds.origin.y),
                f32::from(live_bounds.size.width),
                f32::from(live_bounds.size.height),
                start_press_x,
                pointer_x,
                track_min_x,
                track_max_x,
                self.bar_logical_w,
            );
        }
        if self.last_wave_input.is_some() && self.wave_magnify_eligible() {
            let wave_x = pointer_x.clamp(track_min_x, track_max_x);
            self.dock_wave.set_hover(true, wave_x);
        }
        // Pure 1D horizontal rail: keep tracking pointer_x even if the cursor drifts
        // vertically outside the 60px bar; Esc cancels and restores original order.
        self.drag_motion.update_pointer(
            now,
            pointer_x,
            track_min_x,
            track_max_x,
            self.bar_logical_w,
        );
        if self.drag.as_ref().is_some_and(|drag| !drag.prepared) {
            let roster = self.track_roster();
            if let Some(drag) = self.drag.as_mut() {
                drag.index = prepare_drag(&mut self.track_order, drag.index, &roster);
                drag.prepared = true;
            }
        }
        let spans = self.slot_spans();
        let Some(index) = self.drag.as_ref().map(|drag| drag.index) else {
            return;
        };
        if spans.len() != self.track_order.len() {
            cx.notify();
            return;
        }
        let target = index_at_pointer(pointer_x, index, &spans);
        if target != index {
            move_visual(&mut self.track_order, index, target);
            if let Some(drag) = self.drag.as_mut() {
                drag.index = target;
            }
        }
        cx.notify();
    }

    pub(super) fn track_mouse_up(
        &mut self,
        ev: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if ev.button != MouseButton::Left {
            return;
        }
        let was_click = self.drag.as_ref().is_none_or(|d| !d.dragging);
        self.release_icon_press(was_click, cx);
        let Some(drag) = self.drag.take() else {
            return;
        };
        if !drag.dragging {
            let action = drag.action;
            let anchor = self.menu_anchor_for_index(drag.index);
            cx.defer_in(window, move |view, _, cx| {
                view.run_slot_action(action, anchor, cx)
            });
            return;
        }
        if drag.persist_pins {
            self.persist_pin_order();
        }
        let now = Instant::now();
        let target_x = self
            .resting_x_for_key(&drag.key)
            .unwrap_or_else(|| f32::from(drag.origin_bounds.origin.x));
        let play_landing_glow = !self.last_compact_icons;
        self.drag_motion.end_drag(now, target_x, play_landing_glow);
        if self.last_wave_input.is_some() && self.wave_magnify_eligible() {
            if self.is_point_in_wave_band(ev.position) {
                self.dock_wave.set_hover(true, f32::from(ev.position.x));
            } else {
                self.dock_wave.clear_hover();
            }
        }
        cx.notify();
    }

    fn cancel_drag(&mut self, cx: &mut Context<Self>) {
        self.release_icon_press(false, cx);
        if let Some(drag) = self.drag.take() {
            crate::glass::fx::cancel_tab_click(drag.fx_token);
            self.track_order = drag.snapshot;
            if drag.dragging {
                self.drag_motion.end_drag(
                    Instant::now(),
                    f32::from(drag.origin_bounds.origin.x),
                    false,
                );
            }
            cx.notify();
        }
    }

    fn run_slot_action(&mut self, action: SlotAction, anchor: MenuAnchor, cx: &mut Context<Self>) {
        crate::diag::ui_heartbeat(crate::diag::UI_PHASE_INPUT);
        match action {
            SlotAction::Launch(app) => {
                preview::hide_now();
                crate::taskbar::launch::launch(&app);
            }
            SlotAction::Activate(hwnd) => {
                preview::hide_now();
                let outcome = activate_or_toggle_minimize(hwnd);
                if self.apply_click_optimistic(hwnd, outcome) {
                    cx.notify();
                }
            }
            SlotAction::Preview {
                key,
                windows,
                pinned,
                fallback_icon,
            } => {
                let target = self.build_preview_target(
                    key,
                    &windows,
                    pinned,
                    fallback_icon.as_ref(),
                    anchor,
                );
                preview::toggle_from_click(target);
            }
        }
        crate::diag::ui_heartbeat(crate::diag::UI_PHASE_IDLE);
    }

    pub(super) fn is_dragging(&self) -> bool {
        self.drag.as_ref().is_some_and(|d| d.dragging)
    }

    fn persist_pin_order(&mut self) {
        let roster = self.track_roster();
        let ids = pin_ids(&self.track_order, &roster);
        let current = self.config_watcher.config();
        let unchanged = ids.len() == current.pinned_apps.len()
            && ids
                .iter()
                .zip(current.pinned_apps.iter())
                .all(|(id, pin)| id.eq_ignore_ascii_case(&pin.id));
        if unchanged {
            return;
        }
        let mut next = current.clone();
        next.pinned_apps = order_pins(&next.pinned_apps, &ids, |pin| pin.id.as_str());
        self.config_watcher.update_and_save(next);
        // Reorder existing in-memory `PinnedItem`s in place so dropping a pin never stalls
        // the UI thread re-extracting Shell/AUMID icons or triggering a redundant config reload.
        let mut system_items = Vec::with_capacity(self.pinned.len());
        let mut launch_items = Vec::with_capacity(self.pinned.len());
        for item in self.pinned.drain(..) {
            match &item.action {
                PinnedAction::LaunchPin(_) => launch_items.push(item),
                _ => system_items.push(item),
            }
        }
        let ordered_launch = order_pins(&launch_items, &ids, |item| match &item.action {
            PinnedAction::LaunchPin(app) => app.id.as_str(),
            _ => "",
        });
        system_items.extend(ordered_launch);
        self.pinned = system_items;
    }
}

pub(super) fn install_track_pointer(entity: Entity<IslandUiView>, window: &mut Window) {
    window.on_mouse_event({
        let entity = entity.clone();
        move |ev: &MouseDownEvent, phase: DispatchPhase, _, cx| {
            if !phase.bubble() {
                return;
            }
            let _ = entity.update(cx, |view, cx| view.track_mouse_down(ev, cx));
        }
    });
    window.on_mouse_event({
        let entity = entity.clone();
        move |ev: &MouseMoveEvent, phase: DispatchPhase, _, cx| {
            if !phase.bubble() {
                return;
            }
            let _ = entity.update(cx, |view, cx| {
                view.wave_mouse_move(ev, cx);
                view.track_mouse_move(ev, cx);
            });
        }
    });
    window.on_mouse_event({
        let entity = entity.clone();
        move |ev: &MouseUpEvent, phase: DispatchPhase, window, cx| {
            if !phase.bubble() {
                return;
            }
            let _ = entity.update(cx, |view, cx| view.track_mouse_up(ev, window, cx));
        }
    });
}

/// Esc must work while the bar is `WS_EX_NOACTIVATE` and does not hold focus.
fn escape_down() -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};
        unsafe { GetAsyncKeyState(i32::from(VK_ESCAPE.0)) < 0 }
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

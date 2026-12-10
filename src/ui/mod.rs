//! Bar UI root view (`IslandUiView`): state, polling, and the top-level layout.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    Bounds, Context, DispatchPhase, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, Styled, Timer, Window,
    canvas, div, px, rgba,
};

use crate::{
    config::{BarConfigWatcher, PinnedAppConfig, ResolvedAlignment, ResolvedCombineMode},
    layout::{BarLayout, PhysRect, ResolvedGeometry},
    taskbar::{
        fullscreen::FullscreenDetector,
        hover_tip,
        menu::{
            MenuAnchor, mark_bar_config_dirty, request_bar_settings_menu, take_bar_config_dirty,
            take_bar_menu_actions,
        },
        pinned::{PinnedAction, PinnedItem, items_for_config},
        pins::{
            ProgramRef, TrackMode, TrackOrder, index_at_pointer, merge_pinned_and_running,
            move_visual, order_pins, past_drag_threshold, pin_ids, prepare_drag,
        },
        plugin::{PluginRegistry, PluginSlot},
        preview::{self, PreviewTarget, preview_windows_from_tasks},
        sys_controls::{SystemStatus, current_system_status, start_status_sampler, toggle_ime},
        tasks::{
            ClickOutcome, IconCache, TaskWindowItem, activate_or_toggle_minimize,
            enumerate_taskbar_windows, group_windows_by_app, stabilize_window_order,
        },
    },
};

mod buttons;
mod drag_motion;
mod focus;
pub(crate) mod palette;
mod right_zone;
mod settings;
pub(crate) mod text_shadow;
pub(crate) mod typography;
#[cfg(windows)]
mod win32_host;

use drag_motion::DragMotionState;
use focus::{
    PendingFocus, WindowSnapshot, apply_focus_override, reconcile_pending_focus, snapshot_windows,
};
use typography::resolve_typography;

/// Stable identity for one slot in the unified app track, decoupling anchor
/// lookup from raw child array indices.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum SlotKey {
    Pin(String),
    Group(String),
    Window(isize),
}

#[derive(Clone, Debug)]
struct SlotLayout {
    key: SlotKey,
    bounds: Bounds<Pixels>,
}

/// What a short click on a track slot does. A drag past the threshold never runs it.
#[derive(Clone)]
enum SlotAction {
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
struct SlotPress {
    action: SlotAction,
    /// Group-mode icons and empty pin placeholders may rewrite `pinned_apps`.
    /// Window drags do not.
    persist_pins: bool,
}

struct TrackDrag {
    key: SlotKey,
    origin_bounds: Bounds<Pixels>,
    press_x: f32,
    press_y: f32,
    index: usize,
    dragging: bool,
    prepared: bool,
    persist_pins: bool,
    snapshot: TrackOrder,
    action: SlotAction,
    mode: TrackMode,
    fx_token: u64,
}

pub struct IslandUiView {
    ui_hwnd_raw: isize,
    target_workarea: Option<PhysRect>,
    bar_logical_w: f32,
    bar_left_phys: i32,
    bar_top_phys: i32,
    scale_factor: f32,
    bar_height: f32,
    bar_corner_radius: f32,
    config_watcher: BarConfigWatcher,
    pinned: Vec<PinnedItem>,
    windows: Vec<TaskWindowItem>,
    window_order: Vec<isize>,
    pending_focus: Option<PendingFocus>,
    icon_cache: IconCache,
    plugins: PluginRegistry,
    sys_status: SystemStatus,
    search_open: bool,
    light_theme: bool,
    last_glass_theme: crate::theme::GlassThemeKind,
    last_snapshot: WindowSnapshot,
    fullscreen_detector: FullscreenDetector,
    fullscreen_hidden: bool,
    last_track_summary: String,
    track_order: TrackOrder,
    slot_bounds: Arc<Mutex<Vec<SlotLayout>>>,
    slot_keys: Vec<SlotKey>,
    slot_presses: Vec<SlotPress>,
    drag: Option<TrackDrag>,
    drag_motion: DragMotionState,
}

impl IslandUiView {
    pub fn new(
        layout: BarLayout,
        geom: ResolvedGeometry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        #[cfg(target_os = "windows")]
        let ui_hwnd_raw = crate::win32::window::hwnd_from_gpui_window(window)
            .map(|h| h.0 as isize)
            .unwrap_or(0);
        #[cfg(not(target_os = "windows"))]
        let ui_hwnd_raw = 0;

        #[cfg(target_os = "windows")]
        if ui_hwnd_raw != 0 {
            let bar_phys = geom.bar_phys;
            let corner_radius_phys = if layout.flush_bottom_left {
                0
            } else {
                (layout.corner_radius * geom.scale_factor).round() as i32
            };
            // Configure HWND after `open_window` releases its `RefCell<App>` borrow so
            // synchronous WM_SIZE/WM_MOVE callbacks don't hit `RefCell already borrowed`.
            cx.spawn(async move |this, cx| {
                Timer::after(Duration::from_millis(1)).await;
                win32_host::configure_ui_hwnd(ui_hwnd_raw, bar_phys, corner_radius_phys);
                crate::taskbar::fullscreen::register_ui_hwnd(ui_hwnd_raw);
                crate::glass::spawn_glass_thread(ui_hwnd_raw, geom, layout);
                crate::taskbar::fullscreen::spawn_fullscreen_watcher();
                if let Some(wa) = geom.target_workarea {
                    crate::taskbar::shell::shell_bar::takeover_bottom_taskbar(wa);
                }
                start_status_sampler(ui_hwnd_raw);
                crate::taskbar::shell::tray_probe::spawn_tray_probe_once();
                crate::taskbar::jumplist::warm_aumid_index_async();
                crate::taskbar::menu::warm_host_async();
                let _ = this.update(cx, |view, cx| {
                    view.refresh_windows();
                    view.refresh_system_status();
                    cx.notify();
                });
            })
            .detach();
        }

        // Fallback poll for fullscreen yield + active polling for window list and system status.
        cx.spawn(async move |this, cx| {
            loop {
                Timer::after(Duration::from_millis(150)).await;
                let mut open_settings_req = false;
                let mut settings_light_sync: Option<bool> = None;
                let ok = this
                    .update(cx, |view, cx| {
                        use crate::diag;
                        diag::ui_heartbeat(diag::UI_PHASE_POLL);
                        let now_hidden = crate::taskbar::fullscreen::sync_with_detector(
                            &view.fullscreen_detector,
                        );
                        let fs_resumed = view.fullscreen_hidden && !now_hidden;
                        view.fullscreen_hidden = now_hidden;
                        if view.fullscreen_hidden {
                            hover_tip::hide_now();
                            preview::hide_now();
                            diag::ui_heartbeat(diag::UI_PHASE_IDLE);
                            return;
                        }
                        let mut cfg_changed = view.config_watcher.poll();
                        if take_bar_config_dirty() {
                            cfg_changed |= view.config_watcher.reload_from_disk();
                        }
                        let actions = take_bar_menu_actions();
                        if actions.quit {
                            crate::taskbar::shell::shell_bar::restore_native_taskbar();
                            cx.quit();
                            return;
                        }
                        open_settings_req = actions.open_settings;
                        if actions.toggle_takeover {
                            crate::taskbar::shell::shell_bar::toggle_takeover(view.target_workarea);
                        }
                        if cfg_changed {
                            view.pinned = items_for_config(view.config_watcher.config());
                        }
                        let sys_changed = view.refresh_system_status();
                        let win_changed = view.refresh_windows();
                        let search_open = crate::taskbar::shell::flyout::current_foreground_flyout()
                            == crate::taskbar::shell::flyout::FLYOUT_SEARCH;
                        let search_changed = search_open != view.search_open;
                        if search_changed {
                            view.search_open = search_open;
                        }
                        let light_theme = crate::taskbar::tasks::system_uses_light_theme();
                        let sys_theme_changed = light_theme != view.light_theme;
                        if sys_theme_changed {
                            view.light_theme = light_theme;
                        }
                        let resolved_glass = view.resolved_glass_theme();
                        let glass_theme_changed = resolved_glass != view.last_glass_theme;
                        if glass_theme_changed {
                            view.last_glass_theme = resolved_glass;
                            crate::glass::bridge::publish_theme(resolved_glass);
                        }
                        let theme_changed = sys_theme_changed || glass_theme_changed;
                        if (win_changed || theme_changed) && preview::is_open() {
                            preview::sync_live(&view.windows, view.menu_look());
                        }
                        if cfg_changed || theme_changed {
                            settings_light_sync = Some(crate::theme::resolve_settings_is_light(
                                view.config_watcher.config().theme,
                                view.light_theme,
                            ));
                        }
                        diag::ui_heartbeat(diag::UI_PHASE_IDLE);
                        if fs_resumed
                            || cfg_changed
                            || actions.toggle_takeover
                            || sys_changed
                            || win_changed
                            || search_changed
                            || theme_changed
                        {
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !ok {
                    break;
                }
                if let Some(is_light) = settings_light_sync {
                    let _ = cx.update(|cx| settings::sync_theme(is_light, cx));
                }
                if open_settings_req {
                    let _ = cx.update(settings::open_or_focus);
                }
            }
        })
        .detach();

        let mut config_watcher = BarConfigWatcher::new("bar_config.toml");
        crate::taskbar::pins::import_native_pins_if_needed(&mut config_watcher);
        let pinned = items_for_config(config_watcher.config());
        let light_theme = crate::taskbar::tasks::system_uses_light_theme();
        let initial_glass_theme =
            crate::theme::resolve_glass_theme(config_watcher.config().theme, light_theme);
        crate::glass::bridge::publish_theme(initial_glass_theme);
        settings::sync_theme(
            crate::theme::resolve_settings_is_light(config_watcher.config().theme, light_theme),
            cx,
        );

        Self {
            ui_hwnd_raw,
            target_workarea: geom.target_workarea,
            bar_logical_w: f32::from(geom.bar_logical.size.width),
            bar_left_phys: geom.bar_phys.left,
            bar_top_phys: geom.bar_phys.top,
            scale_factor: geom.scale_factor,
            bar_height: layout.height,
            bar_corner_radius: layout.corner_radius,
            config_watcher,
            pinned,
            windows: Vec::new(),
            window_order: Vec::new(),
            pending_focus: None,
            icon_cache: IconCache::default(),
            plugins: PluginRegistry::new(),
            sys_status: current_system_status(),
            search_open: false,
            light_theme,
            last_glass_theme: initial_glass_theme,
            last_snapshot: Vec::new(),
            fullscreen_detector: FullscreenDetector::new(),
            fullscreen_hidden: false,
            last_track_summary: String::new(),
            track_order: TrackOrder::new(),
            slot_bounds: Arc::new(Mutex::new(Vec::new())),
            slot_keys: Vec::new(),
            slot_presses: Vec::new(),
            drag: None,
            drag_motion: DragMotionState::new(),
        }
    }

    fn effective_compact_icons(&self) -> bool {
        let cfg = self.config_watcher.config();
        let sys = self.config_watcher.sys_settings();
        match cfg.resolve_combine_mode(sys) {
            ResolvedCombineMode::Always => true,
            ResolvedCombineMode::Never => false,
            ResolvedCombineMode::WhenFull => {
                let win_count = self.windows.len();
                if win_count == 0 {
                    false
                } else {
                    let avail_mid_w = (self.bar_logical_w - 20.0 - 170.0 - 300.0).max(180.0);
                    (avail_mid_w / win_count as f32) < 112.0
                }
            }
        }
    }

    fn refresh_system_status(&mut self) -> bool {
        let next = current_system_status();
        if next != self.sys_status {
            self.sys_status = next;
            true
        } else {
            false
        }
    }

    fn apply_click_optimistic(&mut self, hwnd_raw: isize, outcome: ClickOutcome) -> bool {
        let expect_active = match outcome {
            ClickOutcome::Activated => true,
            ClickOutcome::Minimized => false,
            ClickOutcome::Ignored => return false,
        };
        self.pending_focus = Some(PendingFocus {
            hwnd_raw,
            expect_active,
            deadline: Instant::now() + Duration::from_millis(260),
        });
        apply_focus_override(&mut self.windows, hwnd_raw, expect_active);
        let next_snap = snapshot_windows(&self.windows);
        let changed = next_snap != self.last_snapshot;
        if changed {
            self.last_snapshot = next_snap;
        }
        changed
    }

    fn refresh_windows(&mut self) -> bool {
        let raw = enumerate_taskbar_windows(self.ui_hwnd_raw, &mut self.icon_cache);
        let mut items = stabilize_window_order(&mut self.window_order, raw);
        reconcile_pending_focus(&mut self.pending_focus, &mut items, Instant::now());
        let next_snap = snapshot_windows(&items);

        let changed = next_snap != self.last_snapshot;
        if changed {
            self.last_snapshot = next_snap;
            self.windows = items;
        }
        changed
    }

    fn card_height(&self) -> f32 {
        (self.bar_height - 10.0).max(36.0)
    }

    fn card_radius(&self) -> f32 {
        crate::theme::control_corner_radius_from(self.bar_corner_radius)
    }

    fn inner_item_height(&self) -> f32 {
        (self.card_height() - 8.0).max(28.0)
    }

    fn inner_item_radius(&self) -> f32 {
        (self.card_radius() - 3.0).max(6.0)
    }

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

    fn track_x_extent(&self) -> (f32, f32) {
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

    fn track_mouse_down(&mut self, ev: &MouseDownEvent, _cx: &mut Context<Self>) {
        if ev.button != MouseButton::Left {
            return;
        }
        let Ok(slots) = self.slot_bounds.lock() else {
            return;
        };
        let Some(index) = slots.iter().position(|slot| slot.bounds.contains(&ev.position)) else {
            return;
        };
        let slot_key = slots[index].key.clone();
        let slot_bounds = slots[index].bounds;
        drop(slots);
        let Some(press) = self.slot_presses.get(index).cloned() else {
            return;
        };
        let fx_token = crate::glass::fx::trigger_tab_click(
            self.config_watcher.config().click_effect,
            [
                f32::from(slot_bounds.origin.x),
                f32::from(slot_bounds.origin.y),
                f32::from(slot_bounds.size.width),
                f32::from(slot_bounds.size.height),
            ],
            self.card_radius(),
            [f32::from(ev.position.x), f32::from(ev.position.y)],
        );
        let mode = if self.effective_compact_icons() {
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

    fn track_mouse_move(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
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
        if let Some((key, origin_bounds, start_press_x)) = just_started {
            if let Ok(slots) = self.slot_bounds.lock() {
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
                f32::from(origin_bounds.origin.x),
                f32::from(origin_bounds.origin.y),
                f32::from(origin_bounds.size.width),
                f32::from(origin_bounds.size.height),
                start_press_x,
                pointer_x,
                track_min_x,
                track_max_x,
                self.bar_logical_w,
            );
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

    fn track_mouse_up(
        &mut self,
        ev: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if ev.button != MouseButton::Left {
            return;
        }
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
        let now = Instant::now();
        if drag.persist_pins {
            self.persist_pin_order();
        }
        let target_x = self
            .resting_x_for_key(&drag.key)
            .unwrap_or_else(|| f32::from(drag.origin_bounds.origin.x));
        self.drag_motion.end_drag(now, target_x, true);
        cx.notify();
    }

    fn cancel_drag(&mut self, cx: &mut Context<Self>) {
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

    pub(super) fn menu_anchor_for_slot_key(&self, slot_key: &SlotKey) -> MenuAnchor {
        let (origin_x, origin_y) = self.live_bar_origin_phys();
        let button = self
            .slot_bounds
            .lock()
            .ok()
            .and_then(|slots| {
                slots
                    .iter()
                    .find(|slot| &slot.key == slot_key)
                    .map(|slot| slot.bounds)
            })
            .map(|bounds| self.bounds_to_phys_at(bounds, origin_x, origin_y))
            .unwrap_or_else(|| self.fallback_button(origin_x, origin_y));
        MenuAnchor {
            button,
            bar_top: origin_y,
            scale: self.scale_factor.max(1.0),
        }
    }

    pub(super) fn build_preview_target(
        &self,
        key: String,
        windows: &[TaskWindowItem],
        pinned: Option<PinnedAppConfig>,
        fallback_icon: Option<&Arc<gpui::RenderImage>>,
        anchor: MenuAnchor,
    ) -> PreviewTarget {
        let launch = match &pinned {
            Some(app) if crate::taskbar::pins::can_launch(app) => Some(app.clone()),
            Some(_) => None,
            None => crate::taskbar::pins::launch_config_from_windows(windows),
        };
        PreviewTarget {
            key,
            anchor,
            look: self.menu_look(),
            windows: preview_windows_from_tasks(windows, fallback_icon),
            pinned,
            launch,
            config_path: self.config_watcher.config_path(),
            config: self.config_watcher.config().clone(),
        }
    }

    pub(super) fn resolved_glass_theme(&self) -> crate::theme::GlassThemeKind {
        crate::theme::resolve_glass_theme(self.config_watcher.config().theme, self.light_theme)
    }

    pub(super) fn ui_palette(&self) -> palette::UiPalette {
        palette::UiPalette::for_glass(self.resolved_glass_theme())
    }

    pub(super) fn menu_look(&self) -> crate::theme::MenuLook {
        let cfg = self.config_watcher.config();
        crate::theme::menu_look(
            cfg.font_preset,
            cfg.cjk_font_weight,
            self.resolved_glass_theme(),
        )
    }

    fn menu_anchor_for_point(&self, at: Point<Pixels>) -> MenuAnchor {
        let (origin_x, origin_y) = self.live_bar_origin_phys();
        let scale = self.scale_factor.max(1.0);
        let x = origin_x + (f32::from(at.x) * scale).round() as i32;
        let bar_h = (self.bar_height * scale).round().max(1.0) as i32;
        MenuAnchor {
            button: PhysRect {
                left: x,
                top: origin_y,
                right: x + 1,
                bottom: origin_y + bar_h,
            },
            bar_top: origin_y,
            scale,
        }
    }

    pub(super) fn menu_anchor_for_click(
        &self,
        slot_key: Option<&SlotKey>,
        at: Point<Pixels>,
    ) -> (MenuAnchor, String) {
        let (origin_x, origin_y) = self.live_bar_origin_phys();
        let (bounds, matched, slots_len, last_span) = self
            .slot_bounds
            .lock()
            .ok()
            .map(|slots| {
                let len = slots.len();
                let last_span = slots.last().map(|s| {
                    (
                        f32::from(s.bounds.origin.x),
                        f32::from(s.bounds.origin.x + s.bounds.size.width),
                    )
                });
                let (b, m) = resolve_slot_anchor_bounds(&slots, slot_key, at, self.bar_height);
                (b, m, len, last_span)
            })
            .unwrap_or_else(|| {
                let (b, m) = resolve_slot_anchor_bounds(&[], slot_key, at, self.bar_height);
                (b, m, 0, None)
            });
        let button = self.bounds_to_phys_at(bounds, origin_x, origin_y);
        let anchor = MenuAnchor {
            button,
            bar_top: origin_y,
            scale: self.scale_factor.max(1.0),
        };
        let summary = if crate::diag::is_enabled() {
            let last_str = last_span
                .map(|(l, r)| format!("{l:.1}..{r:.1}"))
                .unwrap_or_else(|| "none".to_string());
            format!(
                "key={slot_key:?} matched={matched:?}/{slots_len} btn=({},{},{},{}) last_slot={last_str} origin=({origin_x},{origin_y})",
                button.left, button.top, button.right, button.bottom
            )
        } else {
            String::new()
        };
        (anchor, summary)
    }

    fn menu_anchor_for_index(&self, index: usize) -> MenuAnchor {
        let (origin_x, origin_y) = self.live_bar_origin_phys();
        let button = self
            .slot_bounds
            .lock()
            .ok()
            .and_then(|slots| slots.get(index).map(|s| s.bounds))
            .map(|bounds| self.bounds_to_phys_at(bounds, origin_x, origin_y))
            .unwrap_or_else(|| self.fallback_button(origin_x, origin_y));
        MenuAnchor {
            button,
            bar_top: origin_y,
            scale: self.scale_factor.max(1.0),
        }
    }

    fn live_bar_origin_phys(&self) -> (i32, i32) {
        crate::win32::window::client_origin_phys(self.ui_hwnd_raw)
            .unwrap_or((self.bar_left_phys, self.bar_top_phys))
    }

    fn bounds_to_phys_at(
        &self,
        bounds: Bounds<Pixels>,
        origin_x: i32,
        origin_y: i32,
    ) -> PhysRect {
        let scale = self.scale_factor.max(1.0);
        let left = origin_x + (f32::from(bounds.origin.x) * scale).round() as i32;
        let top = origin_y + (f32::from(bounds.origin.y) * scale).round() as i32;
        PhysRect {
            left,
            top,
            right: left + (f32::from(bounds.size.width) * scale).round() as i32,
            bottom: top + (f32::from(bounds.size.height) * scale).round() as i32,
        }
    }

    fn fallback_button(&self, origin_x: i32, origin_y: i32) -> PhysRect {
        let side = (self.bar_height * self.scale_factor.max(1.0)).round() as i32;
        PhysRect {
            left: origin_x,
            top: origin_y,
            right: origin_x + side.max(1),
            bottom: origin_y + side.max(1),
        }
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
        self.pinned = items_for_config(self.config_watcher.config());
        mark_bar_config_dirty();
    }
}

impl Render for IslandUiView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let anim_now = Instant::now();
        let still_animating = self.drag_motion.tick(anim_now, self.scale_factor);

        let cfg = self.config_watcher.config().clone();
        let alignment = cfg.resolve_alignment(self.config_watcher.sys_settings());
        let compact_icons = self.effective_compact_icons();
        let centered = alignment == ResolvedAlignment::Center;
        let idle_style = cfg.inactive_card_style;
        let typo = resolve_typography(cfg.font_preset, cfg.cjk_font_weight);
        let ui_font = typo.primary.clone();
        let font_weight = ui_font.weight;

        let right_plugins = self.plugins.render_slot(PluginSlot::Right, window, cx);
        let pinned_snapshot = self.pinned.clone();
        let mut pinned_els = Vec::new();
        for item in &pinned_snapshot {
            if matches!(item.action, PinnedAction::LaunchPin(_)) {
                continue;
            }
            pinned_els.push(self.render_pinned_button(item, None, false, cx));
        }
        let system_els = pinned_els;
        let task_gap_px = if compact_icons { 4.0 } else { 6.0 };
        let track = self.render_app_track(
            compact_icons,
            centered,
            idle_style,
            &typo,
            task_gap_px,
            anim_now,
            cx,
        );
        let floating_overlay = track.floating_overlay;

        let pinned_zone = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .flex_shrink_0()
            .children(system_els);

        let pal = self.ui_palette();
        let divider = div()
            .w(px(1.0))
            .h(px(26.0))
            .bg(rgba(pal.divider))
            .flex_shrink_0();

        let task_gap = px(task_gap_px);
        let bounds_slot = self.slot_bounds.clone();
        let keys_snapshot = self.slot_keys.clone();
        let offsets_snapshot = track.applied_offsets;
        let task_zone = div()
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(task_gap)
            .overflow_hidden()
            .on_children_prepainted(move |bounds, _, _| {
                if let Ok(mut slot) = bounds_slot.lock() {
                    *slot = keys_snapshot
                        .iter()
                        .cloned()
                        .zip(bounds)
                        .zip(offsets_snapshot.iter().copied())
                        .map(|((key, mut bounds), applied_x)| {
                            bounds.origin.x -= px(applied_x);
                            SlotLayout { key, bounds }
                        })
                        .collect();
                }
            })
            .children(track.items);

        let capsule_divider = || {
            div()
                .w(px(1.0))
                .h(px(20.0))
                .mx(px(2.0))
                .bg(rgba(pal.capsule_divider))
                .flex_shrink_0()
        };

        let right_capsule = div()
            .h(px(self.card_height()))
            .px(px(4.0))
            .rounded(px(self.card_radius()))
            .bg(rgba(pal.right_capsule_bg))
            .border_1()
            .border_color(rgba(pal.right_capsule_border))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .flex_shrink_0()
            .child(self.render_utility_button(
                "btn-tray-overflow",
                self.fluent_glyph(crate::taskbar::status_glyphs::TRAY_CHEVRON, 14.0),
                |view, _, _| {
                    crate::taskbar::shell::tray_probe::invoke_tray_overflow(
                        view.target_workarea.map(|w| w.bottom),
                    );
                },
                cx,
            ))
            .child(self.render_utility_button(
                "btn-ime",
                self.crisp_inline_label(
                    self.sys_status.ime_label.into(),
                    pal.text_primary,
                    &typo,
                    16.0,
                    text_shadow::TextAlign::Leading,
                    (pal.right_capsule_bg & 0xff) as f32 / 255.0,
                ),
                |_, _, _| {
                    toggle_ime();
                },
                cx,
            ))
            .child(capsule_divider())
            .child(self.render_quick_settings_button(cx))
            .child(capsule_divider())
            .child(self.render_clock_button(font_weight, &typo, cx));

        let right_zone = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .flex_shrink_0()
            .children(right_plugins)
            .child(right_capsule);

        let mut root = div()
            .id("island-ui-root")
            .relative()
            .size_full()
            .bg(gpui::transparent_black())
            .font(ui_font)
            .px(px(5.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|view, ev: &MouseUpEvent, _, _| {
                    hover_tip::hide_now();
                    let anchor = view.menu_anchor_for_point(ev.position);
                    let look = view.menu_look();
                    crate::diag::trace("ui", || {
                        format!(
                            "root rclick pos=({:.1},{:.1}) anchor_x={} bar_top={}",
                            f32::from(ev.position.x),
                            f32::from(ev.position.y),
                            anchor.button.left,
                            anchor.bar_top
                        )
                    });
                    request_bar_settings_menu(view.sys_status.takeover_active, anchor, look);
                }),
            );

        if centered {
            let cluster = div()
                .min_w_0()
                .flex_shrink()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(pinned_zone)
                .child(divider)
                .child(task_zone.flex_shrink());

            root = root
                .child(div().flex_1().min_w_0())
                .child(cluster)
                .child(div().flex_1().min_w_0())
                .child(right_zone);
        } else {
            root = root
                .child(pinned_zone)
                .child(divider)
                .child(task_zone.flex_1())
                .child(right_zone);
        }

        if still_animating || self.drag_motion.is_animating(anim_now, self.scale_factor) {
            window.request_animation_frame();
        }

        let entity = cx.entity();
        root.children(floating_overlay).child(
            canvas(
                |_, _, _| (),
                move |_, (), window, _| {
                    install_track_pointer(entity.clone(), window);
                },
            )
            .absolute()
            .size_full(),
        )
    }
}

fn install_track_pointer(entity: gpui::Entity<IslandUiView>, window: &mut Window) {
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
            let _ = entity.update(cx, |view, cx| view.track_mouse_move(ev, cx));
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

fn resolve_slot_anchor_bounds(
    slots: &[SlotLayout],
    slot_key: Option<&SlotKey>,
    at: Point<Pixels>,
    fallback_side: f32,
) -> (Bounds<Pixels>, Option<usize>) {
    if let Some(key) = slot_key {
        if let Some((idx, slot)) = slots
            .iter()
            .enumerate()
            .find(|(_, slot)| &slot.key == key && slot.bounds.contains(&at))
        {
            return (slot.bounds, Some(idx));
        }
    }
    if let Some((idx, slot)) = slots
        .iter()
        .enumerate()
        .find(|(_, slot)| slot.bounds.contains(&at))
    {
        return (slot.bounds, Some(idx));
    }
    if let Some(key) = slot_key {
        if let Some((idx, slot)) = slots.iter().enumerate().find(|(_, slot)| &slot.key == key) {
            return (slot.bounds, Some(idx));
        }
    }
    let side = fallback_side.max(1.0);
    let left = (f32::from(at.x) - side * 0.5).max(0.0);
    let fallback = Bounds {
        origin: Point {
            x: px(left),
            y: px(0.0),
        },
        size: gpui::Size {
            width: px(side),
            height: px(side),
        },
    };
    (fallback, None)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(key: SlotKey, left: f32, width: f32) -> SlotLayout {
        SlotLayout {
            key,
            bounds: Bounds {
                origin: Point {
                    x: px(left),
                    y: px(5.0),
                },
                size: gpui::Size {
                    width: px(width),
                    height: px(50.0),
                },
            },
        }
    }

    #[test]
    fn resolve_slot_anchor_prefers_matching_key_then_pointer_then_fallback() {
        let slots = [
            slot(SlotKey::Window(10), 100.0, 200.0),
            slot(SlotKey::Window(20), 306.0, 200.0),
            slot(SlotKey::Window(30), 512.0, 200.0),
        ];

        // Exact click inside the last slot by stable window key.
        let (b, idx) = resolve_slot_anchor_bounds(
            &slots,
            Some(&SlotKey::Window(30)),
            Point {
                x: px(610.0),
                y: px(30.0),
            },
            60.0,
        );
        assert_eq!(idx, Some(2));
        assert_eq!(f32::from(b.origin.x), 512.0);

        // Pointer slipped 1px outside top border still resolves by SlotKey even if order changed.
        let (b, idx) = resolve_slot_anchor_bounds(
            &slots,
            Some(&SlotKey::Window(30)),
            Point {
                x: px(610.0),
                y: px(1.0),
            },
            60.0,
        );
        assert_eq!(idx, Some(2));
        assert_eq!(f32::from(b.origin.x), 512.0);

        // Unknown key and pointer outside all slots centers on pointer instead of jumping to 0.
        let (b, idx) = resolve_slot_anchor_bounds(
            &slots,
            Some(&SlotKey::Window(999)),
            Point {
                x: px(800.0),
                y: px(30.0),
            },
            60.0,
        );
        assert_eq!(idx, None);
        assert_eq!(f32::from(b.origin.x), 770.0);
        assert_eq!(f32::from(b.size.width), 60.0);
    }
}

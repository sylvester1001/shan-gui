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
            MenuAnchor, mark_bar_config_dirty, request_bar_settings_menu,
            request_group_window_picker, take_bar_config_dirty, take_bar_menu_actions,
        },
        pinned::{PinnedAction, PinnedItem, items_for_config},
        pins::{
            ProgramRef, TrackMode, TrackOrder, index_at_pointer, merge_pinned_and_running,
            move_visual, order_pins, past_drag_threshold, pin_ids, prepare_drag,
        },
        plugin::{PluginRegistry, PluginSlot},
        sys_controls::{SystemStatus, current_system_status, start_status_sampler, toggle_ime},
        tasks::{
            ClickOutcome, IconCache, TaskWindowItem, activate_or_toggle_minimize,
            enumerate_taskbar_windows, group_windows_by_app, stabilize_window_order,
        },
    },
};

mod buttons;
mod focus;
pub(crate) mod palette;
mod right_zone;
pub(crate) mod typography;

use focus::{
    PendingFocus, WindowSnapshot, apply_focus_override, reconcile_pending_focus, snapshot_windows,
};
use typography::resolve_typography;

/// What a short click on a track slot does. A drag past the threshold never runs it.
#[derive(Clone)]
enum SlotAction {
    Launch(PinnedAppConfig),
    Activate(isize),
    Picker(Vec<(isize, String, bool)>),
}

#[derive(Clone)]
struct SlotPress {
    action: SlotAction,
    /// Group-mode icons and empty pin placeholders may rewrite `pinned_apps`.
    /// Window drags do not.
    persist_pins: bool,
}

struct TrackDrag {
    press_x: f32,
    press_y: f32,
    index: usize,
    origin_index: usize,
    dragging: bool,
    prepared: bool,
    persist_pins: bool,
    snapshot: TrackOrder,
    action: SlotAction,
    outside: bool,
    mode: TrackMode,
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
    last_snapshot: WindowSnapshot,
    fullscreen_detector: FullscreenDetector,
    fullscreen_hidden: bool,
    last_track_summary: String,
    track_order: TrackOrder,
    slot_bounds: Arc<Mutex<Vec<Bounds<Pixels>>>>,
    slot_presses: Vec<SlotPress>,
    drag: Option<TrackDrag>,
}

impl IslandUiView {
    pub fn new(
        layout: BarLayout,
        geom: ResolvedGeometry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        #[cfg(target_os = "windows")]
        let ui_hwnd_raw = crate::win32::hwnd_from_gpui_window(window)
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
                crate::win32::configure_ui_hwnd(ui_hwnd_raw, bar_phys, corner_radius_phys);
                crate::taskbar::fullscreen::register_ui_hwnd(ui_hwnd_raw);
                crate::glass::spawn_glass_thread(ui_hwnd_raw, geom, layout);
                crate::taskbar::fullscreen::spawn_fullscreen_watcher();
                if let Some(wa) = geom.target_workarea {
                    crate::taskbar::shell_bar::takeover_bottom_taskbar(wa);
                }
                start_status_sampler(ui_hwnd_raw);
                crate::taskbar::tray_probe::spawn_tray_probe_once();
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
                let ok = this
                    .update(cx, |view, cx| {
                        let now_hidden = crate::taskbar::fullscreen::sync_with_detector(
                            &view.fullscreen_detector,
                        );
                        let fs_resumed = view.fullscreen_hidden && !now_hidden;
                        view.fullscreen_hidden = now_hidden;
                        if view.fullscreen_hidden {
                            hover_tip::hide_now();
                            return;
                        }
                        let mut cfg_changed = view.config_watcher.poll();
                        if take_bar_config_dirty() {
                            cfg_changed |= view.config_watcher.reload_from_disk();
                        }
                        let (toggle_takeover_req, quit_req) = take_bar_menu_actions();
                        if quit_req {
                            crate::taskbar::shell_bar::restore_native_taskbar();
                            cx.quit();
                            return;
                        }
                        if toggle_takeover_req {
                            crate::taskbar::shell_bar::toggle_takeover(view.target_workarea);
                        }
                        if cfg_changed {
                            view.pinned = items_for_config(view.config_watcher.config());
                        }
                        let sys_changed = view.refresh_system_status();
                        let win_changed = view.refresh_windows();
                        let search_open = crate::win32::current_foreground_flyout()
                            == crate::win32::FLYOUT_SEARCH;
                        let search_changed = search_open != view.search_open;
                        if search_changed {
                            view.search_open = search_open;
                        }
                        let light_theme = crate::taskbar::tasks::system_uses_light_theme();
                        let theme_changed = light_theme != view.light_theme;
                        if theme_changed {
                            view.light_theme = light_theme;
                        }
                        if fs_resumed
                            || cfg_changed
                            || toggle_takeover_req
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
            }
        })
        .detach();

        let mut config_watcher = BarConfigWatcher::new("bar_config.toml");
        crate::taskbar::pins::import_native_pins_if_needed(&mut config_watcher);
        let pinned = items_for_config(config_watcher.config());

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
            light_theme: crate::taskbar::tasks::system_uses_light_theme(),
            last_snapshot: Vec::new(),
            fullscreen_detector: FullscreenDetector::new(),
            fullscreen_hidden: false,
            last_track_summary: String::new(),
            track_order: TrackOrder::new(),
            slot_bounds: Arc::new(Mutex::new(Vec::new())),
            slot_presses: Vec::new(),
            drag: None,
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
        // Balance 45deg squircle clearance (`~8.6px` at R=18) with perceptual corner softness
        // so the inner circular turn matches the outer p=2.8 squircle (`~10.5px` at R=18).
        (self.bar_corner_radius * 0.58).clamp(8.5, 13.0)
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
        let Ok(bounds) = self.slot_bounds.lock() else {
            return Vec::new();
        };
        bounds
            .iter()
            .map(|slot| {
                (
                    f32::from(slot.origin.x),
                    f32::from(slot.origin.x + slot.size.width),
                )
            })
            .collect()
    }

    fn track_mouse_down(&mut self, ev: &MouseDownEvent, _cx: &mut Context<Self>) {
        if ev.button != MouseButton::Left {
            return;
        }
        let Ok(bounds) = self.slot_bounds.lock() else {
            return;
        };
        let Some(index) = bounds.iter().position(|slot| slot.contains(&ev.position)) else {
            return;
        };
        let Some(press) = self.slot_presses.get(index).cloned() else {
            return;
        };
        let mode = if self.effective_compact_icons() {
            TrackMode::Group
        } else {
            TrackMode::Separate
        };
        self.drag = Some(TrackDrag {
            press_x: f32::from(ev.position.x),
            press_y: f32::from(ev.position.y),
            index,
            origin_index: index,
            dragging: false,
            prepared: false,
            persist_pins: press.persist_pins,
            snapshot: self.track_order.clone(),
            action: press.action,
            outside: false,
            mode,
        });
    }

    fn track_mouse_move(&mut self, ev: &MouseMoveEvent, inside_bar: bool, cx: &mut Context<Self>) {
        if self.drag.is_none() || !ev.dragging() {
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
        let dx = f32::from(ev.position.x) - press_x;
        let dy = f32::from(ev.position.y) - press_y;
        if !already && !past_drag_threshold(dx, dy) {
            return;
        }
        let mut changed = false;
        if let Some(drag) = self.drag.as_mut() {
            if !drag.dragging {
                drag.dragging = true;
                hover_tip::hide_now();
                changed = true;
            }
        }
        if !inside_bar {
            if self.drag.as_ref().is_some_and(|drag| !drag.outside) {
                if let Some(drag) = self.drag.as_mut() {
                    self.track_order = drag.snapshot.clone();
                    drag.index = drag.origin_index;
                    drag.outside = true;
                    drag.prepared = false;
                }
                changed = true;
            }
            if changed {
                cx.notify();
            }
            return;
        }
        if self.drag.as_ref().is_some_and(|drag| drag.outside) {
            if let Some(drag) = self.drag.as_mut() {
                drag.outside = false;
                drag.prepared = false;
            }
            changed = true;
        }
        if self.drag.as_ref().is_some_and(|drag| !drag.prepared) {
            let roster = self.track_roster();
            if let Some(drag) = self.drag.as_mut() {
                drag.index = prepare_drag(&mut self.track_order, drag.index, &roster);
                drag.prepared = true;
            }
            changed = true;
        }
        let spans = self.slot_spans();
        let Some(index) = self.drag.as_ref().map(|drag| drag.index) else {
            return;
        };
        if spans.len() != self.track_order.len() {
            if changed {
                cx.notify();
            }
            return;
        }
        let target = index_at_pointer(f32::from(ev.position.x), index, &spans);
        if target != index {
            move_visual(&mut self.track_order, index, target);
            if let Some(drag) = self.drag.as_mut() {
                drag.index = target;
            }
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    fn track_mouse_up(
        &mut self,
        ev: &MouseUpEvent,
        inside_bar: bool,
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
        if drag.outside || !inside_bar {
            self.track_order = drag.snapshot;
        } else if drag.persist_pins {
            self.persist_pin_order();
        }
        cx.notify();
    }

    fn cancel_drag(&mut self, cx: &mut Context<Self>) {
        if let Some(drag) = self.drag.take() {
            self.track_order = drag.snapshot;
            cx.notify();
        }
    }

    fn run_slot_action(&mut self, action: SlotAction, anchor: MenuAnchor, cx: &mut Context<Self>) {
        match action {
            SlotAction::Launch(app) => crate::taskbar::launch::launch(&app),
            SlotAction::Activate(hwnd) => {
                let outcome = activate_or_toggle_minimize(hwnd);
                if self.apply_click_optimistic(hwnd, outcome) {
                    cx.notify();
                }
            }
            SlotAction::Picker(entries) => {
                let look = self.menu_look();
                request_group_window_picker(entries, anchor, look)
            }
        }
    }

    pub(super) fn menu_look(&self) -> crate::theme::MenuLook {
        let cfg = self.config_watcher.config();
        crate::theme::menu_look(
            cfg.font_preset,
            cfg.cjk_font_weight,
            cfg.inactive_card_style,
        )
    }

    pub(super) fn menu_anchor_at(&self, at: Point<Pixels>) -> MenuAnchor {
        let button = self
            .slot_bounds
            .lock()
            .ok()
            .and_then(|bounds| bounds.iter().find(|slot| slot.contains(&at)).copied())
            .map(|bounds| self.bounds_to_phys(bounds))
            .unwrap_or_else(|| self.fallback_button());
        MenuAnchor {
            button,
            bar_top: self.bar_top_phys,
            scale: self.scale_factor.max(1.0),
        }
    }

    fn menu_anchor_for_index(&self, index: usize) -> MenuAnchor {
        let button = self
            .slot_bounds
            .lock()
            .ok()
            .and_then(|bounds| bounds.get(index).copied())
            .map(|bounds| self.bounds_to_phys(bounds))
            .unwrap_or_else(|| self.fallback_button());
        MenuAnchor {
            button,
            bar_top: self.bar_top_phys,
            scale: self.scale_factor.max(1.0),
        }
    }

    fn bounds_to_phys(&self, bounds: Bounds<Pixels>) -> PhysRect {
        let scale = self.scale_factor.max(1.0);
        let left = self.bar_left_phys + (f32::from(bounds.origin.x) * scale).round() as i32;
        let top = self.bar_top_phys + (f32::from(bounds.origin.y) * scale).round() as i32;
        PhysRect {
            left,
            top,
            right: left + (f32::from(bounds.size.width) * scale).round() as i32,
            bottom: top + (f32::from(bounds.size.height) * scale).round() as i32,
        }
    }

    fn fallback_button(&self) -> PhysRect {
        let side = (self.bar_height * self.scale_factor.max(1.0)).round() as i32;
        PhysRect {
            left: self.bar_left_phys,
            top: self.bar_top_phys,
            right: self.bar_left_phys + side.max(1),
            bottom: self.bar_top_phys + side.max(1),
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
        let mut system_els = Vec::new();
        for item in &pinned_snapshot {
            if matches!(item.action, PinnedAction::LaunchPin(_)) {
                continue;
            }
            system_els.push(self.render_pinned_button(item, false, false, cx));
        }
        let track_els = self.render_app_track(compact_icons, centered, idle_style, &typo, cx);

        let pinned_zone = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .flex_shrink_0()
            .children(system_els);

        let divider = div()
            .w(px(1.0))
            .h(px(26.0))
            .bg(rgba(0xffffff22))
            .flex_shrink_0();

        let task_gap = if compact_icons { px(4.0) } else { px(6.0) };
        let bounds_slot = self.slot_bounds.clone();
        let task_zone = div()
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(task_gap)
            .overflow_hidden()
            .on_children_prepainted(move |bounds, _, _| {
                if let Ok(mut slot) = bounds_slot.lock() {
                    *slot = bounds;
                }
            })
            .children(track_els);

        let capsule_divider = || {
            div()
                .w(px(1.0))
                .h(px(20.0))
                .mx(px(2.0))
                .bg(rgba(0xffffff16))
                .flex_shrink_0()
        };

        let right_capsule = div()
            .h(px(self.card_height()))
            .px(px(4.0))
            .rounded(px(self.card_radius()))
            .bg(rgba(palette::RIGHT_CAPSULE_BG))
            .border_1()
            .border_color(rgba(palette::RIGHT_CAPSULE_BORDER))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .flex_shrink_0()
            .child(self.render_utility_button(
                "btn-tray-overflow",
                self.fluent_glyph(crate::taskbar::status_glyphs::TRAY_CHEVRON, 12.0),
                |view, _, _| {
                    crate::taskbar::tray_probe::invoke_tray_overflow(
                        view.target_workarea.map(|w| w.bottom),
                    );
                },
                cx,
            ))
            .child(self.render_utility_button(
                "btn-ime",
                self.crisp_label(
                    self.sys_status.ime_label.into(),
                    palette::TEXT_PRIMARY,
                    &typo,
                ),
                |_, _, _| {
                    toggle_ime();
                },
                cx,
            ))
            .child(capsule_divider())
            .child(self.render_quick_settings_button(cx))
            .child(capsule_divider())
            .child(self.render_clock_button(font_weight, cx));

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
                cx.listener(|view, _, _, _| {
                    request_bar_settings_menu(
                        view.config_watcher.config_path(),
                        view.config_watcher.config().clone(),
                        view.config_watcher.sys_settings(),
                        view.sys_status.takeover_active,
                    );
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

        let entity = cx.entity();
        root.child(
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
        move |ev: &MouseMoveEvent, phase: DispatchPhase, window, cx| {
            if !phase.bubble() {
                return;
            }
            let inside = pointer_inside_bar(window, ev.position);
            let _ = entity.update(cx, |view, cx| view.track_mouse_move(ev, inside, cx));
        }
    });
    window.on_mouse_event({
        let entity = entity.clone();
        move |ev: &MouseUpEvent, phase: DispatchPhase, window, cx| {
            if !phase.bubble() {
                return;
            }
            let inside = pointer_inside_bar(window, ev.position);
            let _ = entity.update(cx, |view, cx| view.track_mouse_up(ev, inside, window, cx));
        }
    });
}

fn pointer_inside_bar(window: &Window, pos: Point<Pixels>) -> bool {
    let size = window.viewport_size();
    let x = f32::from(pos.x);
    let y = f32::from(pos.y);
    x >= 0.0 && y >= 0.0 && x < f32::from(size.width) && y < f32::from(size.height)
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

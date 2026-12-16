//! Bar UI root view (`IslandUiView`): state, layout metrics, and top-level render composition.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, MouseUpEvent, ParentElement, Render,
    Styled, Window, canvas, div, prelude::FluentBuilder, px, rgba,
};

use crate::{
    config::{BarConfigWatcher, ResolvedAlignment, ResolvedCombineMode},
    layout::{BarLayout, PhysRect, ResolvedGeometry},
    taskbar::{
        fullscreen::FullscreenDetector,
        hover_tip,
        menu::request_bar_settings_menu,
        pinned::{PinnedAction, PinnedItem, items_for_config},
        pins::{ProgramRef, TrackOrder},
        plugin::{PluginRegistry, PluginSlot},
        sys_controls::{SystemStatus, current_system_status, toggle_ime},
        tasks::{IconCache, TaskWindowItem},
    },
};

mod anchor;
mod components;
mod drag_input;
mod drag_motion;
mod focus;
pub(crate) mod palette;
mod poll;
mod right_zone;
pub(crate) mod settings;
pub(crate) mod text_shadow;
mod track;
pub(crate) mod typography;
#[cfg(windows)]
mod win32_host;

use anchor::SlotLayout;
use drag_input::{SlotAction, SlotPress, TrackDrag, install_track_pointer};
use drag_motion::DragMotionState;
use focus::{PendingFocus, WindowSnapshot};
use typography::resolve_typography;

/// Stable identity for one slot in the unified app track, decoupling anchor
/// lookup from raw child array indices.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum SlotKey {
    Pin(String),
    Group(String),
    Window(isize),
}

pub struct IslandUiView {
    ui_hwnd_raw: isize,
    target_workarea: Option<PhysRect>,
    bar_logical_w: f32,
    bar_left_phys: i32,
    bar_width_phys: i32,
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
    pending_glass_theme: Option<crate::theme::GlassThemeKind>,
    startup_ready_armed: bool,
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
    dock_width_current: f32,
    dock_width_initialized: bool,
    dock_width_animating: bool,
    dock_width_last_tick: Instant,
    right_zone_width_log: Arc<Mutex<f32>>,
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
        let ui_hwnd_raw = {
            let _ = window;
            0
        };

        #[cfg(target_os = "windows")]
        crate::taskbar::fullscreen::begin_startup_cloak(ui_hwnd_raw);

        #[cfg(target_os = "windows")]
        Self::spawn_startup_tasks(ui_hwnd_raw, layout, geom, cx);
        Self::spawn_config_wake_loop(cx);
        Self::spawn_poll_loop(cx);

        let mut config_watcher = BarConfigWatcher::new(crate::paths::config_file_path());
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
            bar_width_phys: geom.bar_phys.width(),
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
            pending_glass_theme: None,
            startup_ready_armed: false,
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
            dock_width_current: f32::from(geom.bar_logical.size.width),
            dock_width_initialized: false,
            dock_width_animating: false,
            dock_width_last_tick: Instant::now(),
            right_zone_width_log: Arc::new(Mutex::new(266.0)),
        }
    }

    fn effective_compact_icons(&self) -> bool {
        let cfg = self.config_watcher.config();
        let sys = self.config_watcher.sys_settings();
        match cfg.effective_combine_mode(sys) {
            ResolvedCombineMode::Always => true,
            ResolvedCombineMode::Never => false,
            ResolvedCombineMode::WhenFull => {
                if self.windows.is_empty() {
                    return false;
                }
                let card_h = self.card_height();
                let sys_count = self
                    .pinned
                    .iter()
                    .filter(|p| !matches!(p.action, PinnedAction::LaunchPin(_)))
                    .count() as f32;
                let sys_zone_w = sys_count * card_h + (sys_count - 1.0).max(0.0) * 4.0 + 17.0;
                let right_zone_w = 276.0;
                let avail_mid_w = (self.bar_logical_w
                    - self.bar_inset() * 2.0
                    - sys_zone_w
                    - right_zone_w
                    - 16.0)
                    .max(180.0);

                let centered = cfg.effective_alignment(sys) == ResolvedAlignment::Center;
                let typo = resolve_typography(cfg.font_preset, cfg.cjk_font_weight);
                let mut open_apps = std::collections::HashSet::with_capacity(self.windows.len());
                let mut required_w = 0.0f32;
                for w in &self.windows {
                    open_apps.insert(w.app_key.as_str());
                    let natural_w = track::adaptive_task_card_width(
                        self.measure_label_width(&w.title, &typo),
                        centered,
                    );
                    required_w += natural_w.min(112.0) + 6.0;
                }
                let pinned_launch = self
                    .pinned
                    .iter()
                    .filter(|p| matches!(p.action, PinnedAction::LaunchPin(_)))
                    .count();
                let extra_pins = pinned_launch.saturating_sub(open_apps.len()) as f32;
                required_w += extra_pins * (card_h + 6.0);
                required_w > avail_mid_w
            }
        }
    }

    fn card_height(&self) -> f32 {
        (self.bar_height - 14.0).max(36.0)
    }

    fn bar_inset(&self) -> f32 {
        ((self.bar_height - self.card_height()) * 0.5).max(5.0)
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

    pub(in crate::ui) fn tooltip_host(&self) -> components::tooltip::TooltipHost {
        let cfg = self.config_watcher.config();
        components::tooltip::TooltipHost {
            ui_hwnd_raw: self.ui_hwnd_raw,
            bar_left_phys: self.bar_left_phys,
            bar_width_phys: self.bar_width_phys,
            bar_top_phys: self.bar_top_phys,
            scale_factor: self.scale_factor,
            look: crate::theme::tooltip_look(
                cfg.font_preset,
                cfg.cjk_font_weight,
                self.resolved_glass_theme(),
            ),
            suppressed: self.is_dragging(),
        }
    }
}

impl Render for IslandUiView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let anim_now = Instant::now();
        let still_animating = self.drag_motion.tick(anim_now, self.scale_factor);

        let cfg = self.config_watcher.config().clone();
        let alignment = cfg.effective_alignment(self.config_watcher.sys_settings());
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
            pinned_els.push(self.render_pinned_button(item, None, false, compact_icons, cx));
        }
        let system_els = pinned_els;
        let sys_gap_px = if compact_icons { 6.0 } else { 4.0 };
        let task_gap_px = if compact_icons { 8.0 } else { 6.0 };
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

        let sys_btn_count = system_els.len();
        let pinned_zone = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(sys_gap_px))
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
            .h_full()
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
                |_| "显示隐藏的图标".to_string(),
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
                |view| crate::taskbar::sys_controls::ime_tooltip(&view.sys_status),
                |_, _, _| {
                    toggle_ime();
                },
                cx,
            ))
            .child(capsule_divider())
            .child(self.render_quick_settings_button(cx))
            .child(capsule_divider())
            .child(self.render_clock_button(font_weight, &typo, cx));

        let right_w_slot = self.right_zone_width_log.clone();
        let right_zone = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_shrink_0()
            .on_children_prepainted(move |bounds, _, _| {
                if let Some(b) = bounds.first() {
                    let w = f32::from(b.size.width).ceil();
                    if w > 40.0 {
                        if let Ok(mut slot) = right_w_slot.lock() {
                            // Ignore sub-pixel/1px DPI rounding jitter so Dock width never
                            // micro-oscillates left and right.
                            if (w - *slot).abs() >= 1.5 {
                                *slot = w;
                            }
                        }
                    }
                }
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .flex_shrink_0()
                    .children(right_plugins)
                    .child(right_capsule),
            );

        let side = self.card_height();
        let pinned_w = sys_btn_count as f32 * side
            + (sys_btn_count.saturating_sub(1)) as f32 * sys_gap_px;
        let right_w = self
            .right_zone_width_log
            .lock()
            .map(|g| *g)
            .unwrap_or(266.0);
        let is_dock = cfg.is_dock_mode();
        let target_bar_w = if is_dock {
            let track_n = self.slot_keys.len();
            let task_w = track_n as f32 * side
                + (track_n.saturating_sub(1)) as f32 * task_gap_px;
            let gaps = 24.0; // 3 gaps of 8dp between [pinned_zone, divider, task_zone, right_zone]
            let content_w = self.bar_inset() * 2.0 + pinned_w + 1.0 + task_w + right_w + gaps;
            content_w.clamp(280.0, self.bar_logical_w)
        } else {
            self.bar_logical_w
        };

        // Strictly monotonic analytic exponential ease (`1 - exp(-k * dt)`): guaranteed zero
        // overshoot and zero end-of-motion jitter at any refresh rate or frame drop, while
        // starting smoothly from rest without a stale idle-time jump.
        let dt = if self.dock_width_animating {
            anim_now
                .saturating_duration_since(self.dock_width_last_tick)
                .as_secs_f32()
                .clamp(0.001, 0.033)
        } else {
            1.0 / 120.0
        };
        self.dock_width_last_tick = anim_now;

        let dock_width_animating = if !self.dock_width_initialized {
            self.dock_width_initialized = true;
            self.dock_width_current = target_bar_w;
            false
        } else {
            let diff = target_bar_w - self.dock_width_current;
            if diff.abs() < 0.4 {
                self.dock_width_current = target_bar_w;
                false
            } else {
                let alpha = 1.0 - (-16.0 * dt).exp();
                self.dock_width_current += diff * alpha;
                if (target_bar_w - self.dock_width_current).abs() < 0.4 {
                    self.dock_width_current = target_bar_w;
                    false
                } else {
                    true
                }
            }
        };
        self.dock_width_animating = dock_width_animating;
        let current_bar_w = self.dock_width_current.clamp(280.0, self.bar_logical_w);
        let is_compact_pill = is_dock || (self.bar_logical_w - current_bar_w) > 0.5;

        let mut root = div()
            .id("island-ui-root")
            .relative()
            .size_full()
            .bg(gpui::transparent_black())
            .font(ui_font)
            .when(!is_compact_pill, |this| {
                this.px(px(self.bar_inset())).gap(px(8.0))
            })
            .when(is_compact_pill, |this| this.justify_center())
            .flex()
            .flex_row()
            .items_center()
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

        if is_compact_pill {
            let mut shell = div()
                .w(px(current_bar_w))
                .h_full()
                .px(px(self.bar_inset()))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .overflow_hidden();

            if is_dock {
                shell = shell
                    .child(pinned_zone)
                    .child(divider)
                    .child(task_zone.flex_1())
                    .child(right_zone);
            } else if centered {
                // Keep centered taskbar icons locked dead-center AND lay out `task_zone` at its
                // exact final steady-state max width while `shell` smoothly unmasks outward so
                // ellipsis (`...`) labels never re-truncate or flash extra characters on any frame.
                let final_task_max_w = (self.bar_logical_w
                    - self.bar_inset() * 2.0
                    - pinned_w
                    - 1.0
                    - right_w * 2.0
                    - 32.0)
                    .max(120.0);
                let frozen_task = div()
                    .min_w_0()
                    .flex_shrink()
                    .overflow_hidden()
                    .child(task_zone.max_w(px(final_task_max_w)).flex_shrink_0());
                let cluster = div()
                    .min_w_0()
                    .flex_shrink()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(pinned_zone)
                    .child(divider)
                    .child(frozen_task);
                let right_slot = div()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .child(right_zone);
                shell = shell
                    .child(div().flex_1().min_w_0())
                    .child(cluster)
                    .child(right_slot);
            } else {
                // Lay out `task_zone` at its exact final full-bar width inside an `overflow_hidden`
                // viewport so tags render at their exact steady-state widths from frame 0 with zero
                // `...` re-truncation while `shell` glides open to full width.
                let final_task_w = (self.bar_logical_w
                    - self.bar_inset() * 2.0
                    - pinned_w
                    - 1.0
                    - right_w
                    - 24.0)
                    .max(120.0);
                let frozen_task = div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(task_zone.w(px(final_task_w)).flex_shrink_0());
                shell = shell
                    .child(pinned_zone)
                    .child(divider)
                    .child(frozen_task)
                    .child(right_zone);
            }
            root = root.child(shell);
        } else if centered {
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

            // True full-bar centering: equal `flex_1()` left/right wings center `cluster` on the
            // bar's exact geometric midpoint, while `right_slot` keeps its intrinsic min-width so
            // wide window sets gracefully push left instead of ever colliding with `right_zone`.
            let right_slot = div()
                .flex_1()
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .child(right_zone);

            root = root
                .child(div().flex_1().min_w_0())
                .child(cluster)
                .child(right_slot);
        } else {
            root = root
                .child(pinned_zone)
                .child(divider)
                .child(task_zone.flex_1())
                .child(right_zone);
        }

        if still_animating
            || dock_width_animating
            || self.drag_motion.is_animating(anim_now, self.scale_factor)
        {
            window.request_animation_frame();
        }

        let pill_publish = if is_compact_pill {
            let w_phys = (current_bar_w * self.scale_factor)
                .round()
                .clamp(120.0, self.bar_width_phys as f32);
            let left_phys =
                self.bar_left_phys + ((self.bar_width_phys as f32 - w_phys) * 0.5).round() as i32;
            let right_phys = left_phys + w_phys.round() as i32;
            (w_phys, Some((left_phys, right_phys)))
        } else {
            (0.0, None)
        };

        let pending_theme = self.pending_glass_theme.take();
        if self.startup_ready_armed {
            self.startup_ready_armed = false;
            window.on_next_frame(|_, _| {
                crate::taskbar::fullscreen::mark_startup_ui_ready();
            });
        }

        let entity = cx.entity();
        root.children(floating_overlay).child(
            canvas(
                |_, _, _| (),
                move |_, (), window, _| {
                    install_track_pointer(entity.clone(), window);
                    crate::glass::bridge::publish_bar_pill_geometry(
                        pill_publish.0,
                        pill_publish.1,
                    );
                    if let Some(theme) = pending_theme {
                        crate::glass::bridge::publish_theme(theme);
                    }
                },
            )
            .absolute()
            .size_full(),
        )
    }
}

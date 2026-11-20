//! Bar UI root view (`IslandUiView`): state, polling, and the top-level layout.

use std::time::{Duration, Instant};

use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, MouseButton, ParentElement, Render,
    Styled, Timer, Window, div, px, rgba,
};

use crate::{
    config::{BarConfigWatcher, ResolvedAlignment, ResolvedCombineMode},
    layout::{BarLayout, PhysRect, ResolvedGeometry},
    taskbar::{
        fullscreen::FullscreenDetector,
        hover_tip,
        menu::{request_bar_settings_menu, take_bar_config_dirty, take_bar_menu_actions},
        pinned::{PinnedItem, items_for_config},
        plugin::{PluginRegistry, PluginSlot},
        sys_controls::{SystemStatus, current_system_status, start_status_sampler, toggle_ime},
        tasks::{
            ClickOutcome, IconCache, TaskWindowItem, enumerate_taskbar_windows,
            group_windows_by_app_ordered, stabilize_window_order,
        },
    },
};

mod buttons;
mod focus;
mod palette;
mod right_zone;
mod typography;

use focus::{
    PendingFocus, WindowSnapshot, apply_focus_override, reconcile_pending_focus, snapshot_windows,
};
use typography::resolve_typography;

pub struct IslandUiView {
    ui_hwnd_raw: isize,
    target_workarea: Option<PhysRect>,
    bar_logical_w: f32,
    bar_top_phys: i32,
    bar_height: f32,
    bar_corner_radius: f32,
    config_watcher: BarConfigWatcher,
    pinned: Vec<PinnedItem>,
    windows: Vec<TaskWindowItem>,
    window_order: Vec<isize>,
    app_order: Vec<String>,
    pending_focus: Option<PendingFocus>,
    icon_cache: IconCache,
    plugins: PluginRegistry,
    sys_status: SystemStatus,
    search_open: bool,
    light_theme: bool,
    last_snapshot: WindowSnapshot,
    fullscreen_detector: FullscreenDetector,
    fullscreen_hidden: bool,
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
            bar_top_phys: geom.bar_phys.top,
            bar_height: layout.height,
            bar_corner_radius: layout.corner_radius,
            config_watcher,
            pinned,
            windows: Vec::new(),
            window_order: Vec::new(),
            app_order: Vec::new(),
            pending_focus: None,
            icon_cache: IconCache::default(),
            plugins: PluginRegistry::new(),
            sys_status: current_system_status(),
            search_open: false,
            light_theme: crate::taskbar::tasks::system_uses_light_theme(),
            last_snapshot: Vec::new(),
            fullscreen_detector: FullscreenDetector::new(),
            fullscreen_hidden: false,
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
        let mut pinned_els = Vec::with_capacity(self.pinned.len());
        for item in &self.pinned {
            pinned_els.push(self.render_pinned_button(item, cx));
        }

        let task_els: Vec<AnyElement> = if compact_icons {
            let groups = group_windows_by_app_ordered(&self.windows, &mut self.app_order);
            groups
                .iter()
                .map(|g| self.render_group_button(g, cx).into_any_element())
                .collect()
        } else {
            self.windows
                .iter()
                .map(|w| {
                    self.render_window_button(w, centered, idle_style, &typo, cx)
                        .into_any_element()
                })
                .collect()
        };

        let pinned_zone = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .flex_shrink_0()
            .children(pinned_els);

        let divider = div()
            .w(px(1.0))
            .h(px(26.0))
            .bg(rgba(0xffffff22))
            .flex_shrink_0();

        let task_gap = if compact_icons { px(4.0) } else { px(6.0) };
        let task_zone = div()
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(task_gap)
            .overflow_hidden()
            .children(task_els);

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
                self.crisp_label(self.sys_status.ime_label.into(), palette::TEXT_PRIMARY, &typo),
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

        root
    }
}

use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyElement, Context, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Render, RenderImage, ScrollDelta, ScrollWheelEvent, SharedString,
    StatefulInteractiveElement, Styled, Timer, Window, div, img, px, rgba,
};

use crate::{
    config::{BarConfigWatcher, InactiveCardStyle, ResolvedAlignment, ResolvedCombineMode},
    layout::{BarLayout, PhysRect, ResolvedGeometry},
    taskbar::{
        fullscreen::FullscreenDetector,
        pinned::{PinnedAction, PinnedItem, default_pinned_items, execute_pinned_action},
        plugin::{PluginRegistry, PluginSlot},
        sys_controls::{
            NetworkState, SystemStatus, adjust_volume_steps, current_system_status,
            start_status_sampler, toggle_ime, toggle_mute, toggle_notification_center,
            toggle_quick_settings,
        },
        win_list::{
            IconCache, TaskAppGroup, TaskWindowItem, activate_or_toggle_minimize,
            enumerate_taskbar_windows, group_windows_by_app, request_bar_settings_menu,
            request_group_window_picker, request_window_context_menu, take_bar_config_dirty,
            take_bar_menu_actions,
        },
    },
};

mod palette {
    pub const TEXT_PRIMARY: u32 = 0xf8fafcff;
    pub const TEXT_SECONDARY: u32 = 0xffffffc8;
    pub const TEXT_MUTED: u32 = 0xffffffa2;

    pub const ICON_HOVER_BG: u32 = 0x0f172a26;
    pub const ICON_PRESSED_BG: u32 = 0x0f172a3d;
    pub const ICON_ACTIVE_BG: u32 = 0x0f172a42;

    pub const PILL_ACTIVE_BG: u32 = 0x0f172a4d;
    pub const PILL_ACTIVE_BORDER: u32 = 0xffffff1c;
    pub const PILL_HOVER_BG: u32 = 0x0f172a36;
    pub const PILL_PRESSED_BG: u32 = 0x0f172a52;
    pub const PILL_IDLE_CHARCOAL_BG: u32 = 0x0f172a29;
    pub const PILL_IDLE_MIST_BG: u32 = 0x0f172a12;

    pub const RIGHT_CAPSULE_BG: u32 = 0x0f172a33;
    pub const RIGHT_CAPSULE_BORDER: u32 = 0xffffff14;
    pub const RIGHT_ITEM_HOVER: u32 = 0xffffff14;
    pub const RIGHT_ITEM_PRESSED: u32 = 0xffffff22;

    pub const INDICATOR_ACTIVE: u32 = 0x60a5faff;
    pub const INDICATOR_OPEN: u32 = 0xffffffbd;
    pub const BADGE_BG: u32 = 0x0f172a8a;
}

pub struct IslandUiView {
    ui_hwnd_raw: isize,
    target_workarea: Option<PhysRect>,
    bar_logical_w: f32,
    bar_height: f32,
    bar_corner_radius: f32,
    config_watcher: BarConfigWatcher,
    pinned: Vec<PinnedItem>,
    windows: Vec<TaskWindowItem>,
    icon_cache: IconCache,
    plugins: PluginRegistry,
    sys_status: SystemStatus,
    last_snapshot: Vec<(isize, String, bool, bool)>,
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
                        let sys_changed = view.refresh_system_status();
                        let win_changed = view.refresh_windows();
                        if fs_resumed || cfg_changed || toggle_takeover_req || sys_changed || win_changed {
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

        Self {
            ui_hwnd_raw,
            target_workarea: geom.target_workarea,
            bar_logical_w: f32::from(geom.bar_logical.size.width),
            bar_height: layout.height,
            bar_corner_radius: layout.corner_radius,
            config_watcher: BarConfigWatcher::new("bar_config.toml"),
            pinned: default_pinned_items(),
            windows: Vec::new(),
            icon_cache: IconCache::default(),
            plugins: PluginRegistry::new(),
            sys_status: current_system_status(),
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
                    let avail_mid_w = (self.bar_logical_w - 28.0 - 260.0 - 380.0).max(180.0);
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

    fn refresh_windows(&mut self) -> bool {
        let items = enumerate_taskbar_windows(self.ui_hwnd_raw, &mut self.icon_cache);
        let next_snap: Vec<(isize, String, bool, bool)> = items
            .iter()
            .map(|w| (w.hwnd_raw, w.title.clone(), w.is_active, w.is_minimized))
            .collect();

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

    fn crisp_label(&self, text: SharedString, color: u32, weight: FontWeight) -> impl IntoElement {
        div()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .text_size(px(12.5))
            .font_weight(weight)
            .text_color(rgba(color))
            .child(text)
    }

    fn start_logo(&self) -> impl IntoElement {
        let pane = |color: u32| div().w(px(7.0)).h(px(7.0)).rounded(px(1.5)).bg(rgba(color));
        div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(2.0))
                    .child(pane(0x60a5faff))
                    .child(pane(0x38bdf8ff)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(2.0))
                    .child(pane(0x3b82f6ff))
                    .child(pane(0x0ea5e9ff)),
            )
    }

    fn render_pinned_button(
        &self,
        item: &PinnedItem,
        compact_icons: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let hover_bg: Hsla = rgba(palette::ICON_HOVER_BG).into();
        let active_bg: Hsla = rgba(palette::ICON_PRESSED_BG).into();
        let action = item.action.clone();
        let label = SharedString::from(item.label);

        let icon_el: AnyElement = match (&item.action, &item.icon) {
            (PinnedAction::StartMenu, _) => self.start_logo().into_any_element(),
            (_, Some(render_img)) => img(render_img.clone())
                .w(px(20.0))
                .h(px(20.0))
                .into_any_element(),
            (PinnedAction::Search, None) => div()
                .text_sm()
                .text_color(rgba(palette::TEXT_PRIMARY))
                .child("🔍")
                .into_any_element(),
            _ => div()
                .text_sm()
                .text_color(rgba(palette::TEXT_PRIMARY))
                .child("📁")
                .into_any_element(),
        };

        let base = div()
            .id(item.id)
            .h(px(self.card_height()))
            .rounded(px(self.card_radius()))
            .hover(move |s| s.bg(hover_bg))
            .active(move |s| s.bg(active_bg))
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .flex_shrink_0()
            .on_click(cx.listener(move |_, _, _, _| {
                execute_pinned_action(&action);
            }));

        if compact_icons {
            base.w(px(46.0)).justify_center().child(icon_el)
        } else {
            base.px(px(12.0))
                .gap(px(7.0))
                .child(icon_el)
                .child(self.crisp_label(label, palette::TEXT_PRIMARY, FontWeight::MEDIUM))
        }
    }

    fn render_app_icon(
        &self,
        icon: &Option<Arc<RenderImage>>,
        fallback_title: &str,
        size_px: f32,
    ) -> AnyElement {
        if let Some(render_img) = icon {
            img(render_img.clone())
                .w(px(size_px))
                .h(px(size_px))
                .flex_shrink_0()
                .into_any_element()
        } else {
            let initial = fallback_title
                .chars()
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_else(|| "?".to_string());
            div()
                .w(px(size_px))
                .h(px(size_px))
                .rounded(px(5.0))
                .bg(rgba(palette::RIGHT_CAPSULE_BG))
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .text_xs()
                .text_color(rgba(palette::TEXT_PRIMARY))
                .child(initial)
                .into_any_element()
        }
    }

    fn render_window_indicator(&self, is_active: bool, compact_dot: bool) -> AnyElement {
        let (w, h, color) = if is_active {
            (px(14.0), px(2.5), palette::INDICATOR_ACTIVE)
        } else if compact_dot {
            (px(4.0), px(4.0), palette::INDICATOR_OPEN)
        } else {
            (px(6.0), px(2.5), palette::INDICATOR_OPEN)
        };
        div()
            .absolute()
            .bottom(px(2.0))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(div().w(w).h(h).rounded(px(3.0)).bg(rgba(color)))
            .into_any_element()
    }

    fn render_window_button(
        &self,
        item: &TaskWindowItem,
        centered: bool,
        idle_style: InactiveCardStyle,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let hover_bg: Hsla = rgba(palette::PILL_HOVER_BG).into();
        let pressed_bg: Hsla = rgba(palette::PILL_PRESSED_BG).into();
        let active_bg: Hsla = rgba(palette::PILL_ACTIVE_BG).into();

        let hwnd_raw = item.hwnd_raw;
        let is_active = item.is_active;
        let is_min = item.is_minimized;

        let (text_color, font_weight) = if is_active {
            (palette::TEXT_PRIMARY, FontWeight::SEMIBOLD)
        } else if is_min {
            (palette::TEXT_MUTED, FontWeight::MEDIUM)
        } else {
            (palette::TEXT_PRIMARY, FontWeight::MEDIUM)
        };

        let icon_el = self.render_app_icon(&item.icon, &item.title, 20.0);
        let sized = if centered {
            div()
                .id(("win-item", hwnd_raw as usize))
                .w(px(176.0))
                .min_w(px(96.0))
                .flex_shrink()
        } else {
            div()
                .id(("win-item", hwnd_raw as usize))
                .min_w(px(104.0))
                .max_w(px(212.0))
                .flex_1()
        };

        let styled = if is_active {
            sized
                .bg(active_bg)
                .border_1()
                .border_color(rgba(palette::PILL_ACTIVE_BORDER))
        } else {
            match idle_style {
                InactiveCardStyle::SoftCharcoal => sized.bg(rgba(palette::PILL_IDLE_CHARCOAL_BG)),
                InactiveCardStyle::ClearMist => sized.bg(rgba(palette::PILL_IDLE_MIST_BG)),
            }
        };

        styled
            .relative()
            .h(px(self.card_height()))
            .px(px(12.0))
            .rounded(px(self.card_radius()))
            .hover(move |s| s.bg(hover_bg))
            .active(move |s| s.bg(pressed_bg))
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .overflow_hidden()
            .child(icon_el)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(self.crisp_label(
                        SharedString::from(item.title.clone()),
                        text_color,
                        font_weight,
                    )),
            )
            .child(self.render_window_indicator(is_active, false))
            .on_click(cx.listener(move |view, _, _, cx| {
                activate_or_toggle_minimize(hwnd_raw);
                if view.refresh_windows() {
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(move |view, _, _, cx| {
                    cx.stop_propagation();
                    request_window_context_menu(view.ui_hwnd_raw, hwnd_raw);
                }),
            )
    }

    fn render_group_button(
        &self,
        group: &TaskAppGroup,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let hover_bg: Hsla = rgba(palette::ICON_HOVER_BG).into();
        let pressed_bg: Hsla = rgba(palette::ICON_PRESSED_BG).into();
        let active_bg: Hsla = rgba(palette::ICON_ACTIVE_BG).into();

        let primary_hwnd = group.windows[0].hwnd_raw;
        let is_multi = group.windows.len() > 1;
        let win_count = group.windows.len();
        let is_active = group.is_active;
        let entries_left: Vec<(isize, String, bool)> = group
            .windows
            .iter()
            .map(|w| (w.hwnd_raw, w.title.clone(), w.is_active))
            .collect();
        let entries_right = entries_left.clone();

        let icon_el = self.render_app_icon(&group.icon, &group.label, 22.0);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        group.app_key.hash(&mut hasher);
        let group_elem_id = hasher.finish() as usize;

        let base = div().id(("app-group", group_elem_id));
        let mut btn = if is_active {
            base.bg(active_bg)
                .border_1()
                .border_color(rgba(palette::PILL_ACTIVE_BORDER))
        } else {
            base.bg(gpui::transparent_black())
        }
        .relative()
        .w(px(46.0))
        .h(px(self.card_height()))
        .rounded(px(self.card_radius()))
        .hover(move |s| s.bg(hover_bg))
        .active(move |s| s.bg(pressed_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .child(icon_el)
        .child(self.render_window_indicator(is_active, true))
        .on_click(cx.listener(move |view, _, _, cx| {
            if entries_left.len() <= 1 {
                activate_or_toggle_minimize(primary_hwnd);
                if view.refresh_windows() {
                    cx.notify();
                }
            } else {
                request_group_window_picker(entries_left.clone());
            }
        }))
        .on_mouse_up(
            MouseButton::Right,
            cx.listener(move |view, _, _, cx| {
                cx.stop_propagation();
                if entries_right.len() <= 1 {
                    request_window_context_menu(view.ui_hwnd_raw, primary_hwnd);
                } else {
                    request_group_window_picker(entries_right.clone());
                }
            }),
        );

        if is_multi {
            btn = btn.child(
                div()
                    .absolute()
                    .top(px(2.0))
                    .right(px(2.0))
                    .px(px(3.5))
                    .rounded(px(5.0))
                    .bg(rgba(palette::BADGE_BG))
                    .border_1()
                    .border_color(rgba(palette::PILL_ACTIVE_BORDER))
                    .text_color(rgba(palette::TEXT_PRIMARY))
                    .text_size(px(9.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!("{win_count}")),
            );
        }

        btn
    }

    fn render_utility_button(
        &self,
        id: &'static str,
        label: impl Into<SharedString>,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let hover_bg: Hsla = rgba(palette::RIGHT_ITEM_HOVER).into();
        let active_bg: Hsla = rgba(palette::RIGHT_ITEM_PRESSED).into();
        div()
            .id(id)
            .px(px(9.0))
            .h(px(self.inner_item_height()))
            .rounded(px(self.inner_item_radius()))
            .hover(move |s| s.bg(hover_bg))
            .active(move |s| s.bg(active_bg))
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(self.crisp_label(label.into(), palette::TEXT_PRIMARY, FontWeight::MEDIUM))
            .on_click(cx.listener(move |this, _, window, cx| {
                on_click(this, window, cx);
            }))
    }

    fn render_quick_settings_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let hover_bg: Hsla = rgba(palette::RIGHT_ITEM_HOVER).into();
        let active_bg: Hsla = rgba(palette::RIGHT_ITEM_PRESSED).into();
        let net_part = match self.sys_status.network {
            NetworkState::Wifi => "📶",
            NetworkState::Ethernet => "🌐",
            NetworkState::Limited => "⚠",
            NetworkState::Offline => "离线",
        };
        let vol_part = if self.sys_status.muted || self.sys_status.volume_pct == 0 {
            "🔇".to_string()
        } else {
            format!("🔊 {}%", self.sys_status.volume_pct)
        };
        let label = match self.sys_status.battery_pct {
            Some(pct) => {
                let icon = if self.sys_status.charging { "⚡" } else { "🔋" };
                format!("{net_part}  {vol_part}  {icon}{pct}%")
            }
            None => format!("{net_part}  {vol_part}"),
        };

        div()
            .id("btn-quick-settings")
            .px(px(9.0))
            .h(px(self.inner_item_height()))
            .rounded(px(self.inner_item_radius()))
            .hover(move |s| s.bg(hover_bg))
            .active(move |s| s.bg(active_bg))
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(self.crisp_label(label.into(), palette::TEXT_PRIMARY, FontWeight::MEDIUM))
            .on_click(cx.listener(|_, _, _, _| {
                toggle_quick_settings();
            }))
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|view, _, _, cx| {
                    cx.stop_propagation();
                    toggle_mute();
                    if view.refresh_system_status() {
                        cx.notify();
                    }
                }),
            )
            .on_scroll_wheel(cx.listener(|view, event: &ScrollWheelEvent, _, cx| {
                let dy = match event.delta {
                    ScrollDelta::Lines(p) => p.y,
                    ScrollDelta::Pixels(p) => f32::from(p.y),
                };
                let steps = if dy > 0.0 {
                    1
                } else if dy < 0.0 {
                    -1
                } else {
                    0
                };
                if steps != 0 {
                    adjust_volume_steps(steps);
                    if view.refresh_system_status() {
                        cx.notify();
                    }
                }
            }))
    }

    fn render_clock_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let hover_bg: Hsla = rgba(palette::RIGHT_ITEM_HOVER).into();
        let active_bg: Hsla = rgba(palette::RIGHT_ITEM_PRESSED).into();
        let time_text = SharedString::from(self.sys_status.time_text.clone());
        let date_text = SharedString::from(self.sys_status.date_text.clone());

        div()
            .id("btn-clock")
            .px(px(9.0))
            .h(px(self.inner_item_height()))
            .rounded(px(self.inner_item_radius()))
            .hover(move |s| s.bg(hover_bg))
            .active(move |s| s.bg(active_bg))
            .cursor_pointer()
            .flex()
            .flex_col()
            .items_end()
            .justify_center()
            .flex_shrink_0()
            .child(
                div()
                    .text_size(px(13.0))
                    .line_height(px(15.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgba(palette::TEXT_PRIMARY))
                    .child(time_text),
            )
            .child(
                div()
                    .text_size(px(10.5))
                    .line_height(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgba(palette::TEXT_SECONDARY))
                    .child(date_text),
            )
            .on_click(cx.listener(|_, _, _, _| {
                toggle_notification_center();
            }))
    }
}

impl Render for IslandUiView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cfg = self.config_watcher.config().clone();
        let alignment = cfg.resolve_alignment(self.config_watcher.sys_settings());
        let compact_icons = self.effective_compact_icons();
        let centered = alignment == ResolvedAlignment::Center;
        let idle_style = cfg.inactive_card_style;

        let right_plugins = self.plugins.render_slot(PluginSlot::Right, window, cx);
        let mut pinned_els = Vec::with_capacity(self.pinned.len());
        for item in &self.pinned {
            pinned_els.push(self.render_pinned_button(item, compact_icons, cx));
        }

        let task_els: Vec<AnyElement> = if compact_icons {
            let groups = group_windows_by_app(&self.windows);
            groups
                .iter()
                .map(|g| self.render_group_button(g, cx).into_any_element())
                .collect()
        } else {
            self.windows
                .iter()
                .map(|w| {
                    self.render_window_button(w, centered, idle_style, cx)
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
                "⌃",
                |view, _, _| {
                    crate::taskbar::tray_probe::invoke_tray_overflow(
                        view.target_workarea.map(|w| w.bottom),
                    );
                },
                cx,
            ))
            .child(self.render_utility_button(
                "btn-ime",
                self.sys_status.ime_label,
                |_, _, _| {
                    toggle_ime();
                },
                cx,
            ))
            .child(capsule_divider())
            .child(self.render_quick_settings_button(cx))
            .child(capsule_divider())
            .child(self.render_clock_button(cx));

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
            .font_family("Segoe UI")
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

use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, Context, Font, FontFallbacks, FontWeight, Hsla, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Render, RenderImage, ScrollDelta, ScrollWheelEvent, SharedString,
    StatefulInteractiveElement, Styled, StyledText, TextRun, Timer, Window, div, font, img, px,
    rgba,
};

use crate::{
    config::{
        BarConfigWatcher, InactiveCardStyle, ResolvedAlignment, ResolvedCombineMode, UiFontPreset,
    },
    layout::{BarLayout, PhysRect, ResolvedGeometry},
    taskbar::{
        fullscreen::FullscreenDetector,
        hover_tip,
        pinned::{PinnedAction, PinnedItem, default_pinned_items, execute_pinned_action},
        plugin::{PluginRegistry, PluginSlot},
        sys_controls::{
            NetworkState, SystemStatus, adjust_volume_steps, current_system_status,
            start_status_sampler, toggle_ime, toggle_mute, toggle_notification_center,
            toggle_quick_settings,
        },
        win_list::{
            ClickOutcome, IconCache, TaskAppGroup, TaskWindowItem, activate_or_toggle_minimize,
            enumerate_taskbar_windows, group_windows_by_app_ordered, request_bar_settings_menu,
            request_group_window_picker, request_window_context_menu, stabilize_window_order,
            take_bar_config_dirty, take_bar_menu_actions,
        },
    },
};

mod palette {
    pub const TEXT_PRIMARY: u32 = 0xf8fafcff;
    pub const TEXT_SECONDARY: u32 = 0xffffffc8;

    pub const ICON_HOVER_BG: u32 = 0x0f172a19;
    pub const ICON_ACTIVE_HOVER_BG: u32 = 0x0f172a2f;
    pub const ICON_PRESSED_BG: u32 = 0x0f172a30;
    pub const ICON_ACTIVE_BG: u32 = 0x0f172a29;

    pub const PILL_ACTIVE_BG: u32 = 0x0f172a2e;
    pub const PILL_ACTIVE_HOVER_BG: u32 = 0x0f172a34;
    pub const PILL_ACTIVE_BORDER: u32 = 0xffffff18;
    pub const PILL_HOVER_BG: u32 = 0x0f172a21;
    pub const PILL_PRESSED_BG: u32 = 0x0f172a38;
    pub const PILL_IDLE_CHARCOAL_BG: u32 = 0x0f172a18;
    pub const PILL_IDLE_MIST_BG: u32 = 0x0f172a0b;

    pub const RIGHT_CAPSULE_BG: u32 = 0x0f172a24;
    pub const RIGHT_CAPSULE_BORDER: u32 = 0xffffff14;
    pub const RIGHT_ITEM_HOVER: u32 = 0xffffff14;
    pub const RIGHT_ITEM_PRESSED: u32 = 0xffffff22;

    pub const INDICATOR_ACTIVE: u32 = 0x60a5faff;
    pub const INDICATOR_OPEN: u32 = 0xffffffbd;
    pub const BADGE_BG: u32 = 0x0f172a7a;

    pub const UAC_URGENT_BG: u32 = 0xf59e0b30;
    pub const UAC_URGENT_BORDER: u32 = 0xf59e0b70;
    pub const INDICATOR_UAC: u32 = 0xf59e0bff;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingFocus {
    hwnd_raw: isize,
    expect_active: bool,
    deadline: Instant,
}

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
            bar_top_phys: geom.bar_phys.top,
            bar_height: layout.height,
            bar_corner_radius: layout.corner_radius,
            config_watcher: BarConfigWatcher::new("bar_config.toml"),
            pinned: default_pinned_items(),
            windows: Vec::new(),
            window_order: Vec::new(),
            app_order: Vec::new(),
            pending_focus: None,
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

    fn crisp_label(&self, text: SharedString, color: u32, typo: &Typography) -> AnyElement {
        if text.is_ascii()
            || (typo.primary.family == typo.cjk.family && typo.primary.weight == typo.cjk.weight)
        {
            div()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_xs()
                .font_weight(typo.primary.weight)
                .text_color(rgba(color))
                .child(text)
                .into_any_element()
        } else {
            let hsla: Hsla = rgba(color).into();
            let runs = build_script_runs(text.as_ref(), hsla, typo);
            div()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_xs()
                .text_color(rgba(color))
                .child(StyledText::new(text).with_runs(runs))
                .into_any_element()
        }
    }

    fn start_logo(&self) -> impl IntoElement {
        let pane = |color: u32| div().w(px(11.0)).h(px(11.0)).rounded(px(2.0)).bg(rgba(color));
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

    fn render_pinned_button(&self, item: &PinnedItem, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let hover_bg: Hsla = rgba(palette::ICON_HOVER_BG).into();
        let active_bg: Hsla = rgba(palette::ICON_PRESSED_BG).into();
        let action = item.action.clone();
        let tip_label = item.label;

        let icon_el: AnyElement = match (&item.action, &item.icon) {
            (PinnedAction::StartMenu, _) => self.start_logo().into_any_element(),
            (_, Some(render_img)) => img(render_img.clone())
                .w(px(24.0))
                .h(px(24.0))
                .into_any_element(),
            (PinnedAction::Search, None) => div()
                .text_size(px(20.0))
                .text_color(rgba(palette::TEXT_PRIMARY))
                .child("🔍")
                .into_any_element(),
            _ => div()
                .text_size(px(20.0))
                .text_color(rgba(palette::TEXT_PRIMARY))
                .child("📁")
                .into_any_element(),
        };

        let side = self.card_height();
        div()
            .id(item.id)
            .w(px(side))
            .h(px(side))
            .rounded(px(self.card_radius()))
            .hover(move |s| s.bg(hover_bg))
            .active(move |s| s.bg(active_bg))
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(icon_el)
            .on_hover(cx.listener(move |view, hovered, _, _| {
                hover_tip::set_hovered(*hovered, tip_label, view.bar_top_phys);
            }))
            .on_click(cx.listener(move |_, _, _, _| {
                hover_tip::hide_now();
                execute_pinned_action(&action);
            }))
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

    fn render_window_indicator(&self, is_active: bool, is_uac: bool, compact_dot: bool) -> AnyElement {
        let (w, h, color) = if is_uac {
            (px(14.0), px(2.5), palette::INDICATOR_UAC)
        } else if is_active {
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
        typo: &Typography,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let hwnd_raw = item.hwnd_raw;
        let is_active = item.is_active;

        let hover_bg: Hsla = rgba(if is_active {
            palette::PILL_ACTIVE_HOVER_BG
        } else {
            palette::PILL_HOVER_BG
        })
        .into();
        let pressed_bg: Hsla = rgba(palette::PILL_PRESSED_BG).into();
        let active_bg: Hsla = rgba(palette::PILL_ACTIVE_BG).into();

        let icon_el = self.render_app_icon(&item.icon, &item.title, 24.0);
        let sized = if centered {
            div()
                .id(("win-item", hwnd_raw as usize))
                .w(px(164.0))
                .min_w(px(88.0))
                .flex_shrink()
        } else {
            div()
                .id(("win-item", hwnd_raw as usize))
                .min_w(px(96.0))
                .max_w(px(200.0))
                .flex_1()
        };

        let styled = if item.is_uac {
            sized
                .bg(rgba(palette::UAC_URGENT_BG))
                .border_1()
                .border_color(rgba(palette::UAC_URGENT_BORDER))
        } else if is_active {
            sized
                .bg(active_bg)
                .border_1()
                .border_color(rgba(palette::PILL_ACTIVE_BORDER))
        } else {
            let idle_base = sized.border_1().border_color(gpui::transparent_black());
            match idle_style {
                InactiveCardStyle::SoftCharcoal => {
                    idle_base.bg(rgba(palette::PILL_IDLE_CHARCOAL_BG))
                }
                InactiveCardStyle::ClearMist => idle_base.bg(rgba(palette::PILL_IDLE_MIST_BG)),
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
            .gap(px(9.0))
            .overflow_hidden()
            .child(icon_el)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(self.crisp_label(
                        SharedString::from(item.title.clone()),
                        palette::TEXT_PRIMARY,
                        typo,
                    )),
            )
            .child(self.render_window_indicator(is_active, item.is_uac, false))
            .on_click(cx.listener(move |view, _, _, cx| {
                let outcome = activate_or_toggle_minimize(hwnd_raw);
                if view.apply_click_optimistic(hwnd_raw, outcome) {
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
        let primary_hwnd = group.windows[0].hwnd_raw;
        let is_multi = group.windows.len() > 1;
        let win_count = group.windows.len();
        let is_active = group.is_active;

        let hover_bg: Hsla = rgba(if is_active {
            palette::ICON_ACTIVE_HOVER_BG
        } else {
            palette::ICON_HOVER_BG
        })
        .into();
        let pressed_bg: Hsla = rgba(palette::ICON_PRESSED_BG).into();
        let active_bg: Hsla = rgba(palette::ICON_ACTIVE_BG).into();
        let entries_left: Vec<(isize, String, bool)> = group
            .windows
            .iter()
            .map(|w| (w.hwnd_raw, w.title.clone(), w.is_active))
            .collect();
        let entries_right = entries_left.clone();

        let icon_el = self.render_app_icon(&group.icon, &group.label, 24.0);
        let group_tip = group.label.clone();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        group.app_key.hash(&mut hasher);
        let group_elem_id = hasher.finish() as usize;

        let side = self.card_height();
        let base = div().id(("app-group", group_elem_id));
        let mut btn = if group.has_uac {
            base.bg(rgba(palette::UAC_URGENT_BG))
                .border_1()
                .border_color(rgba(palette::UAC_URGENT_BORDER))
        } else if is_active {
            base.bg(active_bg)
                .border_1()
                .border_color(rgba(palette::PILL_ACTIVE_BORDER))
        } else {
            base.bg(gpui::transparent_black())
                .border_1()
                .border_color(gpui::transparent_black())
        }
        .relative()
        .w(px(side))
        .h(px(side))
        .rounded(px(self.card_radius()))
        .hover(move |s| s.bg(hover_bg))
        .active(move |s| s.bg(pressed_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .child(icon_el)
        .child(self.render_window_indicator(is_active, group.has_uac, true))
        .on_hover(cx.listener(move |view, hovered, _, _| {
            hover_tip::set_hovered(*hovered, &group_tip, view.bar_top_phys);
        }))
        .on_click(cx.listener(move |view, _, _, cx| {
            hover_tip::hide_now();
            if entries_left.len() <= 1 {
                let outcome = activate_or_toggle_minimize(primary_hwnd);
                if view.apply_click_optimistic(primary_hwnd, outcome) {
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
                hover_tip::hide_now();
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
        typo: &Typography,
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
            .child(self.crisp_label(label.into(), palette::TEXT_PRIMARY, typo))
            .on_click(cx.listener(move |this, _, window, cx| {
                on_click(this, window, cx);
            }))
    }

    fn render_quick_settings_button(
        &self,
        typo: &Typography,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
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
            .child(self.crisp_label(label.into(), palette::TEXT_PRIMARY, typo))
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

    fn render_clock_button(
        &self,
        font_weight: FontWeight,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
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
                    .text_xs()
                    .line_height(px(14.0))
                    .font_weight(font_weight)
                    .text_color(rgba(palette::TEXT_PRIMARY))
                    .child(time_text),
            )
            .child(
                div()
                    .text_xs()
                    .line_height(px(14.0))
                    .font_weight(font_weight)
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
                "⌃",
                &typo,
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
                &typo,
                |_, _, _| {
                    toggle_ime();
                },
                cx,
            ))
            .child(capsule_divider())
            .child(self.render_quick_settings_button(&typo, cx))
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

#[cfg(target_os = "windows")]
fn is_font_installed(family: &str) -> bool {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::LPARAM;
    use windows::Win32::Graphics::Gdi::{
        DEFAULT_CHARSET, EnumFontFamiliesExW, GetDC, LOGFONTW, ReleaseDC, TEXTMETRICW,
    };

    unsafe extern "system" fn enum_proc(
        _lpelfe: *const LOGFONTW,
        _lpntme: *const TEXTMETRICW,
        _font_type: u32,
        lparam: LPARAM,
    ) -> i32 {
        unsafe {
            *(lparam.0 as *mut bool) = true;
        }
        0
    }

    let mut lf = LOGFONTW {
        lfCharSet: DEFAULT_CHARSET,
        ..Default::default()
    };
    let wide: Vec<u16> = OsStr::new(family).encode_wide().chain(Some(0)).collect();
    let copy_len = wide.len().min(lf.lfFaceName.len());
    lf.lfFaceName[..copy_len].copy_from_slice(&wide[..copy_len]);

    let mut found = false;
    unsafe {
        let hdc = GetDC(None);
        let _ = EnumFontFamiliesExW(
            hdc,
            &lf,
            Some(enum_proc),
            LPARAM(&mut found as *mut bool as isize),
            0,
        );
        let _ = ReleaseDC(None, hdc);
    }
    found
}

#[cfg(not(target_os = "windows"))]
fn is_font_installed(_family: &str) -> bool {
    false
}

#[derive(Clone)]
struct FontProbeCache {
    has_google_sans: bool,
    has_inter: bool,
    has_misans: bool,
    has_noto_sc: bool,
    auto_family: &'static str,
    auto_weight: FontWeight,
    cjk_fallbacks: Option<FontFallbacks>,
}

fn font_probe() -> &'static FontProbeCache {
    static CACHE: OnceLock<FontProbeCache> = OnceLock::new();
    CACHE.get_or_init(|| {
        let has_google_sans = is_font_installed("Google Sans Flex");
        let has_inter = is_font_installed("Inter");
        let has_misans = is_font_installed("MiSans");
        let has_noto_sc = is_font_installed("Noto Sans SC");

        let mut cjk_list = Vec::new();
        if has_misans {
            cjk_list.push("MiSans".to_string());
        }
        if has_noto_sc {
            cjk_list.push("Noto Sans SC".to_string());
        }
        let cjk_fallbacks = if cjk_list.is_empty() {
            None
        } else {
            Some(FontFallbacks::from_fonts(cjk_list))
        };

        let (auto_family, auto_weight) = if has_misans {
            ("MiSans", FontWeight::MEDIUM)
        } else if is_font_installed("PingFang SC") {
            ("PingFang SC", FontWeight::MEDIUM)
        } else if is_font_installed("HarmonyOS Sans SC") {
            ("HarmonyOS Sans SC", FontWeight::MEDIUM)
        } else if has_noto_sc {
            ("Noto Sans SC", FontWeight::MEDIUM)
        } else {
            ("Segoe UI Variable Text", FontWeight::SEMIBOLD)
        };
        FontProbeCache {
            has_google_sans,
            has_inter,
            has_misans,
            has_noto_sc,
            auto_family,
            auto_weight,
            cjk_fallbacks,
        }
    })
}

/// Resolve UI font family, weight, and installed CJK fallbacks for a preset.
fn resolve_ui_font(preset: UiFontPreset) -> Font {
    let probe = font_probe();
    let mut selected = match preset {
        UiFontPreset::Auto => {
            let mut f = font(probe.auto_family);
            f.weight = probe.auto_weight;
            f
        }
        UiFontPreset::GoogleSans => {
            if probe.has_google_sans {
                let mut f = font("Google Sans Flex");
                f.weight = FontWeight::MEDIUM;
                f.fallbacks = probe.cjk_fallbacks.clone();
                f
            } else {
                let mut f = font("Segoe UI Variable Text");
                f.weight = FontWeight::SEMIBOLD;
                f
            }
        }
        UiFontPreset::Inter => {
            if probe.has_inter {
                let mut f = font("Inter");
                f.weight = FontWeight::MEDIUM;
                f.fallbacks = probe.cjk_fallbacks.clone();
                f
            } else {
                let mut f = font("Segoe UI Variable Text");
                f.weight = FontWeight::SEMIBOLD;
                f
            }
        }
        UiFontPreset::MiSans => {
            if probe.has_misans {
                let mut f = font("MiSans");
                f.weight = FontWeight::MEDIUM;
                f
            } else {
                let mut f = font("Segoe UI Variable Text");
                f.weight = FontWeight::SEMIBOLD;
                f
            }
        }
        UiFontPreset::NotoSansSC => {
            if probe.has_noto_sc {
                let mut f = font("Noto Sans SC");
                f.weight = FontWeight::MEDIUM;
                f
            } else {
                let mut f = font("Segoe UI Variable Text");
                f.weight = FontWeight::SEMIBOLD;
                f
            }
        }
        UiFontPreset::System => {
            let mut f = font("Segoe UI Variable Text");
            f.weight = FontWeight::SEMIBOLD;
            f
        }
    };
    if selected.fallbacks.is_none() && selected.family.as_ref() == "Segoe UI Variable Text" {
        selected.fallbacks = probe.cjk_fallbacks.clone();
    }
    selected
}

#[derive(Clone)]
struct Typography {
    primary: Font,
    cjk: Font,
}

/// Resolve primary Latin font and paired CJK font with independent weights.
fn resolve_typography(preset: UiFontPreset, cjk_weight_val: u16) -> Typography {
    let probe = font_probe();
    let primary = resolve_ui_font(preset);
    let cjk_family = match preset {
        UiFontPreset::NotoSansSC if probe.has_noto_sc => "Noto Sans SC",
        UiFontPreset::System => {
            if probe.has_misans {
                "MiSans"
            } else {
                "Microsoft YaHei UI"
            }
        }
        _ => {
            if probe.has_misans {
                "MiSans"
            } else if probe.has_noto_sc {
                "Noto Sans SC"
            } else {
                "Microsoft YaHei UI"
            }
        }
    };
    let mut cjk = font(cjk_family);
    cjk.weight = FontWeight((cjk_weight_val as f32).clamp(300.0, 700.0));
    Typography { primary, cjk }
}

fn build_script_runs(text: &str, color: Hsla, typo: &Typography) -> Vec<TextRun> {
    let mut runs = Vec::new();
    let mut start = 0usize;
    let mut cur_ascii: Option<bool> = None;

    for (idx, ch) in text.char_indices() {
        let is_ascii = ch.is_ascii();
        match cur_ascii {
            Some(prev) if prev != is_ascii => {
                runs.push(TextRun {
                    len: idx - start,
                    font: if prev {
                        typo.primary.clone()
                    } else {
                        typo.cjk.clone()
                    },
                    color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                });
                start = idx;
                cur_ascii = Some(is_ascii);
            }
            None => cur_ascii = Some(is_ascii),
            _ => {}
        }
    }

    if start < text.len() {
        let is_ascii = cur_ascii.unwrap_or(true);
        runs.push(TextRun {
            len: text.len() - start,
            font: if is_ascii {
                typo.primary.clone()
            } else {
                typo.cjk.clone()
            },
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        });
    }

    runs
}

type WindowSnapshot = Vec<(isize, String, String, bool, bool, bool, bool)>;

fn snapshot_windows(items: &[TaskWindowItem]) -> WindowSnapshot {
    items
        .iter()
        .map(|w| {
            (
                w.hwnd_raw,
                w.app_key.clone(),
                w.title.clone(),
                w.is_active,
                w.is_minimized,
                w.is_uac,
                w.icon.is_some(),
            )
        })
        .collect()
}

fn apply_focus_override(items: &mut [TaskWindowItem], hwnd_raw: isize, expect_active: bool) {
    for w in items.iter_mut() {
        if expect_active {
            w.is_active = w.hwnd_raw == hwnd_raw;
            if w.is_active {
                w.is_minimized = false;
            }
        } else if w.hwnd_raw == hwnd_raw {
            w.is_active = false;
            w.is_minimized = true;
        }
    }
}

/// Suppress stale foreground/iconic snapshots briefly after async click activation/minimize.
fn reconcile_pending_focus(
    pending: &mut Option<PendingFocus>,
    items: &mut [TaskWindowItem],
    now: Instant,
) {
    let Some(p) = *pending else {
        return;
    };
    let settled = items
        .iter()
        .find(|w| w.hwnd_raw == p.hwnd_raw)
        .map(|w| w.is_active == p.expect_active)
        .unwrap_or(true);
    if settled || now >= p.deadline {
        *pending = None;
        return;
    }
    apply_focus_override(items, p.hwnd_raw, p.expect_active);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_item(hwnd_raw: isize, is_active: bool, is_minimized: bool) -> TaskWindowItem {
        TaskWindowItem {
            hwnd_raw,
            app_key: format!("app-{hwnd_raw}"),
            title: format!("win-{hwnd_raw}"),
            is_active,
            is_minimized,
            is_uac: false,
            icon: None,
        }
    }

    #[test]
    fn pending_focus_suppresses_stale_poll_until_settled_or_expired() {
        let now = Instant::now();
        let deadline = now + Duration::from_millis(260);
        let mut pending = Some(PendingFocus {
            hwnd_raw: 2,
            expect_active: true,
            deadline,
        });

        // Stale poll still shows window 1 active and window 2 minimized: hold optimistic state.
        let mut stale = vec![fake_item(1, true, false), fake_item(2, false, true)];
        reconcile_pending_focus(&mut pending, &mut stale, now + Duration::from_millis(50));
        assert!(pending.is_some());
        assert!(!stale[0].is_active);
        assert!(stale[1].is_active && !stale[1].is_minimized);

        // Once OS poll reflects window 2 active, pending focus clears cleanly.
        let mut settled = vec![fake_item(1, false, false), fake_item(2, true, false)];
        reconcile_pending_focus(&mut pending, &mut settled, now + Duration::from_millis(120));
        assert!(pending.is_none());

        // Expired pending focus also clears cleanly without forcing stale state.
        let mut expired_pending = Some(PendingFocus {
            hwnd_raw: 2,
            expect_active: true,
            deadline,
        });
        let mut still_old = vec![fake_item(1, true, false), fake_item(2, false, true)];
        reconcile_pending_focus(&mut expired_pending, &mut still_old, deadline);
        assert!(expired_pending.is_none());
        assert!(still_old[0].is_active);
    }

    #[test]
    fn font_presets_resolve_uniform_family_and_valid_weight() {
        let sys_font = resolve_ui_font(UiFontPreset::System);
        assert_eq!(sys_font.family.as_ref(), "Segoe UI Variable Text");
        assert_eq!(sys_font.weight, FontWeight::SEMIBOLD);

        let auto_font = resolve_ui_font(UiFontPreset::Auto);
        assert!(!auto_font.family.is_empty());
        assert!(auto_weight_ok(auto_font.weight));

        let gs_typo = resolve_typography(UiFontPreset::GoogleSans, 400);
        assert_eq!(gs_typo.cjk.weight, FontWeight(400.0));

        let color: Hsla = rgba(palette::TEXT_PRIMARY).into();
        let sample = "设置 - Google Chrome";
        let runs = build_script_runs(sample, color, &gs_typo);
        assert_eq!(runs.iter().map(|r| r.len).sum::<usize>(), sample.len());
    }

    fn auto_weight_ok(w: FontWeight) -> bool {
        w.0 >= 400.0 && w.0 <= 700.0
    }
}

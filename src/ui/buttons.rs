//! System buttons and the unified pinned/running app track.

use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

use gpui::{
    AnyElement, Context, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    ParentElement, RenderImage, SharedString, StatefulInteractiveElement, Styled, div, img, px,
    rgba,
};

use super::{IslandUiView, palette, typography::Typography};
use crate::{
    config::{InactiveCardStyle, PinnedAppConfig},
    taskbar::{
        hover_tip,
        menu::{AppContextMenu, request_app_context_menu, request_group_window_picker},
        pinned::{PinnedAction, PinnedItem, execute_pinned_action},
        pins::{
            TrackEntry, can_launch, launch_config_from_windows, merge_pinned_and_running,
            track_summary,
        },
        tasks::{
            TaskAppGroup, TaskWindowItem, activate_or_toggle_minimize, bundled_icon,
            group_windows_by_app, group_windows_by_app_ordered, load_picture, search_icon_png,
        },
    },
};

impl IslandUiView {
    pub(super) fn start_logo(&self) -> impl IntoElement {
        let ink = rgba(palette::TEXT_PRIMARY);
        let pane = || div().w(px(6.6)).h(px(6.6)).rounded(px(0.8)).bg(ink);
        div()
            .flex()
            .flex_col()
            .gap(px(0.8))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(0.8))
                    .child(pane())
                    .child(pane()),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(0.8))
                    .child(pane())
                    .child(pane()),
            )
    }

    fn file_icon(&self, path: &Path, size: f32) -> AnyElement {
        match load_picture(path) {
            Some(image) => img(image).w(px(size)).h(px(size)).into_any_element(),
            None => div().w(px(size)).h(px(size)).into_any_element(),
        }
    }

    pub(super) fn render_pinned_button(
        &self,
        item: &PinnedItem,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let hover_bg: Hsla = rgba(palette::ICON_HOVER_BG).into();
        let active_bg: Hsla = rgba(palette::ICON_PRESSED_BG).into();
        let action = item.action.clone();
        let menu_action = action.clone();
        let tip_label = item.label.clone();
        let elem_id = SharedString::new(item.id.clone());

        let icon_el: AnyElement = if let Some(render_img) = &item.icon {
            img(render_img.clone())
                .w(px(24.0))
                .h(px(24.0))
                .into_any_element()
        } else {
            match &item.action {
                PinnedAction::StartMenu => {
                    let path = bundled_icon("Windows_11_start_button_icon.svg");
                    if path.is_file() {
                        self.file_icon(&path, 24.0)
                    } else {
                        self.start_logo().into_any_element()
                    }
                }
                PinnedAction::Search => {
                    if let Some(path) = search_icon_png(self.search_open, self.light_theme) {
                        self.file_icon(&path, 20.0)
                    } else {
                        self.fluent_glyph('\u{E721}', 16.0)
                    }
                }
                PinnedAction::TaskView => {
                    let path = bundled_icon("icons8-task-view-96.png");
                    if path.is_file() {
                        self.file_icon(&path, 24.0)
                    } else {
                        self.fluent_glyph('\u{E7C4}', 16.0)
                    }
                }
                PinnedAction::LaunchPin(_) => div()
                    .text_size(px(20.0))
                    .text_color(rgba(palette::TEXT_PRIMARY))
                    .child("📁")
                    .into_any_element(),
            }
        };

        let side = self.card_height();
        let button = div()
            .id(elem_id)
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
                hover_tip::set_hovered(*hovered, &tip_label, view.bar_top_phys);
            }))
            .on_click(cx.listener(move |_, _, _, _| {
                hover_tip::hide_now();
                execute_pinned_action(&action);
            }));

        // System buttons keep bubbling right-click to the bar menu. App pins do not.
        if let PinnedAction::LaunchPin(app) = menu_action {
            button
                .on_mouse_up(
                    MouseButton::Right,
                    cx.listener(move |view, _, _, cx| {
                        cx.stop_propagation();
                        hover_tip::hide_now();
                        view.open_track_menu(Some(app.clone()), &[]);
                    }),
                )
                .into_any_element()
        } else {
            button.into_any_element()
        }
    }

    pub(super) fn render_app_track(
        &mut self,
        compact_icons: bool,
        centered: bool,
        idle_style: InactiveCardStyle,
        typo: &Typography,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let pin_configs = self.pin_configs();
        let groups = group_windows_by_app_ordered(&self.windows, &mut self.app_order);
        let track: Vec<TrackEntry> = merge_pinned_and_running(&pin_configs, &groups);
        let summary = track_summary(&track);
        if summary != self.last_track_summary {
            log::info!("[pins] track {summary}");
            self.last_track_summary = summary;
        }

        let mut els = Vec::with_capacity(track.len());
        for entry in &track {
            let pinned = entry.pinned.clone();
            if entry.windows.is_empty() {
                let Some(app) = pinned else {
                    continue;
                };
                let item = self.pin_item(&app.id).unwrap_or_else(|| PinnedItem {
                    id: format!("pin-{}", app.id),
                    label: app.name.clone(),
                    action: PinnedAction::LaunchPin(app.clone()),
                    icon: None,
                });
                els.push(self.render_pinned_button(&item, cx).into_any_element());
                continue;
            }

            if compact_icons {
                let Some(mut group) = group_for_windows(&entry.windows) else {
                    continue;
                };
                if group.icon.is_none() {
                    if let Some(app) = &entry.pinned {
                        group.icon = self.pin_item(&app.id).and_then(|item| item.icon);
                    }
                }
                els.push(
                    self.render_group_button(&group, pinned, cx)
                        .into_any_element(),
                );
            } else {
                for window in &entry.windows {
                    let mut window = window.clone();
                    if window.icon.is_none() {
                        if let Some(app) = &pinned {
                            window.icon = self.pin_item(&app.id).and_then(|item| item.icon);
                        }
                    }
                    els.push(
                        self.render_window_button(
                            &window,
                            pinned.clone(),
                            centered,
                            idle_style,
                            typo,
                            cx,
                        )
                        .into_any_element(),
                    );
                }
            }
        }
        els
    }

    fn pin_configs(&self) -> Vec<PinnedAppConfig> {
        self.pinned
            .iter()
            .filter_map(|item| match &item.action {
                PinnedAction::LaunchPin(app) => Some(app.clone()),
                _ => None,
            })
            .collect()
    }

    fn pin_item(&self, id: &str) -> Option<PinnedItem> {
        self.pinned.iter().find_map(|item| match &item.action {
            PinnedAction::LaunchPin(app) if app.id == id => Some(item.clone()),
            _ => None,
        })
    }

    fn open_track_menu(&self, pinned: Option<PinnedAppConfig>, windows: &[TaskWindowItem]) {
        let launch = match &pinned {
            Some(app) if can_launch(app) => Some(app.clone()),
            Some(_) => None,
            None => launch_config_from_windows(windows),
        };
        request_app_context_menu(AppContextMenu {
            config_path: self.config_watcher.config_path(),
            config: self.config_watcher.config().clone(),
            pinned_id: pinned.map(|app| app.id),
            launch,
            windows: windows
                .iter()
                .map(|window| (window.hwnd_raw, window.title.clone(), window.is_active))
                .collect(),
        });
    }

    pub(super) fn render_app_icon(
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

    pub(super) fn render_window_indicator(
        &self,
        is_active: bool,
        is_uac: bool,
        compact_dot: bool,
    ) -> AnyElement {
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

    pub(super) fn render_window_button(
        &self,
        item: &TaskWindowItem,
        pinned: Option<PinnedAppConfig>,
        centered: bool,
        idle_style: InactiveCardStyle,
        typo: &Typography,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let hwnd_raw = item.hwnd_raw;
        let is_active = item.is_active;
        let menu_window = item.clone();
        let menu_pin = pinned;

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
                    view.open_track_menu(menu_pin.clone(), std::slice::from_ref(&menu_window));
                }),
            )
    }

    pub(super) fn render_group_button(
        &self,
        group: &TaskAppGroup,
        pinned: Option<PinnedAppConfig>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let primary_hwnd = group.windows[0].hwnd_raw;
        let is_multi = group.windows.len() > 1;
        let win_count = group.windows.len();
        let is_active = group.is_active;
        let menu_windows = group.windows.clone();
        let menu_pin = pinned;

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
                view.open_track_menu(menu_pin.clone(), &menu_windows);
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
}

fn group_for_windows(windows: &[TaskWindowItem]) -> Option<TaskAppGroup> {
    group_windows_by_app(windows).into_iter().next()
}

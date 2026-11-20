//! Pinned, per-window and grouped taskbar button rendering.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use gpui::{
    AnyElement, Context, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    ParentElement, RenderImage, SharedString, StatefulInteractiveElement, Styled, div, font, img,
    px, rgba,
};

use super::{IslandUiView, palette, typography::Typography};
use crate::{
    config::InactiveCardStyle,
    taskbar::{
        hover_tip,
        menu::{request_group_window_picker, request_window_context_menu},
        pinned::{PinnedAction, PinnedItem, execute_pinned_action},
        tasks::{TaskAppGroup, TaskWindowItem, activate_or_toggle_minimize, search_icon_png, windows_logo_svg},
    },
};

impl IslandUiView {
    pub(super) fn start_logo(&self) -> impl IntoElement {
        let pane = |color: u32| {
            div()
                .w(px(11.0))
                .h(px(11.0))
                .rounded(px(2.0))
                .bg(rgba(color))
        };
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

    pub(super) fn search_logo(&self) -> impl IntoElement {
        let ink = rgba(palette::TEXT_PRIMARY);
        let handle = |top: f32, left: f32| {
            div()
                .absolute()
                .top(px(top))
                .left(px(left))
                .w(px(2.5))
                .h(px(2.5))
                .rounded(px(1.0))
                .bg(ink)
        };
        div()
            .relative()
            .w(px(24.0))
            .h(px(24.0))
            .child(
                div()
                    .absolute()
                    .top(px(1.0))
                    .left(px(1.0))
                    .w(px(13.0))
                    .h(px(13.0))
                    .rounded(px(7.0))
                    .border(px(2.0))
                    .border_color(ink),
            )
            .child(handle(13.0, 13.0))
            .child(handle(16.0, 16.0))
            .child(handle(19.0, 19.0))
    }

    pub(super) fn render_pinned_button(
        &self,
        item: &PinnedItem,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let hover_bg: Hsla = rgba(palette::ICON_HOVER_BG).into();
        let active_bg: Hsla = rgba(palette::ICON_PRESSED_BG).into();
        let action = item.action.clone();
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
                    if let Some(path) = windows_logo_svg() {
                        img(path).w(px(20.0)).h(px(20.0)).into_any_element()
                    } else {
                        self.start_logo().into_any_element()
                    }
                }
                PinnedAction::Search => {
                    if let Some(path) = search_icon_png() {
                        img(path).w(px(20.0)).h(px(20.0)).into_any_element()
                    } else {
                        self.search_logo().into_any_element()
                    }
                }
                PinnedAction::TaskView => div()
                    .font(font("Segoe Fluent Icons"))
                    .text_size(px(18.0))
                    .text_color(rgba(palette::TEXT_PRIMARY))
                    .child("\u{E7C4}")
                    .into_any_element(),
                PinnedAction::LaunchPin(_) => div()
                    .text_size(px(20.0))
                    .text_color(rgba(palette::TEXT_PRIMARY))
                    .child("📁")
                    .into_any_element(),
            }
        };

        let side = self.card_height();
        div()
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
            }))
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

    pub(super) fn render_group_button(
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
}

//! Right-hand utility capsule: tray overflow, IME, quick settings and clock.

use gpui::{
    AnyElement, Context, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    ParentElement, ScrollDelta, ScrollWheelEvent, SharedString, StatefulInteractiveElement,
    Styled, Window, div, font, px, rgba,
};

use super::IslandUiView;
use super::text_shadow::{self, ShadowFontSpec, TextAlign};
use super::typography::Typography;
use crate::theme::GlassThemeKind;
use crate::taskbar::{
    status_glyphs::{battery_glyph, network_glyph, volume_glyph},
    sys_controls::{
        adjust_volume_steps, toggle_mute, toggle_notification_center, toggle_quick_settings,
    },
};

impl IslandUiView {
    pub(super) fn fluent_glyph(&self, glyph: char, size: f32) -> AnyElement {
        let pal = self.ui_palette();
        let text = SharedString::from(glyph.to_string());
        if self.resolved_glass_theme() == GlassThemeKind::Clear {
            let spec = ShadowFontSpec::with_size(
                "Segoe Fluent Icons".to_string(),
                400,
                "Segoe Fluent Icons".to_string(),
                400,
                size,
            );
            return text_shadow::shadowed_label_element(
                text,
                pal.text_primary,
                spec,
                size,
                TextAlign::Center,
                Some(size),
                (pal.right_capsule_bg & 0xff) as f32 / 255.0,
            );
        }
        div()
            .font(font("Segoe Fluent Icons"))
            .text_size(px(size))
            .line_height(px(size))
            .text_color(rgba(pal.text_primary))
            .flex_shrink_0()
            .child(text)
            .into_any_element()
    }

    pub(super) fn render_utility_button(
        &self,
        id: &'static str,
        child: impl IntoElement,
        tooltip: impl Fn(&Self) -> String + 'static,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = self.ui_palette();
        let hover_bg: Hsla = rgba(pal.right_item_hover).into();
        let active_bg: Hsla = rgba(pal.right_item_pressed).into();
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
            .child(child)
            .on_hover(cx.listener(move |view, hovered, _, _| {
                if *hovered {
                    let anchor = view.menu_anchor_for_chrome(id);
                    let text = tooltip(view);
                    view.show_hover_tip(id, text, anchor);
                } else {
                    crate::taskbar::hover_tip::hover_leave(id);
                }
            }))
            .on_click(cx.listener(move |this, _, window, cx| {
                crate::taskbar::hover_tip::hide_now();
                on_click(this, window, cx);
            }))
    }

    pub(super) fn render_quick_settings_button(
        &self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = self.ui_palette();
        let hover_bg: Hsla = rgba(pal.right_item_hover).into();
        let active_bg: Hsla = rgba(pal.right_item_pressed).into();
        let net = self.fluent_glyph(network_glyph(self.sys_status.network), 16.0);
        let vol = self.fluent_glyph(
            volume_glyph(self.sys_status.muted, self.sys_status.volume_pct),
            16.0,
        );
        let battery = self.sys_status.battery_pct.map(|pct| {
            self.fluent_glyph(battery_glyph(pct, self.sys_status.charging), 16.0)
        });

        div()
            .id("btn-quick-settings")
            .px(px(9.0))
            .h(px(self.inner_item_height()))
            .rounded(px(self.inner_item_radius()))
            .hover(move |s| s.bg(hover_bg))
            .active(move |s| s.bg(active_bg))
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(10.0))
            .flex_shrink_0()
            .child(net)
            .child(vol)
            .children(battery)
            .on_hover(cx.listener(|view, hovered, _, _| {
                if *hovered {
                    let anchor = view.menu_anchor_for_chrome("btn-quick-settings");
                    let text =
                        crate::taskbar::sys_controls::quick_settings_tooltip(&view.sys_status);
                    view.show_hover_tip("btn-quick-settings", text, anchor);
                } else {
                    crate::taskbar::hover_tip::hover_leave("btn-quick-settings");
                }
            }))
            .on_click(cx.listener(|_, _, _, _| {
                crate::taskbar::hover_tip::hide_now();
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

    pub(super) fn render_clock_button(
        &self,
        font_weight: FontWeight,
        typo: &Typography,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = self.ui_palette();
        let hover_bg: Hsla = rgba(pal.right_item_hover).into();
        let active_bg: Hsla = rgba(pal.right_item_pressed).into();
        let time_text = SharedString::from(self.sys_status.time_text.clone());
        let date_text = SharedString::from(self.sys_status.date_text.clone());

        let date_color = if self.resolved_glass_theme() == GlassThemeKind::Clear {
            // Keep date 100% opaque white in Clear so it never blends with its dark shadow into gray.
            pal.text_primary
        } else {
            pal.text_secondary
        };

        let capsule_alpha = (pal.right_capsule_bg & 0xff) as f32 / 255.0;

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
            .child(self.crisp_inline_label_weighted(
                time_text,
                pal.text_primary,
                typo,
                Some(font_weight),
                14.0,
                TextAlign::Trailing,
                capsule_alpha,
            ))
            .child(self.crisp_inline_label_weighted(
                date_text,
                date_color,
                typo,
                Some(font_weight),
                14.0,
                TextAlign::Trailing,
                capsule_alpha,
            ))
            .on_hover(cx.listener(|view, hovered, _, _| {
                if *hovered {
                    let anchor = view.menu_anchor_for_chrome("btn-clock");
                    let text = crate::taskbar::sys_controls::clock_tooltip();
                    view.show_hover_tip("btn-clock", text, anchor);
                } else {
                    crate::taskbar::hover_tip::hover_leave("btn-clock");
                }
            }))
            .on_click(cx.listener(|_, _, _, _| {
                crate::taskbar::hover_tip::hide_now();
                toggle_notification_center();
            }))
    }
}

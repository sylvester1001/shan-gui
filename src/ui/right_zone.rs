//! Right-hand utility capsule: tray overflow, IME, quick settings and clock.

use gpui::{
    AnyElement, Context, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    MouseUpEvent, ParentElement, Pixels, Point, ScrollDelta, ScrollWheelEvent, SharedString,
    StatefulInteractiveElement, Styled, Window, div, img, px, rgba,
};

use super::IslandUiView;
use super::components::tooltip::glass_tooltip;
use super::text_shadow::{self, ShadowFontSpec, TextAlign};
use super::typography::Typography;
use crate::taskbar::{
    menu::{SystemCornerKind, request_system_corner_menu},
    shell::{
        tray_drag::{self, TrayDragSource, TrayDropTarget},
        tray_host::{TrayClickKind, dispatch_tray_click},
    },
    status_glyphs::{battery_glyph, network_glyph, volume_glyph},
    sys_controls::{
        adjust_volume_steps, toggle_mute, toggle_notification_center, toggle_quick_settings,
    },
};
use crate::theme::GlassThemeKind;

impl IslandUiView {
    pub(super) fn open_system_corner_menu(
        &mut self,
        kind: SystemCornerKind,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        crate::taskbar::hover_tip::hide_now();
        crate::taskbar::preview::hide_now();
        self.clear_wave_menu_pin(cx);
        let anchor = self.menu_anchor_for_point(position);
        request_system_corner_menu(kind, anchor, self.menu_look());
    }

    pub(super) fn fluent_glyph(&self, glyph: char, size: f32) -> AnyElement {
        let pal = self.ui_palette();
        let text = SharedString::from(glyph.to_string());
        let with_shadow = self.resolved_glass_theme() == GlassThemeKind::Clear;
        let spec = ShadowFontSpec::with_size(
            "Segoe Fluent Icons".to_string(),
            400,
            "Segoe Fluent Icons".to_string(),
            400,
            size,
        );
        text_shadow::shadowed_label_element(
            text,
            pal.text_primary,
            spec,
            size,
            TextAlign::Center,
            Some(size),
            (pal.right_capsule_bg & 0xff) as f32 / 255.0,
            with_shadow,
        )
    }

    pub(super) fn render_utility_button(
        &self,
        id: &'static str,
        child: impl IntoElement,
        tooltip: impl Fn(&Self) -> String + 'static,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        on_right_click: impl Fn(&mut Self, &MouseUpEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = self.ui_palette();
        let hover_bg: Hsla = rgba(pal.right_item_hover).into();
        let active_bg: Hsla = rgba(pal.right_item_pressed).into();
        let btn = div()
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
            .on_click(cx.listener(move |this, _, window, cx| {
                on_click(this, window, cx);
            }))
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(move |this, ev: &MouseUpEvent, window, cx| {
                    cx.stop_propagation();
                    on_right_click(this, ev, window, cx);
                }),
            );
        glass_tooltip(id, btn, tooltip, self.tooltip_host(), cx)
    }

    pub(super) fn render_tray_overflow_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let pal = self.ui_palette();
        let hover_bg: Hsla = rgba(pal.right_item_hover).into();
        let active_bg: Hsla = rgba(pal.right_item_pressed).into();
        let drop_on_overflow = self
            .tray_drag_visual
            .as_ref()
            .is_some_and(|v| v.target == TrayDropTarget::Overflow);
        let drop_empty_bar = self.promoted_tray_icons.is_empty()
            && self
                .tray_drag_visual
                .as_ref()
                .is_some_and(|v| v.target == TrayDropTarget::BarInsert(0));

        let mut btn = div()
            .id("btn-tray-overflow")
            .relative()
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
            .child(self.fluent_glyph(crate::taskbar::status_glyphs::TRAY_CHEVRON, 14.0))
            .on_click(cx.listener(|view, _, _, cx| {
                crate::taskbar::hover_tip::hide_now();
                crate::taskbar::preview::hide_now();
                view.clear_wave_menu_pin(cx);
                let anchor = view.tray_overflow_menu_anchor();
                crate::taskbar::shell::tray_overflow::toggle_tray_overflow(
                    anchor,
                    view.menu_look(),
                );
            }))
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|view, _, _, cx| {
                    cx.stop_propagation();
                    crate::taskbar::hover_tip::hide_now();
                    crate::taskbar::preview::hide_now();
                    view.clear_wave_menu_pin(cx);
                    let anchor = view.tray_overflow_menu_anchor();
                    crate::taskbar::shell::tray_overflow::toggle_tray_overflow(
                        anchor,
                        view.menu_look(),
                    );
                }),
            );
        if drop_on_overflow {
            btn = btn.bg(hover_bg);
        }
        if drop_empty_bar {
            btn = btn.child(tray_drop_line(false));
        }
        glass_tooltip(
            "btn-tray-overflow",
            btn,
            |_| "显示隐藏的图标".to_string(),
            self.tooltip_host(),
            cx,
        )
    }

    pub(super) fn render_promoted_tray_buttons(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if self.promoted_tray_icons.is_empty() {
            return Vec::new();
        }
        let pal = self.ui_palette();
        let hover_bg: Hsla = rgba(pal.right_item_hover).into();
        let active_bg: Hsla = rgba(pal.right_item_pressed).into();
        let item_h = self.inner_item_height();
        let item_r = self.inner_item_radius();
        let tip_host = self.tooltip_host();
        let total = self.promoted_tray_icons.len();
        let drag_vis = self.tray_drag_visual.as_ref();

        self.promoted_tray_icons
            .iter()
            .enumerate()
            .map(|(idx, entry)| {
                let id_str = format!("tray-{idx}-{:x}-{}", entry.key.hwnd_raw, entry.key.uid);
                let btn_id = SharedString::from(id_str.clone());
                let is_dragged = drag_vis.is_some_and(|v| v.dragged_key == entry.key);
                let show_left_line = drag_vis
                    .is_some_and(|v| v.target == TrayDropTarget::BarInsert(idx));
                let show_right_line = idx + 1 == total
                    && drag_vis.is_some_and(|v| v.target == TrayDropTarget::BarInsert(total));

                let icon_el: AnyElement = if let Some(ref icon) = entry.icon {
                    let mut image_el = img(icon.clone()).w(px(16.0)).h(px(16.0));
                    if is_dragged {
                        image_el = image_el.opacity(0.28);
                    }
                    image_el.into_any_element()
                } else {
                    // Preserve exact 16dp slot during explicit `hIcon=0` blink frames (e.g. WeChat)
                    // without flashing a placeholder glyph or collapsing Dock width.
                    div().w(px(16.0)).h(px(16.0)).into_any_element()
                };

                let entry_down = entry.clone();
                let entry_left = entry.clone();
                let entry_right = entry.clone();
                let entry_mid = entry.clone();
                let tip_text = entry.display_tooltip();

                let mut btn = div()
                    .id(btn_id)
                    .relative()
                    .w(px(28.0))
                    .h(px(item_h))
                    .rounded(px(item_r))
                    .hover(move |s| s.bg(hover_bg))
                    .active(move |s| s.bg(active_bg))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .child(icon_el)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |view, _, _, cx| {
                            cx.stop_propagation();
                            let (x, y) = current_cursor_screen_pos();
                            let open_ctx = Some((view.tray_overflow_menu_anchor(), view.menu_look()));
                            tray_drag::arm_drag(
                                TrayDragSource::Bar,
                                entry_down.clone(),
                                x,
                                y,
                                view.scale_factor,
                                open_ctx,
                            );
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(move |view, ev: &MouseUpEvent, _, cx| {
                            cx.stop_propagation();
                            if tray_drag::is_dragging() || tray_drag::was_recent_drag_end() {
                                return;
                            }
                            crate::taskbar::shell::tray_overflow::close_now();
                            crate::taskbar::hover_tip::hide_now();
                            crate::taskbar::preview::hide_now();
                            view.clear_wave_menu_pin(cx);
                            let (x, y) = current_cursor_screen_pos();
                            let kind = if ev.click_count >= 2 {
                                TrayClickKind::DoubleLeft
                            } else {
                                TrayClickKind::Left
                            };
                            dispatch_tray_click(&entry_left, kind, x, y);
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Right,
                        cx.listener(move |view, _, _, cx| {
                            cx.stop_propagation();
                            crate::taskbar::hover_tip::hide_now();
                            crate::taskbar::preview::hide_now();
                            view.clear_wave_menu_pin(cx);
                            let (x, y) = current_cursor_screen_pos();
                            dispatch_tray_click(&entry_right, TrayClickKind::Right, x, y);
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Middle,
                        cx.listener(move |view, _, _, cx| {
                            cx.stop_propagation();
                            crate::taskbar::hover_tip::hide_now();
                            crate::taskbar::preview::hide_now();
                            view.clear_wave_menu_pin(cx);
                            let (x, y) = current_cursor_screen_pos();
                            dispatch_tray_click(&entry_mid, TrayClickKind::Middle, x, y);
                        }),
                    );
                if show_left_line {
                    btn = btn.child(tray_drop_line(true));
                }
                if show_right_line {
                    btn = btn.child(tray_drop_line(false));
                }

                glass_tooltip(id_str, btn, move |_| tip_text.clone(), tip_host.clone(), cx)
                    .into_any_element()
            })
            .collect()
    }

    pub(super) fn render_quick_settings_button(
        &self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pal = self.ui_palette();
        let hover_bg: Hsla = rgba(pal.right_item_hover).into();
        let active_bg: Hsla = rgba(pal.right_item_pressed).into();
        let tip_host = self.tooltip_host();

        let item_h = self.inner_item_height();
        let net_slot = glass_tooltip(
            "btn-net",
            div()
                .h(px(item_h))
                .px(px(3.0))
                .flex()
                .items_center()
                .justify_center()
                .child(self.fluent_glyph(network_glyph(self.sys_status.network), 16.0))
                .on_mouse_up(
                    MouseButton::Right,
                    cx.listener(|view, ev: &MouseUpEvent, _, cx| {
                        cx.stop_propagation();
                        view.open_system_corner_menu(SystemCornerKind::Network, ev.position, cx);
                    }),
                ),
            |view| crate::taskbar::sys_controls::network_tooltip(&view.sys_status),
            tip_host.clone(),
            cx,
        );
        let vol_slot = glass_tooltip(
            "btn-vol",
            div()
                .h(px(item_h))
                .px(px(3.0))
                .flex()
                .items_center()
                .justify_center()
                .child(self.fluent_glyph(
                    volume_glyph(self.sys_status.muted, self.sys_status.volume_pct),
                    16.0,
                ))
                .on_mouse_up(
                    MouseButton::Right,
                    cx.listener(|view, ev: &MouseUpEvent, _, cx| {
                        cx.stop_propagation();
                        view.open_system_corner_menu(SystemCornerKind::Volume, ev.position, cx);
                    }),
                ),
            |view| crate::taskbar::sys_controls::volume_tooltip(&view.sys_status),
            tip_host.clone(),
            cx,
        );
        let battery_slot = self.sys_status.battery_pct.map(|pct| {
            glass_tooltip(
                "btn-battery",
                div()
                    .h(px(item_h))
                    .px(px(3.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(self.fluent_glyph(battery_glyph(pct, self.sys_status.charging), 16.0))
                    .on_mouse_up(
                        MouseButton::Right,
                        cx.listener(|view, ev: &MouseUpEvent, _, cx| {
                            cx.stop_propagation();
                            view.open_system_corner_menu(
                                SystemCornerKind::Battery,
                                ev.position,
                                cx,
                            );
                        }),
                    ),
                |view| crate::taskbar::sys_controls::battery_tooltip(&view.sys_status),
                tip_host.clone(),
                cx,
            )
        });

        div()
            .id("btn-quick-settings")
            .px(px(6.0))
            .h(px(self.inner_item_height()))
            .rounded(px(self.inner_item_radius()))
            .hover(move |s| s.bg(hover_bg))
            .active(move |s| s.bg(active_bg))
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(4.0))
            .flex_shrink_0()
            .child(net_slot)
            .child(vol_slot)
            .children(battery_slot)
            .on_click(cx.listener(|_, _, _, _| {
                toggle_quick_settings();
            }))
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|_, _, _, cx| {
                    cx.stop_propagation();
                }),
            )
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

        let capsule_alpha = (pal.right_capsule_bg & 0xff) as f32 / 255.0;

        let btn = div()
            .id("btn-clock")
            .px(px(9.0))
            // Pure cap-height digits (`19:19` / `12/16`) have no descenders, so the shared
            // mixed-case baseline (`baseline - 0.28*em`) sits ~1.2dp high inside each line box.
            // A small top padding shifts the centered stack down to exact visual symmetry.
            .pt(px(2.5))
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
                pal.text_primary,
                typo,
                Some(font_weight),
                14.0,
                TextAlign::Trailing,
                capsule_alpha,
            ))
            .on_click(cx.listener(|_, _, _, _| {
                toggle_notification_center();
            }))
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|view, ev: &MouseUpEvent, _, cx| {
                    cx.stop_propagation();
                    view.open_system_corner_menu(SystemCornerKind::Clock, ev.position, cx);
                }),
            );
        glass_tooltip(
            "btn-clock",
            btn,
            |_| crate::taskbar::sys_controls::clock_tooltip(),
            self.tooltip_host(),
            cx,
        )
    }
}

fn tray_drop_line(on_left: bool) -> AnyElement {
    let mut bar = div()
        .absolute()
        .top(px(6.0))
        .bottom(px(6.0))
        .w(px(2.5))
        .rounded(px(1.5))
        .bg(rgba(0xFFFF_FFE6));
    bar = if on_left {
        bar.left(px(-2.0))
    } else {
        bar.right(px(-2.0))
    };
    bar.into_any_element()
}

fn current_cursor_screen_pos() -> (i32, i32) {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::{Foundation::POINT, UI::WindowsAndMessaging::GetCursorPos};
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt) }.is_ok() {
            return (pt.x, pt.y);
        }
    }
    (0, 0)
}

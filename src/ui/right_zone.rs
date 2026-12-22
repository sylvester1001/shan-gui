//! Right-hand utility capsule: tray overflow, IME, quick settings and clock.

use std::collections::HashMap;
use std::time::Instant;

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
        tray_drag::{self, TrayDragSource, TrayDragVisual, TrayDropTarget},
        tray_host::{TrayClickKind, TrayIconEntry, TrayIconKey, dispatch_tray_click},
    },
    status_glyphs::{battery_glyph, network_glyph, volume_glyph},
    sys_controls::{
        adjust_volume_steps, toggle_mute, toggle_notification_center, toggle_quick_settings,
    },
};
use crate::theme::GlassThemeKind;

/// Logical pitch of one promoted tray slot (`28dp` button + `2dp` flex gap).
const TRAY_SLOT_PITCH_DP: f32 = 30.0;
/// Exponential smoothing time constant (seconds) for macOS-like liquid slot parting.
const TRAY_PART_TAU_S: f32 = 0.055;

/// Result of advancing [`TrayPartingAnim`] for one frame.
pub(super) struct TrayPartingTick {
    pub animating: bool,
    /// Extra width (`dp`) that just transferred from the transient overflow-drag gap into
    /// a newly promoted bar icon on drop, so the Dock pill can hand it off into resting
    /// width on the exact same frame with zero shrink-then-grow bounce.
    pub handoff_width_delta: f32,
}

/// Refresh-rate-independent smooth parting animation for promoted tray slots during drag.
///
/// - **In-bar reorder**: neighboring icons slide smoothly left/right (`±30dp`) to open a
///   clean empty slot at the drop position without changing Dock width.
/// - **Overflow-to-bar promote**: `overflow_gap_px` smoothly expands the right tray area
///   (`0..30dp`, synchronized frame-locked with the Dock pill) while icons at `idx >= insert`
///   slide smoothly right by `+30dp` (clamped to `overflow_gap_px`), so dragging across
///   existing bar icons smoothly parts them one by one with zero overlap.
#[derive(Default)]
pub(super) struct TrayPartingAnim {
    shifts: HashMap<TrayIconKey, f32>,
    overflow_gap_px: f32,
    was_dragging: bool,
    last_source: Option<TrayDragSource>,
    prev_icon_count: usize,
    last_tick: Option<Instant>,
}

impl TrayPartingAnim {
    /// Advances animation state for the current frame.
    pub(super) fn tick(
        &mut self,
        icons: &[TrayIconEntry],
        drag: Option<&TrayDragVisual>,
    ) -> TrayPartingTick {
        let now = Instant::now();
        let dt = self
            .last_tick
            .map(|prev| now.saturating_duration_since(prev).as_secs_f32().clamp(0.0, 0.05))
            .unwrap_or(0.016);
        let alpha = 1.0 - (-dt / TRAY_PART_TAU_S).exp();

        if drag.is_none() {
            if self.was_dragging {
                self.was_dragging = false;
                let source = self.last_source.take();
                if source == Some(TrayDragSource::Overflow) {
                    if icons.len() > self.prev_icon_count {
                        // Promote committed: hand off the open gap width to the resting bar
                        // on this exact frame and clear all offsets so every icon stays put.
                        let handoff = self.overflow_gap_px;
                        self.shifts.clear();
                        self.overflow_gap_px = 0.0;
                        self.prev_icon_count = icons.len();
                        self.last_tick = None;
                        return TrayPartingTick {
                            animating: false,
                            handoff_width_delta: handoff,
                        };
                    }
                    // Overflow drag cancelled: fall through to smoothly close the open gap.
                } else {
                    // Bar reorder / demote / cancel: clear offsets immediately so committed
                    // reorders land at their new layout positions with zero snap-back jump.
                    self.shifts.clear();
                    self.overflow_gap_px = 0.0;
                    self.prev_icon_count = icons.len();
                    self.last_tick = None;
                    return TrayPartingTick {
                        animating: false,
                        handoff_width_delta: 0.0,
                    };
                }
            }

            self.prev_icon_count = icons.len();
            if self.overflow_gap_px <= 0.25 && self.shifts.is_empty() {
                self.overflow_gap_px = 0.0;
                self.last_tick = None;
                return TrayPartingTick {
                    animating: false,
                    handoff_width_delta: 0.0,
                };
            }

            self.last_tick = Some(now);
            let mut animating = false;
            let next_gap = self.overflow_gap_px * (1.0 - alpha);
            if next_gap < 0.25 {
                self.overflow_gap_px = 0.0;
            } else {
                self.overflow_gap_px = next_gap;
                animating = true;
            }
            self.shifts
                .retain(|k, _| icons.iter().any(|e| &e.key == k));
            for shift in self.shifts.values_mut() {
                let next = (*shift * (1.0 - alpha)).min(self.overflow_gap_px);
                if next.abs() < 0.25 {
                    *shift = 0.0;
                } else {
                    *shift = next;
                    animating = true;
                }
            }
            if !animating {
                self.shifts.clear();
                self.last_tick = None;
            }
            return TrayPartingTick {
                animating,
                handoff_width_delta: 0.0,
            };
        }

        let drag = drag.unwrap();
        self.was_dragging = true;
        self.last_source = Some(drag.source);
        self.prev_icon_count = icons.len();
        self.last_tick = Some(now);

        let mut animating = false;

        // 1. Overflow -> Bar extra width (`0..30dp`), frame-locked with the Dock pill.
        let target_gap = match (drag.source, drag.target) {
            (TrayDragSource::Overflow, TrayDropTarget::BarInsert(_)) => TRAY_SLOT_PITCH_DP,
            _ => 0.0,
        };
        let next_gap = self.overflow_gap_px + (target_gap - self.overflow_gap_px) * alpha;
        if (target_gap - next_gap).abs() < 0.25 {
            self.overflow_gap_px = target_gap;
        } else {
            self.overflow_gap_px = next_gap;
            animating = true;
        }

        // 2. Per-icon smooth horizontal parting shift.
        let dragged_idx = if drag.source == TrayDragSource::Bar {
            icons.iter().position(|e| e.key == drag.dragged_key)
        } else {
            None
        };
        let reorder_target = match (dragged_idx, drag.target) {
            (Some(d), TrayDropTarget::BarInsert(ins)) => {
                let landed = if ins > d {
                    ins.saturating_sub(1)
                } else {
                    ins
                };
                Some((d, landed.min(icons.len().saturating_sub(1))))
            }
            _ => None,
        };
        let overflow_insert = match (drag.source, drag.target) {
            (TrayDragSource::Overflow, TrayDropTarget::BarInsert(ins)) => Some(ins.min(icons.len())),
            _ => None,
        };

        self.shifts
            .retain(|k, _| icons.iter().any(|e| &e.key == k));
        for (i, entry) in icons.iter().enumerate() {
            let target_x = if let Some((d, landed)) = reorder_target {
                if i == d {
                    0.0
                } else if landed > d && i > d && i <= landed {
                    -TRAY_SLOT_PITCH_DP
                } else if landed < d && i >= landed && i < d {
                    TRAY_SLOT_PITCH_DP
                } else {
                    0.0
                }
            } else if let Some(ins) = overflow_insert {
                if i >= ins {
                    TRAY_SLOT_PITCH_DP
                } else {
                    0.0
                }
            } else {
                0.0
            };

            let cur = self.shifts.entry(entry.key.clone()).or_insert(0.0);
            let mut next = *cur + (target_x - *cur) * alpha;
            if drag.source == TrayDragSource::Overflow {
                // Never let any icon shift past the currently open trailing margin into IME.
                next = next.clamp(0.0, self.overflow_gap_px);
            }
            if (target_x.min(if drag.source == TrayDragSource::Overflow {
                self.overflow_gap_px
            } else {
                target_x
            }) - next)
                .abs()
                < 0.25
                && (target_x - next).abs() < 0.25
            {
                *cur = target_x;
            } else {
                *cur = next;
                animating = true;
            }
        }

        TrayPartingTick {
            animating,
            handoff_width_delta: 0.0,
        }
    }

    pub(super) fn shift_for(&self, key: &TrayIconKey) -> f32 {
        self.shifts.get(key).copied().unwrap_or(0.0)
    }

    /// Extra logical width (`dp`) currently opened for an incoming overflow-to-bar drag.
    pub(super) fn extra_width(&self) -> f32 {
        self.overflow_gap_px
    }
}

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
        let drag_active = self.tray_drag_visual.is_some();
        let drop_on_overflow = self
            .tray_drag_visual
            .as_ref()
            .is_some_and(|v| v.target == TrayDropTarget::Overflow);
        let empty_bar_gap = if self.promoted_tray_icons.is_empty() {
            self.tray_parting.extra_width()
        } else {
            0.0
        };

        let mut btn = div()
            .id("btn-tray-overflow")
            .px(px(9.0))
            .h(px(self.inner_item_height()))
            .rounded(px(self.inner_item_radius()))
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
        if !drag_active {
            btn = btn
                .hover(move |s| s.bg(hover_bg))
                .active(move |s| s.bg(active_bg));
        }
        if drop_on_overflow {
            btn = btn.bg(hover_bg);
        }
        let mut wrapped = glass_tooltip(
            "btn-tray-overflow",
            btn,
            |_| "显示隐藏的图标".to_string(),
            self.tooltip_host(),
            cx,
        );
        if empty_bar_gap > 0.25 {
            wrapped = wrapped.mr(px(empty_bar_gap));
        }
        wrapped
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
                let shift_x = self.tray_parting.shift_for(&entry.key);
                let trailing_gap = if idx + 1 == total {
                    self.tray_parting.extra_width()
                } else {
                    0.0
                };

                let icon_el: AnyElement = if is_dragged {
                    // Hide original icon cleanly while its lifted ghost tracks the cursor;
                    // neighbors part smoothly around the empty slot.
                    div().w(px(16.0)).h(px(16.0)).into_any_element()
                } else if let Some(ref icon) = entry.icon {
                    img(icon.clone())
                        .w(px(16.0))
                        .h(px(16.0))
                        .into_any_element()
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
                if drag_vis.is_none() {
                    btn = btn
                        .hover(move |s| s.bg(hover_bg))
                        .active(move |s| s.bg(active_bg));
                }
                if shift_x.abs() > 0.25 {
                    btn = btn.left(px(shift_x));
                }

                let mut wrapped =
                    glass_tooltip(id_str, btn, move |_| tip_text.clone(), tip_host.clone(), cx);
                if trailing_gap > 0.25 {
                    wrapped = wrapped.mr(px(trailing_gap));
                }
                wrapped.into_any_element()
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

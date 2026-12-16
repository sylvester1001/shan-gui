//! Taskbar system button, pinned icon, window card, and compact group card rendering.

use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

use gpui::{
    AnyElement, BoxShadow, Context, Hsla, InteractiveElement, IntoElement, MouseButton,
    MouseDownEvent, MouseUpEvent, ParentElement, RenderImage, SharedString,
    StatefulInteractiveElement, Styled, div, img, point, prelude::FluentBuilder, px, rgba,
};

use super::drag_chrome::{SlotAnim, render_landing_glow_overlay};
use crate::{
    config::{InactiveCardStyle, PinnedAppConfig},
    taskbar::{
        hover_tip,
        pinned::{PinnedAction, PinnedItem, execute_pinned_action},
        tasks::{TaskAppGroup, TaskWindowItem, bundled_icon, load_picture, search_icon_png},
    },
    ui::{
        IconPressKey, IslandUiView, SlotKey,
        components::{
            badge::{BADGE_BG, BADGE_RADIUS_DP, CachedCountBadge, cached_count_badge},
            tooltip::glass_tooltip_text,
        },
        typography::Typography,
    },
};

const TASK_CARD_MIN_W: f32 = 72.0;
const TASK_CARD_MAX_W_LEFT: f32 = 200.0;
const TASK_CARD_MAX_W_CENTERED: f32 = 164.0;
/// Horizontal non-text chrome inside a task card: 2px border + 24px padding + 24px icon + 8px gap + 2px cushion.
const TASK_CARD_CHROME_W: f32 = 60.0;
/// Enlarged borderless icon size used in merged (`TrackMode::Group`) mode.
pub(in crate::ui) const COMPACT_APP_ICON_SIZE: f32 = 32.0;

/// Exact continuous geometry for one icon rendered inside the magnified wave strip.
#[derive(Clone, Copy, Debug)]
pub(in crate::ui) struct WaveSlotBox {
    /// Horizontal left edge relative to `strip_left` (logical dp).
    pub left_rel: f32,
    /// Horizontal slot width (logical dp).
    pub slot_w: f32,
    /// Window-space logical Y of the interactive hit box top (`<= glass_slot_top`).
    pub hit_top: f32,
    /// Interactive hit box height (extends down to the fixed glass slot bottom).
    pub hit_h: f32,
    /// Magnified icon logical size (dp).
    pub icon_size: f32,
    /// Window-space logical Y of the magnified icon top.
    pub icon_top: f32,
    /// Window-space logical X of the magnified icon center.
    pub abs_center_x: f32,
    /// Window-space logical Y of the magnified icon bottom.
    pub abs_bottom_y: f32,
    /// Window-space logical Y of the fixed bottom indicator dot/pill bottom edge.
    pub indicator_bottom_y: f32,
    /// Wave index of this item (`0..sys_count + app_count`) for lazy settled-anchor lookup.
    pub wave_idx: usize,
    /// Resting icon size (dp) for lazy settled-anchor calculation on hover.
    pub base_icon_dp: f32,
}

/// One GPU image draw command emitted by wave mode for symmetric physical-pixel painting.
#[derive(Clone)]
pub(in crate::ui) struct WaveIconPaint {
    pub image: Arc<RenderImage>,
    pub abs_center_x: f32,
    pub abs_bottom_y: f32,
    pub size_log: f32,
}

/// One GPU indicator dot/pill draw command painted on the exact same physical center X as the
/// icon above it, eliminating Taffy sub-pixel rounding & width boiling on tiny `3.5dp` dots.
#[derive(Clone, Copy)]
pub(in crate::ui) struct WaveIndicatorPaint {
    pub abs_center_x: f32,
    pub abs_bottom_y: f32,
    pub width_log: f32,
    pub height_log: f32,
    pub color: u32,
    pub glow_color: Option<u32>,
}

/// One borderless black rounded-rectangle multi-window count badge painted directly inside
/// `wave_icons_canvas` locked to the exact physical top-right corner of its icon.
#[derive(Clone)]
pub(in crate::ui) struct WaveBadgePaint {
    pub badge: CachedCountBadge,
    pub icon_center_x: f32,
    pub icon_bottom_y: f32,
    pub icon_size_log: f32,
}

/// Resting icon size (logical dp) for a system or pinned item in compact/merged mode.
pub(in crate::ui) fn compact_pinned_icon_size(action: &PinnedAction) -> f32 {
    match action {
        PinnedAction::StartMenu => 30.0,
        PinnedAction::TaskView => 28.0,
        PinnedAction::Search => 24.0,
        PinnedAction::LaunchPin(_) => COMPACT_APP_ICON_SIZE,
    }
}

pub(in crate::ui) fn adaptive_task_card_width(text_w: f32, centered: bool) -> f32 {
    let max_w = if centered {
        TASK_CARD_MAX_W_CENTERED
    } else {
        TASK_CARD_MAX_W_LEFT
    };
    (TASK_CARD_CHROME_W + text_w.max(0.0)).clamp(TASK_CARD_MIN_W, max_w)
}

impl IslandUiView {
    pub(crate) fn start_logo(&self) -> impl IntoElement {
        let ink = rgba(self.ui_palette().text_primary);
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

    fn resolve_pinned_image(&self, item: &PinnedItem) -> Option<Arc<RenderImage>> {
        if let Some(render_img) = &item.icon {
            return Some(render_img.clone());
        }
        match &item.action {
            PinnedAction::StartMenu => {
                load_picture(&bundled_icon("Windows_11_start_button_icon.svg"))
            }
            PinnedAction::Search => search_icon_png(
                self.search_open,
                self.resolved_glass_theme().uses_dark_ink(),
            )
            .and_then(|path| load_picture(&path)),
            PinnedAction::TaskView => load_picture(&bundled_icon("icons8-task-view-96.png")),
            PinnedAction::LaunchPin(_) => None,
        }
    }

    pub(in crate::ui) fn render_pinned_button(
        &self,
        item: &PinnedItem,
        slot_key: Option<SlotKey>,
        gesture: bool,
        compact_large: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.render_pinned_button_anim(
            item,
            slot_key,
            gesture,
            compact_large,
            SlotAnim::default(),
            None,
            None,
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::ui) fn render_pinned_button_wave(
        &self,
        item: &PinnedItem,
        slot_key: Option<SlotKey>,
        gesture: bool,
        wave: WaveSlotBox,
        paints: &mut Vec<WaveIconPaint>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.render_pinned_button_anim(
            item,
            slot_key,
            gesture,
            true,
            SlotAnim::default(),
            Some(wave),
            Some(paints),
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_pinned_button_anim(
        &self,
        item: &PinnedItem,
        slot_key: Option<SlotKey>,
        gesture: bool,
        compact_large: bool,
        anim: SlotAnim,
        wave: Option<WaveSlotBox>,
        wave_paints: Option<&mut Vec<WaveIconPaint>>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pal = self.ui_palette();
        let hover_bg: Hsla = rgba(pal.icon_hover_bg).into();
        let active_bg: Hsla = rgba(pal.icon_pressed_bg).into();
        let action = item.action.clone();
        let menu_action = action.clone();
        let tip_label = item.label.clone();
        let tip_key = item.id.clone();
        let elem_id = SharedString::new(item.id.clone());
        let non_wave_press_scale = if wave.is_none() && compact_large {
            if let Some(ref key) = slot_key {
                self.icon_press_scale_for_slot(key)
            } else {
                self.icon_press_scale_for_system(&item.id)
            }
        } else {
            1.0
        };
        let icon_size = if let Some(wb) = wave {
            wb.icon_size
        } else if compact_large {
            COMPACT_APP_ICON_SIZE * non_wave_press_scale
        } else {
            24.0
        };

        let mut painted_in_canvas = false;
        if let (Some(wb), Some(paints)) = (wave, wave_paints) {
            if let Some(image) = self.resolve_pinned_image(item) {
                paints.push(WaveIconPaint {
                    image,
                    abs_center_x: wb.abs_center_x,
                    abs_bottom_y: wb.abs_bottom_y,
                    size_log: wb.icon_size,
                });
                painted_in_canvas = true;
            }
        }

        let icon_el: Option<AnyElement> = if painted_in_canvas {
            None
        } else if let Some(render_img) = &item.icon {
            Some(
                img(render_img.clone())
                    .w(px(icon_size))
                    .h(px(icon_size))
                    .into_any_element(),
            )
        } else {
            Some(match &item.action {
                PinnedAction::StartMenu => {
                    let path = bundled_icon("Windows_11_start_button_icon.svg");
                    let sz = if wave.is_some() {
                        icon_size
                    } else if compact_large {
                        30.0 * non_wave_press_scale
                    } else {
                        24.0
                    };
                    if path.is_file() {
                        self.file_icon(&path, sz)
                    } else {
                        self.start_logo().into_any_element()
                    }
                }
                PinnedAction::Search => {
                    if let Some(path) = search_icon_png(
                        self.search_open,
                        self.resolved_glass_theme().uses_dark_ink(),
                    ) {
                        let sz = if wave.is_some() {
                            icon_size
                        } else if compact_large {
                            24.0 * non_wave_press_scale
                        } else {
                            20.0
                        };
                        self.file_icon(&path, sz)
                    } else {
                        self.fluent_glyph(
                            '\u{E721}',
                            if wave.is_some() {
                                (icon_size * 0.82).round()
                            } else if compact_large {
                                (20.0 * non_wave_press_scale).round()
                            } else {
                                16.0
                            },
                        )
                    }
                }
                PinnedAction::TaskView => {
                    let path = bundled_icon("icons8-task-view-96.png");
                    if path.is_file() {
                        let sz = if wave.is_some() {
                            icon_size
                        } else if compact_large {
                            28.0 * non_wave_press_scale
                        } else {
                            24.0
                        };
                        self.file_icon(&path, sz)
                    } else {
                        self.fluent_glyph(
                            '\u{E7C4}',
                            if wave.is_some() {
                                (icon_size * 0.72).round()
                            } else if compact_large {
                                (20.0 * non_wave_press_scale).round()
                            } else {
                                16.0
                            },
                        )
                    }
                }
                PinnedAction::LaunchPin(_) => div()
                    .text_size(px(if wave.is_some() {
                        (icon_size * 0.75).round()
                    } else if compact_large {
                        24.0
                    } else {
                        20.0
                    }))
                    .text_color(rgba(pal.text_primary))
                    .child("📁")
                    .into_any_element(),
            })
        };

        let side = self.card_height();
        let is_floating = anim.floating_size.is_some();
        let radius = self.card_radius();
        let button = div()
            .id(elem_id)
            .relative()
            .when(anim.offset_x.abs() > 1e-3, |this| {
                this.left(px(anim.offset_x))
            })
            .when_else(
                is_floating || wave.is_some(),
                |this| this.size_full(),
                |this| this.w(px(side)).h(px(side)).flex_shrink_0(),
            )
            .rounded(px(radius))
            .when(!is_floating, |this| {
                this.when(!compact_large, |this| {
                    this.hover(move |s| s.bg(hover_bg))
                        .active(move |s| s.bg(active_bg))
                })
                .cursor_pointer()
            })
            .flex()
            .items_center()
            .justify_center()
            .children(icon_el)
            .children(render_landing_glow_overlay(anim.landing_glow, radius, pal));

        if is_floating {
            return button.into_any_element();
        }

        let button = if gesture {
            button
        } else {
            let action = action.clone();
            let sys_press_id = item.id.clone();
            let wave_cx = wave.map(|wb| wb.abs_center_x);
            button
                .when(compact_large, |this| {
                    this.on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |view, ev: &MouseDownEvent, _, cx| {
                            view.begin_icon_press(IconPressKey::System(sys_press_id.clone()), cx);
                            let fx_cx = wave_cx.unwrap_or_else(|| f32::from(ev.position.x));
                            let fx_cy = view.bar_height * 0.5;
                            let card_h = view.card_height();
                            crate::glass::fx::trigger_tab_click(
                                view.config_watcher.config().click_effect,
                                [fx_cx - card_h * 0.5, view.bar_inset(), card_h, card_h],
                                view.card_radius(),
                                [fx_cx, fx_cy],
                                true,
                            );
                        }),
                    )
                })
                .on_click(cx.listener(move |_, _, _, _| {
                    execute_pinned_action(&action);
                }))
        };

        // Start button opens the Win+X quick-link menu; app pins open their app/jump-list menu;
        // Search and Task View keep bubbling right-click to the bar settings menu.
        let trigger: AnyElement = match menu_action {
            PinnedAction::LaunchPin(app) => button
                .on_mouse_up(
                    MouseButton::Right,
                    cx.listener(move |view, ev: &MouseUpEvent, _, cx| {
                        cx.stop_propagation();
                        view.open_track_menu(
                            Some(app.clone()),
                            &[],
                            slot_key.as_ref(),
                            ev.position,
                            cx,
                        );
                    }),
                )
                .into_any_element(),
            PinnedAction::StartMenu => button
                .on_mouse_up(
                    MouseButton::Right,
                    cx.listener(move |view, ev: &MouseUpEvent, _, cx| {
                        cx.stop_propagation();
                        crate::taskbar::preview::hide_now();
                        let anchor = view.menu_anchor_for_point(ev.position);
                        view.pin_wave_for_menu_at_x(f32::from(ev.position.x), cx);
                        crate::taskbar::menu::request_start_context_menu(anchor, view.menu_look());
                    }),
                )
                .into_any_element(),
            PinnedAction::Search | PinnedAction::TaskView => button.into_any_element(),
        };

        let host = self.tooltip_host();
        let tip_wrap = if let Some(wb) = wave {
            crate::ui::components::tooltip::glass_tooltip_with_anchor(
                tip_key,
                trigger,
                move |_| tip_label.clone(),
                move |view| view.settled_wave_anchor(wb.wave_idx, wb.base_icon_dp),
                host,
                cx,
            )
        } else {
            glass_tooltip_text(tip_key, trigger, tip_label, host, cx)
        };
        if let Some(wb) = wave {
            tip_wrap
                .absolute()
                .left(px(wb.left_rel))
                .top(px(wb.hit_top))
                .w(px(wb.slot_w))
                .h(px(wb.hit_h))
                .into_any_element()
        } else {
            tip_wrap.into_any_element()
        }
    }

    pub(in crate::ui) fn render_app_icon(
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
            let pal = self.ui_palette();
            div()
                .w(px(size_px))
                .h(px(size_px))
                .rounded(px(5.0))
                .bg(rgba(pal.right_capsule_bg))
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .text_xs()
                .text_color(rgba(pal.text_primary))
                .child(initial)
                .into_any_element()
        }
    }

    /// Soft bottom-centered ambient aura behind the icon/label on the active tab,
    /// replacing the old 1px white outline so the tab stays borderless and clean.
    pub(in crate::ui) fn render_active_under_glow(
        &self,
        is_active: bool,
        is_uac: bool,
        compact: bool,
    ) -> Option<AnyElement> {
        if !is_active && !is_uac {
            return None;
        }
        let pal = self.ui_palette();
        let (core, aura) = if is_uac {
            (pal.uac_glow_core, pal.uac_glow_aura)
        } else {
            (pal.active_glow_core, pal.active_glow_aura)
        };
        let emitter_w = if compact { px(22.0) } else { px(54.0) };
        Some(
            div()
                .absolute()
                .bottom(px(-3.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .w(emitter_w)
                        .h(px(4.0))
                        .rounded_full()
                        .shadow(vec![
                            BoxShadow {
                                color: rgba(core).into(),
                                offset: point(px(0.0), px(-2.0)),
                                blur_radius: px(11.0),
                                spread_radius: px(1.0),
                            },
                            BoxShadow {
                                color: rgba(aura).into(),
                                offset: point(px(0.0), px(-3.0)),
                                blur_radius: px(22.0),
                                spread_radius: px(3.0),
                            },
                        ]),
                )
                .into_any_element(),
        )
    }

    pub(in crate::ui) fn render_window_indicator(
        &self,
        is_active: bool,
        is_uac: bool,
        compact_dot: bool,
    ) -> AnyElement {
        let pal = self.ui_palette();
        let (w, h, color, glow) = if is_uac {
            (
                px(16.0),
                px(2.5),
                pal.indicator_uac,
                Some(pal.indicator_uac_glow),
            )
        } else if is_active {
            (
                px(16.0),
                px(2.5),
                pal.indicator_active,
                Some(pal.indicator_active_glow),
            )
        } else if compact_dot {
            (px(3.5), px(3.5), pal.indicator_open, None)
        } else {
            (px(6.0), px(2.5), pal.indicator_open, None)
        };
        let pill = div()
            .w(w)
            .h(h)
            .rounded(px(3.0))
            .bg(rgba(color))
            .when_some(glow, |this, glow_col| {
                this.shadow(vec![BoxShadow {
                    color: rgba(glow_col).into(),
                    offset: point(px(0.0), px(0.0)),
                    blur_radius: px(7.0),
                    spread_radius: px(0.5),
                }])
            });
        // In compact/merged mode the icon hit-box stays an exact `card_height × card_height`
        // square (so click GlassWave ripples stay square), while the indicator dot sits slightly
        // below the box (`-2dp`) near the glass bar's bottom rim for crisp clearance under icons.
        let bottom_offset = if compact_dot { px(-2.0) } else { px(2.0) };
        div()
            .absolute()
            .bottom(bottom_offset)
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(pill)
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_window_button(
        &self,
        item: &TaskWindowItem,
        pinned: Option<PinnedAppConfig>,
        slot_key: SlotKey,
        centered: bool,
        idle_style: InactiveCardStyle,
        typo: &Typography,
        anim: SlotAnim,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let hwnd_raw = item.hwnd_raw;
        let is_active = item.is_active;
        let menu_window = item.clone();
        let menu_pin = pinned;
        let hover_window = item.clone();
        let hover_pin = menu_pin.clone();
        let hover_slot_key = slot_key.clone();
        let hover_key = format!("win:{hwnd_raw}");

        let pal = self.ui_palette();
        let hover_bg: Hsla = rgba(if is_active {
            pal.pill_active_hover_bg
        } else {
            pal.pill_hover_bg
        })
        .into();
        let pressed_bg: Hsla = rgba(pal.pill_pressed_bg).into();
        let active_bg: Hsla = rgba(pal.pill_active_bg).into();

        let is_floating = anim.floating_size.is_some();
        let icon_el = self.render_app_icon(&item.icon, &item.title, 24.0);
        let sized = if is_floating {
            div().id(("win-item", hwnd_raw as usize)).size_full()
        } else {
            let max_w = if centered {
                TASK_CARD_MAX_W_CENTERED
            } else {
                TASK_CARD_MAX_W_LEFT
            };
            let natural_w =
                adaptive_task_card_width(self.measure_label_width(&item.title, typo), centered);
            div()
                .id(("win-item", hwnd_raw as usize))
                .w(px(natural_w))
                .min_w(px(TASK_CARD_MIN_W))
                .max_w(px(max_w))
                .flex_shrink()
        };

        let styled = if item.is_uac {
            sized
                .bg(rgba(pal.uac_urgent_bg))
                .border_1()
                .border_color(rgba(pal.uac_urgent_border))
        } else if is_active {
            sized
                .bg(active_bg)
                .border_1()
                .border_color(gpui::transparent_black())
        } else {
            let idle_base = sized.border_1().border_color(gpui::transparent_black());
            idle_base.bg(rgba(pal.card_background(idle_style)))
        };

        let radius = self.card_radius();
        let label_el = {
            let label_wrap = div().flex_1().min_w_0();
            let pill_bg_rgba = if item.is_uac {
                pal.uac_urgent_bg
            } else if is_active {
                pal.pill_active_bg
            } else {
                pal.card_background(idle_style)
            };
            // Account for the pill fill alpha (+ a small margin for the active under-glow).
            let dst_alpha = ((pill_bg_rgba & 0xff) as f32 / 255.0)
                + if is_active || item.is_uac { 0.03 } else { 0.0 };
            label_wrap.child(self.crisp_label(
                SharedString::from(item.title.clone()),
                pal.text_primary,
                typo,
                dst_alpha,
            ))
        };

        // When floating, keep the inner icon+label row pinned to resting `base_width` so
        // dynamic lift/stretch expansion never changes Clear-mode label width (zero DirectXAtlas churn).
        let row_body: AnyElement = if let Some((base_w, base_h)) = anim.floating_size {
            div()
                .w(px(base_w))
                .h(px(base_h))
                .px(px(12.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(icon_el)
                .child(label_el)
                .into_any_element()
        } else {
            div()
                .size_full()
                .px(px(12.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(icon_el)
                .child(label_el)
                .into_any_element()
        };

        styled
            .relative()
            .when(anim.offset_x.abs() > 1e-3, |this| {
                this.left(px(anim.offset_x))
            })
            .when(!is_floating, |this| this.h(px(self.card_height())))
            .rounded(px(radius))
            .when(!is_floating, |this| {
                this.hover(move |s| s.bg(hover_bg))
                    .active(move |s| s.bg(pressed_bg))
                    .cursor_pointer()
            })
            .flex()
            .items_center()
            .justify_center()
            .overflow_hidden()
            .children(self.render_active_under_glow(is_active, item.is_uac, false))
            .child(row_body)
            .child(self.render_window_indicator(is_active, item.is_uac, false))
            .children(render_landing_glow_overlay(anim.landing_glow, radius, pal))
            .when(!is_floating, |this| {
                this.on_hover(cx.listener(move |view, hovered, _, _| {
                    if *hovered {
                        if view.is_dragging() {
                            return;
                        }
                        let anchor = view.menu_anchor_for_slot_key(&hover_slot_key);
                        let target = view.build_preview_target(
                            hover_key.clone(),
                            std::slice::from_ref(&hover_window),
                            hover_pin.clone(),
                            hover_window.icon.as_ref(),
                            anchor,
                        );
                        crate::taskbar::preview::hover_enter(target);
                    } else {
                        crate::taskbar::preview::hover_leave(&hover_key);
                    }
                }))
                .on_mouse_up(
                    MouseButton::Right,
                    cx.listener(move |view, ev: &MouseUpEvent, _, cx| {
                        cx.stop_propagation();
                        // Keep any open hover preview alive until `glass_menu` rasterizes and
                        // hands off atomically so `GlassPlate` morphs straight from preview -> menu.
                        view.open_track_menu(
                            menu_pin.clone(),
                            std::slice::from_ref(&menu_window),
                            Some(&slot_key),
                            ev.position,
                            cx,
                        );
                    }),
                )
            })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_group_button(
        &self,
        group: &TaskAppGroup,
        pinned: Option<PinnedAppConfig>,
        slot_key: SlotKey,
        anim: SlotAnim,
        wave: Option<WaveSlotBox>,
        wave_paints: Option<&mut Vec<WaveIconPaint>>,
        wave_indicators: Option<&mut Vec<WaveIndicatorPaint>>,
        wave_badges: Option<&mut Vec<WaveBadgePaint>>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let is_multi = group.windows.len() > 1;
        let win_count = group.windows.len();
        let is_active = group.is_active;
        let menu_windows = group.windows.clone();
        let menu_pin = pinned;
        let hover_windows = group.windows.clone();
        let hover_pin = menu_pin.clone();
        let hover_icon = group.icon.clone();
        let hover_slot_key = slot_key.clone();
        let hover_key = format!("grp:{}", group.app_key);

        let pal = self.ui_palette();
        let mut painted_in_canvas = false;
        if let (Some(wb), Some(paints)) = (wave, wave_paints) {
            if let Some(image) = &group.icon {
                paints.push(WaveIconPaint {
                    image: image.clone(),
                    abs_center_x: wb.abs_center_x,
                    abs_bottom_y: wb.abs_bottom_y,
                    size_log: wb.icon_size,
                });
                painted_in_canvas = true;
            }
        }
        let non_wave_icon_sz = COMPACT_APP_ICON_SIZE * self.icon_press_scale_for_slot(&slot_key);
        let icon_el: Option<AnyElement> = if painted_in_canvas {
            None
        } else {
            let sz = wave.map_or(non_wave_icon_sz, |wb| wb.icon_size);
            Some(self.render_app_icon(&group.icon, &group.label, sz))
        };
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        group.app_key.hash(&mut hasher);
        let group_elem_id = hasher.finish() as usize;

        let side = self.card_height();
        let is_floating = anim.floating_size.is_some();
        let radius = self.card_radius();
        let base = div().id(("app-group", group_elem_id));
        let mut btn = if group.has_uac {
            base.bg(rgba(pal.uac_urgent_bg))
                .border_1()
                .border_color(rgba(pal.uac_urgent_border))
        } else {
            // Merged (`TrackMode::Group`) icons sit directly on the liquid glass bar with no
            // outer card box fill; running/active state is conveyed by the bottom dot/pill + glow.
            base.bg(gpui::transparent_black())
        };
        if let Some(wb) = wave {
            btn = btn
                .absolute()
                .left(px(wb.left_rel))
                .top(px(wb.hit_top))
                .w(px(wb.slot_w))
                .h(px(wb.hit_h));
        } else {
            btn = btn
                .relative()
                .when(anim.offset_x.abs() > 1e-3, |this| {
                    this.left(px(anim.offset_x))
                })
                .when_else(
                    is_floating,
                    |this| this.size_full(),
                    |this| this.w(px(side)).h(px(side)).flex_shrink_0(),
                );
        }
        let mut indicator_in_canvas = false;
        if let (Some(wb), Some(indicators)) = (wave, wave_indicators) {
            let (width_log, height_log, color, glow_color) = if group.has_uac {
                (
                    16.0,
                    2.5,
                    pal.indicator_uac,
                    Some(pal.indicator_uac_glow),
                )
            } else if is_active {
                (
                    16.0,
                    2.5,
                    pal.indicator_active,
                    Some(pal.indicator_active_glow),
                )
            } else {
                (4.0, 4.0, pal.indicator_open, None)
            };
            indicators.push(WaveIndicatorPaint {
                abs_center_x: wb.abs_center_x,
                abs_bottom_y: wb.indicator_bottom_y,
                width_log,
                height_log,
                color,
                glow_color,
            });
            indicator_in_canvas = true;
        }
        btn = btn
            .rounded(px(radius))
            .when(!is_floating, |this| this.cursor_pointer())
            .flex()
            .items_center()
            .justify_center()
            .children(self.render_active_under_glow(is_active, group.has_uac, true))
            .children(icon_el)
            .when(!indicator_in_canvas, |this| {
                this.child(self.render_window_indicator(is_active, group.has_uac, true))
            })
            .children(render_landing_glow_overlay(anim.landing_glow, radius, pal))
            .when(!is_floating, |this| {
                this.on_hover(cx.listener(move |view, hovered, _, _| {
                    if *hovered {
                        if view.is_dragging() {
                            return;
                        }
                        let anchor = view.menu_anchor_for_slot_key(&hover_slot_key);
                        let target = view.build_preview_target(
                            hover_key.clone(),
                            &hover_windows,
                            hover_pin.clone(),
                            hover_icon.as_ref(),
                            anchor,
                        );
                        crate::taskbar::preview::hover_enter(target);
                    } else {
                        crate::taskbar::preview::hover_leave(&hover_key);
                    }
                }))
                .on_mouse_up(
                    MouseButton::Right,
                    cx.listener(move |view, ev: &MouseUpEvent, _, cx| {
                        cx.stop_propagation();
                        hover_tip::hide_now();
                        // Keep any open hover preview alive until `glass_menu` rasterizes and
                        // hands off atomically so `GlassPlate` morphs straight from preview -> menu.
                        view.open_track_menu(
                            menu_pin.clone(),
                            &menu_windows,
                            Some(&slot_key),
                            ev.position,
                            cx,
                        );
                    }),
                )
            });

        if is_multi {
            let scale = self.scale_factor.max(1.0);
            if let Some(badge) = cached_count_badge(win_count, scale) {
                if let (Some(wb), Some(badges)) = (wave, wave_badges) {
                    badges.push(WaveBadgePaint {
                        badge,
                        icon_center_x: wb.abs_center_x,
                        icon_bottom_y: wb.abs_bottom_y,
                        icon_size_log: wb.icon_size,
                    });
                } else {
                    let w_log = badge.width_px as f32 / scale;
                    let h_log = badge.height_px as f32 / scale;
                    let icon_right = (side + non_wave_icon_sz) * 0.5;
                    let icon_top = (side - non_wave_icon_sz) * 0.5;
                    let left = (icon_right + 5.0 - w_log).min(side - w_log);
                    let top = (icon_top - 4.0).max(0.0);
                    btn = btn.child(
                        div()
                            .absolute()
                            .left(px(left))
                            .top(px(top))
                            .w(px(w_log))
                            .h(px(h_log))
                            .rounded(px(BADGE_RADIUS_DP))
                            .bg(rgba(BADGE_BG))
                            .child(img(badge.glyph).w(px(w_log)).h(px(h_log))),
                    );
                }
            }
        }

        btn
    }
}

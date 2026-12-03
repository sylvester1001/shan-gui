//! System buttons and the unified pinned/running app track.

use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

use gpui::{
    AnyElement, BoxShadow, Context, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    MouseUpEvent, ParentElement, Pixels, Point, RenderImage, SharedString,
    StatefulInteractiveElement, Styled, div, img, point, prelude::FluentBuilder, px, rgba,
};

use super::{IslandUiView, SlotAction, SlotKey, SlotPress, typography::Typography};
use crate::{
    config::{InactiveCardStyle, PinnedAppConfig},
    taskbar::{
        hover_tip,
        menu::{AppContextMenu, ContextMenuKind, request_app_context_menu},
        pinned::{PinnedAction, PinnedItem, execute_pinned_action},
        pins::{
            TrackMode, VisualSlot, can_launch, launch_config_from_windows,
            merge_pinned_and_running, reconcile, track_summary,
        },
        tasks::{
            TaskAppGroup, TaskWindowItem, bundled_icon, group_windows_by_app, load_picture,
            search_icon_png,
        },
    },
};

impl IslandUiView {
    pub(super) fn start_logo(&self) -> impl IntoElement {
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

    pub(super) fn render_pinned_button(
        &self,
        item: &PinnedItem,
        slot_key: Option<SlotKey>,
        gesture: bool,
        grabbed: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pal = self.ui_palette();
        let hover_bg: Hsla = rgba(pal.icon_hover_bg).into();
        let active_bg: Hsla = rgba(pal.icon_pressed_bg).into();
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
                    if let Some(path) = search_icon_png(
                        self.search_open,
                        self.resolved_glass_theme().uses_dark_ink(),
                    ) {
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
                    .text_color(rgba(pal.text_primary))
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
                if *hovered {
                    crate::taskbar::preview::hide_now();
                }
                hover_tip::set_hovered(*hovered, &tip_label, view.bar_top_phys);
            }))
            .when(grabbed, |this| {
                this.border_1()
                    .border_color(rgba(pal.pill_grab_border))
            });
        let button = if gesture {
            button
        } else {
            let action = action.clone();
            button.on_click(cx.listener(move |_, _, _, _| {
                hover_tip::hide_now();
                execute_pinned_action(&action);
            }))
        };

        // System buttons keep bubbling right-click to the bar menu. App pins do not.
        if let PinnedAction::LaunchPin(app) = menu_action {
            button
                .on_mouse_up(
                    MouseButton::Right,
                    cx.listener(move |view, ev: &MouseUpEvent, _, cx| {
                        cx.stop_propagation();
                        hover_tip::hide_now();
                        view.open_track_menu(Some(app.clone()), &[], slot_key.as_ref(), ev.position);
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
        let mode = if compact_icons {
            TrackMode::Group
        } else {
            TrackMode::Separate
        };
        if self
            .drag
            .as_ref()
            .is_some_and(|drag| drag.dragging && drag.mode != mode)
        {
            if let Some(drag) = self.drag.take() {
                self.track_order = drag.snapshot;
            }
        }

        let pin_configs = self.pin_configs();
        let groups = group_windows_by_app(&self.windows);
        let merged = merge_pinned_and_running(&pin_configs, &groups);
        let roster: Vec<_> = merged
            .iter()
            .map(|entry| super::ProgramRef {
                key: entry.key.clone(),
                app_key: entry
                    .windows
                    .first()
                    .map(|window| window.app_key.clone())
                    .unwrap_or_default(),
                pinned: entry.pinned.is_some(),
                hwnds: entry.windows.iter().map(|window| window.hwnd_raw).collect(),
            })
            .collect();
        let visual = reconcile(&mut self.track_order, &roster, mode);
        let summary = track_summary_from_slots(&visual);
        if self.drag.as_ref().is_none_or(|drag| !drag.dragging)
            && summary != self.last_track_summary
        {
            log::debug!(
                "[pins] track {summary} (restart baseline {})",
                track_summary(&merged)
            );
            self.last_track_summary = summary;
        }

        let grabbed = self
            .drag
            .as_ref()
            .filter(|drag| drag.dragging && !drag.outside)
            .map(|drag| drag.index);
        let mut presses = Vec::with_capacity(visual.len());
        let mut keys = Vec::with_capacity(visual.len());
        let mut els = Vec::with_capacity(visual.len());
        for (index, slot) in visual.iter().enumerate() {
            let key = slot_key(slot);
            let entry = merged.iter().find(|entry| entry.key == key);
            let pinned = entry.and_then(|entry| entry.pinned.clone());
            let windows = entry.map(|entry| entry.windows.clone()).unwrap_or_default();
            let is_grabbed = grabbed == Some(index);
            match slot {
                VisualSlot::Group { .. } | VisualSlot::Placeholder { .. } => {
                    if windows.is_empty() {
                        let Some(app) = pinned.clone() else {
                            continue;
                        };
                        let stable_key = SlotKey::Pin(app.id.clone());
                        presses.push(SlotPress {
                            action: SlotAction::Launch(app.clone()),
                            persist_pins: true,
                        });
                        keys.push(stable_key.clone());
                        let item = self.pin_item(&app.id).unwrap_or_else(|| PinnedItem {
                            id: format!("pin-{}", app.id),
                            label: app.name.clone(),
                            action: PinnedAction::LaunchPin(app),
                            icon: None,
                        });
                        els.push(self.render_pinned_button(
                            &item,
                            Some(stable_key),
                            true,
                            is_grabbed,
                            cx,
                        ));
                    } else {
                        let Some(group) = group_with_pin_icon(self, &windows, pinned.as_ref())
                        else {
                            continue;
                        };
                        let stable_key = SlotKey::Group(key.to_string());
                        presses.push(group_press(&group, key, pinned.clone()));
                        keys.push(stable_key.clone());
                        els.push(
                            self.render_group_button(&group, pinned, stable_key, is_grabbed, cx)
                                .into_any_element(),
                        );
                    }
                }
                VisualSlot::Window { hwnd, .. } => {
                    let Some(mut window) = self
                        .windows
                        .iter()
                        .find(|window| window.hwnd_raw == *hwnd)
                        .cloned()
                    else {
                        continue;
                    };
                    if window.icon.is_none() {
                        if let Some(app) = &pinned {
                            window.icon = self.pin_item(&app.id).and_then(|item| item.icon);
                        }
                    }
                    let stable_key = SlotKey::Window(*hwnd);
                    presses.push(SlotPress {
                        action: SlotAction::Activate(*hwnd),
                        persist_pins: false,
                    });
                    keys.push(stable_key.clone());
                    els.push(
                        self.render_window_button(
                            &window, pinned, stable_key, centered, idle_style, typo, is_grabbed, cx,
                        )
                        .into_any_element(),
                    );
                }
            }
        }
        self.slot_presses = presses;
        self.slot_keys = keys;
        els
    }

    pub(super) fn pin_configs(&self) -> Vec<PinnedAppConfig> {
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

    fn open_track_menu(
        &self,
        pinned: Option<PinnedAppConfig>,
        windows: &[TaskWindowItem],
        slot_key: Option<&SlotKey>,
        at: Point<Pixels>,
    ) {
        crate::taskbar::menu::diag::ui_heartbeat(crate::taskbar::menu::diag::UI_PHASE_INPUT);
        let (anchor, anchor_summary) = self.menu_anchor_for_click(slot_key, at);
        crate::taskbar::menu::diag::trace("ui", || {
            let label = windows
                .first()
                .map(|w| w.title.as_str())
                .or_else(|| pinned.as_ref().map(|p| p.name.as_str()))
                .unwrap_or("");
            format!(
                "tab rclick pos=({:.1},{:.1}) pinned={} wins={} {anchor_summary} label={label:?}",
                f32::from(at.x),
                f32::from(at.y),
                pinned.is_some(),
                windows.len(),
            )
        });
        let launch = match &pinned {
            Some(app) if can_launch(app) => Some(app.clone()),
            Some(_) => None,
            None => launch_config_from_windows(windows),
        };
        let aumid = windows
            .first()
            .and_then(|w| w.aumid.clone())
            .or_else(|| pinned.as_ref().and_then(|p| p.aumid.clone()))
            .or_else(|| launch.as_ref().and_then(|l| l.aumid.clone()));
        let exe_path = windows
            .first()
            .and_then(|w| w.exe_path.clone())
            .or_else(|| pinned.as_ref().and_then(|p| p.exe_path.clone()))
            .or_else(|| launch.as_ref().and_then(|l| l.exe_path.clone()));
        let app_name = pinned
            .as_ref()
            .map(|p| p.name.clone())
            .or_else(|| launch.as_ref().map(|l| l.name.clone()))
            .unwrap_or_else(|| "打开新窗口".to_string());
        let app_icon = windows
            .first()
            .and_then(|w| w.icon.as_ref())
            .and_then(crate::taskbar::preview::icon_from_render_image)
            .or_else(|| {
                pinned
                    .as_ref()
                    .and_then(|p| self.pin_item(&p.id))
                    .and_then(|item| item.icon)
                    .as_ref()
                    .and_then(crate::taskbar::preview::icon_from_render_image)
            });
        request_app_context_menu(
            AppContextMenu {
                config_path: self.config_watcher.config_path(),
                config: self.config_watcher.config().clone(),
                pinned_id: pinned.map(|app| app.id),
                launch,
                windows: windows
                    .iter()
                    .map(|window| (window.hwnd_raw, window.title.clone(), window.is_active))
                    .collect(),
                app_name,
                app_icon,
                aumid,
                exe_path,
                kind: ContextMenuKind::TaskbarApp,
            },
            anchor,
            self.menu_look(),
        );
        crate::taskbar::menu::diag::ui_heartbeat(crate::taskbar::menu::diag::UI_PHASE_IDLE);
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
    pub(super) fn render_active_under_glow(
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

    pub(super) fn render_window_indicator(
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
            (px(4.0), px(4.0), pal.indicator_open, None)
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
        div()
            .absolute()
            .bottom(px(2.0))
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
        grabbed: bool,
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
            .children(self.render_active_under_glow(is_active, item.is_uac, false))
            .child(icon_el)
            .child({
                let label_wrap = div().flex_1().min_w_0();
                let label_wrap =
                    if self.resolved_glass_theme() == crate::theme::GlassThemeKind::Clear {
                        label_wrap
                    } else {
                        label_wrap.overflow_hidden()
                    };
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
            })
            .child(self.render_window_indicator(is_active, item.is_uac, false))
            .when(grabbed, |this| {
                this.border_2()
                    .border_color(rgba(pal.pill_grab_border))
            })
            .on_hover(cx.listener(move |view, hovered, _, _| {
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
                    );
                }),
            )
    }

    pub(super) fn render_group_button(
        &self,
        group: &TaskAppGroup,
        pinned: Option<PinnedAppConfig>,
        slot_key: SlotKey,
        grabbed: bool,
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
        let hover_bg: Hsla = rgba(if is_active {
            pal.icon_active_hover_bg
        } else {
            pal.icon_hover_bg
        })
        .into();
        let pressed_bg: Hsla = rgba(pal.icon_pressed_bg).into();
        let active_bg: Hsla = rgba(pal.icon_active_bg).into();
        let icon_el = self.render_app_icon(&group.icon, &group.label, 24.0);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        group.app_key.hash(&mut hasher);
        let group_elem_id = hasher.finish() as usize;

        let side = self.card_height();
        let base = div().id(("app-group", group_elem_id));
        let mut btn = if group.has_uac {
            base.bg(rgba(pal.uac_urgent_bg))
                .border_1()
                .border_color(rgba(pal.uac_urgent_border))
        } else if is_active {
            base.bg(active_bg)
                .border_1()
                .border_color(gpui::transparent_black())
        } else {
            base.bg(gpui::transparent_black())
                .border_1()
                .border_color(gpui::transparent_black())
        }
        .relative()
        .w(px(side))
        .h(px(side))
        .rounded(px(self.card_radius()))
        .overflow_hidden()
        .hover(move |s| s.bg(hover_bg))
        .active(move |s| s.bg(pressed_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .children(self.render_active_under_glow(is_active, group.has_uac, true))
        .child(icon_el)
        .child(self.render_window_indicator(is_active, group.has_uac, true))
        .on_hover(cx.listener(move |view, hovered, _, _| {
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
        .when(grabbed, |this| {
            this.border_2()
                .border_color(rgba(pal.pill_grab_border))
        })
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
                );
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
                    .bg(rgba(pal.badge_bg))
                    .border_1()
                    .border_color(rgba(pal.badge_border))
                    .text_color(rgba(pal.badge_text))
                    .text_size(px(9.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!("{win_count}")),
            );
        }

        btn
    }
}

fn slot_key(slot: &VisualSlot) -> &str {
    match slot {
        VisualSlot::Group { key }
        | VisualSlot::Placeholder { key }
        | VisualSlot::Window { key, .. } => key,
    }
}

fn track_summary_from_slots(slots: &[VisualSlot]) -> String {
    if slots.is_empty() {
        return "(empty)".to_string();
    }
    slots
        .iter()
        .map(|slot| match slot {
            VisualSlot::Group { key } => format!("{key}:group"),
            VisualSlot::Placeholder { key } => format!("{key}:hold"),
            VisualSlot::Window {
                key,
                hwnd,
                on_anchor,
            } => format!("{key}#{hwnd}:{}", if *on_anchor { "pin" } else { "win" }),
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

fn group_press(group: &TaskAppGroup, _slot_key: &str, pinned: Option<PinnedAppConfig>) -> SlotPress {
    let action = if group.windows.len() <= 1 {
        SlotAction::Activate(group.windows[0].hwnd_raw)
    } else {
        SlotAction::Preview {
            key: format!("grp:{}", group.app_key),
            windows: group.windows.clone(),
            pinned,
            fallback_icon: group.icon.clone(),
        }
    };
    SlotPress {
        action,
        persist_pins: true,
    }
}

fn group_with_pin_icon(
    view: &IslandUiView,
    windows: &[TaskWindowItem],
    pinned: Option<&PinnedAppConfig>,
) -> Option<TaskAppGroup> {
    let mut group = group_for_windows(windows)?;
    if group.icon.is_none() {
        if let Some(app) = pinned {
            group.icon = view.pin_item(&app.id).and_then(|item| item.icon);
        }
    }
    Some(group)
}

fn group_for_windows(windows: &[TaskWindowItem]) -> Option<TaskAppGroup> {
    group_windows_by_app(windows).into_iter().next()
}

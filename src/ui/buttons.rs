//! System buttons and the unified pinned/running app track.

use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    AnyElement, BoxShadow, Context, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    MouseUpEvent, ParentElement, Pixels, Point, RenderImage, SharedString,
    StatefulInteractiveElement, Styled, div, img, linear_color_stop, linear_gradient, point,
    prelude::FluentBuilder, px, rgba,
};

use super::{
    IslandUiView, SlotAction, SlotKey, SlotPress,
    drag_motion::FloatingVisual,
    palette::UiPalette,
    typography::Typography,
};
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

/// Output of [`IslandUiView::render_app_track`]: in-flow track elements,
/// per-child applied horizontal FLIP offsets (subtracted in `on_children_prepainted`
/// so `slot_bounds` always stores exact resting layout positions), and the optional
/// top-level floating dragged/settling card overlay.
pub(super) struct RenderedTrack {
    pub items: Vec<AnyElement>,
    pub applied_offsets: Vec<f32>,
    pub floating_overlay: Option<AnyElement>,
}

#[derive(Clone, Copy, Default)]
struct SlotAnim {
    /// Horizontal FLIP slide offset for neighbors (0.0 when settled or floating).
    offset_x: f32,
    /// Brief landing luminescence intensity `[0.0, 1.0]` for in-flow landed slots.
    landing_glow: f32,
    /// When `Some((w, h))`, renders at exact constant resting dimensions inside the
    /// floating drag shell (disables hover/active flicker and keeps label width fixed).
    floating_size: Option<(f32, f32)>,
}

fn scale_rgba_alpha(hex: u32, factor: f32) -> u32 {
    let a = ((hex & 0xff) as f32 * factor.clamp(0.0, 1.0)).round() as u32;
    (hex & 0xffff_ff00) | (a & 0xff)
}

fn render_landing_glow_overlay(glow: f32, radius: f32, pal: UiPalette) -> Option<AnyElement> {
    if glow <= 0.005 {
        return None;
    }
    let sheen = rgba(scale_rgba_alpha(pal.drag_land_sheen, glow));
    let transparent = rgba(pal.drag_land_sheen & 0xffff_ff00);
    Some(
        div()
            .absolute()
            .inset_0()
            .rounded(px(radius))
            .bg(linear_gradient(
                180.0,
                linear_color_stop(sheen, 0.0),
                linear_color_stop(transparent, 0.75),
            ))
            .into_any_element(),
    )
}

fn render_floating_drag_shell(
    vis: FloatingVisual,
    radius: f32,
    pal: UiPalette,
    content: AnyElement,
) -> AnyElement {
    let lift_norm = vis.lift.clamp(0.0, 1.0);
    let corner = radius + 1.0 * lift_norm;
    let sheen_top = rgba(scale_rgba_alpha(pal.drag_sheen_top, lift_norm));
    let sheen_bottom = rgba(scale_rgba_alpha(pal.drag_sheen_bottom, lift_norm));

    // Borderless, shadow-free airy lift: GPUI BoxShadow paints behind translucent fills
    // and would darken Clear glass cards into opaque black pills. Instead, lifting catches
    // a soft top-lit crystal sheen while expanding smoothly around the steady inner content.
    div()
        .absolute()
        .left(px(vis.left))
        .top(px(vis.top))
        .w(px(vis.width))
        .h(px(vis.height))
        .rounded(px(corner))
        .overflow_hidden()
        .flex()
        .items_center()
        .justify_center()
        .child(content)
        .when(lift_norm > 0.01, |this| {
            this.child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(corner))
                    .bg(linear_gradient(
                        180.0,
                        linear_color_stop(sheen_top, 0.0),
                        linear_color_stop(sheen_bottom, 0.72),
                    )),
            )
        })
        .children(render_landing_glow_overlay(vis.landing_glow, corner, pal))
        .into_any_element()
}

fn render_drag_spacer(is_square: bool, centered: bool, card_height: f32) -> AnyElement {
    let base = if is_square {
        div().w(px(card_height)).flex_shrink_0()
    } else if centered {
        div().w(px(164.0)).min_w(px(88.0)).flex_shrink()
    } else {
        div().min_w(px(96.0)).max_w(px(200.0)).flex_1()
    };
    base.h(px(card_height)).into_any_element()
}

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
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.render_pinned_button_anim(item, slot_key, gesture, SlotAnim::default(), cx)
    }

    fn render_pinned_button_anim(
        &self,
        item: &PinnedItem,
        slot_key: Option<SlotKey>,
        gesture: bool,
        anim: SlotAnim,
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
        let is_floating = anim.floating_size.is_some();
        let radius = self.card_radius();
        let button = div()
            .id(elem_id)
            .relative()
            .when(anim.offset_x.abs() > 1e-3, |this| {
                this.left(px(anim.offset_x))
            })
            .when_else(
                is_floating,
                |this| this.size_full(),
                |this| this.w(px(side)).h(px(side)).flex_shrink_0(),
            )
            .rounded(px(radius))
            .when(!is_floating, |this| {
                this.hover(move |s| s.bg(hover_bg))
                    .active(move |s| s.bg(active_bg))
                    .cursor_pointer()
            })
            .flex()
            .items_center()
            .justify_center()
            .child(icon_el)
            .children(render_landing_glow_overlay(anim.landing_glow, radius, pal));

        if is_floating {
            return button.into_any_element();
        }

        let button = button.on_hover(cx.listener(move |view, hovered, _, _| {
            if *hovered {
                if view.is_dragging() {
                    return;
                }
                crate::taskbar::preview::hide_now();
            }
            hover_tip::set_hovered(*hovered, &tip_label, view.bar_top_phys);
        }));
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
        task_gap_px: f32,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> RenderedTrack {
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
            self.drag_motion.clear();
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

        enum ResolvedSlot {
            Pin {
                stable_key: SlotKey,
                press: SlotPress,
                item: PinnedItem,
            },
            Group {
                stable_key: SlotKey,
                press: SlotPress,
                group: TaskAppGroup,
                pinned: Option<PinnedAppConfig>,
            },
            Window {
                stable_key: SlotKey,
                press: SlotPress,
                window: TaskWindowItem,
                pinned: Option<PinnedAppConfig>,
            },
        }

        let mut resolved = Vec::with_capacity(visual.len());
        for slot in &visual {
            let key = slot_key(slot);
            let entry = merged.iter().find(|entry| entry.key == key);
            let pinned = entry.and_then(|entry| entry.pinned.clone());
            let windows = entry.map(|entry| entry.windows.clone()).unwrap_or_default();
            match slot {
                VisualSlot::Group { .. } | VisualSlot::Placeholder { .. } => {
                    if windows.is_empty() {
                        let Some(app) = pinned.clone() else {
                            continue;
                        };
                        let stable_key = SlotKey::Pin(app.id.clone());
                        let item = self.pin_item(&app.id).unwrap_or_else(|| PinnedItem {
                            id: format!("pin-{}", app.id),
                            label: app.name.clone(),
                            action: PinnedAction::LaunchPin(app.clone()),
                            icon: None,
                        });
                        resolved.push(ResolvedSlot::Pin {
                            stable_key,
                            press: SlotPress {
                                action: SlotAction::Launch(app),
                                persist_pins: true,
                            },
                            item,
                        });
                    } else {
                        let Some(group) = group_with_pin_icon(self, &windows, pinned.as_ref())
                        else {
                            continue;
                        };
                        let stable_key = SlotKey::Group(key.to_string());
                        let press = group_press(&group, key, pinned.clone());
                        resolved.push(ResolvedSlot::Group {
                            stable_key,
                            press,
                            group,
                            pinned,
                        });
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
                    resolved.push(ResolvedSlot::Window {
                        stable_key,
                        press: SlotPress {
                            action: SlotAction::Activate(*hwnd),
                            persist_pins: false,
                        },
                        window,
                        pinned,
                    });
                }
            }
        }

        let keys: Vec<SlotKey> = resolved
            .iter()
            .map(|slot| match slot {
                ResolvedSlot::Pin { stable_key, .. }
                | ResolvedSlot::Group { stable_key, .. }
                | ResolvedSlot::Window { stable_key, .. } => stable_key.clone(),
            })
            .collect();

        // Sync resting slot positions and compute zero-latency C1 FLIP offsets on any order change.
        if self.drag_motion.floating_key().is_some()
            || self.drag_motion.is_animating(now, self.scale_factor)
        {
            if let Some(predicted_x) = self.drag_motion.apply_order_change(now, &keys, task_gap_px)
            {
                if let Some(floating_key) = self.drag_motion.floating_key().cloned() {
                    if let Ok(slots) = self.slot_bounds.lock() {
                        if let Some(s) = slots.iter().find(|s| s.key == floating_key) {
                            let target_x = if slots.len() == keys.len()
                                && slots
                                    .iter()
                                    .zip(keys.iter())
                                    .all(|(sl, k)| &sl.key == k)
                            {
                                f32::from(s.bounds.origin.x)
                            } else {
                                predicted_x
                            };
                            self.drag_motion.update_settle_target(
                                now,
                                target_x,
                                f32::from(s.bounds.origin.y),
                                f32::from(s.bounds.size.width),
                            );
                        }
                    }
                }
            }
        } else if let Ok(slots) = self.slot_bounds.lock() {
            let resting = slots
                .iter()
                .map(|s| {
                    (
                        s.key.clone(),
                        f32::from(s.bounds.origin.x),
                        f32::from(s.bounds.size.width),
                    )
                })
                .collect();
            self.drag_motion.sync_resting_snapshot(resting);
        }

        let pal = self.ui_palette();
        let card_height = self.card_height();
        let card_radius = self.card_radius();
        let floating_key = self.drag_motion.floating_key().cloned();
        let floating_vis = self.drag_motion.floating_visual(now);

        let mut presses = Vec::with_capacity(resolved.len());
        let mut items = Vec::with_capacity(resolved.len());
        let mut applied_offsets = Vec::with_capacity(resolved.len());
        let mut floating_overlay = None;

        for slot in resolved {
            match slot {
                ResolvedSlot::Pin {
                    stable_key,
                    press,
                    item,
                } => {
                    presses.push(press);
                    if floating_key.as_ref() == Some(&stable_key) {
                        if let Some(vis) = floating_vis {
                            items.push(render_drag_spacer(true, centered, card_height));
                            applied_offsets.push(0.0);
                            let card = self.render_pinned_button_anim(
                                &item,
                                Some(stable_key),
                                true,
                                SlotAnim {
                                    floating_size: Some((vis.base_width, vis.base_height)),
                                    ..SlotAnim::default()
                                },
                                cx,
                            );
                            floating_overlay =
                                Some(render_floating_drag_shell(vis, card_radius, pal, card));
                            continue;
                        }
                    }
                    let offset_x = self.drag_motion.neighbor_offset(&stable_key, now);
                    let landing_glow = self.drag_motion.landing_glow_for(&stable_key, now);
                    applied_offsets.push(offset_x);
                    items.push(self.render_pinned_button_anim(
                        &item,
                        Some(stable_key),
                        true,
                        SlotAnim {
                            offset_x,
                            landing_glow,
                            floating_size: None,
                        },
                        cx,
                    ));
                }
                ResolvedSlot::Group {
                    stable_key,
                    press,
                    group,
                    pinned,
                } => {
                    presses.push(press);
                    if floating_key.as_ref() == Some(&stable_key) {
                        if let Some(vis) = floating_vis {
                            items.push(render_drag_spacer(true, centered, card_height));
                            applied_offsets.push(0.0);
                            let card = self
                                .render_group_button(
                                    &group,
                                    pinned,
                                    stable_key,
                                    SlotAnim {
                                        floating_size: Some((vis.base_width, vis.base_height)),
                                        ..SlotAnim::default()
                                    },
                                    cx,
                                )
                                .into_any_element();
                            floating_overlay =
                                Some(render_floating_drag_shell(vis, card_radius, pal, card));
                            continue;
                        }
                    }
                    let offset_x = self.drag_motion.neighbor_offset(&stable_key, now);
                    let landing_glow = self.drag_motion.landing_glow_for(&stable_key, now);
                    applied_offsets.push(offset_x);
                    items.push(
                        self.render_group_button(
                            &group,
                            pinned,
                            stable_key,
                            SlotAnim {
                                offset_x,
                                landing_glow,
                                floating_size: None,
                            },
                            cx,
                        )
                        .into_any_element(),
                    );
                }
                ResolvedSlot::Window {
                    stable_key,
                    press,
                    window,
                    pinned,
                } => {
                    presses.push(press);
                    if floating_key.as_ref() == Some(&stable_key) {
                        if let Some(vis) = floating_vis {
                            items.push(render_drag_spacer(false, centered, card_height));
                            applied_offsets.push(0.0);
                            let card = self
                                .render_window_button(
                                    &window,
                                    pinned,
                                    stable_key,
                                    centered,
                                    idle_style,
                                    typo,
                                    SlotAnim {
                                        floating_size: Some((vis.base_width, vis.base_height)),
                                        ..SlotAnim::default()
                                    },
                                    cx,
                                )
                                .into_any_element();
                            floating_overlay =
                                Some(render_floating_drag_shell(vis, card_radius, pal, card));
                            continue;
                        }
                    }
                    let offset_x = self.drag_motion.neighbor_offset(&stable_key, now);
                    let landing_glow = self.drag_motion.landing_glow_for(&stable_key, now);
                    applied_offsets.push(offset_x);
                    items.push(
                        self.render_window_button(
                            &window,
                            pinned,
                            stable_key,
                            centered,
                            idle_style,
                            typo,
                            SlotAnim {
                                offset_x,
                                landing_glow,
                                floating_size: None,
                            },
                            cx,
                        )
                        .into_any_element(),
                    );
                }
            }
        }
        self.slot_presses = presses;
        self.slot_keys = keys;
        RenderedTrack {
            items,
            applied_offsets,
            floating_overlay,
        }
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
    fn render_window_button(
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
        } else if centered {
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

        let radius = self.card_radius();
        let label_el = {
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
                .gap(px(9.0))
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
                .gap(px(9.0))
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
                        );
                    }),
                )
            })
    }

    fn render_group_button(
        &self,
        group: &TaskAppGroup,
        pinned: Option<PinnedAppConfig>,
        slot_key: SlotKey,
        anim: SlotAnim,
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
        let is_floating = anim.floating_size.is_some();
        let radius = self.card_radius();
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
        .when(anim.offset_x.abs() > 1e-3, |this| {
            this.left(px(anim.offset_x))
        })
        .when_else(
            is_floating,
            |this| this.size_full(),
            |this| this.w(px(side)).h(px(side)).flex_shrink_0(),
        )
        .rounded(px(radius))
        .overflow_hidden()
        .when(!is_floating, |this| {
            this.hover(move |s| s.bg(hover_bg))
                .active(move |s| s.bg(pressed_bg))
                .cursor_pointer()
        })
        .flex()
        .items_center()
        .justify_center()
        .children(self.render_active_under_glow(is_active, group.has_uac, true))
        .child(icon_el)
        .child(self.render_window_indicator(is_active, group.has_uac, true))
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
                    );
                }),
            )
        });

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

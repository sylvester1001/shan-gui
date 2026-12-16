//! Unified pinned/running app track reconciliation, FLIP offset plumbing, and context menus.

mod cards;
mod drag_chrome;

pub(in crate::ui) use cards::{
    COMPACT_APP_ICON_SIZE, WaveBadgePaint, WaveIconPaint, WaveIndicatorPaint, WaveSlotBox,
    adaptive_task_card_width, compact_pinned_icon_size,
};

use std::time::Instant;

use gpui::{AnyElement, Context, IntoElement, Pixels, Point};

use self::drag_chrome::{SlotAnim, render_drag_spacer, render_floating_drag_shell};
use super::{IslandUiView, ProgramRef, SlotAction, SlotKey, SlotPress, typography::Typography};
use crate::{
    config::{InactiveCardStyle, PinnedAppConfig},
    taskbar::{
        menu::{AppContextMenu, ContextMenuKind, request_app_context_menu},
        pinned::{PinnedAction, PinnedItem},
        pins::{
            TrackMode, VisualSlot, can_launch, launch_config_from_windows,
            merge_pinned_and_running, reconcile, track_summary,
        },
        tasks::{TaskAppGroup, TaskWindowItem, group_windows_by_app},
    },
};

pub(in crate::ui) struct ResolvedAppTrack {
    slots: Vec<ResolvedSlot>,
    keys: Vec<SlotKey>,
}

impl ResolvedAppTrack {
    pub(in crate::ui) fn len(&self) -> usize {
        self.slots.len()
    }

    pub(in crate::ui) fn key_at(&self, index: usize) -> Option<&SlotKey> {
        self.keys.get(index)
    }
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

/// Output of [`IslandUiView::render_resolved_app_track`]: in-flow (or wave-positioned) track
/// elements, per-child applied horizontal FLIP offsets, optional floating dragged card overlay,
/// and optional wave icon paint commands & floating count badges.
pub(in crate::ui) struct RenderedTrack {
    pub items: Vec<AnyElement>,
    pub applied_offsets: Vec<f32>,
    pub floating_overlay: Option<AnyElement>,
    pub wave_badges: Vec<WaveBadgePaint>,
}

impl IslandUiView {
    pub(in crate::ui) fn resolve_app_track(&mut self, compact_icons: bool) -> ResolvedAppTrack {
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
            .map(|entry| ProgramRef {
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

        ResolvedAppTrack {
            slots: resolved,
            keys,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::ui) fn render_resolved_app_track(
        &mut self,
        resolved_track: ResolvedAppTrack,
        compact_icons: bool,
        centered: bool,
        idle_style: InactiveCardStyle,
        typo: &Typography,
        task_gap_px: f32,
        now: Instant,
        wave_boxes: Option<&[WaveSlotBox]>,
        mut wave_paints: Option<&mut Vec<WaveIconPaint>>,
        mut wave_indicators: Option<&mut Vec<WaveIndicatorPaint>>,
        cx: &mut Context<Self>,
    ) -> RenderedTrack {
        let ResolvedAppTrack {
            slots: resolved,
            keys,
        } = resolved_track;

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
        let mut wave_badges = Vec::new();
        let mut floating_overlay = None;

        for (idx, slot) in resolved.into_iter().enumerate() {
            let wave_box = wave_boxes.and_then(|boxes| boxes.get(idx).copied());
            match slot {
                ResolvedSlot::Pin {
                    stable_key,
                    press,
                    item,
                } => {
                    presses.push(press);
                    if wave_box.is_none() && floating_key.as_ref() == Some(&stable_key) {
                        if let Some(vis) = floating_vis {
                            items.push(render_drag_spacer(vis.base_width, true, card_height));
                            applied_offsets.push(0.0);
                            let card = self.render_pinned_button_anim(
                                &item,
                                Some(stable_key),
                                true,
                                compact_icons,
                                SlotAnim {
                                    floating_size: Some((vis.base_width, vis.base_height)),
                                    ..SlotAnim::default()
                                },
                                None,
                                None,
                                cx,
                            );
                            floating_overlay =
                                Some(render_floating_drag_shell(vis, card_radius, pal, card));
                            continue;
                        }
                    }
                    let offset_x = if wave_box.is_some() {
                        0.0
                    } else {
                        self.drag_motion.neighbor_offset(&stable_key, now)
                    };
                    let landing_glow = if wave_box.is_some() {
                        0.0
                    } else {
                        self.drag_motion.landing_glow_for(&stable_key, now)
                    };
                    applied_offsets.push(offset_x);
                    items.push(self.render_pinned_button_anim(
                        &item,
                        Some(stable_key),
                        true,
                        compact_icons,
                        SlotAnim {
                            offset_x,
                            landing_glow,
                            floating_size: None,
                        },
                        wave_box,
                        wave_paints.as_deref_mut(),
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
                    if wave_box.is_none() && floating_key.as_ref() == Some(&stable_key) {
                        if let Some(vis) = floating_vis {
                            items.push(render_drag_spacer(vis.base_width, true, card_height));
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
                                    None,
                                    None,
                                    None,
                                    None,
                                    cx,
                                )
                                .into_any_element();
                            floating_overlay =
                                Some(render_floating_drag_shell(vis, card_radius, pal, card));
                            continue;
                        }
                    }
                    let offset_x = if wave_box.is_some() {
                        0.0
                    } else {
                        self.drag_motion.neighbor_offset(&stable_key, now)
                    };
                    let landing_glow = if wave_box.is_some() {
                        0.0
                    } else {
                        self.drag_motion.landing_glow_for(&stable_key, now)
                    };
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
                            wave_box,
                            wave_paints.as_deref_mut(),
                            wave_indicators.as_deref_mut(),
                            wave_box.is_some().then_some(&mut wave_badges),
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
                            items.push(render_drag_spacer(vis.base_width, false, card_height));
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
            wave_badges,
        }
    }

    pub(in crate::ui) fn pin_configs(&self) -> Vec<PinnedAppConfig> {
        self.pinned
            .iter()
            .filter_map(|item| match &item.action {
                PinnedAction::LaunchPin(app) => Some(app.clone()),
                _ => None,
            })
            .collect()
    }

    pub(super) fn pin_item(&self, id: &str) -> Option<PinnedItem> {
        self.pinned.iter().find_map(|item| match &item.action {
            PinnedAction::LaunchPin(app) if app.id == id => Some(item.clone()),
            _ => None,
        })
    }

    pub(super) fn open_track_menu(
        &mut self,
        pinned: Option<PinnedAppConfig>,
        windows: &[TaskWindowItem],
        slot_key: Option<&SlotKey>,
        at: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        crate::diag::ui_heartbeat(crate::diag::UI_PHASE_INPUT);
        let (anchor, anchor_summary) = self.menu_anchor_for_click(slot_key, at);
        self.pin_wave_for_menu_slot(slot_key, f32::from(at.x), cx);
        crate::diag::trace("ui", || {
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
            .and_then(crate::taskbar::popup::icon_from_render_image)
            .or_else(|| {
                pinned
                    .as_ref()
                    .and_then(|p| self.pin_item(&p.id))
                    .and_then(|item| item.icon)
                    .as_ref()
                    .and_then(crate::taskbar::popup::icon_from_render_image)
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
        crate::diag::ui_heartbeat(crate::diag::UI_PHASE_IDLE);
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

fn group_press(
    group: &TaskAppGroup,
    _slot_key: &str,
    pinned: Option<PinnedAppConfig>,
) -> SlotPress {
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

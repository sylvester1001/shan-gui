//! Physical screen-space popup anchor resolution and hover preview target construction.

use std::sync::Arc;

use gpui::{Bounds, Pixels, Point, px};

use super::{IslandUiView, SlotKey};
use crate::{
    config::PinnedAppConfig,
    layout::PhysRect,
    taskbar::{
        menu::MenuAnchor,
        preview::{PreviewTarget, preview_windows_from_tasks},
        tasks::TaskWindowItem,
    },
};

#[derive(Clone, Debug)]
pub(super) struct SlotLayout {
    pub(super) key: SlotKey,
    pub(super) bounds: Bounds<Pixels>,
}

impl IslandUiView {
    pub(super) fn menu_anchor_for_slot_key(&self, slot_key: &SlotKey) -> MenuAnchor {
        if let Some(app_idx) = self.slot_keys.iter().position(|k| k == slot_key) {
            if let Some(settled) = self.settled_wave_anchor_for_app(app_idx) {
                return settled;
            }
        }
        let (ui_x, ui_y) = self.live_ui_origin_phys();
        let glass_top = ui_y + self.overflow_top_phys;
        let button = self
            .slot_bounds
            .lock()
            .ok()
            .and_then(|slots| {
                slots
                    .iter()
                    .find(|slot| &slot.key == slot_key)
                    .map(|slot| slot.bounds)
            })
            .map(|bounds| self.bounds_to_phys_at(bounds, ui_x, ui_y))
            .unwrap_or_else(|| self.fallback_button(ui_x, glass_top));
        MenuAnchor {
            button,
            bar_left: ui_x,
            bar_right: ui_x + self.bar_width_phys,
            bar_top: glass_top.min(button.top),
            scale: self.scale_factor.max(1.0),
        }
    }

    pub(super) fn build_preview_target(
        &self,
        key: String,
        windows: &[TaskWindowItem],
        pinned: Option<PinnedAppConfig>,
        fallback_icon: Option<&Arc<gpui::RenderImage>>,
        anchor: MenuAnchor,
    ) -> PreviewTarget {
        let launch = match &pinned {
            Some(app) if crate::taskbar::pins::can_launch(app) => Some(app.clone()),
            Some(_) => None,
            None => crate::taskbar::pins::launch_config_from_windows(windows),
        };
        PreviewTarget {
            key,
            anchor,
            look: self.menu_look(),
            windows: preview_windows_from_tasks(windows, fallback_icon),
            pinned,
            launch,
            config_path: self.config_watcher.config_path(),
            config: self.config_watcher.config().clone(),
        }
    }

    pub(super) fn menu_anchor_for_point(&self, at: Point<Pixels>) -> MenuAnchor {
        let (ui_x, ui_y) = self.live_ui_origin_phys();
        let glass_top = ui_y + self.overflow_top_phys;
        let scale = self.scale_factor.max(1.0);
        let x = ui_x + (f32::from(at.x) * scale).round() as i32;
        let bar_h = (self.bar_height * scale).round().max(1.0) as i32;
        MenuAnchor {
            button: PhysRect {
                left: x,
                top: glass_top,
                right: x + 1,
                bottom: glass_top + bar_h,
            },
            bar_left: ui_x,
            bar_right: ui_x + self.bar_width_phys,
            bar_top: glass_top,
            scale,
        }
    }

    pub(super) fn menu_anchor_for_click(
        &self,
        slot_key: Option<&SlotKey>,
        at: Point<Pixels>,
    ) -> (MenuAnchor, String) {
        let (ui_x, ui_y) = self.live_ui_origin_phys();
        let glass_top = ui_y + self.overflow_top_phys;
        let (bounds, matched, slots_len, last_span) = self
            .slot_bounds
            .lock()
            .ok()
            .map(|slots| {
                let len = slots.len();
                let last_span = slots.last().map(|s| {
                    (
                        f32::from(s.bounds.origin.x),
                        f32::from(s.bounds.origin.x + s.bounds.size.width),
                    )
                });
                let (b, m) = resolve_slot_anchor_bounds(
                    &slots,
                    slot_key,
                    at,
                    self.bar_height,
                    self.overflow_top_logical,
                );
                (b, m, len, last_span)
            })
            .unwrap_or_else(|| {
                let (b, m) = resolve_slot_anchor_bounds(
                    &[],
                    slot_key,
                    at,
                    self.bar_height,
                    self.overflow_top_logical,
                );
                (b, m, 0, None)
            });
        let button = self.bounds_to_phys_at(bounds, ui_x, ui_y);
        let anchor = MenuAnchor {
            button,
            bar_left: ui_x,
            bar_right: ui_x + self.bar_width_phys,
            bar_top: glass_top.min(button.top),
            scale: self.scale_factor.max(1.0),
        };
        let summary = if crate::diag::is_enabled() {
            let last_str = last_span
                .map(|(l, r)| format!("{l:.1}..{r:.1}"))
                .unwrap_or_else(|| "none".to_string());
            format!(
                "key={slot_key:?} matched={matched:?}/{slots_len} btn=({},{},{},{}) last_slot={last_str} origin=({ui_x},{glass_top})",
                button.left, button.top, button.right, button.bottom
            )
        } else {
            String::new()
        };
        (anchor, summary)
    }

    pub(super) fn menu_anchor_for_index(&self, index: usize) -> MenuAnchor {
        if let Some(settled) = self.settled_wave_anchor_for_app(index) {
            return settled;
        }
        let (ui_x, ui_y) = self.live_ui_origin_phys();
        let glass_top = ui_y + self.overflow_top_phys;
        let button = self
            .slot_bounds
            .lock()
            .ok()
            .and_then(|slots| slots.get(index).map(|s| s.bounds))
            .map(|bounds| self.bounds_to_phys_at(bounds, ui_x, ui_y))
            .unwrap_or_else(|| self.fallback_button(ui_x, glass_top));
        MenuAnchor {
            button,
            bar_left: ui_x,
            bar_right: ui_x + self.bar_width_phys,
            bar_top: glass_top.min(button.top),
            scale: self.scale_factor.max(1.0),
        }
    }

    pub(super) fn live_ui_origin_phys(&self) -> (i32, i32) {
        crate::win32::window::client_origin_phys(self.ui_hwnd_raw)
            .unwrap_or((self.bar_left_phys, self.bar_top_phys - self.overflow_top_phys))
    }

    fn bounds_to_phys_at(
        &self,
        bounds: Bounds<Pixels>,
        origin_x: i32,
        origin_y: i32,
    ) -> PhysRect {
        let scale = self.scale_factor.max(1.0);
        let left = origin_x + (f32::from(bounds.origin.x) * scale).round() as i32;
        let top = origin_y + (f32::from(bounds.origin.y) * scale).round() as i32;
        PhysRect {
            left,
            top,
            right: left + (f32::from(bounds.size.width) * scale).round() as i32,
            bottom: top + (f32::from(bounds.size.height) * scale).round() as i32,
        }
    }

    fn fallback_button(&self, origin_x: i32, origin_y: i32) -> PhysRect {
        let side = (self.bar_height * self.scale_factor.max(1.0)).round() as i32;
        PhysRect {
            left: origin_x,
            top: origin_y,
            right: origin_x + side.max(1),
            bottom: origin_y + side.max(1),
        }
    }
}

fn resolve_slot_anchor_bounds(
    slots: &[SlotLayout],
    slot_key: Option<&SlotKey>,
    at: Point<Pixels>,
    fallback_side: f32,
    fallback_top: f32,
) -> (Bounds<Pixels>, Option<usize>) {
    if let Some(key) = slot_key {
        if let Some((idx, slot)) = slots
            .iter()
            .enumerate()
            .find(|(_, slot)| &slot.key == key && slot.bounds.contains(&at))
        {
            return (slot.bounds, Some(idx));
        }
    }
    if let Some((idx, slot)) = slots
        .iter()
        .enumerate()
        .find(|(_, slot)| slot.bounds.contains(&at))
    {
        return (slot.bounds, Some(idx));
    }
    if let Some(key) = slot_key {
        if let Some((idx, slot)) = slots.iter().enumerate().find(|(_, slot)| &slot.key == key) {
            return (slot.bounds, Some(idx));
        }
    }
    let side = fallback_side.max(1.0);
    let left = (f32::from(at.x) - side * 0.5).max(0.0);
    let fallback = Bounds {
        origin: Point {
            x: px(left),
            y: px(fallback_top),
        },
        size: gpui::Size {
            width: px(side),
            height: px(side),
        },
    };
    (fallback, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(key: SlotKey, left: f32, width: f32) -> SlotLayout {
        SlotLayout {
            key,
            bounds: Bounds {
                origin: Point {
                    x: px(left),
                    y: px(5.0),
                },
                size: gpui::Size {
                    width: px(width),
                    height: px(50.0),
                },
            },
        }
    }

    #[test]
    fn resolve_slot_anchor_prefers_matching_key_then_pointer_then_fallback() {
        let slots = [
            slot(SlotKey::Window(10), 100.0, 200.0),
            slot(SlotKey::Window(20), 306.0, 200.0),
            slot(SlotKey::Window(30), 512.0, 200.0),
        ];

        // Exact click inside the last slot by stable window key.
        let (b, idx) = resolve_slot_anchor_bounds(
            &slots,
            Some(&SlotKey::Window(30)),
            Point {
                x: px(610.0),
                y: px(30.0),
            },
            60.0,
            0.0,
        );
        assert_eq!(idx, Some(2));
        assert_eq!(f32::from(b.origin.x), 512.0);

        // Pointer slipped 1px outside top border still resolves by SlotKey even if order changed.
        let (b, idx) = resolve_slot_anchor_bounds(
            &slots,
            Some(&SlotKey::Window(30)),
            Point {
                x: px(610.0),
                y: px(1.0),
            },
            60.0,
            0.0,
        );
        assert_eq!(idx, Some(2));
        assert_eq!(f32::from(b.origin.x), 512.0);

        // Unknown key and pointer outside all slots centers on pointer instead of jumping to 0.
        let (b, idx) = resolve_slot_anchor_bounds(
            &slots,
            Some(&SlotKey::Window(999)),
            Point {
                x: px(800.0),
                y: px(30.0),
            },
            60.0,
            0.0,
        );
        assert_eq!(idx, None);
        assert_eq!(f32::from(b.origin.x), 770.0);
        assert_eq!(f32::from(b.size.width), 60.0);
    }
}

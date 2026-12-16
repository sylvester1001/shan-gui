//! Self-contained Liquid Glass tooltip wrapper component (shadcn-style).
//!
//! Wraps any GPUI trigger element, measures the trigger's own screen bounds during prepaint,
//! manages hover/leave lifecycle against the shared `GlassPlate` tooltip host, and dismisses
//! on pointer press without interfering with the trigger's click, right-click, scroll, or
//! drag interactions.

use std::sync::{Arc, Mutex};

use gpui::{
    Bounds, Context, Div, InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels,
    SharedString, Stateful, StatefulInteractiveElement, Styled, div,
};

use crate::{
    layout::PhysRect,
    taskbar::{
        hover_tip::{self, HoverTipTarget},
        menu::MenuAnchor,
    },
    theme::MenuLook,
};

/// Minimal host geometry & theme snapshot passed into [`glass_tooltip`], keeping the
/// component completely decoupled from any specific view struct.
#[derive(Clone)]
pub(in crate::ui) struct TooltipHost {
    pub ui_hwnd_raw: isize,
    pub bar_left_phys: i32,
    pub bar_width_phys: i32,
    pub bar_top_phys: i32,
    pub overflow_top_phys: i32,
    pub scale_factor: f32,
    pub look: MenuLook,
    pub suppressed: bool,
}

impl TooltipHost {
    fn anchor_for_bounds(&self, bounds: Bounds<Pixels>) -> MenuAnchor {
        let (origin_x, ui_origin_y) = crate::win32::window::client_origin_phys(self.ui_hwnd_raw)
            .unwrap_or((self.bar_left_phys, self.bar_top_phys - self.overflow_top_phys));
        let glass_top = ui_origin_y + self.overflow_top_phys;
        let scale = self.scale_factor.max(1.0);
        let left = origin_x + (f32::from(bounds.origin.x) * scale).round() as i32;
        let top = ui_origin_y + (f32::from(bounds.origin.y) * scale).round() as i32;
        let width = (f32::from(bounds.size.width) * scale).round().max(1.0) as i32;
        let height = (f32::from(bounds.size.height) * scale).round().max(1.0) as i32;
        MenuAnchor {
            button: PhysRect {
                left,
                top,
                right: left + width,
                bottom: top + height,
            },
            bar_left: origin_x,
            bar_right: origin_x + self.bar_width_phys,
            bar_top: glass_top.min(top),
            scale,
        }
    }
}

/// Wraps `trigger` with a strictly centered Liquid Glass hover tooltip whose text is
/// evaluated lazily on hover via `label`.
pub(in crate::ui) fn glass_tooltip<V: 'static>(
    key: impl Into<String>,
    trigger: impl IntoElement,
    label: impl Fn(&V) -> String + 'static,
    host: TooltipHost,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    glass_tooltip_with_anchor(key, trigger, label, |_| None, host, cx)
}

/// Variant of [`glass_tooltip`] that optionally resolves a custom anchor lazily on hover
/// (used by magnified wave icons so zero per-frame anchor calculation happens during animation).
pub(in crate::ui) fn glass_tooltip_with_anchor<V: 'static>(
    key: impl Into<String>,
    trigger: impl IntoElement,
    label: impl Fn(&V) -> String + 'static,
    anchor_override: impl Fn(&V) -> Option<MenuAnchor> + 'static,
    host: TooltipHost,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    let key = key.into();
    let wrap_id = SharedString::from(format!("glass-tip-{key}"));
    let own_bounds: Arc<Mutex<Option<Bounds<Pixels>>>> = Arc::new(Mutex::new(None));
    let capture_bounds = own_bounds.clone();
    let hover_key = key.clone();

    div()
        .flex_shrink_0()
        .on_children_prepainted(move |bounds, _, _| {
            if let Some(&first) = bounds.first() {
                if let Ok(mut slot) = capture_bounds.lock() {
                    *slot = Some(first);
                }
            }
        })
        .id(wrap_id)
        .on_hover(cx.listener(move |view, hovered, _, _| {
            if *hovered {
                if host.suppressed {
                    return;
                }
                let anchor = if let Some(fixed) = anchor_override(view) {
                    fixed
                } else {
                    let Some(bounds) = own_bounds.lock().ok().and_then(|slot| *slot) else {
                        return;
                    };
                    host.anchor_for_bounds(bounds)
                };
                let text = label(view);
                if text.trim().is_empty() {
                    return;
                }
                hover_tip::hover_enter(HoverTipTarget {
                    key: hover_key.clone(),
                    text,
                    anchor,
                    look: host.look.clone(),
                });
            } else {
                hover_tip::hover_leave(&hover_key);
            }
        }))
        .on_mouse_down(MouseButton::Left, |_, _, _| {
            hover_tip::hide_now();
        })
        .on_mouse_down(MouseButton::Right, |_, _, _| {
            hover_tip::hide_now();
        })
        .child(trigger)
}

/// Convenience variant of [`glass_tooltip`] for static tooltip strings.
pub(in crate::ui) fn glass_tooltip_text<V: 'static>(
    key: impl Into<String>,
    trigger: impl IntoElement,
    text: impl Into<String>,
    host: TooltipHost,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    let text = text.into();
    glass_tooltip(key, trigger, move |_| text.clone(), host, cx)
}

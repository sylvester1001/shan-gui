//! Floating drag shell, landing glow sheen, and placeholder spacer helpers for the app track.

use gpui::{
    AnyElement, IntoElement, ParentElement, Styled, div, linear_color_stop, linear_gradient,
    prelude::FluentBuilder, px, rgba,
};

use crate::ui::{drag_motion::FloatingVisual, palette::UiPalette};

#[derive(Clone, Copy, Default)]
pub(super) struct SlotAnim {
    /// Horizontal FLIP slide offset for neighbors (0.0 when settled or floating).
    pub(super) offset_x: f32,
    /// Brief landing luminescence intensity `[0.0, 1.0]` for in-flow landed slots.
    pub(super) landing_glow: f32,
    /// When `Some((w, h))`, renders at exact constant resting dimensions inside the
    /// floating drag shell (disables hover/active flicker and keeps label width fixed).
    pub(super) floating_size: Option<(f32, f32)>,
}

fn scale_rgba_alpha(hex: u32, factor: f32) -> u32 {
    let a = ((hex & 0xff) as f32 * factor.clamp(0.0, 1.0)).round() as u32;
    (hex & 0xffff_ff00) | (a & 0xff)
}

pub(super) fn render_landing_glow_overlay(
    glow: f32,
    radius: f32,
    pal: UiPalette,
) -> Option<AnyElement> {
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

pub(super) fn render_floating_drag_shell(
    vis: FloatingVisual,
    radius: f32,
    pal: UiPalette,
    content: AnyElement,
    borderless: bool,
) -> AnyElement {
    let lift_norm = vis.lift.clamp(0.0, 1.0);
    let corner = radius + 1.0 * lift_norm;
    let sheen_top = rgba(scale_rgba_alpha(pal.drag_sheen_top, lift_norm));
    let sheen_bottom = rgba(scale_rgba_alpha(pal.drag_sheen_bottom, lift_norm));

    // Borderless compact/Dock icons float cleanly with zero rectangular sheen/hover box;
    // bordered Standard taskbar cards catch a soft top-lit crystal sheen while lifted.
    div()
        .absolute()
        .left(px(vis.left))
        .top(px(vis.top))
        .w(px(vis.width))
        .h(px(vis.height))
        .rounded(px(corner))
        .when(!borderless, |this| this.overflow_hidden())
        .flex()
        .items_center()
        .justify_center()
        .child(content)
        .when(!borderless && lift_norm > 0.01, |this| {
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
        .when(!borderless, |this| {
            this.children(render_landing_glow_overlay(vis.landing_glow, corner, pal))
        })
        .into_any_element()
}

pub(super) fn render_drag_spacer(width: f32, is_square: bool, card_height: f32) -> AnyElement {
    let base = if is_square {
        div().w(px(card_height)).flex_shrink_0()
    } else {
        div().w(px(width.max(72.0))).min_w(px(72.0)).flex_shrink()
    };
    base.h(px(card_height)).into_any_element()
}

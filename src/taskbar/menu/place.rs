//! Where a glass menu sits relative to its anchor button.
//!
//! The menu is above the bar, centered on the button, then slid into the
//! work area of the monitor the bar is on. The glass plate is a larger rect
//! around this one so a later effect can move the plate without becoming
//! the menu window.

use crate::layout::PhysRect;

/// Screen rect of the button that opened the menu, plus the bar top it must sit above.
#[derive(Clone, Copy, Debug)]
pub struct MenuAnchor {
    pub button: PhysRect,
    pub bar_top: i32,
    pub scale: f32,
}

/// Logical pixels between the bar's top edge and the menu's bottom edge.
pub const MENU_GAP_LOGICAL_PX: f32 = 8.0;

/// Fade in and out. Opacity only.
#[allow(dead_code)]
pub const MENU_FADE_MS: u64 = 150;

pub fn gap_px(scale: f32) -> i32 {
    (MENU_GAP_LOGICAL_PX * scale.max(1.0)).round().max(1.0) as i32
}

pub fn inflate(rect: PhysRect, pad: i32) -> PhysRect {
    PhysRect {
        left: rect.left - pad,
        top: rect.top - pad,
        right: rect.right + pad,
        bottom: rect.bottom + pad,
    }
}

/// `ceiling_y` is the bar's top edge in physical pixels. The menu's bottom
/// sits `gap_px` above that edge, not above the button's own top, so a
/// button inset inside the bar cannot pull the menu down onto the glass.
///
/// Horizontal center is the anchor button. The rect is then shifted into
/// `work`. A menu taller than the space above the bar keeps its bottom on
/// the gap and its top on the work area, so it never covers the bar.
pub fn place_menu(
    anchor: PhysRect,
    menu_w: i32,
    menu_h: i32,
    work: PhysRect,
    ceiling_y: i32,
    gap_px: i32,
) -> PhysRect {
    let menu_w = menu_w.max(1);
    let menu_h = menu_h.max(1);
    let work_w = work.width().max(1);
    let width = menu_w.min(work_w);
    let center_x = anchor.left + (anchor.right - anchor.left) / 2;
    let mut left = center_x - width / 2;
    let mut right = left + width;
    if left < work.left {
        right += work.left - left;
        left = work.left;
    }
    if right > work.right {
        let shift = right - work.right;
        left -= shift;
        right = work.right;
        if left < work.left {
            left = work.left;
            right = left + width;
        }
    }

    let limit_bottom = ceiling_y - gap_px;
    let mut bottom = limit_bottom;
    let mut top = bottom - menu_h;
    if top < work.top {
        top = work.top;
        if bottom - top > menu_h {
            bottom = top + menu_h;
        }
        if bottom > limit_bottom {
            bottom = limit_bottom;
            top = work.top.min(bottom - 1);
        }
    }
    PhysRect {
        left,
        top,
        right,
        bottom,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> PhysRect {
        PhysRect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn centers_on_the_button_and_sits_one_gap_above_the_bar() {
        let anchor = rect(100, 520, 160, 570);
        let work = rect(0, 0, 1920, 1080);
        let placed = place_menu(anchor, 200, 120, work, 500, 8);
        assert_eq!(placed.bottom, 492);
        assert_eq!(placed.top, 372);
        assert_eq!(placed.left, 30);
        assert_eq!(placed.right, 230);
        assert!(placed.bottom <= 500 - 8);
    }

    #[test]
    fn clamps_to_the_left_and_right_of_the_work_area() {
        let work = rect(0, 0, 400, 800);
        let left_anchor = rect(0, 500, 20, 540);
        let placed = place_menu(left_anchor, 200, 80, work, 480, 8);
        assert_eq!(placed.left, 0);
        assert_eq!(placed.right, 200);

        let right_anchor = rect(380, 500, 400, 540);
        let placed = place_menu(right_anchor, 200, 80, work, 480, 8);
        assert_eq!(placed.right, 400);
        assert_eq!(placed.left, 200);
    }

    #[test]
    fn a_tall_menu_stays_above_the_bar() {
        let work = rect(0, 400, 800, 1000);
        let anchor = rect(300, 520, 360, 560);
        let placed = place_menu(anchor, 180, 200, work, 500, 8);
        assert_eq!(placed.bottom, 492);
        assert_eq!(placed.top, 400);
        assert!(placed.bottom <= 500 - 8);
        assert!(placed.top >= work.top);
    }

    #[test]
    fn gap_scales_with_dpi() {
        assert_eq!(gap_px(1.0), 8);
        assert_eq!(gap_px(1.5), 12);
        assert_eq!(gap_px(2.0), 16);
    }

    #[test]
    fn fade_duration_matches_the_glass_clock() {
        assert_eq!(
            MENU_FADE_MS,
            crate::glass::anim::DEFAULT_FADE.as_millis() as u64
        );
    }
}

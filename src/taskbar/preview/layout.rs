//! Pure, DPI-aware layout, aspect-ratio thumbnail fitting, and hit-testing for
//! the Liquid Glass hover live-thumbnail preview.
//!
//! Layout invariants (all strictly aligned with `glass_menu`):
//! - Outer glass corner radius & superellipse power come directly from `MenuLook::corners`
//!   (`24px`, `power = 2.8`), never hardcoded separately.
//! - Distance above the taskbar reuses `menu::place::gap_px(scale)` (`8px` logical).
//! - Concentric corner chain in Cards mode:
//!   outer `24px` -> `8px` outer pad -> card hover fill `16px` (`power = 2.8`)
//!   -> `8px` card inner pad -> thumbnail `8px` (matching Win11 `DWMWCP_ROUND`).
//! - Multi-window layout has strictly two modes (never shrinks cards):
//!   1. `PreviewMode::Cards`: standard `224px` cards side-by-side when total width fits.
//!   2. `PreviewMode::CompactList`: vertical glass list matching `glass_menu` spacing.

use crate::layout::PhysRect;
use crate::taskbar::popup::place::{gap_px, place_menu};
use crate::theme::{CornerShape, MenuSpacing};

/// Outer padding inside the glass capsule (logical px), concentric with `24px -> 16px`.
pub const OUTER_PAD_LOGICAL: f32 = 8.0;
/// Horizontal gap between adjacent standard cards (logical px).
pub const CARD_GAP_LOGICAL: f32 = 6.0;
/// Minimum card width (logical px) so icon, title, and hover `×` stay legible even for narrow windows.
pub const CARD_MIN_WIDTH_LOGICAL: f32 = 152.0;
/// Default card width (logical px) for 16:9 windows and minimized fallback cards.
pub const CARD_WIDTH_LOGICAL: f32 = 224.0;
/// Maximum card width (logical px) to cap ultrawide windows without dominating the screen.
pub const CARD_MAX_WIDTH_LOGICAL: f32 = 240.0;
/// Inner card padding on left, right, and bottom (logical px), concentric with `16px -> 8px`.
pub const CARD_PAD_LOGICAL: f32 = 8.0;
/// Header band height inside the card above the thumbnail well (logical px).
/// Together with `OUTER_PAD_LOGICAL` (`8px`), this gives a `44px` top band (`0..44`) in which
/// the icon, title, and close `×` button are strictly vertically centered between the outer
/// glass edge (`0`) and the thumbnail top edge (`44`).
pub const CARD_HEADER_BAND_LOGICAL: f32 = 36.0;
/// Thumbnail well height (logical px): exact `16:9` for `224 - 2*8 = 208` (`208 * 9 / 16 = 117`).
pub const CARD_THUMB_H_LOGICAL: f32 = 117.0;
/// Header app icon size (logical px).
pub const ICON_SIZE_LOGICAL: f32 = 16.0;
/// Gap between icon and title text (logical px).
pub const ICON_TITLE_GAP_LOGICAL: f32 = 6.0;
/// Minimized-window fallback centered icon size (logical px).
pub const FALLBACK_ICON_SIZE_LOGICAL: f32 = 36.0;
/// Red circular close `×` button diameter (logical px), matching the 16px app icon height.
pub const CLOSE_BTN_SIZE_LOGICAL: f32 = 16.0;
/// Gap between title text right edge and close button when hovered (logical px).
pub const TITLE_CLOSE_GAP_LOGICAL: f32 = 6.0;
/// Top safe margin from monitor work-area top edge (logical px); horizontal bounds come
/// directly from `work.left..work.right` (already clamped to the floating bar's edges).
pub const WORK_EDGE_MARGIN_LOGICAL: f32 = 12.0;
/// Standard width of the compact vertical glass list fallback (logical px).
pub const COMPACT_LIST_WIDTH_LOGICAL: f32 = 296.0;
/// Thumbnail hardware corner radius (logical px), matching Win11 `DWMWCP_ROUND`.
pub const THUMB_CORNER_LOGICAL: f32 = 8.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewMode {
    Cards,
    CompactList,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl LocalRect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn width(self) -> i32 {
        self.right - self.left
    }

    pub const fn height(self) -> i32 {
        self.bottom - self.top
    }

    pub const fn contains(self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    pub const fn offset(self, dx: i32, dy: i32) -> PhysRect {
        PhysRect {
            left: self.left + dx,
            top: self.top + dy,
            right: self.right + dx,
            bottom: self.bottom + dy,
        }
    }
}

/// Geometry of one card or one compact-list row, in content-local physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewItemLayout {
    pub index: usize,
    /// Full interactive card / row bounds (also the hover squircle bounds).
    pub bounds: LocalRect,
    /// 16px app icon rect.
    pub icon_rect: LocalRect,
    /// Header/row title vertical bounds and horizontal span (without close button).
    pub title_left: i32,
    pub title_top: i32,
    pub title_height: i32,
    /// Max title right edge when card is NOT hovered (no `×` button shown).
    pub title_right_idle: i32,
    /// Max title right edge when card IS hovered (`×` button visible).
    pub title_right_hovered: i32,
    /// Close `×` button bounds (active only when this item is hovered).
    pub close_rect: LocalRect,
    /// Live thumbnail well (`Some` in `Cards` mode, `None` in `CompactList` mode).
    pub thumb_well: Option<LocalRect>,
}

/// Full placed geometry of a preview panel.
#[derive(Clone, Debug, PartialEq)]
pub struct PreviewLayout {
    pub mode: PreviewMode,
    /// Placed content rect in physical screen coordinates.
    pub content: PhysRect,
    pub scale: f32,
    /// Outer glass corner radius in physical px (matching `glass_menu`).
    pub outer_corner_px: f32,
    /// Outer superellipse exponent (matching `glass_menu`).
    pub corner_power: f32,
    /// Card / row hover highlight squircle corner radius in physical px.
    pub hover_corner_px: f32,
    /// Thumbnail corner radius in physical px (8px logical).
    pub thumb_corner_px: f32,
    pub items: Vec<PreviewItemLayout>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewHit {
    None,
    Item(usize),
    CloseButton(usize),
}

fn px(logical: f32, scale: f32) -> i32 {
    (logical * scale.max(1.0)).round().max(1.0) as i32
}

/// Computes the exact preview layout for windows with optional DWM `source_sizes`.
///
/// Each card keeps a uniform thumbnail well height (`CARD_THUMB_H_LOGICAL`) while adapting its
/// width to match its real window aspect ratio (clamped between `CARD_MIN_WIDTH_LOGICAL` and
/// `CARD_MAX_WIDTH_LOGICAL`). When the sum of natural card widths exceeds the monitor work area,
/// the layout switches directly to `CompactList` without ever shrinking cards.
pub fn compute_layout(
    source_sizes: &[Option<(i32, i32)>],
    anchor_button: PhysRect,
    bar_top: i32,
    work: PhysRect,
    scale: f32,
    corners: CornerShape,
    spacing: MenuSpacing,
) -> Option<PreviewLayout> {
    let count = source_sizes.len();
    if count == 0 {
        return None;
    }
    let scale = scale.max(1.0);
    let top_margin = px(WORK_EDGE_MARGIN_LOGICAL, scale);
    let safe_work = PhysRect {
        left: work.left,
        top: work.top + top_margin,
        right: work.right.max(work.left + 1),
        bottom: work.bottom,
    };
    let avail_w = safe_work.width().max(1);
    let gap = gap_px(scale);

    let outer_pad = px(OUTER_PAD_LOGICAL, scale);
    let card_gap = px(CARD_GAP_LOGICAL, scale);
    let card_pad = px(CARD_PAD_LOGICAL, scale);
    let thumb_h = px(CARD_THUMB_H_LOGICAL, scale);
    let min_card_w = px(CARD_MIN_WIDTH_LOGICAL, scale);
    let default_card_w = px(CARD_WIDTH_LOGICAL, scale);
    let max_card_w = px(CARD_MAX_WIDTH_LOGICAL, scale);

    let card_widths: Vec<i32> = source_sizes
        .iter()
        .map(|src| {
            card_width_for_source(*src, thumb_h, card_pad, min_card_w, default_card_w, max_card_w)
        })
        .collect();
    let cards_sum_w: i32 = card_widths.iter().copied().fold(0i32, i32::saturating_add);
    let cards_total_w = cards_sum_w
        .saturating_add(((count - 1) as i32).saturating_mul(card_gap))
        .saturating_add(outer_pad * 2);

    if cards_total_w <= avail_w {
        Some(build_cards_layout(
            &card_widths,
            cards_total_w,
            anchor_button,
            bar_top,
            safe_work,
            gap,
            scale,
            corners,
        ))
    } else {
        Some(build_compact_list_layout(
            count,
            anchor_button,
            bar_top,
            safe_work,
            gap,
            scale,
            corners,
            spacing,
        ))
    }
}

fn card_width_for_source(
    source_size: Option<(i32, i32)>,
    thumb_h: i32,
    card_pad: i32,
    min_card_w: i32,
    default_card_w: i32,
    max_card_w: i32,
) -> i32 {
    let Some((sw, sh)) = source_size else {
        return default_card_w;
    };
    if sw <= 0 || sh <= 0 {
        return default_card_w;
    }
    // Scale to fill `thumb_h` without upscaling tiny windows above 1.0x.
    let factor = (thumb_h as f64 / sh as f64).min(1.0);
    let fitted_w = ((sw as f64) * factor).round().max(1.0) as i32;
    (fitted_w + card_pad * 2).clamp(min_card_w, max_card_w)
}

#[allow(clippy::too_many_arguments)]
fn build_cards_layout(
    card_widths: &[i32],
    total_w: i32,
    anchor_button: PhysRect,
    bar_top: i32,
    safe_work: PhysRect,
    gap: i32,
    scale: f32,
    corners: CornerShape,
) -> PreviewLayout {
    let outer_pad = px(OUTER_PAD_LOGICAL, scale);
    let card_gap = px(CARD_GAP_LOGICAL, scale);
    let card_pad = px(CARD_PAD_LOGICAL, scale);
    let header_band = px(CARD_HEADER_BAND_LOGICAL, scale);
    let thumb_h = px(CARD_THUMB_H_LOGICAL, scale);
    let icon_sz = px(ICON_SIZE_LOGICAL, scale);
    let icon_gap = px(ICON_TITLE_GAP_LOGICAL, scale);
    let close_sz = px(CLOSE_BTN_SIZE_LOGICAL, scale);
    let title_close_gap = px(TITLE_CLOSE_GAP_LOGICAL, scale);

    let well_top = outer_pad + header_band;
    let card_h = header_band + thumb_h + card_pad;
    let total_h = card_h + outer_pad * 2;

    let content = place_menu(anchor_button, total_w, total_h, safe_work, bar_top, gap);
    let outer_corner_px = (corners.radius * scale)
        .round()
        .min(content.width() as f32 * 0.5)
        .min(content.height() as f32 * 0.5);
    // Strictly concentric: `outer_radius - outer_pad` (`24 - 8 = 16` logical).
    let hover_corner_px = ((corners.radius - OUTER_PAD_LOGICAL).max(6.0) * scale).round();
    let thumb_corner_px = (THUMB_CORNER_LOGICAL * scale).round();

    let mut items = Vec::with_capacity(card_widths.len());
    let mut cursor_x = outer_pad;
    for (i, &card_w) in card_widths.iter().enumerate() {
        let left = cursor_x;
        let top = outer_pad;
        let right = left + card_w;
        let bottom = top + card_h;
        cursor_x = right + card_gap;

        let thumb_w = (card_w - card_pad * 2).max(1);
        // Vertically center icon, title, and close button in the exact band between
        // the outer glass top edge (`0`) and the thumbnail top edge (`well_top`).
        let icon_left = left + card_pad;
        let icon_top = (well_top - icon_sz) / 2;
        let icon_rect = LocalRect::new(icon_left, icon_top, icon_left + icon_sz, icon_top + icon_sz);

        let close_right = right - card_pad;
        let close_left = close_right - close_sz;
        let close_top = (well_top - close_sz) / 2;
        let close_rect = LocalRect::new(close_left, close_top, close_right, close_top + close_sz);

        let title_left = icon_rect.right + icon_gap;
        let title_right_idle = (right - card_pad).max(title_left);
        let title_right_hovered = (close_left - title_close_gap).max(title_left);

        let well_left = left + card_pad;
        let thumb_well = LocalRect::new(well_left, well_top, well_left + thumb_w, well_top + thumb_h);

        items.push(PreviewItemLayout {
            index: i,
            bounds: LocalRect::new(left, top, right, bottom),
            icon_rect,
            title_left,
            title_top: 0,
            title_height: well_top,
            title_right_idle,
            title_right_hovered,
            close_rect,
            thumb_well: Some(thumb_well),
        });
    }

    PreviewLayout {
        mode: PreviewMode::Cards,
        content,
        scale,
        outer_corner_px,
        corner_power: corners.power,
        hover_corner_px,
        thumb_corner_px,
        items,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_compact_list_layout(
    count: usize,
    anchor_button: PhysRect,
    bar_top: i32,
    safe_work: PhysRect,
    gap: i32,
    scale: f32,
    corners: CornerShape,
    spacing: MenuSpacing,
) -> PreviewLayout {
    let pad_y = (spacing.pad_y * scale).round().max(1.0) as i32;
    let row_h = (spacing.row * scale).round().max(1.0) as i32;
    let inset_x = (spacing.hover_inset_x * scale).round().max(1.0) as i32;
    let inset_y = (spacing.hover_inset_y * scale).round().max(1.0) as i32;
    let pad_x = (spacing.pad_x * scale).round().max(1.0) as i32;
    let icon_sz = px(ICON_SIZE_LOGICAL, scale);
    let icon_gap = px(8.0, scale);
    let close_sz = px(CLOSE_BTN_SIZE_LOGICAL, scale);
    let title_close_gap = px(TITLE_CLOSE_GAP_LOGICAL, scale);

    let list_w = px(COMPACT_LIST_WIDTH_LOGICAL, scale).min(safe_work.width().max(1));
    let max_h = (bar_top - gap - safe_work.top).max(row_h + pad_y * 2);
    let max_rows = ((max_h - pad_y * 2) / row_h).max(1) as usize;
    let visible_count = count.min(max_rows);
    let total_h = pad_y * 2 + (visible_count as i32) * row_h;

    let content = place_menu(anchor_button, list_w, total_h, safe_work, bar_top, gap);
    let outer_corner_px = (corners.radius * scale)
        .round()
        .min(content.width() as f32 * 0.5)
        .min(content.height() as f32 * 0.5);
    // Identical to `glass_menu::hover_corner_radius`.
    let inset = spacing.hover_inset_x.max(spacing.pad_y + spacing.hover_inset_y);
    let hover_corner_px = ((corners.radius - inset).max(6.0) * scale).round();

    let mut items = Vec::with_capacity(visible_count);
    for i in 0..visible_count {
        let row_top = pad_y + (i as i32) * row_h;
        let bounds = LocalRect::new(
            inset_x,
            row_top + inset_y,
            (list_w - inset_x).max(inset_x + 1),
            (row_top + row_h - inset_y).max(row_top + inset_y + 1),
        );
        let icon_left = pad_x;
        let icon_top = row_top + (row_h - icon_sz) / 2;
        let icon_rect = LocalRect::new(icon_left, icon_top, icon_left + icon_sz, icon_top + icon_sz);

        let close_right = (list_w - pad_x).max(icon_rect.right + icon_gap + close_sz);
        let close_left = close_right - close_sz;
        let close_top = row_top + (row_h - close_sz) / 2;
        let close_rect = LocalRect::new(close_left, close_top, close_right, close_top + close_sz);

        let title_left = icon_rect.right + icon_gap;
        let title_right_idle = (list_w - pad_x).max(title_left);
        let title_right_hovered = (close_left - title_close_gap).max(title_left);

        items.push(PreviewItemLayout {
            index: i,
            bounds,
            icon_rect,
            title_left,
            title_top: row_top,
            title_height: row_h,
            title_right_idle,
            title_right_hovered,
            close_rect,
            thumb_well: None,
        });
    }

    PreviewLayout {
        mode: PreviewMode::CompactList,
        content,
        scale,
        outer_corner_px,
        corner_power: corners.power,
        hover_corner_px,
        thumb_corner_px: (THUMB_CORNER_LOGICAL * scale).round(),
        items,
    }
}

/// Fits a source window of size `(src_w, src_h)` into `well` while preserving aspect ratio.
///
/// Returns `None` when `src_w <= 0 || src_h <= 0` (e.g. minimized windows with no live DWM surface),
/// signaling the renderer to show the centered app icon fallback instead.
/// Small windows are never upscaled beyond `1.0x` so tiny dialogs stay crisp.
pub fn fit_thumbnail_rect(well: LocalRect, src_w: i32, src_h: i32) -> Option<LocalRect> {
    if src_w <= 0 || src_h <= 0 {
        return None;
    }
    let well_w = well.width();
    let well_h = well.height();
    if well_w <= 0 || well_h <= 0 {
        return None;
    }
    let sx = well_w as f64 / src_w as f64;
    let sy = well_h as f64 / src_h as f64;
    let factor = sx.min(sy).min(1.0);
    let fit_w = ((src_w as f64) * factor).round().clamp(1.0, well_w as f64) as i32;
    let fit_h = ((src_h as f64) * factor).round().clamp(1.0, well_h as f64) as i32;
    let left = well.left + (well_w - fit_w) / 2;
    let top = well.top + (well_h - fit_h) / 2;
    Some(LocalRect::new(left, top, left + fit_w, top + fit_h))
}

/// Hit-tests content-local physical coordinates against `layout`.
///
/// Because the close `×` button is visible whenever a card/row is hovered,
/// pointing directly over `close_rect` returns `PreviewHit::CloseButton(i)`.
pub fn hit_test(layout: &PreviewLayout, local_x: i32, local_y: i32) -> PreviewHit {
    for item in &layout.items {
        if item.bounds.contains(local_x, local_y) {
            if item.close_rect.contains(local_x, local_y) {
                return PreviewHit::CloseButton(item.index);
            }
            return PreviewHit::Item(item.index);
        }
    }
    PreviewHit::None
}

/// Returns true if a screen-space cursor lies directly inside the preview content rect
/// or its anchor taskbar button (used to distinguish outside clicks from clicks inside
/// the preview/anchor itself).
pub fn cursor_in_direct_zone(
    cursor: (i32, i32),
    anchor_button: PhysRect,
    content: PhysRect,
) -> bool {
    let (x, y) = cursor;
    let in_rect = |r: PhysRect| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
    in_rect(content) || in_rect(anchor_button)
}

/// Horizontal cushion (physical px) on each side of `content` for the upward aim-ray test.
const AIM_RAY_PAD_PX: f32 = 8.0;
/// Minimum upward cursor travel (physical px) over the recent trail window required before
/// classifying a move as aiming up into the preview (keeps horizontal taskbar sweeps at 0ms).
const AIM_RAY_MIN_UP_PX: i32 = 3;

/// Returns true if the cursor trajectory from `origin` to `cursor` is actively moving upward
/// and its straight-line projection intersects the bottom edge of `content`.
///
/// Unlike a static trapezoid inside the taskbar, a velocity aim-ray imposes **0ms delay** on
/// horizontal sweeps between adjacent taskbar icons while still protecting any diagonal upward
/// move from a narrow merged icon toward the leftmost or rightmost card of a wide preview.
pub fn is_cursor_aiming_at_preview(
    origin: (i32, i32),
    cursor: (i32, i32),
    content: PhysRect,
) -> bool {
    let (ox, oy) = origin;
    let (cx, cy) = cursor;
    // Must start below the preview, still be at/below its bottom edge, and move strictly upward.
    if oy <= content.bottom || cy < content.bottom || cy > oy - AIM_RAY_MIN_UP_PX {
        return false;
    }
    let dy = (oy - cy) as f32;
    let dx = (cx - ox) as f32;
    let dist_y = (oy - content.bottom) as f32;
    let projected_x = ox as f32 + dx * (dist_y / dy);
    projected_x >= (content.left as f32 - AIM_RAY_PAD_PX)
        && projected_x <= (content.right as f32 + AIM_RAY_PAD_PX)
}

/// Returns true if a screen-space cursor lies inside the combined interactive safe zone:
/// - the preview content rect,
/// - the anchor taskbar button, OR
/// - the empty vertical gap between `content.bottom` and `anchor_button.top.max(bar_top)`
///   across the full horizontal union of the anchor button and preview panel.
pub fn cursor_in_bridge_zone(
    cursor: (i32, i32),
    anchor_button: PhysRect,
    content: PhysRect,
    bar_top: i32,
) -> bool {
    if cursor_in_direct_zone(cursor, anchor_button, content) {
        return true;
    }
    let (x, y) = cursor;
    let bridge_left = anchor_button.left.min(content.left);
    let bridge_right = anchor_button.right.max(content.right);
    let gap_bottom = anchor_button.top.max(bar_top);

    // Vertical gap between preview bottom and taskbar button top (no taskbar icons sit here).
    if y >= content.bottom && y <= gap_bottom {
        return x >= bridge_left && x < bridge_right;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{menu_corners, menu_spacing};

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> PhysRect {
        PhysRect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn empty_window_list_returns_none() {
        let work = rect(0, 0, 2560, 1440);
        let btn = rect(400, 1380, 448, 1430);
        assert!(compute_layout(&[], btn, 1370, work, 1.0, menu_corners(), menu_spacing()).is_none());
    }

    #[test]
    fn single_and_multi_cards_use_exact_concentric_radii_and_menu_gap() {
        let work = rect(0, 0, 3840, 2160);
        let btn = rect(1800, 2090, 1872, 2144);
        let bar_top = 2070;
        let scale = 1.5;

        let sources = [Some((1920, 1080)); 3];
        let layout = compute_layout(
            &sources,
            btn,
            bar_top,
            work,
            scale,
            menu_corners(),
            menu_spacing(),
        )
        .expect("3 cards fit on 4K@150%");

        assert_eq!(layout.mode, PreviewMode::Cards);
        assert_eq!(layout.items.len(), 3);
        // Bottom sits strictly `gap_px(1.5) == 12` above bar_top, identical to glass_menu.
        assert_eq!(layout.content.bottom, bar_top - gap_px(scale));
        // Outer corner = 24 * 1.5 = 36, hover corner = (24 - 8) * 1.5 = 24, thumb corner = 8 * 1.5 = 12.
        assert_eq!(layout.outer_corner_px, 36.0);
        assert_eq!(layout.hover_corner_px, 24.0);
        assert_eq!(layout.thumb_corner_px, 12.0);
        assert!((layout.corner_power - 2.8).abs() < 1e-4);

        // 16:9 at 150% DPI: thumb_h = round(117 * 1.5) = 176 -> fitted_w = round(176 * 16/9) = 313 -> +24 = 337.
        for item in &layout.items {
            assert_eq!(item.bounds.width(), 337);
            let well = item.thumb_well.expect("card has thumb_well");
            assert!(item.title_right_idle > item.title_right_hovered);
            // Header elements sit strictly vertically centered between outer glass top (0) and thumbnail top (well.top).
            assert_eq!(item.title_top, 0);
            assert_eq!(item.title_height, well.top);
            let icon_top_gap = item.icon_rect.top;
            let icon_bot_gap = well.top - item.icon_rect.bottom;
            assert!((icon_top_gap - icon_bot_gap).abs() <= 1);
            let close_top_gap = item.close_rect.top;
            let close_bot_gap = well.top - item.close_rect.bottom;
            assert!((close_top_gap - close_bot_gap).abs() <= 1);
        }
    }

    #[test]
    fn card_widths_adapt_to_window_aspect_ratio_with_min_and_max_bounds() {
        let work = rect(0, 0, 1920, 1080);
        let btn = rect(800, 1020, 848, 1068);
        let sources = [
            Some((1920, 1080)), // 16:9 -> 208 + 16 = 224
            Some((1200, 900)),  // 4:3 -> 156 + 16 = 172
            Some((400, 900)),   // narrow portrait -> clamped to min 152
            Some((3440, 1080)), // ultrawide -> clamped to max 240
            None,               // minimized fallback -> default 224
        ];
        let layout = compute_layout(
            &sources,
            btn,
            1010,
            work,
            1.0,
            menu_corners(),
            menu_spacing(),
        )
        .expect("mixed aspect ratio cards fit");

        assert_eq!(layout.mode, PreviewMode::Cards);
        assert_eq!(layout.items[0].bounds.width(), 224);
        assert_eq!(layout.items[1].bounds.width(), 172);
        assert_eq!(layout.items[2].bounds.width(), 152);
        assert_eq!(layout.items[3].bounds.width(), 240);
        assert_eq!(layout.items[4].bounds.width(), 224);
        // All cards share identical height and top/bottom alignment.
        let h0 = layout.items[0].bounds.height();
        assert!(layout.items.iter().all(|it| it.bounds.height() == h0));
    }

    #[test]
    fn overflow_switches_directly_to_compact_list_without_shrinking_cards() {
        let work = rect(0, 0, 1280, 720);
        let btn = rect(600, 660, 648, 708);
        let bar_top = 650;

        // 5 16:9 cards * 224 + 4 * 6 + 16 = 1160 <= 1256 (1280 - 24) -> Cards
        let fit = compute_layout(
            &[Some((1920, 1080)); 5],
            btn,
            bar_top,
            work,
            1.0,
            menu_corners(),
            menu_spacing(),
        )
        .expect("5 cards fit on 1280px");
        assert_eq!(fit.mode, PreviewMode::Cards);
        assert_eq!(fit.items[0].bounds.width(), 224);

        // 6 16:9 cards * 224 + 5 * 6 + 16 = 1390 > 1256 -> CompactList immediately, no shrink
        let overflow = compute_layout(
            &[Some((1920, 1080)); 6],
            btn,
            bar_top,
            work,
            1.0,
            menu_corners(),
            menu_spacing(),
        )
        .expect("6 cards degrade to CompactList");
        assert_eq!(overflow.mode, PreviewMode::CompactList);
        assert_eq!(overflow.items.len(), 6);
        assert_eq!(overflow.content.bottom, bar_top - gap_px(1.0));
        assert!(overflow.items.iter().all(|it| it.thumb_well.is_none()));
    }

    #[test]
    fn fit_thumbnail_preserves_aspect_ratio_and_handles_minimized_and_tiny_windows() {
        let well = LocalRect::new(10, 40, 218, 157); // 208x117 (exact 16:9)

        // Minimized / invalid source size -> None (fallback icon)
        assert_eq!(fit_thumbnail_rect(well, 0, 0), None);
        assert_eq!(fit_thumbnail_rect(well, 1920, 0), None);

        // 16:9 fullscreen window fills well exactly
        let wide = fit_thumbnail_rect(well, 1920, 1080).unwrap();
        assert_eq!(wide, well);

        // Portrait window is centered horizontally and fills well height
        let tall = fit_thumbnail_rect(well, 600, 1200).unwrap();
        assert_eq!(tall.height(), 117);
        assert_eq!(tall.width(), 59);
        assert_eq!(tall.top, well.top);
        assert_eq!(tall.left - well.left, well.right - tall.right - 1);

        // Tiny dialog is centered without upscaling above 1.0x
        let tiny = fit_thumbnail_rect(well, 120, 80).unwrap();
        assert_eq!(tiny.width(), 120);
        assert_eq!(tiny.height(), 80);
    }

    #[test]
    fn hit_test_distinguishes_card_body_close_button_and_outside() {
        let work = rect(0, 0, 1920, 1080);
        let btn = rect(800, 1020, 848, 1068);
        let layout = compute_layout(
            &[Some((1920, 1080)), Some((1200, 900))],
            btn,
            1010,
            work,
            1.0,
            menu_corners(),
            menu_spacing(),
        )
        .expect("2 cards");

        let card0 = layout.items[0];
        let close_cx = (card0.close_rect.left + card0.close_rect.right) / 2;
        let close_cy = (card0.close_rect.top + card0.close_rect.bottom) / 2;
        assert_eq!(hit_test(&layout, close_cx, close_cy), PreviewHit::CloseButton(0));

        let body_cx = (card0.bounds.left + card0.bounds.right) / 2;
        let body_cy = card0.bounds.bottom - 16;
        assert_eq!(hit_test(&layout, body_cx, body_cy), PreviewHit::Item(0));

        assert_eq!(hit_test(&layout, 0, 0), PreviewHit::None);
    }

    #[test]
    fn bridge_zone_covers_gap_between_taskbar_button_and_preview() {
        let btn = rect(500, 1020, 560, 1070);
        let content = rect(400, 830, 660, 1002);
        let bar_top = 1010;

        assert!(cursor_in_bridge_zone((530, 1040), btn, content, bar_top));
        assert!(cursor_in_bridge_zone((530, 900), btn, content, bar_top));
        // Inside the 8px gap between preview bottom (1002) and bar_top (1010)
        assert!(cursor_in_bridge_zone((530, 1006), btn, content, bar_top));
        // Outside horizontally
        assert!(!cursor_in_bridge_zone((300, 1006), btn, content, bar_top));
    }

    #[test]
    fn aim_ray_protects_diagonal_travel_without_delaying_horizontal_sweeps() {
        // Wide 3-window preview panel spanning x=180..864 above the bar (bottom=1002).
        let content = rect(180, 820, 864, 1002);
        let origin = (522, 1046);

        // Moving diagonally up-left toward the leftmost preview card (220, 990): protected.
        assert!(is_cursor_aiming_at_preview(origin, (446, 1032), content));
        // Moving diagonally up-right toward the rightmost preview card (820, 990): protected.
        assert!(is_cursor_aiming_at_preview(origin, (596, 1032), content));
        // Moving straight up into the preview: protected.
        assert!(is_cursor_aiming_at_preview(origin, (522, 1032), content));

        // Sweeping horizontally to a neighbor icon (even with slight 4px hand jitter): NOT aiming
        // at the preview -> 0ms instant switch!
        assert!(!is_cursor_aiming_at_preview(origin, (460, 1046), content));
        assert!(!is_cursor_aiming_at_preview(origin, (460, 1042), content));
        assert!(!is_cursor_aiming_at_preview(origin, (584, 1044), content));
        // Moving downward away from preview: NOT aiming.
        assert!(!is_cursor_aiming_at_preview(origin, (522, 1056), content));
    }
}

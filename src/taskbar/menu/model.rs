//! Glass menu data model, geometry measurement, row trimming, and pointer/keyboard hit logic.

use std::time::Instant;

use anyhow::Result;

use super::hit::{HitRow, RowKind, hover_row};
use crate::fonts::MenuFonts;
use crate::taskbar::jumplist::JumpIconSpec;
use crate::taskbar::popup::{IconBitmap, text};
use crate::theme::{CornerShape, Material, MenuSpacing};

#[derive(Clone)]
pub(super) enum MenuIcon {
    Bitmap(IconBitmap),
    /// Fixed-width icon slot reserved while the Jump List icon resolves asynchronously.
    Pending(JumpIconSpec),
    /// Single Unicode glyph rendered via DirectWrite using `Segoe Fluent Icons`.
    FluentGlyph(char),
    Pin,
    Unpin,
    Close,
    Restore,
    Maximize,
    Minimize,
    ChevronRight,
}

#[derive(Clone)]
pub(super) struct GlassRow {
    pub id: usize,
    pub label: String,
    pub enabled: bool,
    pub checked: bool,
    pub separator: bool,
    pub header: bool,
    pub submenu_rows: Option<Vec<GlassRow>>,
    pub icon: Option<MenuIcon>,
}

impl GlassRow {
    pub(super) fn has_submenu(&self) -> bool {
        self.submenu_rows.is_some()
    }

    pub(super) fn item(id: usize, label: impl Into<String>, enabled: bool, checked: bool) -> Self {
        Self {
            id,
            label: label.into(),
            enabled,
            checked,
            separator: false,
            header: false,
            submenu_rows: None,
            icon: None,
        }
    }

    pub(super) fn submenu_item(
        id: usize,
        label: impl Into<String>,
        children: Vec<GlassRow>,
    ) -> Self {
        Self {
            id,
            label: label.into(),
            enabled: true,
            checked: false,
            separator: false,
            header: false,
            submenu_rows: Some(children),
            icon: None,
        }
    }

    pub(super) fn item_with_icon(
        id: usize,
        label: impl Into<String>,
        enabled: bool,
        checked: bool,
        icon: Option<MenuIcon>,
    ) -> Self {
        Self {
            id,
            label: label.into(),
            enabled,
            checked,
            separator: false,
            header: false,
            submenu_rows: None,
            icon,
        }
    }

    pub(super) fn header(label: impl Into<String>) -> Self {
        Self {
            id: 0,
            label: label.into(),
            enabled: false,
            checked: false,
            separator: false,
            header: true,
            submenu_rows: None,
            icon: None,
        }
    }

    pub(super) fn separator() -> Self {
        Self {
            id: 0,
            label: String::new(),
            enabled: false,
            checked: false,
            separator: true,
            header: false,
            submenu_rows: None,
            icon: None,
        }
    }
}

pub(super) struct MenuState {
    pub(super) plate_slot: crate::glass::bridge::PlateSlot,
    pub(super) rows: Vec<GlassRow>,
    pub(super) tops: Vec<i32>,
    pub(super) row_h: i32,
    pub(super) header_h: i32,
    pub(super) sep_h: i32,
    pub(super) pad_x: i32,
    pub(super) icon_sz: i32,
    pub(super) icon_gutter: i32,
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) origin_x: i32,
    pub(super) origin_y: i32,
    pub(super) scale: f32,
    pub(super) hot: Option<usize>,
    pub(super) rendered_hot: Option<usize>,
    pub(super) last_cursor: (i32, i32),
    pub(super) pointer_inside: bool,
    pub(super) callback: Option<Box<dyn FnOnce(usize) + Send>>,
    pub(super) seen_active: bool,
    pub(super) baseline_fg: isize,
    pub(super) token: u64,
    pub(super) generation: u64,
    pub(super) opened_at: Instant,
    pub(super) armed: bool,
    pub(super) dirty: bool,
    /// Static foreground layer (separators + icons + text + Clear text shadow), without hover pill.
    pub(super) content_pixels: Vec<u32>,
    /// Composited display buffer (hover pill under `content_pixels`).
    pub(super) pixels: Vec<u32>,
    pub(super) material: Material,
    pub(super) fonts: MenuFonts,
    pub(super) corners: CornerShape,
    pub(super) spacing: MenuSpacing,
}

pub(super) struct Measured {
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) tops: Vec<i32>,
    pub(super) row_h: i32,
    pub(super) header_h: i32,
    pub(super) sep_h: i32,
    pub(super) pad_x: i32,
    pub(super) icon_sz: i32,
    pub(super) icon_gutter: i32,
}

pub(super) fn row_height_for(row: &GlassRow, row_h: i32, header_h: i32, sep_h: i32) -> i32 {
    if row.separator {
        sep_h
    } else if row.header {
        header_h
    } else {
        row_h
    }
}

/// Keeps the bottom standard actions (after the final separator) intact while
/// trimming overflow Jump List rows if a tall menu would exceed screen height.
pub(super) fn trim_rows_to_height(
    rows: Vec<GlassRow>,
    max_height: i32,
    scale: f32,
    spacing: MenuSpacing,
) -> Vec<GlassRow> {
    let pad_y = (spacing.pad_y * scale).round().max(1.0) as i32;
    let row_h = (spacing.row * scale).round().max(1.0) as i32;
    let header_h = (26.0 * scale).round().max(1.0) as i32;
    let sep_h = (spacing.separator * scale).round().max(1.0) as i32;

    let total_h = |list: &[GlassRow]| -> i32 {
        pad_y * 2
            + list
                .iter()
                .map(|r| row_height_for(r, row_h, header_h, sep_h))
                .sum::<i32>()
    };
    if total_h(&rows) <= max_height {
        return rows;
    }

    let Some(last_sep) = rows.iter().rposition(|r| r.separator) else {
        return rows;
    };
    let mut top_part = rows[..last_sep].to_vec();
    let tail_part = &rows[last_sep..];

    while !top_part.is_empty() && (total_h(&top_part) + total_h(tail_part) - pad_y * 2) > max_height
    {
        top_part.pop();
        // Drop any trailing orphan section header left behind after trimming its items.
        while top_part.last().is_some_and(|r| r.header || r.separator) {
            top_part.pop();
        }
    }

    if top_part.is_empty() {
        // Drop the leading separator when no Jump List items fit.
        tail_part[1..].to_vec()
    } else {
        top_part.extend_from_slice(tail_part);
        top_part
    }
}

pub(super) fn measure(
    rows: &[GlassRow],
    fonts: &MenuFonts,
    scale: f32,
    spacing: MenuSpacing,
) -> Result<Measured> {
    let has_icons = rows.iter().any(|row| row.icon.is_some());
    let icon_sz = (16.0 * scale).round().max(1.0) as i32;
    let icon_gutter = if has_icons {
        icon_sz + (10.0 * scale).round().max(1.0) as i32
    } else {
        0
    };

    let mut max_text = 0i32;
    for row in rows {
        if row.separator {
            continue;
        }
        let (width, _) = text::text_size(&display_label(row), fonts, scale)?;
        let trailing = if row.has_submenu() {
            icon_sz + (12.0 * scale).round().max(1.0) as i32
        } else {
            0
        };
        let row_need = if row.header {
            width
        } else {
            width + icon_gutter + trailing
        };
        max_text = max_text.max(row_need);
    }
    let pad_x = (spacing.pad_x * scale).round().max(1.0) as i32;
    let pad_y = (spacing.pad_y * scale).round().max(1.0) as i32;
    let row_h = (spacing.row * scale).round().max(1.0) as i32;
    let header_h = (26.0 * scale).round().max(1.0) as i32;
    let sep_h = (spacing.separator * scale).round().max(1.0) as i32;
    let min_w = (if has_icons { 248.0 } else { 220.0 } * scale).round() as i32;
    let max_w = (if has_icons { 336.0 } else { 420.0 } * scale).round() as i32;
    let width = (max_text + pad_x * 2).clamp(min_w, max_w.max(min_w));
    let mut height = pad_y;
    let mut tops = Vec::with_capacity(rows.len());
    for row in rows {
        tops.push(height);
        height += row_height_for(row, row_h, header_h, sep_h);
    }
    height += pad_y;
    Ok(Measured {
        width,
        height: height.max(1),
        tops,
        row_h,
        header_h,
        sep_h,
        pad_x,
        icon_sz,
        icon_gutter,
    })
}

pub(super) fn display_label(row: &GlassRow) -> String {
    if row.checked {
        format!("✓  {}", row.label)
    } else {
        row.label.clone()
    }
}

/// Inner hover corner radius concentric with the menu's outer squircle.
pub(super) fn hover_corner_radius(corners: CornerShape, spacing: MenuSpacing) -> f32 {
    let inset = spacing.hover_inset_x.max(spacing.pad_y + spacing.hover_inset_y);
    (corners.radius - inset).max(6.0)
}

pub(super) fn take_activation(
    state: &mut MenuState,
) -> Option<(usize, Box<dyn FnOnce(usize) + Send>)> {
    let index = state.hot?;
    let row = &state.rows[index];
    if row.separator || row.header || !row.enabled {
        return None;
    }
    let id = row.id;
    let callback = state.callback.take()?;
    Some((id, callback))
}

pub(super) fn move_hot(state: &mut MenuState, dir: i32) {
    let count = state.rows.len() as i32;
    if count == 0 {
        return;
    }
    let mut index = state
        .hot
        .map(|hot| hot as i32)
        .unwrap_or(if dir > 0 { -1 } else { count });
    for _ in 0..count {
        index = (index + dir).rem_euclid(count);
        let row = &state.rows[index as usize];
        if !row.separator && !row.header && row.enabled {
            state.hot = Some(index as usize);
            state.dirty = true;
            return;
        }
    }
}

fn hit_rows(state: &MenuState) -> Vec<HitRow> {
    state
        .rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let top = state.tops.get(index).copied().unwrap_or(0);
            let height = row_height_for(row, state.row_h, state.header_h, state.sep_h);
            HitRow {
                top,
                bottom: top + height,
                kind: if row.separator {
                    RowKind::Separator
                } else if row.header {
                    RowKind::Header
                } else {
                    RowKind::Item
                },
                enabled: row.enabled,
            }
        })
        .collect()
}

pub(super) fn row_hover(state: &MenuState, y: i32) -> Option<usize> {
    hover_row(&hit_rows(state), y)
}

pub(super) fn point_in_rect(
    (x, y): (i32, i32),
    (left, top, right, bottom): (i32, i32, i32, i32),
) -> bool {
    x >= left && x < right && y >= top && y < bottom
}

/// Coordinates pointer hover with keyboard `Up`/`Down` selection.
///
/// Returns `Some(next_hot)` only when the pointer actually moved inside the menu
/// or left the menu after having been inside. Stationary pointers (or pointer
/// jitter outside the menu) return `None` so keyboard selection is never wiped
/// by the 16ms `WM_TIMER` tick or synthetic `WM_MOUSEMOVE` messages.
pub(super) fn update_pointer_hover(
    last_cursor: &mut (i32, i32),
    pointer_inside: &mut bool,
    cursor: (i32, i32),
    rect: (i32, i32, i32, i32),
    row_at_y: impl FnOnce(i32) -> Option<usize>,
) -> Option<Option<usize>> {
    if cursor == *last_cursor {
        return None;
    }
    *last_cursor = cursor;
    let inside = point_in_rect(cursor, rect);
    if inside {
        *pointer_inside = true;
        Some(row_at_y(cursor.1 - rect.1))
    } else if *pointer_inside {
        *pointer_inside = false;
        Some(None)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stationary_or_outside_pointer_preserves_keyboard_selection() {
        let rect = (100, 200, 320, 360);
        let mut last = (150, 400); // below the menu (on the taskbar tab)
        let mut inside = false;

        // Timer poll while pointer hasn't moved outside must not clear keyboard hot row.
        assert_eq!(
            update_pointer_hover(&mut last, &mut inside, (150, 400), rect, |_| Some(0)),
            None
        );
        assert!(!inside);

        // Minor pointer jitter while staying outside must also preserve keyboard hot row.
        assert_eq!(
            update_pointer_hover(&mut last, &mut inside, (151, 400), rect, |_| Some(0)),
            None
        );
        assert!(!inside);

        // Moving pointer inside takes over hover cleanly.
        assert_eq!(
            update_pointer_hover(&mut last, &mut inside, (160, 240), rect, |y| {
                Some((y / 32) as usize)
            }),
            Some(Some(1))
        );
        assert!(inside);

        // Stationary pointer inside (after user presses Down/Up) must NOT snap back.
        assert_eq!(
            update_pointer_hover(&mut last, &mut inside, (160, 240), rect, |_| Some(1)),
            None
        );
        assert!(inside);

        // Leaving the menu clears hover once.
        assert_eq!(
            update_pointer_hover(&mut last, &mut inside, (160, 400), rect, |_| Some(0)),
            Some(None)
        );
        assert!(!inside);

        // Continuing outside after leaving preserves any subsequent keyboard selection.
        assert_eq!(
            update_pointer_hover(&mut last, &mut inside, (165, 405), rect, |_| Some(0)),
            None
        );
    }

    #[test]
    fn pending_and_bitmap_icons_produce_identical_menu_geometry() {
        let fonts = crate::fonts::menu_fonts(crate::config::UiFontPreset::Auto, 400);
        let spacing = crate::theme::menu_spacing();
        let pending_rows = vec![
            GlassRow::header("最近"),
            GlassRow::item_with_icon(
                0,
                "Ubuntu.vmx",
                true,
                false,
                Some(MenuIcon::Pending(JumpIconSpec::Path {
                    path: r"E:\VMs\Ubuntu.vmx".to_string(),
                    is_dir: Some(false),
                })),
            ),
            GlassRow::separator(),
            GlassRow::item_with_icon(1, "关闭窗口", true, false, Some(MenuIcon::Close)),
        ];
        let dummy_bmp = IconBitmap {
            width: 16,
            height: 16,
            bgra: std::sync::Arc::new(vec![255u8; 16 * 16 * 4]),
        };
        let resolved_rows = vec![
            GlassRow::header("最近"),
            GlassRow::item_with_icon(
                0,
                "Ubuntu.vmx",
                true,
                false,
                Some(MenuIcon::Bitmap(dummy_bmp)),
            ),
            GlassRow::separator(),
            GlassRow::item_with_icon(1, "关闭窗口", true, false, Some(MenuIcon::Close)),
        ];
        let m_pending = measure(&pending_rows, &fonts, 1.5, spacing).expect("measure pending");
        let m_resolved = measure(&resolved_rows, &fonts, 1.5, spacing).expect("measure resolved");
        assert_eq!(m_pending.width, m_resolved.width);
        assert_eq!(m_pending.height, m_resolved.height);
        assert_eq!(m_pending.icon_gutter, m_resolved.icon_gutter);
        assert_eq!(m_pending.tops, m_resolved.tops);
    }
}

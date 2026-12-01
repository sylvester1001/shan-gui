//! Which menu row a pointer is on.
//!
//! The window asks this on every mouse move and again when the pointer leaves.
//! Separators and disabled rows are hits, but they are not a hover highlight.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RowKind {
    Item,
    Header,
    Separator,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HitRow {
    pub top: i32,
    pub bottom: i32,
    pub kind: RowKind,
    pub enabled: bool,
}

/// The row whose half-open range contains `y`, including separators and headers.
pub(super) fn row_at_y(rows: &[HitRow], y: i32) -> Option<usize> {
    rows.iter().position(|row| y >= row.top && y < row.bottom)
}

/// Enabled item under `y`. Separators, section headers, disabled items, and padding return none.
pub(super) fn hover_row(rows: &[HitRow], y: i32) -> Option<usize> {
    let index = row_at_y(rows, y)?;
    let row = rows[index];
    if row.kind != RowKind::Item || !row.enabled {
        None
    } else {
        Some(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<HitRow> {
        vec![
            HitRow {
                top: 8,
                bottom: 40,
                kind: RowKind::Item,
                enabled: true,
            },
            HitRow {
                top: 40,
                bottom: 48,
                kind: RowKind::Separator,
                enabled: false,
            },
            HitRow {
                top: 48,
                bottom: 80,
                kind: RowKind::Item,
                enabled: true,
            },
            HitRow {
                top: 80,
                bottom: 112,
                kind: RowKind::Item,
                enabled: false,
            },
        ]
    }

    #[test]
    fn rows_and_separators_hit_separately() {
        let rows = sample();

        assert_eq!(row_at_y(&rows, 8), Some(0));
        assert_eq!(hover_row(&rows, 8), Some(0));
        assert_eq!(hover_row(&rows, 39), Some(0));

        assert_eq!(row_at_y(&rows, 40), Some(1));
        assert_eq!(rows[1].kind, RowKind::Separator);
        assert_eq!(hover_row(&rows, 40), None);
        assert_eq!(hover_row(&rows, 47), None);

        assert_eq!(row_at_y(&rows, 48), Some(2));
        assert_eq!(hover_row(&rows, 60), Some(2));

        assert_eq!(row_at_y(&rows, 90), Some(3));
        assert_eq!(hover_row(&rows, 90), None);

        assert_eq!(row_at_y(&rows, 7), None);
        assert_eq!(hover_row(&rows, 112), None);
    }

    #[test]
    fn a_move_across_a_separator_lands_on_the_row_under_the_pointer() {
        let rows = sample();
        assert_eq!(hover_row(&rows, 20), Some(0));
        assert_eq!(hover_row(&rows, 44), None);
        assert_eq!(hover_row(&rows, 70), Some(2));
    }
}

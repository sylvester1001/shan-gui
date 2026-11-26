//! Session order for the unified track.
//!
//! Rules locked for this branch (they override the native Windows 11 taskbar
//! where they differ):
//!
//! 1. Every icon can be dragged. Pinned and unpinned programs may be mixed, so
//!    an unpinned item may sit between two pins.
//! 2. Group mode (`combine`, one icon per program) drags the whole program
//!    (`pin id` or `app_key`). Separate mode drags one window (`HWND`). Windows
//!    of the same program may be split.
//! 3. Only the relative order of pinned programs is written to `pinned_apps`.
//!    That survives restart. Unpinned programs and window positions last for
//!    this session. Closed ones disappear. A program that was not already on
//!    the track appends at the tail.
//! 4. Separate mode shows a pinned placeholder while that program has no
//!    window. The first window occupies the pin slot. Later windows insert
//!    immediately after that slot and can be dragged away. Dragging a window
//!    does not change the pin's stored position.
//! 5. separate→group collapses each program to one icon at its leftmost
//!    window. group→separate expands from that icon: the first window on the
//!    anchor, the rest immediately after.
//! 6. Dropping outside the bar restores the order from pointer-down. It does
//!    not unpin. Unpin stays on the right-click menu.
//! 7. Nothing here writes the Windows taskbar. The one-shot import stays as it is.
//! 8. Drag starts after the pointer moves about 6 px. Release inside that
//!    distance keeps activate / minimize / launch. Esc restores the order from
//!    pointer-down. A swap waits until the pointer crosses the neighbor's
//!    current midline (in either direction) plus a few pixels of hysteresis, so
//!    left and right feel symmetric and unequal widths cannot flicker.
//!    Reflow is instant.
//! 9. Not here: slide animation, file drop, OLE `DoDragDrop`.
//!
//! `merge_pinned_and_running` is the restart baseline (pins in saved order,
//! then running unpinned apps at the tail). This type is the session order on
//! top of that.

/// Group is one icon per program. Separate is one icon per window, plus a
/// placeholder for a pinned program that is not running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackMode {
    Group,
    Separate,
}

/// One position in the session order.
///
/// In group mode only anchors are visible. In separate mode an anchor is
/// either the placeholder or the window stored as that program's primary.
/// `Window` atoms are windows that have been split off the anchor.
#[derive(Clone, Debug, PartialEq, Eq)]
enum TrackAtom {
    Anchor { key: String, app_key: String },
    Window { hwnd: isize, key: String },
}

/// What the bar draws, left to right.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VisualSlot {
    /// Group mode. `key` is the pin id or the unpinned `app_key`.
    Group { key: String },
    /// Separate mode, pinned program, no window.
    Placeholder { key: String },
    /// Separate mode, one window. `on_anchor` is the window sitting on the pin slot.
    Window {
        hwnd: isize,
        key: String,
        on_anchor: bool,
    },
}

/// One program handed to [`reconcile`]. `hwnds` are in stable window order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgramRef {
    pub key: String,
    pub app_key: String,
    pub pinned: bool,
    pub hwnds: Vec<isize>,
}

/// Session order. Clone it at pointer-down; assign the clone back to cancel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackOrder {
    atoms: Vec<TrackAtom>,
    /// Window drawn on the anchor while in separate mode.
    primary: Vec<(String, isize)>,
    mode: Option<TrackMode>,
}

impl TrackOrder {
    pub fn new() -> Self {
        Self {
            atoms: Vec::new(),
            primary: Vec::new(),
            mode: None,
        }
    }

    pub fn len(&self) -> usize {
        self.atoms.len()
    }
}

impl Default for TrackOrder {
    fn default() -> Self {
        Self::new()
    }
}

/// Pointer travel before a press becomes a drag. `SM_CXDRAG` is often 4;
/// 6 px matches the locked rule.
pub const DRAG_THRESHOLD_PX: f32 = 6.0;

/// Extra pixels past the post-swap neighbor midline before another swap.
/// A pointer sitting on the line must not reverse when the two icons differ
/// in width.
pub const SWAP_HYSTERESIS_PX: f32 = 4.0;

pub fn past_drag_threshold(dx: f32, dy: f32) -> bool {
    dx * dx + dy * dy >= DRAG_THRESHOLD_PX * DRAG_THRESHOLD_PX
}

/// Slot the dragged icon should occupy.
///
/// `from` is that icon. `spans` are `(left, right)` in visual order. A swap
/// happens once the pointer crosses the adjacent neighbor's current midline
/// plus [`SWAP_HYSTERESIS_PX`] in the direction of travel.
///
/// This is symmetric left-to-right and cannot oscillate even when unequal
/// widths (e.g. a 40 px pinned square beside a 160 px title card) swap: after
/// crossing a neighbor's midline, that neighbor moves across the dragged slot,
/// shifting its new midline strictly away from the pointer by `from_width + gap`.
pub fn index_at_pointer(pointer_x: f32, from: usize, spans: &[(f32, f32)]) -> usize {
    if spans.is_empty() {
        return 0;
    }
    let origin = from.min(spans.len() - 1);
    let mut index = origin;
    while index + 1 < spans.len() {
        let boundary = slot_midline(spans[index + 1]);
        if pointer_x > boundary + SWAP_HYSTERESIS_PX {
            index += 1;
        } else {
            break;
        }
    }
    if index != origin {
        return index;
    }
    while index > 0 {
        let boundary = slot_midline(spans[index - 1]);
        if pointer_x < boundary - SWAP_HYSTERESIS_PX {
            index -= 1;
        } else {
            break;
        }
    }
    index
}

fn slot_midline((left, right): (f32, f32)) -> f32 {
    (left + right) * 0.5
}

/// Move the atom at `from` to `to`. Both indexes are visual slots.
pub fn move_visual(order: &mut TrackOrder, from: usize, to: usize) {
    let len = order.atoms.len();
    if len == 0 || from >= len || from == to {
        return;
    }
    let to = to.min(len - 1);
    let atom = order.atoms.remove(from);
    order.atoms.insert(to, atom);
}

/// If the grabbed separate-mode slot is a pin showing one of several windows,
/// peel that window off the anchor so the drag moves only that HWND.
///
/// The anchor stays put and shows another window of the same program. A
/// placeholder, a lone window, and a group-mode icon are left as anchors.
/// Returns the visual index of the atom that should follow the pointer.
pub fn prepare_drag(order: &mut TrackOrder, index: usize, programs: &[ProgramRef]) -> usize {
    if order.mode != Some(TrackMode::Separate) {
        return index;
    }
    let Some(TrackAtom::Anchor { key, .. }) = order.atoms.get(index).cloned() else {
        return index;
    };
    let Some(program) = programs.iter().find(|program| program.key == key) else {
        return index;
    };
    if program.hwnds.len() <= 1 {
        return index;
    }
    let Some(primary) = primary_of(order, &key) else {
        return index;
    };
    let Some(replacement) = program.hwnds.iter().copied().find(|hwnd| *hwnd != primary) else {
        return index;
    };
    order.atoms.retain(|atom| !matches!(atom, TrackAtom::Window { hwnd, key: window_key } if window_key == &key && *hwnd == replacement));
    set_primary(order, &key, replacement);
    let Some(anchor_at) = anchor_index(order, &key) else {
        return index;
    };
    order
        .atoms
        .insert(anchor_at, TrackAtom::Window { hwnd: primary, key });
    anchor_at
}

/// Pin ids in the session's anchor order. This is the order written to
/// `pinned_apps` after a program drag. Window drags do not call it.
pub fn pin_ids(order: &TrackOrder, programs: &[ProgramRef]) -> Vec<String> {
    order
        .atoms
        .iter()
        .filter_map(|atom| match atom {
            TrackAtom::Anchor { key, .. } => programs
                .iter()
                .find(|program| program.key == *key && program.pinned)
                .map(|program| program.key.clone()),
            TrackAtom::Window { .. } => None,
        })
        .collect()
}

/// Rebuild `pinned_apps` in `ids` order. Pins missing from `ids` keep their
/// relative order at the end. Unknown ids are ignored.
pub fn order_pins<T: Clone>(pins: &[T], ids: &[String], pin_id: impl Fn(&T) -> &str) -> Vec<T> {
    let mut out = Vec::with_capacity(pins.len());
    for id in ids {
        if out
            .iter()
            .any(|pin: &T| pin_id(pin).eq_ignore_ascii_case(id))
        {
            continue;
        }
        if let Some(pin) = pins.iter().find(|pin| pin_id(pin).eq_ignore_ascii_case(id)) {
            out.push(pin.clone());
        }
    }
    for pin in pins {
        if !out
            .iter()
            .any(|kept: &T| pin_id(kept).eq_ignore_ascii_case(pin_id(pin)))
        {
            out.push(pin.clone());
        }
    }
    out
}

/// Apply opens, closes, and a group/separate switch. Existing atoms keep
/// their order; this does not sort them back into pin order.
pub fn reconcile(
    order: &mut TrackOrder,
    programs: &[ProgramRef],
    mode: TrackMode,
) -> Vec<VisualSlot> {
    let previous = order.mode;
    retarget(order, programs);
    if previous.is_none() {
        for program in programs {
            if anchor_index(order, &program.key).is_some() {
                continue;
            }
            order.atoms.push(TrackAtom::Anchor {
                key: program.key.clone(),
                app_key: program.app_key.clone(),
            });
        }
    } else {
        append_new_programs(order, programs);
    }

    match (previous, mode) {
        (Some(TrackMode::Separate), TrackMode::Group) => collapse(order),
        (_, TrackMode::Group) => {
            order
                .atoms
                .retain(|atom| matches!(atom, TrackAtom::Anchor { .. }));
            order.primary.clear();
        }
        (Some(TrackMode::Group) | None, TrackMode::Separate) => expand(order, programs),
        (Some(TrackMode::Separate), TrackMode::Separate) => sync_separate(order, programs),
    }
    order.mode = Some(mode);
    visual_slots(order, programs)
}

fn visual_slots(order: &TrackOrder, programs: &[ProgramRef]) -> Vec<VisualSlot> {
    let mut slots = Vec::with_capacity(order.atoms.len());
    for atom in &order.atoms {
        match atom {
            TrackAtom::Window { hwnd, key } => slots.push(VisualSlot::Window {
                hwnd: *hwnd,
                key: key.clone(),
                on_anchor: false,
            }),
            TrackAtom::Anchor { key, .. } => match order.mode {
                Some(TrackMode::Group) | None => slots.push(VisualSlot::Group { key: key.clone() }),
                Some(TrackMode::Separate) => {
                    if let Some(hwnd) = primary_of(order, key) {
                        slots.push(VisualSlot::Window {
                            hwnd,
                            key: key.clone(),
                            on_anchor: true,
                        });
                    } else if programs
                        .iter()
                        .any(|program| program.key == *key && program.pinned)
                    {
                        slots.push(VisualSlot::Placeholder { key: key.clone() });
                    }
                }
            },
        }
    }
    slots
}

fn retarget(order: &mut TrackOrder, programs: &[ProgramRef]) {
    let mut used = vec![false; programs.len()];
    let mut rename: Vec<(String, String, String)> = Vec::new();
    let mut drop_keys = Vec::new();

    for atom in &order.atoms {
        let TrackAtom::Anchor { key, .. } = atom else {
            continue;
        };
        if let Some(index) = programs.iter().position(|program| program.key == *key) {
            used[index] = true;
        }
    }
    for atom in &order.atoms {
        let TrackAtom::Anchor { key, app_key } = atom else {
            continue;
        };
        if programs.iter().any(|program| program.key == *key) {
            if let Some(program) = programs.iter().find(|program| program.key == *key) {
                if program.app_key != *app_key {
                    rename.push((key.clone(), program.key.clone(), program.app_key.clone()));
                }
            }
            continue;
        }
        let matched = if app_key.is_empty() {
            None
        } else {
            programs.iter().enumerate().find(|(index, program)| {
                !used[*index] && !program.app_key.is_empty() && program.app_key == *app_key
            })
        };
        if let Some((index, program)) = matched {
            used[index] = true;
            rename.push((key.clone(), program.key.clone(), program.app_key.clone()));
        } else {
            drop_keys.push(key.clone());
        }
    }

    for (old, new, app_key) in &rename {
        for atom in &mut order.atoms {
            match atom {
                TrackAtom::Anchor {
                    key,
                    app_key: stored,
                } if key == old => {
                    *key = new.clone();
                    *stored = app_key.clone();
                }
                TrackAtom::Window { key, .. } if key == old => *key = new.clone(),
                _ => {}
            }
        }
        for (key, _) in &mut order.primary {
            if key == old {
                *key = new.clone();
            }
        }
    }

    if !drop_keys.is_empty() {
        order
            .atoms
            .retain(|atom| !drop_keys.iter().any(|key| key == atom_key(atom)));
        order
            .primary
            .retain(|(key, _)| !drop_keys.iter().any(|dropped| dropped == key));
    }
}

fn append_new_programs(order: &mut TrackOrder, programs: &[ProgramRef]) {
    for (idx, program) in programs.iter().enumerate() {
        if anchor_index(order, &program.key).is_some() {
            continue;
        }
        let atom = TrackAtom::Anchor {
            key: program.key.clone(),
            app_key: program.app_key.clone(),
        };
        if !program.pinned {
            order.atoms.push(atom);
            continue;
        }
        let insert_at = pinned_insert_index(order, programs, idx);
        order.atoms.insert(insert_at, atom);
    }
}

/// Finds where a newly appearing pinned program belongs in `order.atoms`, respecting
/// `pinned_apps` order so restored or newly added pins never get dumped after unpinned windows.
fn pinned_insert_index(order: &TrackOrder, programs: &[ProgramRef], idx: usize) -> usize {
    for prev in programs[..idx].iter().rev() {
        if !prev.pinned {
            continue;
        }
        if let Some(pos) = anchor_index(order, &prev.key) {
            let mut after = pos + 1;
            while after < order.atoms.len()
                && matches!(&order.atoms[after], TrackAtom::Window { key, .. } if key == &prev.key)
            {
                after += 1;
            }
            return after;
        }
    }
    for next in &programs[idx + 1..] {
        if !next.pinned {
            continue;
        }
        if let Some(pos) = anchor_index(order, &next.key) {
            return pos;
        }
    }
    0
}

fn collapse(order: &mut TrackOrder) {
    let app_keys: Vec<(String, String)> = order
        .atoms
        .iter()
        .filter_map(|atom| match atom {
            TrackAtom::Anchor { key, app_key } => Some((key.clone(), app_key.clone())),
            TrackAtom::Window { .. } => None,
        })
        .collect();
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for atom in &order.atoms {
        let key = atom_key(atom).to_string();
        if seen.iter().any(|seen_key| seen_key == &key) {
            continue;
        }
        seen.push(key.clone());
        let app_key = app_keys
            .iter()
            .find(|(anchor_key, _)| anchor_key == &key)
            .map(|(_, app_key)| app_key.clone())
            .unwrap_or_default();
        out.push(TrackAtom::Anchor { key, app_key });
    }
    order.atoms = out;
    order.primary.clear();
}

fn expand(order: &mut TrackOrder, programs: &[ProgramRef]) {
    order
        .atoms
        .retain(|atom| matches!(atom, TrackAtom::Anchor { .. }));
    order.primary.clear();
    let keys: Vec<String> = order
        .atoms
        .iter()
        .filter_map(|atom| match atom {
            TrackAtom::Anchor { key, .. } => Some(key.clone()),
            TrackAtom::Window { .. } => None,
        })
        .collect();
    for key in keys {
        let Some(program) = programs.iter().find(|program| program.key == key) else {
            continue;
        };
        if program.hwnds.is_empty() {
            continue;
        }
        let Some(anchor_at) = anchor_index(order, &key) else {
            continue;
        };
        set_primary(order, &key, program.hwnds[0]);
        for (offset, hwnd) in program.hwnds.iter().copied().skip(1).enumerate() {
            order.atoms.insert(
                anchor_at + 1 + offset,
                TrackAtom::Window {
                    hwnd,
                    key: key.clone(),
                },
            );
        }
    }
}

fn sync_separate(order: &mut TrackOrder, programs: &[ProgramRef]) {
    order.atoms.retain(|atom| match atom {
        TrackAtom::Anchor { .. } => true,
        TrackAtom::Window { hwnd, key } => {
            program_hwnds(programs, key).is_some_and(|hwnds| hwnds.contains(hwnd))
        }
    });
    order.primary.retain(|(key, hwnd)| {
        program_hwnds(programs, key).is_some_and(|hwnds| hwnds.contains(hwnd))
    });

    let keys: Vec<String> = order
        .atoms
        .iter()
        .filter_map(|atom| match atom {
            TrackAtom::Anchor { key, .. } => Some(key.clone()),
            TrackAtom::Window { .. } => None,
        })
        .collect();

    for key in keys {
        let Some(hwnds) = program_hwnds(programs, &key) else {
            continue;
        };
        if primary_of(order, &key).is_none_or(|hwnd| !hwnds.contains(&hwnd)) {
            clear_primary(order, &key);
            if let Some(hwnd) = promote_candidate(order, &key, hwnds) {
                order.atoms.retain(|atom| {
                    !matches!(atom, TrackAtom::Window { hwnd: window, key: window_key } if window_key == &key && *window == hwnd)
                });
                set_primary(order, &key, hwnd);
            }
        }
        let mut assigned = loose_hwnds(order, &key);
        if let Some(primary) = primary_of(order, &key) {
            assigned.push(primary);
        }
        let new_hwnds: Vec<isize> = hwnds
            .iter()
            .copied()
            .filter(|hwnd| !assigned.contains(hwnd))
            .collect();
        if new_hwnds.is_empty() {
            continue;
        }
        let Some(anchor_at) = anchor_index(order, &key) else {
            continue;
        };
        let insert = if primary_of(order, &key).is_none() {
            set_primary(order, &key, new_hwnds[0]);
            &new_hwnds[1..]
        } else {
            &new_hwnds[..]
        };
        for (offset, hwnd) in insert.iter().copied().enumerate() {
            order.atoms.insert(
                anchor_at + 1 + offset,
                TrackAtom::Window {
                    hwnd,
                    key: key.clone(),
                },
            );
        }
    }
}

fn promote_candidate(order: &TrackOrder, key: &str, hwnds: &[isize]) -> Option<isize> {
    let anchor = anchor_index(order, key)?;
    let mut best: Option<(usize, isize)> = None;
    for (index, atom) in order.atoms.iter().enumerate() {
        let TrackAtom::Window {
            hwnd,
            key: window_key,
        } = atom
        else {
            continue;
        };
        if window_key != key || !hwnds.contains(hwnd) {
            continue;
        }
        let distance = index.abs_diff(anchor);
        if best.is_none_or(|(best_distance, _)| distance < best_distance) {
            best = Some((distance, *hwnd));
        }
    }
    best.map(|(_, hwnd)| hwnd)
        .or_else(|| hwnds.first().copied())
}

fn program_hwnds<'a>(programs: &'a [ProgramRef], key: &str) -> Option<&'a [isize]> {
    programs
        .iter()
        .find(|program| program.key == key)
        .map(|program| program.hwnds.as_slice())
}

fn loose_hwnds(order: &TrackOrder, key: &str) -> Vec<isize> {
    order
        .atoms
        .iter()
        .filter_map(|atom| match atom {
            TrackAtom::Window {
                hwnd,
                key: window_key,
            } if window_key == key => Some(*hwnd),
            _ => None,
        })
        .collect()
}

fn atom_key(atom: &TrackAtom) -> &str {
    match atom {
        TrackAtom::Anchor { key, .. } | TrackAtom::Window { key, .. } => key,
    }
}

fn anchor_index(order: &TrackOrder, key: &str) -> Option<usize> {
    order.atoms.iter().position(|atom| match atom {
        TrackAtom::Anchor {
            key: anchor_key, ..
        } => anchor_key == key,
        TrackAtom::Window { .. } => false,
    })
}

fn primary_of(order: &TrackOrder, key: &str) -> Option<isize> {
    order
        .primary
        .iter()
        .find(|(primary_key, _)| primary_key == key)
        .map(|(_, hwnd)| *hwnd)
}

fn set_primary(order: &mut TrackOrder, key: &str, hwnd: isize) {
    if let Some((_, stored)) = order
        .primary
        .iter_mut()
        .find(|(primary_key, _)| primary_key == key)
    {
        *stored = hwnd;
    } else {
        order.primary.push((key.to_string(), hwnd));
    }
}

fn clear_primary(order: &mut TrackOrder, key: &str) {
    order.primary.retain(|(primary_key, _)| primary_key != key);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(key: &str, pinned: bool, hwnds: &[isize]) -> ProgramRef {
        ProgramRef {
            key: key.to_string(),
            app_key: key.to_string(),
            pinned,
            hwnds: hwnds.to_vec(),
        }
    }

    fn keys(slots: &[VisualSlot]) -> Vec<String> {
        slots
            .iter()
            .map(|slot| match slot {
                VisualSlot::Group { key } | VisualSlot::Placeholder { key } => key.clone(),
                VisualSlot::Window { hwnd, key, .. } => format!("{key}#{hwnd}"),
            })
            .collect()
    }

    #[test]
    fn mixed_pin_and_unpinned_order_survives_reconcile() {
        let mut order = TrackOrder::new();
        let mut programs = vec![
            program("explorer", true, &[1]),
            program("terminal", true, &[]),
            program("chrome", false, &[3]),
        ];
        let visual = reconcile(&mut order, &programs, TrackMode::Group);
        assert_eq!(keys(&visual), vec!["explorer", "terminal", "chrome"]);

        move_visual(&mut order, 2, 1);
        let visual = reconcile(&mut order, &programs, TrackMode::Group);
        assert_eq!(keys(&visual), vec!["explorer", "chrome", "terminal"]);
        assert_eq!(pin_ids(&order, &programs), vec!["explorer", "terminal"]);

        programs.pop();
        let visual = reconcile(&mut order, &programs, TrackMode::Group);
        assert_eq!(keys(&visual), vec!["explorer", "terminal"]);
    }

    #[test]
    fn separate_mode_can_split_windows_of_one_program() {
        let mut order = TrackOrder::new();
        let programs = vec![
            program("notepad", true, &[1]),
            program("chrome", false, &[10, 11]),
        ];
        let visual = reconcile(&mut order, &programs, TrackMode::Separate);
        assert_eq!(keys(&visual), vec!["notepad#1", "chrome#10", "chrome#11"]);

        let chrome_tail = visual.len() - 1;
        move_visual(&mut order, chrome_tail, 0);
        let visual = reconcile(&mut order, &programs, TrackMode::Separate);
        assert_eq!(keys(&visual), vec!["chrome#11", "notepad#1", "chrome#10"]);
        assert_eq!(pin_ids(&order, &programs), vec!["notepad"]);
    }

    #[test]
    fn dragging_a_later_window_does_not_move_the_pin_anchor() {
        let mut order = TrackOrder::new();
        let programs = vec![
            program("notepad", true, &[1, 2]),
            program("terminal", true, &[]),
        ];
        let visual = reconcile(&mut order, &programs, TrackMode::Separate);
        assert_eq!(keys(&visual), vec!["notepad#1", "notepad#2", "terminal"]);
        assert!(matches!(visual[2], VisualSlot::Placeholder { .. }));

        let grabbed = prepare_drag(&mut order, 0, &programs);
        move_visual(&mut order, grabbed, 2);
        let visual = reconcile(&mut order, &programs, TrackMode::Separate);
        assert_eq!(pin_ids(&order, &programs), vec!["notepad", "terminal"]);
        assert!(matches!(
            visual[0],
            VisualSlot::Window {
                hwnd: 2,
                on_anchor: true,
                ..
            }
        ));
        assert!(visual.iter().any(|slot| matches!(
            slot,
            VisualSlot::Window {
                hwnd: 1,
                on_anchor: false,
                ..
            }
        )));
    }

    #[test]
    fn closed_window_disappears_and_new_program_appends() {
        let mut order = TrackOrder::new();
        let mut programs = vec![program("notepad", true, &[1, 2])];
        reconcile(&mut order, &programs, TrackMode::Separate);
        programs[0].hwnds = vec![1];
        let visual = reconcile(&mut order, &programs, TrackMode::Separate);
        assert_eq!(keys(&visual), vec!["notepad#1"]);

        programs.push(program("chrome", false, &[9]));
        let visual = reconcile(&mut order, &programs, TrackMode::Separate);
        assert_eq!(keys(&visual), vec!["notepad#1", "chrome#9"]);

        programs.pop();
        let visual = reconcile(&mut order, &programs, TrackMode::Group);
        assert_eq!(keys(&visual), vec!["notepad"]);
    }

    #[test]
    fn closed_unpinned_program_is_dropped_and_reopen_appends() {
        let mut order = TrackOrder::new();
        let mut programs = vec![
            program("explorer", true, &[1]),
            program("chrome", false, &[3]),
        ];
        reconcile(&mut order, &programs, TrackMode::Group);
        move_visual(&mut order, 1, 0);
        let visual = reconcile(&mut order, &programs, TrackMode::Group);
        assert_eq!(keys(&visual), vec!["chrome", "explorer"]);

        programs.pop();
        let visual = reconcile(&mut order, &programs, TrackMode::Group);
        assert_eq!(keys(&visual), vec!["explorer"]);

        programs.push(program("chrome", false, &[4]));
        let visual = reconcile(&mut order, &programs, TrackMode::Group);
        assert_eq!(keys(&visual), vec!["explorer", "chrome"]);
    }

    #[test]
    fn later_window_inserts_after_the_pin_slot() {
        let mut order = TrackOrder::new();
        let mut programs = vec![
            program("notepad", true, &[1]),
            program("terminal", true, &[]),
        ];
        reconcile(&mut order, &programs, TrackMode::Separate);
        programs[0].hwnds = vec![1, 2];
        let visual = reconcile(&mut order, &programs, TrackMode::Separate);
        assert_eq!(keys(&visual), vec!["notepad#1", "notepad#2", "terminal"]);
    }

    #[test]
    fn pin_order_persists_only_for_program_order() {
        let pins = vec!["explorer".to_string(), "terminal".to_string()];
        let mut order = TrackOrder::new();
        let programs = vec![
            program("explorer", true, &[1]),
            program("terminal", true, &[2]),
            program("chrome", false, &[3]),
        ];
        reconcile(&mut order, &programs, TrackMode::Group);
        move_visual(&mut order, 1, 0);
        let ids = pin_ids(&order, &programs);
        assert_eq!(ids, vec!["terminal", "explorer"]);
        let stored = order_pins(&pins, &ids, |id| id);
        assert_eq!(stored, vec!["terminal".to_string(), "explorer".to_string()]);

        let mut separate = TrackOrder::new();
        reconcile(&mut separate, &programs, TrackMode::Separate);
        let before = pin_ids(&separate, &programs);
        move_visual(&mut separate, 2, 0);
        assert_eq!(pin_ids(&separate, &programs), before);
    }

    #[test]
    fn mode_switch_collapses_to_first_window_and_expands_there() {
        let mut order = TrackOrder::new();
        let programs = vec![
            program("notepad", true, &[1]),
            program("chrome", false, &[10, 11]),
        ];
        reconcile(&mut order, &programs, TrackMode::Separate);
        move_visual(&mut order, 2, 0);
        let collapsed = reconcile(&mut order, &programs, TrackMode::Group);
        assert_eq!(keys(&collapsed), vec!["chrome", "notepad"]);

        let expanded = reconcile(&mut order, &programs, TrackMode::Separate);
        assert_eq!(keys(&expanded), vec!["chrome#10", "chrome#11", "notepad#1"]);
    }

    #[test]
    fn escape_restores_the_order_from_pointer_down() {
        let mut order = TrackOrder::new();
        let programs = vec![
            program("explorer", true, &[1]),
            program("terminal", true, &[]),
            program("chrome", false, &[3]),
        ];
        let original = reconcile(&mut order, &programs, TrackMode::Group);
        let snapshot = order.clone();
        move_visual(&mut order, 2, 0);
        assert_ne!(
            keys(&reconcile(&mut order, &programs, TrackMode::Group)),
            keys(&original)
        );
        order = snapshot;
        assert_eq!(
            keys(&reconcile(&mut order, &programs, TrackMode::Group)),
            keys(&original)
        );
    }

    #[test]
    fn threshold_and_midline_follow_the_pointer() {
        assert!(!past_drag_threshold(5.9, 0.0));
        assert!(past_drag_threshold(6.0, 0.0));
        assert!(!past_drag_threshold(4.0, 4.0));
        assert!(past_drag_threshold(5.0, 4.0));

        // Equal 160 px slots, 6 px gaps. Midlines are 80, 246, 412.
        let spans = [(0.0, 160.0), (166.0, 326.0), (332.0, 492.0)];
        // Clicking and dragging inside the right half of slot 0 must NOT swap early.
        assert_eq!(index_at_pointer(120.0, 0, &spans), 0);
        assert_eq!(index_at_pointer(155.0, 0, &spans), 0);
        assert_eq!(index_at_pointer(246.0 + SWAP_HYSTERESIS_PX, 0, &spans), 0);
        assert_eq!(
            index_at_pointer(246.0 + SWAP_HYSTERESIS_PX + 0.5, 0, &spans),
            1
        );
        assert_eq!(
            index_at_pointer(412.0 + SWAP_HYSTERESIS_PX + 0.5, 0, &spans),
            2
        );
        assert_eq!(index_at_pointer(500.0, 0, &spans), 2);

        // Symmetric going left from slot 1 across slot 0's midline (80).
        assert_eq!(index_at_pointer(200.0, 1, &spans), 1);
        assert_eq!(index_at_pointer(80.0 - SWAP_HYSTERESIS_PX, 1, &spans), 1);
        assert_eq!(
            index_at_pointer(80.0 - SWAP_HYSTERESIS_PX - 0.5, 1, &spans),
            0
        );
    }

    #[test]
    fn unequal_widths_do_not_oscillate_at_the_boundary() {
        // Pinned square (40 px) beside an unpinned title (160 px), 4 px gap.
        let square_then_long = [(100.0, 140.0), (144.0, 304.0)];
        let long_then_square = [(100.0, 260.0), (264.0, 304.0)];
        let gap = 142.0;

        // Dragging square right crosses title's current midline (224) + hysteresis.
        let right_line = 224.0;
        assert_eq!(index_at_pointer(120.0, 0, &square_then_long), 0);
        assert_eq!(index_at_pointer(gap, 0, &square_then_long), 0);
        assert_eq!(index_at_pointer(gap, 1, &square_then_long), 1);
        assert_eq!(index_at_pointer(right_line, 0, &square_then_long), 0);
        assert_eq!(
            index_at_pointer(right_line + SWAP_HYSTERESIS_PX, 0, &square_then_long),
            0
        );
        let forward = right_line + SWAP_HYSTERESIS_PX + 1.0;
        assert_eq!(index_at_pointer(forward, 0, &square_then_long), 1);
        // After swapping, title sits at 100..260 (midline 180); same pointer stays at 1.
        assert_eq!(index_at_pointer(forward, 1, &long_then_square), 1);

        // Dragging square back left crosses title's current midline (180) - hysteresis.
        let left_line = 180.0;
        assert_eq!(index_at_pointer(left_line, 1, &long_then_square), 1);
        assert_eq!(
            index_at_pointer(left_line - SWAP_HYSTERESIS_PX, 1, &long_then_square),
            1
        );
        let back = left_line - SWAP_HYSTERESIS_PX - 1.0;
        assert_eq!(index_at_pointer(back, 1, &long_then_square), 0);
        // After swapping back, title sits at 144..304 (midline 224); same pointer stays at 0.
        assert_eq!(index_at_pointer(back, 0, &square_then_long), 0);

        // Dragging long title (100..260) right past square (264..304, midline 284):
        // clicking/dragging in title's right half (e.g. 220..260) stays at 0 until 284 + hysteresis.
        assert_eq!(index_at_pointer(240.0, 0, &long_then_square), 0);
        assert_eq!(
            index_at_pointer(284.0 + SWAP_HYSTERESIS_PX, 0, &long_then_square),
            0
        );
        let long_forward = 284.0 + SWAP_HYSTERESIS_PX + 1.0;
        assert_eq!(index_at_pointer(long_forward, 0, &long_then_square), 1);
        assert_eq!(index_at_pointer(long_forward, 1, &square_then_long), 1);
    }

    #[test]
    fn reconcile_is_stable_when_nothing_changed() {
        let mut order = TrackOrder::new();
        let programs = vec![program("explorer", true, &[1, 2])];
        let first = reconcile(&mut order, &programs, TrackMode::Separate);
        let second = reconcile(&mut order, &programs, TrackMode::Separate);
        assert_eq!(first, second);
    }

    #[test]
    fn renaming_a_pin_keeps_its_session_slot() {
        let mut order = TrackOrder::new();
        let running = vec![program("chrome", false, &[3])];
        reconcile(&mut order, &running, TrackMode::Group);
        let pinned = vec![ProgramRef {
            key: "pin-chrome".to_string(),
            app_key: "chrome".to_string(),
            pinned: true,
            hwnds: vec![3],
        }];
        let visual = reconcile(&mut order, &pinned, TrackMode::Group);
        assert_eq!(keys(&visual), vec!["pin-chrome"]);
        assert_eq!(pin_ids(&order, &pinned), vec!["pin-chrome"]);
    }

    #[test]
    fn restored_pins_rejoin_pin_order_ahead_of_unpinned_windows() {
        let mut order = TrackOrder::new();
        let full = vec![
            program("explorer", true, &[]),
            program("antigravity", true, &[1]),
            program("firefox", true, &[2, 3]),
            program("terminal", true, &[]),
            program("notepad", false, &[4]),
            program("vscode", false, &[5]),
        ];
        let initial = reconcile(&mut order, &full, TrackMode::Separate);
        assert_eq!(
            keys(&initial),
            vec![
                "explorer",
                "antigravity#1",
                "firefox#2",
                "firefox#3",
                "terminal",
                "notepad#4",
                "vscode#5",
            ]
        );

        // Simulate a transient config reload with empty pinned_apps:
        // running apps survive via app_key, closed pins are temporarily dropped.
        let transient_no_pins = vec![
            program("antigravity", false, &[1]),
            program("firefox", false, &[2, 3]),
            program("notepad", false, &[4]),
            program("vscode", false, &[5]),
        ];
        reconcile(&mut order, &transient_no_pins, TrackMode::Separate);

        // Once pinned_apps returns, the two closed pins rejoin their saved slots
        // before unpinned running windows instead of appending at the tail.
        let restored = reconcile(&mut order, &full, TrackMode::Separate);
        assert_eq!(
            keys(&restored),
            vec![
                "explorer",
                "antigravity#1",
                "firefox#2",
                "firefox#3",
                "terminal",
                "notepad#4",
                "vscode#5",
            ]
        );
    }
}

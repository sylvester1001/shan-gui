//! Optimistic click focus state and window snapshot diffing.

use std::sync::Arc;
use std::time::Instant;

use crate::taskbar::tasks::TaskWindowItem;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PendingFocus {
    pub(super) hwnd_raw: isize,
    pub(super) expect_active: bool,
    pub(super) deadline: Instant,
}

pub(super) type WindowSnapshot = Vec<(isize, String, String, bool, bool, bool, usize)>;

pub(super) fn snapshot_windows(items: &[TaskWindowItem]) -> WindowSnapshot {
    items
        .iter()
        .map(|w| {
            (
                w.hwnd_raw,
                w.app_key.clone(),
                w.title.clone(),
                w.is_active,
                w.is_minimized,
                w.is_uac,
                w.icon.as_ref().map_or(0, |img| Arc::as_ptr(img) as usize),
            )
        })
        .collect()
}

pub(super) fn apply_focus_override(
    items: &mut [TaskWindowItem],
    hwnd_raw: isize,
    expect_active: bool,
) {
    for w in items.iter_mut() {
        if expect_active {
            w.is_active = w.hwnd_raw == hwnd_raw;
            if w.is_active {
                w.is_minimized = false;
            }
        } else if w.hwnd_raw == hwnd_raw {
            w.is_active = false;
            w.is_minimized = true;
        }
    }
}

/// Suppress stale foreground/iconic snapshots briefly after async click activation/minimize.
pub(super) fn reconcile_pending_focus(
    pending: &mut Option<PendingFocus>,
    items: &mut [TaskWindowItem],
    now: Instant,
) {
    let Some(p) = *pending else {
        return;
    };
    let settled = items
        .iter()
        .find(|w| w.hwnd_raw == p.hwnd_raw)
        .map(|w| w.is_active == p.expect_active)
        .unwrap_or(true);
    if settled || now >= p.deadline {
        *pending = None;
        return;
    }
    apply_focus_override(items, p.hwnd_raw, p.expect_active);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn fake_item(hwnd_raw: isize, is_active: bool, is_minimized: bool) -> TaskWindowItem {
        TaskWindowItem {
            hwnd_raw,
            app_key: format!("app-{hwnd_raw}"),
            aumid: None,
            exe_path: None,
            is_packaged: false,
            relaunch_command: None,
            title: format!("win-{hwnd_raw}"),
            is_active,
            is_minimized,
            is_uac: false,
            icon: None,
        }
    }

    #[test]
    fn pending_focus_suppresses_stale_poll_until_settled_or_expired() {
        let now = Instant::now();
        let deadline = now + Duration::from_millis(260);
        let mut pending = Some(PendingFocus {
            hwnd_raw: 2,
            expect_active: true,
            deadline,
        });

        // Stale poll still shows window 1 active and window 2 minimized: hold optimistic state.
        let mut stale = vec![fake_item(1, true, false), fake_item(2, false, true)];
        reconcile_pending_focus(&mut pending, &mut stale, now + Duration::from_millis(50));
        assert!(pending.is_some());
        assert!(!stale[0].is_active);
        assert!(stale[1].is_active && !stale[1].is_minimized);

        // Once OS poll reflects window 2 active, pending focus clears cleanly.
        let mut settled = vec![fake_item(1, false, false), fake_item(2, true, false)];
        reconcile_pending_focus(&mut pending, &mut settled, now + Duration::from_millis(120));
        assert!(pending.is_none());

        // Expired pending focus also clears cleanly without forcing stale state.
        let mut expired_pending = Some(PendingFocus {
            hwnd_raw: 2,
            expect_active: true,
            deadline,
        });
        let mut still_old = vec![fake_item(1, true, false), fake_item(2, false, true)];
        reconcile_pending_focus(&mut expired_pending, &mut still_old, deadline);
        assert!(expired_pending.is_none());
        assert!(still_old[0].is_active);
    }
}

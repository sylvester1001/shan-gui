//! Menu-slot coordination and label helpers shared by glass menus.

use std::sync::atomic::{AtomicU64, Ordering};

use super::diag;

static NEXT_MENU_TOKEN: AtomicU64 = AtomicU64::new(1);
static ACTIVE_MENU_TOKEN: AtomicU64 = AtomicU64::new(0);

pub(super) fn truncate_menu_label(label: &str, max_chars: usize) -> String {
    let mut chars = label.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

/// Immediately claims ownership for a new glass menu request without blocking
/// the GPUI UI thread or allowing a stale token to starve later clicks.
pub(super) fn claim_menu_token() -> u64 {
    let token = NEXT_MENU_TOKEN.fetch_add(1, Ordering::AcqRel).max(1);
    let prev = ACTIVE_MENU_TOKEN.swap(token, Ordering::AcqRel);
    if prev != 0 {
        diag::trace("slot", || {
            format!("preempt prev_token={prev} -> token={token}")
        });
    }
    token
}

pub(super) fn is_current_token(token: u64) -> bool {
    token != 0 && ACTIVE_MENU_TOKEN.load(Ordering::Acquire) == token
}

pub(super) fn release_menu_token(token: u64) {
    if token != 0 {
        let _ = ACTIVE_MENU_TOKEN.compare_exchange(token, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

pub(crate) fn is_menu_open() -> bool {
    ACTIVE_MENU_TOKEN.load(Ordering::Acquire) != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preempted_token_release_never_clears_newer_menu_token() {
        let t1 = claim_menu_token();
        assert!(is_current_token(t1));

        let t2 = claim_menu_token();
        assert_ne!(t1, t2);
        assert!(!is_current_token(t1));
        assert!(is_current_token(t2));

        // Late drop of t1 must not clear t2.
        release_menu_token(t1);
        assert!(is_current_token(t2));

        release_menu_token(t2);
        assert!(!is_current_token(t2));
    }
}

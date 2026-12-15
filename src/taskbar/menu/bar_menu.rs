//! Empty-bar right-click menu (settings, native taskbar takeover, quit).

use std::future::Future;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Poll, Waker};

use super::host;
use super::model::GlassRow;
use crate::taskbar::popup::MenuAnchor;
use crate::theme::MenuLook;

static BAR_CONFIG_DIRTY: AtomicBool = AtomicBool::new(false);
static BAR_CONFIG_WAKER: Mutex<Option<Waker>> = Mutex::new(None);
static BAR_OPEN_SETTINGS_REQUESTED: AtomicBool = AtomicBool::new(false);
static BAR_TOGGLE_TAKEOVER_REQUESTED: AtomicBool = AtomicBool::new(false);
static BAR_QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);

const CMD_OPEN_SETTINGS: usize = 1;
const CMD_TOGGLE_TAKEOVER: usize = 2;
const CMD_QUIT_BAR: usize = 3;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BarMenuActions {
    pub open_settings: bool,
    pub toggle_takeover: bool,
    pub quit: bool,
}

pub fn take_bar_config_dirty() -> bool {
    BAR_CONFIG_DIRTY.swap(false, Ordering::AcqRel)
}

pub fn mark_bar_config_dirty() {
    BAR_CONFIG_DIRTY.store(true, Ordering::Release);
    if let Some(waker) = BAR_CONFIG_WAKER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        waker.wake();
    }
}

/// Resolves immediately whenever `mark_bar_config_dirty()` is signaled from any thread,
/// eliminating 150ms poll latency for theme/config changes.
pub fn wait_bar_config_dirty() -> impl Future<Output = ()> {
    std::future::poll_fn(|cx| {
        if BAR_CONFIG_DIRTY.load(Ordering::Acquire) {
            return Poll::Ready(());
        }
        *BAR_CONFIG_WAKER.lock().unwrap_or_else(|e| e.into_inner()) = Some(cx.waker().clone());
        if BAR_CONFIG_DIRTY.load(Ordering::Acquire) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
}

pub fn take_bar_menu_actions() -> BarMenuActions {
    BarMenuActions {
        open_settings: BAR_OPEN_SETTINGS_REQUESTED.swap(false, Ordering::AcqRel),
        toggle_takeover: BAR_TOGGLE_TAKEOVER_REQUESTED.swap(false, Ordering::AcqRel),
        quit: BAR_QUIT_REQUESTED.swap(false, Ordering::AcqRel),
    }
}

fn bar_menu_rows(takeover_active: bool) -> Vec<GlassRow> {
    let takeover_label = if takeover_active {
        "切换显示原生任务栏"
    } else {
        "接管并隐藏原生任务栏"
    };
    vec![
        GlassRow::item(CMD_OPEN_SETTINGS, "任务栏设置", true, false),
        GlassRow::separator(),
        GlassRow::item(CMD_TOGGLE_TAKEOVER, takeover_label, true, false),
        GlassRow::item(CMD_QUIT_BAR, "退出任务栏", true, false),
    ]
}

fn dispatch_bar_menu_command(cmd: usize) {
    match cmd {
        CMD_OPEN_SETTINGS => BAR_OPEN_SETTINGS_REQUESTED.store(true, Ordering::Release),
        CMD_TOGGLE_TAKEOVER => BAR_TOGGLE_TAKEOVER_REQUESTED.store(true, Ordering::Release),
        CMD_QUIT_BAR => BAR_QUIT_REQUESTED.store(true, Ordering::Release),
        _ => {}
    }
}

/// Shows the Liquid Glass context menu when right-clicking an empty area of the bar.
pub fn request_bar_settings_menu(takeover_active: bool, anchor: MenuAnchor, look: MenuLook) {
    let rows = bar_menu_rows(takeover_active);
    host::open_glass_menu(rows, anchor, look, dispatch_bar_menu_command);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_menu_rows_switch_takeover_label() {
        let active_rows = bar_menu_rows(true);
        assert_eq!(active_rows.len(), 4);
        assert_eq!(active_rows[0].label, "任务栏设置");
        assert!(active_rows[1].separator);
        assert_eq!(active_rows[2].label, "切换显示原生任务栏");
        assert_eq!(active_rows[3].label, "退出任务栏");

        let inactive_rows = bar_menu_rows(false);
        assert_eq!(inactive_rows[2].label, "接管并隐藏原生任务栏");
    }

    #[test]
    fn dispatch_sets_and_clears_requested_action() {
        let _ = take_bar_menu_actions();

        dispatch_bar_menu_command(CMD_OPEN_SETTINGS);
        assert_eq!(
            take_bar_menu_actions(),
            BarMenuActions {
                open_settings: true,
                toggle_takeover: false,
                quit: false,
            }
        );
        assert_eq!(take_bar_menu_actions(), BarMenuActions::default());
    }
}

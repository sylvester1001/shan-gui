//! Empty-bar right-click menu (Task Manager & Taskbar Settings, matching Windows 11)
//! and ShanGui's tray icon menu (Settings, native taskbar toggle, Quit).

use std::future::Future;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Poll, Waker};

use super::host;
use super::model::GlassRow;
use super::start_menu;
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
const CMD_TASK_MANAGER: usize = 4;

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

/// Empty-bar right-click menu matching native Windows 11 (Task Manager + Taskbar Settings).
fn bar_menu_rows() -> Vec<GlassRow> {
    vec![
        GlassRow::item(CMD_TASK_MANAGER, "任务管理器", true, false),
        GlassRow::item(CMD_OPEN_SETTINGS, "任务栏设置", true, false),
    ]
}

/// ShanGui tray icon right-click menu (Settings, native taskbar toggle, Quit).
fn tray_menu_rows(takeover_active: bool) -> Vec<GlassRow> {
    let takeover_label = if takeover_active {
        "切换显示原生任务栏"
    } else {
        "接管并隐藏原生任务栏"
    };
    vec![
        GlassRow::item(CMD_OPEN_SETTINGS, "任务栏设置", true, false),
        GlassRow::separator(),
        GlassRow::item(CMD_TOGGLE_TAKEOVER, takeover_label, true, false),
        GlassRow::item(CMD_QUIT_BAR, "退出山鬼", true, false),
    ]
}

fn dispatch_bar_menu_command(cmd: usize) {
    match cmd {
        CMD_TASK_MANAGER => start_menu::open_task_manager(),
        CMD_OPEN_SETTINGS => BAR_OPEN_SETTINGS_REQUESTED.store(true, Ordering::Release),
        CMD_TOGGLE_TAKEOVER => BAR_TOGGLE_TAKEOVER_REQUESTED.store(true, Ordering::Release),
        CMD_QUIT_BAR => BAR_QUIT_REQUESTED.store(true, Ordering::Release),
        _ => {}
    }
}

/// Shows the Liquid Glass context menu when right-clicking an empty area of the bar.
pub fn request_bar_settings_menu(anchor: MenuAnchor, look: MenuLook) {
    let rows = bar_menu_rows();
    host::open_glass_menu(rows, anchor, look, dispatch_bar_menu_command);
}

/// Shows ShanGui's tray icon context menu on `PlateSlot::Primary` (when invoked from the
/// main taskbar or Windows native tray).
pub fn request_tray_icon_menu(takeover_active: bool, anchor: MenuAnchor, look: MenuLook) {
    let rows = tray_menu_rows(takeover_active);
    host::open_glass_menu(rows, anchor, look, dispatch_bar_menu_command);
}

/// Shows ShanGui's tray icon context menu on `PlateSlot::Secondary` while keeping the
/// `^` tray overflow grid open on `PlateSlot::Primary`.
pub fn request_tray_icon_menu_attached(
    takeover_active: bool,
    anchor: MenuAnchor,
    look: MenuLook,
    shared_token: u64,
) {
    let rows = tray_menu_rows(takeover_active);
    host::open_glass_menu_attached(rows, anchor, look, shared_token, |cmd| {
        crate::taskbar::shell::tray_overflow::close_now();
        dispatch_bar_menu_command(cmd);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_bar_menu_matches_native_win11_items() {
        let rows = bar_menu_rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].label, "任务管理器");
        assert_eq!(rows[1].label, "任务栏设置");
    }

    #[test]
    fn tray_menu_rows_switch_takeover_label() {
        let active_rows = tray_menu_rows(true);
        assert_eq!(active_rows.len(), 4);
        assert_eq!(active_rows[0].label, "任务栏设置");
        assert!(active_rows[1].separator);
        assert_eq!(active_rows[2].label, "切换显示原生任务栏");
        assert_eq!(active_rows[3].label, "退出山鬼");

        let inactive_rows = tray_menu_rows(false);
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

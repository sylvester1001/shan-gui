use std::sync::Arc;

use gpui::RenderImage;

#[cfg(target_os = "windows")]
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
    VIRTUAL_KEY, VK_ESCAPE, VK_LWIN, VK_S, VK_TAB,
};

use super::tasks::{
    extract_aumid_icon, extract_file_icon, extract_search_glyph, extract_task_view_glyph,
    extract_windows_logo,
};
use crate::config::{BarConfig, PinnedAppConfig};

#[derive(Clone, Debug)]
pub enum PinnedAction {
    StartMenu,
    Search,
    TaskView,
    LaunchPin(PinnedAppConfig),
}

#[derive(Clone)]
pub struct PinnedItem {
    pub id: String,
    pub label: String,
    pub action: PinnedAction,
    pub icon: Option<Arc<RenderImage>>,
}

/// Start stays. Search and task view follow `BarConfig` so a later settings window
/// can hide them by saving those two flags. Running windows stay in the task zone.
pub fn items_for_config(cfg: &BarConfig) -> Vec<PinnedItem> {
    let mut items = vec![PinnedItem {
        id: "pin-start".to_string(),
        label: "开始".to_string(),
        action: PinnedAction::StartMenu,
        icon: extract_windows_logo().or_else(|| {
            log::warn!("[shell-icon] Windows logo unavailable, using drawn fallback");
            None
        }),
    }];
    if cfg.show_search_button {
        items.push(PinnedItem {
            id: "pin-search".to_string(),
            label: "搜索".to_string(),
            action: PinnedAction::Search,
            icon: extract_search_glyph().or_else(|| {
                log::warn!("[shell-icon] search glyph unavailable, using drawn fallback");
                None
            }),
        });
    }
    if cfg.show_task_view_button {
        items.push(PinnedItem {
            id: "pin-task-view".to_string(),
            label: "任务视图".to_string(),
            action: PinnedAction::TaskView,
            icon: extract_task_view_glyph().or_else(|| {
                log::warn!("[shell-icon] task view glyph unavailable, using drawn fallback");
                None
            }),
        });
    }
    for app in &cfg.pinned_apps {
        items.push(item_from_pin(app));
    }
    items
}

fn item_from_pin(app: &PinnedAppConfig) -> PinnedItem {
    let icon = app
        .aumid
        .as_deref()
        .filter(|aumid| !aumid.is_empty())
        .and_then(extract_aumid_icon)
        .or_else(|| {
            app.exe_path
                .as_deref()
                .filter(|path| !path.is_empty())
                .and_then(extract_file_icon)
        });
    PinnedItem {
        id: format!("pin-{}", app.id),
        label: app.name.clone(),
        action: PinnedAction::LaunchPin(app.clone()),
        icon,
    }
}

pub fn execute_pinned_action(action: &PinnedAction) {
    use crate::win32::{
        FLYOUT_SEARCH, FLYOUT_START_MENU, current_foreground_flyout, take_flyout_at_press,
    };
    match action {
        PinnedAction::StartMenu => {
            let at_press = take_flyout_at_press(600);
            let now = current_foreground_flyout();
            // Mouse-down already light-dismissed Start: this click means "close", so do nothing.
            if at_press == FLYOUT_START_MENU && now != FLYOUT_START_MENU {
                return;
            }
            // Win toggles Start closed when open, and switches from Search to Start.
            trigger_start_menu();
            if now != FLYOUT_START_MENU {
                if let Some(bottom) = crate::taskbar::shell_bar::target_workarea_bottom() {
                    std::thread::Builder::new()
                        .name("lift-start".into())
                        .spawn(move || {
                            for delay_ms in [30u64, 140] {
                                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                                crate::taskbar::flyout::lift_start_menu_if_needed(bottom);
                            }
                        })
                        .ok();
                }
            }
        }
        PinnedAction::Search => {
            let at_press = take_flyout_at_press(600);
            let now = current_foreground_flyout();
            if now == FLYOUT_SEARCH {
                // Win+S re-opens Search instead of toggling it, so close it with Esc.
                dismiss_active_flyout();
            } else if at_press == FLYOUT_SEARCH {
                // Already dismissed by the mouse-down.
            } else {
                // Send Win+S directly even when Start is open so Windows cross-animates Search
                // immediately over Start's slide-down exit animation instead of waiting for Start
                // to finish cloaking first.
                trigger_search();
            }
        }
        PinnedAction::TaskView => trigger_task_view(),
        PinnedAction::LaunchPin(app) => crate::taskbar::launch::launch(app),
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn send_key_chord(keys: &[VIRTUAL_KEY]) {
    let mut inputs = Vec::with_capacity(keys.len() * 2);
    for &vk in keys {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: KEYBD_EVENT_FLAGS(0),
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    for &vk in keys.iter().rev() {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    unsafe {
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

#[cfg(target_os = "windows")]
pub fn trigger_start_menu() {
    send_key_chord(&[VK_LWIN]);
}

#[cfg(target_os = "windows")]
pub fn trigger_search() {
    send_key_chord(&[VK_LWIN, VK_S]);
}

#[cfg(target_os = "windows")]
pub fn trigger_task_view() {
    send_key_chord(&[VK_LWIN, VK_TAB]);
}

#[cfg(target_os = "windows")]
pub fn dismiss_active_flyout() {
    send_key_chord(&[VK_ESCAPE]);
}

#[cfg(not(target_os = "windows"))]
pub fn trigger_start_menu() {}

#[cfg(not(target_os = "windows"))]
pub fn trigger_search() {}

#[cfg(not(target_os = "windows"))]
pub fn trigger_task_view() {}

#[cfg(not(target_os = "windows"))]
pub fn dismiss_active_flyout() {}

use std::sync::Arc;

use gpui::RenderImage;

#[cfg(target_os = "windows")]
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
    VIRTUAL_KEY, VK_ESCAPE, VK_LWIN, VK_S,
};

use super::win_list::extract_file_icon;

#[derive(Clone, Debug)]
pub enum PinnedAction {
    StartMenu,
    Search,
    LaunchExe(String),
}

#[derive(Clone)]
pub struct PinnedItem {
    pub id: &'static str,
    pub label: &'static str,
    pub action: PinnedAction,
    pub icon: Option<Arc<RenderImage>>,
}

pub fn default_pinned_items() -> Vec<PinnedItem> {
    let explorer_icon = extract_file_icon(r"C:\Windows\explorer.exe");
    vec![
        PinnedItem {
            id: "pin-start",
            label: "Start",
            action: PinnedAction::StartMenu,
            icon: None,
        },
        PinnedItem {
            id: "pin-search",
            label: "Search",
            action: PinnedAction::Search,
            icon: None,
        },
        PinnedItem {
            id: "pin-files",
            label: "Files",
            action: PinnedAction::LaunchExe("explorer.exe".to_string()),
            icon: explorer_icon,
        },
    ]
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
            } else if now == FLYOUT_START_MENU || at_press == FLYOUT_START_MENU {
                // On a WS_EX_NOACTIVATE bar, clicking Search does not dismiss Start on its own,
                // so explicitly close Start first and send Win+S once Start is cloaked.
                if now == FLYOUT_START_MENU {
                    trigger_start_menu();
                }
                std::thread::Builder::new()
                    .name("open-search-after-start".into())
                    .spawn(|| {
                        for _ in 0..30 {
                            if !crate::taskbar::flyout::start_menu_shown() {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(15));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(40));
                        trigger_search();
                    })
                    .ok();
            } else {
                trigger_search();
            }
        }
        PinnedAction::LaunchExe(cmd) => {
            if let Err(err) = std::process::Command::new(cmd).spawn() {
                log::warn!("Failed to launch {cmd}: {err}");
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn send_key_chord(keys: &[VIRTUAL_KEY]) {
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
pub fn dismiss_active_flyout() {
    send_key_chord(&[VK_ESCAPE]);
}

#[cfg(not(target_os = "windows"))]
pub fn trigger_start_menu() {}

#[cfg(not(target_os = "windows"))]
pub fn trigger_search() {}

#[cfg(not(target_os = "windows"))]
pub fn dismiss_active_flyout() {}

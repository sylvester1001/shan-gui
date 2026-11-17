use std::sync::Arc;

use gpui::RenderImage;

#[cfg(target_os = "windows")]
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
    VIRTUAL_KEY, VK_LWIN, VK_S,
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
    match action {
        PinnedAction::StartMenu => trigger_start_menu(),
        PinnedAction::Search => trigger_search(),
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

#[cfg(not(target_os = "windows"))]
pub fn trigger_start_menu() {}

#[cfg(not(target_os = "windows"))]
pub fn trigger_search() {}

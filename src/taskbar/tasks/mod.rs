//! Task-window domain: enumeration, identity/icons, grouping, and activation.
//!
//! Layers (low → high): `win_util` → `identity` / `icons` → `uac` → `enumerate`;
//! `model` is pure data; `control` performs activation / minimize.

mod action;
mod control;
mod elevation;
mod enumerate;
mod foreground;
pub(crate) mod icons;
mod identity;
mod model;
mod picture;
mod route;
mod sampler;
mod shell_glyphs;
mod uac;
mod win_util;

pub use action::WindowAction;
pub(crate) use action::{DirectController, WindowController};
pub use control::{
    activate_or_toggle_minimize, activate_window_foreground, notify_window_state_event,
    perform_action,
};
pub(crate) use elevation::{self_is_elevated, window_needs_broker};
pub(crate) use enumerate::is_valid_task_window;
pub use foreground::{clear_last_external_fg, record_external_foreground, set_last_external_fg};
pub use icons::{extract_aumid_icon, extract_file_icon};
pub use model::{
    ClickOutcome, TaskAppGroup, TaskWindowItem, group_windows_by_app, stabilize_window_order,
};
pub use picture::load_picture;
pub use sampler::{
    current_window_sample, request_window_sample, start_window_sampler, wait_first_window_sample,
    window_sample_generation,
};
pub use shell_glyphs::{bundled_icon, search_icon_png, system_uses_light_theme};
pub use uac::{NativeButtonTarget, native_button_exact, native_button_matches};

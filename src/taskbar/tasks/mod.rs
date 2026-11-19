//! Task-window domain: enumeration, identity/icons, grouping, and activation.
//!
//! Layers (low → high): `win_util` → `identity` / `icons` → `uac` → `enumerate`;
//! `model` is pure data; `control` performs activation / minimize.

mod control;
mod enumerate;
mod foreground;
mod icons;
mod identity;
mod model;
mod uac;
mod win_util;

pub use control::{activate_or_toggle_minimize, activate_window_foreground};
pub use enumerate::enumerate_taskbar_windows;
pub(crate) use foreground::LAST_EXTERNAL_FG;
pub use foreground::record_external_foreground;
pub use icons::{IconCache, extract_file_icon};
pub use model::{
    ClickOutcome, TaskAppGroup, TaskWindowItem, group_windows_by_app_ordered,
    stabilize_window_order,
};
pub use uac::{NativeButtonTarget, native_button_exact, native_button_matches};

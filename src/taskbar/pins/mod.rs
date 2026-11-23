//! Pinned applications and the unified app track.

mod native_import;
mod track;

pub(crate) use native_import::import_native_pins_if_needed;
pub use track::{
    TrackEntry, TrackMenuAction, apply_pin, apply_unpin, can_launch, launch_config_from_windows,
    merge_pinned_and_running, track_menu_actions, track_summary,
};

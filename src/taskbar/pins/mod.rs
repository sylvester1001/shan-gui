//! Pinned applications and the unified app track.

mod native_import;
mod order;
mod track;

pub(crate) use native_import::import_native_pins_if_needed;
pub use order::{
    ProgramRef, TrackMode, TrackOrder, VisualSlot, index_at_pointer, move_visual, order_pins,
    past_drag_threshold, pin_ids, prepare_drag, reconcile,
};
pub use track::{
    TrackMenuAction, apply_pin, apply_unpin, can_launch, launch_config_from_windows,
    merge_pinned_and_running, preview_window_menu_actions, track_menu_actions, track_summary,
};

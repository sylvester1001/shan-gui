//! Native Windows Jump List reader (`.automaticDestinations-ms` & `.customDestinations-ms`).
//!
//! Extracts per-app Pinned, Custom Category, Recent/Frequent, and Task entries with
//! their real localized titles, cached icons, and click-launch targets.

mod aumid_index;
mod dest_list;
pub mod hash;
mod icons;
mod launch;
mod model;
mod parse;
mod reader;

pub use aumid_index::warm_aumid_index_async;
pub use icons::resolve_jump_icon;
pub use launch::launch_jump_target;
pub use model::{JumpIconSpec, JumpLaunchTarget};
pub use reader::load_jump_list_deferred;

//! Native Windows Jump List reader (`.automaticDestinations-ms` & `.customDestinations-ms`).
//!
//! Extracts per-app Pinned, Custom Category, Recent/Frequent, and Task entries with
//! their real localized titles, cached icons, and click-launch targets.

mod dest_list;
pub mod hash;
mod reader;

pub use reader::{JumpLaunchTarget, launch_jump_target, load_jump_list, warm_aumid_index_async};

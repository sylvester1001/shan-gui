//! Low-level Windows platform helpers with zero upward dependency on application modules.
//!
//! Callers use explicit submodule paths (`crate::win32::<submodule>::<item>`).

#[cfg(windows)]
pub(crate) mod com;
#[cfg(windows)]
pub(crate) mod dwm;
#[cfg(windows)]
pub(crate) mod icon;
#[cfg(windows)]
pub(crate) mod known_folders;
#[cfg(windows)]
pub(crate) mod window;
#[cfg(windows)]
pub(crate) mod wstr;

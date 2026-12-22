//! Elevated helper process.
//!
//! The UI stays at medium integrity. A high-integrity copy of this executable
//! accepts window actions over a per-user named pipe. It cannot launch programs
//! or send arbitrary messages.

mod client;
mod identity;
mod pipe_security;
mod protocol;
mod server;

pub use client::{is_available, send, send_tray_click};
pub use protocol::TrayClickRequest;
pub use server::run_broker_process;

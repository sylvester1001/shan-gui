//! UI-side pipe client. Calls here block; the taskbar must invoke them off the UI thread.

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::sync::mpsc;
use std::time::Duration;

use windows::{
    Win32::{
        Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT, GetLastError, HANDLE,
        },
        System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW},
    },
    core::HSTRING,
};

use super::identity::{is_trusted_peer, pipe_name};
use super::protocol::{self, ErrCode, Request};
use crate::taskbar::tasks::{WindowAction, WindowController};

#[derive(Debug)]
pub enum BrokerError {
    Unavailable,
    Untrusted,
    Timeout,
    Busy,
    Rejected(ErrCode),
    Io(io::Error),
}

impl std::fmt::Display for BrokerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => write!(f, "broker pipe is not available"),
            Self::Untrusted => write!(f, "broker peer failed the image check"),
            Self::Timeout => write!(f, "broker request timed out"),
            Self::Busy => write!(f, "broker pipe stayed busy"),
            Self::Rejected(code) => write!(f, "broker rejected the request: {code}"),
            Self::Io(err) => write!(f, "broker io: {err}"),
        }
    }
}

impl std::error::Error for BrokerError {}

/// `WaitNamedPipeW` with a zero timeout: missing pipe is false, a busy or free pipe is true.
pub fn is_available() -> bool {
    let Ok(name) = pipe_name() else {
        return false;
    };
    let wide = HSTRING::from(&name);
    let ready = unsafe { WaitNamedPipeW(&wide, 0) };
    if ready.as_bool() {
        return true;
    }
    let err = unsafe { GetLastError() };
    err == ERROR_SEM_TIMEOUT
}

/// Blocks for at most 400ms. Spawn this off the UI thread.
pub fn send(action: WindowAction, hwnd_raw: isize) -> Result<(), BrokerError> {
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("broker-send".into())
        .spawn(move || {
            let _ = tx.send(send_blocking(action, hwnd_raw));
        });
    if spawned.is_err() {
        return Err(BrokerError::Io(io::Error::other(
            "failed to spawn broker send thread",
        )));
    }
    match rx.recv_timeout(Duration::from_millis(400)) {
        Ok(result) => result,
        Err(_) => Err(BrokerError::Timeout),
    }
}

fn send_blocking(action: WindowAction, hwnd_raw: isize) -> Result<(), BrokerError> {
    let name = pipe_name().map_err(|_| BrokerError::Unavailable)?;
    let mut file = open_pipe(&name)?;
    let mut pid = 0u32;
    let handle = HANDLE(file.as_raw_handle() as *mut _);
    let queried = unsafe { GetNamedPipeServerProcessId(handle, &mut pid) };
    let trusted = queried.is_ok() && is_trusted_peer(pid);
    if !trusted {
        log::warn!("[broker-client] untrusted server pid={pid}");
        return Err(BrokerError::Untrusted);
    }
    let request = protocol::encode_request(&Request { action, hwnd_raw });
    file.write_all(request.as_bytes())
        .map_err(BrokerError::Io)?;
    file.flush().map_err(BrokerError::Io)?;
    let line = read_line(&mut file)?;
    match protocol::parse_response(&line) {
        Ok(()) => Ok(()),
        Err(ErrCode::Busy) => Err(BrokerError::Busy),
        Err(code) => Err(BrokerError::Rejected(code)),
    }
}

fn open_pipe(name: &str) -> Result<std::fs::File, BrokerError> {
    match OpenOptions::new().read(true).write(true).open(name) {
        Ok(file) => Ok(file),
        Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => {
            let wide = HSTRING::from(name);
            let waited = unsafe { WaitNamedPipeW(&wide, 200) };
            if !waited.as_bool() {
                return Err(BrokerError::Busy);
            }
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(name)
                .map_err(map_open_error)
        }
        Err(err) => Err(map_open_error(err)),
    }
}

fn map_open_error(err: io::Error) -> BrokerError {
    if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND.0 as i32) {
        BrokerError::Unavailable
    } else if err.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) {
        BrokerError::Busy
    } else {
        BrokerError::Io(err)
    }
}

fn read_line(file: &mut std::fs::File) -> Result<String, BrokerError> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if buf.len() >= protocol::MAX_LINE {
            return Err(BrokerError::Rejected(ErrCode::BadRequest));
        }
        match file.read(&mut byte) {
            Ok(0) => return Err(BrokerError::Rejected(ErrCode::BadRequest)),
            Ok(_) => {
                buf.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            Err(err) => return Err(BrokerError::Io(err)),
        }
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
    }
    String::from_utf8(buf).map_err(|_| BrokerError::Rejected(ErrCode::BadRequest))
}

/// Fire-and-forget controller for a later swap with [`crate::taskbar::tasks::DirectController`].
/// Clicks call [`send`] instead, so a rejected request can fall back to the direct Win32 call.
#[allow(dead_code)]
pub struct BrokerController;

impl WindowController for BrokerController {
    fn perform(&self, hwnd_raw: isize, action: WindowAction) -> bool {
        std::thread::Builder::new()
            .name("broker-client".into())
            .spawn(move || {
                if let Err(err) = send(action, hwnd_raw) {
                    log::warn!("[broker-client] {action:?} hwnd={hwnd_raw:#x} failed: {err}");
                }
            })
            .is_ok()
    }
}

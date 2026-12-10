//! UTF-16 / Win32 wide-string conversion helpers.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

use windows::{Win32::System::Com::CoTaskMemFree, core::PWSTR};

/// Encodes a `&str` as a NUL-terminated UTF-16 buffer for Win32 `PCWSTR` calls.
pub fn encode_wide(text: &str) -> Vec<u16> {
    OsStr::new(text).encode_wide().chain(Some(0)).collect()
}

/// Encodes an `&OsStr` (e.g. a `Path`) as a NUL-terminated UTF-16 buffer.
pub fn encode_wide_os(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

/// Decodes a NUL-terminated UTF-16 slice without trimming whitespace.
pub fn utf16_z_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&unit| unit == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Converts a COM-allocated `PWSTR` into a Rust `String` and frees it via `CoTaskMemFree`.
pub fn take_pwstr(pw: PWSTR) -> String {
    if pw.is_null() {
        return String::new();
    }
    let text = unsafe { pw.to_string().unwrap_or_default() };
    unsafe { CoTaskMemFree(Some(pw.0 as *const _)) };
    text
}

//! Who may talk to the broker: the current user, and only this executable.

use std::io;
use std::path::{Path, PathBuf};

use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree},
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        System::Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_FORMAT,
            PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
        },
    },
    core::PWSTR,
};

/// `S-1-...` for the process token. The pipe name and its DACL both use this.
pub fn current_user_sid_string() -> io::Result<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(io_err)?;
        let sid = sid_of_token(token);
        let _ = CloseHandle(token);
        sid
    }
}

pub fn pipe_name() -> io::Result<String> {
    let sid = current_user_sid_string()?;
    Ok(format!(r"\\.\pipe\test-bar-broker-v1-{sid}"))
}

pub fn process_image_path(pid: u32) -> Option<PathBuf> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return None;
        };
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        Some(PathBuf::from(String::from_utf16_lossy(
            &buf[..len as usize],
        )))
    }
}

/// Release builds require the normalized paths to match, ignoring case.
/// Debug builds also accept `test-bar*.exe` in the same directory, because `cargo`
/// locks `test-bar.exe` and the helper is run from a copy such as `test-bar-broker.exe`.
pub fn is_trusted_peer(peer_pid: u32) -> bool {
    let (Ok(self_exe), Some(peer)) = (std::env::current_exe(), process_image_path(peer_pid)) else {
        return false;
    };
    paths_trusted(&self_exe, &peer, cfg!(debug_assertions))
}

pub(crate) fn paths_trusted(self_exe: &Path, peer: &Path, debug: bool) -> bool {
    let self_exe = normalize_path(self_exe);
    let peer = normalize_path(peer);
    if debug {
        let same_dir = self_exe.parent().is_some() && self_exe.parent() == peer.parent();
        let ext_ok = peer
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
        let name_ok = peer
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.to_ascii_lowercase().starts_with("test-bar"));
        same_dir && ext_ok && name_ok
    } else {
        self_exe == peer
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut text = path.to_string_lossy().replace('/', "\\");
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        text = format!(r"\\{rest}");
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        text = rest.to_string();
    }
    let unc = text.starts_with(r"\\");
    let mut parts: Vec<&str> = Vec::new();
    for part in text.split('\\') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            parts.pop();
            continue;
        }
        parts.push(part);
    }
    let mut joined = parts.join("\\").to_ascii_lowercase();
    if unc {
        joined.insert_str(0, "\\\\");
    }
    PathBuf::from(joined)
}

fn sid_of_token(token: HANDLE) -> io::Result<String> {
    unsafe {
        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if needed == 0 {
            return Err(io::Error::other("TokenUser size was zero"));
        }
        let mut buf = vec![0u64; needed.div_ceil(8) as usize];
        let len = (buf.len() * std::mem::size_of::<u64>()) as u32;
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut _),
            len,
            &mut needed,
        )
        .map_err(io_err)?;
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut raw = PWSTR(std::ptr::null_mut());
        ConvertSidToStringSidW(user.User.Sid, &mut raw).map_err(io_err)?;
        let text = raw.to_string().unwrap_or_default();
        if !raw.0.is_null() {
            LocalFree(Some(HLOCAL(raw.0 as *mut _)));
        }
        if text.is_empty() {
            return Err(io::Error::other("empty user SID"));
        }
        Ok(text)
    }
}

fn io_err(err: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error(err.code().0 & 0xFFFF)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::paths_trusted;

    #[test]
    fn release_match_ignores_case_and_verbatim_prefix() {
        let installed = Path::new(r"C:\Program Files\test-bar\test-bar.exe");
        let verbatim = Path::new(r"\\?\c:\Program Files\test-bar\TEST-BAR.EXE");
        assert!(paths_trusted(installed, verbatim, false));
        let copy = Path::new(r"C:\Program Files\test-bar\test-bar-broker.exe");
        assert!(!paths_trusted(installed, copy, false));
    }

    #[test]
    fn debug_allows_sibling_helper_executables_only() {
        let ui = Path::new(r"D:\work\target\debug\test-bar.exe");
        let broker = Path::new(r"D:\work\target\debug\test-bar-broker.exe");
        assert!(paths_trusted(ui, broker, true));
        assert!(paths_trusted(ui, ui, true));
        assert!(paths_trusted(
            ui,
            Path::new(r"\\?\D:\work\target\debug\Test-Bar-Broker.EXE"),
            true
        ));
        assert!(!paths_trusted(
            ui,
            Path::new(r"D:\work\target\debug\other.exe"),
            true
        ));
        assert!(!paths_trusted(
            ui,
            Path::new(r"D:\work\target\release\test-bar-broker.exe"),
            true
        ));
        assert!(!paths_trusted(
            ui,
            Path::new(r"D:\work\target\debug\test-bar-broker.dll"),
            true
        ));
        assert!(!paths_trusted(
            ui,
            Path::new(r"D:\work\target\debug\not-test-bar.exe"),
            true
        ));
    }

    #[test]
    fn dot_segments_do_not_escape_the_directory_check() {
        let ui = Path::new(r"D:\work\target\debug\test-bar.exe");
        let disguised = Path::new(r"D:\work\target\debug\..\debug\test-bar-broker.exe");
        assert!(paths_trusted(ui, disguised, true));
        let escaped = Path::new(r"D:\work\target\debug\..\release\test-bar.exe");
        assert!(!paths_trusted(ui, escaped, true));
    }
}

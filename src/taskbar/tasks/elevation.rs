//! Whether a window is elevated relative to this process.
//!
//! A medium-integrity token cannot open the token of a high-integrity process.
//! That failure is the signal to hand the action to the broker. The decision
//! itself is [`broker_needed`]; the Win32 probes only produce a [`ProbeResult`].

use std::sync::OnceLock;

use windows::Win32::{
    Foundation::{CloseHandle, HANDLE, HWND},
    Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
    System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    },
    UI::WindowsAndMessaging::GetWindowThreadProcessId,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeResult {
    OpenProcessDenied,
    TokenDenied,
    Elevated,
    NotElevated,
}

pub fn broker_needed(self_elevated: bool, probe: ProbeResult) -> bool {
    if self_elevated {
        return false;
    }
    !matches!(probe, ProbeResult::NotElevated)
}

pub fn self_is_elevated() -> bool {
    static CACHE: OnceLock<bool> = OnceLock::new();
    *CACHE.get_or_init(|| probe_self() == ProbeResult::Elevated)
}

pub fn window_needs_broker(hwnd_raw: isize) -> bool {
    broker_needed(self_is_elevated(), probe_window(hwnd_raw))
}

fn probe_self() -> ProbeResult {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return ProbeResult::NotElevated;
        }
        let elevated = token_is_elevated(token);
        let _ = CloseHandle(token);
        match elevated {
            Some(true) => ProbeResult::Elevated,
            _ => ProbeResult::NotElevated,
        }
    }
}

fn probe_window(hwnd_raw: isize) -> ProbeResult {
    let hwnd = HWND(hwnd_raw as *mut _);
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return ProbeResult::OpenProcessDenied;
    }
    let Ok(process) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
    else {
        return ProbeResult::OpenProcessDenied;
    };
    let mut token = HANDLE::default();
    let opened = unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) };
    if opened.is_err() {
        unsafe {
            let _ = CloseHandle(process);
        }
        return ProbeResult::TokenDenied;
    }
    let elevated = token_is_elevated(token);
    unsafe {
        let _ = CloseHandle(token);
        let _ = CloseHandle(process);
    }
    match elevated {
        Some(true) => ProbeResult::Elevated,
        Some(false) => ProbeResult::NotElevated,
        None => ProbeResult::TokenDenied,
    }
}

fn token_is_elevated(token: HANDLE) -> Option<bool> {
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut TOKEN_ELEVATION as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
        .is_ok()
    };
    ok.then_some(elevation.TokenIsElevated != 0)
}

#[cfg(test)]
mod tests {
    use super::{ProbeResult, broker_needed};

    #[test]
    fn broker_needed_truth_table() {
        let probes = [
            ProbeResult::OpenProcessDenied,
            ProbeResult::TokenDenied,
            ProbeResult::Elevated,
            ProbeResult::NotElevated,
        ];
        for probe in probes {
            assert!(!broker_needed(true, probe), "{probe:?}");
        }
        assert!(broker_needed(false, ProbeResult::OpenProcessDenied));
        assert!(broker_needed(false, ProbeResult::TokenDenied));
        assert!(broker_needed(false, ProbeResult::Elevated));
        assert!(!broker_needed(false, ProbeResult::NotElevated));
    }
}

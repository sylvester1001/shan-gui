//! Windows Known Folder path resolution via `SHGetKnownFolderPath`.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use windows::{
    Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{
            FOLDERID_LocalAppData, FOLDERID_RoamingAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
        },
    },
    core::{GUID, PWSTR},
};

struct CoTaskMemPwstr(PWSTR);

impl Drop for CoTaskMemPwstr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CoTaskMemFree(Some(self.0.0 as *const _));
            }
        }
    }
}

fn known_folder_path(folder_id: &GUID) -> Option<PathBuf> {
    let raw = unsafe { SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None) }.ok()?;
    let guard = CoTaskMemPwstr(raw);
    if guard.0.is_null() {
        return None;
    }
    let slice = unsafe { guard.0.as_wide() };
    if slice.is_empty() {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(slice)))
}

/// Returns `%APPDATA%` (`FOLDERID_RoamingAppData`).
pub(crate) fn roaming_app_data_dir() -> Option<PathBuf> {
    known_folder_path(&FOLDERID_RoamingAppData)
}

/// Returns `%LOCALAPPDATA%` (`FOLDERID_LocalAppData`).
#[allow(dead_code)]
pub(crate) fn local_app_data_dir() -> Option<PathBuf> {
    known_folder_path(&FOLDERID_LocalAppData)
}

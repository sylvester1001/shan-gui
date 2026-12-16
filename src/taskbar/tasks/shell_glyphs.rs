//! Picture files for the Start, Search, and Task View buttons.
//!
//! Search is read from the Start Menu assets Windows ships. Start and Task View
//! use the pictures checked in under `assets/icons`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub fn search_icon_file_name(active: bool, light: bool) -> &'static str {
    match (active, light) {
        (false, false) => "SearchIconOffDark.scale-400.png",
        (true, false) => "SearchIconOnDark.scale-400.png",
        (false, true) => "SearchIconOffLight.scale-400.png",
        (true, true) => "SearchIconOnLight.scale-400.png",
    }
}

pub fn search_icon_png(active: bool, light: bool) -> Option<PathBuf> {
    static CACHE: OnceLock<[Option<PathBuf>; 4]> = OnceLock::new();
    let table = CACHE.get_or_init(|| {
        let base = client_core_dir();
        let resolve = |a, l| {
            let p = base
                .as_ref()?
                .join("StartMenu")
                .join("Assets")
                .join("SearchIcons")
                .join(search_icon_file_name(a, l));
            p.is_file().then_some(p)
        };
        [
            resolve(false, false),
            resolve(true, false),
            resolve(false, true),
            resolve(true, true),
        ]
    });
    let idx = (usize::from(light) << 1) | usize::from(active);
    table[idx].clone()
}

/// Windows mode from `HKCU\...\Themes\Personalize\SystemUsesLightTheme`.
/// `true` is light mode (dark search glyph). Missing or unreadable means dark mode.
pub fn system_uses_light_theme() -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows::{
            Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
            core::w,
        };
        unsafe {
            let mut val: u32 = 0;
            let mut size = std::mem::size_of::<u32>() as u32;
            let status = RegGetValueW(
                HKEY_CURRENT_USER,
                w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
                w!("SystemUsesLightTheme"),
                RRF_RT_REG_DWORD,
                None,
                Some(&mut val as *mut u32 as *mut _),
                Some(&mut size),
            );
            status.is_ok() && val != 0
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

pub fn bundled_icon(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join("icons")
        .join(name)
}

fn client_core_dir() -> Option<PathBuf> {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
    let apps = Path::new(&root).join("SystemApps");
    let dir = std::fs::read_dir(&apps).ok()?;
    for ent in dir.flatten() {
        let name = ent.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("MicrosoftWindows.Client.Core_") {
            return Some(ent.path());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_icon_names_pair_light_and_dark() {
        assert_eq!(
            search_icon_file_name(false, false),
            "SearchIconOffDark.scale-400.png"
        );
        assert_eq!(
            search_icon_file_name(true, false),
            "SearchIconOnDark.scale-400.png"
        );
        assert_eq!(
            search_icon_file_name(false, true),
            "SearchIconOffLight.scale-400.png"
        );
        assert_eq!(
            search_icon_file_name(true, true),
            "SearchIconOnLight.scale-400.png"
        );
    }

    #[test]
    fn this_machine_has_the_start_menu_search_icons() {
        let samples = [
            search_icon_png(false, false),
            search_icon_png(true, false),
            search_icon_png(false, true),
            search_icon_png(true, true),
        ];
        if samples.iter().all(|p| p.is_none()) {
            return;
        }
        for (path, (active, light)) in
            samples
                .into_iter()
                .zip([(false, false), (true, false), (false, true), (true, true)])
        {
            let path = path.expect("search icon");
            assert_eq!(
                path.file_name().and_then(|n| n.to_str()),
                Some(search_icon_file_name(active, light))
            );
            assert!(path.is_file());
        }
    }

    #[test]
    fn bundled_start_and_task_view_files_exist() {
        assert!(bundled_icon("Windows_11_start_button_icon.svg").is_file());
        assert!(bundled_icon("icons8-task-view-96.png").is_file());
    }
}

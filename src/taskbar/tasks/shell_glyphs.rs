//! System icon files for the Start and Search buttons.
//!
//! These are the images Windows ships for those controls, loaded the same way a
//! pinned app icon is shown: as a picture with a transparent background. They are
//! not redrawn.

use std::path::{Path, PathBuf};

pub fn windows_logo_svg() -> Option<PathBuf> {
    client_core_file(Path::new("Icons").join("WindowsLogo.svg"))
}

pub fn search_icon_png() -> Option<PathBuf> {
    client_core_file(
        Path::new("StartMenu")
            .join("Assets")
            .join("SearchIcons")
            .join("SearchIconOffDark.scale-200.png"),
    )
}

fn client_core_file(relative: PathBuf) -> Option<PathBuf> {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
    let apps = Path::new(&root).join("SystemApps");
    let dir = std::fs::read_dir(&apps).ok()?;
    for ent in dir.flatten() {
        let name = ent.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("MicrosoftWindows.Client.Core_") {
            continue;
        }
        let path = ent.path().join(&relative);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_machine_has_the_shell_start_and_search_icons() {
        let logo = windows_logo_svg();
        let search = search_icon_png();
        if logo.is_none() && search.is_none() {
            return;
        }
        assert!(logo.is_some(), "WindowsLogo.svg");
        assert!(search.is_some(), "SearchIconOffDark");
    }
}

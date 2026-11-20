//! Loads shell icon files for `svg()`. Embedded taskbar glyphs live in the binary.
//! Any other path is read from disk so the system Windows logo can be tinted.

use std::borrow::Cow;

use gpui::{AssetSource, SharedString};

pub struct ShellIcons;

impl AssetSource for ShellIcons {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        let embedded = match path {
            "shell/search.svg" => Some(&include_bytes!("../assets/shell/search.svg")[..]),
            "shell/taskview.svg" => Some(&include_bytes!("../assets/shell/taskview.svg")[..]),
            _ => None,
        };
        if let Some(bytes) = embedded {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(Cow::Owned(bytes))),
            Err(_) => Ok(None),
        }
    }

    fn list(&self, _path: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}

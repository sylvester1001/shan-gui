//! Lightweight 500ms file mtime watcher shared by config, glass params, and HLSL shaders.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

/// Shared 500ms mtime watcher used for both TOML parameters and HLSL shaders.
pub struct FileMtimeWatcher {
    path: PathBuf,
    last_mtime: Option<SystemTime>,
    last_check: Instant,
}

impl FileMtimeWatcher {
    pub fn new(path: impl Into<PathBuf>, seed_initial_mtime: bool) -> Self {
        let path = path.into();
        let last_mtime = if seed_initial_mtime {
            std::fs::metadata(&path).and_then(|m| m.modified()).ok()
        } else {
            None
        };
        Self {
            path,
            last_mtime,
            last_check: if seed_initial_mtime {
                Instant::now()
            } else {
                Instant::now() - Duration::from_secs(1)
            },
        }
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    /// Returns `Some(contents)` when the file mtime changed (checked at most every 500ms).
    pub fn poll_changed(&mut self) -> Option<String> {
        if self.last_check.elapsed() < Duration::from_millis(500) {
            return None;
        }
        self.last_check = Instant::now();

        let meta = std::fs::metadata(&self.path).ok()?;
        let mtime = meta.modified().ok()?;
        if self.last_mtime == Some(mtime) {
            return None;
        }
        self.last_mtime = Some(mtime);

        match std::fs::read_to_string(&self.path) {
            Ok(text) => Some(text),
            Err(err) => {
                log::warn!(
                    "Failed to read {:?} (keeping previous version): {err}",
                    self.path
                );
                None
            }
        }
    }
}

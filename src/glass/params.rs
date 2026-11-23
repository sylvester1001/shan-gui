use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GlassStyle {
    #[default]
    Volume,
    Clear,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
#[allow(dead_code)]
pub struct GlassParams {
    pub debug_view: u32,
    pub glass_style: GlassStyle,
    pub blur_radius: f32,
    pub bezel: f32,
    pub bezel_height: f32,
    pub ior: f32,
    pub thickness: f32,
    pub lens_sign: f32,
    pub ca: f32,
    pub sharp_mix: f32,
    pub saturation: f32,
    pub brightness: f32,
    pub tint: [f32; 4],
    pub sheen_alpha: f32,
    pub light_dir: [f32; 2],
    pub rim_width: f32,
    pub spec_power: f32,
    pub rim_intensity: f32,
    pub inner_glow: f32,
    pub shadow_sigma: f32,
    pub shadow_alpha: f32,
    pub shadow_offset_y: f32,
    /// Kept so older toml still parses. Drawn corners come from `theme::corners`.
    pub corner_power: f32,
}

impl Default for GlassParams {
    fn default() -> Self {
        Self {
            debug_view: 0,
            glass_style: GlassStyle::Volume,
            blur_radius: 1.2,
            bezel: 16.0,
            bezel_height: 18.0,
            ior: 1.5,
            thickness: 58.0,
            lens_sign: 1.0,
            ca: 0.06,
            sharp_mix: 0.45,
            saturation: 1.25,
            brightness: 0.03,
            tint: [1.0, 1.0, 1.0, 0.06],
            sheen_alpha: 0.05,
            light_dir: [-0.707, -0.707],
            rim_width: 1.5,
            spec_power: 3.0,
            rim_intensity: 0.45,
            inner_glow: 0.12,
            shadow_sigma: 10.0,
            shadow_alpha: 0.28,
            shadow_offset_y: 4.0,
            corner_power: 2.8,
        }
    }
}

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
                log::warn!("Failed to read {:?} (keeping previous version): {err}", self.path);
                None
            }
        }
    }
}

pub struct ParamsWatcher {
    watcher: FileMtimeWatcher,
    current: GlassParams,
}

impl ParamsWatcher {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let mut instance = Self {
            watcher: FileMtimeWatcher::new(path, false),
            current: GlassParams::default(),
        };
        instance.poll();
        instance
    }

    pub fn params(&self) -> &GlassParams {
        &self.current
    }

    /// Checks file mtime at most every 500ms and hot-reloads on modification.
    /// Keeps previous valid parameters if reading or TOML parsing fails.
    pub fn poll(&mut self) -> bool {
        let Some(text) = self.watcher.poll_changed() else {
            return false;
        };
        match toml::from_str::<GlassParams>(&text) {
            Ok(parsed) => {
                self.current = parsed;
                log::info!(
                    "Reloaded {:?}: debug_view={}, blur_radius={:.2}",
                    self.watcher.path(),
                    self.current.debug_view,
                    self.current.blur_radius
                );
                true
            }
            Err(err) => {
                log::warn!(
                    "Invalid TOML in {:?} (keeping previous params): {err}",
                    self.watcher.path()
                );
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_watcher_keeps_previous_on_invalid_toml() {
        let mut path = std::env::temp_dir();
        path.push(format!("test_glass_params_{}.toml", std::process::id()));
        std::fs::write(&path, "glass_style = \"clear\"\nblur_radius = 2.5\nsheen_alpha = 0.02\n")
            .unwrap();

        let mut watcher = ParamsWatcher::new(&path);
        assert_eq!(watcher.params().glass_style, GlassStyle::Clear);
        assert!((watcher.params().blur_radius - 2.5).abs() < 1e-4);
        assert!((watcher.params().sheen_alpha - 0.02).abs() < 1e-4);

        // Corrupt TOML and backdate/advance mtime check window
        std::thread::sleep(Duration::from_millis(550));
        std::fs::write(&path, "blur_radius = [not valid\n").unwrap();
        assert!(!watcher.poll());
        assert!((watcher.params().blur_radius - 2.5).abs() < 1e-4);

        let _ = std::fs::remove_file(&path);
    }
}

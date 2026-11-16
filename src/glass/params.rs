use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
#[allow(dead_code)]
pub struct GlassParams {
    pub debug_view: u32,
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
    pub light_dir: [f32; 2],
    pub rim_width: f32,
    pub spec_power: f32,
    pub rim_intensity: f32,
    pub inner_glow: f32,
    pub shadow_sigma: f32,
    pub shadow_alpha: f32,
    pub shadow_offset_y: f32,
}

impl Default for GlassParams {
    fn default() -> Self {
        Self {
            debug_view: 0,
            blur_radius: 4.0,
            bezel: 16.0,
            bezel_height: 18.0,
            ior: 1.5,
            thickness: 60.0,
            lens_sign: 1.0,
            ca: 0.06,
            sharp_mix: 0.5,
            saturation: 1.25,
            brightness: 0.03,
            tint: [1.0, 1.0, 1.0, 0.06],
            light_dir: [-0.707, -0.707],
            rim_width: 1.5,
            spec_power: 3.0,
            rim_intensity: 0.45,
            inner_glow: 0.12,
            shadow_sigma: 10.0,
            shadow_alpha: 0.28,
            shadow_offset_y: 4.0,
        }
    }
}

pub struct ParamsWatcher {
    path: PathBuf,
    current: GlassParams,
    last_mtime: Option<SystemTime>,
    last_check: Instant,
}

impl ParamsWatcher {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut watcher = Self {
            path,
            current: GlassParams::default(),
            last_mtime: None,
            last_check: Instant::now() - Duration::from_secs(1),
        };
        watcher.poll();
        watcher
    }

    pub fn params(&self) -> &GlassParams {
        &self.current
    }

    /// Checks file mtime at most every 500ms and hot-reloads on modification.
    /// Keeps previous valid parameters if reading or TOML parsing fails.
    pub fn poll(&mut self) -> bool {
        if self.last_check.elapsed() < Duration::from_millis(500) {
            return false;
        }
        self.last_check = Instant::now();

        let Ok(meta) = std::fs::metadata(&self.path) else {
            return false;
        };
        let Ok(mtime) = meta.modified() else {
            return false;
        };

        if self.last_mtime == Some(mtime) {
            return false;
        }
        self.last_mtime = Some(mtime);

        match std::fs::read_to_string(&self.path) {
            Ok(text) => match toml::from_str::<GlassParams>(&text) {
                Ok(parsed) => {
                    self.current = parsed;
                    log::info!(
                        "Reloaded {:?}: debug_view={}, blur_radius={:.2}",
                        self.path,
                        self.current.debug_view,
                        self.current.blur_radius
                    );
                    true
                }
                Err(err) => {
                    log::warn!("Invalid TOML in {:?} (keeping previous params): {err}", self.path);
                    false
                }
            },
            Err(err) => {
                log::warn!("Failed to read {:?} (keeping previous params): {err}", self.path);
                false
            }
        }
    }
}

use std::path::PathBuf;

use serde::Deserialize;

use crate::fs_watch::FileMtimeWatcher;
use crate::theme::{BarGlassOverride, GlassThemeKind, Material};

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
    /// Optional per-theme optical overrides (`[dark]`, `[frost]`, `[clear]` in `glass_params.toml`).
    pub dark: Option<ThemeGlassOverride>,
    pub frost: Option<ThemeGlassOverride>,
    pub clear: Option<ThemeGlassOverride>,
}

/// Optional per-theme overrides in `glass_params.toml` (`[dark]`, `[frost]`, `[clear]`).
/// Any omitted field falls back to `crate::theme::bar_glass_override`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ThemeGlassOverride {
    pub tint: Option<[f32; 4]>,
    pub saturation: Option<f32>,
    pub brightness: Option<f32>,
    pub blur_min: Option<f32>,
    pub rim_intensity_mul: Option<f32>,
    pub sheen_mul: Option<f32>,
    pub legibility_mode: Option<f32>,
}

impl GlassParams {
    /// Returns the effective `BarGlassOverride` for `kind`, merging any matching
    /// `[dark]` / `[frost]` / `[clear]` section from `glass_params.toml` on top of
    /// the compiled theme defaults.
    pub fn resolve_bar_override(&self, kind: GlassThemeKind) -> BarGlassOverride {
        let mut ov = crate::theme::bar_glass_override(kind);
        let section = match kind {
            GlassThemeKind::DarkSmoked => self.dark.as_ref(),
            GlassThemeKind::Frost => self.frost.as_ref(),
            GlassThemeKind::Clear => self.clear.as_ref(),
        };
        if let Some(s) = section {
            if let Some(tint) = s.tint {
                ov.tint = Some(tint);
            }
            if let Some(saturation) = s.saturation {
                ov.saturation = Some(saturation);
            }
            if let Some(brightness) = s.brightness {
                ov.brightness = Some(brightness);
            }
            if let Some(blur_min) = s.blur_min {
                ov.blur_min = blur_min;
            }
            if let Some(rim_intensity_mul) = s.rim_intensity_mul {
                ov.rim_intensity_mul = rim_intensity_mul;
            }
            if let Some(sheen_mul) = s.sheen_mul {
                ov.sheen_mul = sheen_mul;
            }
            if let Some(legibility_mode) = s.legibility_mode {
                ov.legibility_mode = legibility_mode;
            }
        }
        ov
    }

    /// Applies any matching `[dark]` / `[frost]` / `[clear]` section from `glass_params.toml`
    /// onto a floating menu / hover-preview `Material` so the bar and popups share one
    /// unified optical palette during live tuning.
    pub fn resolve_menu_material(&self, kind: GlassThemeKind, base: &Material) -> Material {
        let section = match kind {
            GlassThemeKind::DarkSmoked => self.dark.as_ref(),
            GlassThemeKind::Frost => self.frost.as_ref(),
            GlassThemeKind::Clear => self.clear.as_ref(),
        };
        let Some(s) = section else {
            return *base;
        };
        let mut mat = *base;
        if let Some(tint) = s.tint {
            mat.tint = tint;
        }
        if let Some(saturation) = s.saturation {
            mat.saturation = saturation;
        }
        if let Some(brightness) = s.brightness {
            mat.brightness = brightness;
        }
        if let Some(blur_min) = s.blur_min {
            mat.blur_radius = self.blur_radius.max(blur_min);
            mat.sharp_mix = self.sharp_mix;
        }
        if let Some(rim_intensity_mul) = s.rim_intensity_mul {
            mat.rim_intensity = self.rim_intensity * rim_intensity_mul;
        }
        if let Some(sheen_mul) = s.sheen_mul {
            mat.sheen = self.sheen_alpha * sheen_mul;
        }
        if let Some(legibility_mode) = s.legibility_mode {
            mat.legibility_mode = legibility_mode;
        }
        mat
    }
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
            brightness: 0.01,
            tint: [1.0, 1.0, 1.0, 0.06],
            sheen_alpha: 0.05,
            light_dir: [-0.707, -0.707],
            rim_width: 1.5,
            spec_power: 3.0,
            rim_intensity: 0.45,
            inner_glow: 0.12,
            shadow_sigma: 10.0,
            shadow_alpha: 0.05,
            shadow_offset_y: 4.0,
            corner_power: 2.8,
            dark: None,
            frost: None,
            clear: None,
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
    use std::time::Duration;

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

    #[test]
    fn resolve_bar_override_merges_theme_section_and_keeps_unspecified_defaults() {
        let base = GlassParams::default();
        let default_dark = crate::theme::bar_glass_override(GlassThemeKind::DarkSmoked);
        let resolved_default = base.resolve_bar_override(GlassThemeKind::DarkSmoked);
        assert_eq!(resolved_default.tint, default_dark.tint);
        assert_eq!(resolved_default.blur_min, default_dark.blur_min);
        assert_eq!(resolved_default.legibility_mode, default_dark.legibility_mode);

        let parsed: GlassParams = toml::from_str(
            r#"
[dark]
tint = [0.04, 0.05, 0.075, 0.20]
blur_min = 0.0
legibility_mode = -0.45
"#,
        )
        .unwrap();
        let custom_dark = parsed.resolve_bar_override(GlassThemeKind::DarkSmoked);
        assert_eq!(custom_dark.tint, Some([0.04, 0.05, 0.075, 0.20]));
        assert_eq!(custom_dark.blur_min, 0.0);
        assert_eq!(custom_dark.legibility_mode, -0.45);
        // Unspecified fields keep the theme defaults
        assert_eq!(custom_dark.saturation, default_dark.saturation);
        assert_eq!(custom_dark.rim_intensity_mul, default_dark.rim_intensity_mul);

        let base_menu = crate::theme::menu_material(GlassThemeKind::DarkSmoked);
        let custom_menu = parsed.resolve_menu_material(GlassThemeKind::DarkSmoked, &base_menu);
        assert_eq!(custom_menu.tint, [0.04, 0.05, 0.075, 0.20]);
        assert!((custom_menu.blur_radius - parsed.blur_radius).abs() < 1e-4);
        assert_eq!(custom_menu.legibility_mode, -0.45);
        assert_eq!(custom_menu.saturation, base_menu.saturation);
    }
}

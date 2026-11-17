use std::path::Path;

use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct BarConfig {
    pub replace_taskbar: bool,
    pub edge_margin_x: f32,
    pub edge_margin_bottom: f32,
    pub workarea_gap: f32,
    pub flush_bottom_left: bool,
}

impl Default for BarConfig {
    fn default() -> Self {
        Self {
            replace_taskbar: true,
            edge_margin_x: 12.0,
            edge_margin_bottom: 8.0,
            workarea_gap: 0.0,
            flush_bottom_left: false,
        }
    }
}

impl BarConfig {
    pub fn load_or_default(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        match std::fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<BarConfig>(&text) {
                Ok(cfg) => cfg,
                Err(err) => {
                    log::warn!("Invalid TOML in {:?} (using defaults): {err}", path);
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }
}

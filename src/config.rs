use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::fs_watch::FileMtimeWatcher;

/// Outer bar shell geometry mode. `DockIsland` is reserved in schema for a future
/// content-sized floating island layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BarShellMode {
    #[default]
    FullWidth,
    DockIsland,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TaskbarAlignment {
    #[default]
    Inherit,
    Left,
    Center,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CombineMode {
    #[default]
    Inherit,
    Always,
    WhenFull,
    Never,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum InactiveCardStyle {
    #[default]
    SoftCharcoal,
    ClearMist,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    System,
    Clear,
    Dark,
    #[serde(alias = "light")]
    Frost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ClickEffectKind {
    None,
    #[default]
    GlassWave,
    FlockParticles,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UiFontPreset {
    #[default]
    Auto,
    #[serde(rename = "google_sans")]
    GoogleSans,
    Inter,
    #[serde(rename = "misans")]
    MiSans,
    #[serde(rename = "noto_sans_sc")]
    NotoSansSC,
    System,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedAlignment {
    Left,
    Center,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedCombineMode {
    Always,
    WhenFull,
    Never,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemTaskbarSettings {
    pub alignment: ResolvedAlignment,
    pub combine_mode: ResolvedCombineMode,
}

impl Default for SystemTaskbarSettings {
    fn default() -> Self {
        Self {
            alignment: ResolvedAlignment::Center,
            combine_mode: ResolvedCombineMode::Always,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum IconMagnifySize {
    Small,
    #[default]
    Medium,
    Large,
}

impl IconMagnifySize {
    /// Peak logical icon size (dp) at the crest of the hover magnification wave.
    /// Base merged app icon size is `32.0dp`.
    pub const fn peak_icon_dp(self) -> f32 {
        match self {
            Self::Small => 46.0,
            Self::Medium => 54.0,
            Self::Large => 62.0,
        }
    }
}

fn default_true() -> bool {
    true
}

/// A user-pinned app. `id` is the stable slot key: lowercase AUMID when present,
/// otherwise the lowercase exe path.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PinnedAppConfig {
    pub id: String,
    pub name: String,
    pub aumid: Option<String>,
    pub exe_path: Option<String>,
    pub args: Option<String>,
}

/// A tray icon promoted onto ShanGui's bar next to `^`.
///
/// Identity matching priority:
/// 1. `guid` (braced uppercase GUID registered via `NIF_GUID` — stable across restarts)
/// 2. `exe_path` + `uid` (normalized lowercase exe path + `uID`)
/// 3. Single-icon `exe_path` fallback for non-GUID apps whose `uID` changes on restart
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedTrayIconConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BarConfig {
    pub replace_taskbar: bool,
    pub bar_mode: BarShellMode,
    pub alignment: TaskbarAlignment,
    pub combine_mode: CombineMode,
    pub inactive_card_style: InactiveCardStyle,
    #[serde(default)]
    pub theme: ThemeMode,
    #[serde(default)]
    pub click_effect: ClickEffectKind,
    pub font_preset: UiFontPreset,
    pub cjk_font_weight: u16,
    pub edge_margin_x: f32,
    pub edge_margin_bottom: f32,
    pub workarea_gap: f32,
    pub flush_bottom_left: bool,
    /// Search stays visible until the bar menu hides it. Missing keys in old files stay on.
    #[serde(default = "default_true")]
    pub show_search_button: bool,
    /// Task view stays visible until the bar menu hides it. Missing keys in old files stay on.
    #[serde(default = "default_true")]
    pub show_task_view_button: bool,
    /// Hover icon magnification wave in merged icon modes (`DockIsland` and merged `FullWidth`).
    #[serde(default = "default_true", alias = "icon_magnify")]
    pub dock_magnify: bool,
    /// Peak icon magnification tier (`small` / `medium` / `large`).
    #[serde(default, alias = "icon_magnify_size")]
    pub dock_magnify_size: IconMagnifySize,
    /// Set after the first import of the Windows taskbar pins. Stays false until that import runs.
    pub pinned_apps_initialized: bool,
    pub pinned_apps: Vec<PinnedAppConfig>,
    /// Set after the first import of Windows 11 promoted tray icons (`NotifyIconSettings`).
    #[serde(default)]
    pub pinned_tray_icons_initialized: bool,
    /// Ordered list of tray icons shown directly on the bar to the right of `^`.
    #[serde(default)]
    pub pinned_tray_icons: Vec<PinnedTrayIconConfig>,
}

impl Default for BarConfig {
    fn default() -> Self {
        Self {
            replace_taskbar: true,
            bar_mode: BarShellMode::FullWidth,
            alignment: TaskbarAlignment::Inherit,
            combine_mode: CombineMode::WhenFull,
            inactive_card_style: InactiveCardStyle::SoftCharcoal,
            theme: ThemeMode::System,
            click_effect: ClickEffectKind::GlassWave,
            font_preset: UiFontPreset::GoogleSans,
            cjk_font_weight: 400,
            edge_margin_x: 12.0,
            edge_margin_bottom: 8.0,
            workarea_gap: 0.0,
            flush_bottom_left: false,
            show_search_button: true,
            show_task_view_button: true,
            dock_magnify: true,
            dock_magnify_size: IconMagnifySize::Medium,
            pinned_apps_initialized: false,
            pinned_apps: Vec::new(),
            pinned_tray_icons_initialized: false,
            pinned_tray_icons: Vec::new(),
        }
    }
}

impl BarConfig {
    /// Loads the config from `path`, returning `(config, is_first_run)`.
    /// When the file does not exist yet, writes a complete default config atomically so
    /// users have an editable baseline on first run and returns `is_first_run = true`.
    /// Existing files with read or parse errors are never overwritten.
    pub fn load_or_init_with_status(path: impl AsRef<Path>) -> (Self, bool) {
        let path = path.as_ref();
        match std::fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<BarConfig>(&text) {
                Ok(cfg) => (cfg, false),
                Err(err) => {
                    log::warn!("Invalid TOML in {:?} (using defaults): {err}", path);
                    (Self::default(), false)
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let cfg = Self::default();
                if let Err(write_err) = cfg.save(path) {
                    log::warn!("Failed to initialize default config at {:?}: {write_err}", path);
                } else {
                    log::info!("Initialized default config at {:?}", path);
                }
                (cfg, true)
            }
            Err(err) => {
                log::warn!("Failed to read {:?} (using defaults): {err}", path);
                (Self::default(), false)
            }
        }
    }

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

    pub fn save(&self, path: impl AsRef<Path>) -> std::io::Result<()> {
        let body = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        let content = format!(
            "# Bar behavior & bottom takeover configuration (hot-reloaded automatically)\n{body}"
        );
        crate::paths::atomic_write(path.as_ref(), content.as_bytes())
    }

    pub fn is_dock_mode(&self) -> bool {
        self.bar_mode == BarShellMode::DockIsland
    }

    /// Whether icon magnification applies to the current shell / combine configuration.
    pub fn supports_icon_magnify(&self, sys: SystemTaskbarSettings) -> bool {
        self.is_dock_mode() || self.effective_combine_mode(sys) != ResolvedCombineMode::Never
    }

    pub fn effective_alignment(&self, sys: SystemTaskbarSettings) -> ResolvedAlignment {
        if self.is_dock_mode() {
            ResolvedAlignment::Center
        } else {
            self.resolve_alignment(sys)
        }
    }

    pub fn effective_combine_mode(&self, sys: SystemTaskbarSettings) -> ResolvedCombineMode {
        if self.is_dock_mode() {
            ResolvedCombineMode::Always
        } else {
            self.resolve_combine_mode(sys)
        }
    }

    pub fn resolve_alignment(&self, sys: SystemTaskbarSettings) -> ResolvedAlignment {
        match self.alignment {
            TaskbarAlignment::Inherit => sys.alignment,
            TaskbarAlignment::Left => ResolvedAlignment::Left,
            TaskbarAlignment::Center => ResolvedAlignment::Center,
        }
    }

    pub fn resolve_combine_mode(&self, sys: SystemTaskbarSettings) -> ResolvedCombineMode {
        match self.combine_mode {
            CombineMode::Inherit => sys.combine_mode,
            CombineMode::Always => ResolvedCombineMode::Always,
            CombineMode::WhenFull => ResolvedCombineMode::WhenFull,
            CombineMode::Never => ResolvedCombineMode::Never,
        }
    }
}

/// Maps Windows `HKCU\...\Explorer\Advanced` registry values (`TaskbarAl`, `TaskbarGlomLevel`)
/// to our resolved taskbar behavior.
pub(crate) fn map_registry_taskbar_settings(
    taskbar_al: Option<u32>,
    taskbar_glom_level: Option<u32>,
) -> SystemTaskbarSettings {
    let alignment = match taskbar_al {
        Some(0) => ResolvedAlignment::Left,
        _ => ResolvedAlignment::Center,
    };
    let combine_mode = match taskbar_glom_level {
        Some(1) => ResolvedCombineMode::WhenFull,
        Some(2) => ResolvedCombineMode::Never,
        _ => ResolvedCombineMode::Always,
    };
    SystemTaskbarSettings {
        alignment,
        combine_mode,
    }
}

#[cfg(target_os = "windows")]
pub fn read_system_taskbar_settings() -> SystemTaskbarSettings {
    use windows::{
        Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
        core::{PCWSTR, w},
    };

    unsafe fn read_dword(value_name: PCWSTR) -> Option<u32> {
        let mut val: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced"),
                value_name,
                RRF_RT_REG_DWORD,
                None,
                Some(&mut val as *mut u32 as *mut _),
                Some(&mut size),
            )
        };
        status.is_ok().then_some(val)
    }

    let al = unsafe { read_dword(w!("TaskbarAl")) };
    let glom = unsafe { read_dword(w!("TaskbarGlomLevel")) };
    map_registry_taskbar_settings(al, glom)
}

#[cfg(not(target_os = "windows"))]
pub fn read_system_taskbar_settings() -> SystemTaskbarSettings {
    SystemTaskbarSettings::default()
}

/// Watches the user config TOML mtime and periodic system taskbar registry settings so changes
/// from either the future Settings UI, the bar context menu, or Windows Settings apply live.
pub struct BarConfigWatcher {
    watcher: FileMtimeWatcher,
    config: BarConfig,
    sys_settings: SystemTaskbarSettings,
    last_sys_poll: Instant,
}

impl BarConfigWatcher {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let config = BarConfig::load_or_default(&path);
        let sys_settings = read_system_taskbar_settings();
        log::info!(
            "Loaded {:?} (alignment={:?}, combine={:?}, sys_al={:?}, sys_combine={:?}, search={}, task_view={}, pins={} initialized={})",
            path,
            config.alignment,
            config.combine_mode,
            sys_settings.alignment,
            sys_settings.combine_mode,
            config.show_search_button,
            config.show_task_view_button,
            config.pinned_apps.len(),
            config.pinned_apps_initialized
        );
        Self {
            watcher: FileMtimeWatcher::new(path, true),
            config,
            sys_settings,
            last_sys_poll: Instant::now(),
        }
    }

    pub fn config(&self) -> &BarConfig {
        &self.config
    }

    pub fn config_path(&self) -> PathBuf {
        self.watcher.path().to_path_buf()
    }

    pub fn sys_settings(&self) -> SystemTaskbarSettings {
        self.sys_settings
    }

    /// Updates config in-memory and writes it back to disk.
    pub fn update_and_save(&mut self, next: BarConfig) {
        self.config = next;
        if let Err(err) = self.config.save(self.watcher.path()) {
            log::warn!("Failed to save {:?}: {err}", self.watcher.path());
        }
    }

    /// Immediately reloads config from disk if it parses cleanly and differs from memory.
    /// Keeps the current in-memory config on transient read or parse errors so pinned apps
    /// are never wiped out by a mid-write reload.
    pub fn reload_from_disk(&mut self) -> bool {
        let path = self.watcher.path();
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) => {
                log::warn!("Failed to read {:?} on reload (keeping previous): {err}", path);
                return false;
            }
        };
        let parsed = match toml::from_str::<BarConfig>(&text) {
            Ok(cfg) => cfg,
            Err(err) => {
                log::warn!(
                    "Invalid TOML in {:?} on reload (keeping previous): {err}",
                    path
                );
                return false;
            }
        };
        if parsed != self.config {
            self.config = parsed;
            true
        } else {
            false
        }
    }

    /// Polls for TOML file edits or Windows Taskbar registry updates; returns `true` on change.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;

        if let Some(text) = self.watcher.poll_changed() {
            match toml::from_str::<BarConfig>(&text) {
                Ok(parsed) => {
                    if parsed != self.config {
                        self.config = parsed;
                        changed = true;
                        log::info!("Reloaded {:?}", self.watcher.path());
                    }
                }
                Err(err) => {
                    log::warn!(
                        "Invalid TOML in {:?} (keeping previous): {err}",
                        self.watcher.path()
                    );
                }
            }
        }

        if self.last_sys_poll.elapsed() >= Duration::from_secs(1) {
            self.last_sys_poll = Instant::now();
            if self.config.alignment == TaskbarAlignment::Inherit
                || self.config.combine_mode == CombineMode::Inherit
            {
                let next_sys = read_system_taskbar_settings();
                if next_sys != self.sys_settings {
                    self.sys_settings = next_sys;
                    changed = true;
                    log::info!(
                        "System taskbar settings updated: alignment={:?}, combine={:?}",
                        next_sys.alignment,
                        next_sys.combine_mode
                    );
                }
            }
        }

        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_mapping_inherits_win11_defaults_and_overrides() {
        // Missing values default to Windows 11 standard (Center + Always combine/icon-only)
        let def = map_registry_taskbar_settings(None, None);
        assert_eq!(def.alignment, ResolvedAlignment::Center);
        assert_eq!(def.combine_mode, ResolvedCombineMode::Always);

        let custom_sys = map_registry_taskbar_settings(Some(0), Some(2));
        assert_eq!(custom_sys.alignment, ResolvedAlignment::Left);
        assert_eq!(custom_sys.combine_mode, ResolvedCombineMode::Never);

        let mut cfg = BarConfig::default();
        assert_eq!(cfg.font_preset, UiFontPreset::GoogleSans);
        assert_eq!(cfg.combine_mode, CombineMode::WhenFull);
        assert_eq!(cfg.theme, ThemeMode::System);
        assert_eq!(cfg.resolve_alignment(custom_sys), ResolvedAlignment::Left);
        assert_eq!(
            cfg.resolve_combine_mode(custom_sys),
            ResolvedCombineMode::WhenFull
        );

        // Inherit delegates combine_mode to system registry settings
        cfg.combine_mode = CombineMode::Inherit;
        assert_eq!(
            cfg.resolve_combine_mode(custom_sys),
            ResolvedCombineMode::Never
        );

        // Explicit bar config overrides system settings cleanly
        cfg.alignment = TaskbarAlignment::Center;
        cfg.combine_mode = CombineMode::WhenFull;
        assert_eq!(cfg.resolve_alignment(custom_sys), ResolvedAlignment::Center);
        assert_eq!(
            cfg.resolve_combine_mode(custom_sys),
            ResolvedCombineMode::WhenFull
        );
    }

    #[test]
    fn legacy_bar_config_keeps_new_pin_defaults() {
        let text = r#"
replace_taskbar = true
bar_mode = "full_width"
alignment = "inherit"
combine_mode = "when_full"
inactive_card_style = "soft_charcoal"
font_preset = "google_sans"
cjk_font_weight = 400
edge_margin_x = 12.0
edge_margin_bottom = 8.0
workarea_gap = 0.0
flush_bottom_left = false
"#;
        let cfg: BarConfig = toml::from_str(text).unwrap();
        assert!(cfg.show_search_button);
        assert!(cfg.show_task_view_button);
        assert!(!cfg.pinned_apps_initialized);
        assert!(cfg.pinned_apps.is_empty());
        assert!(!cfg.pinned_tray_icons_initialized);
        assert!(cfg.pinned_tray_icons.is_empty());
        assert_eq!(cfg.combine_mode, CombineMode::WhenFull);
        assert_eq!(cfg.font_preset, UiFontPreset::GoogleSans);
    }

    #[test]
    fn pinned_apps_round_trip_through_toml() {
        let mut cfg = BarConfig::default();
        cfg.show_search_button = false;
        cfg.show_task_view_button = true;
        cfg.pinned_apps_initialized = true;
        cfg.pinned_apps.push(PinnedAppConfig {
            id: "microsoft.windowsterminal_8wekyb3d8bbwe!app".into(),
            name: "终端".into(),
            aumid: Some("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App".into()),
            exe_path: None,
            args: None,
        });
        cfg.pinned_apps.push(PinnedAppConfig {
            id: r"c:\program files\mozilla firefox\firefox.exe".into(),
            name: "Firefox".into(),
            aumid: None,
            exe_path: Some(r"C:\Program Files\Mozilla Firefox\firefox.exe".into()),
            args: Some("-private-window".into()),
        });
        let text = toml::to_string(&cfg).unwrap();
        let back: BarConfig = toml::from_str(&text).unwrap();
        assert_eq!(back, cfg);
    }

    #[test]
    fn pinned_tray_icons_round_trip_through_toml() {
        let mut cfg = BarConfig::default();
        cfg.pinned_tray_icons_initialized = true;
        cfg.pinned_tray_icons.push(PinnedTrayIconConfig {
            guid: Some("{D503A734-5245-C6B1-00F6-849B08A6CC23}".into()),
            exe_path: Some(r"c:\program files\windowsapps\muse\muse.root.exe".into()),
            uid: None,
            label: Some("Muse".into()),
        });
        cfg.pinned_tray_icons.push(PinnedTrayIconConfig {
            guid: None,
            exe_path: Some(r"e:\clashverge\clash verge\clash-verge.exe".into()),
            uid: Some(2),
            label: Some("Clash Verge".into()),
        });
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: BarConfig = toml::from_str(&text).unwrap();
        assert_eq!(back, cfg);
    }

    #[test]
    fn theme_mode_frost_and_legacy_light_alias_parse() {
        let frost: BarConfig = toml::from_str(r#"theme = "frost""#).unwrap();
        assert_eq!(frost.theme, ThemeMode::Frost);

        let legacy: BarConfig = toml::from_str(r#"theme = "light""#).unwrap();
        assert_eq!(legacy.theme, ThemeMode::Frost);

        let clear: BarConfig = toml::from_str(r#"theme = "clear""#).unwrap();
        assert_eq!(clear.theme, ThemeMode::Clear);
    }

    #[test]
    fn load_or_init_creates_default_config_when_missing() {
        let base = std::env::temp_dir().join(format!(
            "shan_gui_config_init_test_{}",
            std::process::id()
        ));
        let path = base.join("config.toml");
        let _ = std::fs::remove_dir_all(&base);

        let (loaded, first_run) = BarConfig::load_or_init_with_status(&path);
        assert_eq!(loaded, BarConfig::default());
        assert!(first_run, "missing config.toml should report first_run = true");
        assert!(path.exists(), "load_or_init should create config.toml on first run");

        let (loaded_again, second_run) = BarConfig::load_or_init_with_status(&path);
        assert_eq!(loaded_again, BarConfig::default());
        assert!(!second_run, "existing config.toml should report first_run = false");

        let raw = std::fs::read_to_string(&path).unwrap();
        let reparsed: BarConfig = toml::from_str(&raw).unwrap();
        assert_eq!(reparsed, BarConfig::default());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn load_or_init_preserves_invalid_file_without_overwriting() {
        let base = std::env::temp_dir().join(format!(
            "shan_gui_config_invalid_test_{}",
            std::process::id()
        ));
        let path = base.join("config.toml");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let broken = "theme = [invalid\n";
        std::fs::write(&path, broken).unwrap();

        let (loaded, first_run) = BarConfig::load_or_init_with_status(&path);
        assert!(!first_run);
        assert_eq!(loaded, BarConfig::default());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);

        let _ = std::fs::remove_dir_all(&base);
    }
}

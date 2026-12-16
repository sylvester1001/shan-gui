//! Single-HWND native Win32 + D3D11 Settings window for ShanGui (山鬼).
//!
//! Design principles:
//! - Pure solid Apple canvas (Obsidian Dark `#161618` / Alabaster Light `#F8F8FA`), zero muddy
//!   frosted blur, zero WGC capture lag, zero nested cards.
//! - Crisp 8dp layout grid with generous breathing room, 1px hairline row dividers, large
//!   top-left `设置` header, single circular Liquid Glass close button `×`, compact `48×22`
//!   Liquid Glass Toggles, and mini-bar Liquid Glass Buttons.
//! - Live two-way binding to `config.toml` (theme, Search button, Task View button, Open Config
//!   Folder, Reset to Defaults) at true 144Hz VSync with 0ms CPU overhead during animation.

use std::sync::{Mutex, OnceLock};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            Input::KeyboardAndMouse::{
                ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
            },
            WindowsAndMessaging::{
                ASFW_ANY, AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DestroyWindow,
                DispatchMessageW, GetMessageW, GetWindowRect, HTCAPTION, HTCLIENT, HTTRANSPARENT,
                HWND_MESSAGE, IDC_ARROW, IsIconic, IsWindow, LoadCursorW, MSG, PostMessageW,
                RegisterClassW, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
                TranslateMessage, WM_APP, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONDOWN,
                WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOVE, WM_NCHITTEST, WM_SETCURSOR,
                WM_WINDOWPOSCHANGED, WNDCLASSW, WINDOW_EX_STYLE, WINDOW_STYLE, WS_EX_APPWINDOW,
                WS_EX_NOREDIRECTIONBITMAP, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_VISIBLE,
            },
        },
    },
    core::w,
};

use crate::{
    config::{
        BarConfig, BarShellMode, CombineMode, ResolvedAlignment, ResolvedCombineMode,
        TaskbarAlignment, ThemeMode, read_system_taskbar_settings,
    },
    glass::{
        bridge::{self, SettingsOverlayBitmap, SettingsSurfaceFrame},
        settings_plate::SETTINGS_SHADOW_PAD_LOGICAL,
    },
    glass_ui::{
        button::{GlassButton, GlassButtonTone},
        primitive::{UiLabelPaint, UiRect},
        raster::{paint_divider, paint_labels},
        toggle::{GlassToggle, TOGGLE_TRACK_H, TOGGLE_TRACK_W},
    },
    layout::PhysRect,
    taskbar::menu::mark_bar_config_dirty,
    theme::GlassThemeKind,
};

const CONTENT_W_LOGICAL: f32 = 460.0;
const CONTENT_H_LOGICAL: f32 = 633.0;
const CORNER_LOGICAL: f32 = 26.0;
const MARGIN_X: f32 = 24.0;
const TITLEBAR_DRAG_H: f32 = 64.0;
const VK_ESCAPE: usize = 0x1B;
const APP_VERSION: &str = env!("SHANGUI_VERSION");
const GITHUB_URL: &str = "https://github.com/sylvester1001/shan-gui";

const WM_APP_OPEN: u32 = WM_APP + 1;
const WM_MOUSELEAVE: u32 = 0x02A3;

// Control IDs
const BTN_CLOSE: usize = 1;
const BTN_THEME_SYSTEM: usize = 10;
const BTN_THEME_CLEAR: usize = 11;
const BTN_THEME_DARK: usize = 12;
const BTN_MODE_TASKBAR: usize = 13;
const BTN_MODE_DOCK: usize = 19;
const BTN_ALIGN_LEFT: usize = 14;
const BTN_ALIGN_CENTER: usize = 15;
const BTN_COMBINE_ALWAYS: usize = 16;
const BTN_COMBINE_WHEN_FULL: usize = 17;
const BTN_COMBINE_NEVER: usize = 18;
const BTN_OPEN_CONFIG_DIR: usize = 20;
const BTN_RESET_DEFAULTS: usize = 21;
const BTN_OPEN_GITHUB: usize = 22;

const TOGGLE_SEARCH_IDX: usize = 0;
const TOGGLE_TASK_VIEW_IDX: usize = 1;
const TOGGLE_DOCK_MAGNIFY_IDX: usize = 2;

static HOST_HWND: OnceLock<isize> = OnceLock::new();
static SETTINGS_MODEL: Mutex<Option<SettingsModel>> = Mutex::new(None);

/// Lightweight metadata read by `SettingsGlass::begin_frame` without stepping springs.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SettingsMeta {
    pub hwnd_raw: isize,
    pub plate: PhysRect,
    pub animating: bool,
    pub dirty: bool,
}

struct SettingsModel {
    hwnd_raw: isize,
    scale: f32,
    pad_phys: i32,
    content_w_phys: i32,
    content_h_phys: i32,
    plate: PhysRect,
    content: PhysRect,
    config: BarConfig,
    toggles: Vec<GlassToggle>,
    buttons: Vec<GlassButton>,
    cursor_local_log: [f32; 2],
    last_woke_cursor_log: [f32; 2],
    tracking_leave: bool,
    animating: bool,
    dirty: bool,
    bg_rev: u64,
    bg_dirty: bool,
    fg_rev: u64,
    fg_dirty: bool,
    last_theme_light: Option<bool>,
}

impl SettingsModel {
    fn new(hwnd: HWND, scale: f32, plate: PhysRect, content: PhysRect) -> Self {
        let scale = scale.max(1.0);
        let pad_phys = (SETTINGS_SHADOW_PAD_LOGICAL * scale).round() as i32;
        let content_w_phys = (CONTENT_W_LOGICAL * scale).round() as i32;
        let content_h_phys = (CONTENT_H_LOGICAL * scale).round() as i32;
        let config = BarConfig::load_or_default(crate::paths::config_file_path());

        let toggles = build_toggles(&config);
        let sys = read_system_taskbar_settings();
        let buttons = build_buttons(
            config.theme,
            config.bar_mode,
            config.resolve_alignment(sys),
            config.resolve_combine_mode(sys),
        );

        Self {
            hwnd_raw: hwnd.0 as isize,
            scale,
            pad_phys,
            content_w_phys,
            content_h_phys,
            plate,
            content,
            config,
            toggles,
            buttons,
            cursor_local_log: [-1000.0, -1000.0],
            last_woke_cursor_log: [-1000.0, -1000.0],
            tracking_leave: false,
            animating: false,
            dirty: true,
            bg_rev: 0,
            bg_dirty: true,
            fg_rev: 0,
            fg_dirty: true,
            last_theme_light: None,
        }
    }

    fn hit_any_control(&self, lx: f32, ly: f32) -> bool {
        self.buttons.iter().any(|b| b.rect.contains(lx, ly))
            || self.toggles.iter().any(|t| t.hit_rect().contains(lx, ly))
    }

    fn sync_option_buttons(&mut self) {
        let sys = read_system_taskbar_settings();
        let active_align = self.config.resolve_alignment(sys);
        let active_combine = self.config.resolve_combine_mode(sys);
        for b in &mut self.buttons {
            let selected = match b.id {
                BTN_THEME_SYSTEM => Some(self.config.theme == ThemeMode::System),
                BTN_THEME_CLEAR => Some(self.config.theme == ThemeMode::Clear),
                BTN_THEME_DARK => Some(self.config.theme == ThemeMode::Dark),
                BTN_MODE_TASKBAR => Some(self.config.bar_mode == BarShellMode::FullWidth),
                BTN_MODE_DOCK => Some(self.config.bar_mode == BarShellMode::DockIsland),
                BTN_ALIGN_LEFT => Some(active_align == ResolvedAlignment::Left),
                BTN_ALIGN_CENTER => Some(active_align == ResolvedAlignment::Center),
                BTN_COMBINE_ALWAYS => Some(active_combine == ResolvedCombineMode::Always),
                BTN_COMBINE_WHEN_FULL => Some(active_combine == ResolvedCombineMode::WhenFull),
                BTN_COMBINE_NEVER => Some(active_combine == ResolvedCombineMode::Never),
                _ => None,
            };
            if let Some(is_active) = selected {
                b.tone = if is_active {
                    GlassButtonTone::Accent
                } else {
                    GlassButtonTone::Neutral
                };
            }
        }
        self.fg_dirty = true;
    }

    fn rebuild_mode_layout(&mut self) {
        let sys = read_system_taskbar_settings();
        self.toggles = build_toggles(&self.config);
        self.buttons = build_buttons(
            self.config.theme,
            self.config.bar_mode,
            self.config.resolve_alignment(sys),
            self.config.resolve_combine_mode(sys),
        );
        self.bg_dirty = true;
        self.fg_dirty = true;
        self.dirty = true;
    }

    fn save_config(&self) {
        let path = crate::paths::config_file_path();
        if let Err(err) = self.config.save(&path) {
            log::warn!("[settings] save failed: {err}");
        } else {
            mark_bar_config_dirty();
        }
    }

    fn apply_theme(&mut self, mode: ThemeMode) {
        if self.config.theme == mode {
            return;
        }
        self.config.theme = mode;
        self.save_config();
        self.sync_option_buttons();
        self.dirty = true;
    }

    fn apply_bar_mode(&mut self, mode: BarShellMode) {
        if self.config.bar_mode == mode {
            return;
        }
        self.config.bar_mode = mode;
        self.save_config();
        self.rebuild_mode_layout();
    }

    fn apply_alignment(&mut self, align: TaskbarAlignment) {
        if self.config.alignment == align {
            return;
        }
        self.config.alignment = align;
        self.save_config();
        self.sync_option_buttons();
        self.dirty = true;
    }

    fn apply_combine_mode(&mut self, mode: CombineMode) {
        if self.config.combine_mode == mode {
            return;
        }
        self.config.combine_mode = mode;
        self.save_config();
        self.sync_option_buttons();
        self.dirty = true;
    }

    fn reset_defaults(&mut self) {
        let def = BarConfig::default();
        let mode_changed = self.config.bar_mode != def.bar_mode;
        self.config.theme = def.theme;
        self.config.bar_mode = def.bar_mode;
        self.config.alignment = def.alignment;
        self.config.combine_mode = def.combine_mode;
        self.config.show_search_button = def.show_search_button;
        self.config.show_task_view_button = def.show_task_view_button;
        self.config.dock_magnify = def.dock_magnify;
        self.save_config();
        if mode_changed {
            self.rebuild_mode_layout();
        } else {
            self.sync_option_buttons();
            self.toggles[TOGGLE_SEARCH_IDX].set_checked_animated(def.show_search_button);
            self.toggles[TOGGLE_TASK_VIEW_IDX].set_checked_animated(def.show_task_view_button);
            if let Some(t) = self.toggles.get_mut(TOGGLE_DOCK_MAGNIFY_IDX) {
                t.set_checked_animated(def.dock_magnify);
            }
        }
        self.animating = true;
        self.dirty = true;
    }

    fn update_rect(&mut self, wr: RECT) {
        let plate = PhysRect {
            left: wr.left,
            top: wr.top,
            right: wr.right,
            bottom: wr.bottom,
        };
        let content = PhysRect {
            left: plate.left + self.pad_phys,
            top: plate.top + self.pad_phys,
            right: plate.left + self.pad_phys + self.content_w_phys,
            bottom: plate.top + self.pad_phys + self.content_h_phys,
        };
        if plate != self.plate {
            self.plate = plate;
            self.content = content;
            self.dirty = true;
        }
    }

    fn rasterize_static_bg(&self, is_light: bool) -> SettingsOverlayBitmap {
        let w = self.content_w_phys.max(1);
        let h = self.content_h_phys.max(1);
        let mut pixels = vec![0u32; (w * h) as usize];

        let primary_col = if is_light { 0x111318ff } else { 0xf5f6f8ff };
        let section_col = if is_light { 0x6b7280ff } else { 0x8e929eff };
        let divider_col = if is_light { 0x00000014 } else { 0xffffff14 };

        let is_dock = self.config.is_dock_mode();
        let shift = if is_dock { 0.0 } else { 47.0 };

        // Crisp 1px hairline dividers between rows & sections (zero cards, zero boxes!).
        let dividers: &[f32] = if is_dock {
            &[230.0, 277.0, 324.0, 371.0]
        } else {
            &[230.0, 277.0, 324.0, 371.0, 418.0]
        };
        for &y in dividers {
            paint_divider(
                &mut pixels,
                w,
                h,
                MARGIN_X,
                CONTENT_W_LOGICAL - MARGIN_X,
                y,
                divider_col,
                self.scale,
            );
        }

        let mut labels = vec![
            // Large clean top-left page title ("设置")
            UiLabelPaint {
                text: "设置".into(),
                rect: UiRect::new(MARGIN_X, 20.0, 200.0, 30.0),
                font_px: 22.0,
                latin_weight: 700,
                cjk_weight: 600,
                color: primary_col,
                centered: false,
            },
            // Section 1: 外观
            UiLabelPaint {
                text: "外观".into(),
                rect: UiRect::new(MARGIN_X, 74.0, 200.0, 16.0),
                font_px: 11.5,
                latin_weight: 600,
                cjk_weight: 500,
                color: section_col,
                centered: false,
            },
            // Section 2: 任务栏
            UiLabelPaint {
                text: "任务栏".into(),
                rect: UiRect::new(MARGIN_X, 160.0, 200.0, 16.0),
                font_px: 11.5,
                latin_weight: 600,
                cjk_weight: 500,
                color: section_col,
                centered: false,
            },
            UiLabelPaint {
                text: "模式".into(),
                rect: UiRect::new(MARGIN_X, 184.0, 200.0, 46.0),
                font_px: 13.5,
                latin_weight: 500,
                cjk_weight: 400,
                color: primary_col,
                centered: false,
            },
            UiLabelPaint {
                text: "显示搜索按钮".into(),
                rect: UiRect::new(MARGIN_X, 231.0, 320.0, 46.0),
                font_px: 13.5,
                latin_weight: 500,
                cjk_weight: 400,
                color: primary_col,
                centered: false,
            },
            UiLabelPaint {
                text: "显示任务视图按钮".into(),
                rect: UiRect::new(MARGIN_X, 278.0, 320.0, 46.0),
                font_px: 13.5,
                latin_weight: 500,
                cjk_weight: 400,
                color: primary_col,
                centered: false,
            },
        ];
        if is_dock {
            labels.push(UiLabelPaint {
                text: "悬停放大图标".into(),
                rect: UiRect::new(MARGIN_X, 325.0, 320.0, 46.0),
                font_px: 13.5,
                latin_weight: 500,
                cjk_weight: 400,
                color: primary_col,
                centered: false,
            });
        } else {
            labels.push(UiLabelPaint {
                text: "对齐方式".into(),
                rect: UiRect::new(MARGIN_X, 325.0, 200.0, 46.0),
                font_px: 13.5,
                latin_weight: 500,
                cjk_weight: 400,
                color: primary_col,
                centered: false,
            });
            labels.push(UiLabelPaint {
                text: "合并按钮".into(),
                rect: UiRect::new(MARGIN_X, 372.0, 200.0, 46.0),
                font_px: 13.5,
                latin_weight: 500,
                cjk_weight: 400,
                color: primary_col,
                centered: false,
            });
        }
        labels.extend([
            // Section 3: 配置
            UiLabelPaint {
                text: "配置".into(),
                rect: UiRect::new(MARGIN_X, 398.0 + shift, 200.0, 16.0),
                font_px: 11.5,
                latin_weight: 600,
                cjk_weight: 500,
                color: section_col,
                centered: false,
            },
            // Section 4: 关于 (left-aligned with page axis, GitHub centered vertically on the right)
            UiLabelPaint {
                text: "关于".into(),
                rect: UiRect::new(MARGIN_X, 488.0 + shift, 200.0, 16.0),
                font_px: 11.5,
                latin_weight: 600,
                cjk_weight: 500,
                color: section_col,
                centered: false,
            },
            UiLabelPaint {
                text: "山鬼".into(),
                rect: UiRect::new(MARGIN_X, 514.0 + shift, 40.0, 20.0),
                font_px: 15.0,
                latin_weight: 600,
                cjk_weight: 600,
                color: primary_col,
                centered: false,
            },
            UiLabelPaint {
                text: APP_VERSION.into(),
                rect: UiRect::new(MARGIN_X + 37.0, 516.0 + shift, 120.0, 18.0),
                font_px: 11.5,
                latin_weight: 500,
                cjk_weight: 400,
                color: section_col,
                centered: false,
            },
            UiLabelPaint {
                text: "「表独立兮山之上，云容容兮而在下」".into(),
                rect: UiRect::new(MARGIN_X - 5.0, 540.0 + shift, 310.0, 18.0),
                font_px: 12.5,
                latin_weight: 400,
                cjk_weight: 400,
                color: section_col,
                centered: false,
            },
        ]);
        paint_labels(&mut pixels, w, h, &labels, self.scale);

        SettingsOverlayBitmap {
            rev: self.bg_rev,
            width: w as u32,
            height: h as u32,
            pixels,
        }
    }

    fn rasterize_static_fg(&self, is_light: bool) -> SettingsOverlayBitmap {
        let w = self.content_w_phys.max(1);
        let h = self.content_h_phys.max(1);
        let mut pixels = vec![0u32; (w * h) as usize];

        let labels: Vec<UiLabelPaint> = self.buttons.iter().map(|b| b.to_label(is_light)).collect();
        paint_labels(&mut pixels, w, h, &labels, self.scale);

        SettingsOverlayBitmap {
            rev: self.fg_rev,
            width: w as u32,
            height: h as u32,
            pixels,
        }
    }
}

fn build_toggles(config: &BarConfig) -> Vec<GlassToggle> {
    let toggle_x = CONTENT_W_LOGICAL - MARGIN_X - TOGGLE_TRACK_W;
    let pad_y = (46.0 - TOGGLE_TRACK_H) * 0.5;
    let mut list = vec![
        GlassToggle::new(toggle_x, 231.0 + pad_y, config.show_search_button),
        GlassToggle::new(toggle_x, 278.0 + pad_y, config.show_task_view_button),
    ];
    if config.is_dock_mode() {
        list.push(GlassToggle::new(toggle_x, 325.0 + pad_y, config.dock_magnify));
    }
    list
}

fn build_buttons(
    active_theme: ThemeMode,
    active_mode: BarShellMode,
    active_align: ResolvedAlignment,
    active_combine: ResolvedCombineMode,
) -> Vec<GlassButton> {
    let tone_if = |on: bool| {
        if on {
            GlassButtonTone::Accent
        } else {
            GlassButtonTone::Neutral
        }
    };
    let is_dock = active_mode == BarShellMode::DockIsland;
    let shift = if is_dock { 0.0 } else { 47.0 };

    // 3 equal-width theme buttons aligned to `[MARGIN_X .. CONTENT_W - MARGIN_X]` (`412dp`)
    // (`ThemeMode::Frost` intentionally hidden from Settings until its frost optics are polished).
    let gap = 10.0;
    let btn_w = (CONTENT_W_LOGICAL - MARGIN_X * 2.0 - gap * 2.0) / 3.0;
    let right_edge = CONTENT_W_LOGICAL - MARGIN_X;
    let seg_gap = 8.0;
    let pair_w = 64.0;
    let combine_w = 58.0;
    let y_theme = 100.0;
    let y_mode = 192.0;
    let y_align = 333.0;
    let y_combine = 380.0;
    let y_actions = 424.0 + shift;

    let mut buttons = vec![
        // Single top-right circular Liquid Glass close button (`26×26`, aligned to "设置")
        GlassButton::new(
            BTN_CLOSE,
            UiRect::new(right_edge - 26.0, 22.0, 26.0, 26.0),
            "×",
            GlassButtonTone::WindowClose,
        ),
        // Section 1: 3-way Liquid Glass theme selector
        GlassButton::new(
            BTN_THEME_SYSTEM,
            UiRect::new(MARGIN_X, y_theme, btn_w, 32.0),
            "跟随系统",
            tone_if(active_theme == ThemeMode::System),
        ),
        GlassButton::new(
            BTN_THEME_CLEAR,
            UiRect::new(MARGIN_X + (btn_w + gap), y_theme, btn_w, 32.0),
            "通透",
            tone_if(active_theme == ThemeMode::Clear),
        ),
        GlassButton::new(
            BTN_THEME_DARK,
            UiRect::new(MARGIN_X + (btn_w + gap) * 2.0, y_theme, btn_w, 32.0),
            "暗黑",
            tone_if(active_theme == ThemeMode::Dark),
        ),
        // Section 2: Shell mode (`标准` / `Dock`)
        GlassButton::new(
            BTN_MODE_TASKBAR,
            UiRect::new(right_edge - pair_w * 2.0 - seg_gap, y_mode, pair_w, 30.0),
            "标准",
            tone_if(active_mode == BarShellMode::FullWidth),
        ),
        GlassButton::new(
            BTN_MODE_DOCK,
            UiRect::new(right_edge - pair_w, y_mode, pair_w, 30.0),
            "Dock",
            tone_if(active_mode == BarShellMode::DockIsland),
        ),
    ];

    if !is_dock {
        buttons.extend([
            // Taskbar alignment (`居左` / `居中`)
            GlassButton::new(
                BTN_ALIGN_LEFT,
                UiRect::new(right_edge - pair_w * 2.0 - seg_gap, y_align, pair_w, 30.0),
                "居左",
                tone_if(active_align == ResolvedAlignment::Left),
            ),
            GlassButton::new(
                BTN_ALIGN_CENTER,
                UiRect::new(right_edge - pair_w, y_align, pair_w, 30.0),
                "居中",
                tone_if(active_align == ResolvedAlignment::Center),
            ),
            // Combine taskbar buttons (`合并` / `满时` / `不合并`)
            GlassButton::new(
                BTN_COMBINE_ALWAYS,
                UiRect::new(
                    right_edge - combine_w * 3.0 - seg_gap * 2.0,
                    y_combine,
                    combine_w,
                    30.0,
                ),
                "合并",
                tone_if(active_combine == ResolvedCombineMode::Always),
            ),
            GlassButton::new(
                BTN_COMBINE_WHEN_FULL,
                UiRect::new(
                    right_edge - combine_w * 2.0 - seg_gap,
                    y_combine,
                    combine_w,
                    30.0,
                ),
                "满时",
                tone_if(active_combine == ResolvedCombineMode::WhenFull),
            ),
            GlassButton::new(
                BTN_COMBINE_NEVER,
                UiRect::new(right_edge - combine_w, y_combine, combine_w, 30.0),
                "不合并",
                tone_if(active_combine == ResolvedCombineMode::Never),
            ),
        ]);
    }

    buttons.extend([
        // Section 3: Practical config actions
        GlassButton::new(
            BTN_OPEN_CONFIG_DIR,
            UiRect::new(MARGIN_X, y_actions, 114.0, 32.0),
            "打开配置目录",
            GlassButtonTone::Neutral,
        ),
        GlassButton::new(
            BTN_RESET_DEFAULTS,
            UiRect::new(MARGIN_X + 126.0, y_actions, 88.0, 32.0),
            "恢复默认",
            GlassButtonTone::Neutral,
        ),
        // Section 4: About — GitHub button right-aligned, vertically centered with the two-line block
        GlassButton::new(
            BTN_OPEN_GITHUB,
            UiRect::new(right_edge - 82.0, 520.0 + shift, 82.0, 32.0),
            "GitHub",
            GlassButtonTone::Neutral,
        ),
    ]);
    buttons
}

fn open_config_directory() {
    let dir = crate::paths::config_dir();
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::process::Command::new("explorer.exe").arg(&dir).spawn();
}

fn open_github_repo() {
    let _ = std::process::Command::new("explorer.exe")
        .arg(GITHUB_URL)
        .spawn();
}

/// Non-stepping snapshot for `SettingsGlass::begin_frame`.
pub(crate) fn peek_settings_meta() -> Option<SettingsMeta> {
    let guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().map(|m| SettingsMeta {
        hwnd_raw: m.hwnd_raw,
        plate: m.plate,
        animating: m.animating,
        dirty: m.dirty,
    })
}

/// Clears the shared model if the HWND was destroyed externally.
pub(crate) fn clear_settings_if_dead(hwnd_raw: isize) {
    let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|m| m.hwnd_raw == hwnd_raw) {
        *guard = None;
    }
}

/// Steps Toggle & Button spring physics on the D3D11 glass thread right after hardware VSync
/// `wait_for_frame()`, emitting GPU tracks, glass controls, and GPU-scaled button label quads.
pub(crate) fn step_settings_for_glass(
    dt: f32,
    theme_kind: GlassThemeKind,
) -> Option<(
    SettingsSurfaceFrame,
    Option<SettingsOverlayBitmap>,
    Option<SettingsOverlayBitmap>,
)> {
    let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
    let m = guard.as_mut()?;

    let mut still_moving = false;
    for t in &mut m.toggles {
        still_moving |= t.tick_dt(dt);
    }
    for b in &mut m.buttons {
        still_moving |= b.tick_dt(dt);
    }
    m.animating = still_moving;
    m.dirty = false;

    let is_light = theme_kind.uses_dark_ink();
    let theme_changed = m.last_theme_light != Some(is_light);
    if theme_changed {
        m.last_theme_light = Some(is_light);
        m.fg_dirty = true;
    }

    let bg_bmp = if theme_changed || m.bg_dirty {
        m.bg_dirty = false;
        m.bg_rev = m.bg_rev.wrapping_add(1).max(1);
        Some(m.rasterize_static_bg(is_light))
    } else {
        None
    };

    let fg_bmp = if m.fg_dirty {
        m.fg_dirty = false;
        m.fg_rev = m.fg_rev.wrapping_add(1).max(1);
        Some(m.rasterize_static_fg(is_light))
    } else {
        None
    };

    let origin_phys = (m.pad_phys as f32, m.pad_phys as f32);
    let fg_size_phys = (m.content_w_phys as f32, m.content_h_phys as f32);

    let mut tracks = Vec::with_capacity(m.toggles.len());
    let mut controls = Vec::with_capacity(m.buttons.len() + m.toggles.len());
    let mut fg_quads = Vec::with_capacity(m.buttons.len());

    for b in &m.buttons {
        controls.push(b.to_gpu(origin_phys, m.scale, is_light));
        fg_quads.push(b.to_label_quad(origin_phys, m.scale, fg_size_phys));
    }
    for t in &m.toggles {
        tracks.push(t.to_track_gpu(origin_phys, m.scale, is_light));
        controls.push(t.to_droplet_gpu(origin_phys, m.scale));
    }

    let cursor_px = [
        origin_phys.0 + m.cursor_local_log[0] * m.scale,
        origin_phys.1 + m.cursor_local_log[1] * m.scale,
    ];

    let frame = SettingsSurfaceFrame {
        content: m.content,
        plate: m.plate,
        corner_logical: CORNER_LOGICAL,
        scale: m.scale,
        cursor_px,
        animating: still_moving,
        tracks,
        controls,
        fg_quads,
    };
    Some((frame, bg_bmp, fg_bmp))
}

/// Syncs ShanGui's active resolved glass theme live to the Settings window if open.
pub(super) fn sync_theme(_is_light: bool, _cx: &mut gpui::App) {
    if let Ok(mut guard) = SETTINGS_MODEL.lock() {
        if let Some(m) = guard.as_mut() {
            m.dirty = true;
            drop(guard);
            bridge::signal_menu();
        }
    }
}

/// Opens the native Settings window, or restores and focuses it if already open.
pub(super) fn open_or_focus(_cx: &mut gpui::App) {
    let Some(host) = ensure_host_hwnd() else {
        return;
    };
    unsafe {
        let _ = PostMessageW(Some(host), WM_APP_OPEN, WPARAM(0), LPARAM(0));
    }
}

fn ensure_host_hwnd() -> Option<HWND> {
    let raw = *HOST_HWND.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<isize>(1);
        let spawned = std::thread::Builder::new()
            .name("glass-settings-host".into())
            .spawn(move || run_host_thread(tx));
        if spawned.is_err() {
            return 0;
        }
        rx.recv().unwrap_or(0)
    });
    if raw == 0 {
        None
    } else {
        Some(HWND(raw as *mut core::ffi::c_void))
    }
}

fn run_host_thread(ready_tx: std::sync::mpsc::SyncSender<isize>) {
    unsafe {
        let Ok(h_inst) = GetModuleHandleW(None) else {
            let _ = ready_tx.send(0);
            return;
        };
        let host_class = w!("LiquidGlassSettingsHost");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(host_wndproc),
            hInstance: h_inst.into(),
            lpszClassName: host_class,
            ..Default::default()
        });
        let win_class = w!("LiquidGlassSettingsWindow");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_wndproc),
            hInstance: h_inst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: win_class,
            ..Default::default()
        });

        let Ok(host) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            host_class,
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(h_inst.into()),
            None,
        ) else {
            let _ = ready_tx.send(0);
            return;
        };

        let _ = ready_tx.send(host.0 as isize);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn host_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_APP_OPEN {
        open_or_focus_on_host_thread();
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn open_or_focus_on_host_thread() {
    let existing = {
        let guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .map(|m| HWND(m.hwnd_raw as *mut core::ffi::c_void))
            .filter(|&h| unsafe { IsWindow(Some(h)).as_bool() })
    };
    if let Some(hwnd) = existing {
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let _ = SetForegroundWindow(hwnd);
        }
        if let Ok(mut guard) = SETTINGS_MODEL.lock() {
            if let Some(m) = guard.as_mut() {
                m.dirty = true;
            }
        }
        bridge::signal_menu();
        return;
    }

    let (mon_rect, scale) = primary_monitor_and_scale();
    let pad = (SETTINGS_SHADOW_PAD_LOGICAL * scale).round() as i32;
    let cw = (CONTENT_W_LOGICAL * scale).round() as i32;
    let ch = (CONTENT_H_LOGICAL * scale).round() as i32;
    let pw = cw + pad * 2;
    let ph = ch + pad * 2;
    let left = mon_rect.left + (mon_rect.width() - pw) / 2;
    let top = mon_rect.top + (mon_rect.height() - ph) / 2;

    unsafe {
        let Ok(h_inst) = GetModuleHandleW(None) else {
            return;
        };
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_APPWINDOW | WS_EX_NOREDIRECTIONBITMAP,
            w!("LiquidGlassSettingsWindow"),
            w!("设置"),
            WS_POPUP | WS_MINIMIZEBOX | WS_SYSMENU | WS_VISIBLE,
            left,
            top,
            pw,
            ph,
            None,
            None,
            Some(h_inst.into()),
            None,
        ) else {
            return;
        };
        crate::win32::dwm::disable_dwm_frame(hwnd);

        let plate = PhysRect {
            left,
            top,
            right: left + pw,
            bottom: top + ph,
        };
        let content = PhysRect {
            left: left + pad,
            top: top + pad,
            right: left + pad + cw,
            bottom: top + pad + ch,
        };
        {
            let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(SettingsModel::new(hwnd, scale, plate, content));
        }
        bridge::signal_menu();

        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = SetForegroundWindow(hwnd);
    }
}

fn primary_monitor_and_scale() -> (PhysRect, f32) {
    unsafe {
        let hmon = MonitorFromWindow(HWND::default(), MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let rect = if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            PhysRect {
                left: mi.rcWork.left,
                top: mi.rcWork.top,
                right: mi.rcWork.right,
                bottom: mi.rcWork.bottom,
            }
        } else {
            PhysRect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            }
        };
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        let scale = if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
            && dpi_x >= 96
        {
            dpi_x as f32 / 96.0
        } else {
            1.0
        };
        (rect, scale)
    }
}

fn lparam_to_client(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xffff) as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
    (x, y)
}

unsafe extern "system" fn window_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => {
            let sx = (lparam.0 & 0xffff) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
            let hit = {
                let guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
                let Some(m) = guard.as_ref() else {
                    return LRESULT(HTCLIENT as isize);
                };
                let lx = (sx - m.content.left) as f32 / m.scale;
                let ly = (sy - m.content.top) as f32 / m.scale;
                if lx < 0.0 || ly < 0.0 || lx > CONTENT_W_LOGICAL || ly > CONTENT_H_LOGICAL {
                    HTTRANSPARENT as u32
                } else if ly <= TITLEBAR_DRAG_H && !m.hit_any_control(lx, ly) {
                    HTCAPTION
                } else {
                    HTCLIENT
                }
            };
            LRESULT(hit as isize)
        }
        WM_SETCURSOR => {
            unsafe {
                if let Ok(cur) = LoadCursorW(None, IDC_ARROW) {
                    let _ = windows::Win32::UI::WindowsAndMessaging::SetCursor(Some(cur));
                }
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            let (cx, cy) = lparam_to_client(lparam);
            let captured = {
                let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
                let Some(m) = guard.as_mut() else {
                    return LRESULT(0);
                };
                let lx = (cx - m.pad_phys) as f32 / m.scale;
                let ly = (cy - m.pad_phys) as f32 / m.scale;
                m.cursor_local_log = [lx, ly];

                let mut hit = false;
                for b in &mut m.buttons {
                    if b.on_pointer_down(lx, ly) {
                        hit = true;
                        if b.tone == GlassButtonTone::WindowClose {
                            m.fg_dirty = true;
                        }
                        break;
                    }
                }
                if !hit {
                    for t in &mut m.toggles {
                        if t.on_pointer_down(lx, ly) {
                            hit = true;
                            break;
                        }
                    }
                }
                if hit {
                    m.animating = true;
                    m.dirty = true;
                }
                hit
            };
            if captured {
                unsafe {
                    let _ = SetCapture(hwnd);
                }
                bridge::signal_menu();
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (cx, cy) = lparam_to_client(lparam);
            let (need_track, woke) = {
                let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
                let Some(m) = guard.as_mut() else {
                    return LRESULT(0);
                };
                let lx = (cx - m.pad_phys) as f32 / m.scale;
                let ly = (cy - m.pad_phys) as f32 / m.scale;
                m.cursor_local_log = [lx, ly];

                let need_track = !m.tracking_leave;
                m.tracking_leave = true;

                let mut changed = false;
                let mut any_hovered = false;
                for b in &mut m.buttons {
                    if b.on_pointer_move(lx, ly) {
                        changed = true;
                        if b.tone == GlassButtonTone::WindowClose
                            && m.last_theme_light == Some(true)
                        {
                            m.fg_dirty = true;
                        }
                    }
                    any_hovered |= b.is_hovered();
                }
                for t in &mut m.toggles {
                    if t.on_pointer_move(lx) {
                        changed = true;
                    }
                }

                let dx = lx - m.last_woke_cursor_log[0];
                let dy = ly - m.last_woke_cursor_log[1];
                let moved_enough = any_hovered && (dx * dx + dy * dy) >= 2.25;
                if changed || moved_enough {
                    m.last_woke_cursor_log = [lx, ly];
                    if changed {
                        m.animating = true;
                    }
                    m.dirty = true;
                    (need_track, true)
                } else {
                    (need_track, false)
                }
            };
            if need_track {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                unsafe {
                    let _ = TrackMouseEvent(&mut tme);
                }
            }
            if woke {
                bridge::signal_menu();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let woke = {
                let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(m) = guard.as_mut() {
                    m.tracking_leave = false;
                    m.cursor_local_log = [-1000.0, -1000.0];
                    let mut changed = false;
                    for b in &mut m.buttons {
                        if b.clear_hover() {
                            changed = true;
                            if b.tone == GlassButtonTone::WindowClose
                                && m.last_theme_light == Some(true)
                            {
                                m.fg_dirty = true;
                            }
                        }
                    }
                    if changed {
                        m.animating = true;
                        m.dirty = true;
                    }
                    changed
                } else {
                    false
                }
            };
            if woke {
                bridge::signal_menu();
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            unsafe {
                let _ = ReleaseCapture();
            }
            let (cx, cy) = lparam_to_client(lparam);
            let (should_close, open_dir, open_github, woke) = {
                let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
                let Some(m) = guard.as_mut() else {
                    return LRESULT(0);
                };
                let lx = (cx - m.pad_phys) as f32 / m.scale;
                let ly = (cy - m.pad_phys) as f32 / m.scale;
                m.cursor_local_log = [lx, ly];

                let mut clicked_id = None;
                for b in &mut m.buttons {
                    if b.on_pointer_up(lx, ly) {
                        clicked_id = Some(b.id);
                    }
                }
                if let Some(val) = m.toggles[TOGGLE_SEARCH_IDX].on_pointer_up(lx) {
                    m.config.show_search_button = val;
                    m.save_config();
                }
                if let Some(val) = m.toggles[TOGGLE_TASK_VIEW_IDX].on_pointer_up(lx) {
                    m.config.show_task_view_button = val;
                    m.save_config();
                }
                if let Some(val) = m
                    .toggles
                    .get_mut(TOGGLE_DOCK_MAGNIFY_IDX)
                    .and_then(|t| t.on_pointer_up(lx))
                {
                    m.config.dock_magnify = val;
                    m.save_config();
                }

                let mut should_close = false;
                let mut open_dir = false;
                let mut open_github = false;
                if let Some(bid) = clicked_id {
                    match bid {
                        BTN_CLOSE => should_close = true,
                        BTN_THEME_SYSTEM => m.apply_theme(ThemeMode::System),
                        BTN_THEME_CLEAR => m.apply_theme(ThemeMode::Clear),
                        BTN_THEME_DARK => m.apply_theme(ThemeMode::Dark),
                        BTN_MODE_TASKBAR => m.apply_bar_mode(BarShellMode::FullWidth),
                        BTN_MODE_DOCK => m.apply_bar_mode(BarShellMode::DockIsland),
                        BTN_ALIGN_LEFT => m.apply_alignment(TaskbarAlignment::Left),
                        BTN_ALIGN_CENTER => m.apply_alignment(TaskbarAlignment::Center),
                        BTN_COMBINE_ALWAYS => m.apply_combine_mode(CombineMode::Always),
                        BTN_COMBINE_WHEN_FULL => m.apply_combine_mode(CombineMode::WhenFull),
                        BTN_COMBINE_NEVER => m.apply_combine_mode(CombineMode::Never),
                        BTN_OPEN_CONFIG_DIR => open_dir = true,
                        BTN_RESET_DEFAULTS => m.reset_defaults(),
                        BTN_OPEN_GITHUB => open_github = true,
                        _ => {}
                    }
                }

                m.animating = true;
                m.dirty = true;
                (should_close, open_dir, open_github, true)
            };
            if open_dir {
                open_config_directory();
            }
            if open_github {
                open_github_repo();
            }
            if should_close {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            } else if woke {
                bridge::signal_menu();
            }
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 == VK_ESCAPE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_MOVE | WM_WINDOWPOSCHANGED => {
            let mut wr = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut wr) }.is_ok() {
                let woke = {
                    let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(m) = guard.as_mut() {
                        m.update_rect(wr);
                        m.dirty
                    } else {
                        false
                    }
                };
                if woke {
                    bridge::signal_menu();
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            {
                let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
                *guard = None;
            }
            bridge::signal_menu();
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

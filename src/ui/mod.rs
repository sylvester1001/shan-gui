//! Bar UI root view (`IslandUiView`): state, layout metrics, and top-level render composition.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use gpui::{
    Bounds, BoxShadow, Context, Corners, InteractiveElement, IntoElement, MouseButton,
    MouseMoveEvent, MouseUpEvent, ParentElement, Render, Size, Styled, Window, canvas, div, point,
    prelude::FluentBuilder, px, rgba,
};

use crate::{
    config::{BarConfigWatcher, ResolvedAlignment, ResolvedCombineMode},
    layout::{BarLayout, PhysRect, ResolvedGeometry},
    taskbar::{
        fullscreen::FullscreenDetector,
        hover_tip,
        menu::{MenuAnchor, request_bar_settings_menu},
        pinned::{PinnedAction, PinnedItem, items_for_config},
        pins::{ProgramRef, TrackOrder},
        plugin::{PluginRegistry, PluginSlot},
        sys_controls::{SystemStatus, current_system_status, toggle_ime},
        tasks::TaskWindowItem,
    },
};

mod anchor;
mod components;
mod dock_wave;
mod drag_input;
mod drag_motion;
mod focus;
pub(crate) mod palette;
mod poll;
mod right_zone;
pub(crate) mod settings;
pub(crate) mod text_shadow;
mod track;
pub(crate) mod typography;
#[cfg(windows)]
mod win32_host;

#[cfg(windows)]
pub use win32_host::ScopedGpuiInitialBoundsGuard;

use anchor::SlotLayout;
use dock_wave::{
    DockWaveState, WaveAnchor, WaveLayoutInput, solve_settled_peak_item, solve_wave_layout,
};
use drag_input::{SlotAction, SlotPress, TrackDrag, install_track_pointer};
use drag_motion::DragMotionState;
use focus::{PendingFocus, WindowSnapshot};
use track::{
    COMPACT_APP_ICON_SIZE, WaveDragContext, WaveIconPaint, WaveIndicatorPaint, WaveSlotBox,
    compact_pinned_icon_size,
};
use typography::resolve_typography;

/// Stable identity for one slot in the unified app track, decoupling anchor
/// lookup from raw child array indices.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum SlotKey {
    Pin(String),
    Group(String),
    Window(isize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum IconPressKey {
    Slot(SlotKey),
    System(String),
}

#[derive(Clone, Debug)]
struct IconPressAnim {
    key: IconPressKey,
    pressed: bool,
    scale: f32,
    vel: f32,
    last_tick: Instant,
}

pub struct IslandUiView {
    ui_hwnd_raw: isize,
    target_workarea: Option<PhysRect>,
    bar_logical_w: f32,
    bar_left_phys: i32,
    bar_width_phys: i32,
    bar_top_phys: i32,
    overflow_top_phys: i32,
    overflow_top_logical: f32,
    scale_factor: f32,
    bar_height: f32,
    bar_corner_radius: f32,
    config_watcher: BarConfigWatcher,
    pinned: Vec<PinnedItem>,
    windows: Vec<TaskWindowItem>,
    window_order: Vec<isize>,
    pending_focus: Option<PendingFocus>,
    last_window_sample_gen: u64,
    plugins: PluginRegistry,
    sys_status: SystemStatus,
    promoted_tray_icons: Vec<crate::taskbar::shell::tray_host::TrayIconEntry>,
    last_tray_host_gen: u64,
    tray_drag_visual: Option<crate::taskbar::shell::tray_drag::TrayDragVisual>,
    last_tray_drag_gen: u64,
    tray_parting: right_zone::TrayPartingAnim,
    search_open: bool,
    light_theme: bool,
    last_glass_theme: crate::theme::GlassThemeKind,
    pending_glass_theme: Option<crate::theme::GlassThemeKind>,
    startup_ready_armed: bool,
    last_snapshot: WindowSnapshot,
    fullscreen_detector: FullscreenDetector,
    fullscreen_hidden: bool,
    last_track_summary: String,
    track_order: TrackOrder,
    slot_bounds: Arc<Mutex<Vec<SlotLayout>>>,
    slot_keys: Vec<SlotKey>,
    slot_presses: Vec<SlotPress>,
    drag: Option<TrackDrag>,
    drag_motion: DragMotionState,
    dock_width_current: f32,
    dock_width_initialized: bool,
    dock_width_animating: bool,
    dock_width_last_tick: Instant,
    dock_mode_blend: f32,
    was_dock_mode: bool,
    dock_wave: DockWaveState,
    wave_hit_x_span: (f32, f32),
    wave_overflow_hit_logical: Option<(f32, f32, f32, f32)>,
    last_wave_input: Option<WaveLayoutInput>,
    menu_pinned_wave_x: Option<f32>,
    icon_press: Option<IconPressAnim>,
    last_compact_icons: bool,
    right_zone_width_log: Arc<Mutex<f32>>,
    /// Distance in logical dp from the bar pill's right edge to the exact center of `^`.
    tray_chevron_from_pill_right_log: Arc<Mutex<Option<f32>>>,
    started_at: Instant,
    topology_sig: crate::layout::DisplayTopologySignature,
    relaunch_initiated: bool,
}

impl IslandUiView {
    pub fn new(
        layout: BarLayout,
        geom: ResolvedGeometry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        #[cfg(target_os = "windows")]
        let ui_hwnd_raw = crate::win32::window::hwnd_from_gpui_window(window)
            .map(|h| h.0 as isize)
            .unwrap_or(0);
        #[cfg(not(target_os = "windows"))]
        let ui_hwnd_raw = {
            let _ = window;
            0
        };

        #[cfg(target_os = "windows")]
        crate::taskbar::fullscreen::begin_startup_cloak(ui_hwnd_raw);

        #[cfg(target_os = "windows")]
        Self::spawn_startup_tasks(ui_hwnd_raw, layout, geom, cx);
        Self::spawn_config_wake_loop(cx);
        Self::spawn_poll_loop(cx);

        let mut config_watcher = BarConfigWatcher::new(crate::paths::config_file_path());
        crate::taskbar::pins::import_native_pins_if_needed(&mut config_watcher);
        crate::taskbar::shell::tray_host::import_native_tray_pins_if_needed(&mut config_watcher);
        let pinned = items_for_config(config_watcher.config());
        let light_theme = crate::taskbar::tasks::system_uses_light_theme();
        let initial_glass_theme =
            crate::theme::resolve_glass_theme(config_watcher.config().theme, light_theme);
        crate::glass::bridge::publish_theme(initial_glass_theme);
        crate::glass::bridge::publish_menu_font(
            config_watcher.config().font_preset,
            config_watcher.config().cjk_font_weight,
        );
        settings::sync_theme(
            crate::theme::resolve_settings_is_light(config_watcher.config().theme, light_theme),
            cx,
        );

        let initial_dock_mode = config_watcher.config().is_dock_mode();

        Self {
            ui_hwnd_raw,
            target_workarea: geom.target_workarea,
            bar_logical_w: f32::from(geom.bar_logical.size.width),
            bar_left_phys: geom.bar_phys.left,
            bar_width_phys: geom.bar_phys.width(),
            bar_top_phys: geom.bar_phys.top,
            overflow_top_phys: geom.overflow_top_phys,
            overflow_top_logical: geom.overflow_top_logical,
            scale_factor: geom.scale_factor,
            bar_height: layout.height,
            bar_corner_radius: layout.corner_radius,
            config_watcher,
            pinned,
            windows: Vec::new(),
            window_order: Vec::new(),
            pending_focus: None,
            last_window_sample_gen: 0,
            plugins: PluginRegistry::new(),
            sys_status: current_system_status(),
            promoted_tray_icons: Vec::new(),
            last_tray_host_gen: 0,
            tray_drag_visual: None,
            last_tray_drag_gen: 0,
            tray_parting: right_zone::TrayPartingAnim::default(),
            search_open: false,
            light_theme,
            last_glass_theme: initial_glass_theme,
            pending_glass_theme: None,
            startup_ready_armed: false,
            last_snapshot: Vec::new(),
            fullscreen_detector: FullscreenDetector::new(),
            fullscreen_hidden: false,
            last_track_summary: String::new(),
            track_order: TrackOrder::new(),
            slot_bounds: Arc::new(Mutex::new(Vec::new())),
            slot_keys: Vec::new(),
            slot_presses: Vec::new(),
            drag: None,
            drag_motion: DragMotionState::new(),
            dock_width_current: f32::from(geom.bar_logical.size.width),
            dock_width_initialized: false,
            dock_width_animating: false,
            dock_width_last_tick: Instant::now(),
            dock_mode_blend: if initial_dock_mode { 1.0 } else { 0.0 },
            was_dock_mode: initial_dock_mode,
            dock_wave: DockWaveState::new(),
            wave_hit_x_span: (0.0, 0.0),
            wave_overflow_hit_logical: None,
            last_wave_input: None,
            menu_pinned_wave_x: None,
            icon_press: None,
            last_compact_icons: false,
            right_zone_width_log: Arc::new(Mutex::new(266.0)),
            tray_chevron_from_pill_right_log: Arc::new(Mutex::new(None)),
            started_at: Instant::now(),
            topology_sig: crate::layout::DisplayTopologySignature::capture_current(),
            relaunch_initiated: false,
        }
    }

    /// Whether interactive hover wave magnification is currently eligible to activate.
    ///
    /// Note that all compact/merged modes (`compact_icons == true`) still render through the
    /// unified continuous strip renderer even when this returns `false` (with `gain = 0` and
    /// `peak_icon_dp = base_icon_dp`), so toggling hover magnification or transitioning
    /// `Dock <-> 标准` never shifts resting icon positions or clips indicator dots.
    pub(super) fn wave_magnify_eligible(&self) -> bool {
        let cfg = self.config_watcher.config();
        self.last_compact_icons
            && cfg.dock_magnify
            && (cfg.is_dock_mode() || !self.dock_width_animating)
    }

    /// Pins the magnification wave on the icon whose context menu was just opened (matching
    /// macOS Dock: the opened icon stays highlighted right beneath its menu until dismissed
    /// or another icon's menu is opened).
    pub(super) fn pin_wave_for_menu_at_x(&mut self, cursor_x: f32, cx: &mut Context<Self>) {
        if self.wave_magnify_eligible() {
            self.menu_pinned_wave_x = Some(cursor_x);
            if self.dock_wave.set_hover(true, cursor_x) {
                cx.notify();
            }
        } else {
            self.menu_pinned_wave_x = None;
        }
    }

    pub(super) fn pin_wave_for_menu_slot(
        &mut self,
        slot_key: Option<&SlotKey>,
        fallback_x: f32,
        cx: &mut Context<Self>,
    ) {
        let target_x = slot_key
            .and_then(|key| self.slot_keys.iter().position(|k| k == key))
            .and_then(|app_idx| {
                let input = self.last_wave_input?;
                dock_wave::solve_settled_peak_item(&input, input.sys_count + app_idx)
                    .map(|(cx_log, _, _)| cx_log)
            })
            .unwrap_or(fallback_x);
        self.pin_wave_for_menu_at_x(target_x, cx);
    }

    pub(super) fn clear_wave_menu_pin(&mut self, cx: &mut Context<Self>) {
        self.menu_pinned_wave_x = None;
        if self.dock_wave.clear_hover() {
            cx.notify();
        }
    }

    fn resting_pill_right_phys(&self, is_dock: bool, base_bar_w: f32) -> i32 {
        if is_dock {
            let resting_w_phys = (base_bar_w * self.scale_factor)
                .round()
                .clamp(120.0, self.bar_width_phys as f32);
            let resting_left = self.bar_left_phys
                + ((self.bar_width_phys as f32 - resting_w_phys) * 0.5).round() as i32;
            resting_left + resting_w_phys.round() as i32
        } else {
            self.bar_left_phys + self.bar_width_phys
        }
    }

    pub(super) fn tray_overflow_menu_anchor(&self) -> crate::taskbar::menu::MenuAnchor {
        let (ui_x, ui_y) = self.live_ui_origin_phys();
        let glass_top = ui_y + self.overflow_top_phys;
        let scale = self.scale_factor.max(1.0);
        let bar_h = (self.bar_height * scale).round().max(1.0) as i32;
        let half_w = (16.0 * scale).round() as i32;
        let cx = self
            .tray_overflow_anchor_x_phys()
            .unwrap_or(ui_x + self.bar_width_phys - (200.0 * scale).round() as i32);
        crate::taskbar::menu::MenuAnchor {
            button: crate::layout::PhysRect {
                left: cx - half_w,
                top: glass_top,
                right: cx + half_w,
                bottom: glass_top + bar_h,
            },
            bar_left: ui_x,
            bar_right: ui_x + self.bar_width_phys,
            bar_top: glass_top,
            scale,
        }
    }

    pub(super) fn tray_overflow_anchor_x_phys(&self) -> Option<i32> {
        let is_dock = self.config_watcher.config().is_dock_mode();
        let resting_bar_w = (self.dock_width_current + self.tray_parting.live_span_width())
            .clamp(280.0, self.bar_logical_w);
        if let Ok(guard) = self.tray_chevron_from_pill_right_log.lock() {
            if let Some(dist_log) = *guard {
                let pill_right = self.resting_pill_right_phys(is_dock, resting_bar_w);
                return Some(pill_right - (dist_log * self.scale_factor).round() as i32);
            }
        }
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::{Foundation::POINT, UI::WindowsAndMessaging::GetCursorPos};
            let mut pt = POINT::default();
            if unsafe { GetCursorPos(&mut pt) }.is_ok()
                && pt.x >= self.bar_left_phys
                && pt.x <= self.bar_left_phys + self.bar_width_phys
            {
                return Some(pt.x);
            }
        }
        None
    }

    pub(super) fn begin_icon_press(&mut self, key: IconPressKey, cx: &mut Context<Self>) {
        let now = Instant::now();
        let initial_scale = match self.icon_press.as_ref() {
            Some(prev) if prev.key == key => prev.scale,
            _ => 1.0,
        };
        self.icon_press = Some(IconPressAnim {
            key,
            pressed: true,
            scale: initial_scale,
            vel: -0.6,
            last_tick: now,
        });
        cx.notify();
    }

    pub(super) fn release_icon_press(&mut self, with_rebound: bool, cx: &mut Context<Self>) {
        if let Some(anim) = self.icon_press.as_mut() {
            if anim.pressed {
                anim.pressed = false;
                anim.last_tick = Instant::now();
                anim.vel = if with_rebound {
                    anim.vel.max(1.35)
                } else {
                    0.0
                };
                cx.notify();
            }
        }
    }

    fn tick_icon_press(&mut self, now: Instant) -> bool {
        let Some(anim) = self.icon_press.as_mut() else {
            return false;
        };
        let dt = now
            .saturating_duration_since(anim.last_tick)
            .as_secs_f32()
            .clamp(0.001, 0.033);
        anim.last_tick = now;

        let (target, stiffness, damping) = if anim.pressed {
            (0.88_f32, 640.0_f32, 44.0_f32)
        } else {
            (1.0_f32, 460.0_f32, 28.0_f32)
        };
        let sub_dt = dt * 0.5;
        for _ in 0..2 {
            let force = (target - anim.scale) * stiffness - anim.vel * damping;
            anim.vel += force * sub_dt;
            anim.scale = (anim.scale + anim.vel * sub_dt).clamp(0.82, 1.08);
        }

        if !anim.pressed && (anim.scale - 1.0).abs() < 0.0015 && anim.vel.abs() < 0.015 {
            self.icon_press = None;
            return false;
        }
        if anim.pressed && (anim.scale - target).abs() < 0.001 && anim.vel.abs() < 0.01 {
            anim.scale = target;
            anim.vel = 0.0;
            return false;
        }
        true
    }

    pub(super) fn icon_press_scale_for_slot(&self, key: &SlotKey) -> f32 {
        match self.icon_press.as_ref() {
            Some(anim) if matches!(&anim.key, IconPressKey::Slot(k) if k == key) => anim.scale,
            _ => 1.0,
        }
    }

    pub(super) fn icon_press_scale_for_system(&self, id: &str) -> f32 {
        match self.icon_press.as_ref() {
            Some(anim) if matches!(&anim.key, IconPressKey::System(k) if k == id) => anim.scale,
            _ => 1.0,
        }
    }

    pub(super) fn is_actively_animating(&self) -> bool {
        self.dock_wave.is_animating()
            || self.dock_width_animating
            || self.tray_parting.is_animating()
            || self.is_dragging()
            || self.icon_press.is_some()
    }

    /// Resting bottom Y (logical dp) for a wave icon of resting size `base_icon_dp`, aligned
    /// so its vertical center sits on an exact integer physical pixel across all DPI scales.
    pub(super) fn wave_rest_bottom(&self, base_icon_dp: f32) -> f32 {
        let scale = self.scale_factor.max(1.0);
        let rest_cy_phys = ((self.overflow_top_logical + self.bar_height * 0.5) * scale).round();
        let rest_icon_h_phys = (base_icon_dp * scale).round().max(1.0);
        (rest_cy_phys + rest_icon_h_phys * 0.5) / scale
    }

    /// Lazily resolves the closed-form settled peak `MenuAnchor` for wave item `wave_idx`
    /// only when hover/click actually triggers (zero per-frame work during animation).
    pub(super) fn settled_wave_anchor(
        &self,
        wave_idx: usize,
        base_icon_dp: f32,
    ) -> Option<MenuAnchor> {
        let input = self.last_wave_input?;
        let (settled_cx, settled_w, settled_scale) = solve_settled_peak_item(&input, wave_idx)?;
        let scale = self.scale_factor.max(1.0);
        let glass_top = self.overflow_top_logical;
        let glass_slot_top = glass_top + self.bar_inset();
        let glass_slot_bottom = glass_slot_top + self.card_height();
        let rest_bottom = self.wave_rest_bottom(base_icon_dp);
        let settled_icon_sz = base_icon_dp * settled_scale;
        let settled_delta = (settled_icon_sz - base_icon_dp).max(0.0);
        let settled_icon_top = rest_bottom - settled_delta * 0.20 - settled_icon_sz;
        let settled_hit_top = glass_slot_top.min(settled_icon_top);
        let ui_top_phys = self.bar_top_phys - self.overflow_top_phys;
        let btn_left =
            self.bar_left_phys + ((settled_cx - settled_w * 0.5) * scale).round() as i32;
        let btn_right =
            self.bar_left_phys + ((settled_cx + settled_w * 0.5) * scale).round() as i32;
        let btn_top = ui_top_phys + (settled_hit_top * scale).round() as i32;
        let btn_bottom = ui_top_phys + (glass_slot_bottom * scale).round() as i32;
        Some(MenuAnchor {
            button: PhysRect {
                left: btn_left,
                top: btn_top,
                right: btn_right.max(btn_left + 1),
                bottom: btn_bottom.max(btn_top + 1),
            },
            bar_left: self.bar_left_phys,
            bar_right: self.bar_left_phys + self.bar_width_phys,
            bar_top: self.bar_top_phys.min(btn_top),
            scale,
        })
    }

    pub(super) fn settled_wave_anchor_for_app(&self, app_idx: usize) -> Option<MenuAnchor> {
        let input = self.last_wave_input?;
        self.settled_wave_anchor(input.sys_count + app_idx, COMPACT_APP_ICON_SIZE)
    }

    /// Clean geometric cursor-bounds check run by the 150ms poll loop so fast exits into
    /// `HTTRANSPARENT` wings always settle cleanly without touching Win32 messages, while
    /// holding the wave pinned on the menu-owner icon while a context menu is open.
    pub(super) fn reconcile_wave_cursor_bounds(&mut self) -> bool {
        if !self.wave_magnify_eligible() {
            self.menu_pinned_wave_x = None;
            return self.dock_wave.clear_hover();
        }
        if crate::taskbar::menu::is_open() {
            if let Some(pin_x) = self.menu_pinned_wave_x {
                return self.dock_wave.set_hover(true, pin_x);
            }
            return self.dock_wave.clear_hover();
        }
        self.menu_pinned_wave_x = None;
        if !self.dock_wave.is_hovered() {
            return false;
        }
        if self.is_dragging() || crate::taskbar::preview::is_open() {
            return false;
        }
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::{Foundation::POINT, UI::WindowsAndMessaging::GetCursorPos};
            let mut pt = POINT::default();
            if unsafe { GetCursorPos(&mut pt) }.is_ok() {
                let scale = self.scale_factor.max(1.0);
                let ui_top_phys = self.bar_top_phys - self.overflow_top_phys;
                let logical_pos = point(
                    px((pt.x - self.bar_left_phys) as f32 / scale),
                    px((pt.y - ui_top_phys) as f32 / scale),
                );
                if !self.is_point_in_wave_band(logical_pos) {
                    return self.dock_wave.clear_hover();
                }
            }
        }
        false
    }

    pub(super) fn is_point_in_wave_band(&self, pos: gpui::Point<gpui::Pixels>) -> bool {
        point_in_wave_hit_area(
            f32::from(pos.x),
            f32::from(pos.y),
            self.wave_hit_x_span,
            self.overflow_top_logical,
            self.bar_height,
            self.wave_overflow_hit_logical,
        )
    }

    pub(super) fn wave_mouse_move(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        let eligible = self.wave_magnify_eligible();
        if !eligible {
            self.menu_pinned_wave_x = None;
            if self.dock_wave.clear_hover() {
                cx.notify();
            }
            return;
        }
        if self.is_dragging() {
            if self.last_wave_input.is_some() {
                let (min_x, max_x) = self.track_x_extent();
                let wave_x = f32::from(ev.position.x).clamp(min_x, max_x);
                if self.dock_wave.set_hover(true, wave_x) {
                    cx.notify();
                }
            }
            return;
        }
        if crate::taskbar::menu::is_open() {
            if let Some(pin_x) = self.menu_pinned_wave_x {
                if self.dock_wave.set_hover(true, pin_x) {
                    cx.notify();
                }
            } else if self.dock_wave.clear_hover() {
                cx.notify();
            }
            return;
        }
        self.menu_pinned_wave_x = None;
        let px_x = f32::from(ev.position.x);
        let inside = self.is_point_in_wave_band(ev.position);
        if !inside && crate::taskbar::preview::is_open() {
            return;
        }
        if self.dock_wave.set_hover(inside, px_x) {
            cx.notify();
        }
    }

    fn effective_compact_icons(&self) -> bool {
        let cfg = self.config_watcher.config();
        let sys = self.config_watcher.sys_settings();
        match cfg.effective_combine_mode(sys) {
            ResolvedCombineMode::Always => true,
            ResolvedCombineMode::Never => false,
            ResolvedCombineMode::WhenFull => {
                if self.windows.is_empty() {
                    return false;
                }
                let card_h = self.card_height();
                let sys_count = self
                    .pinned
                    .iter()
                    .filter(|p| !matches!(p.action, PinnedAction::LaunchPin(_)))
                    .count() as f32;
                let sys_zone_w = sys_count * card_h + (sys_count - 1.0).max(0.0) * 4.0 + 17.0;
                let right_zone_w = 276.0;
                let avail_mid_w = (self.bar_logical_w
                    - self.bar_inset() * 2.0
                    - sys_zone_w
                    - right_zone_w
                    - 16.0)
                    .max(180.0);

                let centered = cfg.effective_alignment(sys) == ResolvedAlignment::Center;
                let typo = resolve_typography(cfg.font_preset, cfg.cjk_font_weight);
                let mut open_apps = std::collections::HashSet::with_capacity(self.windows.len());
                let mut required_w = 0.0f32;
                for w in &self.windows {
                    open_apps.insert(w.app_key.as_str());
                    let natural_w = track::adaptive_task_card_width(
                        self.measure_label_width(&w.title, &typo),
                        centered,
                    );
                    required_w += natural_w.min(112.0) + 6.0;
                }
                let pinned_launch = self
                    .pinned
                    .iter()
                    .filter(|p| matches!(p.action, PinnedAction::LaunchPin(_)))
                    .count();
                let extra_pins = pinned_launch.saturating_sub(open_apps.len()) as f32;
                required_w += extra_pins * (card_h + 6.0);
                required_w > avail_mid_w
            }
        }
    }

    fn card_height(&self) -> f32 {
        (self.bar_height - 14.0).max(36.0)
    }

    fn bar_inset(&self) -> f32 {
        ((self.bar_height - self.card_height()) * 0.5).max(5.0)
    }

    fn card_radius(&self) -> f32 {
        crate::theme::control_corner_radius_from(self.bar_corner_radius)
    }

    fn inner_item_height(&self) -> f32 {
        (self.card_height() - 8.0).max(28.0)
    }

    /// Distance from `right_capsule`'s outer edge to an inner button's edge (top/bottom/left/right).
    fn inner_item_inset(&self) -> f32 {
        ((self.card_height() - self.inner_item_height()) * 0.5).max(2.0)
    }

    /// Concentric inner button corner radius: `R_inner = R_capsule - inset`.
    fn inner_item_radius(&self) -> f32 {
        (self.card_radius() - self.inner_item_inset()).max(4.0)
    }

    pub(super) fn resolved_glass_theme(&self) -> crate::theme::GlassThemeKind {
        crate::theme::resolve_glass_theme(self.config_watcher.config().theme, self.light_theme)
    }

    pub(super) fn ui_palette(&self) -> palette::UiPalette {
        palette::UiPalette::for_glass(self.resolved_glass_theme())
    }

    pub(super) fn menu_look(&self) -> crate::theme::MenuLook {
        let cfg = self.config_watcher.config();
        crate::theme::menu_look(
            cfg.font_preset,
            cfg.cjk_font_weight,
            self.resolved_glass_theme(),
        )
    }

    pub(in crate::ui) fn tooltip_host(&self) -> components::tooltip::TooltipHost {
        let cfg = self.config_watcher.config();
        components::tooltip::TooltipHost {
            ui_hwnd_raw: self.ui_hwnd_raw,
            bar_left_phys: self.bar_left_phys,
            bar_width_phys: self.bar_width_phys,
            bar_top_phys: self.bar_top_phys,
            overflow_top_phys: self.overflow_top_phys,
            scale_factor: self.scale_factor,
            look: crate::theme::tooltip_look(
                cfg.font_preset,
                cfg.cjk_font_weight,
                self.resolved_glass_theme(),
            ),
            suppressed: self.is_dragging() || crate::taskbar::shell::tray_drag::is_dragging(),
        }
    }
}

impl Render for IslandUiView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::glass::bridge::note_ui_present();
        let anim_now = Instant::now();
        let press_animating = self.tick_icon_press(anim_now);
        let cfg = self.config_watcher.config().clone();
        let tray_part_animating = self.tray_parting.tick(
            anim_now,
            &self.promoted_tray_icons,
            self.tray_drag_visual.as_ref(),
        );
        // Snap `tray_span_w` to exact integer physical pixels so `tray_strip`, `right_capsule`,
        // `placed_right`, and `live_bar_w` all advance in lockstep whole-pixel increments and
        // never drift the subpixel phase of IME / Quick Settings / Clock / Date labels.
        let tray_scale = self.scale_factor.max(1.0);
        let tray_span_w = (self.tray_parting.live_span_width() * tray_scale).round() / tray_scale;
        let tray_span_animating = self.tray_parting.is_span_animating();
        let alignment = cfg.effective_alignment(self.config_watcher.sys_settings());
        let compact_icons = self.effective_compact_icons();
        self.last_compact_icons = compact_icons;
        let centered = alignment == ResolvedAlignment::Center;
        let idle_style = cfg.inactive_card_style;
        let typo = resolve_typography(cfg.font_preset, cfg.cjk_font_weight);
        let ui_font = typo.primary.clone();
        let font_weight = ui_font.weight;

        let right_plugins = self.plugins.render_slot(PluginSlot::Right, window, cx);
        let system_items: Vec<PinnedItem> = self
            .pinned
            .iter()
            .filter(|item| !matches!(item.action, PinnedAction::LaunchPin(_)))
            .cloned()
            .collect();
        let sys_btn_count = system_items.len();
        let sys_gap_px = if compact_icons { 8.0 } else { 4.0 };
        let task_gap_px = if compact_icons { 8.0 } else { 6.0 };
        let resolved_track = self.resolve_app_track(compact_icons);
        let app_count = resolved_track.len();

        let pal = self.ui_palette();
        let capsule_divider = || {
            div()
                .w(px(1.0))
                .h(px(20.0))
                .mx(px(2.0))
                .bg(rgba(pal.capsule_divider))
                .flex_shrink_0()
        };

        let chevron_dist_slot = self.tray_chevron_from_pill_right_log.clone();
        let bar_inset_for_chevron = self.bar_inset();
        let (ui_x_for_tray, ui_y_for_tray) = self.live_ui_origin_phys();
        let scale_for_tray = self.scale_factor.max(1.0);
        let freeze_tray_metrics =
            crate::taskbar::shell::tray_drag::is_dragging() || tray_span_animating;
        let promoted_keys_for_rects: Vec<crate::taskbar::shell::tray_host::TrayIconKey> = self
            .promoted_tray_icons
            .iter()
            .map(|e| e.key.clone())
            .collect();
        let tray_strip = div()
            .w(px(tray_span_w))
            .h(px(self.inner_item_height()))
            .pl(px(tray_span_w.min(2.0)))
            .overflow_hidden()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .flex_shrink_0()
            .on_children_prepainted(move |bounds, _, _| {
                if freeze_tray_metrics {
                    return;
                }
                let mut icon_rects = Vec::with_capacity(promoted_keys_for_rects.len());
                for (i, key) in promoted_keys_for_rects.iter().enumerate() {
                    if let Some(b) = bounds.get(i) {
                        icon_rects.push((
                            key.clone(),
                            crate::layout::PhysRect {
                                left: ui_x_for_tray
                                    + (f32::from(b.origin.x) * scale_for_tray).round() as i32,
                                top: ui_y_for_tray
                                    + (f32::from(b.origin.y) * scale_for_tray).round() as i32,
                                right: ui_x_for_tray
                                    + ((f32::from(b.origin.x) + f32::from(b.size.width))
                                        * scale_for_tray)
                                        .round() as i32,
                                bottom: ui_y_for_tray
                                    + ((f32::from(b.origin.y) + f32::from(b.size.height))
                                        * scale_for_tray)
                                        .round() as i32,
                            },
                        ));
                    }
                }
                crate::taskbar::shell::tray_host::set_bar_icon_rects(icon_rects);
            })
            .children(self.render_promoted_tray_buttons(cx));

        let tray_cluster = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_shrink_0()
            .on_children_prepainted(move |bounds, _, _| {
                if freeze_tray_metrics {
                    return;
                }
                if let Some(chevron_b) = bounds.first() {
                    crate::taskbar::shell::tray_host::set_chevron_rect(crate::layout::PhysRect {
                        left: ui_x_for_tray
                            + (f32::from(chevron_b.origin.x) * scale_for_tray).round() as i32,
                        top: ui_y_for_tray
                            + (f32::from(chevron_b.origin.y) * scale_for_tray).round() as i32,
                        right: ui_x_for_tray
                            + ((f32::from(chevron_b.origin.x) + f32::from(chevron_b.size.width))
                                * scale_for_tray)
                                .round() as i32,
                        bottom: ui_y_for_tray
                            + ((f32::from(chevron_b.origin.y) + f32::from(chevron_b.size.height))
                                * scale_for_tray)
                                .round() as i32,
                    });
                }
            })
            .child(self.render_tray_overflow_button(cx))
            .child(tray_strip);

        let capsule_inset = self.inner_item_inset();
        // `right_capsule` has a 1dp border, so inner horizontal padding is `inset - 1dp` to make
        // the outer-edge-to-button gap uniform on all 4 sides and keep corners strictly concentric.
        let capsule_pad_x = (capsule_inset - 1.0).max(0.0);
        let right_capsule = div()
            .h(px(self.card_height()))
            .px(px(capsule_pad_x))
            .rounded(px(self.card_radius()))
            .bg(rgba(pal.right_capsule_bg))
            .border_1()
            .border_color(rgba(pal.right_capsule_border))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .flex_shrink_0()
            .on_children_prepainted(move |bounds, _, _| {
                if freeze_tray_metrics {
                    return;
                }
                if let (Some(cluster_b), Some(clock_b)) = (bounds.first(), bounds.last()) {
                    let chevron_w = (f32::from(cluster_b.size.width) - tray_span_w).max(20.0);
                    let chevron_cx = f32::from(cluster_b.origin.x) + chevron_w * 0.5;
                    let capsule_right = f32::from(clock_b.origin.x)
                        + f32::from(clock_b.size.width)
                        + capsule_inset;
                    let dist = (capsule_right - chevron_cx) + bar_inset_for_chevron;
                    if dist > 20.0 {
                        if let Ok(mut slot) = chevron_dist_slot.lock() {
                            if slot.map_or(true, |prev| (prev - dist).abs() >= 0.5) {
                                *slot = Some(dist);
                            }
                        }
                    }
                }
            })
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|_, _, _, cx| {
                    cx.stop_propagation();
                }),
            )
            .child(tray_cluster)
            .child(self.render_utility_button(
                "btn-ime",
                self.crisp_inline_label(
                    self.sys_status.ime_label.into(),
                    pal.text_primary,
                    &typo,
                    16.0,
                    text_shadow::TextAlign::Leading,
                    (pal.right_capsule_bg & 0xff) as f32 / 255.0,
                ),
                |view| crate::taskbar::sys_controls::ime_tooltip(&view.sys_status),
                |_, _, _| {
                    toggle_ime();
                },
                |_, _, _, _| {},
                cx,
            ))
            .child(capsule_divider())
            .child(self.render_quick_settings_button(cx))
            .child(capsule_divider())
            .child(self.render_clock_button(font_weight, &typo, cx));

        let right_w_slot = self.right_zone_width_log.clone();
        let right_zone = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_shrink_0()
            .on_children_prepainted(move |bounds, window, _| {
                if freeze_tray_metrics {
                    return;
                }
                if let Some(b) = bounds.first() {
                    // Store ONLY the resting base width excluding the deterministic animated
                    // `tray_strip` span, so adding/removing promoted tray icons never causes
                    // a 1-frame lag or two-stage Dock width jump.
                    let base_w = (f32::from(b.size.width) - tray_span_w).ceil();
                    if base_w > 40.0 {
                        if let Ok(mut slot) = right_w_slot.lock() {
                            // Ignore sub-pixel/1px DPI rounding jitter so Dock width never
                            // micro-oscillates left and right.
                            if (base_w - *slot).abs() >= 1.5 {
                                *slot = base_w;
                                window.request_animation_frame();
                            }
                        }
                    }
                }
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .flex_shrink_0()
                    .children(right_plugins)
                    .child(right_capsule),
            );

        let side = self.card_height();
        let pinned_w = sys_btn_count as f32 * side
            + (sys_btn_count.saturating_sub(1)) as f32 * sys_gap_px;
        let right_base_w = self
            .right_zone_width_log
            .lock()
            .map(|g| *g)
            .unwrap_or(266.0);
        let right_w = right_base_w + tray_span_w;
        let is_dock = cfg.is_dock_mode();
        let divider_span = if compact_icons { 13.0f32 } else { 17.0f32 }; // compact 6+1+6 macOS hairline in merged/Dock mode
        let max_base_w = (self.bar_logical_w - tray_span_w).max(280.0);
        let base_target_bar_w = if is_dock {
            let task_w = app_count as f32 * side
                + (app_count.saturating_sub(1)) as f32 * task_gap_px;
            let between_sys_and_app = if sys_btn_count > 0 && app_count > 0 {
                divider_span
            } else {
                0.0
            };
            let right_gap = 8.0;
            let content_w = self.bar_inset() * 2.0
                + pinned_w
                + between_sys_and_app
                + task_w
                + right_gap
                + right_base_w;
            content_w.clamp(280.0, max_base_w)
        } else {
            max_base_w
        };

        // Strictly monotonic analytic exponential ease (`1 - exp(-k * dt)`): drives ONLY the
        // resting base bar width (excluding `tray_span_w`, for mode switching and window count
        // changes). Both `tray_span_w` and hover wave expansion are added algebraically on the
        // exact same frame (`live_bar_w = base + tray_span_w + wave.extra_width`) so the glass
        // edges never lag behind promoted tray icons or magnified app icons.
        let dt = if self.dock_width_animating {
            anim_now
                .saturating_duration_since(self.dock_width_last_tick)
                .as_secs_f32()
                .clamp(0.001, 0.033)
        } else {
            1.0 / 120.0
        };
        self.dock_width_last_tick = anim_now;

        let width_alpha = 1.0 - (-16.0 * dt).exp();
        let dock_width_moving = if !self.dock_width_initialized {
            self.dock_width_initialized = true;
            self.dock_width_current = base_target_bar_w;
            false
        } else if !is_dock && !self.was_dock_mode && !self.dock_width_animating {
            self.dock_width_current = base_target_bar_w;
            false
        } else {
            let diff = base_target_bar_w - self.dock_width_current;
            if diff.abs() < 0.2 {
                self.dock_width_current = base_target_bar_w;
                false
            } else {
                self.dock_width_current += diff * width_alpha;
                if (base_target_bar_w - self.dock_width_current).abs() < 0.2 {
                    self.dock_width_current = base_target_bar_w;
                    false
                } else {
                    true
                }
            }
        };
        let target_mode_blend = if is_dock { 1.0f32 } else { 0.0f32 };
        let blend_eps = (0.2 / (0.5 * (8.0 + right_w)).max(1.0)).min(0.001);
        let dock_mode_moving = {
            let diff = target_mode_blend - self.dock_mode_blend;
            if diff.abs() < blend_eps {
                self.dock_mode_blend = target_mode_blend;
                false
            } else {
                self.dock_mode_blend += diff * width_alpha;
                if (target_mode_blend - self.dock_mode_blend).abs() < blend_eps {
                    self.dock_mode_blend = target_mode_blend;
                    false
                } else {
                    true
                }
            }
        };
        let dock_width_animating = dock_width_moving || dock_mode_moving;
        self.dock_width_animating = dock_width_animating;
        self.was_dock_mode = is_dock;
        let base_bar_w = self.dock_width_current.clamp(280.0, self.bar_logical_w);
        let resting_bar_w = (base_bar_w + tray_span_w).clamp(280.0, self.bar_logical_w);
        let base_is_compact_pill = is_dock || (self.bar_logical_w - resting_bar_w) > 0.5;
        let wave_magnify_active =
            compact_icons && cfg.dock_magnify && (is_dock || !base_is_compact_pill);
        let strip_mode = compact_icons;

        let bar_backdrop = div()
            .id("island-bar-backdrop")
            .absolute()
            .left_0()
            .right_0()
            .top(px(self.overflow_top_logical))
            .h(px(self.bar_height))
            .bg(gpui::transparent_black())
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|view, ev: &MouseUpEvent, _, cx| {
                    hover_tip::hide_now();
                    view.clear_wave_menu_pin(cx);
                    let anchor = view.menu_anchor_for_point(ev.position);
                    let look = view.menu_look();
                    crate::diag::trace("ui", || {
                        format!(
                            "root rclick pos=({:.1},{:.1}) anchor_x={} bar_top={}",
                            f32::from(ev.position.x),
                            f32::from(ev.position.y),
                            anchor.button.left,
                            anchor.bar_top
                        )
                    });
                    request_bar_settings_menu(anchor, look);
                }),
            );

        let mut root = div()
            .id("island-ui-root")
            .relative()
            .size_full()
            .bg(gpui::transparent_black())
            .font(ui_font)
            .child(bar_backdrop);

        let mut wave_animating = false;
        let mut live_bar_w = resting_bar_w;
        let floating_overlay;

        if strip_mode {
            if wave_magnify_active {
                wave_animating = self.dock_wave.tick(anim_now);
            } else if cfg.dock_magnify {
                // Temporarily paused while expanding `Dock -> 标准`: gracefully collapse any
                // active wave so icons settle smoothly to rest without snapping.
                self.dock_wave.clear_hover();
                wave_animating = self.dock_wave.tick(anim_now);
            } else {
                self.dock_wave.reset_to_rest();
                wave_animating = false;
            }
            let anchor = resolve_strip_wave_anchor(
                self.bar_logical_w,
                self.bar_inset(),
                right_w,
                resting_bar_w,
                is_dock,
                base_is_compact_pill,
                self.dock_mode_blend,
                centered,
            );
            let peak_icon_dp = if cfg.dock_magnify {
                cfg.dock_magnify_size.peak_icon_dp()
            } else {
                COMPACT_APP_ICON_SIZE
            };

            let wave_input = WaveLayoutInput {
                sys_count: sys_btn_count,
                app_count,
                base_slot: side,
                base_icon_dp: COMPACT_APP_ICON_SIZE,
                peak_icon_dp,
                sys_gap: sys_gap_px,
                app_gap: task_gap_px,
                divider_span,
                anchor,
                gain: if cfg.dock_magnify {
                    self.dock_wave.gain()
                } else {
                    0.0
                },
                cursor_x: self.dock_wave.cursor_x(),
                dpi_scale: self.scale_factor.max(1.0),
            };
            let wave = solve_wave_layout(&wave_input);
            self.last_wave_input = Some(wave_input);

            self.wave_hit_x_span = (
                wave.strip_left - 4.0,
                wave.strip_left + wave.strip_width + 4.0,
            );
            if is_dock {
                live_bar_w = (resting_bar_w + wave.extra_width).clamp(280.0, self.bar_logical_w);
            }

            let glass_top = self.overflow_top_logical;
            let glass_slot_top = glass_top + self.bar_inset();
            let glass_slot_bottom = glass_slot_top + side;
            let indicator_bottom_y = glass_slot_bottom + 2.0;
            let scale = self.scale_factor.max(1.0);
            let mut overflow_union: Option<(f32, f32, f32, f32)> = None;

            let build_wave_box = |idx: usize, base_icon_dp: f32, press_scale: f32| -> WaveSlotBox {
                let item = wave.items[idx];
                let base_mag_size = base_icon_dp * item.scale;
                let delta = (base_mag_size - base_icon_dp).max(0.0);
                let rest_bottom = self.wave_rest_bottom(base_icon_dp);
                let lift = delta * 0.20;
                let base_bottom_y = rest_bottom - lift;
                let base_icon_top = base_bottom_y - base_mag_size;
                // Keep hit area anchored to resting magnified bounds while visually compressing
                // the icon slightly toward the glass surface during a tactile press.
                let icon_size = base_mag_size * press_scale;
                let press_sink = (1.0 - press_scale).max(0.0) * 18.0;
                let abs_bottom_y =
                    base_bottom_y - (base_mag_size - icon_size) * 0.5 + press_sink;
                let icon_top = abs_bottom_y - icon_size;
                let left_rel = item.center_x - item.slot_width * 0.5;
                let hit_top = glass_slot_top.min(base_icon_top);
                let hit_h = (glass_slot_bottom - hit_top).max(side);
                WaveSlotBox {
                    left_rel,
                    slot_w: item.slot_width,
                    hit_top,
                    hit_h,
                    icon_size,
                    icon_top,
                    abs_center_x: wave.strip_left + item.center_x,
                    abs_bottom_y,
                    indicator_bottom_y,
                    wave_idx: idx,
                    base_icon_dp,
                }
            };

            let mut extend_overflow = |wb: WaveSlotBox| {
                if self.dock_wave.gain() <= 0.01 || wb.icon_top - 5.0 >= glass_top {
                    return;
                }
                // Include generous top/right margin for protruding count badges on magnified icons
                // so `SetWindowRgn` never clips badges during wave magnification.
                let l = wb.abs_center_x - wb.icon_size * 0.5 - 3.0;
                let r = wb.abs_center_x + wb.icon_size * 0.5 + 6.0;
                let t = (wb.icon_top - 5.0).max(0.0);
                let b = glass_top + 1.0;
                overflow_union = Some(match overflow_union {
                    Some((ul, ut, ur, ub)) => (ul.min(l), ut.min(t), ur.max(r), ub.max(b)),
                    None => (l, t, r, b),
                });
            };

            let mut wave_paints: Vec<WaveIconPaint> =
                Vec::with_capacity(sys_btn_count + app_count);
            let mut wave_indicators: Vec<WaveIndicatorPaint> = Vec::with_capacity(app_count);
            let mut sys_els = Vec::with_capacity(sys_btn_count);
            for (idx, item) in system_items.iter().enumerate() {
                let press_s = self.icon_press_scale_for_system(&item.id);
                let wb = build_wave_box(idx, compact_pinned_icon_size(&item.action), press_s);
                extend_overflow(wb);
                sys_els.push(self.render_pinned_button_wave(
                    item,
                    None,
                    false,
                    wb,
                    &mut wave_paints,
                    cx,
                ));
            }

            let mut app_wave_boxes = Vec::with_capacity(app_count);
            for j in 0..app_count {
                let press_s = resolved_track
                    .key_at(j)
                    .map_or(1.0, |k| self.icon_press_scale_for_slot(k));
                let wb = build_wave_box(sys_btn_count + j, COMPACT_APP_ICON_SIZE, press_s);
                extend_overflow(wb);
                app_wave_boxes.push(wb);
            }

            let wave_drag_ctx = WaveDragContext {
                strip_left: wave.strip_left,
                gain: wave_input.gain,
                peak_scale: (wave_input.peak_icon_dp / wave_input.base_icon_dp.max(1.0)).max(1.0),
            };
            let track = self.render_resolved_app_track(
                resolved_track,
                compact_icons,
                centered,
                idle_style,
                &typo,
                task_gap_px,
                anim_now,
                Some(&app_wave_boxes),
                Some(wave_drag_ctx),
                Some(&mut wave_paints),
                Some(&mut wave_indicators),
                cx,
            );
            floating_overlay = track.floating_overlay;

            if let Ok(mut slot) = self.slot_bounds.lock() {
                *slot = self
                    .slot_keys
                    .iter()
                    .cloned()
                    .zip(app_wave_boxes.iter())
                    .map(|(key, wb)| SlotLayout {
                        key,
                        bounds: Bounds {
                            origin: point(px(wave.strip_left + wb.left_rel), px(wb.hit_top)),
                            size: Size {
                                width: px(wb.slot_w),
                                height: px(wb.hit_h),
                            },
                        },
                    })
                    .collect();
            }

            self.wave_overflow_hit_logical = overflow_union;

            let wave_badges = track.wave_badges;
            let wave_icons_canvas = canvas(
                |_, _, _| (),
                move |_, (), window, _| {
                    for p in &wave_paints {
                        let w_phys = (p.size_log * scale).round().max(1.0);
                        let cx_phys = p.abs_center_x * scale;
                        let cy_phys = p.abs_bottom_y * scale - w_phys * 0.5;
                        crate::atlas_image::paint_padded_centered(
                            window, &p.image, cx_phys, cy_phys, w_phys, w_phys, scale,
                        );
                    }
                    for b in &wave_badges {
                        let icon_w_phys = (b.icon_size_log * scale).round().max(1.0);
                        let icon_x_phys =
                            (b.icon_center_x * scale - (icon_w_phys as i32 / 2) as f32).round();
                        let icon_y_phys = (b.icon_bottom_y * scale - icon_w_phys).round();
                        // Lock the rounded-rect badge's top-right corner strictly to the icon's
                        // exact integer physical top-right corner (+5dp right, -4dp top).
                        let bx_phys =
                            (icon_x_phys + icon_w_phys + (5.0 * scale).round() - b.badge.width_px as f32)
                                .round();
                        let by_phys =
                            (icon_y_phys - (4.0 * scale).round()).max((1.0 * scale).round());
                        components::badge::paint_count_badge(
                            window,
                            bx_phys,
                            by_phys,
                            &b.badge,
                            scale,
                        );
                    }
                    for ind in &wave_indicators {
                        let w_phys = (ind.width_log * scale).round().max(2.0);
                        let h_phys = (ind.height_log * scale).round().max(2.0);
                        let x_phys =
                            (ind.abs_center_x * scale - (w_phys as i32 / 2) as f32).round();
                        let y_phys = (ind.abs_bottom_y * scale - h_phys).round();
                        let quad_bounds = Bounds {
                            origin: point(px(x_phys / scale), px(y_phys / scale)),
                            size: Size {
                                width: px(w_phys / scale),
                                height: px(h_phys / scale),
                            },
                        };
                        // Clamp radius to exact half of the smaller side so tiny 4dp dots render
                        // as true circles rather than over-curved SDF diamonds.
                        let radius_log = (ind.width_log.min(ind.height_log) * 0.5).min(3.0);
                        let radii = Corners::all(px(radius_log));
                        if let Some(glow_col) = ind.glow_color {
                            window.paint_shadows(
                                quad_bounds,
                                radii,
                                &[BoxShadow {
                                    color: rgba(glow_col).into(),
                                    offset: point(px(0.0), px(0.0)),
                                    blur_radius: px(7.0),
                                    spread_radius: px(0.5),
                                }],
                            );
                        }
                        let mut q = gpui::fill(quad_bounds, rgba(ind.color));
                        q.corner_radii = radii;
                        window.paint_quad(q);
                    }
                },
            )
            .absolute()
            .size_full();

            let divider_el = wave.divider_x.map(|div_x| {
                div()
                    .absolute()
                    .left(px(div_x))
                    .top(px(glass_top + (self.bar_height - 26.0) * 0.5))
                    .w(px(1.0))
                    .h(px(26.0))
                    .bg(rgba(pal.divider))
            });

            let wave_strip = div()
                .absolute()
                .left(px(wave.strip_left))
                .top_0()
                .w(px(wave.strip_width))
                .h_full()
                .children(sys_els)
                .children(divider_el)
                .children(track.items)
                .child(wave_icons_canvas);

            // Match right-capsule inset to the exact physical right edge of `pill_publish`
            // (including odd-pixel parity and during `Dock -> 标准` expansion!) so right-zone
            // & clock/date stay locked to the live glass pill.
            let is_compact_pill = is_dock || (self.bar_logical_w - live_bar_w) > 0.5;
            let right_inset_from_window = if is_compact_pill {
                let w_phys = (live_bar_w * scale)
                    .round()
                    .clamp(120.0, self.bar_width_phys as f32);
                let left_offset_phys = ((self.bar_width_phys as f32 - w_phys) * 0.5).round();
                let pill_right_gap_phys =
                    (self.bar_width_phys as f32 - left_offset_phys - w_phys).max(0.0);
                let inset_phys = (self.bar_inset() * scale).round();
                (pill_right_gap_phys + inset_phys) / scale
            } else {
                (self.bar_inset() * scale).round() / scale
            };
            let placed_right = div()
                .absolute()
                .right(px(right_inset_from_window))
                .top(px(glass_top))
                .h(px(self.bar_height))
                .flex()
                .flex_row()
                .items_center()
                .child(right_zone);

            root = root.child(wave_strip).child(placed_right);
        } else {
            self.dock_wave.clear_hover();
            self.wave_hit_x_span = (0.0, 0.0);
            self.wave_overflow_hit_logical = None;
            self.last_wave_input = None;

            let system_els: Vec<_> = system_items
                .iter()
                .map(|item| self.render_pinned_button(item, None, false, compact_icons, cx))
                .collect();
            let track = self.render_resolved_app_track(
                resolved_track,
                compact_icons,
                centered,
                idle_style,
                &typo,
                task_gap_px,
                anim_now,
                None,
                None,
                None,
                None,
                cx,
            );
            floating_overlay = track.floating_overlay;

            let pinned_zone = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(sys_gap_px))
                .flex_shrink_0()
                .children(system_els);

            let divider = div()
                .w(px(1.0))
                .h(px(26.0))
                .bg(rgba(pal.divider))
                .flex_shrink_0();

            let task_gap = px(task_gap_px);
            let bounds_slot = self.slot_bounds.clone();
            let keys_snapshot = self.slot_keys.clone();
            let offsets_snapshot = track.applied_offsets;
            let task_zone = div()
                .h_full()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(task_gap)
                .overflow_hidden()
                .on_children_prepainted(move |bounds, _, _| {
                    if let Ok(mut slot) = bounds_slot.lock() {
                        *slot = keys_snapshot
                            .iter()
                            .cloned()
                            .zip(bounds)
                            .zip(offsets_snapshot.iter().copied())
                            .map(|((key, mut bounds), applied_x)| {
                                bounds.origin.x -= px(applied_x);
                                SlotLayout { key, bounds }
                            })
                            .collect();
                    }
                })
                .children(track.items);

            let is_compact_pill = base_is_compact_pill;
            let mut bar_row = div()
                .absolute()
                .left_0()
                .right_0()
                .top(px(self.overflow_top_logical))
                .h(px(self.bar_height))
                .when(!is_compact_pill, |this| {
                    this.px(px(self.bar_inset())).gap(px(8.0))
                })
                .when(is_compact_pill, |this| this.justify_center())
                .flex()
                .flex_row()
                .items_center();

            if is_compact_pill {
                if is_dock {
                    let shell = div()
                        .w(px(live_bar_w))
                        .h_full()
                        .px(px(self.bar_inset()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .overflow_hidden()
                        .child(pinned_zone)
                        .child(divider)
                        .child(task_zone.flex_1())
                        .child(right_zone);
                    bar_row = bar_row.child(shell);
                } else {
                    // Expanding `Dock -> 标准` in unmerged (`compact_icons == false`) mode:
                    // snap the outer clip shell to exact physical pixels and counter-offset the
                    // centered inner row by `-pill_left_log` so `cluster` never suffers dual
                    // Flexbox integer rounding jitter while the glass pill sweeps outward.
                    let scale = self.scale_factor.max(1.0);
                    let w_phys = (live_bar_w * scale)
                        .round()
                        .clamp(120.0, self.bar_width_phys as f32);
                    let pill_left_phys = ((self.bar_width_phys as f32 - w_phys) * 0.5).round();
                    let pill_left_log = pill_left_phys / scale;
                    let pill_w_log = w_phys / scale;
                    let clip_w = (pill_w_log - self.bar_inset() - 8.0 - right_w).max(0.0);

                    let clip_content = if centered {
                        let final_task_max_w = (self.bar_logical_w
                            - self.bar_inset() * 2.0
                            - pinned_w
                            - 1.0
                            - right_w * 2.0
                            - 32.0)
                            .max(120.0);
                        let frozen_task = div()
                            .h_full()
                            .min_w_0()
                            .flex_shrink()
                            .overflow_hidden()
                            .child(task_zone.max_w(px(final_task_max_w)).flex_shrink_0());
                        let cluster = div()
                            .h_full()
                            .min_w_0()
                            .flex_shrink()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(pinned_zone)
                            .child(divider)
                            .child(frozen_task);
                        let right_placeholder = div().flex_1().min_w(px(right_w));
                        div()
                            .absolute()
                            .left(px(-pill_left_log))
                            .top_0()
                            .w(px(self.bar_logical_w))
                            .h_full()
                            .px(px(self.bar_inset()))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().flex_1().min_w_0())
                            .child(cluster)
                            .child(right_placeholder)
                    } else {
                        let final_task_w = (self.bar_logical_w
                            - self.bar_inset() * 2.0
                            - pinned_w
                            - 1.0
                            - right_w
                            - 24.0)
                            .max(120.0);
                        let frozen_task = div()
                            .h_full()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .child(task_zone.w(px(final_task_w)).flex_shrink_0());
                        div()
                            .h_full()
                            .pl(px(self.bar_inset()))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(pinned_zone)
                            .child(divider)
                            .child(frozen_task)
                    };

                    let shell = div()
                        .absolute()
                        .left(px(pill_left_log))
                        .top_0()
                        .w(px(pill_w_log))
                        .h_full()
                        .overflow_hidden()
                        .child(
                            div()
                                .absolute()
                                .left_0()
                                .top_0()
                                .w(px(clip_w))
                                .h_full()
                                .overflow_hidden()
                                .child(clip_content),
                        )
                        .child(
                            div()
                                .absolute()
                                .right(px(self.bar_inset()))
                                .top_0()
                                .h_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .child(right_zone),
                        );
                    bar_row = bar_row.child(shell);
                }
            } else if centered {
                let cluster = div()
                    .h_full()
                    .min_w_0()
                    .flex_shrink()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(pinned_zone)
                    .child(divider)
                    .child(task_zone.flex_shrink());

                let right_slot = div()
                    .flex_1()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .child(right_zone);

                bar_row = bar_row
                    .child(div().flex_1().min_w_0())
                    .child(cluster)
                    .child(right_slot);
            } else {
                bar_row = bar_row
                    .child(pinned_zone)
                    .child(divider)
                    .child(task_zone.flex_1())
                    .child(right_zone);
            }
            root = root.child(bar_row);
        }

        if press_animating
            || tray_part_animating
            || dock_width_animating
            || wave_animating
            || self.drag_motion.is_animating(anim_now, self.scale_factor)
        {
            window.request_animation_frame();
        }

        // Publish the resting Dock pill's right edge (independent of 120Hz hover wave) so
        // native Quick Settings stays pre-aligned even before the first click, and cleanly
        // restores in Standard mode.
        let resting_pill_right = self.resting_pill_right_phys(is_dock, resting_bar_w);
        let dock_flyout_right_phys = is_dock.then_some(resting_pill_right);
        crate::taskbar::shell::flyout::set_dock_right_edge_phys(dock_flyout_right_phys);

        let is_compact_pill = is_dock || (self.bar_logical_w - live_bar_w) > 0.5;
        let pill_publish = if is_compact_pill {
            let w_phys = (live_bar_w * self.scale_factor)
                .round()
                .clamp(120.0, self.bar_width_phys as f32);
            let left_phys =
                self.bar_left_phys + ((self.bar_width_phys as f32 - w_phys) * 0.5).round() as i32;
            let right_phys = left_phys + w_phys.round() as i32;
            (w_phys, Some((left_phys, right_phys)))
        } else {
            (0.0, None)
        };

        let pending_theme = self.pending_glass_theme.take();
        if self.startup_ready_armed {
            self.startup_ready_armed = false;
            window.on_next_frame(|_, _| {
                crate::taskbar::fullscreen::mark_startup_ui_ready();
            });
        }

        let region_expanded = wave_animating
            || dock_width_animating
            || tray_part_animating
            || (strip_mode && self.dock_wave.gain() > 0.01)
            || self.wave_overflow_hit_logical.is_some()
            || self.drag.is_some()
            || self.drag_motion.is_animating(anim_now, self.scale_factor);
        let ui_region_mode = if region_expanded {
            win32_host::UiRegionMode::Expanded
        } else {
            win32_host::UiRegionMode::Resting {
                bar_span_phys: pill_publish.1,
            }
        };

        let entity = cx.entity();
        root.children(floating_overlay).child(
            canvas(
                |_, _, _| (),
                move |_, (), window, _| {
                    install_track_pointer(entity.clone(), window);
                    crate::glass::bridge::publish_bar_pill_geometry(pill_publish.0);
                    #[cfg(windows)]
                    win32_host::sync_ui_window_region(ui_region_mode);
                    if let Some(theme) = pending_theme {
                        crate::glass::bridge::publish_theme(theme);
                    }
                },
            )
            .absolute()
            .size_full(),
        )
    }
}

/// Resolves the horizontal anchor bounds for the unified compact icon strip across resting
/// Dock, resting Standard (Center/Left), and live `Dock <-> 标准` transitions.
#[allow(clippy::too_many_arguments)]
fn resolve_strip_wave_anchor(
    bar_logical_w: f32,
    bar_inset: f32,
    right_w: f32,
    resting_bar_w: f32,
    is_dock: bool,
    base_is_compact_pill: bool,
    dock_mode_blend: f32,
    centered: bool,
) -> WaveAnchor {
    let blend = dock_mode_blend.clamp(0.0, 1.0);
    let (min_left, max_right) = if is_dock || !base_is_compact_pill {
        let min_l = bar_inset;
        let max_r = (bar_logical_w - bar_inset - 8.0 - right_w).max(min_l + 120.0);
        (min_l, max_r)
    } else {
        // Expanding `Dock -> 标准`: lock bounds to the live glass pill so left-aligned mode
        // glides monotonically with the expanding left rim and centered mode never overlaps
        // `right_zone` even on very crowded bars.
        let pill_left = ((bar_logical_w - resting_bar_w) * 0.5).max(0.0);
        let pill_right = (pill_left + resting_bar_w).min(bar_logical_w);
        let min_l = pill_left + bar_inset;
        let max_r = (pill_right - bar_inset - 8.0 - right_w).max(min_l);
        (min_l, max_r)
    };
    if is_dock || centered {
        // Interpolate the icon strip center with `dock_mode_blend` (1.0 = Dock center,
        // 0.0 = Standard screen center) on the exact same exponential curve as the glass pill,
        // so icons glide smoothly with natural ease-out instead of slamming into the clamp wall
        // after 2 frames.
        WaveAnchor::Center {
            center_x: bar_logical_w * 0.5 - blend * 0.5 * (8.0 + right_w),
            min_left,
            max_right,
        }
    } else {
        WaveAnchor::Left {
            left_x: min_left,
            max_right,
        }
    }
}

/// Unified hit predicate shared conceptually with `reconcile_wave_cursor_bounds`:
/// accepts pointers inside the resting glass bar band OR inside the protruding head bounds of
/// currently magnified icons, while rejecting empty headroom air above unmagnified icons so
/// dismissing a menu at A by clicking empty space above Z collapses A cleanly in place without
/// jumping to Z or fighting `reconcile_wave_cursor_bounds`.
fn point_in_wave_hit_area(
    px_x: f32,
    px_y: f32,
    wave_hit_x_span: (f32, f32),
    glass_top: f32,
    bar_height: f32,
    overflow_hit: Option<(f32, f32, f32, f32)>,
) -> bool {
    let (x_min, x_max) = wave_hit_x_span;
    let in_glass_band = x_max > x_min
        && px_y >= glass_top
        && px_y <= glass_top + bar_height + 2.0
        && px_x >= x_min
        && px_x <= x_max;
    let in_overflow_head = overflow_hit
        .is_some_and(|(l, t, r, b)| px_x >= l && px_x <= r && px_y >= t && px_y <= b);
    in_glass_band || in_overflow_head
}

#[cfg(test)]
mod tests {
    use super::{
        COMPACT_APP_ICON_SIZE, WaveLayoutInput, point_in_wave_hit_area, resolve_strip_wave_anchor,
        solve_settled_peak_item, solve_wave_layout,
    };

    #[test]
    fn wave_hit_area_rejects_empty_headroom_above_unmagnified_icons() {
        let span = (400.0, 1400.0);
        let glass_top = 42.0;
        let bar_h = 60.0;
        // Icon A around x=520 is magnified and protrudes into headroom y=[10..43].
        let overflow_a = Some((460.0, 10.0, 580.0, 43.0));

        // Inside the glass bar at A or Z -> hit.
        assert!(point_in_wave_hit_area(520.0, 72.0, span, glass_top, bar_h, overflow_a));
        assert!(point_in_wave_hit_area(1250.0, 72.0, span, glass_top, bar_h, overflow_a));

        // Inside the magnified icon A's protruding head -> hit.
        assert!(point_in_wave_hit_area(520.0, 20.0, span, glass_top, bar_h, overflow_a));

        // Empty headroom air above unmagnified icon Z (x=1250, y=20) -> NOT a hit!
        assert!(!point_in_wave_hit_area(1250.0, 20.0, span, glass_top, bar_h, overflow_a));

        // Empty headroom air above A when nothing is magnified -> NOT a hit!
        assert!(!point_in_wave_hit_area(520.0, 20.0, span, glass_top, bar_h, None));
    }

    #[test]
    fn toggling_dock_magnify_does_not_shift_resting_icon_positions() {
        let bar_w = 2536.0;
        let bar_inset = 7.0;
        let right_w = 340.0;
        let scale = 1.5;

        for (is_dock, centered) in [(true, true), (false, true), (false, false)] {
            let resting_bar_w = if is_dock { 1142.0 } else { bar_w };
            let anchor = resolve_strip_wave_anchor(
                bar_w,
                bar_inset,
                right_w,
                resting_bar_w,
                is_dock,
                is_dock,
                if is_dock { 1.0 } else { 0.0 },
                centered,
            );
            let with_magnify = solve_wave_layout(&WaveLayoutInput {
                sys_count: 3,
                app_count: 10,
                base_slot: 46.0,
                base_icon_dp: COMPACT_APP_ICON_SIZE,
                peak_icon_dp: 54.0,
                sys_gap: 8.0,
                app_gap: 8.0,
                divider_span: 13.0,
                anchor,
                gain: 0.0,
                cursor_x: 0.0,
                dpi_scale: scale,
            });
            let without_magnify = solve_wave_layout(&WaveLayoutInput {
                sys_count: 3,
                app_count: 10,
                base_slot: 46.0,
                base_icon_dp: COMPACT_APP_ICON_SIZE,
                peak_icon_dp: COMPACT_APP_ICON_SIZE,
                sys_gap: 8.0,
                app_gap: 8.0,
                divider_span: 13.0,
                anchor,
                gain: 0.0,
                cursor_x: 0.0,
                dpi_scale: scale,
            });

            assert_eq!(with_magnify.strip_left, without_magnify.strip_left);
            assert_eq!(with_magnify.strip_width, without_magnify.strip_width);
            assert_eq!(with_magnify.divider_x, without_magnify.divider_x);
            assert_eq!(with_magnify.items.len(), without_magnify.items.len());
            for (a, b) in with_magnify.items.iter().zip(without_magnify.items.iter()) {
                assert_eq!(a.center_x, b.center_x);
                assert_eq!(a.slot_width, b.slot_width);
                assert_eq!(a.scale, b.scale);
            }

            // Settled peak anchor with magnify OFF must stay locked at scale 1.0 and resting X.
            let settled_off = solve_settled_peak_item(
                &WaveLayoutInput {
                    sys_count: 3,
                    app_count: 10,
                    base_slot: 46.0,
                    base_icon_dp: COMPACT_APP_ICON_SIZE,
                    peak_icon_dp: COMPACT_APP_ICON_SIZE,
                    sys_gap: 8.0,
                    app_gap: 8.0,
                    divider_span: 13.0,
                    anchor,
                    gain: 0.0,
                    cursor_x: 0.0,
                    dpi_scale: scale,
                },
                5,
            )
            .expect("settled item");
            assert!((settled_off.2 - 1.0).abs() < 1e-5);
            assert!(
                (settled_off.0 - (without_magnify.strip_left + without_magnify.items[5].center_x))
                    .abs()
                    < 1e-4
            );
        }
    }

    #[test]
    fn dock_to_standard_expansion_moves_icons_monotonically_without_jitter() {
        let bar_w = 2536.0;
        let bar_inset = 7.0;
        let right_w = 340.0;
        let scale = 1.5;
        let sys_count = 3;
        let app_count = 10;
        let base_slot = 46.0;
        let sys_gap = 8.0;
        let app_gap = 8.0;
        let divider_span = 13.0;
        let pinned_w = sys_count as f32 * base_slot + (sys_count - 1) as f32 * sys_gap;
        let task_w = app_count as f32 * base_slot + (app_count - 1) as f32 * app_gap;
        let dock_w = bar_inset * 2.0 + pinned_w + divider_span + task_w + 8.0 + right_w;

        let dock_anchor = resolve_strip_wave_anchor(
            bar_w,
            bar_inset,
            right_w,
            dock_w,
            true,
            true,
            1.0,
            true,
        );
        let dock_layout = solve_wave_layout(&WaveLayoutInput {
            sys_count,
            app_count,
            base_slot,
            base_icon_dp: COMPACT_APP_ICON_SIZE,
            peak_icon_dp: COMPACT_APP_ICON_SIZE,
            sys_gap,
            app_gap,
            divider_span,
            anchor: dock_anchor,
            gain: 0.0,
            cursor_x: 0.0,
            dpi_scale: scale,
        });
        let dock_phys_xs: Vec<i32> = dock_layout
            .items
            .iter()
            .map(|it| ((dock_layout.strip_left + it.center_x) * scale).round() as i32)
            .collect();

        // Standard centered: simulate real 60Hz exponential frames (`alpha = 1 - exp(-16*dt)`).
        // Icons must move monotonically right AND decelerate smoothly over many frames (never
        // finishing 100% of their travel in 2 abrupt jumps and slamming into a clamp wall).
        let mut prev_xs = dock_phys_xs.clone();
        let mut live_w = dock_w;
        let mut blend = 1.0f32;
        let alpha_60hz = 1.0 - (-16.0_f32 / 60.0).exp();
        let mut moving_frames = 0usize;
        for step in 0..=30 {
            if step > 0 {
                live_w += (bar_w - live_w) * alpha_60hz;
                blend += (0.0 - blend) * alpha_60hz;
            }
            let base_is_compact_pill = (bar_w - live_w) > 0.5;
            let anchor = resolve_strip_wave_anchor(
                bar_w,
                bar_inset,
                right_w,
                live_w,
                false,
                base_is_compact_pill,
                blend,
                true,
            );
            let layout = solve_wave_layout(&WaveLayoutInput {
                sys_count,
                app_count,
                base_slot,
                base_icon_dp: COMPACT_APP_ICON_SIZE,
                peak_icon_dp: COMPACT_APP_ICON_SIZE,
                sys_gap,
                app_gap,
                divider_span,
                anchor,
                gain: 0.0,
                cursor_x: 0.0,
                dpi_scale: scale,
            });
            let cur_xs: Vec<i32> = layout
                .items
                .iter()
                .map(|it| ((layout.strip_left + it.center_x) * scale).round() as i32)
                .collect();
            if step == 0 {
                assert_eq!(cur_xs, dock_phys_xs, "frame 0 of Dock->Standard must not jump");
            }
            if cur_xs[0] > prev_xs[0] {
                moving_frames += 1;
            }
            for (prev, cur) in prev_xs.iter().zip(cur_xs.iter()) {
                assert!(
                    *cur >= *prev,
                    "centered Dock->Standard jittered backward at step {step}: {prev} -> {cur}"
                );
            }
            prev_xs = cur_xs;
        }
        assert!(
            moving_frames >= 12,
            "centered Dock->Standard should ease smoothly across >=12 frames, moved on {moving_frames}"
        );

        // Standard left-aligned: frame 0 matches Dock exactly, then slides monotonically left.
        let mut prev_left_xs = dock_phys_xs.clone();
        for step in 0..=40 {
            let t = step as f32 / 40.0;
            let live_w = dock_w + (bar_w - dock_w) * t;
            let base_is_compact_pill = (bar_w - live_w) > 0.5;
            let anchor = resolve_strip_wave_anchor(
                bar_w,
                bar_inset,
                right_w,
                live_w,
                false,
                base_is_compact_pill,
                1.0 - t,
                false,
            );
            let layout = solve_wave_layout(&WaveLayoutInput {
                sys_count,
                app_count,
                base_slot,
                base_icon_dp: COMPACT_APP_ICON_SIZE,
                peak_icon_dp: COMPACT_APP_ICON_SIZE,
                sys_gap,
                app_gap,
                divider_span,
                anchor,
                gain: 0.0,
                cursor_x: 0.0,
                dpi_scale: scale,
            });
            let cur_xs: Vec<i32> = layout
                .items
                .iter()
                .map(|it| ((layout.strip_left + it.center_x) * scale).round() as i32)
                .collect();
            if step == 0 {
                assert_eq!(cur_xs, dock_phys_xs);
            }
            for (prev, cur) in prev_left_xs.iter().zip(cur_xs.iter()) {
                assert!(
                    *cur <= *prev,
                    "left-aligned Dock->Standard jittered forward at step {step}: {prev} -> {cur}"
                );
            }
            prev_left_xs = cur_xs;
        }
    }
}

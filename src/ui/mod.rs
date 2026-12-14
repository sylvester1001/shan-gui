//! Bar UI root view (`IslandUiView`): state, layout metrics, and top-level render composition.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use gpui::{
    Bounds, Context, InteractiveElement, IntoElement, MouseButton, MouseUpEvent, ParentElement,
    Pixels, Render, Styled, Window, canvas, div, px, rgba,
};

use crate::{
    config::{BarConfigWatcher, ResolvedAlignment, ResolvedCombineMode},
    layout::{BarLayout, PhysRect, ResolvedGeometry},
    taskbar::{
        fullscreen::FullscreenDetector,
        hover_tip,
        menu::request_bar_settings_menu,
        pinned::{PinnedAction, PinnedItem, items_for_config},
        pins::{ProgramRef, TrackOrder},
        plugin::{PluginRegistry, PluginSlot},
        sys_controls::{SystemStatus, current_system_status, toggle_ime},
        tasks::{IconCache, TaskWindowItem},
    },
};

mod anchor;
mod drag_input;
mod drag_motion;
mod focus;
pub(crate) mod palette;
mod poll;
mod right_zone;
mod settings;
pub(crate) mod text_shadow;
mod track;
pub(crate) mod typography;
#[cfg(windows)]
mod win32_host;

use anchor::SlotLayout;
use drag_input::{SlotAction, SlotPress, TrackDrag, install_track_pointer};
use drag_motion::DragMotionState;
use focus::{PendingFocus, WindowSnapshot};
use typography::resolve_typography;

/// Stable identity for one slot in the unified app track, decoupling anchor
/// lookup from raw child array indices.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum SlotKey {
    Pin(String),
    Group(String),
    Window(isize),
}

pub struct IslandUiView {
    ui_hwnd_raw: isize,
    target_workarea: Option<PhysRect>,
    bar_logical_w: f32,
    bar_left_phys: i32,
    bar_top_phys: i32,
    scale_factor: f32,
    bar_height: f32,
    bar_corner_radius: f32,
    config_watcher: BarConfigWatcher,
    pinned: Vec<PinnedItem>,
    windows: Vec<TaskWindowItem>,
    window_order: Vec<isize>,
    pending_focus: Option<PendingFocus>,
    icon_cache: IconCache,
    plugins: PluginRegistry,
    sys_status: SystemStatus,
    search_open: bool,
    light_theme: bool,
    last_glass_theme: crate::theme::GlassThemeKind,
    last_snapshot: WindowSnapshot,
    fullscreen_detector: FullscreenDetector,
    fullscreen_hidden: bool,
    last_track_summary: String,
    track_order: TrackOrder,
    slot_bounds: Arc<Mutex<Vec<SlotLayout>>>,
    chrome_bounds: Arc<Mutex<HashMap<String, Bounds<Pixels>>>>,
    slot_keys: Vec<SlotKey>,
    slot_presses: Vec<SlotPress>,
    drag: Option<TrackDrag>,
    drag_motion: DragMotionState,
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
        Self::spawn_startup_tasks(ui_hwnd_raw, layout, geom, cx);
        Self::spawn_poll_loop(cx);

        let mut config_watcher = BarConfigWatcher::new(crate::paths::config_file_path());
        crate::taskbar::pins::import_native_pins_if_needed(&mut config_watcher);
        let pinned = items_for_config(config_watcher.config());
        let light_theme = crate::taskbar::tasks::system_uses_light_theme();
        let initial_glass_theme =
            crate::theme::resolve_glass_theme(config_watcher.config().theme, light_theme);
        crate::glass::bridge::publish_theme(initial_glass_theme);
        settings::sync_theme(
            crate::theme::resolve_settings_is_light(config_watcher.config().theme, light_theme),
            cx,
        );

        Self {
            ui_hwnd_raw,
            target_workarea: geom.target_workarea,
            bar_logical_w: f32::from(geom.bar_logical.size.width),
            bar_left_phys: geom.bar_phys.left,
            bar_top_phys: geom.bar_phys.top,
            scale_factor: geom.scale_factor,
            bar_height: layout.height,
            bar_corner_radius: layout.corner_radius,
            config_watcher,
            pinned,
            windows: Vec::new(),
            window_order: Vec::new(),
            pending_focus: None,
            icon_cache: IconCache::default(),
            plugins: PluginRegistry::new(),
            sys_status: current_system_status(),
            search_open: false,
            light_theme,
            last_glass_theme: initial_glass_theme,
            last_snapshot: Vec::new(),
            fullscreen_detector: FullscreenDetector::new(),
            fullscreen_hidden: false,
            last_track_summary: String::new(),
            track_order: TrackOrder::new(),
            slot_bounds: Arc::new(Mutex::new(Vec::new())),
            chrome_bounds: Arc::new(Mutex::new(HashMap::new())),
            slot_keys: Vec::new(),
            slot_presses: Vec::new(),
            drag: None,
            drag_motion: DragMotionState::new(),
        }
    }

    fn effective_compact_icons(&self) -> bool {
        let cfg = self.config_watcher.config();
        let sys = self.config_watcher.sys_settings();
        match cfg.resolve_combine_mode(sys) {
            ResolvedCombineMode::Always => true,
            ResolvedCombineMode::Never => false,
            ResolvedCombineMode::WhenFull => {
                let win_count = self.windows.len();
                if win_count == 0 {
                    false
                } else {
                    let avail_mid_w = (self.bar_logical_w - 20.0 - 170.0 - 300.0).max(180.0);
                    (avail_mid_w / win_count as f32) < 112.0
                }
            }
        }
    }

    fn card_height(&self) -> f32 {
        (self.bar_height - 10.0).max(36.0)
    }

    fn card_radius(&self) -> f32 {
        crate::theme::control_corner_radius_from(self.bar_corner_radius)
    }

    fn inner_item_height(&self) -> f32 {
        (self.card_height() - 8.0).max(28.0)
    }

    fn inner_item_radius(&self) -> f32 {
        (self.card_radius() - 3.0).max(6.0)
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

    pub(super) fn tooltip_look(&self) -> crate::theme::MenuLook {
        let cfg = self.config_watcher.config();
        crate::theme::tooltip_look(
            cfg.font_preset,
            cfg.cjk_font_weight,
            self.resolved_glass_theme(),
        )
    }
}

impl Render for IslandUiView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let anim_now = Instant::now();
        let still_animating = self.drag_motion.tick(anim_now, self.scale_factor);

        let cfg = self.config_watcher.config().clone();
        let alignment = cfg.resolve_alignment(self.config_watcher.sys_settings());
        let compact_icons = self.effective_compact_icons();
        let centered = alignment == ResolvedAlignment::Center;
        let idle_style = cfg.inactive_card_style;
        let typo = resolve_typography(cfg.font_preset, cfg.cjk_font_weight);
        let ui_font = typo.primary.clone();
        let font_weight = ui_font.weight;

        let right_plugins = self.plugins.render_slot(PluginSlot::Right, window, cx);
        let pinned_snapshot = self.pinned.clone();
        let mut pinned_els = Vec::new();
        let mut system_ids = Vec::new();
        for item in &pinned_snapshot {
            if matches!(item.action, PinnedAction::LaunchPin(_)) {
                continue;
            }
            system_ids.push(item.id.clone());
            pinned_els.push(self.render_pinned_button(item, None, false, cx));
        }
        let system_els = pinned_els;
        let task_gap_px = if compact_icons { 4.0 } else { 6.0 };
        let track = self.render_app_track(
            compact_icons,
            centered,
            idle_style,
            &typo,
            task_gap_px,
            anim_now,
            cx,
        );
        let floating_overlay = track.floating_overlay;

        let sys_chrome_bounds = self.chrome_bounds.clone();
        let pinned_zone = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .flex_shrink_0()
            .on_children_prepainted(move |bounds, _, _| {
                if let Ok(mut map) = sys_chrome_bounds.lock() {
                    for (id, rect) in system_ids.iter().zip(bounds) {
                        map.insert(id.clone(), rect);
                    }
                }
            })
            .children(system_els);

        let pal = self.ui_palette();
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

        let capsule_divider = || {
            div()
                .w(px(1.0))
                .h(px(20.0))
                .mx(px(2.0))
                .bg(rgba(pal.capsule_divider))
                .flex_shrink_0()
        };

        let right_chrome_bounds = self.chrome_bounds.clone();
        const RIGHT_CHILD_IDS: [&str; 6] = [
            "btn-tray-overflow",
            "btn-ime",
            "",
            "btn-quick-settings",
            "",
            "btn-clock",
        ];
        let right_capsule = div()
            .h(px(self.card_height()))
            .px(px(4.0))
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
                if let Ok(mut map) = right_chrome_bounds.lock() {
                    for (id, rect) in RIGHT_CHILD_IDS.iter().zip(bounds) {
                        if !id.is_empty() {
                            map.insert((*id).to_string(), rect);
                        }
                    }
                }
            })
            .child(self.render_utility_button(
                "btn-tray-overflow",
                self.fluent_glyph(crate::taskbar::status_glyphs::TRAY_CHEVRON, 14.0),
                |_| "显示隐藏的图标".to_string(),
                |view, _, _| {
                    crate::taskbar::shell::tray_probe::invoke_tray_overflow(
                        view.target_workarea.map(|w| w.bottom),
                    );
                },
                cx,
            ))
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
                cx,
            ))
            .child(capsule_divider())
            .child(self.render_quick_settings_button(cx))
            .child(capsule_divider())
            .child(self.render_clock_button(font_weight, &typo, cx));

        let right_zone = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .flex_shrink_0()
            .children(right_plugins)
            .child(right_capsule);

        let mut root = div()
            .id("island-ui-root")
            .relative()
            .size_full()
            .bg(gpui::transparent_black())
            .font(ui_font)
            .px(px(5.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|view, ev: &MouseUpEvent, _, _| {
                    hover_tip::hide_now();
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
                    request_bar_settings_menu(view.sys_status.takeover_active, anchor, look);
                }),
            );

        if centered {
            let cluster = div()
                .min_w_0()
                .flex_shrink()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(pinned_zone)
                .child(divider)
                .child(task_zone.flex_shrink());

            root = root
                .child(div().flex_1().min_w_0())
                .child(cluster)
                .child(div().flex_1().min_w_0())
                .child(right_zone);
        } else {
            root = root
                .child(pinned_zone)
                .child(divider)
                .child(task_zone.flex_1())
                .child(right_zone);
        }

        if still_animating || self.drag_motion.is_animating(anim_now, self.scale_factor) {
            window.request_animation_frame();
        }

        let entity = cx.entity();
        root.children(floating_overlay).child(
            canvas(
                |_, _, _| (),
                move |_, (), window, _| {
                    install_track_pointer(entity.clone(), window);
                },
            )
            .absolute()
            .size_full(),
        )
    }
}

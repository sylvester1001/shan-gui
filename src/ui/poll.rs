//! Startup background service wiring, 150ms UI poll loop, and optimistic click-focus updates.

use std::time::{Duration, Instant};

use gpui::{Context, Timer};

use super::{
    IslandUiView,
    focus::{PendingFocus, apply_focus_override, reconcile_pending_focus, snapshot_windows},
    settings,
};
use crate::{
    layout::{
        BarLayout, DisplayTopologyChange, DisplayTopologySignature, ResolvedGeometry,
        take_debounced_display_topology_change,
    },
    taskbar::{
        hover_tip,
        menu::{take_bar_config_dirty, take_bar_menu_actions, wait_bar_config_dirty},
        pinned::items_for_config,
        preview,
        sys_controls::{current_system_status, start_status_sampler},
        tasks::{
            ClickOutcome, current_window_sample, request_window_sample, stabilize_window_order,
            start_window_sampler, wait_first_window_sample, window_sample_generation,
        },
    },
};

const DISPLAY_CHANGE_DEBOUNCE_MS: u64 = 350;
const RELAUNCH_MIN_UPTIME: Duration = Duration::from_secs(3);

impl IslandUiView {
    #[cfg(target_os = "windows")]
    pub(super) fn spawn_startup_tasks(
        ui_hwnd_raw: isize,
        layout: BarLayout,
        geom: ResolvedGeometry,
        cx: &mut Context<Self>,
    ) {
        if ui_hwnd_raw == 0 {
            return;
        }
        let bar_phys = geom.bar_phys;
        let ui_phys = geom.ui_phys;
        // Configure HWND after `open_window` releases its `RefCell<App>` borrow so
        // synchronous WM_SIZE/WM_MOVE callbacks don't hit `RefCell already borrowed`.
        cx.spawn(async move |this, cx| {
            Timer::after(Duration::from_millis(1)).await;
            super::win32_host::configure_ui_hwnd(ui_hwnd_raw, ui_phys, bar_phys);
            crate::taskbar::fullscreen::register_ui_hwnd(ui_hwnd_raw);
            crate::glass::spawn_glass_thread(ui_hwnd_raw, geom, layout);
            crate::taskbar::fullscreen::spawn_fullscreen_watcher();
            if let Some(wa) = geom.target_workarea {
                crate::taskbar::shell::shell_bar::takeover_bottom_taskbar(wa);
            }
            start_status_sampler(ui_hwnd_raw);
            start_window_sampler(ui_hwnd_raw);
            crate::taskbar::shell::tray_host::spawn_tray_host_once();
            crate::taskbar::shell::tray_icon::spawn_tray_icon_once();
            crate::taskbar::shell::tray_probe::spawn_tray_probe_once();
            crate::taskbar::jumplist::warm_aumid_index_async();
            crate::taskbar::menu::warm_host_async();
            wait_first_window_sample().await;
            let _ = this.update(cx, |view, cx| {
                view.refresh_windows();
                view.refresh_system_status();
                view.startup_ready_armed = true;
                cx.notify();
            });
            Timer::after(Duration::from_millis(600)).await;
            crate::taskbar::fullscreen::force_finish_startup_uncloak();
            if settings::take_first_run_open() {
                settings::open_or_focus_any_thread();
            }
        })
        .detach();
    }

    /// Wakes within <1ms whenever Settings / menus modify `config.toml` so theme & bar
    /// visibility changes repaint on the very next frame in lockstep with the glass layer.
    pub(super) fn spawn_config_wake_loop(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                wait_bar_config_dirty().await;
                if !take_bar_config_dirty() {
                    continue;
                }
                let mut settings_light_sync: Option<bool> = None;
                let ok = this
                    .update(cx, |view, cx| {
                        let cfg_changed = view.config_watcher.reload_from_disk();
                        let theme_changed = view.sync_theme_state();
                        if cfg_changed {
                            crate::taskbar::shell::tray_host::set_pinned_tray_icons(
                                view.config_watcher.config().pinned_tray_icons.clone(),
                            );
                            let cfg = view.config_watcher.config();
                            crate::glass::bridge::publish_menu_font(
                                cfg.font_preset,
                                cfg.cjk_font_weight,
                            );
                            view.pinned = items_for_config(cfg);
                        }
                        if theme_changed && preview::is_open() {
                            preview::sync_live(&view.windows, view.menu_look());
                        }
                        if cfg_changed || theme_changed {
                            settings_light_sync = Some(crate::theme::resolve_settings_is_light(
                                view.config_watcher.config().theme,
                                view.light_theme,
                            ));
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !ok {
                    break;
                }
                if let Some(is_light) = settings_light_sync {
                    let _ = cx.update(|cx| settings::sync_theme(is_light, cx));
                }
            }
        })
        .detach();
    }

    fn sync_theme_state(&mut self) -> bool {
        let light_theme = crate::taskbar::tasks::system_uses_light_theme();
        let sys_theme_changed = light_theme != self.light_theme;
        if sys_theme_changed {
            self.light_theme = light_theme;
        }
        let resolved_glass = self.resolved_glass_theme();
        let glass_theme_changed = resolved_glass != self.last_glass_theme;
        if glass_theme_changed {
            self.last_glass_theme = resolved_glass;
            if self.fullscreen_hidden {
                crate::glass::bridge::publish_theme(resolved_glass);
            } else {
                // Hand off to `IslandUiView::render()`'s final paint hook so glass and GPUI
                // present the new theme into the same DWM VSync with zero color-mismatch flash.
                self.pending_glass_theme = Some(resolved_glass);
            }
        }
        sys_theme_changed || glass_theme_changed
    }

    pub(super) fn spawn_poll_loop(cx: &mut Context<Self>) {
        // Fallback poll for fullscreen yield + active polling for window list and system status.
        cx.spawn(async move |this, cx| {
            let mut last_heavy_poll = Instant::now();
            let mut last_fs_poll = Instant::now() - Duration::from_secs(1);
            let mut last_slow_poll = Instant::now() - Duration::from_secs(2);
            loop {
                let desktop_paused = crate::glass::control::is_desktop_paused();
                let sleep_ms = if desktop_paused {
                    500
                } else if crate::taskbar::shell::tray_drag::is_dragging() {
                    8
                } else {
                    150
                };
                Timer::after(Duration::from_millis(sleep_ms)).await;
                if crate::glass::control::is_desktop_paused() {
                    continue;
                }
                let mut open_settings_req = false;
                let mut settings_light_sync: Option<bool> = None;
                let ok = this
                    .update(cx, |view, cx| {
                        use crate::diag;
                        // Defer synchronous fullscreen/config-stat checks and taskbar slot
                        // reconciliation while a 120Hz UI animation (wave magnification or drag)
                        // is actively running; cap deferral at 750ms so state never goes stale
                        // during prolonged sweeping. Window enumeration and icon extraction itself
                        // now runs on the background `task-window-sampler` STA thread.
                        if (view.is_actively_animating()
                            || crate::taskbar::shell::tray_drag::is_dragging())
                            && last_heavy_poll.elapsed() < Duration::from_millis(750)
                        {
                            let wave = view.reconcile_wave_cursor_bounds();
                            let drag = view.refresh_tray_drag_visual();
                            let tray = view.refresh_promoted_tray_icons();
                            if wave || drag || tray {
                                cx.notify();
                            }
                            return;
                        }
                        let now = Instant::now();
                        last_heavy_poll = now;
                        diag::ui_heartbeat(diag::UI_PHASE_POLL);
                        let now_hidden = if now.duration_since(last_fs_poll)
                            >= Duration::from_millis(500)
                        {
                            last_fs_poll = now;
                            crate::taskbar::fullscreen::sync_with_detector(
                                &view.fullscreen_detector,
                            )
                        } else {
                            crate::taskbar::fullscreen::is_fullscreen_hidden()
                        };
                        let fs_resumed = view.fullscreen_hidden && !now_hidden;
                        view.fullscreen_hidden = now_hidden;
                        if fs_resumed {
                            request_window_sample();
                        }
                        if view.fullscreen_hidden {
                            hover_tip::hide_now();
                            preview::hide_now();
                            diag::ui_heartbeat(diag::UI_PHASE_IDLE);
                            return;
                        }
                        if view.handle_pending_display_topology_change(cx) {
                            return;
                        }
                        // Internal Settings/menu changes wake `<1ms` via `spawn_config_wake_loop`;
                        // poll external config edits & Windows theme registry at 1Hz to avoid
                        // 6.7Hz filesystem + registry syscalls while idle.
                        let run_slow_poll =
                            fs_resumed || now.duration_since(last_slow_poll) >= Duration::from_secs(1);
                        if run_slow_poll {
                            last_slow_poll = now;
                        }
                        let mut cfg_changed = if run_slow_poll {
                            view.config_watcher.poll()
                        } else {
                            false
                        };
                        if take_bar_config_dirty() {
                            cfg_changed |= view.config_watcher.reload_from_disk();
                        }
                        let actions = take_bar_menu_actions();
                        if actions.quit {
                            crate::taskbar::shell::tray_overflow::close_now();
                            crate::taskbar::shell::tray_host::shutdown_tray_host();
                            crate::taskbar::shell::tray_icon::shutdown_tray_icon();
                            crate::taskbar::shell::shell_bar::restore_native_taskbar();
                            cx.quit();
                            return;
                        }
                        open_settings_req = actions.open_settings;
                        if actions.toggle_takeover {
                            crate::taskbar::shell::shell_bar::toggle_takeover(view.target_workarea);
                            if crate::taskbar::shell::shell_bar::is_takeover_active() {
                                crate::taskbar::shell::tray_host::spawn_tray_host_once();
                            }
                        }
                        if cfg_changed {
                            crate::taskbar::shell::tray_host::set_pinned_tray_icons(
                                view.config_watcher.config().pinned_tray_icons.clone(),
                            );
                            let cfg = view.config_watcher.config();
                            crate::glass::bridge::publish_menu_font(
                                cfg.font_preset,
                                cfg.cjk_font_weight,
                            );
                            view.pinned = items_for_config(cfg);
                        }
                        let sys_changed = view.refresh_system_status();
                        let tray_changed = view.refresh_promoted_tray_icons();
                        let tray_drag_changed = view.refresh_tray_drag_visual();
                        let win_changed = view.refresh_windows();
                        let search_open = crate::taskbar::shell::flyout::current_foreground_flyout()
                            == crate::taskbar::shell::flyout::FLYOUT_SEARCH;
                        let search_changed = search_open != view.search_open;
                        if search_changed {
                            view.search_open = search_open;
                        }
                        let theme_changed = if run_slow_poll || cfg_changed {
                            view.sync_theme_state()
                        } else {
                            false
                        };
                        if (win_changed || theme_changed) && preview::is_open() {
                            preview::sync_live(&view.windows, view.menu_look());
                        }
                        if view.reconcile_wave_cursor_bounds() {
                            cx.notify();
                        }
                        if cfg_changed || theme_changed {
                            settings_light_sync = Some(crate::theme::resolve_settings_is_light(
                                view.config_watcher.config().theme,
                                view.light_theme,
                            ));
                        }
                        diag::ui_heartbeat(diag::UI_PHASE_IDLE);
                        if fs_resumed
                            || cfg_changed
                            || actions.toggle_takeover
                            || sys_changed
                            || tray_changed
                            || tray_drag_changed
                            || win_changed
                            || search_changed
                            || theme_changed
                        {
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !ok {
                    break;
                }
                if let Some(is_light) = settings_light_sync {
                    let _ = cx.update(|cx| settings::sync_theme(is_light, cx));
                }
                if open_settings_req {
                    let _ = cx.update(settings::open_or_focus);
                }
            }
        })
        .detach();
    }

    fn handle_pending_display_topology_change(&mut self, cx: &mut Context<Self>) -> bool {
        if self.relaunch_initiated {
            return true;
        }
        if !take_debounced_display_topology_change(DISPLAY_CHANGE_DEBOUNCE_MS) {
            return false;
        }

        let next_sig = DisplayTopologySignature::capture_current();
        match self.topology_sig.classify_change(&next_sig) {
            DisplayTopologyChange::Unchanged => false,
            DisplayTopologyChange::SecondaryOnly => {
                log::info!(
                    "[display] secondary monitor topology changed ({} -> {} secondary); syncing secondary trays",
                    self.topology_sig.secondary_bounds.len(),
                    next_sig.secondary_bounds.len()
                );
                self.topology_sig = next_sig;
                crate::taskbar::shell::shell_bar::sync_secondary_trays();
                false
            }
            DisplayTopologyChange::PrimaryChanged => {
                if self.started_at.elapsed() < RELAUNCH_MIN_UPTIME {
                    log::warn!(
                        "[display] primary topology changed within {}s startup grace window; skipping self-relaunch to avoid relaunch loop",
                        RELAUNCH_MIN_UPTIME.as_secs()
                    );
                    return false;
                }
                let exe = match std::env::current_exe() {
                    Ok(exe) => exe,
                    Err(err) => {
                        log::error!(
                            "[display] cannot resolve current_exe for display-change relaunch: {err}"
                        );
                        return false;
                    }
                };
                log::info!(
                    "[display] primary monitor changed ({:?} @ {}‰ -> {:?} @ {}‰); performing clean self-relaunch",
                    self.topology_sig.primary_bounds,
                    self.topology_sig.primary_scale_milli,
                    next_sig.primary_bounds,
                    next_sig.primary_scale_milli
                );
                self.relaunch_initiated = true;
                hover_tip::hide_now();
                preview::hide_now();
                crate::taskbar::shell::tray_overflow::close_now();
                crate::taskbar::shell::tray_host::shutdown_tray_host();
                crate::taskbar::shell::tray_icon::shutdown_tray_icon();
                crate::taskbar::shell::shell_bar::restore_native_taskbar();
                if let Err(err) =
                    crate::taskbar::shell::autostart::spawn_self_relaunch_with_exe(&exe)
                {
                    log::error!("[display] failed to spawn relaunch instance: {err:#}");
                }
                cx.quit();
                true
            }
        }
    }

    pub(super) fn refresh_system_status(&mut self) -> bool {
        let next = current_system_status();
        if next != self.sys_status {
            self.sys_status = next;
            true
        } else {
            false
        }
    }

    pub(super) fn refresh_promoted_tray_icons(&mut self) -> bool {
        let latest_gen = crate::taskbar::shell::tray_host::tray_host_generation();
        if latest_gen == 0 || latest_gen == self.last_tray_host_gen {
            return false;
        }
        let (sample_gen, icons) = crate::taskbar::shell::tray_host::promoted_tray_icons();
        self.last_tray_host_gen = sample_gen;
        self.promoted_tray_icons = icons;
        true
    }

    pub(super) fn refresh_tray_drag_visual(&mut self) -> bool {
        let latest_gen = crate::taskbar::shell::tray_drag::drag_generation();
        if latest_gen == self.last_tray_drag_gen {
            return false;
        }
        self.last_tray_drag_gen = latest_gen;
        self.tray_drag_visual = crate::taskbar::shell::tray_drag::active_drag_visual();
        true
    }

    pub(super) fn apply_click_optimistic(
        &mut self,
        hwnd_raw: isize,
        outcome: ClickOutcome,
    ) -> bool {
        let expect_active = match outcome {
            ClickOutcome::Activated => true,
            ClickOutcome::Minimized => false,
            ClickOutcome::Ignored => return false,
        };
        self.pending_focus = Some(PendingFocus {
            hwnd_raw,
            expect_active,
            deadline: Instant::now() + Duration::from_millis(260),
        });
        apply_focus_override(&mut self.windows, hwnd_raw, expect_active);
        let next_snap = snapshot_windows(&self.windows);
        let changed = next_snap != self.last_snapshot;
        if changed {
            self.last_snapshot = next_snap;
        }
        changed
    }

    pub(super) fn refresh_windows(&mut self) -> bool {
        let latest_gen = window_sample_generation();
        if latest_gen == 0
            || (latest_gen == self.last_window_sample_gen && self.pending_focus.is_none())
        {
            return false;
        }
        let (sample_gen, raw) = current_window_sample();
        self.last_window_sample_gen = sample_gen;
        let mut items = stabilize_window_order(&mut self.window_order, raw);
        reconcile_pending_focus(&mut self.pending_focus, &mut items, Instant::now());
        let next_snap = snapshot_windows(&items);

        let changed = next_snap != self.last_snapshot;
        if changed {
            self.last_snapshot = next_snap;
            self.windows = items;
        }
        changed
    }
}

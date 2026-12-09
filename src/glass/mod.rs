pub(crate) mod anim;
mod blur;
pub(crate) mod bridge;
mod capture;
pub(crate) mod control;
mod d3d;
pub mod fx;
mod latency;
pub mod params;
mod plate;
pub(crate) mod shaders;
mod wgc;
mod window;

use std::time::{Duration, Instant};

use windows::Win32::{
    Foundation::{HANDLE, HWND},
    Graphics::{
        Direct3D11::{ID3D11ShaderResourceView, ID3D11Texture2D},
        Dwm::DwmFlush,
        Dxgi::Common::DXGI_FORMAT,
    },
    UI::WindowsAndMessaging::{
        DispatchMessageW, GW_HWNDNEXT, GetWindow, HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOPMOST,
        IsWindow, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW,
        QS_ALLINPUT, TranslateMessage, WM_QUIT,
    },
};

use crate::{
    glass::{
        blur::DualKawaseBlur,
        capture::{CaptureUpdate, DesktopCapture},
        d3d::{D3DGlassRenderer, GlassParamsCb, PresentStatus},
        params::{GlassParams, GlassStyle, ParamsWatcher},
        plate::GlassPlate,
        window::create_glass_window,
    },
    layout::{BarLayout, PhysRect, ResolvedGeometry},
    taskbar::fullscreen::{self, FullscreenDetector, YieldPhase},
    win32::{has_topmost_style, set_window_zorder},
};

pub fn spawn_glass_thread(ui_hwnd_raw: isize, geom: ResolvedGeometry, layout: BarLayout) {
    std::thread::Builder::new()
        .name("liquid-glass-render".into())
        .spawn(move || {
            let ui_hwnd = HWND(ui_hwnd_raw as *mut core::ffi::c_void);
            match run_glass_loop(ui_hwnd, geom, layout) {
                Ok(()) => {
                    crate::taskbar::menu::diag::trace("glass", || "glass loop exited cleanly")
                }
                Err(err) => {
                    crate::taskbar::menu::diag::trace("glass", || {
                        format!("glass loop error: {err:?}")
                    });
                    log::error!("Glass thread error: {err:?}");
                }
            }
        })
        .expect("Failed to spawn glass render thread");
}

fn is_below_ui(ui_hwnd: HWND, glass_hwnd: HWND) -> bool {
    let mut cur = unsafe { GetWindow(ui_hwnd, GW_HWNDNEXT) }.unwrap_or_default();
    while !cur.is_invalid() {
        if cur == glass_hwnd {
            return true;
        }
        cur = unsafe { GetWindow(cur, GW_HWNDNEXT) }.unwrap_or_default();
    }
    false
}

fn build_glass_cb(
    glass_rect: PhysRect,
    bar_rect: PhysRect,
    cap_rect: PhysRect,
    _layout: &BarLayout,
    scale: f32,
    p: &GlassParams,
) -> GlassParamsCb {
    let mut cb = GlassParamsCb {
        win_size: [glass_rect.width() as f32, glass_rect.height() as f32],
        half_size: [
            bar_rect.width() as f32 * 0.5,
            bar_rect.height() as f32 * 0.5,
        ],
        cap_origin: [
            (glass_rect.left - cap_rect.left) as f32,
            (glass_rect.top - cap_rect.top) as f32,
        ],
        cap_size: [cap_rect.width() as f32, cap_rect.height() as f32],
        corner_radius: (crate::theme::corners().radius * scale).min(bar_rect.height() as f32 * 0.5),
        has_capture: 0.0,
        debug_view: 0,
        bezel: 0.0,
        bezel_height: 0.0,
        ior: 0.0,
        thickness: 0.0,
        lens_sign: 0.0,
        ca: 0.0,
        sharp_mix: 0.0,
        saturation: 0.0,
        brightness: 0.0,
        tint: [0.0; 4],
        light_dir: [0.0; 2],
        rim_width: 0.0,
        spec_power: 0.0,
        rim_intensity: 0.0,
        inner_glow: 0.0,
        shadow_sigma: 0.0,
        shadow_alpha: 0.0,
        shadow_offset_y: 0.0,
        dpi_scale: scale,
        sheen_alpha: 0.0,
        corner_power: 0.0,
        style_clear: 0.0,
        opacity: 1.0,
        noise: 0.0,
        legibility_mode: 0.0,
        center_offset: [0.0, 0.0],
        _pad0: [0.0, 0.0],
    };
    apply_params_to_cb(&mut cb, p, scale, false, bridge::current_theme());
    cb
}

fn apply_params_to_cb(
    cb: &mut GlassParamsCb,
    p: &GlassParams,
    scale: f32,
    has_capture: bool,
    theme_kind: crate::theme::GlassThemeKind,
) {
    let ov = crate::theme::bar_glass_override(theme_kind);
    cb.has_capture = if has_capture { 1.0 } else { 0.0 };
    cb.debug_view = p.debug_view;
    cb.bezel = p.bezel * scale;
    cb.bezel_height = p.bezel_height * scale;
    cb.ior = p.ior;
    cb.thickness = p.thickness * scale;
    cb.lens_sign = p.lens_sign;
    cb.ca = p.ca;
    cb.sharp_mix = p.sharp_mix;
    cb.saturation = ov.saturation.unwrap_or(p.saturation);
    cb.brightness = ov.brightness.unwrap_or(p.brightness);
    cb.tint = ov.tint.unwrap_or(p.tint);
    cb.light_dir = p.light_dir;
    cb.rim_width = p.rim_width * scale;
    cb.spec_power = p.spec_power;
    cb.rim_intensity = p.rim_intensity * ov.rim_intensity_mul;
    cb.inner_glow = p.inner_glow;
    cb.shadow_sigma = p.shadow_sigma * scale;
    cb.shadow_alpha = p.shadow_alpha;
    cb.shadow_offset_y = p.shadow_offset_y * scale;
    cb.dpi_scale = scale;
    cb.sheen_alpha = p.sheen_alpha * ov.sheen_mul;
    // The squircle is shared with menus. The toml field does not override it.
    cb.corner_power = crate::theme::corners().power;
    cb.style_clear = if p.glass_style == GlassStyle::Clear {
        1.0
    } else {
        0.0
    };
    cb.legibility_mode = ov.legibility_mode;
}

fn apply_glass_fullscreen_zorder(glass_hwnd: HWND, ui_hwnd: HWND, yield_to_fs: bool) {
    if yield_to_fs {
        set_window_zorder(glass_hwnd, HWND_NOTOPMOST);
        let anchor = if !has_topmost_style(ui_hwnd) {
            ui_hwnd
        } else {
            HWND_BOTTOM
        };
        set_window_zorder(glass_hwnd, anchor);
    } else if has_topmost_style(ui_hwnd) {
        // Insert directly below topmost `ui_hwnd` in a single atomic Z-order update
        // so `glass_hwnd` never flashes above `ui_hwnd` for one DWM frame.
        set_window_zorder(glass_hwnd, ui_hwnd);
        if !has_topmost_style(glass_hwnd) {
            set_window_zorder(glass_hwnd, HWND_TOPMOST);
            set_window_zorder(glass_hwnd, ui_hwnd);
        }
    } else {
        // Wait for `ui_hwnd` to become topmost first; its sync handler immediately
        // chains `WM_APP_FULLSCREEN_SYNC` back to `glass_hwnd`.
        fullscreen::request_zorder_sync();
    }
}

/// Blurs `src` (if provided) and presents one glass frame using the shared shader pipeline.
#[allow(clippy::too_many_arguments)]
fn render_backdrop_pass(
    renderer: &D3DGlassRenderer,
    blur: &mut DualKawaseBlur,
    cb: &mut GlassParamsCb,
    params: &GlassParams,
    scale: f32,
    theme_kind: crate::theme::GlassThemeKind,
    run_blur: bool,
    src: Option<(&ID3D11Texture2D, &ID3D11ShaderResourceView, DXGI_FORMAT)>,
    present_slot_ready: bool,
    sync_interval: u32,
    fx: Option<(&mut fx::ClickFxEngine, fx::FxSpace, Instant)>,
) -> Option<PresentStatus> {
    let ov = crate::theme::bar_glass_override(theme_kind);
    if run_blur {
        if let Some((tex, srv, fmt)) = src {
            let blur_r = params.blur_radius.max(ov.blur_min) * scale;
            if let Err(err) = blur.run(
                tex,
                srv,
                fmt,
                &renderer.sampler_clamp,
                &renderer.blend_state,
                blur_r,
            ) {
                log::warn!("Dual Kawase blur failed: {err:?}");
            }
        }
    }

    let present_ready = if present_slot_ready {
        true
    } else {
        let wait_started = Instant::now();
        let ready = renderer.wait_for_frame(renderer.frame_wait_timeout_ms());
        if latency::enabled() {
            latency::record_present_wait(wait_started.elapsed(), ready);
        }
        ready
    };
    if !present_ready {
        return None;
    }

    apply_params_to_cb(cb, params, scale, src.is_some(), theme_kind);
    let sharp_srv = src.map(|(_, srv, _)| srv);
    let blur_srv = src.map(|_| blur.output_srv());
    latency::arm_present();
    let res = match fx {
        Some((engine, space, now)) => {
            let fx_ctx = fx::FxRenderCtx {
                space,
                cap_origin: cb.cap_origin,
                cap_size: cb.cap_size,
                has_capture: src.is_some(),
                sharp_srv,
                blur_srv,
                sampler_clamp: &renderer.sampler_clamp,
                wave_tint: crate::theme::click_fx_tint(theme_kind),
                glass: fx::FxGlassGrading {
                    tint: cb.tint,
                    saturation: cb.saturation,
                    brightness: cb.brightness,
                    legibility_mode: cb.legibility_mode,
                    style_clear: cb.style_clear,
                    is_dark: theme_kind == crate::theme::GlassThemeKind::DarkSmoked,
                },
            };
            renderer.render_frame_with_overlay(cb, sharp_srv, blur_srv, sync_interval, || {
                engine.render(&fx_ctx, now);
            })
        }
        None => renderer.render_frame(cb, sharp_srv, blur_srv, sync_interval),
    };
    match res {
        Ok(status) => Some(status),
        Err(err) => {
            log::warn!("render_frame failed: {err:?}");
            std::thread::sleep(Duration::from_millis(renderer.refresh_period_ms() as u64));
            None
        }
    }
}

/// Re-presents the lagged clean desktop backdrop onto `glass_hwnd` (if available) so
/// transitions such as fullscreen entry, session lock, or WGC unlock restart never flash
/// stale or black frames.
#[allow(clippy::too_many_arguments)]
fn present_clean_backdrop(
    capture: &DesktopCapture,
    renderer: &D3DGlassRenderer,
    blur: &mut DualKawaseBlur,
    cb: &mut GlassParamsCb,
    params: &GlassParams,
    scale: f32,
    wait_ms: u32,
    flush_dwm: bool,
) {
    let Some(clean) = capture.clean_backdrop() else {
        return;
    };
    if renderer.wait_for_frame(wait_ms)
        && render_backdrop_pass(
            renderer,
            blur,
            cb,
            params,
            scale,
            bridge::current_theme(),
            true,
            Some(clean),
            true,
            0,
            None,
        )
        .is_some()
        && flush_dwm
    {
        let _ = unsafe { DwmFlush() };
    }
}

/// Coordinates WGC pause/restart across OS session lock, secure desktop (`Winlogon`),
/// suspend/resume, and display/desktop switches.
#[derive(Default)]
struct SessionDesktopSync {
    was_paused: bool,
    last_restart: Option<Instant>,
}

impl SessionDesktopSync {
    /// Returns `true` when the user desktop is currently locked or on a secure desktop
    /// and the glass loop should stay idle until unlocked.
    #[allow(clippy::too_many_arguments)]
    fn sync(
        &mut self,
        fs_detector: &FullscreenDetector,
        capture: &mut DesktopCapture,
        renderer: &D3DGlassRenderer,
        blur: &mut DualKawaseBlur,
        cb: &mut GlassParamsCb,
        params: &GlassParams,
        scale: f32,
        resume_settle: &mut ResumeSettleGate,
    ) -> bool {
        if control::is_desktop_paused() {
            if !self.was_paused {
                self.was_paused = true;
                present_clean_backdrop(capture, renderer, blur, cb, params, scale, 32, true);
                if capture.is_wgc() {
                    // Use `flush()` (not `trim()`) so the DirectComposition swapchain stays
                    // resident across lock/unlock and never flashes black while waking.
                    capture.pause_keep_backdrop(|| renderer.flush());
                    log::debug!("[wgc] desktop locked/secure -> paused capture");
                }
            }
            wait_idle_with_menu_event(250);
            return true;
        }

        let session_unlocked = control::take_session_unlock() || self.was_paused;
        let raw_desktop_switch = control::take_desktop_switch();
        let desktop_switched = !session_unlocked
            && raw_desktop_switch
            && self
                .last_restart
                .is_none_or(|t| t.elapsed() >= DESKTOP_SWITCH_DEDUP_WINDOW);
        if !(session_unlocked || desktop_switched) {
            return false;
        }

        self.was_paused = false;
        // Re-sync fullscreen state immediately because `EVENT_SYSTEM_FOREGROUND` often
        // does not fire when unlocking back to the same foreground window.
        let _ = fullscreen::sync_with_detector(fs_detector);
        present_clean_backdrop(capture, renderer, blur, cb, params, scale, 16, false);

        let settle = if session_unlocked {
            SESSION_UNLOCK_SETTLE
        } else {
            DESKTOP_SWITCH_SETTLE
        };
        if capture.is_wgc() {
            let t0 = Instant::now();
            capture.force_restart_wgc();
            let post_restart = Instant::now();
            // Arm settle *after* `force_restart_wgc()` completes (~300ms) so transitional
            // black / `LogonUI` frames are absorbed instead of expiring mid-restart.
            resume_settle.arm(post_restart, settle);
            self.last_restart = Some(post_restart);
            let _ = control::take_desktop_switch();
            log::debug!(
                "[wgc] {} -> restarted capture (start_ms={}, settle_ms={})",
                if session_unlocked {
                    "session unlocked"
                } else {
                    "desktop switch"
                },
                t0.elapsed().as_millis(),
                settle.as_millis()
            );
        } else {
            let _ = capture.discard_stale_frames();
            let post_restart = Instant::now();
            resume_settle.arm(post_restart, settle);
            self.last_restart = Some(post_restart);
        }
        false
    }
}

const FULLSCREEN_RESUME_SETTLE: Duration = Duration::from_millis(180);
/// Brief settle measured *after* WGC restarts on `WTS_SESSION_UNLOCK` / wake from suspend
/// so DWM's initial black / `LogonUI` transition frame is absorbed without flashing onto the bar.
const SESSION_UNLOCK_SETTLE: Duration = Duration::from_millis(180);
/// Brief settle measured *after* WGC restarts on `EVENT_SYSTEM_DESKTOPSWITCH` (UAC / virtual desktop).
const DESKTOP_SWITCH_SETTLE: Duration = Duration::from_millis(140);
/// Cooldown after a session-unlock WGC restart so the paired `EVENT_SYSTEM_DESKTOPSWITCH`
/// Windows emits alongside `WTS_SESSION_UNLOCK` does not trigger a duplicate 300ms restart.
const DESKTOP_SWITCH_DEDUP_WINDOW: Duration = Duration::from_millis(1_500);

fn wait_idle_with_menu_event(wait_ms: u32) {
    let raw = bridge::menu_event_raw();
    let handles = [HANDLE(raw as *mut core::ffi::c_void)];
    let slice = (raw != 0).then_some(handles.as_slice());
    unsafe {
        let _ = MsgWaitForMultipleObjectsEx(slice, wait_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
    }
}

/// Holds glass backdrop presentation briefly after exiting fullscreen so stale
/// WGC frames and browser/Electron F11 teardown black frames are drained
/// without flashing onto `glass_hwnd`.
#[derive(Default)]
struct ResumeSettleGate {
    until: Option<Instant>,
    saw_frame: bool,
}

impl ResumeSettleGate {
    fn arm(&mut self, now: Instant, duration: Duration) {
        self.until = Some(now + duration);
        self.saw_frame = false;
    }

    fn clear(&mut self) {
        self.until = None;
        self.saw_frame = false;
    }

    fn is_active(&self, now: Instant) -> bool {
        self.until.is_some_and(|deadline| now < deadline)
    }

    /// Advances the gate for one loop tick.
    /// Returns `(suppress_render, force_render_now)`.
    fn step(&mut self, now: Instant, captured_frame: bool) -> (bool, bool) {
        let Some(deadline) = self.until else {
            return (false, false);
        };
        if captured_frame {
            self.saw_frame = true;
        }
        if now < deadline {
            (true, false)
        } else {
            let force = self.saw_frame;
            self.clear();
            (false, force)
        }
    }
}

struct GlassYieldController {
    was_paused: bool,
    pending_behind_uncloak_since: Option<Instant>,
    behind_uncloak_nudged: bool,
    dirty_from_bg_fullscreen: bool,
    last_clean_snap: Instant,
    awaiting_uncloak_since: Option<Instant>,
    last_z_check: Instant,
    resume_settle: ResumeSettleGate,
}

impl GlassYieldController {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            was_paused: false,
            pending_behind_uncloak_since: None,
            behind_uncloak_nudged: false,
            dirty_from_bg_fullscreen: false,
            last_clean_snap: now - Duration::from_secs(1),
            awaiting_uncloak_since: None,
            last_z_check: now,
            resume_settle: ResumeSettleGate::default(),
        }
    }

    fn is_awaiting_uncloak(&self) -> bool {
        self.awaiting_uncloak_since.is_some()
    }

    fn pump_messages(&self, glass_hwnd: HWND, ui_hwnd: HWND) -> bool {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                return false;
            }
            if msg.message == fullscreen::WM_APP_FULLSCREEN_SYNC {
                apply_glass_fullscreen_zorder(
                    glass_hwnd,
                    ui_hwnd,
                    fullscreen::is_fullscreen_hidden(),
                );
                continue;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        unsafe { IsWindow(Some(ui_hwnd)) }.as_bool()
    }

    /// Synchronizes pause/resume transitions with `fullscreen::yield_phase()`.
    /// Returns `true` when the glass loop should stay idle (`paused`).
    #[allow(clippy::too_many_arguments)]
    fn sync_phase(
        &mut self,
        glass_hwnd: HWND,
        ui_hwnd: HWND,
        fs_detector: &FullscreenDetector,
        capture: &mut DesktopCapture,
        renderer: &D3DGlassRenderer,
        blur: &mut DualKawaseBlur,
        cb: &mut GlassParamsCb,
        params: &GlassParams,
        scale: f32,
    ) -> bool {
        let phase = fullscreen::yield_phase();
        let paused = phase.is_yielded();
        if paused && !self.was_paused {
            self.was_paused = true;
            self.awaiting_uncloak_since = None;
            self.resume_settle.clear();
            apply_glass_fullscreen_zorder(glass_hwnd, ui_hwnd, true);
            if let YieldPhase::Yielded {
                fg_hwnd,
                exclusive_d3d,
            } = phase
            {
                self.pending_behind_uncloak_since = (!exclusive_d3d).then(Instant::now);
                self.behind_uncloak_nudged = false;
                // Restore a lagged clean pre-fullscreen desktop backdrop while cloaked
                // so exiting fullscreen reveals clean desktop glass at 0ms.
                if !fs_detector.has_background_fullscreen_excluding(fg_hwnd) {
                    present_clean_backdrop(
                        capture,
                        renderer,
                        blur,
                        cb,
                        params,
                        scale,
                        if exclusive_d3d { 0 } else { 32 },
                        !exclusive_d3d,
                    );
                    self.dirty_from_bg_fullscreen = false;
                }
                if exclusive_d3d {
                    capture.pause();
                }
                crate::taskbar::menu::diag::trace("glass", || {
                    format!("fs_enter fg={fg_hwnd:#x} exclusive_d3d={exclusive_d3d}")
                });
            }
            log::debug!("Paused glass render & lowered Z-order for fullscreen");
        } else if !paused && self.was_paused {
            self.was_paused = false;
            self.pending_behind_uncloak_since = None;
            self.behind_uncloak_nudged = false;
            let discarded = capture.discard_stale_frames();
            if matches!(phase, YieldPhase::PendingUncloak) {
                self.awaiting_uncloak_since = Some(Instant::now());
                self.dirty_from_bg_fullscreen = true;
                self.resume_settle.clear();
            } else {
                self.awaiting_uncloak_since = None;
                self.resume_settle
                    .arm(Instant::now(), FULLSCREEN_RESUME_SETTLE);
            }
            apply_glass_fullscreen_zorder(glass_hwnd, ui_hwnd, false);
            self.last_z_check = Instant::now();
            crate::taskbar::menu::diag::trace("glass", || {
                format!(
                    "fs_resume phase={phase:?} discarded_stale={discarded} settle_ms={}",
                    if self.resume_settle.is_active(Instant::now()) {
                        FULLSCREEN_RESUME_SETTLE.as_millis()
                    } else {
                        0
                    }
                )
            });
            log::debug!("Restored glass Z-order after fullscreen");
        }
        if paused {
            if let Some(started) = self.pending_behind_uncloak_since {
                if !has_topmost_style(ui_hwnd) {
                    // Now that `ui_hwnd` is parked behind `fg_hwnd`, anchor `glass_hwnd` directly
                    // behind `ui_hwnd` and uncloak both invisibly behind `fg_hwnd` so exiting F11
                    // reveals the bar at 0ms like the native taskbar with zero pop-in.
                    apply_glass_fullscreen_zorder(glass_hwnd, ui_hwnd, true);
                    let _ = unsafe { DwmFlush() };
                    fullscreen::uncloak_behind_fullscreen();
                    self.pending_behind_uncloak_since = None;
                    crate::taskbar::menu::diag::trace("glass", || {
                        format!(
                            "fs_parked_uncloaked ms={} below_ui={}",
                            started.elapsed().as_millis(),
                            is_below_ui(ui_hwnd, glass_hwnd)
                        )
                    });
                } else {
                    let elapsed = started.elapsed();
                    if elapsed >= Duration::from_millis(500) {
                        self.pending_behind_uncloak_since = None;
                    } else if elapsed >= Duration::from_millis(100) && !self.behind_uncloak_nudged {
                        self.behind_uncloak_nudged = true;
                        fullscreen::request_zorder_sync();
                    }
                }
            }
            let wait_ms = if self.pending_behind_uncloak_since.is_some() {
                16
            } else {
                200
            };
            unsafe {
                let _ =
                    MsgWaitForMultipleObjectsEx(None, wait_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
        }
        paused
    }

    fn maintain_zorder(&mut self, glass_hwnd: HWND, ui_hwnd: HWND) {
        if self.awaiting_uncloak_since.is_some()
            || self.last_z_check.elapsed() < Duration::from_millis(350)
        {
            return;
        }
        self.last_z_check = Instant::now();
        if !has_topmost_style(ui_hwnd) {
            fullscreen::request_zorder_sync();
        } else if !has_topmost_style(glass_hwnd) || !is_below_ui(ui_hwnd, glass_hwnd) {
            apply_glass_fullscreen_zorder(glass_hwnd, ui_hwnd, false);
        }
    }

    fn track_backdrop_cleanliness(
        &mut self,
        capture: &mut DesktopCapture,
        fs_detector: &FullscreenDetector,
        cap: CaptureUpdate,
    ) {
        if !(cap.has_frame && cap.bar_updated) {
            return;
        }
        if fs_detector.has_background_fullscreen_excluding(0) {
            self.dirty_from_bg_fullscreen = true;
        } else {
            self.dirty_from_bg_fullscreen = false;
            if self.last_clean_snap.elapsed() >= Duration::from_millis(300) {
                capture.snapshot_clean_backdrop();
                self.last_clean_snap = Instant::now();
            }
        }
    }

    fn finish_uncloak_if_ready(&mut self, glass_hwnd: HWND, ui_hwnd: HWND, freshly_rendered: bool) {
        let Some(started) = self.awaiting_uncloak_since else {
            return;
        };
        if !freshly_rendered && started.elapsed() < Duration::from_millis(160) {
            return;
        }
        if freshly_rendered {
            let _ = unsafe { DwmFlush() };
        }
        if !has_topmost_style(ui_hwnd) {
            fullscreen::request_zorder_sync();
        } else if !has_topmost_style(glass_hwnd) || !is_below_ui(ui_hwnd, glass_hwnd) {
            apply_glass_fullscreen_zorder(glass_hwnd, ui_hwnd, false);
        }
        self.awaiting_uncloak_since = None;
        fullscreen::finish_pending_uncloak();
        self.last_z_check = Instant::now();
        log::debug!(
            "Uncloaked bar after {}ms (fresh_frame={})",
            started.elapsed().as_millis(),
            freshly_rendered
        );
    }
}

fn run_glass_loop(ui_hwnd: HWND, geom: ResolvedGeometry, layout: BarLayout) -> anyhow::Result<()> {
    let glass_rect = geom.glass_phys;
    let bar_rect = geom.bar_phys;
    let glass_hwnd = create_glass_window(glass_rect, ui_hwnd)?;
    fullscreen::register_glass_hwnd(glass_hwnd.0 as isize);
    latency::install();
    latency::set_hwnd(glass_hwnd);

    let mut renderer = D3DGlassRenderer::new(
        glass_hwnd,
        glass_rect.width() as u32,
        glass_rect.height() as u32,
        glass_rect,
    )?;

    let mut menu_plate = GlassPlate::new();
    if let Err(err) = menu_plate.precreate(&renderer) {
        log::warn!("glass menu plate precreate failed: {err:#}");
    }

    let mut click_fx = match fx::ClickFxEngine::new(&renderer.device, &renderer.context) {
        Ok(engine) => Some(engine),
        Err(err) => {
            log::warn!("click FX engine init failed (continuing without click FX): {err:#}");
            None
        }
    };
    let fx_space = fx::FxSpace {
        bar_offset_px: [
            (bar_rect.left - glass_rect.left) as f32,
            (bar_rect.top - glass_rect.top) as f32,
        ],
        win_size_px: [glass_rect.width() as f32, glass_rect.height() as f32],
        dpi_scale: geom.scale_factor,
    };

    let capture_pad_phys = (36.0 * geom.scale_factor).round().max(36.0) as i32;
    let mut capture = DesktopCapture::new(
        renderer.device.clone(),
        renderer.context.clone(),
        renderer.output.clone(),
        glass_rect,
        capture_pad_phys,
    )?;
    let cap_rect = capture.capture_phys();

    let mut blur = DualKawaseBlur::new(
        renderer.device.clone(),
        renderer.context.clone(),
        cap_rect.width() as u32,
        cap_rect.height() as u32,
        capture.tex_format(),
    )?;

    let mut last_theme = bridge::current_theme();

    let mut params_watcher = ParamsWatcher::new("glass_params.toml");
    let mut cb = build_glass_cb(
        glass_rect,
        bar_rect,
        cap_rect,
        &layout,
        geom.scale_factor,
        params_watcher.params(),
    );

    let fs_detector = FullscreenDetector::new();
    let mut yield_ctrl = GlassYieldController::new();
    if capture.is_wgc() {
        log::info!(
            "[wgc] adapter_vram={} MiB",
            renderer.dedicated_vram_bytes / (1024 * 1024),
        );
    }
    let mut rendered_initial = false;
    let mut rendered_backdrop = false;
    let mut session_sync = SessionDesktopSync::default();
    let mut last_fallback_log = Instant::now() - Duration::from_secs(2);
    const IDLE_WGC_WAIT_MS: u32 = 100;
    use crate::taskbar::menu::diag;

    loop {
        diag::glass_heartbeat(diag::GLASS_PHASE_LOOP);
        if !yield_ctrl.pump_messages(glass_hwnd, ui_hwnd) {
            break;
        }

        if session_sync.sync(
            &fs_detector,
            &mut capture,
            &renderer,
            &mut blur,
            &mut cb,
            params_watcher.params(),
            geom.scale_factor,
            &mut yield_ctrl.resume_settle,
        ) {
            continue;
        }

        let was_fs_paused = yield_ctrl.was_paused;
        if yield_ctrl.sync_phase(
            glass_hwnd,
            ui_hwnd,
            &fs_detector,
            &mut capture,
            &renderer,
            &mut blur,
            &mut cb,
            params_watcher.params(),
            geom.scale_factor,
        ) {
            continue;
        }
        if was_fs_paused && capture.is_wgc() {
            capture.resume_wgc();
        }

        yield_ctrl.maintain_zorder(glass_hwnd, ui_hwnd);

        diag::glass_heartbeat(diag::GLASS_PHASE_PLATE);
        menu_plate.begin_frame(&renderer, &mut capture);
        let menu_fading = menu_plate.is_fading();
        let menu_active = menu_fading || menu_plate.needs_redraw();
        let fx_tick_now = Instant::now();
        let (fx_active, fx_clear) = click_fx
            .as_mut()
            .map(|engine| engine.update(fx_space, fx_tick_now))
            .unwrap_or((false, false));

        let one_frame_ms = renderer.refresh_period_ms();
        let half_frame_ms = renderer.half_frame_ms();
        let fast_poll = menu_active
            || fx_active
            || yield_ctrl.resume_settle.is_active(fx_tick_now)
            || yield_ctrl.is_awaiting_uncloak();
        capture.set_idle_wait(if fast_poll {
            half_frame_ms
        } else {
            IDLE_WGC_WAIT_MS
        });

        let params_changed = params_watcher.poll();
        let glass_shader_changed = renderer.poll_hot_reload();
        let blur_shader_changed = blur.poll_hot_reload();
        let fx_shader_changed = click_fx
            .as_mut()
            .is_some_and(|engine| engine.poll_hot_reload());
        let theme_kind = bridge::current_theme();
        let theme_changed = theme_kind != last_theme;
        if theme_changed {
            last_theme = theme_kind;
        }
        diag::glass_heartbeat(diag::GLASS_PHASE_CAPTURE);
        // State-driven event wait: only block on `[wgc_frame_event, menu_event, QS_ALLINPUT]`
        // when no swap chain owns VSync AND nothing is already ready to render. Whenever any
        // render producer has ready work (menu hover/overlay update, theme/param/shader change,
        // click FX clear, or initial backdrop), poll capture non-blockingly (`timeout = 0`) and
        // render immediately without sleeping behind a capture wait.
        let pre_cap_clock = select_frame_clock(menu_plate.can_pace_vsync(&capture), fx_active);
        let bar_immediate_render = !rendered_initial
            || (capture.has_frame()
                && (fx_active
                    || fx_clear
                    || !rendered_backdrop
                    || params_changed
                    || theme_changed
                    || glass_shader_changed
                    || blur_shader_changed
                    || fx_shader_changed));
        let has_immediate_render = menu_plate.has_ready_render(&capture) || bar_immediate_render;
        let cap_timeout = select_capture_wait_ms(
            pre_cap_clock,
            has_immediate_render,
            fast_poll,
            half_frame_ms,
            one_frame_ms,
        );
        // In `BarVsync` with an active WGC frame, no visible menu plate, and no post-fullscreen
        // settle active, `should_render` is already guaranteed `true` by `fx_active && has_frame`.
        // Skip the pre-wait `capture.update(0)` poll so WGC is drained exactly once per frame
        // inside `capture.refresh_latest()` right after `wait_for_frame` (freshest backdrop and
        // zero duplicate `Direct3D11CaptureFrame::Close()` sync stalls).
        let defer_wgc_capture = should_defer_pre_wait_capture(
            pre_cap_clock,
            capture.is_wgc(),
            capture.has_frame(),
            menu_plate.visible(),
            yield_ctrl.resume_settle.is_active(fx_tick_now),
        );
        let cap = if defer_wgc_capture {
            capture::CaptureUpdate {
                has_frame: true,
                bar_updated: false,
                plate_updated: false,
                available: true,
            }
        } else {
            capture.update(cap_timeout)
        };

        // If the desktop entered fullscreen during `AcquireNextFrame`, drop this frame
        // immediately without rendering. During active popup motion or tab click FX, skip the
        // synchronous `SHQueryUserNotificationState` RPC (`8-10ms`) and `EnumWindows` backdrop
        // cleanliness scans, relying on the <1ms `fullscreen-watch` WinEventHook atomic state.
        let animating_glass = menu_plate.is_animating() || fx_active;
        if fullscreen::is_fullscreen_hidden()
            || (!animating_glass
                && cap.any_updated()
                && fullscreen::sync_with_detector(&fs_detector))
        {
            if fullscreen::is_fullscreen_hidden() {
                if menu_plate.visible() {
                    diag::trace("glass", || "fullscreen hid menu plate");
                }
                bridge::publish_close();
                menu_plate.conceal(&renderer, &mut capture);
            }
            continue;
        }

        let (suppress_render, force_settled_render) = yield_ctrl
            .resume_settle
            .step(Instant::now(), cap.bar_updated && cap.has_frame);

        if suppress_render || force_settled_render {
            // Keep forcing full bar copies across the settle window and into the first
            // post-settle frame so transitional LogonUI/fullscreen frames can never linger
            // when DWM reports partial dirty regions on the real desktop frame.
            capture.invalidate_backdrop_cache();
        }

        if !suppress_render && !animating_glass {
            yield_ctrl.track_backdrop_cleanliness(&mut capture, &fs_detector, cap);
        }

        // Re-evaluate after `capture.update()` so if a fresh WGC frame just populated
        // `plate_sources`, the menu plate takes over VSync on this very frame.
        let frame_clock = select_frame_clock(menu_plate.can_pace_vsync(&capture), fx_active);

        let run_blur = cap.has_frame
            && (cap.bar_updated
                || !rendered_backdrop
                || force_settled_render
                || params_changed
                || blur_shader_changed
                || theme_changed);
        // Never overwrite an already-rendered glass frame with an empty `has_capture = 0` frame
        // while `DuplicateOutput` is re-acquiring its first post-fullscreen desktop frame, and
        // hold rendering during the brief post-fullscreen settle window.
        let should_render = !suppress_render
            && (cap.bar_updated
                || force_settled_render
                || ((params_changed
                    || glass_shader_changed
                    || blur_shader_changed
                    || fx_shader_changed
                    || theme_changed
                    || fx_active
                    || fx_clear
                    || !rendered_backdrop)
                    && cap.has_frame)
                || !rendered_initial)
            && (cap.has_frame || !rendered_initial);

        let mut freshly_rendered = false;
        let mut plate_refreshed = false;
        let mut bar_present_status: Option<PresentStatus> = None;
        if should_render {
            diag::glass_heartbeat(diag::GLASS_PHASE_BACKDROP);
            let wait_started = Instant::now();
            // When `GlassPlate` owns VSync (`PlateVsync`), keep the bar swap chain check
            // non-blocking with `Present(0, 0)` so the loop locks to one VSync clock.
            // When the bar owns VSync (`BarVsync`), pair `wait_for_frame` with `Present(1, 0)`
            // so click FX locks cleanly to hardware VBlank in every WGC mode (`Live`/`Yield`).
            let bar_wait_timeout = match frame_clock {
                FrameClock::PlateVsync => 0,
                FrameClock::BarVsync | FrameClock::EventDriven => renderer.frame_wait_timeout_ms(),
            };
            let bar_sync_interval = match frame_clock {
                FrameClock::BarVsync => 1,
                FrameClock::PlateVsync | FrameClock::EventDriven => 0,
            };
            let present_ready = renderer.wait_for_frame(bar_wait_timeout);
            if latency::enabled() {
                latency::record_present_wait(wait_started.elapsed(), present_ready);
            }
            if present_ready {
                let (refreshed_bar, refreshed_plate) = capture.refresh_latest();
                plate_refreshed = refreshed_plate;
                // Re-query `capture.has_frame()` after `refresh_latest()` so if WGC's very
                // first frame arrived during `wait_for_frame`, it is blurred and presented
                // immediately instead of being dropped behind a stale `cap.has_frame == false`.
                let has_frame = capture.has_frame();
                let run_blur_now = has_frame && (run_blur || refreshed_bar || !rendered_backdrop);
                let src = has_frame.then(|| (capture.tex(), capture.srv(), capture.tex_format()));
                let fx_now = Instant::now();
                let fx_pass = click_fx.as_mut().map(|engine| (engine, fx_space, fx_now));
                if let Some(status) = render_backdrop_pass(
                    &renderer,
                    &mut blur,
                    &mut cb,
                    params_watcher.params(),
                    geom.scale_factor,
                    theme_kind,
                    run_blur_now,
                    src,
                    true,
                    bar_sync_interval,
                    fx_pass,
                ) {
                    bar_present_status = Some(status);
                    capture.note_glass_present();
                    rendered_initial = true;
                    if has_frame {
                        rendered_backdrop = true;
                    }
                    freshly_rendered = has_frame;
                }
            }
        } else if !cap.available && !menu_fading && !fx_active {
            latency::record_unavailable_sleep();
            std::thread::sleep(Duration::from_millis(one_frame_ms as u64));
        }

        let plate_backdrop_updated = cap.plate_updated || plate_refreshed;
        let mut plate_present_status: Option<PresentStatus> = None;
        if menu_fading || plate_backdrop_updated || menu_plate.needs_redraw() {
            diag::glass_heartbeat(diag::GLASS_PHASE_PLATE);
            plate_present_status =
                menu_plate.draw(&renderer, &capture, &cb, plate_backdrop_updated);
            if plate_present_status.is_some() {
                capture.note_plate_present();
            }
        }

        // State-driven VBlank fallback (symmetric across `BarVsync` and `PlateVsync`):
        // triggers only when DXGI explicitly reports `DXGI_STATUS_OCCLUDED`, the pacing
        // swap chain lacks a valid waitable handle, or `BarVsync` could not render this tick
        // (e.g. during post-fullscreen settle). Never uses `DwmFlush()` or guessed thresholds.
        let needs_vblank_fallback = match frame_clock {
            FrameClock::BarVsync => {
                !should_render
                    || bar_present_status == Some(PresentStatus::Occluded)
                    || renderer.waitable_obj.is_invalid()
            }
            FrameClock::PlateVsync => {
                plate_present_status == Some(PresentStatus::Occluded)
                    || !menu_plate.has_waitable_object()
            }
            FrameClock::EventDriven => false,
        };
        if needs_vblank_fallback {
            renderer.wait_vblank_fallback();
            if last_fallback_log.elapsed() >= Duration::from_secs(1) {
                last_fallback_log = Instant::now();
                log::debug!(
                    "[glass] vblank fallback clock={frame_clock:?} bar_status={bar_present_status:?} plate_status={plate_present_status:?}"
                );
            }
        }

        latency::maybe_log();

        yield_ctrl.finish_uncloak_if_ready(glass_hwnd, ui_hwnd, freshly_rendered);
    }

    window::unregister_session_notification(glass_hwnd);
    Ok(())
}

/// Explicit single VSync owner for each iteration of `run_glass_loop`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameClock {
    /// Menu/preview plate is actively animating with ready GPU/backdrop resources:
    /// `GlassPlate` paces VSync via `Present(1, 0)`; bar stays non-blocking `Present(0, 0)`.
    PlateVsync,
    /// Bar click FX is animating without the plate owning VSync:
    /// `D3DGlassRenderer` paces VSync directly via `Present(1, 0)` across all WGC modes.
    BarVsync,
    /// Passive backdrop tracking: capture frame events / idle waits drive cadence, and
    /// the bar presents with `Present(0, 0)` for minimal backdrop lag.
    EventDriven,
}

fn select_frame_clock(plate_can_pace_vsync: bool, fx_active: bool) -> FrameClock {
    if plate_can_pace_vsync {
        FrameClock::PlateVsync
    } else if fx_active {
        FrameClock::BarVsync
    } else {
        FrameClock::EventDriven
    }
}

fn select_capture_wait_ms(
    clock: FrameClock,
    has_immediate_render: bool,
    fast_poll: bool,
    half_frame_ms: u32,
    one_frame_ms: u32,
) -> u32 {
    if clock != FrameClock::EventDriven || has_immediate_render {
        0
    } else if fast_poll {
        half_frame_ms
    } else {
        one_frame_ms
    }
}

/// Returns `true` when `capture.update(0)` before `wait_for_frame` is redundant because
/// `BarVsync` already guarantees a bar render and `capture.refresh_latest()` will perform
/// the single per-frame WGC drain right after `wait_for_frame`.
fn should_defer_pre_wait_capture(
    clock: FrameClock,
    is_wgc: bool,
    has_frame: bool,
    plate_visible: bool,
    resume_settle_active: bool,
) -> bool {
    clock == FrameClock::BarVsync && is_wgc && has_frame && !plate_visible && !resume_settle_active
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_clock_selects_single_vsync_owner_across_all_states() {
        assert_eq!(select_frame_clock(false, false), FrameClock::EventDriven);
        assert_eq!(select_frame_clock(false, true), FrameClock::BarVsync);
        assert_eq!(select_frame_clock(true, false), FrameClock::PlateVsync);
        // Overlapping menu animation + tab click FX keeps `GlassPlate` as sole VSync clock.
        assert_eq!(select_frame_clock(true, true), FrameClock::PlateVsync);
    }

    #[test]
    fn capture_wait_never_blocks_when_render_work_is_ready() {
        // Any VSync-owned animation polls non-blockingly.
        assert_eq!(select_capture_wait_ms(FrameClock::PlateVsync, false, true, 8, 16), 0);
        assert_eq!(select_capture_wait_ms(FrameClock::BarVsync, false, true, 8, 16), 0);
        // Any ready render work in EventDriven mode (e.g. menu hover overlay, theme/param update)
        // must draw immediately with 0ms capture sleep instead of waiting for a new desktop frame.
        assert_eq!(select_capture_wait_ms(FrameClock::EventDriven, true, true, 8, 16), 0);
        assert_eq!(select_capture_wait_ms(FrameClock::EventDriven, true, false, 8, 16), 0);
        // Only genuinely idle states block-wait on `[wgc_frame_event, menu_event, QS_ALLINPUT]`.
        assert_eq!(select_capture_wait_ms(FrameClock::EventDriven, false, true, 8, 16), 8);
        assert_eq!(select_capture_wait_ms(FrameClock::EventDriven, false, false, 8, 16), 16);
    }

    #[test]
    fn bar_vsync_defers_pre_wait_wgc_poll_only_when_safe() {
        // Standalone WGC click FX with a ready backdrop defers to the single post-wait refresh.
        assert!(should_defer_pre_wait_capture(
            FrameClock::BarVsync,
            true,
            true,
            false,
            false
        ));
        // Any non-BarVsync clock, DDA backend, missing initial frame, visible plate, or active
        // post-fullscreen settle must still run `capture.update()` before `wait_for_frame`.
        assert!(!should_defer_pre_wait_capture(
            FrameClock::EventDriven,
            true,
            true,
            false,
            false
        ));
        assert!(!should_defer_pre_wait_capture(
            FrameClock::PlateVsync,
            true,
            true,
            false,
            false
        ));
        assert!(!should_defer_pre_wait_capture(
            FrameClock::BarVsync,
            false,
            true,
            false,
            false
        ));
        assert!(!should_defer_pre_wait_capture(
            FrameClock::BarVsync,
            true,
            false,
            false,
            false
        ));
        assert!(!should_defer_pre_wait_capture(
            FrameClock::BarVsync,
            true,
            true,
            true,
            false
        ));
        assert!(!should_defer_pre_wait_capture(
            FrameClock::BarVsync,
            true,
            true,
            false,
            true
        ));
    }

    #[test]
    fn resume_settle_gate_suppresses_teardown_frames_then_flushes_once() {
        let t0 = Instant::now();
        let mut gate = ResumeSettleGate::default();
        assert_eq!(gate.step(t0, true), (false, false));

        gate.arm(t0, Duration::from_millis(120));
        assert!(gate.is_active(t0 + Duration::from_millis(10)));
        // Teardown black frame at 10ms is absorbed without rendering.
        assert_eq!(
            gate.step(t0 + Duration::from_millis(10), true),
            (true, false)
        );
        // Clean desktop frame at 50ms updates backdrop_sharp but waits for settle end.
        assert_eq!(
            gate.step(t0 + Duration::from_millis(50), true),
            (true, false)
        );
        // Once settled at 120ms, even with no brand-new frame, forces one clean render.
        assert_eq!(
            gate.step(t0 + Duration::from_millis(120), false),
            (false, true)
        );
        assert!(!gate.is_active(t0 + Duration::from_millis(120)));
        // Subsequent ticks behave normally.
        assert_eq!(
            gate.step(t0 + Duration::from_millis(140), false),
            (false, false)
        );

        // If zero frames arrived during the settle window, no redundant render is forced.
        gate.arm(t0, Duration::from_millis(120));
        assert_eq!(
            gate.step(t0 + Duration::from_millis(60), false),
            (true, false)
        );
        assert_eq!(
            gate.step(t0 + Duration::from_millis(120), false),
            (false, false)
        );
    }
}

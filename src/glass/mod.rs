pub(crate) mod anim;
mod blur;
pub(crate) mod bridge;
mod capture;
pub(crate) mod control;
mod d3d;
pub mod fx;
mod latency;
mod lifecycle;
mod pacing;
pub mod params;
mod plate;
pub(crate) mod settings_plate;
pub(crate) mod shaders;
mod timing;
mod window;

use std::time::{Duration, Instant};

use windows::Win32::{
    Foundation::HWND,
    Graphics::{
        Direct3D11::{ID3D11ShaderResourceView, ID3D11Texture2D},
        Dwm::DwmFlush,
        Dxgi::Common::DXGI_FORMAT,
    },
};

use crate::{
    glass::{
        blur::DualKawaseBlur,
        capture::DesktopCapture,
        d3d::{D3DGlassRenderer, GlassParamsCb, PresentStatus},
        lifecycle::{GlassYieldController, SessionDesktopSync},
        pacing::{
            FrameClock, select_capture_wait_ms, select_frame_clock, should_defer_pre_wait_capture,
        },
        params::{GlassParams, GlassStyle, ParamsWatcher},
        plate::GlassPlate,
        settings_plate::SettingsGlass,
        window::create_glass_window,
    },
    layout::{BarLayout, PhysRect, ResolvedGeometry},
    taskbar::fullscreen::{self, FullscreenDetector},
};

pub fn spawn_glass_thread(ui_hwnd_raw: isize, geom: ResolvedGeometry, layout: BarLayout) {
    std::thread::Builder::new()
        .name("liquid-glass-render".into())
        .spawn(move || {
            let ui_hwnd = HWND(ui_hwnd_raw as *mut core::ffi::c_void);
            match run_glass_loop(ui_hwnd, geom, layout) {
                Ok(()) => {
                    crate::diag::trace("glass", || "glass loop exited cleanly")
                }
                Err(err) => {
                    crate::diag::trace("glass", || {
                        format!("glass loop error: {err:?}")
                    });
                    log::error!("Glass thread error: {err:?}");
                }
            }
        })
        .expect("Failed to spawn glass render thread");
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
    let ov = p.resolve_bar_override(theme_kind);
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
    let ov = params.resolve_bar_override(theme_kind);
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
            let pill_cx = cb.win_size[0] * 0.5 + cb.center_offset[0];
            let pill_cy = cb.win_size[1] * 0.5 + cb.center_offset[1];
            let pill_rect_px = [
                pill_cx - cb.half_size[0],
                pill_cy - cb.half_size[1],
                pill_cx + cb.half_size[0],
                pill_cy + cb.half_size[1],
            ];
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
                pill_rect_px,
                pill_corner_r_px: cb.corner_radius,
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
pub(self) fn present_clean_backdrop(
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
    let mut sub_plate = GlassPlate::new_sub();
    if let Err(err) = sub_plate.precreate(&renderer) {
        log::warn!("glass submenu plate precreate failed: {err:#}");
    }
    let mut settings_glass = SettingsGlass::new();
    if let Err(err) = settings_glass.precreate(&renderer) {
        log::warn!("settings glass pipeline precreate failed: {err:#}");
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
        geom.ui_phys,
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
    let full_bar_w_phys = bar_rect.width() as f32;
    let mut last_bar_w_phys = bridge::current_bar_width_phys(full_bar_w_phys);
    let mut bar_width_anim_until: Option<Instant> = None;

    let mut params_watcher = ParamsWatcher::new(crate::paths::glass_params_path());
    let mut cb = build_glass_cb(
        glass_rect,
        bar_rect,
        cap_rect,
        &layout,
        geom.scale_factor,
        params_watcher.params(),
    );
    cb.half_size[0] = last_bar_w_phys * 0.5;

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
    use crate::diag;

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
        sub_plate.begin_frame(&renderer, &mut capture);
        settings_glass.begin_frame(&renderer);
        let menu_fading = menu_plate.is_fading() || sub_plate.is_fading();
        let menu_active = menu_fading
            || menu_plate.needs_redraw()
            || sub_plate.needs_redraw()
            || settings_glass.needs_redraw();
        let fx_tick_now = Instant::now();
        let (fx_active, fx_clear) = click_fx
            .as_mut()
            .map(|engine| engine.update(fx_space, fx_tick_now))
            .unwrap_or((false, false));

        let one_frame_ms = renderer.refresh_period_ms();
        let half_frame_ms = renderer.half_frame_ms();
        let fast_poll = menu_active
            || fx_active
            || bar_width_anim_until.is_some_and(|until| fx_tick_now < until)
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
        let controls_shader_changed = settings_glass.poll_hot_reload(&renderer);
        let theme_kind = bridge::current_theme();
        let theme_changed = theme_kind != last_theme;
        if theme_changed {
            last_theme = theme_kind;
        }
        let target_bar_w_phys = bridge::current_bar_width_phys(full_bar_w_phys);
        let bar_width_changed = (target_bar_w_phys - last_bar_w_phys).abs() > 0.25;
        if bar_width_changed {
            last_bar_w_phys = target_bar_w_phys;
            cb.half_size[0] = target_bar_w_phys * 0.5;
            bar_width_anim_until = Some(Instant::now() + Duration::from_millis(250));
        }
        diag::glass_heartbeat(diag::GLASS_PHASE_CAPTURE);
        // State-driven event wait: only block on `[wgc_frame_event, menu_event, QS_ALLINPUT]`
        // when no swap chain owns VSync AND nothing is already ready to render. Whenever any
        // render producer has ready work (menu hover/overlay update, theme/param/shader change,
        // click FX clear, or initial backdrop), poll capture non-blockingly (`timeout = 0`) and
        // render immediately without sleeping behind a capture wait.
        let pre_cap_clock = select_frame_clock(
            menu_plate.can_pace_vsync(&capture)
                || sub_plate.can_pace_vsync(&capture)
                || settings_glass.can_pace_vsync(),
            fx_active,
        );
        let bar_immediate_render = !rendered_initial
            || (capture.has_frame()
                && (fx_active
                    || fx_clear
                    || !rendered_backdrop
                    || params_changed
                    || theme_changed
                    || bar_width_changed
                    || glass_shader_changed
                    || blur_shader_changed
                    || fx_shader_changed));
        let has_immediate_render = menu_plate.has_ready_render(&capture)
            || sub_plate.has_ready_render(&capture)
            || settings_glass.has_ready_render()
            || bar_immediate_render;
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
            menu_plate.visible() || sub_plate.visible() || settings_glass.visible(),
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
        let animating_glass = menu_plate.is_animating()
            || sub_plate.is_animating()
            || settings_glass.is_animating()
            || bar_width_changed
            || bar_width_anim_until.is_some_and(|until| Instant::now() < until)
            || fx_active;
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
                bridge::publish_close_if_gen_in(
                    bridge::PlateSlot::Secondary,
                    bridge::snapshot_for(bridge::PlateSlot::Secondary).generation,
                );
                menu_plate.conceal(&renderer, &mut capture);
                sub_plate.conceal(&renderer, &mut capture);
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
        // Snapshot waitable availability BEFORE `draw()` mutates `is_animating()` on the
        // final frame of a transition so completing an animation never fires a redundant
        // 16.67ms `wait_vblank_fallback()` stall.
        let plate_had_waitable = (menu_plate.can_pace_vsync(&capture)
            && menu_plate.has_waitable_object())
            || (sub_plate.can_pace_vsync(&capture) && sub_plate.has_waitable_object())
            || (settings_glass.can_pace_vsync() && settings_glass.has_waitable_object());
        let frame_clock = select_frame_clock(
            menu_plate.can_pace_vsync(&capture)
                || sub_plate.can_pace_vsync(&capture)
                || settings_glass.can_pace_vsync(),
            fx_active,
        );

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
                    || bar_width_changed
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
                // Only re-drain WGC after `wait_for_frame` when we actually could have
                // waited (`bar_wait_timeout > 0`). In `PlateVsync` (`bar_wait_timeout == 0`),
                // `capture.update(0)` just drained WGC microseconds earlier; skipping the
                // duplicate drain avoids redundant `Direct3D11CaptureFrame::Close()` syncs.
                let (refreshed_bar, refreshed_plate) = if bar_wait_timeout > 0 {
                    capture.refresh_latest()
                } else {
                    (false, false)
                };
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
                    let first_backdrop = !rendered_backdrop && has_frame;
                    if has_frame {
                        rendered_backdrop = true;
                    }
                    if first_backdrop {
                        unsafe {
                            let _ = windows::Win32::Graphics::Dwm::DwmFlush();
                        }
                        fullscreen::mark_startup_glass_ready();
                    }
                    freshly_rendered = has_frame;
                }
            }
        } else if !cap.available && !menu_fading && !fx_active {
            latency::record_unavailable_sleep();
            std::thread::sleep(Duration::from_millis(one_frame_ms as u64));
        }

        let plate_backdrop_updated = cap.plate_updated || plate_refreshed;
        let plate_style_updated = (params_changed || theme_changed) && menu_plate.visible();
        let sub_style_updated = (params_changed || theme_changed) && sub_plate.visible();
        let settings_style_updated =
            (theme_changed || controls_shader_changed) && settings_glass.visible();
        let mut plate_present_status: Option<PresentStatus> = None;
        if menu_plate.is_fading()
            || plate_backdrop_updated
            || plate_style_updated
            || menu_plate.needs_redraw()
        {
            diag::glass_heartbeat(diag::GLASS_PHASE_PLATE);
            plate_present_status = menu_plate.draw(
                &renderer,
                &capture,
                &cb,
                params_watcher.params(),
                theme_kind,
                plate_backdrop_updated,
            );
            if plate_present_status.is_some() {
                capture.note_plate_present();
            }
        }
        let mut sub_present_status: Option<PresentStatus> = None;
        if sub_plate.is_fading()
            || plate_backdrop_updated
            || sub_style_updated
            || sub_plate.needs_redraw()
        {
            sub_present_status = sub_plate.draw(
                &renderer,
                &capture,
                &cb,
                params_watcher.params(),
                theme_kind,
                plate_backdrop_updated,
            );
            if sub_present_status.is_some() {
                capture.note_plate_present();
            }
        }
        let mut settings_present_status: Option<PresentStatus> = None;
        if settings_glass.visible()
            && (settings_style_updated || settings_glass.needs_redraw())
        {
            let popup_presented = plate_present_status == Some(PresentStatus::Presented)
                || sub_present_status == Some(PresentStatus::Presented);
            settings_present_status =
                settings_glass.draw(&renderer, theme_kind, !popup_presented);
        }

        // State-driven VBlank fallback (symmetric across `BarVsync` and `PlateVsync`):
        // triggers only when DXGI explicitly reports `DXGI_STATUS_OCCLUDED`, the pacing
        // swap chain lacks a valid waitable handle, or `BarVsync` could not render this tick
        // (e.g. during post-fullscreen settle). Never uses `DwmFlush()` or guessed thresholds.
        let any_plate_presented = plate_present_status == Some(PresentStatus::Presented)
            || sub_present_status == Some(PresentStatus::Presented)
            || settings_present_status == Some(PresentStatus::Presented);
        let needs_vblank_fallback = match frame_clock {
            FrameClock::BarVsync => {
                !should_render
                    || bar_present_status == Some(PresentStatus::Occluded)
                    || renderer.waitable_obj.is_invalid()
            }
            FrameClock::PlateVsync => !any_plate_presented || !plate_had_waitable,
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

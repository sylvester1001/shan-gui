mod blur;
mod capture;
mod d3d;
mod params;
mod window;

use std::time::{Duration, Instant};

use windows::Win32::{
    Foundation::HWND,
    Graphics::Dwm::DwmFlush,
    System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL},
    UI::WindowsAndMessaging::{
        DispatchMessageW, GW_HWNDNEXT, GWL_EXSTYLE, GetWindow, GetWindowLongPtrW, HWND_BOTTOM,
        HWND_NOTOPMOST, HWND_TOPMOST, IsWindow, MSG, MWMO_INPUTAVAILABLE,
        MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_ALLINPUT, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, TranslateMessage, WM_QUIT, WS_EX_TOPMOST,
    },
};

use crate::{
    glass::{
        blur::DualKawaseBlur,
        capture::DesktopCapture,
        d3d::{D3DGlassRenderer, GlassParamsCb},
        params::{GlassParams, GlassStyle, ParamsWatcher},
        window::create_glass_window,
    },
    layout::{BarLayout, ResolvedGeometry},
};

pub fn spawn_glass_thread(ui_hwnd_raw: isize, geom: ResolvedGeometry, layout: BarLayout) {
    std::thread::Builder::new()
        .name("liquid-glass-render".into())
        .spawn(move || {
            let ui_hwnd = HWND(ui_hwnd_raw as *mut core::ffi::c_void);
            if let Err(err) = run_glass_loop(ui_hwnd, geom, layout) {
                log::error!("Glass thread error: {err:?}");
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

fn has_topmost_style(hwnd: HWND) -> bool {
    let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    (ex & WS_EX_TOPMOST.0) != 0
}

fn update_glass_cb(cb: &mut GlassParamsCb, p: &GlassParams, scale: f32, has_capture: bool) {
    cb.has_capture = if has_capture { 1.0 } else { 0.0 };
    cb.debug_view = p.debug_view;
    cb.bezel = p.bezel * scale;
    cb.bezel_height = p.bezel_height * scale;
    cb.ior = p.ior;
    cb.thickness = p.thickness * scale;
    cb.lens_sign = p.lens_sign;
    cb.ca = p.ca;
    cb.sharp_mix = p.sharp_mix;
    cb.saturation = p.saturation;
    cb.brightness = p.brightness;
    cb.tint = p.tint;
    cb.light_dir = p.light_dir;
    cb.rim_width = p.rim_width * scale;
    cb.spec_power = p.spec_power;
    cb.rim_intensity = p.rim_intensity;
    cb.inner_glow = p.inner_glow;
    cb.shadow_sigma = p.shadow_sigma * scale;
    cb.shadow_alpha = p.shadow_alpha;
    cb.shadow_offset_y = p.shadow_offset_y * scale;
    cb.dpi_scale = scale;
    cb.sheen_alpha = p.sheen_alpha;
    cb.corner_power = p.corner_power;
    cb.style_clear = if p.glass_style == GlassStyle::Clear {
        1.0
    } else {
        0.0
    };
}

fn apply_glass_fullscreen_zorder(glass_hwnd: HWND, ui_hwnd: HWND, yield_to_fs: bool) {
    unsafe {
        if yield_to_fs {
            let _ = SetWindowPos(
                glass_hwnd,
                Some(HWND_NOTOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            let anchor = if !has_topmost_style(ui_hwnd) {
                ui_hwnd
            } else {
                HWND_BOTTOM
            };
            let _ = SetWindowPos(
                glass_hwnd,
                Some(anchor),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        } else {
            // Re-grant `WS_EX_TOPMOST` explicitly before anchoring under `ui_hwnd`: in Win32,
            // inserting a non-topmost HWND after the bottom-most topmost HWND leaves it
            // non-topmost, allowing normal Alt+Tab windows to slip above `glass_hwnd`.
            if !has_topmost_style(glass_hwnd) {
                let _ = SetWindowPos(
                    glass_hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
            if has_topmost_style(ui_hwnd) {
                let _ = SetWindowPos(
                    glass_hwnd,
                    Some(ui_hwnd),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            } else {
                crate::taskbar::fullscreen::request_zorder_sync();
            }
        }
    }
}

fn run_glass_loop(ui_hwnd: HWND, geom: ResolvedGeometry, layout: BarLayout) -> anyhow::Result<()> {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
    let glass_rect = geom.glass_phys;
    let bar_rect = geom.bar_phys;
    let glass_hwnd = create_glass_window(glass_rect, ui_hwnd)?;
    crate::taskbar::fullscreen::register_glass_hwnd(glass_hwnd.0 as isize);

    let mut renderer = D3DGlassRenderer::new(
        glass_hwnd,
        glass_rect.width() as u32,
        glass_rect.height() as u32,
    )?;

    let capture_pad_phys = (96.0 * geom.scale_factor).round().max(96.0) as i32;
    let mut capture = DesktopCapture::new(
        renderer.device.clone(),
        renderer.context.clone(),
        renderer.primary_output.clone(),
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

    let mut params_watcher = ParamsWatcher::new("glass_params.toml");

    let p_init = params_watcher.params();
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
        corner_radius: (layout.corner_radius * geom.scale_factor)
            .min(bar_rect.height() as f32 * 0.5),
        has_capture: 0.0,
        debug_view: p_init.debug_view,
        bezel: p_init.bezel * geom.scale_factor,
        bezel_height: p_init.bezel_height * geom.scale_factor,
        ior: p_init.ior,
        thickness: p_init.thickness * geom.scale_factor,
        lens_sign: p_init.lens_sign,
        ca: p_init.ca,
        sharp_mix: p_init.sharp_mix,
        saturation: p_init.saturation,
        brightness: p_init.brightness,
        tint: p_init.tint,
        light_dir: p_init.light_dir,
        rim_width: p_init.rim_width * geom.scale_factor,
        spec_power: p_init.spec_power,
        rim_intensity: p_init.rim_intensity,
        inner_glow: p_init.inner_glow,
        shadow_sigma: p_init.shadow_sigma * geom.scale_factor,
        shadow_alpha: p_init.shadow_alpha,
        shadow_offset_y: p_init.shadow_offset_y * geom.scale_factor,
        dpi_scale: geom.scale_factor,
        sheen_alpha: p_init.sheen_alpha,
        corner_power: p_init.corner_power,
        style_clear: if p_init.glass_style == GlassStyle::Clear { 1.0 } else { 0.0 },
        _pad: [0.0; 3],
    };

    let fs_detector = crate::taskbar::fullscreen::FullscreenDetector::new();
    let mut last_z_check = Instant::now();
    let mut last_clean_snap = Instant::now() - Duration::from_secs(1);
    let mut rendered_initial = false;
    let mut was_paused = false;
    let mut dirty_from_bg_fullscreen = false;
    let mut awaiting_uncloak_since: Option<Instant> = None;

    loop {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                return Ok(());
            }
            if msg.message == crate::taskbar::fullscreen::WM_APP_FULLSCREEN_SYNC {
                let yield_now = crate::taskbar::fullscreen::is_fullscreen_hidden();
                apply_glass_fullscreen_zorder(glass_hwnd, ui_hwnd, yield_now);
                continue;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        if !unsafe { IsWindow(Some(ui_hwnd)) }.as_bool() {
            break;
        }

        let paused = crate::taskbar::fullscreen::is_fullscreen_hidden();
        if paused && !was_paused {
            was_paused = true;
            awaiting_uncloak_since = None;
            apply_glass_fullscreen_zorder(glass_hwnd, ui_hwnd, true);
            let fg_raw = crate::taskbar::fullscreen::fullscreen_fg_raw();
            if dirty_from_bg_fullscreen
                && !crate::taskbar::fullscreen::is_exclusive_d3d()
                && !fs_detector.has_background_fullscreen_excluding(fg_raw)
            {
                // Behind the newly focused fullscreen app (`fg_raw`) sits the desktop rather
                // than another fullscreen app: restore the clean desktop glass behind `fg_raw`
                // so exiting F11 reveals it seamlessly at 0ms without flashing dark pixels.
                if let Some((clean_tex, clean_srv, clean_fmt)) = capture.clean_backdrop() {
                    let cur_params = params_watcher.params();
                    let blur_radius_phys = cur_params.blur_radius * geom.scale_factor;
                    if blur
                        .run(
                            clean_tex,
                            clean_srv,
                            clean_fmt,
                            &renderer.sampler_clamp,
                            &renderer.blend_state,
                            blur_radius_phys,
                        )
                        .is_ok()
                        && renderer.wait_for_frame(32)
                    {
                        update_glass_cb(&mut cb, cur_params, geom.scale_factor, true);
                        if renderer
                            .render_frame(&cb, Some(clean_srv), Some(blur.output_srv()))
                            .is_ok()
                        {
                            let _ = unsafe { DwmFlush() };
                        }
                    }
                }
                dirty_from_bg_fullscreen = false;
            }
            if crate::taskbar::fullscreen::is_exclusive_d3d() {
                capture.pause();
            }
            log::info!("Paused glass render & lowered Z-order for fullscreen");
        } else if !paused && was_paused {
            was_paused = false;
            if crate::taskbar::fullscreen::take_defer_uncloak() {
                awaiting_uncloak_since = Some(Instant::now());
                dirty_from_bg_fullscreen = true;
            } else {
                awaiting_uncloak_since = None;
            }
            apply_glass_fullscreen_zorder(glass_hwnd, ui_hwnd, false);
            last_z_check = Instant::now();
            log::info!("Restored glass Z-order after fullscreen");
        }
        if paused {
            unsafe {
                let _ = MsgWaitForMultipleObjectsEx(None, 200, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
            continue;
        }

        // Self-heal Z-order every 350ms: both `ui_hwnd` and `glass_hwnd` must hold
        // `WS_EX_TOPMOST` with `glass_hwnd` anchored directly beneath `ui_hwnd`.
        if awaiting_uncloak_since.is_none() && last_z_check.elapsed() >= Duration::from_millis(350) {
            last_z_check = Instant::now();
            if !has_topmost_style(ui_hwnd) {
                crate::taskbar::fullscreen::request_zorder_sync();
            } else if !has_topmost_style(glass_hwnd) || !is_below_ui(ui_hwnd, glass_hwnd) {
                apply_glass_fullscreen_zorder(glass_hwnd, ui_hwnd, false);
            }
        }

        let params_changed = params_watcher.poll();
        let glass_shader_changed = renderer.poll_hot_reload();
        let blur_shader_changed = blur.poll_hot_reload();
        let cap = capture.update(16);

        // If the desktop entered fullscreen during `AcquireNextFrame(16)`, drop this frame
        // immediately without rendering.
        if crate::taskbar::fullscreen::is_fullscreen_hidden()
            || (cap.updated && crate::taskbar::fullscreen::sync_with_detector(&fs_detector))
        {
            continue;
        }

        if cap.has_frame && cap.updated {
            if fs_detector.has_background_fullscreen_excluding(0) {
                dirty_from_bg_fullscreen = true;
            } else {
                dirty_from_bg_fullscreen = false;
                if last_clean_snap.elapsed() >= Duration::from_millis(300) {
                    capture.snapshot_clean_backdrop();
                    last_clean_snap = Instant::now();
                }
            }
        }

        if cap.has_frame && (cap.updated || params_changed || blur_shader_changed) {
            let blur_radius_phys = params_watcher.params().blur_radius * geom.scale_factor;
            if let Err(err) = blur.run(
                capture.tex(),
                capture.srv(),
                capture.tex_format(),
                &renderer.sampler_clamp,
                &renderer.blend_state,
                blur_radius_phys,
            ) {
                log::warn!("Dual Kawase blur failed: {err:?}");
            }
        }

        // Never overwrite an already-rendered glass frame with an empty `has_capture = 0` frame
        // while `DuplicateOutput` is re-acquiring its first post-fullscreen desktop frame.
        let should_render = (cap.updated
            || ((params_changed || glass_shader_changed || blur_shader_changed) && cap.has_frame)
            || !rendered_initial)
            && (cap.has_frame || !rendered_initial);

        let mut freshly_rendered = false;
        if should_render && renderer.wait_for_frame(32) {
            update_glass_cb(&mut cb, params_watcher.params(), geom.scale_factor, cap.has_frame);
            let sharp_srv = cap.has_frame.then(|| capture.srv());
            let blur_srv = cap.has_frame.then(|| blur.output_srv());

            match renderer.render_frame(&cb, sharp_srv, blur_srv) {
                Ok(()) => {
                    rendered_initial = true;
                    freshly_rendered = cap.has_frame;
                }
                Err(err) => {
                    log::warn!("render_frame failed: {err:?}");
                    std::thread::sleep(Duration::from_millis(16));
                }
            }
        } else if !cap.available {
            std::thread::sleep(Duration::from_millis(16));
        }

        if let Some(started) = awaiting_uncloak_since {
            if freshly_rendered || started.elapsed() >= Duration::from_millis(160) {
                if freshly_rendered {
                    let _ = unsafe { DwmFlush() };
                }
                // Guarantee `ui_hwnd` is TOPMOST and `glass_hwnd` sits beneath it before revealing.
                if !has_topmost_style(ui_hwnd) {
                    crate::taskbar::fullscreen::request_zorder_sync();
                } else if !has_topmost_style(glass_hwnd) || !is_below_ui(ui_hwnd, glass_hwnd) {
                    apply_glass_fullscreen_zorder(glass_hwnd, ui_hwnd, false);
                }
                awaiting_uncloak_since = None;
                crate::taskbar::fullscreen::set_bar_cloaked(false);
                last_z_check = Instant::now();
                log::info!(
                    "Uncloaked bar after {}ms (fresh_frame={})",
                    started.elapsed().as_millis(),
                    freshly_rendered
                );
            }
        }
    }

    Ok(())
}

mod blur;
mod capture;
mod d3d;
mod params;
mod window;

use std::time::{Duration, Instant};

use windows::Win32::{
    Foundation::HWND,
    System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL},
    UI::WindowsAndMessaging::{
        DispatchMessageW, GW_HWNDNEXT, GetWindow, IsWindow, MSG, PM_REMOVE, PeekMessageW,
        SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, ShowWindow,
        TranslateMessage, WM_QUIT,
    },
};

use crate::{
    glass::{
        blur::DualKawaseBlur,
        capture::DesktopCapture,
        d3d::{D3DGlassRenderer, GlassParamsCb},
        params::{GlassStyle, ParamsWatcher},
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

fn run_glass_loop(ui_hwnd: HWND, geom: ResolvedGeometry, layout: BarLayout) -> anyhow::Result<()> {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
    let glass_rect = geom.glass_phys;
    let bar_rect = geom.bar_phys;
    let glass_hwnd = create_glass_window(glass_rect, ui_hwnd)?;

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

    let mut last_z_check = Instant::now();
    let mut rendered_initial = false;
    let mut was_paused = false;

    loop {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                return Ok(());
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
            unsafe {
                let _ = ShowWindow(glass_hwnd, SW_HIDE);
            }
            capture.pause();
            log::info!("Paused glass capture & hid glass window for fullscreen");
        } else if !paused && was_paused {
            was_paused = false;
            rendered_initial = false;
            unsafe {
                let _ = ShowWindow(glass_hwnd, SW_SHOWNA);
                let _ = SetWindowPos(
                    glass_hwnd,
                    Some(ui_hwnd),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
            log::info!("Resumed glass capture & restored glass window after fullscreen");
        }
        if paused {
            std::thread::sleep(Duration::from_millis(80));
            continue;
        }

        // Re-assert Z-order once per second: glass_hwnd must remain beneath ui_hwnd
        if last_z_check.elapsed() >= Duration::from_secs(1) {
            last_z_check = Instant::now();
            if !is_below_ui(ui_hwnd, glass_hwnd) {
                let _ = unsafe {
                    SetWindowPos(
                        glass_hwnd,
                        Some(ui_hwnd),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    )
                };
            }
        }

        let params_changed = params_watcher.poll();
        let glass_shader_changed = renderer.poll_hot_reload();
        let blur_shader_changed = blur.poll_hot_reload();
        let cap = capture.update(16);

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

        let should_render =
            cap.updated || params_changed || glass_shader_changed || blur_shader_changed || !rendered_initial;

        if should_render && renderer.wait_for_frame(32) {
            let cur_params = params_watcher.params();
            cb.has_capture = if cap.has_frame { 1.0 } else { 0.0 };
            cb.debug_view = cur_params.debug_view;
            cb.bezel = cur_params.bezel * geom.scale_factor;
            cb.bezel_height = cur_params.bezel_height * geom.scale_factor;
            cb.ior = cur_params.ior;
            cb.thickness = cur_params.thickness * geom.scale_factor;
            cb.lens_sign = cur_params.lens_sign;
            cb.ca = cur_params.ca;
            cb.sharp_mix = cur_params.sharp_mix;
            cb.saturation = cur_params.saturation;
            cb.brightness = cur_params.brightness;
            cb.tint = cur_params.tint;
            cb.light_dir = cur_params.light_dir;
            cb.rim_width = cur_params.rim_width * geom.scale_factor;
            cb.spec_power = cur_params.spec_power;
            cb.rim_intensity = cur_params.rim_intensity;
            cb.inner_glow = cur_params.inner_glow;
            cb.shadow_sigma = cur_params.shadow_sigma * geom.scale_factor;
            cb.shadow_alpha = cur_params.shadow_alpha;
            cb.shadow_offset_y = cur_params.shadow_offset_y * geom.scale_factor;
            cb.dpi_scale = geom.scale_factor;
            cb.sheen_alpha = cur_params.sheen_alpha;
            cb.corner_power = cur_params.corner_power;
            cb.style_clear = if cur_params.glass_style == GlassStyle::Clear { 1.0 } else { 0.0 };
            let sharp_srv = cap.has_frame.then(|| capture.srv());
            let blur_srv = cap.has_frame.then(|| blur.output_srv());

            match renderer.render_frame(&cb, sharp_srv, blur_srv) {
                Ok(()) => rendered_initial = true,
                Err(err) => {
                    log::warn!("render_frame failed: {err:?}");
                    std::thread::sleep(Duration::from_millis(16));
                }
            }
        } else if !cap.available {
            std::thread::sleep(Duration::from_millis(16));
        }
    }

    Ok(())
}

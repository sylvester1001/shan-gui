#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod assets;
mod atlas_image;
mod bar_windows;
mod broker;
mod config;
mod diag;
#[cfg(windows)]
mod dwrite;
mod fonts;
mod fs_watch;
mod glass;
mod glass_ui;
mod layout;
mod logging;
mod paths;
mod taskbar;
mod theme;
mod ui;
mod win32;

use gpui::{
    App, Application, WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions,
    prelude::*,
};

use crate::{
    config::BarConfig,
    layout::{BarLayout, resolve_geometry},
    taskbar::shell::shell_bar::{ShellTakeoverGuard, restore_native_taskbar},
    ui::IslandUiView,
};

fn main() {
    // Launch helpers must exit before attaching to any parent console or initializing
    // logging/GPUI/D3D11 so child GUI apps (e.g. Electron calling AttachConsole) never
    // attach to the taskbar's terminal.
    if let Some(code) = taskbar::launch::maybe_run_launch_helper() {
        std::process::exit(code);
    }

    attach_parent_console_if_logging();
    logging::init();

    if std::env::args().any(|arg| arg == "--restore-taskbar") {
        taskbar::shell::restore::run_cli_restore_taskbar();
        return;
    }

    if std::env::args().any(|arg| arg == "--broker") {
        if let Err(err) = broker::run_broker_process() {
            log::error!("[broker] stopped: {err}");
            std::process::exit(1);
        }
        return;
    }

    logging::install_panic_hook();
    log::info!("ShanGui {} starting", env!("SHANGUI_VERSION"));

    enable_per_monitor_dpi_v2();

    taskbar::shell::autostart::wait_for_relaunch_parent_if_requested();

    // Prevent multiple ShanGui taskbar instances from fighting over takeover/workarea.
    let Some(_single_instance) = taskbar::shell::autostart::acquire_single_instance() else {
        log::info!("Another ShanGui instance is already running; exiting.");
        return;
    };

    // Heal any leftover native-taskbar takeover from a previous hard exit before reading
    // desktop geometry so work area and display metrics start from a clean baseline.
    taskbar::shell::restore::restore_if_stale_owner_exited();

    let (bar_config, is_first_run) = BarConfig::load_or_init_with_status(paths::config_file_path());
    taskbar::shell::autostart::sync_autostart_exe_path_if_enabled();
    if is_first_run {
        ui::settings::arm_first_run_open();
    }
    let bar_layout = BarLayout::from_config(&bar_config);
    let geom = resolve_geometry(&bar_layout, &bar_config);
    logging::log_startup_environment(&bar_config, is_first_run, &geom);
    let _takeover_guard = ShellTakeoverGuard;

    Application::new()
        .with_assets(assets::ShellIcons)
        .run(move |cx: &mut App| {
            #[cfg(windows)]
            let _bounds_guard = ui::ScopedGpuiInitialBoundsGuard::install(geom.ui_phys);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(geom.ui_logical)),
                    titlebar: None,
                    window_background: WindowBackgroundAppearance::Transparent,
                    focus: false,
                    show: true,
                    kind: WindowKind::PopUp,
                    is_movable: false,
                    is_resizable: false,
                    is_minimizable: false,
                    ..Default::default()
                },
                move |window, cx| cx.new(|cx| IslandUiView::new(bar_layout, geom, window, cx)),
            )
            .expect("Failed to open Stage 1 GPUI UI window");
        });

    taskbar::shell::tray_icon::shutdown_tray_icon();
    restore_native_taskbar();
    log::info!("ShanGui exiting cleanly");
    log::logger().flush();
}

/// Physical-pixel monitor layout for mixed DPI. 150% primary and a secondary
/// monitor then stay in the same coordinate space as DXGI desktop coordinates.
#[cfg(target_os = "windows")]
fn enable_per_monitor_dpi_v2() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    if let Err(err) =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
    {
        log::debug!("per-monitor dpi v2 was already set or unavailable: {err:?}");
    }
}

#[cfg(not(target_os = "windows"))]
fn enable_per_monitor_dpi_v2() {}

/// Release builds use `windows_subsystem = "windows"` to avoid flashing a console window.
/// When launched from a shell with `RUST_LOG` set, re-attach to the parent console so logs
/// remain visible without switching to a debug build.
#[cfg(all(target_os = "windows", not(debug_assertions)))]
fn attach_parent_console_if_logging() {
    if std::env::var_os("RUST_LOG").is_some() {
        unsafe {
            let _ = windows::Win32::System::Console::AttachConsole(
                windows::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
    }
}

#[cfg(any(not(target_os = "windows"), debug_assertions))]
fn attach_parent_console_if_logging() {}

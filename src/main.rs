#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod assets;
mod broker;
mod config;
mod glass;
mod layout;
mod taskbar;
mod ui;
mod win32;

use gpui::{App, Application, WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, prelude::*};

use crate::{
    config::BarConfig,
    layout::{BarLayout, resolve_geometry},
    taskbar::shell_bar::{ShellTakeoverGuard, restore_native_taskbar},
    ui::IslandUiView,
};

fn main() {
    env_logger::init();

    // The helper must not touch GPUI, the glass renderer, or the native taskbar.
    if std::env::args().any(|arg| arg == "--broker") {
        if let Err(err) = broker::run_broker_process() {
            log::error!("[broker] stopped: {err}");
            std::process::exit(1);
        }
        return;
    }

    let bar_config = BarConfig::load_or_default("bar_config.toml");
    let bar_layout = BarLayout::from_config(&bar_config);
    let geom = resolve_geometry(&bar_layout, &bar_config);
    let _takeover_guard = ShellTakeoverGuard;

    Application::new()
        .with_assets(assets::ShellIcons)
        .run(move |cx: &mut App| {
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(geom.bar_logical)),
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

    restore_native_taskbar();
}

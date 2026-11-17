mod glass;
mod layout;
mod taskbar;
mod ui;
mod win32;

use gpui::{App, Application, WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, prelude::*};

use crate::{layout::{BarLayout, resolve_geometry}, ui::IslandUiView};

fn main() {
    env_logger::init();

    let bar_layout = BarLayout::default();
    let geom = resolve_geometry(&bar_layout);

    Application::new().run(move |cx: &mut App| {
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
}

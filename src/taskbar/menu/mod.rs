//! Liquid Glass popup menus opened from the bar.

mod bar_menu;
mod hit;
mod host;
mod icon_worker;
mod model;
pub(crate) mod popup;
mod render;
mod start_menu;
mod sys_corner_menu;
mod window_menu;

pub use bar_menu::{
    mark_bar_config_dirty, request_bar_settings_menu, request_tray_icon_menu,
    request_tray_icon_menu_attached, take_bar_config_dirty, take_bar_menu_actions,
    wait_bar_config_dirty,
};
pub use crate::taskbar::popup::MenuAnchor;
pub(crate) use host::active_secondary_rect;
pub use start_menu::request_start_context_menu;
pub use sys_corner_menu::{SystemCornerKind, request_system_corner_menu};
pub use window_menu::{AppContextMenu, ContextMenuKind, request_app_context_menu};
pub(crate) use window_menu::{localized_pin_display_name, resolve_shell_app_display_name};

pub(crate) fn is_open() -> bool {
    popup::is_menu_open()
}

pub(crate) fn warm_host_async() {
    host::warm_host_async();
}

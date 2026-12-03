//! Liquid Glass popup menus opened from the bar.

mod bar_menu;
pub(crate) mod diag;
mod glass_menu;
mod hit;
pub(crate) mod place;
pub(crate) mod popup;
pub(crate) mod text;
mod window_menu;

pub use bar_menu::{
    mark_bar_config_dirty, request_bar_settings_menu, take_bar_config_dirty, take_bar_menu_actions,
};
pub use place::MenuAnchor;
pub use window_menu::{AppContextMenu, ContextMenuKind, request_app_context_menu};

pub(crate) fn is_open() -> bool {
    popup::is_menu_open()
}

pub(crate) fn warm_host_async() {
    glass_menu::warm_host_async();
}

//! Theme-aware GPUI settings window shell opened from the empty-bar right-click menu.
//!
//! Keeps a single live window instance so repeated clicks bring the existing
//! window to the foreground instead of spawning duplicates, and updates live
//! whenever the resolved Light/Dark surface theme changes.

use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{
    App, AppContext, Context, Global, IntoElement, ParentElement, Render, Styled, TitlebarOptions,
    Window, WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions, div,
    px, rgba, size,
};

use crate::theme::SettingsPalette;

static SETTINGS_IS_LIGHT: AtomicBool = AtomicBool::new(true);

#[derive(Default)]
struct SettingsWindowSlot(Option<WindowHandle<SettingsView>>);

impl Global for SettingsWindowSlot {}

struct SettingsView;

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let pal = SettingsPalette::for_light(SETTINGS_IS_LIGHT.load(Ordering::Acquire));
        div()
            .size_full()
            .bg(rgba(pal.window_bg))
            .text_color(rgba(pal.text_primary))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .p(px(28.0))
            .child(
                div()
                    .w(px(440.0))
                    .rounded(px(14.0))
                    .bg(rgba(pal.card_bg))
                    .border_1()
                    .border_color(rgba(pal.card_border))
                    .p(px(24.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.0))
                    .child(div().text_size(px(20.0)).child("任务栏设置"))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(rgba(pal.text_secondary))
                            .child("设置界面建设中，后续所有任务栏外观与行为选项将集中在这里。"),
                    ),
            )
    }
}

/// Syncs the settings window's Light/Dark surface theme and redraws it if currently open.
pub(super) fn sync_theme(is_light: bool, cx: &mut App) {
    let prev = SETTINGS_IS_LIGHT.swap(is_light, Ordering::AcqRel);
    if prev == is_light {
        return;
    }
    if let Some(existing) = cx
        .try_global::<SettingsWindowSlot>()
        .and_then(|slot| slot.0)
    {
        let _ = existing.update(cx, |_, window, cx| {
            apply_titlebar_dark_mode(window, !is_light);
            cx.notify();
        });
    }
}

/// Opens the settings window, or restores and focuses it if already open.
pub(super) fn open_or_focus(cx: &mut App) {
    let is_light = SETTINGS_IS_LIGHT.load(Ordering::Acquire);
    if let Some(existing) = cx
        .try_global::<SettingsWindowSlot>()
        .and_then(|slot| slot.0)
    {
        if existing
            .update(cx, |_, window, cx| {
                apply_titlebar_dark_mode(window, !is_light);
                bring_window_to_front(window);
                window.activate_window();
                cx.notify();
            })
            .is_ok()
        {
            return;
        }
    }

    let bounds = WindowBounds::centered(size(px(560.0), px(360.0)), cx);
    let opened = cx.open_window(
        WindowOptions {
            window_bounds: Some(bounds),
            titlebar: Some(TitlebarOptions {
                title: Some("任务栏设置".into()),
                appears_transparent: false,
                traffic_light_position: None,
            }),
            window_background: WindowBackgroundAppearance::Opaque,
            focus: true,
            show: true,
            kind: WindowKind::Normal,
            is_movable: true,
            is_resizable: true,
            is_minimizable: true,
            ..Default::default()
        },
        |window, cx| {
            apply_titlebar_dark_mode(window, !is_light);
            bring_window_to_front(window);
            cx.new(|_| SettingsView)
        },
    );

    match opened {
        Ok(handle) => cx.set_global(SettingsWindowSlot(Some(handle))),
        Err(err) => log::warn!("failed to open settings window: {err:#}"),
    }
}

#[cfg(target_os = "windows")]
fn apply_titlebar_dark_mode(window: &Window, dark: bool) {
    use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};

    let Some(hwnd) = crate::win32::window::hwnd_from_gpui_window(window) else {
        return;
    };
    let val: i32 = i32::from(dark);
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &val as *const i32 as *const _,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

#[cfg(not(target_os = "windows"))]
fn apply_titlebar_dark_mode(_window: &Window, _dark: bool) {}

#[cfg(target_os = "windows")]
fn bring_window_to_front(window: &Window) {
    use windows::Win32::UI::WindowsAndMessaging::{
        ASFW_ANY, AllowSetForegroundWindow, IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
    };

    let Some(hwnd) = crate::win32::window::hwnd_from_gpui_window(window) else {
        return;
    };
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = SetForegroundWindow(hwnd);
    }
}

#[cfg(not(target_os = "windows"))]
fn bring_window_to_front(_window: &Window) {}

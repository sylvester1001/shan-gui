//! Placeholder GPUI settings window opened from the empty-bar right-click menu.
//!
//! Keeps a single live window instance so repeated clicks bring the existing
//! window to the foreground instead of spawning duplicates.

use gpui::{
    App, AppContext, Context, Global, IntoElement, ParentElement, Render, Styled, TitlebarOptions,
    Window, WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions, div,
    px, rgb, size,
};

#[derive(Default)]
struct SettingsWindowSlot(Option<WindowHandle<SettingsView>>);

impl Global for SettingsWindowSlot {}

struct SettingsView;

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .bg(rgb(0xf6f7f9))
            .text_color(rgb(0x1f2328))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(10.0))
            .p(px(28.0))
            .child(div().text_size(px(20.0)).child("任务栏设置"))
            .child(
                div()
                    .text_size(px(13.0))
                    .text_color(rgb(0x57606a))
                    .child("设置界面建设中，后续所有任务栏外观与行为选项将集中在这里。"),
            )
    }
}

/// Opens the settings window, or restores and focuses it if already open.
pub(super) fn open_or_focus(cx: &mut App) {
    if let Some(existing) = cx
        .try_global::<SettingsWindowSlot>()
        .and_then(|slot| slot.0)
    {
        if existing
            .update(cx, |_, window, cx| {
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
fn bring_window_to_front(window: &Window) {
    use windows::Win32::UI::WindowsAndMessaging::{
        ASFW_ANY, AllowSetForegroundWindow, IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
    };

    let Some(hwnd) = crate::win32::hwnd_from_gpui_window(window) else {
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

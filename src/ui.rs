use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{
    Context, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Timer, Window, div, prelude::*, px, rgba,
};

use crate::layout::{BarLayout, ResolvedGeometry};

pub struct IslandUiView {
    click_count: u32,
    toggle_active: bool,
    clock_text: String,
    last_label: String,
}

impl IslandUiView {
    pub fn new(
        layout: BarLayout,
        geom: ResolvedGeometry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        #[cfg(target_os = "windows")]
        {
            let bar_phys = geom.bar_phys;
            let corner_radius_phys = (layout.corner_radius * geom.scale_factor).round() as i32;
            window.defer(cx, move |window, _cx| {
                if let Some(ui_hwnd_raw) =
                    crate::win32::configure_ui_window(window, bar_phys, corner_radius_phys)
                {
                    crate::glass::spawn_glass_thread(ui_hwnd_raw, geom, layout);
                }
            });
        }

        // Update clock display every second
        cx.spawn(async move |this, cx| {
            loop {
                Timer::after(Duration::from_secs(1)).await;
                let ok = this
                    .update(cx, |view, cx| {
                        view.refresh_clock();
                        cx.notify();
                    })
                    .is_ok();
                if !ok {
                    break;
                }
            }
        })
        .detach();

        let mut view = Self {
            click_count: 0,
            toggle_active: false,
            clock_text: String::new(),
            last_label: "Ready".to_string(),
        };
        view.refresh_clock();
        view
    }

    fn refresh_clock(&mut self) {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let local = secs + 8 * 3600;
        let h = (local / 3600) % 24;
        let m = (local / 60) % 60;
        self.clock_text = format!("{:02}:{:02}", h, m);
    }

    fn bar_button(
        &self,
        id: &'static str,
        label: impl Into<SharedString>,
        selected: bool,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let label_str: SharedString = label.into();
        let hover_bg: Hsla = rgba(0xffffff1f).into(); // alpha 0.12
        let active_bg: Hsla = rgba(0xffffff33).into(); // alpha 0.20
        let selected_bg: Hsla = rgba(0xffffff29).into();

        div()
            .id(id)
            .px(px(14.0))
            .h(px(38.0))
            .rounded(px(12.0))
            .when(selected, |this| this.bg(selected_bg))
            .hover(move |s| s.bg(hover_bg))
            .active(move |s| s.bg(active_bg))
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_center()
            .relative()
            .child(
                div()
                    .relative()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    // Crisp white text with subtle shadow layer for contrast on bright wallpapers
                    .child(
                        div()
                            .absolute()
                            .top(px(1.0))
                            .left(px(0.0))
                            .text_color(rgba(0x00000075))
                            .child(label_str.clone()),
                    )
                    .child(
                        div()
                            .relative()
                            .text_color(rgba(0xffffffff))
                            .child(label_str),
                    ),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                on_click(this, window, cx);
            }))
    }
}

impl Render for IslandUiView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count_label = format!("🔢 Count: {}", self.click_count);
        let toggle_label = if self.toggle_active {
            "✦ Active: ON"
        } else {
            "✦ Active: OFF"
        };
        let clock_label = format!("🕒 {}", self.clock_text);

        div()
            .id("island-ui-root")
            .size_full()
            .bg(gpui::transparent_black())
            .font_family("Segoe UI")
            .px(px(16.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(self.bar_button(
                        "btn-start",
                        "❖ Start",
                        false,
                        |this, _, cx| {
                            this.last_label = "Start".to_string();
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.bar_button(
                        "btn-search",
                        "🔍 Search",
                        false,
                        |this, _, cx| {
                            this.last_label = "Search".to_string();
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.bar_button(
                        "btn-files",
                        "📁 Files",
                        false,
                        |this, _, cx| {
                            this.last_label = "Files".to_string();
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.bar_button(
                        "btn-counter",
                        count_label,
                        false,
                        |this, _, cx| {
                            this.click_count += 1;
                            this.last_label = format!("Count={}", this.click_count);
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.bar_button(
                        "btn-toggle",
                        toggle_label,
                        self.toggle_active,
                        |this, _, cx| {
                            this.toggle_active = !this.toggle_active;
                            this.last_label = if this.toggle_active {
                                "Active ON".to_string()
                            } else {
                                "Active OFF".to_string()
                            };
                            cx.notify();
                        },
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(self.bar_button(
                        "btn-volume",
                        format!("🔊 {}", self.last_label),
                        false,
                        |this, _, cx| {
                            this.last_label = "Volume".to_string();
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.bar_button(
                        "btn-clock",
                        clock_label,
                        false,
                        |this, _, cx| {
                            this.last_label = "Clock".to_string();
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.bar_button(
                        "btn-quit",
                        "✕ Quit",
                        false,
                        |_, _, cx| {
                            cx.quit();
                        },
                        cx,
                    )),
            )
    }
}

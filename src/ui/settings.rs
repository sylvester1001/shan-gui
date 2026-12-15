//! Single-HWND native Win32 + D3D11 Liquid Glass component test window (Toggle + Button).
//!
//! Zero `WM_TIMER`, zero per-frame CPU rasterization:
//! - `glass-settings-host` thread handles Win32 input & window dragging only (~5µs per event).
//! - The D3D11 glass thread calls [`step_settings_for_glass`] right after hardware VSync
//!   `wait_for_frame()`, stepping all Toggle + Button springs at true monitor refresh rate
//!   and rendering GPU tracks (Pass 2b), Liquid Glass controls (Pass 3), and GPU-scaled button
//!   text quads (Pass 4) with 0ms CPU overhead during interaction.

use std::sync::{Mutex, OnceLock};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            Input::KeyboardAndMouse::{
                ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
            },
            WindowsAndMessaging::{
                ASFW_ANY, AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DestroyWindow,
                DispatchMessageW, GetMessageW, GetWindowRect, HTCAPTION, HTCLIENT, HTTRANSPARENT,
                HWND_MESSAGE, IDC_ARROW, IsIconic, IsWindow, LoadCursorW, MSG, PostMessageW,
                RegisterClassW, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
                TranslateMessage, WM_APP, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONDOWN,
                WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOVE, WM_NCHITTEST, WM_SETCURSOR,
                WM_WINDOWPOSCHANGED, WNDCLASSW, WINDOW_EX_STYLE, WINDOW_STYLE, WS_EX_APPWINDOW,
                WS_EX_NOREDIRECTIONBITMAP, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_VISIBLE,
            },
        },
    },
    core::w,
};

use crate::{
    glass::{
        bridge::{self, SettingsOverlayBitmap, SettingsSurfaceFrame},
        settings_plate::SETTINGS_SHADOW_PAD_LOGICAL,
    },
    glass_ui::{
        button::{GlassButton, GlassButtonTone},
        primitive::{UiLabelPaint, UiRect},
        raster::{paint_card, paint_labels},
        toggle::{GlassToggle, TOGGLE_TRACK_H, TOGGLE_TRACK_W},
    },
    layout::PhysRect,
    theme::GlassThemeKind,
};

const CONTENT_W_LOGICAL: f32 = 420.0;
const CONTENT_H_LOGICAL: f32 = 276.0;
const CORNER_LOGICAL: f32 = 26.0;
const TITLEBAR_H_LOGICAL: f32 = 46.0;
const BLUR_DEFAULT_LOGICAL: f32 = 16.0;
const VK_ESCAPE: usize = 0x1B;

const WM_APP_OPEN: u32 = WM_APP + 1;
const WM_MOUSELEAVE: u32 = 0x02A3;

const BTN_CLOSE: usize = 1;
const BTN_NEUTRAL: usize = 2;
const BTN_ACCENT: usize = 3;

static HOST_HWND: OnceLock<isize> = OnceLock::new();
static SETTINGS_MODEL: Mutex<Option<SettingsModel>> = Mutex::new(None);

/// Lightweight metadata read by `SettingsGlass::begin_frame` without stepping springs.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SettingsMeta {
    pub hwnd_raw: isize,
    pub plate: PhysRect,
    pub animating: bool,
    pub dirty: bool,
}

struct SettingsModel {
    hwnd_raw: isize,
    scale: f32,
    pad_phys: i32,
    content_w_phys: i32,
    content_h_phys: i32,
    plate: PhysRect,
    content: PhysRect,
    toggle: GlassToggle,
    buttons: Vec<GlassButton>,
    cursor_local_log: [f32; 2],
    last_woke_cursor_log: [f32; 2],
    tracking_leave: bool,
    animating: bool,
    dirty: bool,
    bg_rev: u64,
    fg_rev: u64,
    fg_dirty: bool,
    last_theme_light: Option<bool>,
}

impl SettingsModel {
    fn new(hwnd: HWND, scale: f32, plate: PhysRect, content: PhysRect) -> Self {
        let scale = scale.max(1.0);
        let pad_phys = (SETTINGS_SHADOW_PAD_LOGICAL * scale).round() as i32;
        let content_w_phys = (CONTENT_W_LOGICAL * scale).round() as i32;
        let content_h_phys = (CONTENT_H_LOGICAL * scale).round() as i32;

        let toggle_x = (CONTENT_W_LOGICAL - TOGGLE_TRACK_W) * 0.5;
        let toggle_y = 92.0 + (44.0 - TOGGLE_TRACK_H) * 0.5;

        let buttons = vec![
            // Compact circular top-right glass close button (`26×26`)
            GlassButton::new(
                BTN_CLOSE,
                UiRect::new(CONTENT_W_LOGICAL - 40.0, 11.0, 26.0, 26.0),
                "×",
                GlassButtonTone::WindowClose,
            ),
            // Compact transparent neutral Liquid Glass pill button (`92×30`)
            GlassButton::new(
                BTN_NEUTRAL,
                UiRect::new(112.0, 204.0, 92.0, 30.0),
                "玻璃按钮",
                GlassButtonTone::Neutral,
            ),
            // Compact translucent colored Liquid Glass primary button (`78×30`)
            GlassButton::new(
                BTN_ACCENT,
                UiRect::new(220.0, 204.0, 78.0, 30.0),
                "完成",
                GlassButtonTone::Accent,
            ),
        ];

        Self {
            hwnd_raw: hwnd.0 as isize,
            scale,
            pad_phys,
            content_w_phys,
            content_h_phys,
            plate,
            content,
            toggle: GlassToggle::new(toggle_x, toggle_y, true),
            buttons,
            cursor_local_log: [-1000.0, -1000.0],
            last_woke_cursor_log: [-1000.0, -1000.0],
            tracking_leave: false,
            animating: false,
            dirty: true,
            bg_rev: 0,
            fg_rev: 0,
            fg_dirty: true,
            last_theme_light: None,
        }
    }

    fn hit_any_control(&self, lx: f32, ly: f32) -> bool {
        self.buttons.iter().any(|b| b.rect.contains(lx, ly))
            || self.toggle.hit_rect().contains(lx, ly)
    }

    fn update_rect(&mut self, wr: RECT) {
        let plate = PhysRect {
            left: wr.left,
            top: wr.top,
            right: wr.right,
            bottom: wr.bottom,
        };
        let content = PhysRect {
            left: plate.left + self.pad_phys,
            top: plate.top + self.pad_phys,
            right: plate.left + self.pad_phys + self.content_w_phys,
            bottom: plate.top + self.pad_phys + self.content_h_phys,
        };
        if plate != self.plate {
            self.plate = plate;
            self.content = content;
            self.dirty = true;
        }
    }

    fn rasterize_static_bg(&self, is_light: bool) -> SettingsOverlayBitmap {
        let w = self.content_w_phys.max(1);
        let h = self.content_h_phys.max(1);
        let mut pixels = vec![0u32; (w * h) as usize];

        let card_bg = if is_light { 0xffffff48 } else { 0xffffff10 };
        let title_col = if is_light { 0x14161aff } else { 0xf8fafcff };
        let sub_col = if is_light { 0x4b5563cc } else { 0xcbd5e1aa };

        paint_card(
            &mut pixels,
            w,
            h,
            UiRect::new(20.0, 52.0, CONTENT_W_LOGICAL - 40.0, 100.0),
            18.0,
            card_bg,
            self.scale,
        );
        paint_card(
            &mut pixels,
            w,
            h,
            UiRect::new(20.0, 164.0, CONTENT_W_LOGICAL - 40.0, 92.0),
            18.0,
            card_bg,
            self.scale,
        );

        let labels = [
            UiLabelPaint {
                text: "山鬼 · Liquid Glass 组件测试".into(),
                rect: UiRect::new(22.0, 13.0, 300.0, 22.0),
                font_px: 13.5,
                latin_weight: 600,
                cjk_weight: 500,
                color: title_col,
                centered: false,
            },
            UiLabelPaint {
                text: "Toggle（点击 / 按住 / 拖动 / 轻扫）".into(),
                rect: UiRect::new(20.0, 62.0, CONTENT_W_LOGICAL - 40.0, 18.0),
                font_px: 12.0,
                latin_weight: 500,
                cjk_weight: 400,
                color: sub_col,
                centered: true,
            },
            UiLabelPaint {
                text: "Button（透明玻璃 / 彩色玻璃 / 右上角圆形）".into(),
                rect: UiRect::new(20.0, 173.0, CONTENT_W_LOGICAL - 40.0, 18.0),
                font_px: 12.0,
                latin_weight: 500,
                cjk_weight: 400,
                color: sub_col,
                centered: true,
            },
        ];
        paint_labels(&mut pixels, w, h, &labels, self.scale);

        SettingsOverlayBitmap {
            rev: self.bg_rev,
            width: w as u32,
            height: h as u32,
            pixels,
        }
    }

    fn rasterize_static_fg(&self, is_light: bool) -> SettingsOverlayBitmap {
        let w = self.content_w_phys.max(1);
        let h = self.content_h_phys.max(1);
        let mut pixels = vec![0u32; (w * h) as usize];

        let labels: Vec<UiLabelPaint> = self.buttons.iter().map(|b| b.to_label(is_light)).collect();
        paint_labels(&mut pixels, w, h, &labels, self.scale);

        SettingsOverlayBitmap {
            rev: self.fg_rev,
            width: w as u32,
            height: h as u32,
            pixels,
        }
    }
}

/// Non-stepping snapshot for `SettingsGlass::begin_frame`.
pub(crate) fn peek_settings_meta() -> Option<SettingsMeta> {
    let guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().map(|m| SettingsMeta {
        hwnd_raw: m.hwnd_raw,
        plate: m.plate,
        animating: m.animating,
        dirty: m.dirty,
    })
}

/// Clears the shared model if the HWND was destroyed externally.
pub(crate) fn clear_settings_if_dead(hwnd_raw: isize) {
    let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|m| m.hwnd_raw == hwnd_raw) {
        *guard = None;
    }
}

/// Steps Toggle & Button spring physics on the D3D11 glass thread right after hardware VSync
/// `wait_for_frame()`, emitting GPU tracks, glass controls, and GPU-scaled button label quads.
pub(crate) fn step_settings_for_glass(
    dt: f32,
    theme_kind: GlassThemeKind,
) -> Option<(
    SettingsSurfaceFrame,
    Option<SettingsOverlayBitmap>,
    Option<SettingsOverlayBitmap>,
)> {
    let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
    let m = guard.as_mut()?;

    let mut still_moving = m.toggle.tick_dt(dt);
    for b in &mut m.buttons {
        still_moving |= b.tick_dt(dt);
    }
    m.animating = still_moving;
    m.dirty = false;

    let is_light = theme_kind.uses_dark_ink();
    let theme_changed = m.last_theme_light != Some(is_light);
    if theme_changed {
        m.last_theme_light = Some(is_light);
        m.fg_dirty = true;
    }

    let bg_bmp = if theme_changed {
        m.bg_rev = m.bg_rev.wrapping_add(1).max(1);
        Some(m.rasterize_static_bg(is_light))
    } else {
        None
    };

    let fg_bmp = if m.fg_dirty {
        m.fg_dirty = false;
        m.fg_rev = m.fg_rev.wrapping_add(1).max(1);
        Some(m.rasterize_static_fg(is_light))
    } else {
        None
    };

    let origin_phys = (m.pad_phys as f32, m.pad_phys as f32);
    let fg_size_phys = (m.content_w_phys as f32, m.content_h_phys as f32);
    let mut controls = Vec::with_capacity(m.buttons.len() + 1);
    let mut fg_quads = Vec::with_capacity(m.buttons.len());
    for b in &m.buttons {
        controls.push(b.to_gpu(origin_phys, m.scale, is_light));
        fg_quads.push(b.to_label_quad(origin_phys, m.scale, fg_size_phys));
    }
    controls.push(m.toggle.to_droplet_gpu(origin_phys, m.scale));

    let cursor_px = [
        origin_phys.0 + m.cursor_local_log[0] * m.scale,
        origin_phys.1 + m.cursor_local_log[1] * m.scale,
    ];

    let frame = SettingsSurfaceFrame {
        content: m.content,
        plate: m.plate,
        corner_logical: CORNER_LOGICAL,
        blur_logical: BLUR_DEFAULT_LOGICAL,
        scale: m.scale,
        cursor_px,
        animating: still_moving,
        tracks: vec![m.toggle.to_track_gpu(origin_phys, m.scale, is_light)],
        controls,
        fg_quads,
    };
    Some((frame, bg_bmp, fg_bmp))
}

/// Syncs ShanGui's active resolved glass theme live to the Settings window if open.
pub(super) fn sync_theme(_is_light: bool, _cx: &mut gpui::App) {
    if let Ok(mut guard) = SETTINGS_MODEL.lock() {
        if let Some(m) = guard.as_mut() {
            m.dirty = true;
            drop(guard);
            bridge::signal_menu();
        }
    }
}

/// Opens the native Liquid Glass component test window, or restores and focuses it if open.
pub(super) fn open_or_focus(_cx: &mut gpui::App) {
    let Some(host) = ensure_host_hwnd() else {
        return;
    };
    unsafe {
        let _ = PostMessageW(Some(host), WM_APP_OPEN, WPARAM(0), LPARAM(0));
    }
}

fn ensure_host_hwnd() -> Option<HWND> {
    let raw = *HOST_HWND.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<isize>(1);
        let spawned = std::thread::Builder::new()
            .name("glass-settings-host".into())
            .spawn(move || run_host_thread(tx));
        if spawned.is_err() {
            return 0;
        }
        rx.recv().unwrap_or(0)
    });
    if raw == 0 {
        None
    } else {
        Some(HWND(raw as *mut core::ffi::c_void))
    }
}

fn run_host_thread(ready_tx: std::sync::mpsc::SyncSender<isize>) {
    unsafe {
        let Ok(h_inst) = GetModuleHandleW(None) else {
            let _ = ready_tx.send(0);
            return;
        };
        let host_class = w!("LiquidGlassSettingsHost");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(host_wndproc),
            hInstance: h_inst.into(),
            lpszClassName: host_class,
            ..Default::default()
        });
        let win_class = w!("LiquidGlassSettingsWindow");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_wndproc),
            hInstance: h_inst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: win_class,
            ..Default::default()
        });

        let Ok(host) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            host_class,
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(h_inst.into()),
            None,
        ) else {
            let _ = ready_tx.send(0);
            return;
        };

        let _ = ready_tx.send(host.0 as isize);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn host_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_APP_OPEN {
        open_or_focus_on_host_thread();
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn open_or_focus_on_host_thread() {
    let existing = {
        let guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .map(|m| HWND(m.hwnd_raw as *mut core::ffi::c_void))
            .filter(|&h| unsafe { IsWindow(Some(h)).as_bool() })
    };
    if let Some(hwnd) = existing {
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let _ = SetForegroundWindow(hwnd);
        }
        if let Ok(mut guard) = SETTINGS_MODEL.lock() {
            if let Some(m) = guard.as_mut() {
                m.dirty = true;
            }
        }
        bridge::signal_menu();
        return;
    }

    let (mon_rect, scale) = primary_monitor_and_scale();
    let pad = (SETTINGS_SHADOW_PAD_LOGICAL * scale).round() as i32;
    let cw = (CONTENT_W_LOGICAL * scale).round() as i32;
    let ch = (CONTENT_H_LOGICAL * scale).round() as i32;
    let pw = cw + pad * 2;
    let ph = ch + pad * 2;
    let left = mon_rect.left + (mon_rect.width() - pw) / 2;
    let top = mon_rect.top + (mon_rect.height() - ph) / 2;

    unsafe {
        let Ok(h_inst) = GetModuleHandleW(None) else {
            return;
        };
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_APPWINDOW | WS_EX_NOREDIRECTIONBITMAP,
            w!("LiquidGlassSettingsWindow"),
            w!("山鬼设置"),
            WS_POPUP | WS_MINIMIZEBOX | WS_SYSMENU | WS_VISIBLE,
            left,
            top,
            pw,
            ph,
            None,
            None,
            Some(h_inst.into()),
            None,
        ) else {
            return;
        };
        crate::win32::dwm::disable_dwm_frame(hwnd);

        let plate = PhysRect {
            left,
            top,
            right: left + pw,
            bottom: top + ph,
        };
        let content = PhysRect {
            left: left + pad,
            top: top + pad,
            right: left + pad + cw,
            bottom: top + pad + ch,
        };
        {
            let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(SettingsModel::new(hwnd, scale, plate, content));
        }
        bridge::signal_menu();

        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = SetForegroundWindow(hwnd);
    }
}

fn primary_monitor_and_scale() -> (PhysRect, f32) {
    unsafe {
        let hmon = MonitorFromWindow(HWND::default(), MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let rect = if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            PhysRect {
                left: mi.rcWork.left,
                top: mi.rcWork.top,
                right: mi.rcWork.right,
                bottom: mi.rcWork.bottom,
            }
        } else {
            PhysRect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            }
        };
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        let scale = if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
            && dpi_x >= 96
        {
            dpi_x as f32 / 96.0
        } else {
            1.0
        };
        (rect, scale)
    }
}

fn lparam_to_client(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xffff) as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
    (x, y)
}

unsafe extern "system" fn window_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => {
            let sx = (lparam.0 & 0xffff) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
            let hit = {
                let guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
                let Some(m) = guard.as_ref() else {
                    return LRESULT(HTCLIENT as isize);
                };
                let lx = (sx - m.content.left) as f32 / m.scale;
                let ly = (sy - m.content.top) as f32 / m.scale;
                if lx < 0.0 || ly < 0.0 || lx > CONTENT_W_LOGICAL || ly > CONTENT_H_LOGICAL {
                    HTTRANSPARENT as u32
                } else if ly <= TITLEBAR_H_LOGICAL && !m.hit_any_control(lx, ly) {
                    HTCAPTION
                } else {
                    HTCLIENT
                }
            };
            LRESULT(hit as isize)
        }
        WM_SETCURSOR => {
            unsafe {
                if let Ok(cur) = LoadCursorW(None, IDC_ARROW) {
                    let _ = windows::Win32::UI::WindowsAndMessaging::SetCursor(Some(cur));
                }
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            let (cx, cy) = lparam_to_client(lparam);
            let captured = {
                let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
                let Some(m) = guard.as_mut() else {
                    return LRESULT(0);
                };
                let lx = (cx - m.pad_phys) as f32 / m.scale;
                let ly = (cy - m.pad_phys) as f32 / m.scale;
                m.cursor_local_log = [lx, ly];

                let mut hit = false;
                for b in &mut m.buttons {
                    if b.on_pointer_down(lx, ly) {
                        hit = true;
                        if b.tone == GlassButtonTone::WindowClose {
                            m.fg_dirty = true;
                        }
                        break;
                    }
                }
                if !hit && m.toggle.on_pointer_down(lx, ly) {
                    hit = true;
                }
                if hit {
                    m.animating = true;
                    m.dirty = true;
                }
                hit
            };
            if captured {
                unsafe {
                    let _ = SetCapture(hwnd);
                }
                bridge::signal_menu();
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (cx, cy) = lparam_to_client(lparam);
            let (need_track, woke) = {
                let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
                let Some(m) = guard.as_mut() else {
                    return LRESULT(0);
                };
                let lx = (cx - m.pad_phys) as f32 / m.scale;
                let ly = (cy - m.pad_phys) as f32 / m.scale;
                m.cursor_local_log = [lx, ly];

                let need_track = !m.tracking_leave;
                m.tracking_leave = true;

                let mut changed = false;
                let mut any_hovered = false;
                for b in &mut m.buttons {
                    if b.on_pointer_move(lx, ly) {
                        changed = true;
                        if b.tone == GlassButtonTone::WindowClose
                            && m.last_theme_light == Some(true)
                        {
                            m.fg_dirty = true;
                        }
                    }
                    any_hovered |= b.is_hovered();
                }
                if m.toggle.on_pointer_move(lx) {
                    changed = true;
                }

                // Only wake glass thread for cursor-following shimmer when cursor moved >= 1.5dp inside a hovered button.
                let dx = lx - m.last_woke_cursor_log[0];
                let dy = ly - m.last_woke_cursor_log[1];
                let moved_enough = any_hovered && (dx * dx + dy * dy) >= 2.25;
                if changed || moved_enough {
                    m.last_woke_cursor_log = [lx, ly];
                    if changed {
                        m.animating = true;
                    }
                    m.dirty = true;
                    (need_track, true)
                } else {
                    (need_track, false)
                }
            };
            if need_track {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                unsafe {
                    let _ = TrackMouseEvent(&mut tme);
                }
            }
            if woke {
                bridge::signal_menu();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let woke = {
                let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(m) = guard.as_mut() {
                    m.tracking_leave = false;
                    m.cursor_local_log = [-1000.0, -1000.0];
                    let mut changed = false;
                    for b in &mut m.buttons {
                        if b.clear_hover() {
                            changed = true;
                            if b.tone == GlassButtonTone::WindowClose
                                && m.last_theme_light == Some(true)
                            {
                                m.fg_dirty = true;
                            }
                        }
                    }
                    if changed {
                        m.animating = true;
                        m.dirty = true;
                    }
                    changed
                } else {
                    false
                }
            };
            if woke {
                bridge::signal_menu();
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            unsafe {
                let _ = ReleaseCapture();
            }
            let (cx, cy) = lparam_to_client(lparam);
            let (should_close, woke) = {
                let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
                let Some(m) = guard.as_mut() else {
                    return LRESULT(0);
                };
                let lx = (cx - m.pad_phys) as f32 / m.scale;
                let ly = (cy - m.pad_phys) as f32 / m.scale;
                m.cursor_local_log = [lx, ly];

                let mut clicked_id = None;
                for b in &mut m.buttons {
                    if b.on_pointer_up(lx, ly) {
                        clicked_id = Some(b.id);
                    }
                }
                let _ = m.toggle.on_pointer_up(lx);
                m.animating = true;
                m.dirty = true;
                (clicked_id == Some(BTN_CLOSE), true)
            };
            if should_close {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            } else if woke {
                bridge::signal_menu();
            }
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 == VK_ESCAPE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_MOVE | WM_WINDOWPOSCHANGED => {
            let mut wr = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut wr) }.is_ok() {
                let woke = {
                    let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(m) = guard.as_mut() {
                        m.update_rect(wr);
                        m.dirty
                    } else {
                        false
                    }
                };
                if woke {
                    bridge::signal_menu();
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            {
                let mut guard = SETTINGS_MODEL.lock().unwrap_or_else(|e| e.into_inner());
                *guard = None;
            }
            bridge::signal_menu();
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

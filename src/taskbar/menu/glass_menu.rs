//! One glass menu for an icon's right-click and a group's window list.
//!
//! The glass plate is a different window, drawn on the glass thread. This
//! window is only the text. It may activate so the keyboard and a click
//! outside can dismiss it. It stays a tool window, so it is not an Alt-Tab
//! target. Actions run on this thread, never inside the bar's UI `RefCell`.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::Gdi::{
            AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
            CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC,
            ReleaseDC, ScreenToClient, SelectObject,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::Input::KeyboardAndMouse::{
            GetAsyncKeyState, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_DOWN, VK_ESCAPE,
            VK_LBUTTON, VK_RBUTTON, VK_RETURN, VK_UP,
        },
        UI::WindowsAndMessaging::{
            AllowSetForegroundWindow, CREATESTRUCTW, CreateWindowExW, DefWindowProcW,
            DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetCursorPos, GetMessageW,
            GetWindowLongPtrW, HWND_TOPMOST, KillTimer, MSG, PostQuitMessage, RegisterClassW,
            SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetForegroundWindow, SetTimer,
            SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, ULW_ALPHA,
            UpdateLayeredWindow, WA_INACTIVE, WM_ACTIVATE, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONUP,
            WM_MOUSEMOVE, WM_NCCREATE, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
            WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
        },
    },
    core::w,
};

use super::hit::{HitRow, RowKind, hover_row};
use super::place::{MENU_FADE_MS, MenuAnchor, gap_px, inflate, place_menu};
use super::popup::{end_menu, try_begin_menu};
use super::text::{self, LabelPaint};
use crate::glass::anim::FadeClock;
use crate::glass::bridge::{self, PlateRequest};
use crate::layout::PhysRect;

const WM_MOUSELEAVE: u32 = 0x02A3;
use crate::theme::{CornerShape, Material, MenuLook, MenuSpacing};
use crate::ui::typography::MenuFonts;

const TIMER_TICK: usize = 1;

#[derive(Clone)]
pub(super) struct GlassRow {
    pub id: usize,
    pub label: String,
    pub enabled: bool,
    pub checked: bool,
    pub separator: bool,
}

impl GlassRow {
    pub(super) fn item(id: usize, label: impl Into<String>, enabled: bool, checked: bool) -> Self {
        Self {
            id,
            label: label.into(),
            enabled,
            checked,
            separator: false,
        }
    }

    pub(super) fn separator() -> Self {
        Self {
            id: 0,
            label: String::new(),
            enabled: false,
            checked: false,
            separator: true,
        }
    }
}

struct MenuState {
    rows: Vec<GlassRow>,
    tops: Vec<i32>,
    row_h: i32,
    sep_h: i32,
    pad_x: i32,
    width: i32,
    height: i32,
    origin_x: i32,
    origin_y: i32,
    scale: f32,
    hot: Option<usize>,
    callback: Option<Box<dyn FnOnce(usize) + Send>>,
    closing: bool,
    close_at: Option<Instant>,
    seen_active: bool,
    opened_at: Instant,
    armed: bool,
    synced: bool,
    dirty: bool,
    pixels: Vec<u32>,
    alpha_applied: Option<u8>,
    clock: FadeClock,
    material: Material,
    fonts: MenuFonts,
    corners: CornerShape,
    spacing: MenuSpacing,
}

pub(super) fn open_glass_menu<F>(
    rows: Vec<GlassRow>,
    anchor: MenuAnchor,
    look: MenuLook,
    on_select: F,
) where
    F: FnOnce(usize) + Send + 'static,
{
    if !rows.iter().any(|row| !row.separator) {
        return;
    }
    if !try_begin_menu() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("glass-menu".to_string())
        .spawn(move || {
            struct Release;
            impl Drop for Release {
                fn drop(&mut self) {
                    bridge::publish_close();
                    end_menu();
                }
            }
            let _release = Release;
            if let Err(err) = show_menu(rows, anchor, look, on_select) {
                log::warn!("glass menu failed: {err:#}");
            }
        })
        .is_ok();
    if !spawned {
        end_menu();
    }
}

fn show_menu<F>(rows: Vec<GlassRow>, anchor: MenuAnchor, look: MenuLook, on_select: F) -> Result<()>
where
    F: FnOnce(usize) + Send + 'static,
{
    crate::taskbar::hover_tip::hide_now();
    let scale = anchor.scale.max(1.0);
    let measured = measure(&rows, &look.fonts, scale, look.spacing)?;
    let work = work_area(&anchor);
    let content = place_menu(
        anchor.button,
        measured.width,
        measured.height,
        work,
        anchor.bar_top,
        gap_px(scale),
    );
    // The plate is the capture exclusion. Its pad is the shadow, including the
    // part that may rest on the bar, so the bar's lens does not bend that shadow.
    let pad = crate::theme::plate_outset_px(look.material, scale);
    let plate = inflate(content, pad);
    let corner = (look.corners.radius * scale)
        .round()
        .min(content.width() as f32 * 0.5)
        .min(content.height() as f32 * 0.5);
    let mut clock = FadeClock::idle();
    clock.retarget(1.0, Duration::from_millis(MENU_FADE_MS));
    let mut state = MenuState {
        rows,
        tops: measured.tops,
        row_h: measured.row_h,
        sep_h: measured.sep_h,
        pad_x: measured.pad_x,
        width: content.width().max(1),
        height: content.height().max(1),
        origin_x: content.left,
        origin_y: content.top,
        scale,
        hot: None,
        callback: Some(Box::new(on_select)),
        closing: false,
        close_at: None,
        seen_active: false,
        opened_at: Instant::now(),
        armed: false,
        synced: false,
        dirty: true,
        pixels: Vec::new(),
        alpha_applied: None,
        clock,
        material: look.material,
        fonts: look.fonts,
        corners: look.corners,
        spacing: look.spacing,
    };
    state.hot = first_enabled(&state.rows);

    unsafe {
        let h_inst = GetModuleHandleW(None).context("GetModuleHandleW")?;
        let class_name = w!("LiquidGlassMenu");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(menu_wndproc),
            hInstance: h_inst.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let ptr = &mut state as *mut MenuState;
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            class_name,
            w!(""),
            WS_POPUP,
            state.origin_x,
            state.origin_y,
            state.width,
            state.height,
            None,
            None,
            Some(h_inst.into()),
            Some(ptr.cast()),
        )
        .context("CreateWindowExW glass menu")?;
        crate::win32::register_bar_hwnd(hwnd.0 as isize);
        bridge::publish_open(PlateRequest {
            plate,
            content,
            corner_px: corner,
            corner_power: state.corners.power,
            scale,
            content_hwnd: hwnd.0 as isize,
            material: state.material,
        });
        present(hwnd, &mut state);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = AllowSetForegroundWindow(0xFFFF_FFFF);
        if SetForegroundWindow(hwnd).as_bool() {
            state.seen_active = true;
        }
        let _ = SetTimer(Some(hwnd), TIMER_TICK, 16, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = KillTimer(Some(hwnd), TIMER_TICK);
    }
    Ok(())
}

struct Measured {
    width: i32,
    height: i32,
    tops: Vec<i32>,
    row_h: i32,
    sep_h: i32,
    pad_x: i32,
}

fn measure(
    rows: &[GlassRow],
    fonts: &MenuFonts,
    scale: f32,
    spacing: MenuSpacing,
) -> Result<Measured> {
    let mut max_text = 0i32;
    for row in rows {
        if row.separator {
            continue;
        }
        let (width, _) = text::text_size(&display_label(row), fonts, scale)?;
        max_text = max_text.max(width);
    }
    let pad_x = (spacing.pad_x * scale).round().max(1.0) as i32;
    let pad_y = (spacing.pad_y * scale).round().max(1.0) as i32;
    let row_h = (spacing.row * scale).round().max(1.0) as i32;
    let sep_h = (spacing.separator * scale).round().max(1.0) as i32;
    let min_w = (220.0 * scale).round() as i32;
    let max_w = (420.0 * scale).round() as i32;
    let width = (max_text + pad_x * 2).clamp(min_w, max_w.max(min_w));
    let mut height = pad_y;
    let mut tops = Vec::with_capacity(rows.len());
    for row in rows {
        tops.push(height);
        height += if row.separator { sep_h } else { row_h };
    }
    height += pad_y;
    Ok(Measured {
        width,
        height: height.max(1),
        tops,
        row_h,
        sep_h,
        pad_x,
    })
}

fn work_area(anchor: &MenuAnchor) -> PhysRect {
    let x = anchor.button.left + anchor.button.width() / 2;
    crate::win32::work_area_at(x, anchor.bar_top).unwrap_or(PhysRect {
        left: anchor.button.left - 4000,
        top: anchor.bar_top - 4000,
        right: anchor.button.right + 4000,
        bottom: anchor.bar_top.max(anchor.button.bottom),
    })
}

fn first_enabled(rows: &[GlassRow]) -> Option<usize> {
    rows.iter().position(|row| !row.separator && row.enabled)
}

fn display_label(row: &GlassRow) -> String {
    if row.checked {
        format!("✓  {}", row.label)
    } else {
        row.label.clone()
    }
}

fn begin_close(state: &mut MenuState) {
    if state.closing {
        return;
    }
    state.closing = true;
    state.close_at = Some(Instant::now());
    state
        .clock
        .retarget(0.0, Duration::from_millis(MENU_FADE_MS));
    bridge::publish_close();
}

fn activate(state: &mut MenuState) {
    if state.closing {
        return;
    }
    let Some(index) = state.hot else {
        return;
    };
    let row = &state.rows[index];
    if row.separator || !row.enabled {
        return;
    }
    let id = row.id;
    if let Some(callback) = state.callback.take() {
        callback(id);
    }
    begin_close(state);
}

fn move_hot(state: &mut MenuState, dir: i32) {
    let count = state.rows.len() as i32;
    if count == 0 {
        return;
    }
    let mut index = state
        .hot
        .map(|hot| hot as i32)
        .unwrap_or(if dir > 0 { -1 } else { count });
    for _ in 0..count {
        index = (index + dir).rem_euclid(count);
        let row = &state.rows[index as usize];
        if !row.separator && row.enabled {
            state.hot = Some(index as usize);
            state.dirty = true;
            return;
        }
    }
}

fn hit_rows(state: &MenuState) -> Vec<HitRow> {
    state
        .rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let top = state.tops.get(index).copied().unwrap_or(0);
            let height = if row.separator {
                state.sep_h
            } else {
                state.row_h
            };
            HitRow {
                top,
                bottom: top + height,
                kind: if row.separator {
                    RowKind::Separator
                } else {
                    RowKind::Item
                },
                enabled: row.enabled,
            }
        })
        .collect()
}

fn row_hover(state: &MenuState, y: i32) -> Option<usize> {
    hover_row(&hit_rows(state), y)
}

fn point_of(lparam: LPARAM) -> (i32, i32) {
    let packed = lparam.0 as u32;
    let x = packed as i16 as i32;
    let y = (packed >> 16) as i16 as i32;
    (x, y)
}

fn current_alpha(state: &mut MenuState) -> u8 {
    let bridge_opacity = bridge::opacity();
    if bridge_opacity > 0.04 {
        state.synced = true;
    }
    let opacity = if state.synced {
        state.clock.value().min(bridge_opacity)
    } else {
        state.clock.value()
    };
    (opacity * 255.0).round().clamp(0.0, 255.0) as u8
}

fn outside_pressed(state: &MenuState) -> bool {
    let left = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 };
    let right = unsafe { GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0 };
    if !left && !right {
        return false;
    }
    let mut cursor = POINT::default();
    if unsafe { GetCursorPos(&mut cursor) }.is_err() {
        return false;
    }
    let rect = RECT {
        left: state.origin_x,
        top: state.origin_y,
        right: state.origin_x + state.width,
        bottom: state.origin_y + state.height,
    };
    cursor.x < rect.left || cursor.x >= rect.right || cursor.y < rect.top || cursor.y >= rect.bottom
}

unsafe fn present(hwnd: HWND, state: &mut MenuState) {
    if state.dirty || state.pixels.len() != (state.width * state.height) as usize {
        state.pixels = rasterize(state);
        state.dirty = false;
        state.alpha_applied = None;
    }
    let alpha = current_alpha(state);
    if state.alpha_applied == Some(alpha) {
        return;
    }
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let info = dib_info(state.width, state.height);
        let Ok(dib) = CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0)
        else {
            let _ = DeleteDC(mem);
            ReleaseDC(None, screen);
            return;
        };
        if !bits.is_null() {
            std::ptr::copy_nonoverlapping(
                state.pixels.as_ptr(),
                bits as *mut u32,
                state.pixels.len(),
            );
        }
        let old = SelectObject(mem, dib.into());
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = UpdateLayeredWindow(
            hwnd,
            None,
            Some(&POINT {
                x: state.origin_x,
                y: state.origin_y,
            }),
            Some(&SIZE {
                cx: state.width,
                cy: state.height,
            }),
            Some(mem),
            Some(&POINT { x: 0, y: 0 }),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
        let _ = SelectObject(mem, old);
        let _ = DeleteObject(dib.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        state.alpha_applied = Some(alpha);
    }
}

fn dib_info(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [windows::Win32::Graphics::Gdi::RGBQUAD::default()],
    }
}

fn rasterize(state: &MenuState) -> Vec<u32> {
    let width = state.width.max(1);
    let height = state.height.max(1);
    let mut pixels = vec![0u32; (width * height) as usize];
    if let Some(hot) = state.hot {
        if let Some(top) = state.tops.get(hot).copied() {
            let inset_x = (state.spacing.hover_inset_x * state.scale).round() as i32;
            let inset_y = (state.spacing.hover_inset_y * state.scale).round() as i32;
            let radius = crate::theme::control_corner_radius() * state.scale;
            fill_round_rect(
                &mut pixels,
                width,
                height,
                inset_x,
                top + inset_y,
                width - inset_x,
                top + state.row_h - inset_y,
                radius,
                state.corners.power,
                premultiply(crate::theme::with_strength(
                    state.material.hover,
                    state.material.hover_strength,
                )),
            );
        }
    }
    let sep = premultiply(state.material.separator);
    for (index, row) in state.rows.iter().enumerate() {
        if !row.separator {
            continue;
        }
        let Some(top) = state.tops.get(index).copied() else {
            continue;
        };
        let y = top + state.sep_h / 2;
        fill_rect(
            &mut pixels,
            width,
            height,
            state.pad_x,
            y,
            width - state.pad_x,
            y + (state.scale).round().max(1.0) as i32,
            sep,
        );
    }
    let line_h = text::text_size("Mg", &state.fonts, state.scale)
        .map(|(_, height)| height)
        .unwrap_or(state.row_h);
    let mut labels = Vec::new();
    for (index, row) in state.rows.iter().enumerate() {
        if row.separator {
            continue;
        }
        let Some(top) = state.tops.get(index).copied() else {
            continue;
        };
        let color = if row.enabled {
            state.material.text
        } else {
            state.material.text_disabled
        };
        let text = display_label(row);
        let y = top + (state.row_h - line_h).max(0) / 2;
        labels.push(LabelPaint {
            text,
            x: state.pad_x as f32,
            y: y as f32,
            color,
        });
    }
    if let Err(err) = text::paint_labels(
        &mut pixels,
        width,
        height,
        &labels,
        &state.fonts,
        state.scale,
    ) {
        log::warn!("menu text failed: {err:#}");
    }
    pixels
}

fn premultiply(rgba: u32) -> u32 {
    let r = (rgba >> 24) & 0xff;
    let g = (rgba >> 16) & 0xff;
    let b = (rgba >> 8) & 0xff;
    let a = rgba & 0xff;
    let b = b * a / 255;
    let g = g * a / 255;
    let r = r * a / 255;
    b | (g << 8) | (r << 16) | (a << 24)
}

fn over(src: u32, dst: u32) -> u32 {
    let sa = src >> 24;
    let inv = 255 - sa;
    let channel = |src_c: u32, dst_c: u32| src_c + dst_c * inv / 255;
    let b = channel(src & 0xff, dst & 0xff);
    let g = channel((src >> 8) & 0xff, (dst >> 8) & 0xff);
    let r = channel((src >> 16) & 0xff, (dst >> 16) & 0xff);
    let a = sa + ((dst >> 24) * inv / 255);
    b | (g << 8) | (r << 16) | (a << 24)
}

fn fill_rect(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    l: i32,
    t: i32,
    r: i32,
    b: i32,
    color: u32,
) {
    let l = l.max(0);
    let t = t.max(0);
    let r = r.min(width);
    let b = b.min(height);
    for y in t..b {
        for x in l..r {
            let dst = pixels[(y * width + x) as usize];
            pixels[(y * width + x) as usize] = over(color, dst);
        }
    }
}

fn fill_round_rect(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    radius: f32,
    power: f32,
    color: u32,
) {
    let left = left.max(0);
    let top = top.max(0);
    let right = right.min(width);
    let bottom = bottom.min(height);
    if right <= left || bottom <= top {
        return;
    }
    for y in top..bottom {
        for x in left..right {
            if !crate::theme::in_squircle(
                x as f32 + 0.5,
                y as f32 + 0.5,
                left as f32,
                top as f32,
                right as f32,
                bottom as f32,
                radius,
                power,
            ) {
                continue;
            }
            let dst = pixels[(y * width + x) as usize];
            pixels[(y * width + x) as usize] = over(color, dst);
        }
    }
}

fn set_hover(hwnd: HWND, state: &mut MenuState, next: Option<usize>) {
    if state.hot == next {
        return;
    }
    state.hot = next;
    state.dirty = true;
    unsafe {
        present(hwnd, state);
    }
}

fn track_leave(hwnd: HWND) {
    let mut event = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe {
        let _ = TrackMouseEvent(&mut event);
    }
}

fn refresh_hover_from_cursor(hwnd: HWND, state: &mut MenuState) {
    let mut cursor = POINT::default();
    if unsafe { GetCursorPos(&mut cursor) }.is_err() {
        return;
    }
    let inside = cursor.x >= state.origin_x
        && cursor.x < state.origin_x + state.width
        && cursor.y >= state.origin_y
        && cursor.y < state.origin_y + state.height;
    if !inside {
        set_hover(hwnd, state, None);
        return;
    }
    let mut client = cursor;
    unsafe {
        let _ = ScreenToClient(hwnd, &mut client);
    }
    set_hover(hwnd, state, row_hover(state, client.y));
}

fn finish_if_faded(hwnd: HWND, state: &mut MenuState) {
    let Some(started) = state.close_at else {
        return;
    };
    let elapsed = started.elapsed();
    let faded = current_alpha(state) == 0 && elapsed.as_millis() > 140;
    let fullscreen = crate::taskbar::fullscreen::is_fullscreen_hidden();
    if fullscreen || faded || elapsed.as_millis() > 400 {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}

unsafe extern "system" fn menu_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let created = &*(lparam.0 as *const CREATESTRUCTW);
            let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, created.lpCreateParams as isize);
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut MenuState;
        if state.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let state = &mut *state;
        match msg {
            WM_MOUSEMOVE => {
                track_leave(hwnd);
                let (_, y) = point_of(lparam);
                set_hover(hwnd, state, row_hover(state, y));
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                set_hover(hwnd, state, None);
                LRESULT(0)
            }
            WM_LBUTTONUP | WM_RBUTTONUP => {
                let (_, y) = point_of(lparam);
                let next = row_hover(state, y);
                set_hover(hwnd, state, next);
                if next.is_some() {
                    activate(state);
                }
                present(hwnd, state);
                LRESULT(0)
            }
            WM_KEYDOWN => {
                match wparam.0 as u16 {
                    value if value == VK_ESCAPE.0 => begin_close(state),
                    value if value == VK_UP.0 => move_hot(state, -1),
                    value if value == VK_DOWN.0 => move_hot(state, 1),
                    value if value == VK_RETURN.0 => activate(state),
                    _ => {}
                }
                present(hwnd, state);
                LRESULT(0)
            }
            WM_ACTIVATE => {
                let active = (wparam.0 & 0xffff) as u16;
                if active == WA_INACTIVE as u16 {
                    if state.seen_active && state.opened_at.elapsed().as_millis() > 120 {
                        begin_close(state);
                    }
                } else {
                    state.seen_active = true;
                }
                LRESULT(0)
            }
            WM_TIMER => {
                if crate::taskbar::fullscreen::is_fullscreen_hidden() {
                    begin_close(state);
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                let left = GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0;
                let right = GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0;
                if !state.armed {
                    if !left && !right {
                        state.armed = true;
                    }
                } else if outside_pressed(state) || bridge::is_closing() && state.seen_active {
                    begin_close(state);
                }
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                refresh_hover_from_cursor(hwnd, state);
                present(hwnd, state);
                finish_if_faded(hwnd, state);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

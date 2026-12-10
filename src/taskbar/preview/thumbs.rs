//! Pooled Win32 DWM thumbnail carrier windows (`LiquidGlassPreviewThumb`) with Win11 rounded corners.

use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::{
            Dwm::{
                DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION,
                DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE, DWMWA_BORDER_COLOR,
                DWMWA_COLOR_NONE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
                DwmQueryThumbnailSourceSize, DwmRegisterThumbnail, DwmSetWindowAttribute,
                DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
            },
            Gdi::{BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, PAINTSTRUCT},
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, GW_HWNDPREV, GetWindow, HTTRANSPARENT, HWND_TOPMOST,
            IsWindow, LWA_ALPHA, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
            SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowPos, ShowWindow,
            WDA_EXCLUDEFROMCAPTURE, WM_NCHITTEST, WM_PAINT, WS_EX_LAYERED, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
        },
    },
    core::w,
};

use super::layout::{LocalRect, fit_thumbnail_rect};
use crate::layout::PhysRect;

pub(super) struct ThumbWindow {
    pub(super) hwnd: HWND,
    hthum: isize,
    src_hwnd: isize,
    pub(super) visible: bool,
    last_alpha: u8,
    screen_rect: PhysRect,
}

impl ThumbWindow {
    pub(super) fn create(h_inst: HINSTANCE) -> Option<Self> {
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_TRANSPARENT
                    | WS_EX_LAYERED,
                w!("LiquidGlassPreviewThumb"),
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(h_inst),
                None,
            )
            .ok()?;

            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);

            let corner_pref = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &corner_pref as *const _ as *const _,
                std::mem::size_of_val(&corner_pref) as u32,
            );
            let border_none = DWMWA_COLOR_NONE;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                &border_none as *const _ as *const _,
                std::mem::size_of_val(&border_none) as u32,
            );

            Some(Self {
                hwnd,
                hthum: 0,
                src_hwnd: 0,
                visible: false,
                last_alpha: 0,
                screen_rect: PhysRect {
                    left: 0,
                    top: 0,
                    right: 1,
                    bottom: 1,
                },
            })
        }
    }

    pub(super) fn detach(&mut self) {
        unsafe {
            // Hide the carrier window BEFORE unregistering its DWM thumbnail so the
            // dark GDI paint brush can never flash for a composition frame.
            if self.visible {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                self.visible = false;
            }
            if self.hthum != 0 {
                let _ = DwmUnregisterThumbnail(self.hthum);
                self.hthum = 0;
            }
            self.src_hwnd = 0;
            self.last_alpha = 0;
        }
    }

    /// Registers (or reuses) `src_hwnd` onto this pooled carrier and queries its live DWM size
    /// without showing or positioning the window yet.
    pub(super) fn probe_source(&mut self, src_hwnd_raw: isize) -> Option<(i32, i32)> {
        let src = HWND(src_hwnd_raw as *mut core::ffi::c_void);
        if src_hwnd_raw == 0 || unsafe { !IsWindow(Some(src)).as_bool() } {
            self.detach();
            return None;
        }

        if self.src_hwnd != src_hwnd_raw || self.hthum == 0 {
            if self.hthum != 0 {
                unsafe {
                    let _ = DwmUnregisterThumbnail(self.hthum);
                }
                self.hthum = 0;
            }
            match unsafe { DwmRegisterThumbnail(self.hwnd, src) } {
                Ok(h) => {
                    self.hthum = h;
                    self.src_hwnd = src_hwnd_raw;
                }
                Err(_) => {
                    self.detach();
                    return None;
                }
            }
        }

        let size = match unsafe { DwmQueryThumbnailSourceSize(self.hthum) } {
            Ok(sz) if sz.cx > 0 && sz.cy > 0 => sz,
            _ => {
                self.detach();
                return None;
            }
        };
        Some((size.cx, size.cy))
    }

    /// Fits the already-probed DWM thumbnail inside `well_local` and shows the carrier window.
    pub(super) fn place_in_well(
        &mut self,
        source_size: Option<(i32, i32)>,
        well_local: LocalRect,
        content_origin: (i32, i32),
        initial_alpha: u8,
    ) -> bool {
        let Some((src_w, src_h)) = source_size else {
            self.detach();
            return false;
        };
        if self.hthum == 0 {
            self.detach();
            return false;
        }
        let Some(fit_local) = fit_thumbnail_rect(well_local, src_w, src_h) else {
            self.detach();
            return false;
        };
        let screen_rect = fit_local.offset(content_origin.0, content_origin.1);
        let w = screen_rect.width().max(1);
        let h = screen_rect.height().max(1);

        unsafe {
            let props = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION
                    | DWM_TNP_OPACITY
                    | DWM_TNP_VISIBLE
                    | DWM_TNP_SOURCECLIENTAREAONLY,
                rcDestination: RECT {
                    left: 0,
                    top: 0,
                    right: w,
                    bottom: h,
                },
                rcSource: RECT::default(),
                opacity: 255,
                fVisible: true.into(),
                fSourceClientAreaOnly: false.into(),
            };
            if DwmUpdateThumbnailProperties(self.hthum, &props).is_err() {
                self.detach();
                return false;
            }
            self.screen_rect = screen_rect;
            let _ = SetLayeredWindowAttributes(self.hwnd, COLORREF(0), initial_alpha, LWA_ALPHA);
            self.last_alpha = initial_alpha;
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                screen_rect.left,
                screen_rect.top,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            self.visible = true;
        }
        true
    }

    pub(super) fn set_alpha(&mut self, alpha: u8) {
        if !self.visible || self.last_alpha == alpha {
            return;
        }
        unsafe {
            let _ = SetLayeredWindowAttributes(self.hwnd, COLORREF(0), alpha, LWA_ALPHA);
        }
        self.last_alpha = alpha;
    }

    pub(super) fn bring_to_topmost(&self) {
        if !self.visible {
            return;
        }
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}

pub(super) fn ensure_thumb_pool(thumbs: &mut Vec<ThumbWindow>, h_inst: HINSTANCE, needed: usize) {
    while thumbs.len() < needed {
        let Some(tw) = ThumbWindow::create(h_inst) else {
            break;
        };
        thumbs.push(tw);
    }
}

/// Ensures every visible thumbnail carrier sits above `hit_hwnd` in Z-order without
/// issuing redundant `SetWindowPos` calls when they are already stacked above it.
pub(super) fn ensure_thumbs_above_hit(thumbs: &[ThumbWindow], hit_hwnd: HWND) {
    let any_visible = thumbs.iter().any(|t| t.visible);
    if !any_visible {
        return;
    }
    let mut above_hit = Vec::with_capacity(thumbs.len());
    unsafe {
        let mut cur = hit_hwnd;
        for _ in 0..32 {
            let Ok(prev) = GetWindow(cur, GW_HWNDPREV) else {
                break;
            };
            if prev.0.is_null() {
                break;
            }
            above_hit.push(prev.0 as isize);
            cur = prev;
        }
    }
    for thumb in thumbs {
        if thumb.visible && !above_hit.contains(&(thumb.hwnd.0 as isize)) {
            thumb.bring_to_topmost();
        }
    }
}

pub(super) unsafe extern "system" fn thumb_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_PAINT => unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let brush = CreateSolidBrush(COLORREF(0x00161412));
            let _ = FillRect(hdc, &ps.rcPaint, brush);
            let _ = DeleteObject(brush.into());
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

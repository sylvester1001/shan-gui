use gpui::{Bounds, Pixels, Point, Size, px};

#[cfg(target_os = "windows")]
use windows::Win32::{
    Foundation::{POINT, RECT},
    Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint},
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        WindowsAndMessaging::{
            SPI_GETWORKAREA, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
        },
    },
};

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub enum WidthMode {
    FullWidth { margin_x: f32 },
    Centered { width: f32 },
}

#[derive(Clone, Copy, Debug)]
pub struct BarLayout {
    pub mode: WidthMode,
    pub height: f32,
    #[allow(dead_code)]
    pub corner_radius: f32,
    pub gap_above_taskbar: f32,
    #[allow(dead_code)]
    pub shadow_margin: f32,
}

impl Default for BarLayout {
    fn default() -> Self {
        Self {
            mode: WidthMode::FullWidth { margin_x: 12.0 },
            height: 60.0,
            corner_radius: 18.0,
            gap_above_taskbar: 8.0,
            shadow_margin: 24.0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PhysRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl PhysRect {
    pub fn width(self) -> i32 {
        (self.right - self.left).max(1)
    }

    pub fn height(self) -> i32 {
        (self.bottom - self.top).max(1)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ResolvedGeometry {
    pub scale_factor: f32,
    pub bar_phys: PhysRect,
    #[allow(dead_code)]
    pub glass_phys: PhysRect,
    pub bar_logical: Bounds<Pixels>,
}

pub fn resolve_geometry(layout: &BarLayout) -> ResolvedGeometry {
    let (work_left, work_top, work_right, work_bottom, scale_factor) = query_work_area_and_dpi();

    let work_w_logical = (work_right - work_left) as f32 / scale_factor;
    let work_b_logical = work_bottom as f32 / scale_factor;
    let work_l_logical = work_left as f32 / scale_factor;
    let _work_t_logical = work_top as f32 / scale_factor;

    let (bar_left_l, bar_width_l) = match layout.mode {
        WidthMode::FullWidth { margin_x } => (
            work_l_logical + margin_x,
            (work_w_logical - margin_x * 2.0).max(120.0),
        ),
        WidthMode::Centered { width } => {
            let w = width.min(work_w_logical - 24.0).max(120.0);
            (work_l_logical + (work_w_logical - w) * 0.5, w)
        }
    };

    let bar_top_l = work_b_logical - layout.gap_above_taskbar - layout.height;
    let bar_bottom_l = work_b_logical - layout.gap_above_taskbar;

    let bar_phys = PhysRect {
        left: (bar_left_l * scale_factor).round() as i32,
        top: (bar_top_l * scale_factor).round() as i32,
        right: ((bar_left_l + bar_width_l) * scale_factor).round() as i32,
        bottom: (bar_bottom_l * scale_factor).round() as i32,
    };

    let pad_px = (layout.shadow_margin * scale_factor).round() as i32;
    let glass_phys = PhysRect {
        left: bar_phys.left - pad_px,
        top: bar_phys.top - pad_px,
        right: bar_phys.right + pad_px,
        bottom: bar_phys.bottom + pad_px,
    };

    let bar_logical = Bounds {
        origin: Point {
            x: px(bar_left_l),
            y: px(bar_top_l),
        },
        size: Size {
            width: px(bar_width_l),
            height: px(layout.height),
        },
    };

    ResolvedGeometry {
        scale_factor,
        bar_phys,
        glass_phys,
        bar_logical,
    }
}

#[cfg(target_os = "windows")]
fn query_work_area_and_dpi() -> (i32, i32, i32, i32, f32) {
    unsafe {
        let mut rc = RECT::default();
        let ok = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut rc as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok();

        let (l, t, r, b) = if ok {
            (rc.left, rc.top, rc.right, rc.bottom)
        } else {
            (0, 0, 1920, 1032)
        };

        let hmon = MonitorFromPoint(POINT { x: l + 10, y: t + 10 }, MONITOR_DEFAULTTOPRIMARY);
        let mut dpi_x: u32 = 96;
        let mut dpi_y: u32 = 96;
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        let scale = if dpi_x > 0 { dpi_x as f32 / 96.0 } else { 1.0 };
        (l, t, r, b, scale)
    }
}

#[cfg(not(target_os = "windows"))]
fn query_work_area_and_dpi() -> (i32, i32, i32, i32, f32) {
    (0, 0, 1920, 1032, 1.0)
}

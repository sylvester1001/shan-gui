use gpui::{Bounds, Pixels, Point, Size, px};

#[cfg(target_os = "windows")]
use windows::Win32::{
    Foundation::{POINT, RECT},
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint},
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        WindowsAndMessaging::{
            SPI_GETWORKAREA, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
        },
    },
};

use crate::config::BarConfig;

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
    #[allow(dead_code)]
    pub flush_bottom_left: bool,
}

impl Default for BarLayout {
    fn default() -> Self {
        Self {
            mode: WidthMode::FullWidth { margin_x: 12.0 },
            height: 60.0,
            corner_radius: crate::theme::corners().radius,
            gap_above_taskbar: 8.0,
            shadow_margin: 24.0,
            flush_bottom_left: false,
        }
    }
}

impl BarLayout {
    pub fn from_config(cfg: &BarConfig) -> Self {
        let margin_x = if cfg.flush_bottom_left {
            0.0
        } else {
            cfg.edge_margin_x.max(0.0)
        };
        let gap_bottom = if cfg.flush_bottom_left {
            0.0
        } else {
            cfg.edge_margin_bottom.max(0.0)
        };
        Self {
            mode: WidthMode::FullWidth { margin_x },
            gap_above_taskbar: gap_bottom,
            flush_bottom_left: cfg.flush_bottom_left,
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

/// Fixed transparent headroom (logical dp) reserved above the visible `60dp` glass bar inside
/// `ui_hwnd` so magnified Dock/merged icons can smoothly overflow past the top rim without
/// resizing the HWND or rebuilding the SwapChain. `SetWindowRgn` excludes this band except
/// over actively protruding icon heads so maximized windows underneath remain 100% interactive.
pub const BAR_OVERFLOW_TOP_DP: f32 = 42.0;

#[derive(Clone, Copy, Debug)]
pub struct ResolvedGeometry {
    pub scale_factor: f32,
    pub bar_phys: PhysRect,
    #[allow(dead_code)]
    pub glass_phys: PhysRect,
    pub bar_logical: Bounds<Pixels>,
    /// Physical-pixel height of the transparent top overflow band inside `ui_hwnd`.
    pub overflow_top_phys: i32,
    /// Exact logical height of the top overflow band (`overflow_top_phys / scale_factor`).
    pub overflow_top_logical: f32,
    /// Full physical client rect of `ui_hwnd` (extends `overflow_top_phys` above `bar_phys`).
    pub ui_phys: PhysRect,
    /// Full logical bounds of `ui_hwnd` passed to GPUI `WindowOptions`.
    pub ui_logical: Bounds<Pixels>,
    pub target_workarea: Option<PhysRect>,
}

pub fn resolve_geometry(layout: &BarLayout, config: &BarConfig) -> ResolvedGeometry {
    if config.replace_taskbar {
        let (l, t, r, b, scale) = query_monitor_and_dpi();
        let bounds = PhysRect {
            left: l,
            top: t,
            right: r,
            bottom: b,
        };
        resolve_geometry_from_bounds(layout, bounds, scale, Some(config.workarea_gap))
    } else {
        let (l, t, r, b, scale) = query_work_area_and_dpi();
        let bounds = PhysRect {
            left: l,
            top: t,
            right: r,
            bottom: b,
        };
        resolve_geometry_from_bounds(layout, bounds, scale, None)
    }
}

pub fn resolve_geometry_from_bounds(
    layout: &BarLayout,
    anchor_bounds: PhysRect,
    scale_factor: f32,
    workarea_gap_logical: Option<f32>,
) -> ResolvedGeometry {
    let work_w_logical = (anchor_bounds.right - anchor_bounds.left) as f32 / scale_factor;
    let work_b_logical = anchor_bounds.bottom as f32 / scale_factor;
    let work_l_logical = anchor_bounds.left as f32 / scale_factor;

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

    let overflow_top_phys = (BAR_OVERFLOW_TOP_DP * scale_factor).round() as i32;
    let overflow_top_logical = overflow_top_phys as f32 / scale_factor;
    let ui_phys = PhysRect {
        left: bar_phys.left,
        top: bar_phys.top - overflow_top_phys,
        right: bar_phys.right,
        bottom: bar_phys.bottom,
    };
    let ui_logical = Bounds {
        origin: Point {
            x: px(bar_left_l),
            y: px(bar_top_l - overflow_top_logical),
        },
        size: Size {
            width: px(bar_width_l),
            height: px(layout.height + overflow_top_logical),
        },
    };

    let target_workarea = workarea_gap_logical.map(|gap_l| {
        let gap_px = (gap_l.max(0.0) * scale_factor).round() as i32;
        PhysRect {
            left: anchor_bounds.left,
            top: anchor_bounds.top,
            right: anchor_bounds.right,
            bottom: (bar_phys.top - gap_px).max(anchor_bounds.top + 100),
        }
    });

    ResolvedGeometry {
        scale_factor,
        bar_phys,
        glass_phys,
        bar_logical,
        overflow_top_phys,
        overflow_top_logical,
        ui_phys,
        ui_logical,
        target_workarea,
    }
}

#[cfg(target_os = "windows")]
fn query_monitor_and_dpi() -> (i32, i32, i32, i32, f32) {
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let (l, t, r, b) = if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            (
                mi.rcMonitor.left,
                mi.rcMonitor.top,
                mi.rcMonitor.right,
                mi.rcMonitor.bottom,
            )
        } else {
            (0, 0, 1920, 1080)
        };

        let mut dpi_x: u32 = 96;
        let mut dpi_y: u32 = 96;
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        let scale = if dpi_x > 0 { dpi_x as f32 / 96.0 } else { 1.0 };
        (l, t, r, b, scale)
    }
}

#[cfg(not(target_os = "windows"))]
fn query_monitor_and_dpi() -> (i32, i32, i32, i32, f32) {
    (0, 0, 1920, 1080, 1.0)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_bottom_replace_geometry_and_workarea() {
        let cfg = BarConfig::default();
        let layout = BarLayout::from_config(&cfg);
        let monitor = PhysRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let geom = resolve_geometry_from_bounds(&layout, monitor, 1.0, Some(cfg.workarea_gap));
        assert_eq!(
            geom.bar_phys,
            PhysRect {
                left: 12,
                top: 1012,
                right: 1908,
                bottom: 1072,
            }
        );
        assert_eq!(
            geom.target_workarea,
            Some(PhysRect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1012,
            })
        );
    }

    #[test]
    fn flush_bottom_left_snaps_to_corner() {
        let cfg = BarConfig {
            flush_bottom_left: true,
            workarea_gap: 6.0,
            ..BarConfig::default()
        };
        let layout = BarLayout::from_config(&cfg);
        let monitor = PhysRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let geom = resolve_geometry_from_bounds(&layout, monitor, 1.0, Some(cfg.workarea_gap));
        assert_eq!(
            geom.bar_phys,
            PhysRect {
                left: 0,
                top: 1020,
                right: 1920,
                bottom: 1080,
            }
        );
        assert_eq!(
            geom.target_workarea,
            Some(PhysRect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1014,
            })
        );
    }
}

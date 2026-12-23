use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use gpui::{Bounds, Pixels, Point, Size, px};

#[cfg(target_os = "windows")]
use windows::{
    Win32::{
        Foundation::{LPARAM, POINT, RECT},
        Graphics::Gdi::{
            EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY,
            MONITORINFO, MonitorFromPoint,
        },
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::MONITORINFOF_PRIMARY,
        },
    },
    core::BOOL,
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

/// Physical-pixel geometry and DPI scale of a single display monitor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MonitorSpec {
    pub hmon_raw: isize,
    pub bounds_phys: PhysRect,
    pub work_area_phys: PhysRect,
    pub scale_factor: f32,
    pub is_primary: bool,
}

/// Classification of a live display-topology transition relative to the previous snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayTopologyChange {
    Unchanged,
    SecondaryOnly,
    PrimaryChanged,
}

/// Comparable snapshot of the primary monitor rect/DPI plus all secondary monitor rects.
///
/// Allows runtime display-change handling to distinguish no-op events, secondary-only
/// plug/unplug changes (handled in-place without restarting), and primary geometry/DPI
/// changes (handled via a debounced clean self-relaunch).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayTopologySignature {
    pub primary_bounds: PhysRect,
    pub primary_scale_milli: u32,
    pub secondary_bounds: Vec<PhysRect>,
}

fn scale_to_milli(scale_factor: f32) -> u32 {
    if scale_factor.is_finite() && scale_factor > 0.0 {
        (scale_factor * 1000.0).round() as u32
    } else {
        1000
    }
}

impl DisplayTopologySignature {
    pub fn from_monitors(monitors: &[MonitorSpec]) -> Self {
        let primary_idx = monitors
            .iter()
            .position(|m| m.is_primary)
            .or_else(|| (!monitors.is_empty()).then_some(0));

        let Some(p_idx) = primary_idx else {
            return Self {
                primary_bounds: PhysRect {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
                primary_scale_milli: 1000,
                secondary_bounds: Vec::new(),
            };
        };

        let primary = monitors[p_idx];
        let mut secondary_bounds: Vec<PhysRect> = monitors
            .iter()
            .enumerate()
            .filter(|(idx, _)| *idx != p_idx)
            .map(|(_, m)| m.bounds_phys)
            .collect();
        secondary_bounds.sort_by_key(|r| (r.left, r.top, r.right, r.bottom));

        Self {
            primary_bounds: primary.bounds_phys,
            primary_scale_milli: scale_to_milli(primary.scale_factor),
            secondary_bounds,
        }
    }

    pub fn capture_current() -> Self {
        Self::from_monitors(&enumerate_monitors())
    }

    pub fn classify_change(&self, next: &Self) -> DisplayTopologyChange {
        if self.primary_bounds != next.primary_bounds
            || self.primary_scale_milli != next.primary_scale_milli
        {
            DisplayTopologyChange::PrimaryChanged
        } else if self.secondary_bounds != next.secondary_bounds {
            DisplayTopologyChange::SecondaryOnly
        } else {
            DisplayTopologyChange::Unchanged
        }
    }
}

static DISPLAY_CHANGE_EPOCH: OnceLock<Instant> = OnceLock::new();
/// Monotonic milliseconds (+1) of the most recent display/DPI change message; `0` = none pending.
static DISPLAY_CHANGE_AT_MS: AtomicU64 = AtomicU64::new(0);

fn display_change_now_ms() -> u64 {
    let epoch = DISPLAY_CHANGE_EPOCH.get_or_init(Instant::now);
    (epoch.elapsed().as_millis() as u64).saturating_add(1)
}

pub(crate) fn should_fire_debounced_change(recorded_ms: u64, now_ms: u64, debounce_ms: u64) -> bool {
    recorded_ms != 0 && now_ms.saturating_sub(recorded_ms) >= debounce_ms
}

/// Records that Windows reported a display topology or DPI change (`WM_DISPLAYCHANGE` /
/// `WM_DPICHANGED`). Repeated bursts refresh the timestamp so the UI poll loop acts once
/// the transition settles after its debounce window.
pub fn notify_display_topology_changed() {
    DISPLAY_CHANGE_AT_MS.store(display_change_now_ms(), Ordering::Release);
}

/// Consumes a pending display topology change once at least `debounce_ms` have elapsed
/// since the latest `notify_display_topology_changed()` call.
pub fn take_debounced_display_topology_change(debounce_ms: u64) -> bool {
    let recorded = DISPLAY_CHANGE_AT_MS.load(Ordering::Acquire);
    let now = display_change_now_ms();
    if !should_fire_debounced_change(recorded, now, debounce_ms) {
        return false;
    }
    DISPLAY_CHANGE_AT_MS
        .compare_exchange(recorded, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

pub fn resolve_geometry_for_monitor(
    layout: &BarLayout,
    config: &BarConfig,
    monitor: &MonitorSpec,
) -> ResolvedGeometry {
    let scale = if monitor.scale_factor.is_finite() && monitor.scale_factor > 0.0 {
        monitor.scale_factor
    } else {
        1.0
    };
    if config.replace_taskbar {
        resolve_geometry_from_bounds(layout, monitor.bounds_phys, scale, Some(config.workarea_gap))
    } else {
        resolve_geometry_from_bounds(layout, monitor.work_area_phys, scale, None)
    }
}

pub fn resolve_geometry(layout: &BarLayout, config: &BarConfig) -> ResolvedGeometry {
    let primary = primary_monitor();
    resolve_geometry_for_monitor(layout, config, &primary)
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

fn sort_monitors(monitors: &mut [MonitorSpec]) {
    monitors.sort_by_key(|m| {
        (
            !m.is_primary,
            m.bounds_phys.left,
            m.bounds_phys.top,
            m.bounds_phys.right,
            m.bounds_phys.bottom,
            m.hmon_raw,
        )
    });
}

#[cfg(target_os = "windows")]
unsafe fn monitor_spec_from_hmonitor(hmon: HMONITOR) -> Option<MonitorSpec> {
    if hmon.is_invalid() {
        return None;
    }
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
        return None;
    }

    let mut dpi_x: u32 = 96;
    let mut dpi_y: u32 = 96;
    let _ = unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    let scale_factor = if dpi_x > 0 { dpi_x as f32 / 96.0 } else { 1.0 };

    Some(MonitorSpec {
        hmon_raw: hmon.0 as isize,
        bounds_phys: PhysRect {
            left: mi.rcMonitor.left,
            top: mi.rcMonitor.top,
            right: mi.rcMonitor.right,
            bottom: mi.rcMonitor.bottom,
        },
        work_area_phys: PhysRect {
            left: mi.rcWork.left,
            top: mi.rcWork.top,
            right: mi.rcWork.right,
            bottom: mi.rcWork.bottom,
        },
        scale_factor,
        is_primary: (mi.dwFlags & MONITORINFOF_PRIMARY) != 0,
    })
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn enum_monitors_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _lprc: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let monitors = unsafe { &mut *(lparam.0 as *mut Vec<MonitorSpec>) };
    if let Some(spec) = unsafe { monitor_spec_from_hmonitor(hmon) } {
        monitors.push(spec);
    }
    BOOL(1)
}

#[cfg(target_os = "windows")]
fn query_primary_monitor_fallback() -> MonitorSpec {
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        if let Some(mut spec) = monitor_spec_from_hmonitor(hmon) {
            spec.is_primary = true;
            return spec;
        }
    }
    MonitorSpec {
        hmon_raw: 0,
        bounds_phys: PhysRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        },
        work_area_phys: PhysRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        },
        scale_factor: 1.0,
        is_primary: true,
    }
}

/// Enumerates all active display monitors with physical bounds, work areas, and effective
/// per-monitor DPI scales, sorted deterministically: primary first, then by `(left, top)`.
#[cfg(target_os = "windows")]
pub fn enumerate_monitors() -> Vec<MonitorSpec> {
    let mut monitors = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitors_proc),
            LPARAM(&mut monitors as *mut Vec<MonitorSpec> as isize),
        );
    }
    if monitors.is_empty() {
        monitors.push(query_primary_monitor_fallback());
    } else {
        sort_monitors(&mut monitors);
    }
    monitors
}

#[cfg(not(target_os = "windows"))]
fn query_primary_monitor_fallback() -> MonitorSpec {
    MonitorSpec {
        hmon_raw: 0,
        bounds_phys: PhysRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        },
        work_area_phys: PhysRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        },
        scale_factor: 1.0,
        is_primary: true,
    }
}

#[cfg(not(target_os = "windows"))]
pub fn enumerate_monitors() -> Vec<MonitorSpec> {
    vec![query_primary_monitor_fallback()]
}

pub fn primary_monitor() -> MonitorSpec {
    let monitors = enumerate_monitors();
    monitors
        .iter()
        .copied()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first().copied())
        .unwrap_or_else(query_primary_monitor_fallback)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_monitor(
        hmon_raw: isize,
        left: i32,
        top: i32,
        w: i32,
        h: i32,
        taskbar_h: i32,
        scale_factor: f32,
        is_primary: bool,
    ) -> MonitorSpec {
        MonitorSpec {
            hmon_raw,
            bounds_phys: PhysRect {
                left,
                top,
                right: left + w,
                bottom: top + h,
            },
            work_area_phys: PhysRect {
                left,
                top,
                right: left + w,
                bottom: top + h - taskbar_h,
            },
            scale_factor,
            is_primary,
        }
    }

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

    #[test]
    fn resolve_geometry_for_monitor_handles_1080p_1440p_and_4k_scales() {
        let cfg = BarConfig::default();
        let layout = BarLayout::from_config(&cfg);

        // 1080p @ 100%
        let mon_1080 = make_monitor(1, 0, 0, 1920, 1080, 48, 1.0, true);
        let g1080 = resolve_geometry_for_monitor(&layout, &cfg, &mon_1080);
        assert_eq!(g1080.scale_factor, 1.0);
        assert_eq!(
            g1080.bar_phys,
            PhysRect {
                left: 12,
                top: 1012,
                right: 1908,
                bottom: 1072,
            }
        );
        assert_eq!(g1080.overflow_top_phys, 42);
        assert_eq!(
            g1080.ui_phys,
            PhysRect {
                left: 12,
                top: 970,
                right: 1908,
                bottom: 1072,
            }
        );
        assert_eq!(
            g1080.target_workarea,
            Some(PhysRect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1012,
            })
        );

        // 1440p @ 125% (margin_x=12 -> 15px, gap=8 -> 10px, height=60 -> 75px)
        let mon_1440 = make_monitor(2, 0, 0, 2560, 1440, 60, 1.25, true);
        let g1440 = resolve_geometry_for_monitor(&layout, &cfg, &mon_1440);
        assert_eq!(g1440.scale_factor, 1.25);
        assert_eq!(
            g1440.bar_phys,
            PhysRect {
                left: 15,
                top: 1355,
                right: 2545,
                bottom: 1430,
            }
        );
        assert_eq!(g1440.overflow_top_phys, 53); // (42 * 1.25).round() = 52.5 -> 53
        assert_eq!(
            g1440.ui_phys,
            PhysRect {
                left: 15,
                top: 1302,
                right: 2545,
                bottom: 1430,
            }
        );
        assert_eq!(
            g1440.target_workarea,
            Some(PhysRect {
                left: 0,
                top: 0,
                right: 2560,
                bottom: 1355,
            })
        );

        // 4K @ 150% (margin_x=12 -> 18px, gap=8 -> 12px, height=60 -> 90px, overflow=42 -> 63px)
        let mon_4k = make_monitor(3, 0, 0, 3840, 2160, 72, 1.5, true);
        let g4k = resolve_geometry_for_monitor(&layout, &cfg, &mon_4k);
        assert_eq!(g4k.scale_factor, 1.5);
        assert_eq!(
            g4k.bar_phys,
            PhysRect {
                left: 18,
                top: 2058,
                right: 3822,
                bottom: 2148,
            }
        );
        assert_eq!(g4k.overflow_top_phys, 63);
        assert_eq!(
            g4k.ui_phys,
            PhysRect {
                left: 18,
                top: 1995,
                right: 3822,
                bottom: 2148,
            }
        );
        assert_eq!(
            g4k.target_workarea,
            Some(PhysRect {
                left: 0,
                top: 0,
                right: 3840,
                bottom: 2058,
            })
        );

        // Non-replace mode anchors to work_area_phys and emits no target_workarea
        let cfg_overlay = BarConfig {
            replace_taskbar: false,
            ..BarConfig::default()
        };
        let g_overlay = resolve_geometry_for_monitor(&layout, &cfg_overlay, &mon_1080);
        assert_eq!(
            g_overlay.bar_phys,
            PhysRect {
                left: 12,
                top: 964,
                right: 1908,
                bottom: 1024,
            }
        );
        assert_eq!(g_overlay.target_workarea, None);
    }

    #[test]
    fn sort_monitors_puts_primary_first_then_left_to_right_top_to_bottom() {
        let sec_right = make_monitor(10, 1920, 0, 1920, 1080, 48, 1.0, false);
        let sec_left = make_monitor(11, -1920, 0, 1920, 1080, 48, 1.0, false);
        let sec_above = make_monitor(12, 0, -1080, 1920, 1080, 48, 1.0, false);
        let primary = make_monitor(13, 0, 0, 2560, 1440, 60, 1.25, true);

        let mut list = vec![sec_right, sec_above, sec_left, primary];
        sort_monitors(&mut list);
        assert_eq!(
            list.iter().map(|m| m.hmon_raw).collect::<Vec<_>>(),
            vec![13, 11, 12, 10]
        );
    }

    #[test]
    fn display_topology_signature_classifies_changes_accurately() {
        let primary_1080 = make_monitor(1, 0, 0, 1920, 1080, 48, 1.0, true);
        let sec_right = make_monitor(2, 1920, 0, 1920, 1080, 48, 1.0, false);
        let sec_left = make_monitor(3, -1920, 0, 1920, 1080, 48, 1.0, false);

        let base = DisplayTopologySignature::from_monitors(&[primary_1080, sec_right]);

        // Same monitors in different order -> Unchanged
        let reordered = DisplayTopologySignature::from_monitors(&[sec_right, primary_1080]);
        assert_eq!(
            base.classify_change(&reordered),
            DisplayTopologyChange::Unchanged
        );

        // Secondary unplugged -> SecondaryOnly
        let single = DisplayTopologySignature::from_monitors(&[primary_1080]);
        assert_eq!(
            base.classify_change(&single),
            DisplayTopologyChange::SecondaryOnly
        );

        // Additional secondary plugged in -> SecondaryOnly
        let triple = DisplayTopologySignature::from_monitors(&[primary_1080, sec_right, sec_left]);
        assert_eq!(
            base.classify_change(&triple),
            DisplayTopologyChange::SecondaryOnly
        );

        // Secondary repositioned -> SecondaryOnly
        let moved_sec = DisplayTopologySignature::from_monitors(&[primary_1080, sec_left]);
        assert_eq!(
            base.classify_change(&moved_sec),
            DisplayTopologyChange::SecondaryOnly
        );

        // Primary DPI changed -> PrimaryChanged
        let primary_125 = make_monitor(1, 0, 0, 1920, 1080, 60, 1.25, true);
        let dpi_changed = DisplayTopologySignature::from_monitors(&[primary_125, sec_right]);
        assert_eq!(
            base.classify_change(&dpi_changed),
            DisplayTopologyChange::PrimaryChanged
        );

        // Primary resolution changed -> PrimaryChanged
        let primary_4k = make_monitor(1, 0, 0, 3840, 2160, 72, 1.5, true);
        let res_changed = DisplayTopologySignature::from_monitors(&[primary_4k, sec_right]);
        assert_eq!(
            base.classify_change(&res_changed),
            DisplayTopologyChange::PrimaryChanged
        );

        // Both primary and secondary changed -> PrimaryChanged takes priority
        let both_changed = DisplayTopologySignature::from_monitors(&[primary_4k]);
        assert_eq!(
            base.classify_change(&both_changed),
            DisplayTopologyChange::PrimaryChanged
        );
    }

    #[test]
    fn debounced_change_gate_respects_window() {
        assert!(!should_fire_debounced_change(0, 1000, 350));
        assert!(!should_fire_debounced_change(1000, 1349, 350));
        assert!(should_fire_debounced_change(1000, 1350, 350));
        assert!(should_fire_debounced_change(1000, 2000, 350));
    }
}

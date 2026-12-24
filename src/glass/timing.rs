//! Display refresh rate probing and DWM/QPC VBlank pacing for the glass loop.

use std::time::Duration;
use windows::{
    Win32::{
        Devices::Display::{
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
            DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
            DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
            QueryDisplayConfig,
        },
        Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, HWND},
        Graphics::{
            Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo},
            Dxgi::IDXGIOutput,
            Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW},
        },
        System::{
            Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
            Threading::{
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, SetWaitableTimer,
                TIMER_ALL_ACCESS, WaitForSingleObjectEx,
            },
        },
    },
    core::PCWSTR,
};

/// Standard 60 Hz rational fallback used only when neither `QueryDisplayConfig` nor
/// `EnumDisplaySettingsW` reports a valid refresh rate for the active output.
const FALLBACK_REFRESH_RATE: RationalRate = RationalRate {
    numerator: 60,
    denominator: 1,
};
/// Number of display refresh periods allowed before a DXGI waitable wait times out.
/// Serves purely as a deadlock guard so the render thread can still pump messages; normal
/// VSync pacing returns immediately when the previous frame finishes scanning out.
const VSYNC_WAIT_TIMEOUT_FRAMES: u32 = 2;
/// Floor for the deadlock-guard wait timeout so high-refresh displays (e.g. 144Hz/240Hz)
/// absorb occasional 20+ms single-frame DWM composition hiccups without prematurely timing out.
/// Never alters normal frame cadence.
const MIN_VSYNC_WAIT_TIMEOUT_MS: u32 = 32;



#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RationalRate {
    pub numerator: u32,
    pub denominator: u32,
}

impl RationalRate {
    pub(crate) fn is_valid(self) -> bool {
        self.numerator > 0 && self.denominator > 0
    }

    /// Exact rational equality (`a_num / a_den == b_num / b_den`) via `u64` cross-multiplication,
    /// handling unreduced forms such as `60000/1000` vs `60/1` with zero tolerance drift.
    pub(crate) fn exact_eq(self, other: Self) -> bool {
        if !self.is_valid() || !other.is_valid() {
            return false;
        }
        (self.numerator as u64) * (other.denominator as u64)
            == (other.numerator as u64) * (self.denominator as u64)
    }

    pub(crate) fn period_ns(self) -> u64 {
        if !self.is_valid() {
            return 16_666_667;
        }
        let num = (self.denominator as u128) * 1_000_000_000u128;
        let den = self.numerator as u128;
        ((num + den / 2) / den).max(1) as u64
    }

    pub(crate) fn period_qpc(self, qpc_freq: u64) -> u64 {
        if !self.is_valid() || qpc_freq == 0 {
            return 0;
        }
        let num = (qpc_freq as u128) * (self.denominator as u128);
        let den = self.numerator as u128;
        ((num + den / 2) / den).max(1) as u64
    }

    pub(crate) fn period_ms_ceil(self) -> u32 {
        let ns = self.period_ns();
        ns.div_ceil(1_000_000).max(1) as u32
    }
}

pub(crate) struct OutputTiming {
    refresh_rate: RationalRate,
    qpc_freq: u64,
    refresh_period_qpc: u64,
    refresh_period_ns: u64,
    refresh_period_ms: u32,
    frame_wait_timeout_ms: u32,
    wait_timer: HANDLE,
}

impl Drop for OutputTiming {
    fn drop(&mut self) {
        if !self.wait_timer.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.wait_timer);
            }
        }
    }
}

impl OutputTiming {
    pub(crate) fn for_output(output: &IDXGIOutput) -> Self {
        let refresh_rate = query_output_refresh_rate(output).unwrap_or(FALLBACK_REFRESH_RATE);
        let qpc_freq = query_qpc_frequency();
        let refresh_period_qpc = refresh_rate.period_qpc(qpc_freq);
        let refresh_period_ns = refresh_rate.period_ns();
        let refresh_period_ms = refresh_rate.period_ms_ceil();
        let frame_wait_timeout_ms = compute_frame_wait_timeout_ms(refresh_rate);
        let wait_timer = create_pacing_wait_timer();
        log::debug!(
            "[glass] output timing rate={}/{} period_ms={} wait_timeout_ms={} high_res_timer={}",
            refresh_rate.numerator,
            refresh_rate.denominator,
            refresh_period_ms,
            frame_wait_timeout_ms,
            !wait_timer.is_invalid(),
        );
        Self {
            refresh_rate,
            qpc_freq,
            refresh_period_qpc,
            refresh_period_ns,
            refresh_period_ms,
            frame_wait_timeout_ms,
            wait_timer,
        }
    }

    pub(crate) fn refresh_period_ms(&self) -> u32 {
        self.refresh_period_ms
    }

    pub(crate) fn refresh_rate(&self) -> RationalRate {
        self.refresh_rate
    }

    pub(crate) fn has_high_res_timer(&self) -> bool {
        !self.wait_timer.is_invalid()
    }

    pub(crate) fn refresh_period_sec(&self) -> f32 {
        (self.refresh_period_ns as f64 * 1e-9) as f32
    }

    pub(crate) fn half_frame_ms(&self) -> u32 {
        (self.refresh_period_ms / 2).max(1)
    }

    pub(crate) fn frame_wait_timeout_ms(&self) -> u32 {
        self.frame_wait_timeout_ms
    }

    /// Waits for the next VBlank on `output` when DXGI `Present(1, 0)` did not pace the frame
    /// (for example `DXGI_STATUS_OCCLUDED` or a missing waitable object). Uses exact system
    /// QPC / DWM composition timing so virtual displays or RDP sessions where `WaitForVBlank()`
    /// returns `S_OK` immediately still pace cleanly at this monitor's refresh cadence.
    pub(crate) fn wait_vblank(&self, output: &IDXGIOutput) {
        let now_qpc = query_qpc_now();
        let target_qpc = self.next_vblank_target_qpc(now_qpc);
        let _ = unsafe { output.WaitForVBlank() };

        let after_qpc = query_qpc_now();
        if after_qpc >= target_qpc || self.qpc_freq == 0 {
            if self.qpc_freq == 0 {
                std::thread::sleep(Duration::from_nanos(self.refresh_period_ns));
            }
            return;
        }
        let rem_qpc = target_qpc - after_qpc;
        let rem_100ns = ((rem_qpc as u128) * 10_000_000u128)
            .div_ceil(self.qpc_freq as u128)
            .max(1);
        if !self.wait_timer.is_invalid() {
            let due_time = -(rem_100ns.min(i64::MAX as u128) as i64);
            let armed = unsafe {
                SetWaitableTimer(self.wait_timer, &due_time, 0, None, None, false).is_ok()
            };
            if armed {
                unsafe {
                    let _ = WaitForSingleObjectEx(
                        self.wait_timer,
                        self.frame_wait_timeout_ms,
                        false,
                    );
                }
                return;
            }
        }
        let rem_ns = rem_100ns.saturating_mul(100).min(u64::MAX as u128) as u64;
        std::thread::sleep(Duration::from_nanos(rem_ns));
    }

    fn next_vblank_target_qpc(&self, now_qpc: u64) -> u64 {
        let dwm = query_dwm_timing();
        compute_next_vblank_qpc(
            now_qpc,
            self.refresh_rate,
            self.refresh_period_qpc,
            dwm,
        )
    }
}

pub(crate) fn compute_frame_wait_timeout_ms(rate: RationalRate) -> u32 {
    let frames_ns = rate
        .period_ns()
        .saturating_mul(VSYNC_WAIT_TIMEOUT_FRAMES as u64);
    let derived_ms = frames_ns.div_ceil(1_000_000).min(u32::MAX as u64) as u32;
    derived_ms.max(MIN_VSYNC_WAIT_TIMEOUT_MS)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DwmVblankTiming {
    pub rate: RationalRate,
    pub qpc_vblank: u64,
    pub qpc_refresh_period: u64,
}

/// Computes the exact QPC timestamp of the next VBlank strictly after `now_qpc`.
/// Aligns to DWM's composition VBlank phase only when DWM's rational refresh rate matches
/// this monitor's active rational refresh rate exactly; otherwise uses this monitor's own
/// refresh period directly so mismatched-Hz secondary monitors never drift to primary cadence.
pub(crate) fn compute_next_vblank_qpc(
    now_qpc: u64,
    output_rate: RationalRate,
    output_period_qpc: u64,
    dwm: Option<DwmVblankTiming>,
) -> u64 {
    if let Some(dwm) = dwm {
        if output_rate.exact_eq(dwm.rate) && dwm.qpc_refresh_period > 0 {
            let period = dwm.qpc_refresh_period;
            if dwm.qpc_vblank > now_qpc {
                let ahead = dwm.qpc_vblank - now_qpc;
                let extra_frames = (ahead - 1) / period;
                return dwm.qpc_vblank - extra_frames * period;
            }
            let behind = now_qpc - dwm.qpc_vblank;
            let steps = behind / period + 1;
            return dwm.qpc_vblank.saturating_add(steps.saturating_mul(period));
        }
    }
    now_qpc.saturating_add(output_period_qpc.max(1))
}

fn query_qpc_frequency() -> u64 {
    let mut freq = 0i64;
    unsafe {
        if QueryPerformanceFrequency(&mut freq).is_ok() && freq > 0 {
            freq as u64
        } else {
            0
        }
    }
}

fn query_qpc_now() -> u64 {
    let mut now = 0i64;
    unsafe {
        if QueryPerformanceCounter(&mut now).is_ok() && now > 0 {
            now as u64
        } else {
            0
        }
    }
}

fn query_dwm_timing() -> Option<DwmVblankTiming> {
    let mut info = DWM_TIMING_INFO {
        cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    unsafe {
        DwmGetCompositionTimingInfo(HWND::default(), &mut info).ok()?;
    }
    let rate = RationalRate {
        numerator: info.rateRefresh.uiNumerator,
        denominator: info.rateRefresh.uiDenominator,
    };
    if !rate.is_valid() || info.qpcRefreshPeriod == 0 {
        return None;
    }
    Some(DwmVblankTiming {
        rate,
        qpc_vblank: info.qpcVBlank,
        qpc_refresh_period: info.qpcRefreshPeriod,
    })
}

fn create_pacing_wait_timer() -> HANDLE {
    // High-resolution waitable timers require Win10 1803+; fall back gracefully to a
    // standard waitable timer (and finally `thread::sleep`) on older/restricted systems.
    unsafe {
        CreateWaitableTimerExW(
            None,
            None,
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS.0,
        )
        .or_else(|_| CreateWaitableTimerExW(None, None, 0, TIMER_ALL_ACCESS.0))
        .unwrap_or_default()
    }
}

fn utf16_zstr(buf: &[u16]) -> &[u16] {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    &buf[..len]
}

fn query_output_refresh_rate(output: &IDXGIOutput) -> Option<RationalRate> {
    let desc = unsafe { output.GetDesc().ok()? };
    let device_name = utf16_zstr(&desc.DeviceName);
    query_display_config_refresh_rate(device_name)
        .or_else(|| query_enum_display_settings_refresh_rate(&desc.DeviceName))
}

fn query_display_config_refresh_rate(device_name: &[u16]) -> Option<RationalRate> {
    if device_name.is_empty() {
        return None;
    }
    unsafe {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
            != ERROR_SUCCESS
            || path_count == 0
        {
            return None;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        ) != ERROR_SUCCESS
        {
            return None;
        }
        for path in &paths[..path_count as usize] {
            let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                viewGdiDeviceName: [0; 32],
            };
            if DisplayConfigGetDeviceInfo(&mut src_name.header) != 0 {
                continue;
            }
            if utf16_zstr(&src_name.viewGdiDeviceName) != device_name {
                continue;
            }
            let rate = RationalRate {
                numerator: path.targetInfo.refreshRate.Numerator,
                denominator: path.targetInfo.refreshRate.Denominator,
            };
            if rate.is_valid() {
                return Some(rate);
            }
        }
    }
    None
}

fn query_enum_display_settings_refresh_rate(device_name_z: &[u16; 32]) -> Option<RationalRate> {
    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let ok = unsafe {
        EnumDisplaySettingsW(
            PCWSTR(device_name_z.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
        )
        .as_bool()
    };
    if ok && dm.dmDisplayFrequency > 1 {
        Some(RationalRate {
            numerator: dm.dmDisplayFrequency,
            denominator: 1,
        })
    } else {
        None
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rational_rate_handles_exact_and_fractional_refresh_rates() {
        let ntsc = RationalRate {
            numerator: 60_000,
            denominator: 1_001,
        };
        let hz60_unreduced = RationalRate {
            numerator: 60_000,
            denominator: 1_000,
        };
        let hz60 = RationalRate {
            numerator: 60,
            denominator: 1,
        };
        let hz144 = RationalRate {
            numerator: 144,
            denominator: 1,
        };

        assert!(hz60.exact_eq(hz60_unreduced));
        assert!(!hz60.exact_eq(ntsc));
        assert_eq!(ntsc.period_ns(), 16_683_333);
        assert_eq!(hz60.period_ms_ceil(), 17);
        assert_eq!(hz144.period_ms_ceil(), 7);
        // 10 MHz QPC frequency -> 60000/1001 Hz period is ~166,833 ticks.
        assert_eq!(ntsc.period_qpc(10_000_000), 166_833);
    }

    #[test]
    fn frame_wait_timeout_derives_from_refresh_rate_with_hiccup_floor() {
        let hz30 = RationalRate {
            numerator: 30,
            denominator: 1,
        };
        let hz60 = RationalRate {
            numerator: 60,
            denominator: 1,
        };
        let hz144 = RationalRate {
            numerator: 144,
            denominator: 1,
        };
        assert_eq!(compute_frame_wait_timeout_ms(hz30), 67);
        assert_eq!(compute_frame_wait_timeout_ms(hz60), 34);
        assert_eq!(compute_frame_wait_timeout_ms(hz144), MIN_VSYNC_WAIT_TIMEOUT_MS);
    }

    #[test]
    fn next_vblank_qpc_aligns_to_dwm_only_on_exact_rate_match() {
        let rate_60 = RationalRate {
            numerator: 60_000,
            denominator: 1_000,
        };
        let dwm_match = DwmVblankTiming {
            rate: RationalRate {
                numerator: 60,
                denominator: 1,
            },
            qpc_vblank: 1_000_000,
            qpc_refresh_period: 100_000,
        };
        // Behind now -> advances to the very next VBlank strictly after `now_qpc`.
        assert_eq!(
            compute_next_vblank_qpc(1_250_000, rate_60, 100_000, Some(dwm_match)),
            1_300_000
        );
        // Multiple periods ahead -> steps back to the nearest VBlank strictly after `now_qpc`.
        assert_eq!(
            compute_next_vblank_qpc(750_000, rate_60, 100_000, Some(dwm_match)),
            800_000
        );
        // Secondary 144Hz monitor with 60Hz primary DWM -> ignores primary phase and uses own period.
        let rate_144 = RationalRate {
            numerator: 144,
            denominator: 1,
        };
        assert_eq!(
            compute_next_vblank_qpc(1_250_000, rate_144, 69_444, Some(dwm_match)),
            1_319_444
        );
    }
}

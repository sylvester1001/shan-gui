use crate::glass::params::FileMtimeWatcher;
use crate::glass::shaders;
use anyhow::{Context, Result, anyhow};
use std::time::Duration;
use windows::{
    Win32::{
        Devices::Display::{
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
            DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
            DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
            QueryDisplayConfig,
        },
        Foundation::{CloseHandle, DXGI_STATUS_OCCLUDED, ERROR_SUCCESS, HANDLE, HWND, WAIT_OBJECT_0},
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            },
            Direct3D11::{
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BLEND_DESC, D3D11_BUFFER_DESC,
                D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FLOAT32_MAX, D3D11_MAP_WRITE_DISCARD,
                D3D11_MAPPED_SUBRESOURCE, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
                D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT,
                D3D11CreateDevice, ID3D11BlendState, ID3D11Buffer, ID3D11Device,
                ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11SamplerState,
                ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
            },
            DirectComposition::{
                DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget,
                IDCompositionVisual,
            },
            Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo},
            Dxgi::{
                Common::{
                    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
                },
                CreateDXGIFactory1, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
                DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter1,
                IDXGIDevice, IDXGIDevice1, IDXGIFactory2, IDXGIOutput,
                IDXGISwapChain1, IDXGISwapChain2,
            },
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
    core::{Interface, PCWSTR},
};

const FALLBACK_HLSL: &str = include_str!("../../shaders/glass.hlsl");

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
pub enum PresentStatus {
    Presented,
    /// `DXGI_STATUS_OCCLUDED`: DXGI returned immediately without waiting for VBlank.
    Occluded,
}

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
    fn for_output(output: &IDXGIOutput) -> Self {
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
    fn wait_vblank(&self, output: &IDXGIOutput) {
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

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GlassParamsCb {
    pub win_size: [f32; 2],
    pub half_size: [f32; 2],
    pub cap_origin: [f32; 2],
    pub cap_size: [f32; 2],
    pub corner_radius: f32,
    pub has_capture: f32,
    pub debug_view: u32,
    pub bezel: f32,
    pub bezel_height: f32,
    pub ior: f32,
    pub thickness: f32,
    pub lens_sign: f32,
    pub ca: f32,
    pub sharp_mix: f32,
    pub saturation: f32,
    pub brightness: f32,
    pub tint: [f32; 4],
    pub light_dir: [f32; 2],
    pub rim_width: f32,
    pub spec_power: f32,
    pub rim_intensity: f32,
    pub inner_glow: f32,
    pub shadow_sigma: f32,
    pub shadow_alpha: f32,
    pub shadow_offset_y: f32,
    pub dpi_scale: f32,
    pub sheen_alpha: f32,
    pub corner_power: f32,
    pub style_clear: f32,
    /// 1 is fully shown. The bar passes 1. A popup fades this and nothing else.
    pub opacity: f32,
    /// Fine grain on the frost. The bar passes 0.
    pub noise: f32,
    /// Optical legibility protection: `< 0` dark-glass highlight compression, `> 0` light-glass shadow lift.
    pub legibility_mode: f32,
    /// Offset of the glass capsule center relative to `win_size * 0.5` in physical px.
    /// The bar passes `[0.0, 0.0]`; `GlassPlate` animates this during liquid open/morph/close.
    pub center_offset: [f32; 2],
    pub _pad0: [f32; 2],
}

pub struct D3DGlassRenderer {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub output: IDXGIOutput,
    output_timing: OutputTiming,
    pub swap_chain: IDXGISwapChain1,
    pub waitable_obj: HANDLE,
    pub rtv: ID3D11RenderTargetView,
    pub _comp_device: IDCompositionDevice,
    pub _comp_target: IDCompositionTarget,
    pub _comp_visual: IDCompositionVisual,
    pub vs: ID3D11VertexShader,
    pub ps: ID3D11PixelShader,
    pub shader_watcher: FileMtimeWatcher,
    pub cb: ID3D11Buffer,
    pub blend_state: ID3D11BlendState,
    pub sampler_clamp: ID3D11SamplerState,
    pub viewport: D3D11_VIEWPORT,
    /// Dedicated GPU VRAM reported by `IDXGIAdapter1::GetDesc1()` (`0` if unavailable).
    pub dedicated_vram_bytes: u64,
}

impl Drop for D3DGlassRenderer {
    fn drop(&mut self) {
        if !self.waitable_obj.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.waitable_obj);
            }
        }
    }
}

impl D3DGlassRenderer {
    pub fn new(
        hwnd: HWND,
        width: u32,
        height: u32,
        glass_phys: crate::layout::PhysRect,
    ) -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory2 =
                CreateDXGIFactory1().context("CreateDXGIFactory1 failed")?;

            let (adapter, output) = find_adapter_and_output_for_window(&factory, glass_phys)
                .context("No DXGI adapter/output found for the glass window")?;
            let dedicated_vram_bytes = adapter
                .GetDesc1()
                .map(|desc| desc.DedicatedVideoMemory as u64)
                .unwrap_or(0);

            let mut device = None;
            let mut context = None;
            let feature_levels = [D3D_FEATURE_LEVEL_11_0];
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice failed")?;

            let device = device.context("D3D11 device is null")?;
            let context = context.context("D3D11 context is null")?;
            let dxgi_device: IDXGIDevice = device.cast().context("Cast to IDXGIDevice")?;
            // Both `renderer.swap_chain` (bar) and `GlassPlate::swap_chain` (menu/preview)
            // share this D3D11 device and pace themselves independently via their own
            // waitable swap chains (`IDXGISwapChain2::SetMaximumFrameLatency(1)`). Keeping
            // the device-wide limit at 3 avoids cross-swapchain present stalls when the bar
            // and a fading popup both present within the same VBlank.
            if let Ok(dxgi_device1) = device.cast::<IDXGIDevice1>() {
                let _ = dxgi_device1.SetMaximumFrameLatency(3);
            }

            let sc_desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width.max(1),
                Height: height.max(1),
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                // Triple-buffered flip-model swap chain paired with `SetMaximumFrameLatency(2)`
                // absorbs DWM composition phase jitter during animated minimize/restore bursts so
                // `wait_for_frame()` does not stall 2 VBlanks (33ms) waiting on a single slot.
                BufferCount: 3,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
            };

            let swap_chain = factory
                .CreateSwapChainForComposition(&device, &sc_desc, None)
                .context("CreateSwapChainForComposition failed")?;

            let waitable_obj = match swap_chain.cast::<IDXGISwapChain2>() {
                Ok(sc2) => {
                    let _ = sc2.SetMaximumFrameLatency(2);
                    sc2.GetFrameLatencyWaitableObject()
                }
                Err(_) => HANDLE::default(),
            };

            let back_buffer: ID3D11Texture2D =
                swap_chain.GetBuffer(0).context("SwapChain GetBuffer(0)")?;
            let mut rtv = None;
            device
                .CreateRenderTargetView(&back_buffer, None, Some(&mut rtv))
                .context("CreateRenderTargetView")?;
            let rtv = rtv.context("RTV is null")?;

            let comp_device: IDCompositionDevice =
                DCompositionCreateDevice(&dxgi_device).context("DCompositionCreateDevice")?;
            let comp_target = comp_device
                .CreateTargetForHwnd(hwnd, true)
                .context("CreateTargetForHwnd")?;
            let comp_visual = comp_device.CreateVisual().context("CreateVisual")?;
            comp_visual.SetContent(&swap_chain).context("SetContent")?;
            comp_target.SetRoot(&comp_visual).context("SetRoot")?;
            comp_device.Commit().context("DComp Commit")?;

            let (vs, ps) = shaders::load_or_compile_vs_ps(
                &device,
                "shaders/glass.hlsl",
                FALLBACK_HLSL,
                shaders::GLASS_VS_DXBC,
                shaders::GLASS_PS_DXBC,
                "vs_main",
                "ps_main",
                "glass",
            )?;

            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<GlassParamsCb>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut cb = None;
            device
                .CreateBuffer(&cb_desc, None, Some(&mut cb))
                .context("Create constant buffer")?;
            let cb = cb.context("Constant buffer is null")?;

            // Premultiplied alpha is written directly by pixel shader (disable hardware blend)
            let mut blend_desc = D3D11_BLEND_DESC::default();
            blend_desc.RenderTarget[0].BlendEnable = false.into();
            blend_desc.RenderTarget[0].RenderTargetWriteMask = 0x0F;
            let mut blend_state = None;
            device
                .CreateBlendState(&blend_desc, Some(&mut blend_state))
                .context("CreateBlendState")?;
            let blend_state = blend_state.context("BlendState is null")?;

            let sampler_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                BorderColor: [0.0; 4],
                MinLOD: 0.0,
                MaxLOD: D3D11_FLOAT32_MAX,
            };
            let mut sampler_clamp = None;
            device
                .CreateSamplerState(&sampler_desc, Some(&mut sampler_clamp))
                .context("CreateSamplerState")?;
            let sampler_clamp = sampler_clamp.context("SamplerState is null")?;

            let viewport = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: width as f32,
                Height: height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };

            let output_timing = OutputTiming::for_output(&output);

            Ok(Self {
                device,
                context,
                output,
                output_timing,
                swap_chain,
                waitable_obj,
                rtv,
                _comp_device: comp_device,
                _comp_target: comp_target,
                _comp_visual: comp_visual,
                vs,
                ps,
                shader_watcher: FileMtimeWatcher::new("shaders/glass.hlsl", true),
                cb,
                blend_state,
                sampler_clamp,
                viewport,
                dedicated_vram_bytes,
            })
        }
    }

    /// Checks `shaders/glass.hlsl` mtime every 500ms; keeps previous shaders on compile error.
    pub fn poll_hot_reload(&mut self) -> bool {
        let Some(src) = self.shader_watcher.poll_changed() else {
            return false;
        };
        match compile_shaders(&self.device, &src) {
            Ok((vs, ps)) => {
                self.vs = vs;
                self.ps = ps;
                log::info!("Hot-reloaded shaders/glass.hlsl");
                true
            }
            Err(err) => {
                log::warn!("Hot-reload shaders/glass.hlsl failed (keeping previous shader): {err}");
                false
            }
        }
    }

    pub fn refresh_period_ms(&self) -> u32 {
        self.output_timing.refresh_period_ms()
    }

    pub fn half_frame_ms(&self) -> u32 {
        self.output_timing.half_frame_ms()
    }

    pub fn frame_wait_timeout_ms(&self) -> u32 {
        self.output_timing.frame_wait_timeout_ms()
    }

    /// Fallback VBlank wait invoked only when DXGI reports `PresentStatus::Occluded` or the
    /// active swap chain has no valid frame-latency waitable handle.
    pub fn wait_vblank_fallback(&self) {
        self.output_timing.wait_vblank(&self.output);
    }

    pub fn wait_for_frame(&self, timeout_ms: u32) -> bool {
        if self.waitable_obj.is_invalid() {
            return true;
        }
        unsafe { WaitForSingleObjectEx(self.waitable_obj, timeout_ms, false) == WAIT_OBJECT_0 }
    }

    /// Submits deferred D3D11 resource destructions (such as closed WGC pool surfaces)
    /// to WDDM immediately without evicting active shader/blur textures or stalling VidMm
    /// (unlike `IDXGIDevice3::Trim()`, which can stall DWM cursor composition by 500-700ms).
    pub fn flush(&self) {
        unsafe {
            self.context.Flush();
        }
    }

    pub fn render_frame(
        &self,
        params: &GlassParamsCb,
        sharp_srv: Option<&ID3D11ShaderResourceView>,
        blur_srv: Option<&ID3D11ShaderResourceView>,
        sync_interval: u32,
    ) -> Result<PresentStatus> {
        self.render_frame_with_overlay(params, sharp_srv, blur_srv, sync_interval, || {})
    }

    pub fn render_frame_with_overlay<F: FnOnce()>(
        &self,
        params: &GlassParamsCb,
        sharp_srv: Option<&ID3D11ShaderResourceView>,
        blur_srv: Option<&ID3D11ShaderResourceView>,
        sync_interval: u32,
        draw_overlay: F,
    ) -> Result<PresentStatus> {
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&self.cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .context("Map constant buffer")?;
            std::ptr::copy_nonoverlapping(
                params as *const GlassParamsCb,
                mapped.pData as *mut GlassParamsCb,
                1,
            );
            self.context.Unmap(&self.cb, 0);

            self.context
                .ClearRenderTargetView(&self.rtv, &[0.0, 0.0, 0.0, 0.0]);
            self.context
                .OMSetRenderTargets(Some(&[Some(self.rtv.clone())]), None);
            self.context
                .OMSetBlendState(&self.blend_state, None, 0xFFFF_FFFF);
            self.context.RSSetViewports(Some(&[self.viewport]));

            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.IASetInputLayout(None);
            self.context.VSSetShader(&self.vs, None);
            self.context.PSSetShader(&self.ps, None);
            self.context
                .PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            self.context
                .PSSetShaderResources(0, Some(&[sharp_srv.cloned(), blur_srv.cloned()]));
            self.context
                .PSSetSamplers(0, Some(&[Some(self.sampler_clamp.clone())]));

            self.context.Draw(3, 0);

            draw_overlay();

            let timed = super::latency::enabled();
            let present_started = timed.then(std::time::Instant::now);
            // `sync_interval == 0` is used for passive backdrop tracking (lowest tracking lag)
            // and when `GlassPlate` owns VSync; `sync_interval == 1` paces standalone bar click FX
            // directly on DXGI hardware VBlank via `waitable_obj`.
            let hr = self.swap_chain.Present(sync_interval, DXGI_PRESENT(0));
            let status = if hr == DXGI_STATUS_OCCLUDED {
                PresentStatus::Occluded
            } else {
                hr.ok().context("SwapChain Present")?;
                PresentStatus::Presented
            };
            let present_call = present_started
                .map(|started| started.elapsed())
                .unwrap_or_default();
            if timed {
                super::latency::finish_present(
                    &self.swap_chain,
                    present_call,
                    std::time::Duration::ZERO,
                );
            }
            Ok(status)
        }
    }
}

fn find_adapter_and_output_for_window(
    factory: &IDXGIFactory2,
    glass_phys: crate::layout::PhysRect,
) -> Result<(IDXGIAdapter1, IDXGIOutput)> {
    unsafe {
        let center_x = glass_phys.left + glass_phys.width() / 2;
        let center_y = glass_phys.top + glass_phys.height() / 2;
        let mut idx = 0;
        let mut origin: Option<(IDXGIAdapter1, IDXGIOutput)> = None;
        let mut fallback: Option<(IDXGIAdapter1, IDXGIOutput)> = None;
        while let Ok(adapter) = factory.EnumAdapters1(idx) {
            let mut out_idx = 0;
            while let Ok(output) = adapter.EnumOutputs(out_idx) {
                if let Ok(desc) = output.GetDesc() {
                    let rect = desc.DesktopCoordinates;
                    let contains = center_x >= rect.left
                        && center_x < rect.right
                        && center_y >= rect.top
                        && center_y < rect.bottom;
                    if contains {
                        return Ok((adapter, output));
                    }
                    if rect.left == 0 && rect.top == 0 && origin.is_none() {
                        origin = Some((adapter.clone(), output.clone()));
                    }
                    if fallback.is_none() {
                        fallback = Some((adapter.clone(), output));
                    }
                }
                out_idx += 1;
            }
            idx += 1;
        }
        origin
            .or(fallback)
            .ok_or_else(|| anyhow!("No DXGI adapter with attached output found"))
    }
}

fn compile_shaders(
    device: &ID3D11Device,
    src: &str,
) -> Result<(ID3D11VertexShader, ID3D11PixelShader)> {
    shaders::compile_vs_ps_dynamic(
        device,
        "shaders/glass.hlsl",
        src,
        "vs_main",
        "ps_main",
        "glass",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glass_hlsl_compiles_cleanly() {
        shaders::compile_hlsl_dynamic("shaders/glass.hlsl", FALLBACK_HLSL, "vs_main", "vs_5_0")
            .expect("glass.hlsl vs_main should compile");
        shaders::compile_hlsl_dynamic("shaders/glass.hlsl", FALLBACK_HLSL, "ps_main", "ps_5_0")
            .expect("glass.hlsl ps_main should compile");
    }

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

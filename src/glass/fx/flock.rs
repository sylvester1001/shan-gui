//! "Stochastic Micro-Grain Migrating Wave" click effect.
//!
//! Renders a high-frequency, razor-sharp 1px silver-white stipple grain field
//! driven by an organic, domain-warped density wave across the entire clicked
//! tab. The whole tab responds cohesively (with bright grainy inner-rim linkage
//! and denser/sparser organic pockets), entering from the left edge and sweeping
//! smoothly out the right edge.

use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use windows::{
    Win32::Graphics::{
        Direct3D::{
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D11_SRV_DIMENSION_BUFFER,
            Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile},
            ID3DBlob,
        },
        Direct3D11::{
            D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC,
            D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BLEND_ZERO,
            D3D11_BUFFER_DESC, D3D11_BUFFER_SRV, D3D11_BUFFER_SRV_0, D3D11_BUFFER_SRV_1,
            D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE_DISCARD,
            D3D11_MAPPED_SUBRESOURCE, D3D11_RESOURCE_MISC_BUFFER_STRUCTURED,
            D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0,
            D3D11_USAGE_DYNAMIC, ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext,
            ID3D11PixelShader, ID3D11ShaderResourceView, ID3D11VertexShader,
        },
        Dxgi::Common::DXGI_FORMAT_UNKNOWN,
    },
    core::{PCSTR, s},
};

use super::{FxRenderCtx, FxTriggerPhys, TabClickEffect};
use crate::glass::params::FileMtimeWatcher;

const FALLBACK_HLSL: &str = include_str!("../../../shaders/fx_flock.hlsl");

const MAX_ACTIVE_BURSTS: usize = 8;
const CANCEL_FADE_SECS: f32 = 0.14;

#[repr(C)]
#[derive(Clone, Copy)]
struct FxGlobalCb {
    win_size: [f32; 2],
    _pad: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FlockBurstGpu {
    tab_rect: [f32; 4],
    click_px: [f32; 2],
    progress: f32,
    age_secs: f32,
    corner_r: f32,
    dpi_scale: f32,
    seed: f32,
    fade_mul: f32,
}

struct FlockBurst {
    token: u64,
    started: Instant,
    cancelled_at: Option<Instant>,
    total_dur: f32,
    tab_rect: [f32; 4],
    click_px: [f32; 2],
    corner_r: f32,
    dpi_scale: f32,
    seed: f32,
}

impl FlockBurst {
    fn new(trigger: FxTriggerPhys, now: Instant) -> Self {
        let w_px = (trigger.rect_px[2] - trigger.rect_px[0]).max(1.0);
        let w_log = w_px / trigger.dpi_scale.max(1.0);
        let width_t = ((w_log - 40.0) / 140.0).clamp(0.0, 1.15);
        // Snappy, crisp duration (~0.46s on compact icon tabs, ~0.58s on wide window pills).
        let total_dur = 0.46 + width_t * 0.12;

        let mixed = splitmix64(
            trigger
                .token
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .wrapping_add(now.elapsed().as_nanos() as u64 ^ 0x517C_C1B7_2722_0A95),
        );
        let seed = ((mixed >> 40) as f32) / ((1u32 << 24) as f32);

        Self {
            token: trigger.token,
            started: now,
            cancelled_at: None,
            total_dur,
            tab_rect: trigger.rect_px,
            click_px: trigger.click_px,
            corner_r: trigger.corner_radius_px,
            dpi_scale: trigger.dpi_scale,
            seed,
        }
    }

    fn is_alive(&self, now: Instant) -> bool {
        if let Some(cancelled) = self.cancelled_at {
            if now.saturating_duration_since(cancelled).as_secs_f32() >= CANCEL_FADE_SECS {
                return false;
            }
        }
        now.saturating_duration_since(self.started).as_secs_f32() < self.total_dur
    }

    fn cancel_fade(&self, now: Instant) -> f32 {
        match self.cancelled_at {
            Some(cancelled) => {
                let t = now.saturating_duration_since(cancelled).as_secs_f32() / CANCEL_FADE_SECS;
                (1.0 - t).clamp(0.0, 1.0)
            }
            None => 1.0,
        }
    }

    fn to_gpu(&self, now: Instant) -> Option<FlockBurstGpu> {
        let age = now.saturating_duration_since(self.started).as_secs_f32();
        let fade_mul = self.cancel_fade(now);
        if fade_mul <= 0.002 || age >= self.total_dur {
            return None;
        }
        Some(FlockBurstGpu {
            tab_rect: self.tab_rect,
            click_px: self.click_px,
            progress: (age / self.total_dur).clamp(0.0, 1.0),
            age_secs: age,
            corner_r: self.corner_r,
            dpi_scale: self.dpi_scale,
            seed: self.seed,
            fade_mul,
        })
    }
}

pub(crate) struct FlockEffect {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    shader_watcher: FileMtimeWatcher,
    global_cb: ID3D11Buffer,
    burst_buf: ID3D11Buffer,
    burst_srv: ID3D11ShaderResourceView,
    blend_state: ID3D11BlendState,
    bursts: Vec<FlockBurst>,
    scratch: Vec<FlockBurstGpu>,
}

impl FlockEffect {
    pub fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Result<Self> {
        let src = std::fs::read_to_string("shaders/fx_flock.hlsl")
            .unwrap_or_else(|_| FALLBACK_HLSL.to_string());
        let (vs, ps) = compile_shaders(&device, &src)?;

        unsafe {
            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<FxGlobalCb>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut global_cb = None;
            device
                .CreateBuffer(&cb_desc, None, Some(&mut global_cb))
                .context("Create fx_flock constant buffer")?;
            let global_cb = global_cb.context("fx_flock constant buffer is null")?;

            let stride = std::mem::size_of::<FlockBurstGpu>() as u32;
            let buf_desc = D3D11_BUFFER_DESC {
                ByteWidth: (MAX_ACTIVE_BURSTS as u32) * stride,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32,
                StructureByteStride: stride,
            };
            let mut burst_buf = None;
            device
                .CreateBuffer(&buf_desc, None, Some(&mut burst_buf))
                .context("Create fx_flock burst buffer")?;
            let burst_buf = burst_buf.context("fx_flock burst buffer is null")?;

            let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_UNKNOWN,
                ViewDimension: D3D11_SRV_DIMENSION_BUFFER,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D11_BUFFER_SRV {
                        Anonymous1: D3D11_BUFFER_SRV_0 { FirstElement: 0 },
                        Anonymous2: D3D11_BUFFER_SRV_1 {
                            NumElements: MAX_ACTIVE_BURSTS as u32,
                        },
                    },
                },
            };
            let mut burst_srv = None;
            device
                .CreateShaderResourceView(&burst_buf, Some(&srv_desc), Some(&mut burst_srv))
                .context("Create fx_flock burst SRV")?;
            let burst_srv = burst_srv.context("fx_flock burst SRV is null")?;

            // Premultiplied RGB over (ONE, INV_SRC_ALPHA) with alpha preserved (ZERO, ONE):
            // lets the shader combine crisp dark contrast pores, sharp silver stipple grains,
            // and pure additive-like luminous bloom without disturbing glass window alpha.
            let mut blend_desc = D3D11_BLEND_DESC::default();
            blend_desc.RenderTarget[0].BlendEnable = true.into();
            blend_desc.RenderTarget[0].SrcBlend = D3D11_BLEND_ONE;
            blend_desc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
            blend_desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
            blend_desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ZERO;
            blend_desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_ONE;
            blend_desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
            blend_desc.RenderTarget[0].RenderTargetWriteMask =
                D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
            let mut blend_state = None;
            device
                .CreateBlendState(&blend_desc, Some(&mut blend_state))
                .context("Create fx_flock blend state")?;
            let blend_state = blend_state.context("fx_flock blend state is null")?;

            Ok(Self {
                device,
                context,
                vs,
                ps,
                shader_watcher: FileMtimeWatcher::new("shaders/fx_flock.hlsl", true),
                global_cb,
                burst_buf,
                burst_srv,
                blend_state,
                bursts: Vec::with_capacity(MAX_ACTIVE_BURSTS),
                scratch: Vec::with_capacity(MAX_ACTIVE_BURSTS),
            })
        }
    }
}

impl TabClickEffect for FlockEffect {
    fn spawn(&mut self, trigger: FxTriggerPhys, now: Instant) {
        self.bursts.retain(|b| b.is_alive(now));
        if self.bursts.len() >= MAX_ACTIVE_BURSTS {
            self.bursts.remove(0);
        }
        self.bursts.push(FlockBurst::new(trigger, now));
    }

    fn cancel(&mut self, token: u64, now: Instant) {
        for burst in &mut self.bursts {
            if burst.token == token && burst.cancelled_at.is_none() {
                burst.cancelled_at = Some(now);
            }
        }
    }

    fn is_active(&self, now: Instant) -> bool {
        self.bursts.iter().any(|b| b.is_alive(now))
    }

    fn poll_hot_reload(&mut self) -> bool {
        let Some(src) = self.shader_watcher.poll_changed() else {
            return false;
        };
        match compile_shaders(&self.device, &src) {
            Ok((vs, ps)) => {
                self.vs = vs;
                self.ps = ps;
                log::info!("Hot-reloaded shaders/fx_flock.hlsl");
                true
            }
            Err(err) => {
                log::warn!("Hot-reload shaders/fx_flock.hlsl failed (keeping previous): {err}");
                false
            }
        }
    }

    fn render(&mut self, ctx: &FxRenderCtx<'_>, now: Instant) {
        self.bursts.retain(|b| b.is_alive(now));
        if self.bursts.is_empty() {
            return;
        }

        self.scratch.clear();
        for burst in &self.bursts {
            if self.scratch.len() >= MAX_ACTIVE_BURSTS {
                break;
            }
            if let Some(gpu) = burst.to_gpu(now) {
                self.scratch.push(gpu);
            }
        }
        let count = self.scratch.len();
        if count == 0 {
            return;
        }

        unsafe {
            let cb_data = FxGlobalCb {
                win_size: ctx.space.win_size_px,
                _pad: [0.0; 2],
            };
            let mut mapped_cb = D3D11_MAPPED_SUBRESOURCE::default();
            if self
                .context
                .Map(
                    &self.global_cb,
                    0,
                    D3D11_MAP_WRITE_DISCARD,
                    0,
                    Some(&mut mapped_cb),
                )
                .is_err()
            {
                return;
            }
            std::ptr::copy_nonoverlapping(
                &cb_data as *const FxGlobalCb,
                mapped_cb.pData as *mut FxGlobalCb,
                1,
            );
            self.context.Unmap(&self.global_cb, 0);

            let mut mapped_b = D3D11_MAPPED_SUBRESOURCE::default();
            if self
                .context
                .Map(
                    &self.burst_buf,
                    0,
                    D3D11_MAP_WRITE_DISCARD,
                    0,
                    Some(&mut mapped_b),
                )
                .is_err()
            {
                return;
            }
            std::ptr::copy_nonoverlapping(
                self.scratch.as_ptr(),
                mapped_b.pData as *mut FlockBurstGpu,
                count,
            );
            self.context.Unmap(&self.burst_buf, 0);

            self.context
                .OMSetBlendState(&self.blend_state, None, 0xFFFF_FFFF);
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.IASetInputLayout(None);
            self.context.VSSetShader(&self.vs, None);
            self.context.PSSetShader(&self.ps, None);
            self.context
                .VSSetConstantBuffers(0, Some(&[Some(self.global_cb.clone())]));
            self.context
                .VSSetShaderResources(0, Some(&[Some(self.burst_srv.clone())]));
            self.context.PSSetShaderResources(0, Some(&[None, None]));

            self.context.DrawInstanced(6, count as u32, 0, 0);

            self.context.VSSetShaderResources(0, Some(&[None]));
        }
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn compile_blob(src: &str, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    unsafe {
        let mut code: Option<ID3DBlob> = None;
        let mut errs: Option<ID3DBlob> = None;
        let res = D3DCompile(
            src.as_ptr() as *const _,
            src.len(),
            s!("shaders/fx_flock.hlsl"),
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errs),
        );
        if let Err(e) = res {
            let msg = errs
                .map(|b| {
                    let slice = std::slice::from_raw_parts(
                        b.GetBufferPointer() as *const u8,
                        b.GetBufferSize(),
                    );
                    String::from_utf8_lossy(slice).into_owned()
                })
                .unwrap_or_else(|| format!("{e:?}"));
            return Err(anyhow!("HLSL compile error ({entry:?}): {msg}"));
        }
        code.context("D3DCompile returned null blob")
    }
}

fn compile_shaders(
    device: &ID3D11Device,
    src: &str,
) -> Result<(ID3D11VertexShader, ID3D11PixelShader)> {
    let vs_blob = compile_blob(src, s!("vs_main"), s!("vs_5_0"))?;
    let ps_blob = compile_blob(src, s!("ps_main"), s!("ps_5_0"))?;
    unsafe {
        let vs_bytes = std::slice::from_raw_parts(
            vs_blob.GetBufferPointer() as *const u8,
            vs_blob.GetBufferSize(),
        );
        let ps_bytes = std::slice::from_raw_parts(
            ps_blob.GetBufferPointer() as *const u8,
            ps_blob.GetBufferSize(),
        );
        let mut vs = None;
        device
            .CreateVertexShader(vs_bytes, None, Some(&mut vs))
            .context("CreateVertexShader fx_flock")?;
        let mut ps = None;
        device
            .CreatePixelShader(ps_bytes, None, Some(&mut ps))
            .context("CreatePixelShader fx_flock")?;
        Ok((
            vs.context("fx_flock VS is null")?,
            ps.context("fx_flock PS is null")?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn sample_trigger() -> FxTriggerPhys {
        FxTriggerPhys {
            token: 42,
            rect_px: [100.0, 20.0, 264.0, 60.0],
            corner_radius_px: 10.0,
            click_px: [140.0, 40.0],
            dpi_scale: 1.0,
        }
    }

    #[test]
    fn flock_burst_tracks_progress_and_completes() {
        let t0 = Instant::now();
        let burst = FlockBurst::new(sample_trigger(), t0);
        assert!(burst.is_alive(t0));
        assert!(burst.total_dur > 0.42 && burst.total_dur < 0.70);

        let mid = burst
            .to_gpu(t0 + Duration::from_millis(240))
            .expect("burst should be active mid-flight");
        assert!(mid.progress > 0.30 && mid.progress < 0.70);
        assert!((mid.fade_mul - 1.0).abs() < 0.001);

        let after_end = t0 + Duration::from_secs(1);
        assert!(!burst.is_alive(after_end));
        assert!(burst.to_gpu(after_end).is_none());
    }

    #[test]
    fn cancelled_burst_fades_out_promptly() {
        let t0 = Instant::now();
        let mut burst = FlockBurst::new(sample_trigger(), t0);
        let t_cancel = t0 + Duration::from_millis(60);
        burst.cancelled_at = Some(t_cancel);
        assert!(burst.is_alive(t_cancel + Duration::from_millis(40)));
        assert!(!burst.is_alive(t_cancel + Duration::from_millis(200)));
    }

    #[test]
    fn flock_hlsl_compiles_cleanly() {
        compile_blob(FALLBACK_HLSL, s!("vs_main"), s!("vs_5_0"))
            .expect("fx_flock vs_main should compile");
        compile_blob(FALLBACK_HLSL, s!("ps_main"), s!("ps_5_0"))
            .expect("fx_flock ps_main should compile");
    }
}

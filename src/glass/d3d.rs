use crate::glass::params::FileMtimeWatcher;
use anyhow::{Context, Result, anyhow};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, WAIT_OBJECT_0},
        Graphics::{
            Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile},
            Direct3D::{
                D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob,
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
            Dxgi::{
                Common::{
                    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
                },
                CreateDXGIFactory1, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
                DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter1,
                IDXGIDevice, IDXGIDevice1, IDXGIDevice3, IDXGIFactory2, IDXGIOutput,
                IDXGISwapChain1, IDXGISwapChain2,
            },
        },
        System::Threading::WaitForSingleObjectEx,
    },
    core::{Interface, PCSTR, s},
};

const FALLBACK_HLSL: &str = include_str!("../../shaders/glass.hlsl");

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
}

pub struct D3DGlassRenderer {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub output: IDXGIOutput,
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
            if let Ok(dxgi_device1) = device.cast::<IDXGIDevice1>() {
                let _ = dxgi_device1.SetMaximumFrameLatency(1);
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
                BufferCount: 2,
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
                    let _ = sc2.SetMaximumFrameLatency(1);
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

            let shader_src = std::fs::read_to_string("shaders/glass.hlsl")
                .unwrap_or_else(|_| FALLBACK_HLSL.to_string());
            let (vs, ps) = compile_shaders(&device, &shader_src)?;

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

            Ok(Self {
                device,
                context,
                output,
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

    pub fn wait_for_frame(&self, timeout_ms: u32) -> bool {
        if self.waitable_obj.is_invalid() {
            return true;
        }
        unsafe { WaitForSingleObjectEx(self.waitable_obj, timeout_ms, false) == WAIT_OBJECT_0 }
    }

    /// Submits deferred D3D11 resource destructions (such as closed WGC pool surfaces)
    /// to WDDM immediately without evicting active shader/blur textures.
    pub fn flush(&self) {
        unsafe {
            self.context.Flush();
        }
    }

    /// Flushes deferred D3D11 destructions and asks DXGI/WDDM to trim driver-cached
    /// memory when the glass pipeline enters long-term idle (`Asleep`).
    pub fn trim(&self) {
        self.flush();
        if let Ok(dxgi3) = self.device.cast::<IDXGIDevice3>() {
            unsafe {
                dxgi3.Trim();
            }
        }
    }

    pub fn render_frame(
        &self,
        params: &GlassParamsCb,
        sharp_srv: Option<&ID3D11ShaderResourceView>,
        blur_srv: Option<&ID3D11ShaderResourceView>,
    ) -> Result<()> {
        self.render_frame_with_overlay(params, sharp_srv, blur_srv, || {})
    }

    pub fn render_frame_with_overlay<F: FnOnce()>(
        &self,
        params: &GlassParamsCb,
        sharp_srv: Option<&ID3D11ShaderResourceView>,
        blur_srv: Option<&ID3D11ShaderResourceView>,
        draw_overlay: F,
    ) -> Result<()> {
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
            // Sync interval 0 does not ask DXGI to queue another vsync frame.
            // The frame-latency waitable is already signaled, so this Present fills the one open slot.
            self.swap_chain
                .Present(0, DXGI_PRESENT(0))
                .ok()
                .context("SwapChain Present")?;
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
        }
        Ok(())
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

fn compile_blob(src: &str, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    unsafe {
        let mut code: Option<ID3DBlob> = None;
        let mut errs: Option<ID3DBlob> = None;
        let res = D3DCompile(
            src.as_ptr() as *const _,
            src.len(),
            s!("shaders/glass.hlsl"),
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
            return Err(anyhow!("HLSL compile error ({}): {}", entry.display(), msg));
        }
        code.ok_or_else(|| anyhow!("D3DCompile returned null blob"))
    }
}

fn compile_shaders(
    device: &ID3D11Device,
    src: &str,
) -> Result<(ID3D11VertexShader, ID3D11PixelShader)> {
    unsafe {
        let vs_blob = compile_blob(src, s!("vs_main"), s!("vs_5_0"))?;
        let ps_blob = compile_blob(src, s!("ps_main"), s!("ps_5_0"))?;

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
            .context("CreateVertexShader")?;
        let mut ps = None;
        device
            .CreatePixelShader(ps_bytes, None, Some(&mut ps))
            .context("CreatePixelShader")?;

        Ok((vs.unwrap(), ps.unwrap()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glass_hlsl_compiles_cleanly() {
        compile_blob(FALLBACK_HLSL, s!("vs_main"), s!("vs_5_0"))
            .expect("glass.hlsl vs_main should compile");
        compile_blob(FALLBACK_HLSL, s!("ps_main"), s!("ps_5_0"))
            .expect("glass.hlsl ps_main should compile");
    }
}

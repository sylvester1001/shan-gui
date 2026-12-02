use crate::glass::params::FileMtimeWatcher;
use anyhow::{Context, Result, anyhow};
use windows::{
    Win32::Graphics::{
        Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile},
        Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D11_SRV_DIMENSION_TEXTURE2D, ID3DBlob},
        Direct3D11::{
            D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
            D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE_DISCARD,
            D3D11_MAPPED_SUBRESOURCE, D3D11_RENDER_TARGET_VIEW_DESC, D3D11_RTV_DIMENSION_TEXTURE2D,
            D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_TEX2D_RTV, D3D11_TEX2D_SRV,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT,
            ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
            ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
            ID3D11VertexShader,
        },
        Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC},
    },
    core::{PCSTR, s},
};

const BLUR_HLSL: &str = include_str!("../../shaders/blur.hlsl");

#[repr(C)]
#[derive(Clone, Copy)]
struct BlurCb {
    texel_step: [f32; 2],
    sigma_taps: f32,
    half_taps: i32,
}

struct RenderTargetTex {
    tex: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    srv: ID3D11ShaderResourceView,
    width: u32,
    height: u32,
}

impl RenderTargetTex {
    fn new(device: &ID3D11Device, width: u32, height: u32, format: DXGI_FORMAT) -> Result<Self> {
        let width = width.max(1);
        let height = height.max(1);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };

        let mut tex = None;
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .context("CreateTexture2D for blur target")?;
        }
        let tex = tex.context("Blur target texture is null")?;

        let rtv_desc = D3D11_RENDER_TARGET_VIEW_DESC {
            Format: format,
            ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
            Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_RENDER_TARGET_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
            },
        };
        let mut rtv = None;
        unsafe {
            device
                .CreateRenderTargetView(&tex, Some(&rtv_desc), Some(&mut rtv))
                .context("CreateRenderTargetView for blur target")?;
        }
        let rtv = rtv.context("Blur target RTV is null")?;

        let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let mut srv = None;
        unsafe {
            device
                .CreateShaderResourceView(&tex, Some(&srv_desc), Some(&mut srv))
                .context("CreateShaderResourceView for blur target")?;
        }
        let srv = srv.context("Blur target SRV is null")?;

        Ok(Self {
            tex,
            rtv,
            srv,
            width,
            height,
        })
    }
}

pub struct DualKawaseBlur {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps_gauss: ID3D11PixelShader,
    shader_watcher: FileMtimeWatcher,
    cb: ID3D11Buffer,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    scratch_full: Option<RenderTargetTex>,
    half_a: RenderTargetTex,
    half_b: RenderTargetTex,
    output: RenderTargetTex,
}

impl DualKawaseBlur {
    pub fn matches(&self, width: u32, height: u32) -> bool {
        self.width == width && self.height == height
    }

    /// Reallocates only the intermediate render targets for a new plate size while
    /// preserving the compiled vertex/pixel shaders and constant buffer (zero `D3DCompile`).
    pub fn resize(&mut self, width: u32, height: u32, format: DXGI_FORMAT) -> Result<()> {
        let width = width.max(1);
        let height = height.max(1);
        if self.width == width && self.height == height && self.format == format {
            return Ok(());
        }
        let (half_a, half_b, output) = create_targets(&self.device, width, height, format)?;
        self.width = width;
        self.height = height;
        self.format = format;
        self.scratch_full = None;
        self.half_a = half_a;
        self.half_b = half_b;
        self.output = output;
        Ok(())
    }

    pub fn output_srv(&self) -> &ID3D11ShaderResourceView {
        &self.output.srv
    }

    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Result<Self> {
        let src =
            std::fs::read_to_string("shaders/blur.hlsl").unwrap_or_else(|_| BLUR_HLSL.to_string());
        let (vs, ps_gauss) = compile_blur_shaders(&device, &src)?;

        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<BlurCb>() as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let mut cb = None;
        unsafe {
            device
                .CreateBuffer(&cb_desc, None, Some(&mut cb))
                .context("Create blur constant buffer")?;
        }
        let cb = cb.context("Blur constant buffer is null")?;

        let (half_a, half_b, output) = create_targets(&device, width, height, format)?;

        Ok(Self {
            device,
            context,
            vs,
            ps_gauss,
            shader_watcher: FileMtimeWatcher::new("shaders/blur.hlsl", true),
            cb,
            width: width.max(1),
            height: height.max(1),
            format,
            scratch_full: None,
            half_a,
            half_b,
            output,
        })
    }

    /// Checks `shaders/blur.hlsl` mtime every 500ms; keeps previous shaders on compile error.
    pub fn poll_hot_reload(&mut self) -> bool {
        let Some(src) = self.shader_watcher.poll_changed() else {
            return false;
        };
        match compile_blur_shaders(&self.device, &src) {
            Ok((vs, ps_gauss)) => {
                self.vs = vs;
                self.ps_gauss = ps_gauss;
                log::info!("Hot-reloaded shaders/blur.hlsl");
                true
            }
            Err(err) => {
                log::warn!("Hot-reload shaders/blur.hlsl failed (keeping previous shader): {err}");
                false
            }
        }
    }

    /// Runs continuous separable Gaussian blur so text strokes melt smoothly with zero ghost rings.
    /// Uses full-resolution Gaussian for `blur_radius_phys <= 6.0` and 1/2-res Gaussian above that.
    pub fn run(
        &mut self,
        src_tex: &ID3D11Texture2D,
        src_srv: &ID3D11ShaderResourceView,
        src_format: DXGI_FORMAT,
        sampler: &ID3D11SamplerState,
        blend_state: &ID3D11BlendState,
        blur_radius_phys: f32,
    ) -> Result<()> {
        if src_format != self.format {
            let (half_a, half_b, output) =
                create_targets(&self.device, self.width, self.height, src_format)?;
            self.scratch_full = None;
            self.half_a = half_a;
            self.half_b = half_b;
            self.output = output;
            self.format = src_format;
        }

        let clamped_radius = blur_radius_phys.clamp(0.0, 48.0);
        if clamped_radius <= 0.05 {
            unsafe {
                self.context.CopyResource(&self.output.tex, src_tex);
            }
            return Ok(());
        }

        unsafe {
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.IASetInputLayout(None);
            self.context.VSSetShader(&self.vs, None);
            self.context.OMSetBlendState(blend_state, None, 0xFFFF_FFFF);
            self.context
                .PSSetSamplers(0, Some(&[Some(sampler.clone())]));

            if clamped_radius <= 6.0 {
                // Full-resolution 2-pass separable Gaussian (zero aliasing / zero text ghosting);
                // allocate `scratch_full` lazily since default themes use `blur_radius > 6.0`.
                if self.scratch_full.is_none() {
                    self.scratch_full = Some(RenderTargetTex::new(
                        &self.device,
                        self.width,
                        self.height,
                        self.format,
                    )?);
                }
                let scratch = self.scratch_full.as_ref().expect("scratch_full allocated");
                let sigma = (clamped_radius * 0.70).max(0.35);
                let half_taps = ((sigma * 3.0).ceil() as i32).clamp(2, 12);
                self.draw_gauss_pass(
                    src_srv,
                    scratch,
                    [1.0 / self.width as f32, 0.0],
                    sigma,
                    half_taps,
                )?;
                self.draw_gauss_pass(
                    &scratch.srv,
                    &self.output,
                    [0.0, 1.0 / self.height as f32],
                    sigma,
                    half_taps,
                )?;
            } else {
                // Large radius: 1/2-res H-pass directly from full-res src, then V-pass upscaling to output
                let sigma_half = ((clamped_radius * 0.70) * 0.5).max(1.5);
                let half_taps = ((sigma_half * 3.0).ceil() as i32).clamp(4, 14);
                self.draw_gauss_pass(
                    src_srv,
                    &self.half_a,
                    [1.0 / self.width as f32 * 2.0, 0.0],
                    sigma_half,
                    half_taps,
                )?;
                self.draw_gauss_pass(
                    &self.half_a.srv,
                    &self.half_b,
                    [0.0, 1.0 / self.half_a.height as f32],
                    sigma_half,
                    half_taps,
                )?;
                // Smooth bilinear copy back to full-res output (sigma 0.35 -> tap radius 0)
                self.draw_gauss_pass(&self.half_b.srv, &self.output, [0.0, 0.0], 0.35, 0)?;
            }

            self.context.PSSetShaderResources(0, Some(&[None]));
        }

        Ok(())
    }

    unsafe fn draw_gauss_pass(
        &self,
        src_srv: &ID3D11ShaderResourceView,
        dst: &RenderTargetTex,
        texel_step: [f32; 2],
        sigma_taps: f32,
        half_taps: i32,
    ) -> Result<()> {
        let cb_data = BlurCb {
            texel_step,
            sigma_taps,
            half_taps,
        };

        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&self.cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .context("Map blur CB")?;
            std::ptr::copy_nonoverlapping(
                &cb_data as *const BlurCb,
                mapped.pData as *mut BlurCb,
                1,
            );
            self.context.Unmap(&self.cb, 0);

            self.context.PSSetShaderResources(0, Some(&[None]));
            self.context
                .OMSetRenderTargets(Some(&[Some(dst.rtv.clone())]), None);
            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: dst.width as f32,
                Height: dst.height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.context.RSSetViewports(Some(&[vp]));
            self.context.PSSetShader(&self.ps_gauss, None);
            self.context
                .PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            self.context
                .PSSetShaderResources(0, Some(&[Some(src_srv.clone())]));
            self.context.Draw(3, 0);
        }
        Ok(())
    }
}

fn create_targets(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<(RenderTargetTex, RenderTargetTex, RenderTargetTex)> {
    let half_w = (width / 2).max(1);
    let half_h = (height / 2).max(1);

    let half_a = RenderTargetTex::new(device, half_w, half_h, format)?;
    let half_b = RenderTargetTex::new(device, half_w, half_h, format)?;
    let output = RenderTargetTex::new(device, width, height, format)?;
    Ok((half_a, half_b, output))
}

fn compile_blob(src: &str, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    unsafe {
        let mut code: Option<ID3DBlob> = None;
        let mut errs: Option<ID3DBlob> = None;
        let res = D3DCompile(
            src.as_ptr() as *const _,
            src.len(),
            s!("shaders/blur.hlsl"),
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
            return Err(anyhow!(
                "Blur HLSL compile error ({}): {}",
                entry.display(),
                msg
            ));
        }
        code.ok_or_else(|| anyhow!("D3DCompile returned null blob"))
    }
}

fn compile_blur_shaders(
    device: &ID3D11Device,
    src: &str,
) -> Result<(ID3D11VertexShader, ID3D11PixelShader)> {
    unsafe {
        let vs_blob = compile_blob(src, s!("vs_main"), s!("vs_5_0"))?;
        let ps_blob = compile_blob(src, s!("ps_gaussian"), s!("ps_5_0"))?;

        let mut vs = None;
        device
            .CreateVertexShader(
                std::slice::from_raw_parts(
                    vs_blob.GetBufferPointer() as *const u8,
                    vs_blob.GetBufferSize(),
                ),
                None,
                Some(&mut vs),
            )
            .context("Create blur VS")?;

        let mut ps = None;
        device
            .CreatePixelShader(
                std::slice::from_raw_parts(
                    ps_blob.GetBufferPointer() as *const u8,
                    ps_blob.GetBufferSize(),
                ),
                None,
                Some(&mut ps),
            )
            .context("Create blur Gaussian PS")?;

        Ok((vs.unwrap(), ps.unwrap()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blur_hlsl_compiles_cleanly() {
        compile_blob(BLUR_HLSL, s!("vs_main"), s!("vs_5_0"))
            .expect("blur.hlsl vs_main should compile");
        compile_blob(BLUR_HLSL, s!("ps_gaussian"), s!("ps_5_0"))
            .expect("blur.hlsl ps_gaussian should compile");
    }
}

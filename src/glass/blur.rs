use anyhow::{Context, Result, anyhow};
use crate::glass::params::FileMtimeWatcher;
use windows::{
    Win32::Graphics::{
        Direct3D::{
            D3D11_SRV_DIMENSION_TEXTURE2D, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob,
        },
        Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile},
        Direct3D11::{
            D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
            D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE_DISCARD,
            D3D11_MAPPED_SUBRESOURCE, D3D11_RENDER_TARGET_VIEW_DESC, D3D11_RTV_DIMENSION_TEXTURE2D,
            D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_TEX2D_RTV, D3D11_TEX2D_SRV,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT,
            ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext,
            ID3D11PixelShader, ID3D11RenderTargetView, ID3D11SamplerState,
            ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
        },
        Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC},
    },
    core::{PCSTR, s},
};

const BLUR_HLSL: &str = include_str!("../../shaders/blur.hlsl");

#[repr(C)]
#[derive(Clone, Copy)]
struct BlurCb {
    texel_size: [f32; 2],
    offset: [f32; 2],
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
    ps_down: ID3D11PixelShader,
    ps_up: ID3D11PixelShader,
    ps_mix: ID3D11PixelShader,
    shader_watcher: FileMtimeWatcher,
    cb: ID3D11Buffer,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    half: RenderTargetTex,
    quarter: RenderTargetTex,
    up_half: RenderTargetTex,
    output: RenderTargetTex,
}

impl DualKawaseBlur {
    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Result<Self> {
        let src =
            std::fs::read_to_string("shaders/blur.hlsl").unwrap_or_else(|_| BLUR_HLSL.to_string());
        let (vs, ps_down, ps_up, ps_mix) = compile_blur_shaders(&device, &src)?;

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

        let (half, quarter, up_half, output) = create_pyramid(&device, width, height, format)?;

        Ok(Self {
            device,
            context,
            vs,
            ps_down,
            ps_up,
            ps_mix,
            shader_watcher: FileMtimeWatcher::new("shaders/blur.hlsl", true),
            cb,
            width: width.max(1),
            height: height.max(1),
            format,
            half,
            quarter,
            up_half,
            output,
        })
    }

    pub fn output_srv(&self) -> &ID3D11ShaderResourceView {
        &self.output.srv
    }

    /// Checks `shaders/blur.hlsl` mtime every 500ms; keeps previous shaders on compile error.
    pub fn poll_hot_reload(&mut self) -> bool {
        let Some(src) = self.shader_watcher.poll_changed() else {
            return false;
        };
        match compile_blur_shaders(&self.device, &src) {
            Ok((vs, ps_down, ps_up, ps_mix)) => {
                self.vs = vs;
                self.ps_down = ps_down;
                self.ps_up = ps_up;
                self.ps_mix = ps_mix;
                log::info!("Hot-reloaded shaders/blur.hlsl");
                true
            }
            Err(err) => {
                log::warn!("Hot-reload shaders/blur.hlsl failed (keeping previous shader): {err}");
                false
            }
        }
    }

    /// Runs 2-level Dual Kawase blur (1/1 -> 1/2 -> 1/4 -> 1/2 -> 1/1) on `src_tex` / `src_srv`.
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
            let (half, quarter, up_half, output) =
                create_pyramid(&self.device, self.width, self.height, src_format)?;
            self.half = half;
            self.quarter = quarter;
            self.up_half = up_half;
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

            if clamped_radius <= 2.5 {
                // Ultra-light glass haze: 1/2 downsample + smooth crossfade with sharp original
                let down_off = 0.2 * clamped_radius;
                let mix = (clamped_radius / 2.5).clamp(0.0, 1.0);
                self.draw_pass(
                    src_srv,
                    None,
                    self.width,
                    self.height,
                    &self.half,
                    &self.ps_down,
                    [down_off, down_off],
                )?;
                self.draw_pass(
                    &self.half.srv,
                    Some(src_srv),
                    self.half.width,
                    self.half.height,
                    &self.output,
                    &self.ps_mix,
                    [0.0, mix],
                )?;
            } else if clamped_radius <= 6.0 {
                // Light 1-level Dual Kawase (1/1 -> 1/2 -> 1/1)
                let t = clamped_radius - 2.5;
                let down_off = 0.2 + 0.2 * t;
                let up_off = 0.25 + 0.22 * t;
                self.draw_pass(
                    src_srv,
                    None,
                    self.width,
                    self.height,
                    &self.half,
                    &self.ps_down,
                    [down_off, down_off],
                )?;
                self.draw_pass(
                    &self.half.srv,
                    None,
                    self.half.width,
                    self.half.height,
                    &self.output,
                    &self.ps_up,
                    [up_off, up_off],
                )?;
            } else {
                // Full 2-level Dual Kawase (1/1 -> 1/2 -> 1/4 -> 1/2 -> 1/1)
                let k = (clamped_radius - 6.0) / 8.0;
                let down_off = 0.4 + 0.75 * k;
                let up_off = 0.45 + 0.85 * k;

                self.draw_pass(
                    src_srv,
                    None,
                    self.width,
                    self.height,
                    &self.half,
                    &self.ps_down,
                    [down_off, down_off],
                )?;
                self.draw_pass(
                    &self.half.srv,
                    None,
                    self.half.width,
                    self.half.height,
                    &self.quarter,
                    &self.ps_down,
                    [down_off, down_off],
                )?;
                self.draw_pass(
                    &self.quarter.srv,
                    None,
                    self.quarter.width,
                    self.quarter.height,
                    &self.up_half,
                    &self.ps_up,
                    [up_off, up_off],
                )?;
                self.draw_pass(
                    &self.up_half.srv,
                    None,
                    self.up_half.width,
                    self.up_half.height,
                    &self.output,
                    &self.ps_up,
                    [up_off, up_off],
                )?;
            }

            // Unbind SRVs cleanly
            self.context.PSSetShaderResources(0, Some(&[None, None]));
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_pass(
        &self,
        src_srv: &ID3D11ShaderResourceView,
        sharp_srv: Option<&ID3D11ShaderResourceView>,
        src_w: u32,
        src_h: u32,
        dst: &RenderTargetTex,
        ps: &ID3D11PixelShader,
        offset: [f32; 2],
    ) -> Result<()> {
        let cb_data = BlurCb {
            texel_size: [1.0 / src_w.max(1) as f32, 1.0 / src_h.max(1) as f32],
            offset,
        };

        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&self.cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .context("Map blur CB")?;
            std::ptr::copy_nonoverlapping(&cb_data as *const BlurCb, mapped.pData as *mut BlurCb, 1);
            self.context.Unmap(&self.cb, 0);

            self.context.PSSetShaderResources(0, Some(&[None, None]));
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
            self.context.PSSetShader(ps, None);
            self.context
                .PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            self.context.PSSetShaderResources(
                0,
                Some(&[Some(src_srv.clone()), sharp_srv.cloned()]),
            );
            self.context.Draw(3, 0);
        }
        Ok(())
    }
}

fn create_pyramid(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<(RenderTargetTex, RenderTargetTex, RenderTargetTex, RenderTargetTex)> {
    let half_w = (width / 2).max(1);
    let half_h = (height / 2).max(1);
    let quarter_w = (width / 4).max(1);
    let quarter_h = (height / 4).max(1);

    let half = RenderTargetTex::new(device, half_w, half_h, format)?;
    let quarter = RenderTargetTex::new(device, quarter_w, quarter_h, format)?;
    let up_half = RenderTargetTex::new(device, half_w, half_h, format)?;
    let output = RenderTargetTex::new(device, width, height, format)?;
    Ok((half, quarter, up_half, output))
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
            return Err(anyhow!("Blur HLSL compile error ({}): {}", entry.display(), msg));
        }
        code.ok_or_else(|| anyhow!("D3DCompile returned null blob"))
    }
}

fn compile_blur_shaders(
    device: &ID3D11Device,
    src: &str,
) -> Result<(
    ID3D11VertexShader,
    ID3D11PixelShader,
    ID3D11PixelShader,
    ID3D11PixelShader,
)> {
    unsafe {
        let vs_blob = compile_blob(src, s!("vs_main"), s!("vs_5_0"))?;
        let down_blob = compile_blob(src, s!("ps_downsample"), s!("ps_5_0"))?;
        let up_blob = compile_blob(src, s!("ps_upsample"), s!("ps_5_0"))?;
        let mix_blob = compile_blob(src, s!("ps_mix"), s!("ps_5_0"))?;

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

        let mut ps_down = None;
        device
            .CreatePixelShader(
                std::slice::from_raw_parts(
                    down_blob.GetBufferPointer() as *const u8,
                    down_blob.GetBufferSize(),
                ),
                None,
                Some(&mut ps_down),
            )
            .context("Create blur downsample PS")?;

        let mut ps_up = None;
        device
            .CreatePixelShader(
                std::slice::from_raw_parts(
                    up_blob.GetBufferPointer() as *const u8,
                    up_blob.GetBufferSize(),
                ),
                None,
                Some(&mut ps_up),
            )
            .context("Create blur upsample PS")?;

        let mut ps_mix = None;
        device
            .CreatePixelShader(
                std::slice::from_raw_parts(
                    mix_blob.GetBufferPointer() as *const u8,
                    mix_blob.GetBufferSize(),
                ),
                None,
                Some(&mut ps_mix),
            )
            .context("Create blur mix PS")?;

        Ok((
            vs.unwrap(),
            ps_down.unwrap(),
            ps_up.unwrap(),
            ps_mix.unwrap(),
        ))
    }
}

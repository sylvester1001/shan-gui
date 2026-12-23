//! Pass-2 premultiplied-BGRA menu/preview overlay pipeline and incremental GPU texture upload.

use anyhow::{Context, Result};
use windows::Win32::Graphics::{
    Direct3D::D3D11_SRV_DIMENSION_TEXTURE2D,
    Direct3D11::{
        D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC,
        D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BOX,
        D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE, D3D11_SHADER_RESOURCE_VIEW_DESC,
        D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, ID3D11BlendState, ID3D11Buffer, ID3D11Device,
        ID3D11PixelShader, ID3D11VertexShader,
    },
    Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
};

use crate::glass::{bridge, d3d::D3DGlassRenderer, shaders};

use super::GlassPlate;

#[cfg(test)]
pub(super) const OVERLAY_HLSL: &str = include_str!("../../../shaders/plate_overlay.hlsl");

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct OverlayCb {
    pub(super) new_offset_px: [f32; 2],
    pub(super) new_size_px: [f32; 2],
    pub(super) old_offset_px: [f32; 2],
    pub(super) old_size_px: [f32; 2],
    pub(super) clip_center_px: [f32; 2],
    pub(super) clip_half_px: [f32; 2],
    pub(super) clip_radius_px: f32,
    pub(super) clip_power: f32,
    pub(super) new_opacity: f32,
    pub(super) old_opacity: f32,
    pub(super) new_blur_px: f32,
    pub(super) old_blur_px: f32,
    pub(super) glow_strength: f32,
    pub(super) glow_opacity: f32,
    pub(super) glow_box: [f32; 4],
    pub(super) glow_cursor_time: [f32; 4],
    pub(super) refract_zoom: [f32; 4],
}

pub(super) struct OverlayPipeline {
    pub(super) vs: ID3D11VertexShader,
    pub(super) ps: ID3D11PixelShader,
    pub(super) cb: ID3D11Buffer,
    pub(super) blend: ID3D11BlendState,
}

impl OverlayPipeline {
    pub(super) fn new(device: &ID3D11Device) -> Result<Self> {
        let (vs, ps) = shaders::create_vs_ps_from_dxbc(
            device,
            shaders::PLATE_OVERLAY_VS_DXBC,
            shaders::PLATE_OVERLAY_PS_DXBC,
            "menu overlay",
        )?;
        unsafe {
            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<OverlayCb>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut cb = None;
            device
                .CreateBuffer(&cb_desc, None, Some(&mut cb))
                .context("CreateBuffer menu overlay cb")?;
            let cb = cb.context("overlay cb null")?;

            let mut blend_desc = D3D11_BLEND_DESC::default();
            let rt = &mut blend_desc.RenderTarget[0];
            rt.BlendEnable = true.into();
            rt.SrcBlend = D3D11_BLEND_ONE;
            rt.DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
            rt.BlendOp = D3D11_BLEND_OP_ADD;
            rt.SrcBlendAlpha = D3D11_BLEND_ONE;
            rt.DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
            rt.BlendOpAlpha = D3D11_BLEND_OP_ADD;
            rt.RenderTargetWriteMask = 0x0F;
            let mut blend = None;
            device
                .CreateBlendState(&blend_desc, Some(&mut blend))
                .context("CreateBlendState menu overlay")?;
            let blend = blend.context("overlay blend state null")?;

            Ok(Self { vs, ps, cb, blend })
        }
    }
}


impl GlassPlate {
    pub(super) fn clear_overlay(&mut self) {
        self.overlay_tex = None;
        self.overlay_srv = None;
        self.overlay_size = (0, 0);
    }

    pub(super) fn clear_prev_overlay(&mut self) {
        self.prev_overlay_tex = None;
        self.prev_overlay_srv = None;
        self.prev_overlay_size = (0, 0);
    }

    /// Creates the menu plate HWND as `WS_VISIBLE` with a live, transparent
    /// DirectComposition target and registers it in `BAR_HWNDS` *before*
    /// `WgcSession::start()`, matching `glass_hwnd` so DWM binds WGC exclusion
    /// to its active visual tree from the very first frame.

    pub(super) fn upload_overlay(
        &mut self,
        renderer: &D3DGlassRenderer,
        upload: &bridge::OverlayUpload,
    ) -> Result<()> {
        let (width, height) = match upload {
            bridge::OverlayUpload::Full { width, height, .. }
            | bridge::OverlayUpload::Bands { width, height, .. } => (*width, *height),
        };
        if width == 0 || height == 0 {
            return Ok(());
        }
        if self.overlay_pipeline.is_none() {
            self.overlay_pipeline = Some(OverlayPipeline::new(&renderer.device)?);
        }
        if self.overlay_size != (width, height) || self.overlay_tex.is_none() {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            unsafe {
                renderer
                    .device
                    .CreateTexture2D(&desc, None, Some(&mut tex))
                    .context("CreateTexture2D menu overlay")?;
            }
            let tex = tex.context("overlay texture null")?;
            let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            };
            let mut srv = None;
            unsafe {
                renderer
                    .device
                    .CreateShaderResourceView(&tex, Some(&srv_desc), Some(&mut srv))
                    .context("CreateShaderResourceView menu overlay")?;
            }
            self.overlay_tex = Some(tex);
            self.overlay_srv = srv;
            self.overlay_size = (width, height);
        }
        let Some(tex) = self.overlay_tex.as_ref() else {
            return Ok(());
        };
        match upload {
            bridge::OverlayUpload::Full { pixels, .. } => {
                let expected = (width as usize).saturating_mul(height as usize);
                if pixels.len() >= expected {
                    unsafe {
                        renderer.context.UpdateSubresource(
                            tex,
                            0,
                            None,
                            pixels.as_ptr().cast(),
                            width * 4,
                            0,
                        );
                    }
                }
            }
            bridge::OverlayUpload::Bands { bands, .. } => {
                for band in bands {
                    let y0 = band.y0.min(height);
                    let y1 = band.y1.min(height);
                    if y0 >= y1 {
                        continue;
                    }
                    let expected = (width as usize).saturating_mul((y1 - y0) as usize);
                    if band.pixels.len() < expected {
                        continue;
                    }
                    let region = D3D11_BOX {
                        left: 0,
                        top: y0,
                        front: 0,
                        right: width,
                        bottom: y1,
                        back: 1,
                    };
                    unsafe {
                        renderer.context.UpdateSubresource(
                            tex,
                            0,
                            Some(&region),
                            band.pixels.as_ptr().cast(),
                            width * 4,
                            0,
                        );
                    }
                }
            }
        }
        Ok(())
    }

}

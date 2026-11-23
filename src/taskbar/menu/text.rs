//! Menu text through DirectWrite, using the bar's Latin and CJK faces.
//!
//! Grayscale natural rendering matches a composited window. GDI's default
//! font and ClearType fringe do not.

use anyhow::{Context, Result};
use windows::{
    Win32::{
        Graphics::{
            Direct2D::{
                Common::D2D1_COLOR_F, D2D1_DEBUG_LEVEL_NONE, D2D1_FACTORY_OPTIONS,
                D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT,
                D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
                D2D1_RENDER_TARGET_USAGE_NONE, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
                D2D1CreateFactory, ID2D1Factory,
            },
            DirectWrite::{
                DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_WEIGHT, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC, DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_TEXT_METRICS, DWRITE_TEXT_RANGE, DWriteCreateFactory, IDWriteFactory,
                IDWriteTextFormat, IDWriteTextLayout,
            },
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Imaging::{
                CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
                WICBitmapCacheOnDemand,
            },
        },
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        },
    },
    core::{PCWSTR, w},
};
use windows_numerics::Vector2;

use crate::ui::typography::MenuFonts;

const FONT_PX: f32 = 12.0;

pub(super) struct LabelPaint {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub color: u32,
}

pub(super) fn text_size(text: &str, fonts: &MenuFonts, scale: f32) -> Result<(i32, i32)> {
    let draw = DrawContext::new()?;
    let layout = draw.layout(text, fonts, scale, 10_000.0)?;
    let mut metrics = DWRITE_TEXT_METRICS::default();
    unsafe { layout.GetMetrics(&mut metrics) }.context("text metrics")?;
    Ok((
        metrics.width.round().max(1.0) as i32,
        metrics.height.round().max(1.0) as i32,
    ))
}

/// Draws labels into `pixels` (premultiplied BGRA). Existing pixels stay underneath.
pub(super) fn paint_labels(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    labels: &[LabelPaint],
    fonts: &MenuFonts,
    scale: f32,
) -> Result<()> {
    if labels.is_empty() || width <= 0 || height <= 0 {
        return Ok(());
    }
    let draw = DrawContext::new()?;
    unsafe {
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .context("WIC factory")?;
        let bitmap = wic
            .CreateBitmap(
                width as u32,
                height as u32,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapCacheOnDemand,
            )
            .context("WIC bitmap")?;
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: windows::Win32::Graphics::Direct2D::Common::D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode:
                    windows::Win32::Graphics::Direct2D::Common::D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let target = draw
            .d2d
            .CreateWicBitmapRenderTarget(&bitmap, &props)
            .context("menu text render target")?;
        let mode = draw.factory.CreateCustomRenderingParams(
            1.8,
            0.5,
            0.0,
            windows::Win32::Graphics::DirectWrite::DWRITE_PIXEL_GEOMETRY_FLAT,
            DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
        )?;
        target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        target.SetTextRenderingParams(&mode);
        target.BeginDraw();
        for label in labels {
            let layout = draw.layout(&label.text, fonts, scale, (width as f32) - label.x)?;
            let brush = target
                .CreateSolidColorBrush(&color_f(label.color), None)
                .context("text brush")?;
            target.DrawTextLayout(
                Vector2 {
                    X: label.x,
                    Y: label.y,
                },
                &layout,
                &brush,
                windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
            );
        }
        target.EndDraw(None, None).context("menu text EndDraw")?;
        let stride = (width as u32) * 4;
        let mut packed = vec![0u8; stride as usize * height as usize];
        bitmap
            .CopyPixels(std::ptr::null(), stride, &mut packed)
            .context("copy menu text")?;
        for (index, pixel) in pixels.iter_mut().enumerate() {
            let offset = index * 4;
            if offset + 3 >= packed.len() {
                break;
            }
            let src = u32::from_le_bytes([
                packed[offset],
                packed[offset + 1],
                packed[offset + 2],
                packed[offset + 3],
            ]);
            if src >> 24 == 0 {
                continue;
            }
            *pixel = over(src, *pixel);
        }
    }
    Ok(())
}

struct DrawContext {
    factory: IDWriteFactory,
    d2d: ID2D1Factory,
    format: IDWriteTextFormat,
}

impl DrawContext {
    fn new() -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let factory: IDWriteFactory =
                DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).context("DirectWrite factory")?;
            let options = D2D1_FACTORY_OPTIONS {
                debugLevel: D2D1_DEBUG_LEVEL_NONE,
            };
            let d2d: ID2D1Factory =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, Some(&options))
                    .context("Direct2D factory")?;
            let format = factory
                .CreateTextFormat(
                    w!("Segoe UI"),
                    None,
                    DWRITE_FONT_WEIGHT(400),
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    FONT_PX,
                    w!("zh-CN"),
                )
                .context("text format")?;
            format
                .SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)
                .ok()
                .context("text alignment")?;
            format
                .SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)
                .ok()
                .context("paragraph alignment")?;
            Ok(Self {
                factory,
                d2d,
                format,
            })
        }
    }

    fn layout(
        &self,
        text: &str,
        fonts: &MenuFonts,
        scale: f32,
        max_width: f32,
    ) -> Result<IDWriteTextLayout> {
        let wide = utf16(text);
        let size = FONT_PX * scale.max(1.0);
        unsafe {
            let layout = self
                .factory
                .CreateTextLayout(&wide, &self.format, max_width.max(1.0), size * 4.0)
                .context("text layout")?;
            let all = DWRITE_TEXT_RANGE {
                startPosition: 0,
                length: wide.len() as u32,
            };
            layout.SetFontSize(size, all).context("font size")?;
            apply_fonts(&layout, text, fonts)?;
            Ok(layout)
        }
    }
}

fn apply_fonts(layout: &IDWriteTextLayout, text: &str, fonts: &MenuFonts) -> Result<()> {
    let latin = wide_pcw(&fonts.latin_family);
    let cjk = wide_pcw(&fonts.cjk_family);
    unsafe {
        for (start, len, ascii) in utf16_runs(text) {
            let range = DWRITE_TEXT_RANGE {
                startPosition: start,
                length: len,
            };
            let face = if ascii { &latin } else { &cjk };
            let weight = if ascii {
                fonts.latin_weight
            } else {
                fonts.cjk_weight
            };
            layout
                .SetFontFamilyName(PCWSTR(face.as_ptr()), range)
                .ok()
                .context("font family")?;
            layout
                .SetFontWeight(DWRITE_FONT_WEIGHT(weight), range)
                .ok()
                .context("font weight")?;
        }
    }
    Ok(())
}

fn utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

fn wide_pcw(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn utf16_runs(text: &str) -> Vec<(u32, u32, bool)> {
    let mut runs = Vec::new();
    let mut start = 0u32;
    let mut index = 0u32;
    let mut current: Option<bool> = None;
    for ch in text.chars() {
        let ascii = ch.is_ascii();
        let len = ch.len_utf16() as u32;
        if current.is_some_and(|prev| prev != ascii) {
            runs.push((start, index - start, current.unwrap_or(true)));
            start = index;
        }
        current = Some(ascii);
        index += len;
    }
    if let Some(ascii) = current {
        runs.push((start, index - start, ascii));
    }
    runs
}

fn color_f(rgba: u32) -> D2D1_COLOR_F {
    let r = ((rgba >> 24) & 0xff) as f32 / 255.0;
    let g = ((rgba >> 16) & 0xff) as f32 / 255.0;
    let b = ((rgba >> 8) & 0xff) as f32 / 255.0;
    let a = (rgba & 0xff) as f32 / 255.0;
    D2D1_COLOR_F { r, g, b, a }
}

fn over(src: u32, dst: u32) -> u32 {
    let sa = src >> 24;
    let inv = 255 - sa;
    let channel = |src_c: u32, dst_c: u32| src_c + dst_c * inv / 255;
    let b = channel(src & 0xff, dst & 0xff);
    let g = channel((src >> 8) & 0xff, (dst >> 8) & 0xff);
    let r = channel((src >> 16) & 0xff, (dst >> 16) & 0xff);
    let a = sa + ((dst >> 24) * inv / 255);
    b | (g << 8) | (r << 16) | (a << 24)
}

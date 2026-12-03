//! Menu text as a DirectWrite coverage mask, using the bar's Latin and CJK faces.
//!
//! Uses `DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC` with GPUI's gamma=1.8 contrast
//! correction so menu text matches the taskbar's fullness and 2D anti-aliasing.

use std::cell::RefCell;

use anyhow::{Context, Result};
use windows::{
    Win32::{
        Graphics::DirectWrite::{
            DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_WEIGHT, DWRITE_GLYPH_RUN, DWRITE_GRID_FIT_MODE_DEFAULT,
            DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
            DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC, DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_TEXT_ANTIALIAS_MODE_GRAYSCALE, DWRITE_TEXT_METRICS, DWRITE_TEXT_RANGE,
            DWRITE_TEXTURE_ALIASED_1x1, DWriteCreateFactory, IDWriteFactory, IDWriteFactory2,
            IDWriteTextFormat, IDWriteTextLayout, IDWriteTextRenderer,
        },
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
    },
    core::{BOOL, Interface, PCWSTR, implement, w},
};

use crate::ui::typography::MenuFonts;

const FONT_PX: f32 = 12.0;

pub(crate) struct LabelPaint {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub color: u32,
}

pub(crate) fn warm_draw_context() {
    let _ = with_draw_context(|_| Ok(()));
}

pub(crate) fn text_size(text: &str, fonts: &MenuFonts, scale: f32) -> Result<(i32, i32)> {
    with_draw_context(|draw| {
        let layout = draw.layout(text, fonts, scale, 10_000.0)?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        unsafe { layout.GetMetrics(&mut metrics) }.context("text metrics")?;
        Ok((
            metrics.width.round().max(1.0) as i32,
            metrics.height.round().max(1.0) as i32,
        ))
    })
}

/// Draws labels into `pixels` (premultiplied BGRA). Existing pixels stay underneath.
/// The origin is snapped to whole pixels. Nothing here blurs or fades the glyphs.
pub(crate) fn paint_labels(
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
    with_draw_context(|draw| {
        let renderer: IDWriteTextRenderer = CoverageRenderer.into();
        let mut ctx = PaintCtx {
            pixels: pixels.as_mut_ptr(),
            width,
            height,
            color: 0,
            factory: draw.factory2.clone(),
        };
        for label in labels {
            ctx.color = label.color;
            let layout = draw.layout(&label.text, fonts, scale, (width as f32) - label.x)?;
            unsafe {
                layout
                    .Draw(
                        Some((&raw const ctx).cast()),
                        &renderer,
                        label.x.round(),
                        label.y.round(),
                    )
                    .context("draw menu text")?;
            }
        }
        Ok(())
    })
}

thread_local! {
    static DRAW_CONTEXT: RefCell<Option<DrawContext>> = const { RefCell::new(None) };
}

fn with_draw_context<T>(f: impl FnOnce(&DrawContext) -> Result<T>) -> Result<T> {
    DRAW_CONTEXT.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.is_none() {
            *guard = Some(DrawContext::new()?);
        }
        f(guard.as_ref().expect("DrawContext initialized"))
    })
}

struct DrawContext {
    factory: IDWriteFactory,
    factory2: IDWriteFactory2,
    format: IDWriteTextFormat,
}

impl DrawContext {
    fn new() -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let factory: IDWriteFactory =
                DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).context("DirectWrite factory")?;
            let factory2: IDWriteFactory2 = factory.cast().context("DirectWrite 2")?;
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
                factory2,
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

struct PaintCtx {
    pixels: *mut u32,
    width: i32,
    height: i32,
    color: u32,
    factory: IDWriteFactory2,
}

#[implement(IDWriteTextRenderer)]
struct CoverageRenderer;

impl windows::Win32::Graphics::DirectWrite::IDWritePixelSnapping_Impl for CoverageRenderer_Impl {
    fn IsPixelSnappingDisabled(&self, _: *const core::ffi::c_void) -> windows::core::Result<BOOL> {
        Ok(false.into())
    }

    fn GetCurrentTransform(
        &self,
        _: *const core::ffi::c_void,
        transform: *mut windows::Win32::Graphics::DirectWrite::DWRITE_MATRIX,
    ) -> windows::core::Result<()> {
        unsafe {
            *transform = windows::Win32::Graphics::DirectWrite::DWRITE_MATRIX {
                m11: 1.0,
                m12: 0.0,
                m21: 0.0,
                m22: 1.0,
                dx: 0.0,
                dy: 0.0,
            };
        }
        Ok(())
    }

    fn GetPixelsPerDip(&self, _: *const core::ffi::c_void) -> windows::core::Result<f32> {
        Ok(1.0)
    }
}

impl windows::Win32::Graphics::DirectWrite::IDWriteTextRenderer_Impl for CoverageRenderer_Impl {
    fn DrawGlyphRun(
        &self,
        clientdrawingcontext: *const core::ffi::c_void,
        baselineoriginx: f32,
        baselineoriginy: f32,
        _measuringmode: windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE,
        glyphrun: *const DWRITE_GLYPH_RUN,
        _glyphrundescription: *const windows::Win32::Graphics::DirectWrite::DWRITE_GLYPH_RUN_DESCRIPTION,
        _clientdrawingeffect: windows::core::Ref<'_, windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        if glyphrun.is_null() || clientdrawingcontext.is_null() {
            return Ok(());
        }
        let ctx = unsafe { &*(clientdrawingcontext as *const PaintCtx) };
        let run = unsafe { &*glyphrun };
        if run.glyphCount == 0 {
            return Ok(());
        }
        stamp_coverage(
            ctx,
            baselineoriginx.round(),
            baselineoriginy.round(),
            glyphrun,
        )
    }

    fn DrawUnderline(
        &self,
        _: *const core::ffi::c_void,
        _: f32,
        _: f32,
        _: *const windows::Win32::Graphics::DirectWrite::DWRITE_UNDERLINE,
        _: windows::core::Ref<'_, windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn DrawStrikethrough(
        &self,
        _: *const core::ffi::c_void,
        _: f32,
        _: f32,
        _: *const windows::Win32::Graphics::DirectWrite::DWRITE_STRIKETHROUGH,
        _: windows::core::Ref<'_, windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn DrawInlineObject(
        &self,
        _: *const core::ffi::c_void,
        _: f32,
        _: f32,
        _: windows::core::Ref<'_, windows::Win32::Graphics::DirectWrite::IDWriteInlineObject>,
        _: BOOL,
        _: BOOL,
        _: windows::core::Ref<'_, windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

fn stamp_coverage(
    ctx: &PaintCtx,
    x: f32,
    y: f32,
    run: *const DWRITE_GLYPH_RUN,
) -> windows::core::Result<()> {
    let analysis = unsafe {
        ctx.factory.CreateGlyphRunAnalysis(
            run,
            None,
            DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
            DWRITE_MEASURING_MODE_NATURAL,
            DWRITE_GRID_FIT_MODE_DEFAULT,
            DWRITE_TEXT_ANTIALIAS_MODE_GRAYSCALE,
            x,
            y,
        )?
    };
    let bounds = unsafe { analysis.GetAlphaTextureBounds(DWRITE_TEXTURE_ALIASED_1x1) }?;
    let tex_w = bounds.right - bounds.left;
    let tex_h = bounds.bottom - bounds.top;
    if tex_w <= 0 || tex_h <= 0 {
        return Ok(());
    }
    let mut alpha = vec![0u8; (tex_w * tex_h) as usize];
    unsafe { analysis.CreateAlphaTexture(DWRITE_TEXTURE_ALIASED_1x1, &bounds, &mut alpha) }?;
    let (r, g, b, a_color) = rgba(ctx.color);
    let a_scale = a_color as f32 / 255.0;
    let pixels =
        unsafe { std::slice::from_raw_parts_mut(ctx.pixels, (ctx.width * ctx.height) as usize) };
    for row in 0..tex_h {
        for col in 0..tex_w {
            let raw = alpha[(row * tex_w + col) as usize];
            if raw == 0 {
                continue;
            }
            let px = bounds.left + col;
            let py = bounds.top + row;
            if px < 0 || py < 0 || px >= ctx.width || py >= ctx.height {
                continue;
            }
            let corrected = correct_alpha(raw as f32 / 255.0, r, g, b) * a_scale;
            let coverage = (corrected * 255.0).round().clamp(0.0, 255.0) as u32;
            if coverage == 0 {
                continue;
            }
            let src = premul(r, g, b, coverage);
            let index = (py * ctx.width + px) as usize;
            pixels[index] = over(src, pixels[index]);
        }
    }
    Ok(())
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

// Matches GPUI's Windows DirectWrite shader (`alpha_correction.hlsl`, gamma = 1.8).
const GAMMA_RATIOS_1_8: [f32; 4] = [
    0.1469 / 4.0,
    -0.8911 / 4.0,
    1.4644 / 4.0,
    -0.3234 / 4.0,
];
const GRAYSCALE_ENHANCED_CONTRAST: f32 = 0.5;

fn correct_alpha(sample: f32, r: u32, g: u32, b: u32) -> f32 {
    let rf = r as f32 / 255.0;
    let gf = g as f32 / 255.0;
    let bf = b as f32 / 255.0;
    let brightness = 0.30 * rf + 0.59 * gf + 0.11 * bf;
    let contrast_mult = (4.0 * (0.75 - brightness)).clamp(0.0, 1.0);
    let k = GRAYSCALE_ENHANCED_CONTRAST * contrast_mult;
    let contrasted = sample * (k + 1.0) / (sample * k + 1.0);
    let gr = GAMMA_RATIOS_1_8;
    let brightness_adj = gr[0] * brightness + gr[1];
    let correction = brightness_adj * contrasted + (gr[2] * brightness + gr[3]);
    (contrasted + contrasted * (1.0 - contrasted) * correction).clamp(0.0, 1.0)
}

fn rgba(rgba: u32) -> (u32, u32, u32, u32) {
    (
        (rgba >> 24) & 0xff,
        (rgba >> 16) & 0xff,
        (rgba >> 8) & 0xff,
        rgba & 0xff,
    )
}

fn premul(r: u32, g: u32, b: u32, coverage: u32) -> u32 {
    let r = r * coverage / 255;
    let g = g * coverage / 255;
    let b = b * coverage / 255;
    b | (g << 8) | (r << 16) | (coverage << 24)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_glyphs_are_grayscale_and_the_fringe_stays_on_the_stem() {
        let fonts = MenuFonts {
            latin_family: "Segoe UI".to_string(),
            latin_weight: 600,
            cjk_family: "Segoe UI".to_string(),
            cjk_weight: 600,
        };
        let mut pixels = vec![0u32; 160 * 96];
        paint_labels(
            &mut pixels,
            160,
            96,
            &[LabelPaint {
                text: "H".to_string(),
                x: 16.0,
                y: 12.0,
                color: 0xf8fafcff,
            }],
            &fonts,
            3.0,
        )
        .expect("paint");

        let mut solid = Vec::new();
        let mut partial = Vec::new();
        for y in 0..96 {
            for x in 0..160 {
                let a = pixels[(y * 160 + x) as usize] >> 24;
                if a >= 180 {
                    solid.push((x, y));
                } else if a >= 16 {
                    partial.push((x, y));
                }
            }
        }
        assert!(!solid.is_empty(), "stem should be opaque");
        assert!(!partial.is_empty(), "edge should be grayscale, not bilevel");
        for (x, y) in partial {
            let near = solid
                .iter()
                .any(|&(sx, sy): &(i32, i32)| (sx - x).abs() <= 2 && (sy - y).abs() <= 2);
            assert!(near, "coverage at ({x},{y}) sits away from the stem");
        }
    }
}

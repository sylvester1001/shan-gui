//! Shared DirectWrite layout and grayscale glyph-run coverage rasterizer.
//!
//! Uses `DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC` with GPUI's gamma=1.8 contrast
//! correction so taskbar labels, menus, and window previews render with matching
//! stroke weight and 2D grayscale anti-aliasing.

use std::cell::RefCell;

use anyhow::{Context, Result};
use windows::{
    Win32::{
        Graphics::DirectWrite::{
            DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_WEIGHT, DWRITE_GLYPH_RUN, DWRITE_GRID_FIT_MODE_DEFAULT,
            DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
            DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC, DWRITE_TEXT_ALIGNMENT,
            DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ANTIALIAS_MODE_GRAYSCALE,
            DWRITE_TEXT_RANGE, DWRITE_TEXTURE_ALIASED_1x1, DWRITE_TRIMMING,
            DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP,
            DWriteCreateFactory, IDWriteFactory, IDWriteFactory2, IDWriteInlineObject,
            IDWriteTextFormat, IDWriteTextLayout, IDWriteTextRenderer,
        },
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
    },
    core::{BOOL, Interface, PCWSTR, implement, w},
};

const BASE_FONT_PX: f32 = 12.0;

// Matches GPUI's Windows DirectWrite shader (`alpha_correction.hlsl`, gamma = 1.8).
const GAMMA_RATIOS_1_8: [f32; 4] = [
    0.1469 / 4.0,
    -0.8911 / 4.0,
    1.4644 / 4.0,
    -0.3234 / 4.0,
];
const GRAYSCALE_ENHANCED_CONTRAST: f32 = 0.5;

#[derive(Clone, Copy)]
pub struct FontPair<'a> {
    pub latin_family: &'a str,
    pub latin_weight: i32,
    pub cjk_family: &'a str,
    pub cjk_weight: i32,
}

#[derive(Clone, Copy)]
pub struct LayoutOptions {
    pub font_px: f32,
    pub max_width: f32,
    pub max_height: f32,
    pub align: DWRITE_TEXT_ALIGNMENT,
    pub no_wrap: bool,
    pub trim_ellipsis: bool,
}

thread_local! {
    static CONTEXT: RefCell<Option<DWriteContext>> = const { RefCell::new(None) };
}

pub fn with_context<T>(f: impl FnOnce(&DWriteContext) -> Result<T>) -> Result<T> {
    CONTEXT.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.is_none() {
            *guard = Some(DWriteContext::new()?);
        }
        f(guard.as_ref().expect("DWriteContext initialized"))
    })
}

pub struct DWriteContext {
    factory: IDWriteFactory,
    factory2: IDWriteFactory2,
    format: IDWriteTextFormat,
    nowrap_format: IDWriteTextFormat,
}

impl DWriteContext {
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
                    BASE_FONT_PX,
                    w!("zh-CN"),
                )
                .context("text format")?;
            format
                .SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)
                .context("text alignment")?;
            format
                .SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)
                .context("paragraph alignment")?;

            let nowrap_format = factory
                .CreateTextFormat(
                    w!("Segoe UI"),
                    None,
                    DWRITE_FONT_WEIGHT(400),
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    BASE_FONT_PX,
                    w!("zh-CN"),
                )
                .context("nowrap text format")?;
            nowrap_format
                .SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)
                .context("nowrap paragraph alignment")?;
            nowrap_format
                .SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)
                .context("no wrap")?;

            Ok(Self {
                factory,
                factory2,
                format,
                nowrap_format,
            })
        }
    }

    pub fn create_layout(
        &self,
        text: &str,
        fonts: FontPair<'_>,
        opts: LayoutOptions,
    ) -> Result<IDWriteTextLayout> {
        let wide: Vec<u16> = text.encode_utf16().collect();
        let base_format = if opts.no_wrap {
            &self.nowrap_format
        } else {
            &self.format
        };
        unsafe {
            let layout = self
                .factory
                .CreateTextLayout(
                    &wide,
                    base_format,
                    opts.max_width.max(1.0),
                    opts.max_height.max(1.0),
                )
                .context("text layout")?;
            let all = DWRITE_TEXT_RANGE {
                startPosition: 0,
                length: wide.len() as u32,
            };
            if opts.align != DWRITE_TEXT_ALIGNMENT_LEADING || opts.no_wrap {
                layout
                    .SetTextAlignment(opts.align)
                    .context("text alignment")?;
            }
            layout
                .SetFontSize(opts.font_px, all)
                .context("font size")?;
            apply_fonts(&layout, text, fonts)?;
            if opts.trim_ellipsis {
                let ellipsis = self
                    .factory
                    .CreateEllipsisTrimmingSign(&layout)
                    .context("ellipsis sign")?;
                let trimming = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    delimiter: 0,
                    delimiterCount: 0,
                };
                layout
                    .SetTrimming(&trimming, Some(&ellipsis))
                    .context("set trimming")?;
            }
            Ok(layout)
        }
    }

    /// Rasterizes every glyph run in `layout` to a 1x1 grayscale alpha bitmap and invokes
    /// `on_bitmap(left, top, width, height, alpha)`.
    pub fn rasterize_glyph_runs(
        &self,
        layout: &IDWriteTextLayout,
        origin_x: f32,
        origin_y: f32,
        snap_x: bool,
        handle_inline: bool,
        on_bitmap: &mut dyn FnMut(i32, i32, i32, i32, &[u8]),
    ) -> Result<()> {
        let renderer: IDWriteTextRenderer = CallbackRenderer.into();
        let mut ctx = DrawCallbackCtx {
            factory: self.factory2.clone(),
            renderer: renderer.clone(),
            snap_x,
            handle_inline,
            on_bitmap,
        };
        unsafe {
            layout
                .Draw(
                    Some((&raw mut ctx).cast()),
                    &renderer,
                    origin_x,
                    origin_y,
                )
                .context("draw directwrite layout")?;
        }
        Ok(())
    }
}

struct DrawCallbackCtx<'a> {
    factory: IDWriteFactory2,
    renderer: IDWriteTextRenderer,
    snap_x: bool,
    handle_inline: bool,
    on_bitmap: &'a mut dyn FnMut(i32, i32, i32, i32, &[u8]),
}

#[implement(IDWriteTextRenderer)]
struct CallbackRenderer;

impl windows::Win32::Graphics::DirectWrite::IDWritePixelSnapping_Impl for CallbackRenderer_Impl {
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

impl windows::Win32::Graphics::DirectWrite::IDWriteTextRenderer_Impl for CallbackRenderer_Impl {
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
        let run = unsafe { &*glyphrun };
        if run.glyphCount == 0 {
            return Ok(());
        }
        let ctx = unsafe { &mut *(clientdrawingcontext as *mut DrawCallbackCtx<'_>) };
        let x = if ctx.snap_x {
            baselineoriginx.round()
        } else {
            baselineoriginx
        };
        let y = baselineoriginy.round();
        let analysis = unsafe {
            ctx.factory.CreateGlyphRunAnalysis(
                glyphrun,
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
        (ctx.on_bitmap)(bounds.left, bounds.top, tex_w, tex_h, &alpha);
        Ok(())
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
        clientdrawingcontext: *const core::ffi::c_void,
        originx: f32,
        originy: f32,
        inlineobject: windows::core::Ref<'_, IDWriteInlineObject>,
        issideways: BOOL,
        isrighttoleft: BOOL,
        clientdrawingeffect: windows::core::Ref<'_, windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        if clientdrawingcontext.is_null() {
            return Ok(());
        }
        let ctx = unsafe { &*(clientdrawingcontext as *const DrawCallbackCtx<'_>) };
        if !ctx.handle_inline {
            return Ok(());
        }
        if let Some(obj) = inlineobject.as_ref() {
            unsafe {
                obj.Draw(
                    Some(clientdrawingcontext),
                    &ctx.renderer,
                    originx,
                    originy,
                    issideways.as_bool(),
                    isrighttoleft.as_bool(),
                    clientdrawingeffect.as_ref(),
                )?;
            }
        }
        Ok(())
    }
}

fn apply_fonts(layout: &IDWriteTextLayout, text: &str, fonts: FontPair<'_>) -> Result<()> {
    let latin: Vec<u16> = fonts.latin_family.encode_utf16().chain(Some(0)).collect();
    let cjk: Vec<u16> = fonts.cjk_family.encode_utf16().chain(Some(0)).collect();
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
                .context("font family")?;
            layout
                .SetFontWeight(DWRITE_FONT_WEIGHT(weight), range)
                .context("font weight")?;
        }
    }
    Ok(())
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

/// Applies GPUI's gamma=1.8 grayscale contrast correction for a glyph coverage sample.
pub fn correct_alpha(sample: f32, r: u32, g: u32, b: u32) -> f32 {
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

pub fn unpack_rgba(rgba: u32) -> (u32, u32, u32, u32) {
    (
        (rgba >> 24) & 0xff,
        (rgba >> 16) & 0xff,
        (rgba >> 8) & 0xff,
        rgba & 0xff,
    )
}

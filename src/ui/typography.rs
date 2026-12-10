//! Script-aware (Latin vs CJK) GPUI text runs backed by [`crate::fonts`].

use gpui::{
    AnyElement, Font, FontFallbacks, FontWeight, Hsla, IntoElement, ParentElement, SharedString,
    Styled, StyledText, TextRun, div, font, rgba,
};

use super::IslandUiView;
use super::text_shadow::{self, ShadowFontSpec, TextAlign};
use crate::config::UiFontPreset;
use crate::fonts::resolve_font_spec;
use crate::theme::GlassThemeKind;

#[derive(Clone)]
pub(super) struct Typography {
    pub(super) primary: Font,
    pub(super) cjk: Font,
}

/// Resolve primary Latin font and paired CJK font with independent weights.
pub(super) fn resolve_typography(preset: UiFontPreset, cjk_weight_val: u16) -> Typography {
    let spec = resolve_font_spec(preset, cjk_weight_val);
    let mut primary = font(spec.primary_family);
    primary.weight = FontWeight(spec.primary_weight);
    if !spec.primary_fallbacks.is_empty() {
        primary.fallbacks = Some(FontFallbacks::from_fonts(
            spec.primary_fallbacks
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        ));
    }
    let mut cjk = font(spec.cjk_family);
    cjk.weight = FontWeight(spec.cjk_weight);
    Typography { primary, cjk }
}

fn build_script_runs(text: &str, color: Hsla, typo: &Typography) -> Vec<TextRun> {
    let mut runs = Vec::new();
    let mut start = 0usize;
    let mut cur_ascii: Option<bool> = None;

    for (idx, ch) in text.char_indices() {
        let is_ascii = ch.is_ascii();
        match cur_ascii {
            Some(prev) if prev != is_ascii => {
                runs.push(TextRun {
                    len: idx - start,
                    font: if prev {
                        typo.primary.clone()
                    } else {
                        typo.cjk.clone()
                    },
                    color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                });
                start = idx;
                cur_ascii = Some(is_ascii);
            }
            None => cur_ascii = Some(is_ascii),
            _ => {}
        }
    }

    if start < text.len() {
        let is_ascii = cur_ascii.unwrap_or(true);
        runs.push(TextRun {
            len: text.len() - start,
            font: if is_ascii {
                typo.primary.clone()
            } else {
                typo.cjk.clone()
            },
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        });
    }

    runs
}

impl IslandUiView {
    fn shadow_font_spec(typo: &Typography, latin_weight_override: Option<FontWeight>) -> ShadowFontSpec {
        let latin_w = latin_weight_override.unwrap_or(typo.primary.weight);
        ShadowFontSpec::new(
            typo.primary.family.to_string(),
            latin_w.0.round() as i32,
            typo.cjk.family.to_string(),
            typo.cjk.weight.0.round() as i32,
        )
    }

    pub(super) fn crisp_label(
        &self,
        text: SharedString,
        color: u32,
        typo: &Typography,
        dst_alpha: f32,
    ) -> AnyElement {
        if self.resolved_glass_theme() == GlassThemeKind::Clear {
            let spec = Self::shadow_font_spec(typo, None);
            return text_shadow::shadowed_label_element(
                text,
                color,
                spec,
                18.0,
                TextAlign::Leading,
                None,
                dst_alpha,
            );
        }
        Self::plain_crisp_label(text, color, typo)
    }

    pub(super) fn crisp_inline_label(
        &self,
        text: SharedString,
        color: u32,
        typo: &Typography,
        line_height: f32,
        align: TextAlign,
        dst_alpha: f32,
    ) -> AnyElement {
        self.crisp_inline_label_weighted(text, color, typo, None, line_height, align, dst_alpha)
    }

    pub(super) fn crisp_inline_label_weighted(
        &self,
        text: SharedString,
        color: u32,
        typo: &Typography,
        latin_weight_override: Option<FontWeight>,
        line_height: f32,
        align: TextAlign,
        dst_alpha: f32,
    ) -> AnyElement {
        if self.resolved_glass_theme() == GlassThemeKind::Clear {
            let spec = Self::shadow_font_spec(typo, latin_weight_override);
            let width = text_shadow::measure_logical_width(text.as_ref(), &spec, self.scale_factor);
            return text_shadow::shadowed_label_element(
                text,
                color,
                spec,
                line_height,
                align,
                Some(width),
                dst_alpha,
            );
        }
        if let Some(weight) = latin_weight_override {
            return div()
                .text_xs()
                .line_height(gpui::px(line_height))
                .font_weight(weight)
                .text_color(rgba(color))
                .child(text)
                .into_any_element();
        }
        Self::plain_crisp_label(text, color, typo)
    }

    fn plain_crisp_label(text: SharedString, color: u32, typo: &Typography) -> AnyElement {
        if text.is_ascii()
            || (typo.primary.family == typo.cjk.family && typo.primary.weight == typo.cjk.weight)
        {
            div()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_xs()
                .font_weight(typo.primary.weight)
                .text_color(rgba(color))
                .child(text)
                .into_any_element()
        } else {
            let hsla: Hsla = rgba(color).into();
            let runs = build_script_runs(text.as_ref(), hsla, typo);
            div()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_xs()
                .text_color(rgba(color))
                .child(StyledText::new(text).with_runs(runs))
                .into_any_element()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_presets_resolve_uniform_family_and_valid_weight() {
        let sys_font = resolve_typography(UiFontPreset::System, 400).primary;
        assert_eq!(sys_font.family.as_ref(), "Segoe UI Variable Text");
        assert_eq!(sys_font.weight, FontWeight::SEMIBOLD);

        let auto_font = resolve_typography(UiFontPreset::Auto, 400).primary;
        assert!(!auto_font.family.is_empty());
        assert!(auto_weight_ok(auto_font.weight));

        let gs_typo = resolve_typography(UiFontPreset::GoogleSans, 400);
        assert_eq!(gs_typo.cjk.weight, FontWeight(400.0));

        let color: Hsla = rgba(crate::theme::TEXT_PRIMARY_LIGHT_INK).into();
        let sample = "设置 - Google Chrome";
        let runs = build_script_runs(sample, color, &gs_typo);
        assert_eq!(runs.iter().map(|r| r.len).sum::<usize>(), sample.len());
    }

    fn auto_weight_ok(w: FontWeight) -> bool {
        w.0 >= 400.0 && w.0 <= 700.0
    }
}

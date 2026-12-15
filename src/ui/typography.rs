//! Script-aware (Latin vs CJK) taskbar typography backed by [`crate::fonts`] and our
//! unified DirectWrite `NATURAL_SYMMETRIC` cached label renderer across all themes.

use gpui::{AnyElement, Font, FontFallbacks, FontWeight, SharedString, font};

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

impl IslandUiView {
    fn shadow_font_spec(
        typo: &Typography,
        latin_weight_override: Option<FontWeight>,
    ) -> ShadowFontSpec {
        let latin_w = latin_weight_override.unwrap_or(typo.primary.weight);
        ShadowFontSpec::new(
            typo.primary.family.to_string(),
            latin_w.0.round() as i32,
            typo.cjk.family.to_string(),
            typo.cjk.weight.0.round() as i32,
        )
    }

    pub(super) fn measure_label_width(&self, text: &str, typo: &Typography) -> f32 {
        let spec = Self::shadow_font_spec(typo, None);
        text_shadow::measure_logical_width(text, &spec, self.scale_factor)
    }

    pub(super) fn crisp_label(
        &self,
        text: SharedString,
        color: u32,
        typo: &Typography,
        dst_alpha: f32,
    ) -> AnyElement {
        let with_shadow = self.resolved_glass_theme() == GlassThemeKind::Clear;
        let spec = Self::shadow_font_spec(typo, None);
        text_shadow::shadowed_label_element(
            text,
            color,
            spec,
            20.0,
            TextAlign::Leading,
            None,
            dst_alpha,
            with_shadow,
        )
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
        let with_shadow = self.resolved_glass_theme() == GlassThemeKind::Clear;
        let spec = Self::shadow_font_spec(typo, latin_weight_override);
        let width = text_shadow::measure_logical_width(text.as_ref(), &spec, self.scale_factor);
        text_shadow::shadowed_label_element(
            text,
            color,
            spec,
            line_height,
            align,
            Some(width),
            dst_alpha,
            with_shadow,
        )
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
    }

    fn auto_weight_ok(w: FontWeight) -> bool {
        w.0 >= 400.0 && w.0 <= 700.0
    }
}

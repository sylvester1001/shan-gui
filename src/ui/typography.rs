//! UI font probing / presets and script-aware (Latin vs CJK) text runs.

use std::sync::OnceLock;

use gpui::{
    AnyElement, Font, FontFallbacks, FontWeight, Hsla, IntoElement, ParentElement, SharedString,
    Styled, StyledText, TextRun, div, font, rgba,
};

use super::IslandUiView;
use super::text_shadow::{self, ShadowFontSpec, TextAlign};
use crate::config::UiFontPreset;
use crate::theme::GlassThemeKind;

#[cfg(target_os = "windows")]
fn is_font_installed(family: &str) -> bool {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::LPARAM;
    use windows::Win32::Graphics::Gdi::{
        DEFAULT_CHARSET, EnumFontFamiliesExW, GetDC, LOGFONTW, ReleaseDC, TEXTMETRICW,
    };

    unsafe extern "system" fn enum_proc(
        _lpelfe: *const LOGFONTW,
        _lpntme: *const TEXTMETRICW,
        _font_type: u32,
        lparam: LPARAM,
    ) -> i32 {
        unsafe {
            *(lparam.0 as *mut bool) = true;
        }
        0
    }

    let mut lf = LOGFONTW {
        lfCharSet: DEFAULT_CHARSET,
        ..Default::default()
    };
    let wide: Vec<u16> = OsStr::new(family).encode_wide().chain(Some(0)).collect();
    let copy_len = wide.len().min(lf.lfFaceName.len());
    lf.lfFaceName[..copy_len].copy_from_slice(&wide[..copy_len]);

    let mut found = false;
    unsafe {
        let hdc = GetDC(None);
        let _ = EnumFontFamiliesExW(
            hdc,
            &lf,
            Some(enum_proc),
            LPARAM(&mut found as *mut bool as isize),
            0,
        );
        let _ = ReleaseDC(None, hdc);
    }
    found
}

#[cfg(not(target_os = "windows"))]
fn is_font_installed(_family: &str) -> bool {
    false
}

#[derive(Clone)]
struct FontProbeCache {
    has_google_sans: bool,
    has_inter: bool,
    has_misans: bool,
    has_noto_sc: bool,
    auto_family: &'static str,
    auto_weight: FontWeight,
    cjk_fallbacks: Option<FontFallbacks>,
}

fn font_probe() -> &'static FontProbeCache {
    static CACHE: OnceLock<FontProbeCache> = OnceLock::new();
    CACHE.get_or_init(|| {
        let has_google_sans = is_font_installed("Google Sans Flex");
        let has_inter = is_font_installed("Inter");
        let has_misans = is_font_installed("MiSans");
        let has_noto_sc = is_font_installed("Noto Sans SC");

        let mut cjk_list = Vec::new();
        if has_misans {
            cjk_list.push("MiSans".to_string());
        }
        if has_noto_sc {
            cjk_list.push("Noto Sans SC".to_string());
        }
        let cjk_fallbacks = if cjk_list.is_empty() {
            None
        } else {
            Some(FontFallbacks::from_fonts(cjk_list))
        };

        let (auto_family, auto_weight) = if has_misans {
            ("MiSans", FontWeight::MEDIUM)
        } else if is_font_installed("PingFang SC") {
            ("PingFang SC", FontWeight::MEDIUM)
        } else if is_font_installed("HarmonyOS Sans SC") {
            ("HarmonyOS Sans SC", FontWeight::MEDIUM)
        } else if has_noto_sc {
            ("Noto Sans SC", FontWeight::MEDIUM)
        } else {
            ("Segoe UI Variable Text", FontWeight::SEMIBOLD)
        };
        FontProbeCache {
            has_google_sans,
            has_inter,
            has_misans,
            has_noto_sc,
            auto_family,
            auto_weight,
            cjk_fallbacks,
        }
    })
}

/// Resolve UI font family, weight, and installed CJK fallbacks for a preset.
fn resolve_ui_font(preset: UiFontPreset) -> Font {
    let probe = font_probe();
    let mut selected = match preset {
        UiFontPreset::Auto => {
            let mut f = font(probe.auto_family);
            f.weight = probe.auto_weight;
            f
        }
        UiFontPreset::GoogleSans => {
            if probe.has_google_sans {
                let mut f = font("Google Sans Flex");
                f.weight = FontWeight::MEDIUM;
                f.fallbacks = probe.cjk_fallbacks.clone();
                f
            } else {
                let mut f = font("Segoe UI Variable Text");
                f.weight = FontWeight::SEMIBOLD;
                f
            }
        }
        UiFontPreset::Inter => {
            if probe.has_inter {
                let mut f = font("Inter");
                f.weight = FontWeight::MEDIUM;
                f.fallbacks = probe.cjk_fallbacks.clone();
                f
            } else {
                let mut f = font("Segoe UI Variable Text");
                f.weight = FontWeight::SEMIBOLD;
                f
            }
        }
        UiFontPreset::MiSans => {
            if probe.has_misans {
                let mut f = font("MiSans");
                f.weight = FontWeight::MEDIUM;
                f
            } else {
                let mut f = font("Segoe UI Variable Text");
                f.weight = FontWeight::SEMIBOLD;
                f
            }
        }
        UiFontPreset::NotoSansSC => {
            if probe.has_noto_sc {
                let mut f = font("Noto Sans SC");
                f.weight = FontWeight::MEDIUM;
                f
            } else {
                let mut f = font("Segoe UI Variable Text");
                f.weight = FontWeight::SEMIBOLD;
                f
            }
        }
        UiFontPreset::System => {
            let mut f = font("Segoe UI Variable Text");
            f.weight = FontWeight::SEMIBOLD;
            f
        }
    };
    if selected.fallbacks.is_none() && selected.family.as_ref() == "Segoe UI Variable Text" {
        selected.fallbacks = probe.cjk_fallbacks.clone();
    }
    selected
}

#[derive(Clone)]
pub(super) struct Typography {
    pub(super) primary: Font,
    pub(super) cjk: Font,
}

/// Resolve primary Latin font and paired CJK font with independent weights.
pub(super) fn resolve_typography(preset: UiFontPreset, cjk_weight_val: u16) -> Typography {
    let probe = font_probe();
    let primary = resolve_ui_font(preset);
    let cjk_family = match preset {
        UiFontPreset::NotoSansSC if probe.has_noto_sc => "Noto Sans SC",
        UiFontPreset::System => {
            if probe.has_misans {
                "MiSans"
            } else {
                "Microsoft YaHei UI"
            }
        }
        _ => {
            if probe.has_misans {
                "MiSans"
            } else if probe.has_noto_sc {
                "Noto Sans SC"
            } else {
                "Microsoft YaHei UI"
            }
        }
    };
    let mut cjk = font(cjk_family);
    cjk.weight = FontWeight((cjk_weight_val as f32).clamp(300.0, 700.0));
    Typography { primary, cjk }
}

/// Latin and CJK faces the bar is using, so a popup can draw with the same fonts.
#[derive(Clone, Debug)]
pub(crate) struct MenuFonts {
    pub latin_family: String,
    pub latin_weight: i32,
    pub cjk_family: String,
    pub cjk_weight: i32,
}

pub(crate) fn menu_fonts(preset: UiFontPreset, cjk_weight_val: u16) -> MenuFonts {
    let typo = resolve_typography(preset, cjk_weight_val);
    MenuFonts {
        latin_family: typo.primary.family.to_string(),
        latin_weight: typo.primary.weight.0.round() as i32,
        cjk_family: typo.cjk.family.to_string(),
        cjk_weight: typo.cjk.weight.0.round() as i32,
    }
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
    use crate::ui::palette;

    #[test]
    fn font_presets_resolve_uniform_family_and_valid_weight() {
        let sys_font = resolve_ui_font(UiFontPreset::System);
        assert_eq!(sys_font.family.as_ref(), "Segoe UI Variable Text");
        assert_eq!(sys_font.weight, FontWeight::SEMIBOLD);

        let auto_font = resolve_ui_font(UiFontPreset::Auto);
        assert!(!auto_font.family.is_empty());
        assert!(auto_weight_ok(auto_font.weight));

        let gs_typo = resolve_typography(UiFontPreset::GoogleSans, 400);
        assert_eq!(gs_typo.cjk.weight, FontWeight(400.0));

        let color: Hsla = rgba(palette::TEXT_PRIMARY_LIGHT_INK).into();
        let sample = "设置 - Google Chrome";
        let runs = build_script_runs(sample, color, &gs_typo);
        assert_eq!(runs.iter().map(|r| r.len).sum::<usize>(), sample.len());
    }

    fn auto_weight_ok(w: FontWeight) -> bool {
        w.0 >= 400.0 && w.0 <= 700.0
    }
}

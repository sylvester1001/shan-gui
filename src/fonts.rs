//! OS font availability probing and script-aware font family/weight resolution
//! shared by the GPUI bar, DirectWrite popups, and `theme::MenuLook`.

use std::sync::OnceLock;

use crate::config::UiFontPreset;

#[cfg(windows)]
fn is_font_installed(family: &str) -> bool {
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
    let wide = crate::win32::wstr::encode_wide(family);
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

#[cfg(not(windows))]
fn is_font_installed(_family: &str) -> bool {
    false
}

const WEIGHT_MEDIUM: f32 = 500.0;
const WEIGHT_SEMIBOLD: f32 = 600.0;

struct FontProbeCache {
    has_google_sans: bool,
    has_inter: bool,
    has_misans: bool,
    has_noto_sc: bool,
    auto_family: &'static str,
    auto_weight: f32,
    cjk_fallbacks: Vec<&'static str>,
}

fn font_probe() -> &'static FontProbeCache {
    static CACHE: OnceLock<FontProbeCache> = OnceLock::new();
    CACHE.get_or_init(|| {
        let has_google_sans = is_font_installed("Google Sans Flex");
        let has_inter = is_font_installed("Inter");
        let has_misans = is_font_installed("MiSans");
        let has_noto_sc = is_font_installed("Noto Sans SC");

        let mut cjk_fallbacks = Vec::new();
        if has_misans {
            cjk_fallbacks.push("MiSans");
        }
        if has_noto_sc {
            cjk_fallbacks.push("Noto Sans SC");
        }

        let (auto_family, auto_weight) = if has_misans {
            ("MiSans", WEIGHT_MEDIUM)
        } else if is_font_installed("PingFang SC") {
            ("PingFang SC", WEIGHT_MEDIUM)
        } else if is_font_installed("HarmonyOS Sans SC") {
            ("HarmonyOS Sans SC", WEIGHT_MEDIUM)
        } else if has_noto_sc {
            ("Noto Sans SC", WEIGHT_MEDIUM)
        } else {
            ("Segoe UI Variable Text", WEIGHT_SEMIBOLD)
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

/// Framework-independent resolved primary Latin + paired CJK font specification.
#[derive(Clone, Debug)]
pub struct ResolvedFontSpec {
    pub primary_family: &'static str,
    pub primary_weight: f32,
    pub primary_fallbacks: &'static [&'static str],
    pub cjk_family: &'static str,
    pub cjk_weight: f32,
}

/// Resolves the primary Latin face, optional CJK fallback list, and paired CJK face.
pub fn resolve_font_spec(preset: UiFontPreset, cjk_weight_val: u16) -> ResolvedFontSpec {
    let probe = font_probe();
    let (primary_family, primary_weight, wants_fallbacks) = match preset {
        UiFontPreset::Auto => (probe.auto_family, probe.auto_weight, false),
        UiFontPreset::GoogleSans => {
            if probe.has_google_sans {
                ("Google Sans Flex", WEIGHT_MEDIUM, true)
            } else {
                ("Segoe UI Variable Text", WEIGHT_SEMIBOLD, false)
            }
        }
        UiFontPreset::Inter => {
            if probe.has_inter {
                ("Inter", WEIGHT_MEDIUM, true)
            } else {
                ("Segoe UI Variable Text", WEIGHT_SEMIBOLD, false)
            }
        }
        UiFontPreset::MiSans => {
            if probe.has_misans {
                ("MiSans", WEIGHT_MEDIUM, false)
            } else {
                ("Segoe UI Variable Text", WEIGHT_SEMIBOLD, false)
            }
        }
        UiFontPreset::NotoSansSC => {
            if probe.has_noto_sc {
                ("Noto Sans SC", WEIGHT_MEDIUM, false)
            } else {
                ("Segoe UI Variable Text", WEIGHT_SEMIBOLD, false)
            }
        }
        UiFontPreset::System => ("Segoe UI Variable Text", WEIGHT_SEMIBOLD, false),
    };

    let primary_fallbacks: &'static [&'static str] =
        if wants_fallbacks || primary_family == "Segoe UI Variable Text" {
            probe.cjk_fallbacks.as_slice()
        } else {
            &[]
        };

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

    ResolvedFontSpec {
        primary_family,
        primary_weight,
        primary_fallbacks,
        cjk_family,
        cjk_weight: (cjk_weight_val as f32).clamp(300.0, 700.0),
    }
}

/// Latin and CJK faces the bar is using, so a popup can draw with the same fonts.
#[derive(Clone, Debug)]
pub struct MenuFonts {
    pub latin_family: String,
    pub latin_weight: i32,
    pub cjk_family: String,
    pub cjk_weight: i32,
}

pub fn menu_fonts(preset: UiFontPreset, cjk_weight_val: u16) -> MenuFonts {
    let spec = resolve_font_spec(preset, cjk_weight_val);
    MenuFonts {
        latin_family: spec.primary_family.to_string(),
        latin_weight: spec.primary_weight.round() as i32,
        cjk_family: spec.cjk_family.to_string(),
        cjk_weight: spec.cjk_weight.round() as i32,
    }
}

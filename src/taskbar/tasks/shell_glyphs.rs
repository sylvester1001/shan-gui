//! System glyphs for Start, Search, and Task View.
//!
//! Search and Task View are the Segoe Fluent Icons the shell draws on the taskbar.
//! Start is the four panes in `WindowsLogo.svg` shipped with the shell. Both are
//! painted in the bar's light ink so they sit on the dark glass the way the native
//! taskbar's monochrome buttons do.

use std::sync::Arc;

use gpui::RenderImage;
use windows::{
    Win32::{
        Foundation::{COLORREF, RECT},
        Graphics::Gdi::{
            ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CLIP_DEFAULT_PRECIS,
            CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH,
            DIB_RGB_COLORS, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject,
            DrawTextW, FF_DONTCARE, FW_NORMAL, GetDC, HGDIOBJ, OUT_DEFAULT_PRECIS, ReleaseDC,
            SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
        },
    },
    core::w,
};

use super::icons::bgra_to_render_image;

const GLYPH_CANVAS: i32 = 96;

pub fn extract_search_glyph() -> Option<Arc<RenderImage>> {
    extract_fluent_glyph('\u{E721}')
}

pub fn extract_task_view_glyph() -> Option<Arc<RenderImage>> {
    extract_fluent_glyph('\u{E7C4}')
}

pub fn extract_windows_logo() -> Option<Arc<RenderImage>> {
    let svg = read_windows_logo_svg()?;
    let path = svg_path_d(&svg)?;
    let panes = path_subpath_bounds(&path);
    if panes.len() < 4 {
        return None;
    }
    let (w, h, bgra) = rasterize_panes(&panes, 48);
    bgra_to_render_image(w, h, bgra)
}

fn extract_fluent_glyph(ch: char) -> Option<Arc<RenderImage>> {
    let (w, h, bgra) = render_fluent_glyph(ch)?;
    let (w, h, bgra) = crop_to_square(&bgra, w, h)?;
    bgra_to_render_image(w, h, bgra)
}

fn render_fluent_glyph(ch: char) -> Option<(u32, u32, Vec<u8>)> {
    let side = GLYPH_CANVAS;
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        if mem.is_invalid() {
            let _ = ReleaseDC(None, screen);
            return None;
        }

        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: side,
            biHeight: -side,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let hbmp = CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok();
        let Some(hbmp) = hbmp else {
            let _ = DeleteDC(mem);
            let _ = ReleaseDC(None, screen);
            return None;
        };
        if !bits.is_null() {
            std::ptr::write_bytes(bits, 0, (side * side * 4) as usize);
        }

        let font = CreateFontW(
            -72,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            (DEFAULT_PITCH.0 as u32) | (FF_DONTCARE.0 as u32),
            w!("Segoe Fluent Icons"),
        );
        let old_bmp = SelectObject(mem, HGDIOBJ(hbmp.0));
        let old_font = SelectObject(mem, HGDIOBJ(font.0));
        SetBkMode(mem, TRANSPARENT);
        SetTextColor(mem, COLORREF(0x00FF_FFFF));
        let mut encoded = [0u16; 2];
        let encoded_len = ch.encode_utf16(&mut encoded).len();
        let mut units = encoded[..encoded_len].to_vec();
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: side,
            bottom: side,
        };
        DrawTextW(
            mem,
            &mut units,
            &mut rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        let px_count = (side * side) as usize;
        let mut bgra = vec![0u8; px_count * 4];
        if !bits.is_null() {
            std::ptr::copy_nonoverlapping(bits as *const u8, bgra.as_mut_ptr(), bgra.len());
        }
        for px in bgra.chunks_exact_mut(4) {
            let coverage = px[0].max(px[1]).max(px[2]);
            px[0] = 255;
            px[1] = 255;
            px[2] = 255;
            px[3] = coverage;
        }

        if !old_font.is_invalid() {
            SelectObject(mem, old_font);
        }
        if !old_bmp.is_invalid() {
            SelectObject(mem, old_bmp);
        }
        if !font.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(font.0));
        }
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
        let _ = DeleteDC(mem);
        let _ = ReleaseDC(None, screen);
        Some((side as u32, side as u32, bgra))
    }
}

fn crop_to_square(bgra: &[u8], w: u32, h: u32) -> Option<(u32, u32, Vec<u8>)> {
    let w = w as usize;
    let h = h as usize;
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut ink = 0usize;
    for y in 0..h {
        for x in 0..w {
            let a = bgra[(y * w + x) * 4 + 3];
            if a > 16 {
                ink += 1;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    if ink < 20 || max_x < min_x || max_y < min_y {
        return None;
    }
    let cw = max_x - min_x + 1;
    let ch = max_y - min_y + 1;
    let side = cw.max(ch);
    let pad = (side / 6).max(2);
    let canvas = side + pad * 2;
    let mut out = vec![0u8; canvas * canvas * 4];
    let ox = pad + (side - cw) / 2;
    let oy = pad + (side - ch) / 2;
    for y in 0..ch {
        for x in 0..cw {
            let src = ((min_y + y) * w + (min_x + x)) * 4;
            let dst = ((oy + y) * canvas + (ox + x)) * 4;
            out[dst..dst + 4].copy_from_slice(&bgra[src..src + 4]);
        }
    }
    Some((canvas as u32, canvas as u32, out))
}

fn read_windows_logo_svg() -> Option<String> {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
    let apps = std::path::Path::new(&root).join("SystemApps");
    let dir = std::fs::read_dir(&apps).ok()?;
    for ent in dir.flatten() {
        let name = ent.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("MicrosoftWindows.Client.Core_") {
            continue;
        }
        let path = ent.path().join("Icons").join("WindowsLogo.svg");
        if let Ok(text) = std::fs::read_to_string(path) {
            return Some(text);
        }
    }
    None
}

fn svg_path_d(svg: &str) -> Option<String> {
    let key = "d=\"";
    let start = svg.find(key)? + key.len();
    let rest = &svg[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

#[derive(Clone, Copy)]
enum Tok {
    Cmd(char),
    Num(f32),
}

fn tokenize_path(d: &str) -> Vec<Tok> {
    let bytes = d.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_alphabetic() {
            out.push(Tok::Cmd(c as char));
            i += 1;
            continue;
        }
        if c == b'-' || c == b'+' || c == b'.' || c.is_ascii_digit() {
            let start = i;
            if c == b'-' || c == b'+' {
                i += 1;
            }
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
                i += 1;
                if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                    i += 1;
                }
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if let Ok(v) = d[start..i].parse::<f32>() {
                out.push(Tok::Num(v));
            }
            continue;
        }
        i += 1;
    }
    out
}

/// Axis-aligned bounds of each subpath, as `(left, top, right, bottom)`.
fn path_subpath_bounds(d: &str) -> Vec<(f32, f32, f32, f32)> {
    let tokens = tokenize_path(d);
    let mut i = 0;
    let mut cmd = ' ';
    let mut cx = 0f32;
    let mut cy = 0f32;
    let mut pts: Vec<(f32, f32)> = Vec::new();
    let mut bounds = Vec::new();

    let flush = |pts: &mut Vec<(f32, f32)>, bounds: &mut Vec<(f32, f32, f32, f32)>| {
        if pts.len() < 2 {
            pts.clear();
            return;
        }
        let mut l = f32::MAX;
        let mut t = f32::MAX;
        let mut r = f32::MIN;
        let mut b = f32::MIN;
        for (x, y) in pts.iter() {
            l = l.min(*x);
            t = t.min(*y);
            r = r.max(*x);
            b = b.max(*y);
        }
        if r > l && b > t {
            bounds.push((l, t, r, b));
        }
        pts.clear();
    };

    let take_num = |i: &mut usize| -> Option<f32> {
        if let Some(Tok::Num(v)) = tokens.get(*i).copied() {
            *i += 1;
            Some(v)
        } else {
            None
        }
    };

    while i < tokens.len() {
        match tokens[i] {
            Tok::Cmd(c) => {
                i += 1;
                cmd = c;
                if c == 'Z' || c == 'z' {
                    flush(&mut pts, &mut bounds);
                }
            }
            Tok::Num(_) => match cmd {
                'M' | 'm' => {
                    let (Some(x), Some(y)) = (take_num(&mut i), take_num(&mut i)) else {
                        break;
                    };
                    flush(&mut pts, &mut bounds);
                    if cmd == 'm' {
                        cx += x;
                        cy += y;
                    } else {
                        cx = x;
                        cy = y;
                    }
                    pts.push((cx, cy));
                    cmd = if cmd == 'M' { 'L' } else { 'l' };
                }
                'L' | 'l' => {
                    let (Some(x), Some(y)) = (take_num(&mut i), take_num(&mut i)) else {
                        break;
                    };
                    if cmd == 'l' {
                        cx += x;
                        cy += y;
                    } else {
                        cx = x;
                        cy = y;
                    }
                    pts.push((cx, cy));
                }
                'H' | 'h' => {
                    let Some(x) = take_num(&mut i) else { break };
                    cx = if cmd == 'h' { cx + x } else { x };
                    pts.push((cx, cy));
                }
                'V' | 'v' => {
                    let Some(y) = take_num(&mut i) else { break };
                    cy = if cmd == 'v' { cy + y } else { y };
                    pts.push((cx, cy));
                }
                'C' | 'c' => {
                    let nums = [
                        take_num(&mut i),
                        take_num(&mut i),
                        take_num(&mut i),
                        take_num(&mut i),
                        take_num(&mut i),
                        take_num(&mut i),
                    ];
                    if nums.iter().any(|n| n.is_none()) {
                        break;
                    }
                    let nums = nums.map(|n| n.unwrap_or(0.0));
                    if cmd == 'c' {
                        pts.push((cx + nums[0], cy + nums[1]));
                        pts.push((cx + nums[2], cy + nums[3]));
                        cx += nums[4];
                        cy += nums[5];
                    } else {
                        pts.push((nums[0], nums[1]));
                        pts.push((nums[2], nums[3]));
                        cx = nums[4];
                        cy = nums[5];
                    }
                    pts.push((cx, cy));
                }
                _ => {
                    i += 1;
                }
            },
        }
    }
    flush(&mut pts, &mut bounds);
    bounds
}

fn rasterize_panes(panes: &[(f32, f32, f32, f32)], size: u32) -> (u32, u32, Vec<u8>) {
    let mut max_v = 1f32;
    for (l, t, r, b) in panes {
        max_v = max_v.max(*l).max(*t).max(*r).max(*b);
    }
    let mut bgra = vec![0u8; (size * size * 4) as usize];
    let margin = 1.5f32;
    let scale = (size as f32 - margin * 2.0) / max_v;
    for y in 0..size {
        for x in 0..size {
            let vx = (x as f32 + 0.5 - margin) / scale;
            let vy = (y as f32 + 0.5 - margin) / scale;
            if panes.iter().any(|&pane| inside_rounded_pane(vx, vy, pane)) {
                let i = ((y * size + x) * 4) as usize;
                bgra[i] = 255;
                bgra[i + 1] = 255;
                bgra[i + 2] = 255;
                bgra[i + 3] = 255;
            }
        }
    }
    (size, size, bgra)
}

fn inside_rounded_pane(x: f32, y: f32, pane: (f32, f32, f32, f32)) -> bool {
    let (l, t, r, b) = pane;
    if x < l || x > r || y < t || y > b {
        return false;
    }
    let rad = ((r - l).min(b - t) * 0.18).max(0.2);
    let corners = [
        (l + rad, t + rad),
        (r - rad, t + rad),
        (l + rad, b - rad),
        (r - rad, b - rad),
    ];
    for (cx, cy) in corners {
        let in_corner_box = (x - cx).abs() <= rad + 0.01
            && (y - cy).abs() <= rad + 0.01
            && ((x < l + rad && (y < t + rad || y > b - rad))
                || (x > r - rad && (y < t + rad || y > b - rad)));
        if in_corner_box {
            let dx = x - cx;
            let dy = y - cy;
            if dx * dx + dy * dy > rad * rad {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOGO_PATH: &str = "M5.5 11.5H0.5C0.223858 11.5 8.05325e-09 11.2761 0 11V6H5.5V11.5ZM11.5 11C11.5 11.2761 11.2761 11.5 11 11.5H6V6H11.5V11ZM5.5 5.5H0V0.5C0 0.223858 0.223858 8.05318e-09 0.5 0H5.5V5.5ZM11 0C11.2761 0 11.5 0.223858 11.5 0.5V5.5H6V0H11Z";

    #[test]
    fn windows_logo_path_is_four_panes() {
        let panes = path_subpath_bounds(LOGO_PATH);
        assert_eq!(panes.len(), 4, "{panes:?}");
        let (w, h, bgra) = rasterize_panes(&panes, 48);
        assert_eq!((w, h), (48, 48));
        let opaque = |x: u32, y: u32| bgra[((y * w + x) * 4 + 3) as usize] > 200;
        assert!(opaque(8, 8));
        assert!(opaque(36, 8));
        assert!(opaque(8, 36));
        assert!(opaque(36, 36));
        assert!(!opaque(24, 24), "the cross gap between panes stays clear");
    }

    #[test]
    fn fluent_search_and_task_view_glyphs_render() {
        let search = extract_search_glyph().expect("Segoe Fluent Icons search glyph");
        let task = extract_task_view_glyph().expect("Segoe Fluent Icons task view glyph");
        assert!(search.size(0).width.0 >= 8);
        assert!(task.size(0).width.0 >= 8);
    }

    #[test]
    fn installed_windows_logo_rasterizes_when_present() {
        let Some(img) = extract_windows_logo() else {
            return;
        };
        assert!(img.size(0).width.0 >= 8);
    }
}

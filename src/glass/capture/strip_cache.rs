//! Bottom-strip monitor cache and popup plate backdrop cropping.

use windows::Win32::Graphics::{
    Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        ID3D11ShaderResourceView, ID3D11Texture2D,
    },
    Dxgi::Common::DXGI_SAMPLE_DESC,
};

use crate::layout::PhysRect;

use super::{DesktopCapture, create_backdrop_texture, dirty::bottom_strip_bounds};

/// Default bottom desktop strip cached while hovering or opening menus.
/// 1440px covers even tall 4K Jump List menus (up to 960 logical px at 150% DPI)
/// on frame 0 from `Asleep` without stalling on a synchronous `WgcSession::start()`,
/// while automatically clamping to the monitor height on 1080p/1440p displays.
pub(super) const DEFAULT_MENU_STRIP_HEIGHT: u32 = 1440;


impl DesktopCapture {
    pub fn set_plate_region(&mut self, region: Option<PhysRect>) {
        if self.plate_region != region {
            self.plate_present_echo = 0;
        }
        self.plate_region = region;
        let Some(region) = region else {
            self.plate_size = (0, 0);
            self.plate_tex = None;
            self.plate_srv = None;
            return;
        };
        let mon_h = self.mon_rect.height().max(1) as u32;
        let needed_from_bottom = (self.mon_rect.bottom - region.top).max(0) as u32;
        if needed_from_bottom > self.strip_min_height {
            self.strip_min_height = needed_from_bottom.min(mon_h);
        }
        if self.strip_cache_stale {
            self.plate_size = (0, 0);
            self.plate_tex = None;
            self.plate_srv = None;
            return;
        }
        if let Some(src) = self.strip_cache_tex.clone() {
            let (w, h) = self.strip_cache_size;
            let origin_y = self.strip_cache_origin_y;
            self.copy_plate_with_origin(&src, w, h, origin_y);
        }
    }

    pub fn plate_sources(&self) -> Option<(&ID3D11Texture2D, &ID3D11ShaderResourceView)> {
        Some((self.plate_tex.as_ref()?, self.plate_srv.as_ref()?))
    }

    /// WGC: push the current HWND list again. DDA: set `WDA_EXCLUDEFROMCAPTURE`
    /// on every registered window, including a popup that appeared after startup.

    pub(super) fn cache_monitor_frame(&mut self, src: &ID3D11Texture2D, tex_w: u32, tex_h: u32) {
        if tex_w == 0 || tex_h == 0 {
            return;
        }
        let (origin_y, strip_h) = bottom_strip_bounds(tex_h, self.strip_min_height);
        let needs_alloc = self.strip_cache_tex.is_none()
            || self.strip_cache_size != (tex_w, strip_h)
            || self.strip_cache_format != self.tex_format;
        if needs_alloc {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: tex_w,
                Height: strip_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: self.tex_format,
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
            if unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.is_err() {
                return;
            }
            self.strip_cache_tex = tex;
            self.strip_cache_size = (tex_w, strip_h);
            self.strip_cache_format = self.tex_format;
        }
        self.strip_cache_origin_y = origin_y;
        if let Some(dst) = self.strip_cache_tex.as_ref() {
            let src_box = D3D11_BOX {
                left: 0,
                top: origin_y,
                front: 0,
                right: tex_w,
                bottom: origin_y + strip_h,
                back: 1,
            };
            unsafe {
                self.context
                    .CopySubresourceRegion(dst, 0, 0, 0, 0, src, 0, Some(&src_box));
            }
            self.strip_cache_stale = false;
        }
    }

    /// Incrementally updates only the dirty sub-rectangle inside the already-allocated
    /// `strip_cache_tex`, keeping dismissed toasts and minimized windows from leaving
    /// ghost pixels even while the pointer is away from the taskbar.
    pub(super) fn cache_monitor_strip_rect(&mut self, src: &ID3D11Texture2D, dirty_rect: PhysRect) {
        let Some(dst) = self.strip_cache_tex.as_ref() else {
            return;
        };
        let (strip_w, strip_h) = self.strip_cache_size;
        let origin_y = self.strip_cache_origin_y as i32;
        let left = dirty_rect.left.clamp(0, strip_w as i32);
        let right = dirty_rect.right.clamp(0, strip_w as i32);
        let top = dirty_rect.top.clamp(origin_y, origin_y + strip_h as i32);
        let bottom = dirty_rect.bottom.clamp(origin_y, origin_y + strip_h as i32);
        if left >= right || top >= bottom {
            return;
        }
        let dst_x = left as u32;
        let dst_y = (top - origin_y) as u32;
        let src_box = D3D11_BOX {
            left: left as u32,
            top: top as u32,
            front: 0,
            right: right as u32,
            bottom: bottom as u32,
            back: 1,
        };
        unsafe {
            self.context
                .CopySubresourceRegion(dst, 0, dst_x, dst_y, 0, src, 0, Some(&src_box));
        }
    }

    pub(super) fn copy_plate(&mut self, src: &ID3D11Texture2D, tex_w: u32, tex_h: u32) {
        copy_plate_from(self, src, tex_w, tex_h, 0);
    }

    pub(super) fn copy_plate_with_origin(
        &mut self,
        src: &ID3D11Texture2D,
        tex_w: u32,
        tex_h: u32,
        origin_y: u32,
    ) {
        copy_plate_from(self, src, tex_w, tex_h, origin_y);
    }
}

fn copy_plate_from(
    capture: &mut DesktopCapture,
    src: &ID3D11Texture2D,
    tex_w: u32,
    tex_h: u32,
    src_origin_y: u32,
) {
    let Some(region) = capture.plate_region else {
        return;
    };
    let width = region.width().max(1) as u32;
    let height = region.height().max(1) as u32;
    if capture.plate_size != (width, height) || capture.plate_tex.is_none() {
        match create_backdrop_texture(&capture.device, width, height, capture.tex_format) {
            Ok((tex, srv)) => {
                capture.plate_tex = Some(tex);
                capture.plate_srv = Some(srv);
                capture.plate_size = (width, height);
            }
            Err(err) => {
                log::warn!("menu plate texture failed: {err:?}");
                return;
            }
        }
    }
    let Some(dest) = capture.plate_tex.as_ref() else {
        return;
    };
    let rel_x = (region.left - capture.mon_rect.left).max(0) as u32;
    let rel_y = (region.top - capture.mon_rect.top).max(0) as u32;
    let (dst_y, src_y) = if rel_y >= src_origin_y {
        (0u32, rel_y - src_origin_y)
    } else {
        let clip_top = src_origin_y - rel_y;
        if clip_top >= height {
            return;
        }
        (clip_top, 0u32)
    };
    if rel_x >= tex_w || src_y >= tex_h {
        return;
    }
    let copy_w = width.min(tex_w - rel_x);
    let copy_h = height.saturating_sub(dst_y).min(tex_h - src_y);
    if copy_w == 0 || copy_h == 0 {
        return;
    }
    let src_box = D3D11_BOX {
        left: rel_x,
        top: src_y,
        front: 0,
        right: rel_x + copy_w,
        bottom: src_y + copy_h,
        back: 1,
    };
    unsafe {
        capture
            .context
            .CopySubresourceRegion(dest, 0, 0, dst_y, 0, src, 0, Some(&src_box));
    }
}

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
use crate::glass::bridge::PlateSlot;

/// Default bottom desktop strip cached while hovering or opening menus.
/// 1440px covers even tall 4K Jump List menus (up to 960 logical px at 150% DPI)
/// on frame 0 from `Asleep` without stalling on a synchronous `WgcSession::start()`,
/// while automatically clamping to the monitor height on 1080p/1440p displays.
pub(super) const DEFAULT_MENU_STRIP_HEIGHT: u32 = 1440;


impl DesktopCapture {
    pub(super) fn active_plate_union(&self) -> Option<PhysRect> {
        let mut acc: Option<PhysRect> = None;
        for slot in &self.plate_slots {
            if let Some(r) = slot.region {
                acc = Some(match acc {
                    Some(prev) => PhysRect {
                        left: prev.left.min(r.left),
                        top: prev.top.min(r.top),
                        right: prev.right.max(r.right),
                        bottom: prev.bottom.max(r.bottom),
                    },
                    None => r,
                });
            }
        }
        acc
    }

    pub(super) fn any_plate_missing_tex(&self) -> bool {
        self.plate_slots
            .iter()
            .any(|slot| slot.region.is_some() && slot.tex.is_none())
    }

    pub fn set_plate_region_for(&mut self, slot: PlateSlot, region: Option<PhysRect>) {
        let idx = slot.index();
        if self.plate_slots[idx].region != region {
            self.plate_present_echo = 0;
        }
        self.plate_slots[idx].region = region;
        let Some(region) = region else {
            self.plate_slots[idx].cap_rect = None;
            self.plate_slots[idx].size = (0, 0);
            self.plate_slots[idx].tex = None;
            self.plate_slots[idx].srv = None;
            return;
        };
        let mon_h = self.mon_rect.height().max(1) as u32;
        let needed_from_bottom = (self.mon_rect.bottom - region.top).max(0) as u32;
        if needed_from_bottom > self.strip_min_height {
            self.strip_min_height = needed_from_bottom.min(mon_h);
        }
        if self.strip_cache_stale {
            self.plate_slots[idx].cap_rect = None;
            self.plate_slots[idx].size = (0, 0);
            self.plate_slots[idx].tex = None;
            self.plate_slots[idx].srv = None;
            return;
        }
        if let Some(src) = self.strip_cache_tex.clone() {
            let (w, h) = self.strip_cache_size;
            let origin_y = self.strip_cache_origin_y;
            copy_single_plate_slot(self, idx, &src, w, h, origin_y);
        }
    }

    pub fn plate_sources_for(
        &self,
        slot: PlateSlot,
    ) -> Option<(&ID3D11Texture2D, &ID3D11ShaderResourceView, PhysRect)> {
        let entry = &self.plate_slots[slot.index()];
        Some((entry.tex.as_ref()?, entry.srv.as_ref()?, entry.cap_rect?))
    }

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
}

fn copy_plate_from(
    capture: &mut DesktopCapture,
    src: &ID3D11Texture2D,
    tex_w: u32,
    tex_h: u32,
    src_origin_y: u32,
) {
    for idx in 0..capture.plate_slots.len() {
        copy_single_plate_slot(capture, idx, src, tex_w, tex_h, src_origin_y);
    }
}

/// Clamps a requested screen-space plate rect to the valid bounds of the captured desktop
/// texture (`mon_rect` offset by `src_origin_y`), returning the exact on-screen `cap_rect`
/// and matching `D3D11_BOX` so left/right/top-edge popups never shift their wallpaper or
/// sample off-screen black margins.
fn clamp_plate_cap_rect(
    region: PhysRect,
    mon_rect: PhysRect,
    tex_w: u32,
    tex_h: u32,
    src_origin_y: u32,
) -> Option<(PhysRect, D3D11_BOX)> {
    let src_left_abs = mon_rect.left;
    let src_top_abs = mon_rect.top + src_origin_y as i32;
    let src_right_abs = mon_rect.left + tex_w as i32;
    let src_bottom_abs = src_top_abs + tex_h as i32;

    let left = region.left.max(src_left_abs);
    let top = region.top.max(src_top_abs);
    let right = region.right.min(src_right_abs);
    let bottom = region.bottom.min(src_bottom_abs);
    if right <= left || bottom <= top {
        return None;
    }
    let cap_rect = PhysRect {
        left,
        top,
        right,
        bottom,
    };
    let src_box = D3D11_BOX {
        left: (left - src_left_abs) as u32,
        top: (top - src_top_abs) as u32,
        front: 0,
        right: (right - src_left_abs) as u32,
        bottom: (bottom - src_top_abs) as u32,
        back: 1,
    };
    Some((cap_rect, src_box))
}

fn copy_single_plate_slot(
    capture: &mut DesktopCapture,
    idx: usize,
    src: &ID3D11Texture2D,
    tex_w: u32,
    tex_h: u32,
    src_origin_y: u32,
) {
    let Some(region) = capture.plate_slots[idx].region else {
        return;
    };
    let Some((cap_rect, src_box)) =
        clamp_plate_cap_rect(region, capture.mon_rect, tex_w, tex_h, src_origin_y)
    else {
        return;
    };
    let width = cap_rect.width().max(1) as u32;
    let height = cap_rect.height().max(1) as u32;
    if capture.plate_slots[idx].size != (width, height) || capture.plate_slots[idx].tex.is_none() {
        match create_backdrop_texture(&capture.device, width, height, capture.tex_format) {
            Ok((tex, srv)) => {
                capture.plate_slots[idx].tex = Some(tex);
                capture.plate_slots[idx].srv = Some(srv);
                capture.plate_slots[idx].size = (width, height);
            }
            Err(err) => {
                log::warn!("menu plate texture failed: {err:?}");
                return;
            }
        }
    }
    let Some(dest) = capture.plate_slots[idx].tex.as_ref() else {
        return;
    };
    capture.plate_slots[idx].cap_rect = Some(cap_rect);
    unsafe {
        capture
            .context
            .CopySubresourceRegion(dest, 0, 0, 0, 0, src, 0, Some(&src_box));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_plate_cap_rect_keeps_left_and_right_edge_popups_pixel_aligned() {
        let mon = PhysRect {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2160,
        };
        // Left-edge Start menu / preview plate extends past mon.left (-49px).
        let left_plate = PhysRect {
            left: -49,
            top: 1700,
            right: 350,
            bottom: 2100,
        };
        let (cap, src_box) =
            clamp_plate_cap_rect(left_plate, mon, 3840, 1440, 720).expect("clamped left plate");
        assert_eq!(
            cap,
            PhysRect {
                left: 0,
                top: 1700,
                right: 350,
                bottom: 2100,
            }
        );
        assert_eq!(src_box.left, 0);
        assert_eq!(src_box.right, 350);
        assert_eq!(src_box.top, 1700 - 720);
        assert_eq!(src_box.bottom, 2100 - 720);
        // Shader cap_origin = left_plate.left - cap.left = -49, so screen x=18 (p_px=67)
        // maps to (-49 + 67) = 18 inside `cap` -> exact 1:1 monitor alignment.
        assert_eq!((left_plate.left - cap.left) + (18 - left_plate.left), 18);

        // Right-edge plate extending past mon.right (3840) clamps cleanly without overflow.
        let right_plate = PhysRect {
            left: 3500,
            top: 1900,
            right: 3880,
            bottom: 2120,
        };
        let (rcap, rbox) =
            clamp_plate_cap_rect(right_plate, mon, 3840, 1440, 720).expect("clamped right plate");
        assert_eq!(rcap.left, 3500);
        assert_eq!(rcap.right, 3840);
        assert_eq!(rbox.left, 3500);
        assert_eq!(rbox.right, 3840);
    }
}

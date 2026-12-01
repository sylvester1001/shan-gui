//! Non-blocking 2-slot async staging probe (`16 × 4` = 256 bytes) for bar pixel change detection.
//!
//! Used only when Windows Graphics Capture delivers a frame with an empty `DirtyRegions()`
//! list, ensuring static desktops still transition cleanly to `Asleep` while live wallpapers
//! stay `Live` at full refresh rate without stalling the GPU pipeline.

use std::time::{Duration, Instant};

use windows::Win32::Graphics::{
    Direct3D11::{
        D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ,
        D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Device,
        ID3D11DeviceContext, ID3D11Texture2D,
    },
    Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC},
};

const PROBE_W: u32 = 16;
const PROBE_H: u32 = 4;
const PROBE_BYTES: usize = (PROBE_W * PROBE_H * 4) as usize;
const PROBE_INTERVAL: Duration = Duration::from_millis(350);

pub(super) struct BackdropChangeProbe {
    slots: Option<[ID3D11Texture2D; 2]>,
    format: DXGI_FORMAT,
    write_idx: usize,
    pending_read: Option<usize>,
    last_sample: Option<[u8; PROBE_BYTES]>,
    last_submit: Instant,
}

impl BackdropChangeProbe {
    pub(super) fn new(format: DXGI_FORMAT) -> Self {
        Self {
            slots: None,
            format,
            write_idx: 0,
            pending_read: None,
            last_sample: None,
            last_submit: Instant::now() - PROBE_INTERVAL,
        }
    }

    pub(super) fn reset(&mut self) {
        self.pending_read = None;
        self.last_sample = None;
        self.last_submit = Instant::now() - PROBE_INTERVAL;
    }

    fn ensure_slots(&mut self, device: &ID3D11Device, format: DXGI_FORMAT) -> bool {
        if self.format != format {
            self.slots = None;
            self.pending_read = None;
            self.last_sample = None;
            self.format = format;
        }
        if self.slots.is_some() {
            return true;
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: PROBE_W,
            Height: PROBE_H,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut s0 = None;
        let mut s1 = None;
        unsafe {
            if device.CreateTexture2D(&desc, None, Some(&mut s0)).is_err() {
                return false;
            }
            if device.CreateTexture2D(&desc, None, Some(&mut s1)).is_err() {
                return false;
            }
        }
        if let (Some(t0), Some(t1)) = (s0, s1) {
            self.slots = Some([t0, t1]);
            true
        } else {
            false
        }
    }

    pub(super) fn observe(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        src_w: u32,
        src_h: u32,
        format: DXGI_FORMAT,
    ) -> bool {
        if !self.ensure_slots(device, format) {
            return true;
        }
        let mut read_result: Option<bool> = None;

        if let Some(read_idx) = self.pending_read {
            if let Some(slots) = self.slots.as_ref() {
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                let res = unsafe {
                    context.Map(
                        &slots[read_idx],
                        0,
                        D3D11_MAP_READ,
                        D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                        Some(&mut mapped),
                    )
                };
                if res.is_ok() {
                    let mut sample = [0u8; PROBE_BYTES];
                    let row_bytes = (PROBE_W * 4) as usize;
                    let pitch = mapped.RowPitch as usize;
                    if !mapped.pData.is_null() && pitch >= row_bytes {
                        for row in 0..PROBE_H as usize {
                            unsafe {
                                std::ptr::copy_nonoverlapping(
                                    (mapped.pData as *const u8).add(row * pitch),
                                    sample.as_mut_ptr().add(row * row_bytes),
                                    row_bytes,
                                );
                            }
                        }
                    }
                    unsafe { context.Unmap(&slots[read_idx], 0) };
                    self.pending_read = None;
                    let changed = self.last_sample.is_none_or(|prev| prev != sample);
                    self.last_sample = Some(sample);
                    read_result = Some(changed);
                }
            }
        }

        if self.pending_read.is_none()
            && self.last_submit.elapsed() >= PROBE_INTERVAL
            && src_w >= 4
            && src_h >= 4
        {
            if let Some(slots) = self.slots.as_ref() {
                let dst = &slots[self.write_idx];
                let max_x = src_w - 4;
                let max_y = src_h - 2;
                let xs = [
                    max_x / 10,
                    (max_x * 36) / 100,
                    (max_x * 63) / 100,
                    (max_x * 88) / 100,
                ];
                let ys = [max_y / 4, (max_y * 3) / 4];
                for (row_idx, &sy) in ys.iter().enumerate() {
                    let dst_y = (row_idx as u32) * 2;
                    for (col_idx, &sx) in xs.iter().enumerate() {
                        let dst_x = (col_idx as u32) * 4;
                        let src_box = D3D11_BOX {
                            left: sx,
                            top: sy,
                            front: 0,
                            right: sx + 4,
                            bottom: sy + 2,
                            back: 1,
                        };
                        unsafe {
                            context.CopySubresourceRegion(
                                dst,
                                0,
                                dst_x,
                                dst_y,
                                0,
                                src,
                                0,
                                Some(&src_box),
                            );
                        }
                    }
                }
                self.pending_read = Some(self.write_idx);
                self.write_idx ^= 1;
                self.last_submit = Instant::now();
            }
        }

        match read_result {
            Some(changed) => changed,
            None => self.last_sample.is_none(),
        }
    }
}

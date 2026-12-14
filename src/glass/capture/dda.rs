//! DXGI Desktop Duplication (DDA) fallback capture backend.

use std::time::{Duration, Instant};

use windows::{
    Win32::Graphics::{
        Direct3D11::{D3D11_BOX, D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Texture2D},
        Dxgi::{
            DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL, DXGI_ERROR_WAIT_TIMEOUT,
            DXGI_OUTDUPL_FRAME_INFO, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
        },
    },
    core::Interface,
};

use super::{CaptureUpdate, DesktopCapture, create_backdrop_texture};

pub(super) struct FrameReleaseGuard<'a> {
    pub(super) dupl: &'a IDXGIOutputDuplication,
}

impl Drop for FrameReleaseGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.dupl.ReleaseFrame();
        }
    }
}


impl DesktopCapture {
    pub(super) fn fallback_to_dda(&mut self, reason: &str) -> CaptureUpdate {
        log::warn!("capture backend=dda fallback={reason}");
        self.use_wgc = false;
        self.wgc = None;
        crate::bar_windows::set_bar_capture_exclusion(true);
        self.duplication = try_duplicate(&self.output1, &self.device);
        self.last_reinit_attempt = Some(Instant::now());
        CaptureUpdate {
            has_frame: self.has_frame,
            bar_updated: false,
            plate_updated: false,
            available: self.duplication.is_some(),
        }
    }

    /// Waits up to `timeout_ms` for the next DWM frame update and copies the backdrop region on change.
    pub(super) fn update_dda(&mut self, timeout_ms: u32) -> CaptureUpdate {
        if self.duplication.is_none() {
            let should_retry = self
                .last_reinit_attempt
                .map(|t| t.elapsed() >= Duration::from_millis(500))
                .unwrap_or(true);
            if should_retry {
                self.last_reinit_attempt = Some(Instant::now());
                match unsafe { self.output1.DuplicateOutput(&self.device) } {
                    Ok(dupl) => {
                        log::info!("DXGI Desktop Duplication initialized");
                        self.duplication = Some(dupl);
                    }
                    Err(err) => {
                        log::debug!("DuplicateOutput retry failed: {err:?}");
                    }
                }
            }
            if self.duplication.is_none() {
                return CaptureUpdate {
                    has_frame: self.has_frame,
                    bar_updated: false,
                    plate_updated: false,
                    available: false,
                };
            }
        }

        let Some(dupl) = self.duplication.as_ref() else {
            return CaptureUpdate {
                has_frame: self.has_frame,
                bar_updated: false,
                plate_updated: false,
                available: false,
            };
        };

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut desktop_res: Option<IDXGIResource> = None;
        let res = unsafe { dupl.AcquireNextFrame(timeout_ms, &mut frame_info, &mut desktop_res) };

        let mut updated = false;
        let mut plate_copy: Option<(ID3D11Texture2D, u32, u32)> = None;

        match res {
            Ok(()) => {
                let _release = FrameReleaseGuard { dupl };
                // Require a real desktop presentation (`LastPresentTime != 0`) so a pointer-only
                // wake right after `DuplicateOutput` never copies an uninitialized black texture.
                if frame_info.LastPresentTime != 0 {
                    if let Some(res_iface) = desktop_res {
                        match res_iface.cast::<ID3D11Texture2D>() {
                            Ok(src_tex) => {
                                let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                                unsafe { src_tex.GetDesc(&mut src_desc) };

                                if src_desc.Format != self.tex_format {
                                    match create_backdrop_texture(
                                        &self.device,
                                        self.capture_phys.width() as u32,
                                        self.capture_phys.height() as u32,
                                        src_desc.Format,
                                    ) {
                                        Ok((tex, srv)) => {
                                            self.backdrop_sharp = tex;
                                            self.backdrop_srv = srv;
                                            self.tex_format = src_desc.Format;
                                        }
                                        Err(err) => {
                                            log::warn!(
                                                "Failed to recreate backdrop texture: {err:?}"
                                            );
                                            return CaptureUpdate {
                                                has_frame: self.has_frame,
                                                bar_updated: false,
                                                plate_updated: false,
                                                available: true,
                                            };
                                        }
                                    }
                                }

                                let src_x =
                                    (self.capture_phys.left - self.mon_rect.left).max(0) as u32;
                                let src_y =
                                    (self.capture_phys.top - self.mon_rect.top).max(0) as u32;
                                let copy_w = (self.capture_phys.width() as u32)
                                    .min(src_desc.Width.saturating_sub(src_x));
                                let copy_h = (self.capture_phys.height() as u32)
                                    .min(src_desc.Height.saturating_sub(src_y));

                                if copy_w > 0 && copy_h > 0 {
                                    let src_box = D3D11_BOX {
                                        left: src_x,
                                        top: src_y,
                                        front: 0,
                                        right: src_x + copy_w,
                                        bottom: src_y + copy_h,
                                        back: 1,
                                    };
                                    unsafe {
                                        self.context.CopySubresourceRegion(
                                            &self.backdrop_sharp,
                                            0,
                                            0,
                                            0,
                                            0,
                                            &src_tex,
                                            0,
                                            Some(&src_box),
                                        );
                                    }
                                    self.has_frame = true;
                                    updated = true;
                                    plate_copy =
                                        Some((src_tex.clone(), src_desc.Width, src_desc.Height));
                                }
                            }
                            Err(err) => {
                                log::warn!("Cast IDXGIResource to ID3D11Texture2D failed: {err:?}");
                            }
                        }
                    }
                }
            }
            Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                // Desktop image unchanged: keep using previous backdrop_sharp without clearing
            }
            Err(err)
                if err.code() == DXGI_ERROR_ACCESS_LOST
                    || err.code() == DXGI_ERROR_INVALID_CALL =>
            {
                log::warn!("Desktop Duplication lost ({:?}); recreating", err.code());
                self.duplication = None;
                self.last_reinit_attempt = None;
            }
            Err(err) => {
                log::warn!("AcquireNextFrame error: {err:?}");
            }
        }

        if let Some((tex, width, height)) = plate_copy {
            self.cache_monitor_frame(&tex, width, height);
            self.copy_plate(&tex, width, height);
        }

        CaptureUpdate {
            has_frame: self.has_frame,
            bar_updated: updated,
            plate_updated: updated && self.active_plate_union().is_some(),
            available: self.duplication.is_some(),
        }
    }
}

pub(super) fn dda_forced() -> bool {
    std::env::var("SHAN_GUI_CAPTURE")
        .map(|value| value.eq_ignore_ascii_case("dda"))
        .unwrap_or(false)
}

pub(super) fn try_duplicate(output1: &IDXGIOutput1, device: &ID3D11Device) -> Option<IDXGIOutputDuplication> {
    match unsafe { output1.DuplicateOutput(device) } {
        Ok(dupl) => {
            log::info!("DXGI Desktop Duplication initialized");
            Some(dupl)
        }
        Err(err) => {
            log::warn!("DuplicateOutput failed (will retry): {err:?}");
            None
        }
    }
}


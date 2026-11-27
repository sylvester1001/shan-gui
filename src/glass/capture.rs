//! Desktop capture for the glass renderer.
//!
//! `DesktopCapture` is the only capture type the renderer calls. Windows Graphics
//! Capture is the primary backend. Desktop Duplication is the fallback, including
//! when `SHAN_GUI_CAPTURE=dda` is set. The renderer does not choose a backend.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::{
    Win32::Graphics::{
        Direct3D::D3D11_SRV_DIMENSION_TEXTURE2D,
        Direct3D11::{
            D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_SHADER_RESOURCE_VIEW_DESC,
            D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
            ID3D11DeviceContext, ID3D11ShaderResourceView, ID3D11Texture2D,
        },
        Dxgi::{
            Common::{DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
            DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL, DXGI_ERROR_WAIT_TIMEOUT,
            DXGI_OUTDUPL_FRAME_INFO, IDXGIOutput, IDXGIOutput1, IDXGIOutputDuplication,
            IDXGIResource,
        },
    },
    core::Interface,
};

use crate::layout::PhysRect;

struct FrameReleaseGuard<'a> {
    dupl: &'a IDXGIOutputDuplication,
}

impl Drop for FrameReleaseGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.dupl.ReleaseFrame();
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CaptureUpdate {
    pub has_frame: bool,
    pub updated: bool,
    pub available: bool,
}

const DEFAULT_MENU_STRIP_HEIGHT: u32 = 1080;

pub struct DesktopCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output1: IDXGIOutput1,
    duplication: Option<IDXGIOutputDuplication>,
    mon_rect: PhysRect,
    capture_phys: PhysRect,
    backdrop_sharp: ID3D11Texture2D,
    backdrop_srv: ID3D11ShaderResourceView,
    /// Two-slot clean backdrop ring (`prev` lags by at least one snapshot interval so
    /// a dark F11-entry transition frame after long idle can never pollute the restored frame).
    clean_backdrop_curr: Option<(ID3D11Texture2D, ID3D11ShaderResourceView, DXGI_FORMAT)>,
    clean_backdrop_prev: Option<(ID3D11Texture2D, ID3D11ShaderResourceView, DXGI_FORMAT)>,
    tex_format: DXGI_FORMAT,
    last_reinit_attempt: Option<Instant>,
    has_frame: bool,
    use_wgc: bool,
    /// Declared before `wgc` so the held frame always closes before the WGC pool drops.
    /// Reused directly when a popup menu opens on a static desktop, avoiding a separate
    /// half-screen strip cache texture and per-frame full-strip GPU copies in WGC mode.
    last_wgc_frame: Option<super::wgc::LatestFrame>,
    wgc: Option<super::wgc::WgcSession>,
    /// How long WGC waits for a frame when none is queued. The glass loop
    /// shortens this while a popup fade is running so the clock can redraw.
    idle_wait_ms: u32,
    plate_region: Option<PhysRect>,
    plate_tex: Option<ID3D11Texture2D>,
    plate_srv: Option<ID3D11ShaderResourceView>,
    plate_size: (u32, u32),
    /// Cached bottom desktop strip so opening a menu on a completely static desktop
    /// renders immediately without allocating a full-monitor copy on 4K displays.
    strip_cache_tex: Option<ID3D11Texture2D>,
    strip_cache_origin_y: u32,
    strip_cache_size: (u32, u32),
    strip_cache_format: DXGI_FORMAT,
    strip_min_height: u32,
}

impl DesktopCapture {
    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        output: IDXGIOutput,
        glass_phys: PhysRect,
        capture_pad_phys: i32,
    ) -> Result<Self> {
        let out_desc = unsafe { output.GetDesc().context("IDXGIOutput::GetDesc failed")? };
        let mon_rect = PhysRect {
            left: out_desc.DesktopCoordinates.left,
            top: out_desc.DesktopCoordinates.top,
            right: out_desc.DesktopCoordinates.right,
            bottom: out_desc.DesktopCoordinates.bottom,
        };

        let capture_phys = PhysRect {
            left: (glass_phys.left - capture_pad_phys).max(mon_rect.left),
            top: (glass_phys.top - capture_pad_phys).max(mon_rect.top),
            right: (glass_phys.right + capture_pad_phys).min(mon_rect.right),
            bottom: (glass_phys.bottom + capture_pad_phys).min(mon_rect.bottom),
        };

        let output1: IDXGIOutput1 = output.cast().context("Cast IDXGIOutput to IDXGIOutput1")?;
        let tex_format = DXGI_FORMAT_B8G8R8A8_UNORM;
        let (backdrop_sharp, backdrop_srv) = create_backdrop_texture(
            &device,
            capture_phys.width() as u32,
            capture_phys.height() as u32,
            tex_format,
        )?;

        log::info!(
            "glass capture output=({},{})-({},{}) crop=({},{})-({},{})",
            mon_rect.left,
            mon_rect.top,
            mon_rect.right,
            mon_rect.bottom,
            capture_phys.left,
            capture_phys.top,
            capture_phys.right,
            capture_phys.bottom
        );

        let (use_wgc, wgc, duplication) = if dda_forced() {
            log::info!("capture backend=dda reason=SHAN_GUI_CAPTURE=dda");
            crate::win32::set_bar_capture_exclusion(true);
            (false, None, try_duplicate(&output1, &device))
        } else {
            match super::wgc::WgcSession::start(&device, mon_rect) {
                Ok(session) => {
                    crate::win32::set_bar_capture_exclusion(false);
                    log::info!("capture backend=wgc");
                    (true, Some(session), None)
                }
                Err(err) => {
                    log::warn!("capture backend=dda fallback={err:#}");
                    crate::win32::set_bar_capture_exclusion(true);
                    (false, None, try_duplicate(&output1, &device))
                }
            }
        };

        Ok(Self {
            device,
            context,
            output1,
            duplication,
            mon_rect,
            capture_phys,
            backdrop_sharp,
            backdrop_srv,
            clean_backdrop_curr: None,
            clean_backdrop_prev: None,
            tex_format,
            last_reinit_attempt: Some(Instant::now()),
            has_frame: false,
            use_wgc,
            last_wgc_frame: None,
            wgc,
            idle_wait_ms: 200,
            plate_region: None,
            plate_tex: None,
            plate_srv: None,
            plate_size: (0, 0),
            strip_cache_tex: None,
            strip_cache_origin_y: 0,
            strip_cache_size: (0, 0),
            strip_cache_format: tex_format,
            strip_min_height: DEFAULT_MENU_STRIP_HEIGHT,
        })
    }

    pub fn set_idle_wait(&mut self, wait_ms: u32) {
        self.idle_wait_ms = wait_ms.max(1);
    }

    /// Screen rect to copy out of the same display frame. `None` stops the extra copy.
    /// Immediately populates `plate_tex` from the held WGC frame (or the DDA bottom
    /// strip cache) so opening a menu on a completely static desktop never stalls.
    pub fn set_plate_region(&mut self, region: Option<PhysRect>) {
        self.plate_region = region;
        let Some(region) = region else {
            self.plate_size = (0, 0);
            self.plate_tex = None;
            self.plate_srv = None;
            return;
        };
        if self.use_wgc {
            if let Some((src, w, h)) = self.last_wgc_frame.as_ref().map(|frame| {
                let desc = frame.desc();
                (frame.texture().clone(), desc.Width, desc.Height)
            }) {
                self.copy_plate(&src, w, h);
            }
            return;
        }
        let mon_h = self.mon_rect.height().max(1) as u32;
        let needed_from_bottom = (self.mon_rect.bottom - region.top).max(0) as u32;
        if needed_from_bottom > self.strip_min_height {
            self.strip_min_height = needed_from_bottom.min(mon_h);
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
    pub fn refresh_popup_exclusion(&mut self) {
        if self.use_wgc {
            if let Some(wgc) = self.wgc.as_mut() {
                if let Err(err) = wgc.refresh_exclusion() {
                    log::warn!("WGC exclusion refresh failed: {err:#}");
                }
            }
            return;
        }
        crate::win32::set_bar_capture_exclusion(true);
    }

    pub fn capture_phys(&self) -> PhysRect {
        self.capture_phys
    }

    pub fn srv(&self) -> &ID3D11ShaderResourceView {
        &self.backdrop_srv
    }

    pub fn tex(&self) -> &ID3D11Texture2D {
        &self.backdrop_sharp
    }

    pub fn tex_format(&self) -> DXGI_FORMAT {
        self.tex_format
    }

    pub fn snapshot_clean_backdrop(&mut self) {
        if !self.has_frame {
            return;
        }
        // Promote the previous `curr` into `prev` so `clean_backdrop()` always lags by one
        // snapshot interval and stays untouched if an F11-entry dark frame triggers this snapshot.
        std::mem::swap(&mut self.clean_backdrop_prev, &mut self.clean_backdrop_curr);
        let needs_alloc = self
            .clean_backdrop_curr
            .as_ref()
            .map(|(_, _, fmt)| *fmt != self.tex_format)
            .unwrap_or(true);
        if needs_alloc {
            match create_backdrop_texture(
                &self.device,
                self.capture_phys.width() as u32,
                self.capture_phys.height() as u32,
                self.tex_format,
            ) {
                Ok((tex, srv)) => {
                    self.clean_backdrop_curr = Some((tex, srv, self.tex_format));
                }
                Err(err) => {
                    log::warn!("Failed to allocate clean backdrop snapshot: {err:?}");
                    return;
                }
            }
        }
        if let Some((dst_tex, _, _)) = &self.clean_backdrop_curr {
            unsafe {
                self.context.CopyResource(dst_tex, &self.backdrop_sharp);
            }
        }
    }

    pub fn clean_backdrop(
        &self,
    ) -> Option<(&ID3D11Texture2D, &ID3D11ShaderResourceView, DXGI_FORMAT)> {
        self.clean_backdrop_prev
            .as_ref()
            .or(self.clean_backdrop_curr.as_ref())
            .map(|(tex, srv, fmt)| (tex, srv, *fmt))
    }

    /// Releases the active `IDXGIOutputDuplication` handle while hidden for fullscreen so
    /// games and fullscreen video players face zero DWM/DXGI duplication contention.
    pub fn pause(&mut self) {
        if self.use_wgc {
            self.last_wgc_frame = None;
            if let Some(wgc) = self.wgc.as_mut() {
                wgc.pause();
            }
            self.has_frame = false;
            return;
        }
        self.duplication = None;
        self.has_frame = false;
        self.last_reinit_attempt = None;
    }

    /// Drains and discards any frames already queued in the capture pool without
    /// copying them into `backdrop_sharp`. Called when resuming from fullscreen
    /// yield so stale fullscreen frames never flash onto the glass bar.
    pub fn discard_stale_frames(&mut self) -> bool {
        if self.use_wgc {
            self.last_wgc_frame = None;
            if let Some(wgc) = self.wgc.as_mut() {
                if wgc.is_running() {
                    return wgc.drain_latest().ok().flatten().is_some();
                }
            }
            return false;
        }
        let Some(dupl) = self.duplication.as_ref() else {
            return false;
        };
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut desktop_res: Option<IDXGIResource> = None;
        if unsafe { dupl.AcquireNextFrame(0, &mut frame_info, &mut desktop_res) }.is_ok() {
            let _release = FrameReleaseGuard { dupl };
            return true;
        }
        false
    }

    pub fn update(&mut self, timeout_ms: u32) -> CaptureUpdate {
        if self.use_wgc {
            return self.update_wgc(timeout_ms);
        }
        self.update_dda(timeout_ms)
    }

    /// Pull a newer WGC frame without waiting. Desktop Duplication keeps the frame it already acquired.
    pub fn refresh_latest(&mut self) -> bool {
        if !self.use_wgc {
            return false;
        }
        self.take_wgc_frame().unwrap_or(false)
    }

    fn update_wgc(&mut self, timeout_ms: u32) -> CaptureUpdate {
        if !self.ensure_wgc_running() {
            return self.fallback_to_dda("WGC session missing");
        }
        match self.take_wgc_frame() {
            Ok(true) => {
                return CaptureUpdate {
                    has_frame: true,
                    updated: true,
                    available: true,
                };
            }
            Ok(false) => {}
            Err(err) => return self.fallback_to_dda(&format!("{err:#}")),
        }
        if timeout_ms == 0 {
            return CaptureUpdate {
                has_frame: self.has_frame,
                updated: false,
                available: true,
            };
        }
        let waited = Instant::now();
        let wake = self
            .wgc
            .as_ref()
            .map(|wgc| wgc.wait_frame(self.idle_wait_ms))
            .unwrap_or(258);
        super::latency::record_idle_wait(waited.elapsed(), wake);
        match self.take_wgc_frame() {
            Ok(true) => CaptureUpdate {
                has_frame: true,
                updated: true,
                available: true,
            },
            Ok(false) => CaptureUpdate {
                has_frame: self.has_frame,
                updated: false,
                available: true,
            },
            Err(err) => self.fallback_to_dda(&format!("{err:#}")),
        }
    }

    fn ensure_wgc_running(&mut self) -> bool {
        if self
            .wgc
            .as_ref()
            .map(|wgc| wgc.is_running())
            .unwrap_or(false)
        {
            return true;
        }
        self.last_wgc_frame = None;
        let device = self.device.clone();
        let mon_rect = self.mon_rect;
        let restarted = match self.wgc.as_mut() {
            Some(wgc) => wgc.restart(&device, mon_rect),
            None => Err(anyhow::anyhow!("WGC session missing")),
        };
        if let Err(err) = restarted {
            log::warn!("WGC restart failed: {err:#}");
            return false;
        }
        true
    }

    fn take_wgc_frame(&mut self) -> Result<bool> {
        let drained = match self.wgc.as_mut() {
            Some(wgc) => wgc.drain_latest(),
            None => anyhow::bail!("WGC session missing"),
        };
        let latest = match drained {
            Ok(frame) => frame,
            Err(err) => return Err(err),
        };
        let Some(latest) = latest else {
            return Ok(false);
        };
        // Release the previously held buffer back to DWM immediately once a newer
        // frame has arrived, before issuing GPU copies on the new frame.
        self.last_wgc_frame = None;
        let desc = latest.desc();
        if desc.Format != self.tex_format {
            match create_backdrop_texture(
                &self.device,
                self.capture_phys.width() as u32,
                self.capture_phys.height() as u32,
                desc.Format,
            ) {
                Ok((tex, srv)) => {
                    self.backdrop_sharp = tex;
                    self.backdrop_srv = srv;
                    self.tex_format = desc.Format;
                }
                Err(err) => {
                    log::warn!("Failed to recreate backdrop texture: {err:?}");
                    return Ok(false);
                }
            }
        }
        let src_x = (self.capture_phys.left - self.mon_rect.left).max(0) as u32;
        let src_y = (self.capture_phys.top - self.mon_rect.top).max(0) as u32;
        let copy_w = (self.capture_phys.width() as u32).min(desc.Width.saturating_sub(src_x));
        let copy_h = (self.capture_phys.height() as u32).min(desc.Height.saturating_sub(src_y));
        if copy_w == 0 || copy_h == 0 {
            return Ok(false);
        }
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
                latest.texture(),
                0,
                Some(&src_box),
            );
        }
        self.has_frame = true;
        self.copy_plate(latest.texture(), desc.Width, desc.Height);
        if let Some(stamp) = latest.system_relative_ticks() {
            super::latency::observe_frame(stamp);
        }
        // Hold this newest frame for zero-copy static menu crops; dropping the previous
        // `LatestFrame` immediately returns the other pool buffer to DWM.
        self.last_wgc_frame = Some(latest);
        Ok(true)
    }

    fn fallback_to_dda(&mut self, reason: &str) -> CaptureUpdate {
        log::warn!("capture backend=dda fallback={reason}");
        self.use_wgc = false;
        self.last_wgc_frame = None;
        self.wgc = None;
        crate::win32::set_bar_capture_exclusion(true);
        self.duplication = try_duplicate(&self.output1, &self.device);
        self.last_reinit_attempt = Some(Instant::now());
        CaptureUpdate {
            has_frame: self.has_frame,
            updated: false,
            available: self.duplication.is_some(),
        }
    }

    /// Waits up to `timeout_ms` for the next DWM frame update and copies the backdrop region on change.
    fn update_dda(&mut self, timeout_ms: u32) -> CaptureUpdate {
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
                    updated: false,
                    available: false,
                };
            }
        }

        let Some(dupl) = self.duplication.as_ref() else {
            return CaptureUpdate {
                has_frame: self.has_frame,
                updated: false,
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
                                                updated: false,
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
            updated,
            available: self.duplication.is_some(),
        }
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

fn bottom_strip_bounds(tex_h: u32, min_height: u32) -> (u32, u32) {
    let strip_h = min_height.max(1).min(tex_h);
    let origin_y = tex_h.saturating_sub(strip_h);
    (origin_y, strip_h)
}

impl DesktopCapture {
    fn cache_monitor_frame(&mut self, src: &ID3D11Texture2D, tex_w: u32, tex_h: u32) {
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
        }
    }

    fn copy_plate(&mut self, src: &ID3D11Texture2D, tex_w: u32, tex_h: u32) {
        copy_plate_from(self, src, tex_w, tex_h, 0);
    }

    fn copy_plate_with_origin(
        &mut self,
        src: &ID3D11Texture2D,
        tex_w: u32,
        tex_h: u32,
        origin_y: u32,
    ) {
        copy_plate_from(self, src, tex_w, tex_h, origin_y);
    }
}

fn dda_forced() -> bool {
    std::env::var("SHAN_GUI_CAPTURE")
        .map(|value| value.eq_ignore_ascii_case("dda"))
        .unwrap_or(false)
}

fn try_duplicate(output1: &IDXGIOutput1, device: &ID3D11Device) -> Option<IDXGIOutputDuplication> {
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

fn create_backdrop_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView)> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width.max(1),
        Height: height.max(1),
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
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
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut tex))
            .context("CreateTexture2D for backdrop_sharp failed")?;
    }
    let tex = tex.context("backdrop_sharp texture is null")?;

    let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
        Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };

    let mut srv = None;
    unsafe {
        device
            .CreateShaderResourceView(&tex, Some(&srv_desc), Some(&mut srv))
            .context("CreateShaderResourceView for backdrop_sharp failed")?;
    }
    let srv = srv.context("backdrop_sharp SRV is null")?;
    Ok((tex, srv))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bottom_strip_bounds_halves_4k_cache_and_clamps_1080p() {
        assert_eq!(bottom_strip_bounds(2160, DEFAULT_MENU_STRIP_HEIGHT), (1080, 1080));
        assert_eq!(bottom_strip_bounds(1080, DEFAULT_MENU_STRIP_HEIGHT), (0, 1080));
        assert_eq!(bottom_strip_bounds(768, DEFAULT_MENU_STRIP_HEIGHT), (0, 768));
        assert_eq!(bottom_strip_bounds(2160, 1600), (560, 1600));
    }
}

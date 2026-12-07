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

use super::probe::BackdropChangeProbe;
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
    /// True when the bar backdrop region updated and the taskbar needs a redraw.
    pub bar_updated: bool,
    /// True when the active menu/preview plate region updated and the plate needs a re-blur.
    pub plate_updated: bool,
    pub available: bool,
    /// True when pixels behind the bar itself actually changed (resets WGC idle-sleep).
    pub bar_pixels_changed: bool,
}

impl CaptureUpdate {
    pub fn any_updated(self) -> bool {
        self.bar_updated || self.plate_updated
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct WgcFrameOutcome {
    bar_updated: bool,
    plate_updated: bool,
    bar_pixels_changed: bool,
}

impl WgcFrameOutcome {
    fn any_updated(self) -> bool {
        self.bar_updated || self.plate_updated
    }
}

/// Default bottom desktop strip cached while hovering or opening menus.
/// 1440px covers even tall 4K Jump List menus (up to 960 logical px at 150% DPI)
/// on frame 0 from `Asleep` without stalling on a synchronous `WgcSession::start()`,
/// while automatically clamping to the monitor height on 1080p/1440p displays.
const DEFAULT_MENU_STRIP_HEIGHT: u32 = 1440;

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
    wgc: Option<super::wgc::WgcSession>,
    /// How long WGC waits for a frame when none is queued. The glass loop
    /// shortens this while a popup fade is running so the clock can redraw.
    idle_wait_ms: u32,
    plate_region: Option<PhysRect>,
    plate_tex: Option<ID3D11Texture2D>,
    plate_srv: Option<ID3D11ShaderResourceView>,
    plate_size: (u32, u32),
    /// Compact bottom desktop strip kept synchronized with WGC dirty rects while `Live`
    /// so opening a right-click menu on a static desktop renders immediately without
    /// holding a full-monitor 4K WGC frame against DWM or showing stale backdrop pixels.
    strip_cache_tex: Option<ID3D11Texture2D>,
    strip_cache_origin_y: u32,
    strip_cache_size: (u32, u32),
    strip_cache_format: DXGI_FORMAT,
    strip_min_height: u32,
    /// True whenever desktop content above the bar may have changed while WGC was not `Live`
    /// (e.g. fullscreen/lock pause, or a window/toast appearing or hiding during `Asleep`).
    /// Prevents `set_plate_region` and `defer_wgc_lifecycle` from reusing stale strip pixels.
    strip_cache_stale: bool,
    /// Monitor-local clipped bounds of `glass_hwnd` so DWM's own `Present()` echo in
    /// WGC `DirtyRegions()` can be recognized and suppressed without dropping real updates.
    glass_local: PhysRect,
    /// Pending self-echo budget incremented whenever `glass_hwnd` presents a frame.
    self_present_echo: u8,
    /// Pending self-echo budget incremented whenever `GlassPlate` presents a frame, so
    /// DWM's dirty-rect echo for the excluded plate window cannot self-trigger bar/plate
    /// re-blurs on a static desktop.
    plate_present_echo: u8,
    /// Forces the next WGC frame to copy the bar/strip/plate regions unconditionally,
    /// ignoring per-frame `DirtyRegions()`, so resuming after `Asleep`, `Yield`, or a
    /// session unlock can never keep a stale pre-pause backdrop.
    force_next_copy: bool,
    change_probe: BackdropChangeProbe,
    last_dirty_log: Instant,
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
        let mon_w = mon_rect.width().max(0);
        let mon_h = mon_rect.height().max(0);
        let glass_local = PhysRect {
            left: (glass_phys.left - mon_rect.left).clamp(0, mon_w),
            top: (glass_phys.top - mon_rect.top).clamp(0, mon_h),
            right: (glass_phys.right - mon_rect.left).clamp(0, mon_w),
            bottom: (glass_phys.bottom - mon_rect.top).clamp(0, mon_h),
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
            "glass capture output=({},{})-({},{}) crop=({},{})-({},{}) glass_local=({},{})-({},{})",
            mon_rect.left,
            mon_rect.top,
            mon_rect.right,
            mon_rect.bottom,
            capture_phys.left,
            capture_phys.top,
            capture_phys.right,
            capture_phys.bottom,
            glass_local.left,
            glass_local.top,
            glass_local.right,
            glass_local.bottom
        );

        let (use_wgc, wgc, duplication) = if dda_forced() {
            log::info!("capture backend=dda reason=SHAN_GUI_CAPTURE=dda");
            super::control::set_wgc_active(false);
            crate::win32::set_bar_capture_exclusion(true);
            (false, None, try_duplicate(&output1, &device))
        } else {
            match super::wgc::WgcSession::start(&device, mon_rect) {
                Ok(session) => {
                    crate::win32::set_bar_capture_exclusion(false);
                    super::control::set_wgc_active(true);
                    log::info!("capture backend=wgc");
                    (true, Some(session), None)
                }
                Err(err) => {
                    log::warn!("capture backend=dda fallback={err:#}");
                    super::control::set_wgc_active(false);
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
            strip_cache_stale: true,
            glass_local,
            self_present_echo: 0,
            plate_present_echo: 0,
            force_next_copy: true,
            change_probe: BackdropChangeProbe::new(tex_format),
            last_dirty_log: Instant::now() - Duration::from_secs(1),
        })
    }

    pub fn is_wgc(&self) -> bool {
        self.use_wgc
    }

    pub fn has_frame(&self) -> bool {
        self.has_frame
    }

    pub fn mark_strip_cache_stale(&mut self) {
        self.strip_cache_stale = true;
    }

    pub fn is_strip_cache_stale(&self) -> bool {
        self.strip_cache_stale
    }

    pub fn set_idle_wait(&mut self, wait_ms: u32) {
        self.idle_wait_ms = wait_ms.max(1);
    }

    /// Screen rect to copy out of the same display frame. `None` stops the extra copy.
    /// Immediately populates `plate_tex` from the bottom strip cache when fresh so opening
    /// a menu on a completely static desktop never stalls and never pins a 4K WGC buffer.
    /// When the strip cache is marked stale, clears `plate_tex` so the menu waits for a
    /// fresh live WGC frame instead of flashing stale black or ghost-notification pixels.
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

    /// Returns true when the active `plate_region` is already populated from and fully
    /// covered vertically by a fresh cached bottom desktop strip, allowing a menu opening
    /// from `Asleep` to animate immediately at full VSync before WGC restarts.
    pub fn plate_covered_by_strip_cache(&self) -> bool {
        if self.strip_cache_stale {
            return false;
        }
        let Some(region) = self.plate_region else {
            return false;
        };
        if self.plate_tex.is_none() || self.strip_cache_tex.is_none() {
            return false;
        }
        let strip_top_screen = self.mon_rect.top + self.strip_cache_origin_y as i32;
        region.top >= strip_top_screen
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

    /// Releases the active capture handle while hidden for fullscreen so games and
    /// fullscreen video players face zero DWM/DXGI duplication contention.
    pub fn pause(&mut self) {
        self.strip_cache_stale = true;
        if self.use_wgc {
            if let Some(wgc) = self.wgc.as_mut() {
                wgc.pause();
            }
            super::control::set_wgc_active(false);
            self.self_present_echo = 0;
            self.plate_present_echo = 0;
            self.change_probe.reset();
            self.has_frame = false;
            return;
        }
        self.duplication = None;
        self.has_frame = false;
        self.last_reinit_attempt = None;
    }

    /// Forces the next WGC frame to copy the backdrop/strip/plate regions unconditionally,
    /// ignoring per-frame `DirtyRegions()`.
    pub fn invalidate_backdrop_cache(&mut self) {
        self.force_next_copy = true;
        self.strip_cache_stale = true;
    }

    /// Records that `glass_hwnd` just called `Present()`, allowing WGC to recognize and
    /// drop the single DWM `DirtyRegions` echo for `glass_local` instead of feeding an
    /// infinite 60fps self-render loop on a static desktop.
    pub fn note_glass_present(&mut self) {
        if self.use_wgc {
            self.self_present_echo = self.self_present_echo.saturating_add(1).min(2);
        }
    }

    /// Records that `GlassPlate` just called `Present()`, allowing WGC to recognize and
    /// drop the single DWM `DirtyRegions` echo for the active `plate_local` rect instead
    /// of self-triggering bar/plate re-blurs during menu animation.
    pub fn note_plate_present(&mut self) {
        if self.use_wgc {
            self.plate_present_echo = self.plate_present_echo.saturating_add(1).min(2);
        }
    }

    /// Pauses the WGC session and frees its 4K DWM frame pool while keeping the last
    /// captured `backdrop_sharp` and `strip_cache_tex` intact so the bar continues
    /// rendering real Liquid Glass refraction with zero capture overhead.
    /// Runs `flush_and_trim` before clearing `WGC_CURRENTLY_ACTIVE` so callers waiting on
    /// `request_launch_yield_and_wait` proceed only after D3D11/WDDM releases the buffers.
    pub fn pause_keep_backdrop(&mut self, flush_and_trim: impl FnOnce()) {
        if !self.use_wgc {
            return;
        }
        if let Some(wgc) = self.wgc.as_mut() {
            wgc.pause();
        }
        self.self_present_echo = 0;
        self.plate_present_echo = 0;
        self.force_next_copy = true;
        self.change_probe.reset();
        flush_and_trim();
        super::control::set_wgc_active(false);
    }

    /// Resumes a paused WGC session when returning to `Live`.
    pub fn resume_wgc(&mut self) -> bool {
        if !self.use_wgc {
            return false;
        }
        self.self_present_echo = 0;
        self.plate_present_echo = 0;
        self.force_next_copy = true;
        self.change_probe.reset();
        let ok = self.ensure_wgc_running();
        super::control::set_wgc_active(ok);
        ok
    }

    /// Tears down any existing WGC session and starts a brand-new one against the active
    /// desktop (e.g. after `WTS_SESSION_UNLOCK` or `EVENT_SYSTEM_DESKTOPSWITCH`), guaranteeing
    /// that a post-secure-desktop stalled session is cleanly replaced and the next frame
    /// unconditionally overwrites `backdrop_sharp`.
    pub fn force_restart_wgc(&mut self) -> bool {
        if !self.use_wgc {
            return false;
        }
        if let Some(wgc) = self.wgc.as_mut() {
            wgc.pause();
        }
        self.self_present_echo = 0;
        self.plate_present_echo = 0;
        self.force_next_copy = true;
        self.strip_cache_stale = true;
        self.change_probe.reset();
        let ok = self.ensure_wgc_running();
        super::control::set_wgc_active(ok);
        ok
    }

    /// Drains and discards any frames already queued in the capture pool without
    /// copying them into `backdrop_sharp`. Called when resuming from fullscreen
    /// yield so stale fullscreen frames never flash onto the glass bar.
    pub fn discard_stale_frames(&mut self) -> bool {
        if self.use_wgc {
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

    /// Pull a newer WGC frame without waiting. Returns `(bar_updated, plate_updated, bar_pixels_changed)`.
    pub fn refresh_latest(&mut self) -> (bool, bool, bool) {
        if !self.use_wgc {
            return (false, false, false);
        }
        self.take_wgc_frame()
            .map(|o| (o.bar_updated, o.plate_updated, o.bar_pixels_changed))
            .unwrap_or((false, false, false))
    }

    fn update_wgc(&mut self, timeout_ms: u32) -> CaptureUpdate {
        if !self.ensure_wgc_running() {
            return self.fallback_to_dda("WGC session missing");
        }
        match self.take_wgc_frame() {
            Ok(outcome) if outcome.any_updated() => {
                return CaptureUpdate {
                    has_frame: self.has_frame,
                    bar_updated: outcome.bar_updated,
                    plate_updated: outcome.plate_updated,
                    available: true,
                    bar_pixels_changed: outcome.bar_pixels_changed,
                };
            }
            Ok(_) => {}
            Err(err) => return self.fallback_to_dda(&format!("{err:#}")),
        }
        if timeout_ms == 0 {
            return CaptureUpdate {
                has_frame: self.has_frame,
                bar_updated: false,
                plate_updated: false,
                available: true,
                bar_pixels_changed: false,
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
            Ok(outcome) => CaptureUpdate {
                has_frame: self.has_frame,
                bar_updated: outcome.bar_updated,
                plate_updated: outcome.plate_updated,
                available: true,
                bar_pixels_changed: outcome.bar_pixels_changed,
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
            super::control::set_wgc_active(true);
            return true;
        }
        let device = self.device.clone();
        let mon_rect = self.mon_rect;
        let restarted = match self.wgc.as_mut() {
            Some(wgc) => wgc.restart(&device, mon_rect),
            None => Err(anyhow::anyhow!("WGC session missing")),
        };
        if let Err(err) = restarted {
            log::warn!("WGC restart failed: {err:#}");
            super::control::set_wgc_active(false);
            return false;
        }
        super::control::set_wgc_active(true);
        true
    }

    fn take_wgc_frame(&mut self) -> Result<WgcFrameOutcome> {
        let drained = match self.wgc.as_mut() {
            Some(wgc) => wgc.drain_latest(),
            None => anyhow::bail!("WGC session missing"),
        };
        let latest = match drained {
            Ok(frame) => frame,
            Err(err) => return Err(err),
        };
        let Some(latest) = latest else {
            return Ok(WgcFrameOutcome::default());
        };
        let desc = latest.desc();
        let mut format_changed = false;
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
                    format_changed = true;
                }
                Err(err) => {
                    log::warn!("Failed to recreate backdrop texture: {err:?}");
                    return Ok(WgcFrameOutcome::default());
                }
            }
        }
        let src_x = (self.capture_phys.left - self.mon_rect.left).max(0) as u32;
        let src_y = (self.capture_phys.top - self.mon_rect.top).max(0) as u32;
        let copy_w = (self.capture_phys.width() as u32).min(desc.Width.saturating_sub(src_x));
        let copy_h = (self.capture_phys.height() as u32).min(desc.Height.saturating_sub(src_y));
        if copy_w == 0 || copy_h == 0 {
            return Ok(WgcFrameOutcome::default());
        }

        let bar_local = PhysRect {
            left: src_x as i32,
            top: src_y as i32,
            right: (src_x + copy_w) as i32,
            bottom: (src_y + copy_h) as i32,
        };
        let (strip_origin_y, strip_h) = bottom_strip_bounds(desc.Height, self.strip_min_height);
        let strip_local = PhysRect {
            left: 0,
            top: strip_origin_y as i32,
            right: desc.Width as i32,
            bottom: (strip_origin_y + strip_h) as i32,
        };
        let plate_local = self.plate_region.map(|r| PhysRect {
            left: (r.left - self.mon_rect.left).max(0),
            top: (r.top - self.mon_rect.top).max(0),
            right: (r.right - self.mon_rect.left).clamp(0, desc.Width as i32),
            bottom: (r.bottom - self.mon_rect.top).clamp(0, desc.Height as i32),
        });

        let dirty = latest.dirty_regions();
        let force_copy = !self.has_frame || format_changed || self.force_next_copy;
        let suppress_echo = self.self_present_echo > 0;
        let suppress_plate_echo = self.plate_present_echo > 0;
        let plate_echo = plate_local.map(|r| (r, suppress_plate_echo));
        let (bar_ext_dirty, saw_glass_bar, saw_plate_bar) = dirty_intersects_excluding_echo(
            dirty,
            bar_local,
            (self.glass_local, suppress_echo),
            plate_echo,
        );
        let (plate_ext_dirty, saw_glass_plate, saw_plate_plate) = match plate_local {
            Some(rect) => dirty_intersects_excluding_echo(
                dirty,
                rect,
                (self.glass_local, suppress_echo),
                plate_echo,
            ),
            None => (false, false, false),
        };
        let saw_glass_echo = saw_glass_bar || saw_glass_plate;
        let saw_plate_echo = saw_plate_bar || saw_plate_plate;
        if saw_glass_echo && self.self_present_echo > 0 {
            self.self_present_echo -= 1;
        }
        if saw_plate_echo && self.plate_present_echo > 0 {
            self.plate_present_echo -= 1;
        }
        let bar_dirty = force_copy || bar_ext_dirty;
        let plate_dirty =
            plate_local.is_some() && (force_copy || self.plate_tex.is_none() || plate_ext_dirty);
        let strip_needs_full = force_copy
            || self.strip_cache_tex.is_none()
            || self.strip_cache_stale
            || self.strip_cache_size != (desc.Width, strip_h)
            || self.strip_cache_origin_y != strip_origin_y
            || self.strip_cache_format != self.tex_format;
        let strip_dirty_rect = if strip_needs_full {
            None
        } else {
            dirty_bounds_excluding_echo(
                dirty,
                strip_local,
                (self.glass_local, suppress_echo),
                plate_echo,
            )
        };

        let mut bar_pixels_changed = false;
        if bar_dirty {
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
            self.force_next_copy = false;
            bar_pixels_changed = if force_copy {
                self.change_probe.reset();
                true
            } else {
                self.change_probe.observe(
                    &self.device,
                    &self.context,
                    &self.backdrop_sharp,
                    copy_w,
                    copy_h,
                    self.tex_format,
                )
            };
            if log::log_enabled!(log::Level::Debug)
                && self.last_dirty_log.elapsed() >= Duration::from_millis(500)
            {
                self.last_dirty_log = Instant::now();
                let rects_desc = match dirty {
                    None => "none(full-frame)".to_string(),
                    Some(rects) => {
                        let hits: Vec<String> = rects
                            .iter()
                            .filter(|r| {
                                r.left < bar_local.right
                                    && r.right > bar_local.left
                                    && r.top < bar_local.bottom
                                    && r.bottom > bar_local.top
                            })
                            .take(4)
                            .map(|r| format!("({},{})-({},{})", r.left, r.top, r.right, r.bottom))
                            .collect();
                        format!("[{}] (total={})", hits.join(", "), rects.len())
                    }
                };
                log::debug!(
                    "[wgc-dirty] force={force_copy} bar_changed={bar_pixels_changed} echo_seen={saw_glass_echo} rects={rects_desc}"
                );
            }
        }
        if strip_needs_full {
            self.cache_monitor_frame(latest.texture(), desc.Width, desc.Height);
        } else if let Some(dirty_rect) = strip_dirty_rect {
            self.cache_monitor_strip_rect(latest.texture(), dirty_rect);
        }
        if plate_dirty {
            self.copy_plate(latest.texture(), desc.Width, desc.Height);
        }
        if bar_dirty || plate_dirty {
            if let Some(stamp) = latest.system_relative_ticks() {
                super::latency::observe_frame(stamp);
            }
        }
        // Release the WGC frame immediately after GPU copy queueing (before blur & Present)
        // so both pool buffers stay free for DWM and never stall another app's GPU startup.
        drop(latest);
        Ok(WgcFrameOutcome {
            bar_updated: bar_dirty,
            plate_updated: plate_dirty,
            bar_pixels_changed,
        })
    }

    fn fallback_to_dda(&mut self, reason: &str) -> CaptureUpdate {
        log::warn!("capture backend=dda fallback={reason}");
        self.use_wgc = false;
        self.wgc = None;
        super::control::set_wgc_active(false);
        crate::win32::set_bar_capture_exclusion(true);
        self.duplication = try_duplicate(&self.output1, &self.device);
        self.last_reinit_attempt = Some(Instant::now());
        CaptureUpdate {
            has_frame: self.has_frame,
            bar_updated: false,
            plate_updated: false,
            available: self.duplication.is_some(),
            bar_pixels_changed: false,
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
                    bar_updated: false,
                    plate_updated: false,
                    available: false,
                    bar_pixels_changed: false,
                };
            }
        }

        let Some(dupl) = self.duplication.as_ref() else {
            return CaptureUpdate {
                has_frame: self.has_frame,
                bar_updated: false,
                plate_updated: false,
                available: false,
                bar_pixels_changed: false,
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
                                                bar_pixels_changed: false,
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
            plate_updated: updated && self.plate_region.is_some(),
            available: self.duplication.is_some(),
            bar_pixels_changed: updated,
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

/// Returns `(intersects_target, saw_glass_echo, saw_plate_echo)` for a frame's WGC dirty
/// regions. When an echo tuple's flag is true, dirty rects equal to that exact clipped
/// window rect (`glass_hwnd` or `plate_hwnd`, which DWM still reports even when excluded
/// from WGC capture) are ignored so our own `Present()` calls cannot trigger a self-feeding
/// 60fps re-blur/re-present loop.
fn dirty_intersects_excluding_echo(
    dirty: Option<&[PhysRect]>,
    target: PhysRect,
    glass_echo: (PhysRect, bool),
    plate_echo: Option<(PhysRect, bool)>,
) -> (bool, bool, bool) {
    let Some(rects) = dirty else {
        return (true, false, false);
    };
    let mut intersects = false;
    let mut saw_glass = false;
    let mut saw_plate = false;
    for &r in rects {
        if r == glass_echo.0 {
            saw_glass = true;
            if glass_echo.1 {
                continue;
            }
        }
        if let Some((plate_rect, suppress_plate)) = plate_echo {
            if r == plate_rect {
                saw_plate = true;
                if suppress_plate {
                    continue;
                }
            }
        }
        if r.left < target.right
            && r.right > target.left
            && r.top < target.bottom
            && r.bottom > target.top
        {
            intersects = true;
        }
    }
    (intersects, saw_glass, saw_plate)
}

/// Returns the clamped bounding rectangle of all WGC dirty regions intersecting `target`
/// (excluding armed `glass_echo` / `plate_echo` rects), or `None` when nothing in `target`
/// changed. Used to keep `strip_cache_tex` pixel-exact with a single minimal GPU sub-copy.
fn dirty_bounds_excluding_echo(
    dirty: Option<&[PhysRect]>,
    target: PhysRect,
    glass_echo: (PhysRect, bool),
    plate_echo: Option<(PhysRect, bool)>,
) -> Option<PhysRect> {
    if target.width() <= 0 || target.height() <= 0 {
        return None;
    }
    let Some(rects) = dirty else {
        return Some(target);
    };
    let mut bounds: Option<PhysRect> = None;
    for &r in rects {
        if glass_echo.1 && r == glass_echo.0 {
            continue;
        }
        if let Some((plate_rect, true)) = plate_echo {
            if r == plate_rect {
                continue;
            }
        }
        let left = r.left.max(target.left);
        let top = r.top.max(target.top);
        let right = r.right.min(target.right);
        let bottom = r.bottom.min(target.bottom);
        if left >= right || top >= bottom {
            continue;
        }
        bounds = Some(match bounds {
            None => PhysRect {
                left,
                top,
                right,
                bottom,
            },
            Some(acc) => PhysRect {
                left: acc.left.min(left),
                top: acc.top.min(top),
                right: acc.right.max(right),
                bottom: acc.bottom.max(bottom),
            },
        });
    }
    bounds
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
            self.strip_cache_stale = false;
        }
    }

    /// Incrementally updates only the dirty sub-rectangle inside the already-allocated
    /// `strip_cache_tex`, keeping dismissed toasts and minimized windows from leaving
    /// ghost pixels even while the pointer is away from the taskbar.
    fn cache_monitor_strip_rect(&mut self, src: &ID3D11Texture2D, dirty_rect: PhysRect) {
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
    fn bottom_strip_bounds_caps_4k_cache_and_clamps_small_displays() {
        assert_eq!(bottom_strip_bounds(2160, DEFAULT_MENU_STRIP_HEIGHT), (720, 1440));
        assert_eq!(bottom_strip_bounds(1080, DEFAULT_MENU_STRIP_HEIGHT), (0, 1080));
        assert_eq!(bottom_strip_bounds(600, DEFAULT_MENU_STRIP_HEIGHT), (0, 600));
        assert_eq!(bottom_strip_bounds(2160, 1600), (560, 1600));
    }

    #[test]
    fn dirty_intersects_filters_self_echo_without_dropping_external_or_fullscreen_updates() {
        let bar = PhysRect {
            left: 0,
            top: 1968,
            right: 3840,
            bottom: 2160,
        };
        let glass_echo = PhysRect {
            left: 0,
            top: 2022,
            right: 3840,
            bottom: 2160,
        };
        let top_window = [PhysRect {
            left: 100,
            top: 50,
            right: 1920,
            bottom: 1200,
        }];
        let touching_bar = [PhysRect {
            left: 500,
            top: 2039,
            right: 900,
            bottom: 2100,
        }];
        let fullscreen_wallpaper = [PhysRect {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2160,
        }];

        let plate_echo = PhysRect {
            left: 1200,
            top: 1500,
            right: 1620,
            bottom: 2040,
        };

        assert_eq!(
            dirty_intersects_excluding_echo(Some(&top_window), bar, (glass_echo, true), None),
            (false, false, false)
        );
        assert_eq!(
            dirty_intersects_excluding_echo(Some(&touching_bar), bar, (glass_echo, true), None),
            (true, false, false)
        );
        assert_eq!(
            dirty_intersects_excluding_echo(None, bar, (glass_echo, true), None),
            (true, false, false)
        );
        // Pure self-echo from `glass_hwnd.Present()` is suppressed while echo budget > 0.
        assert_eq!(
            dirty_intersects_excluding_echo(Some(&[glass_echo]), bar, (glass_echo, true), None),
            (false, true, false)
        );
        // Once echo budget is exhausted, even an identical rect passes through.
        assert_eq!(
            dirty_intersects_excluding_echo(Some(&[glass_echo]), bar, (glass_echo, false), None),
            (true, true, false)
        );
        // Pure self-echo from `plate_hwnd.Present()` (overlapping bar shadow) is suppressed
        // for both `bar` and `plate` while `plate_present_echo > 0`.
        assert_eq!(
            dirty_intersects_excluding_echo(
                Some(&[plate_echo]),
                bar,
                (glass_echo, true),
                Some((plate_echo, true))
            ),
            (false, false, true)
        );
        assert_eq!(
            dirty_intersects_excluding_echo(
                Some(&[plate_echo]),
                plate_echo,
                (glass_echo, true),
                Some((plate_echo, true))
            ),
            (false, false, true)
        );
        // Once plate echo budget is exhausted, an identical rect passes through.
        assert_eq!(
            dirty_intersects_excluding_echo(
                Some(&[plate_echo]),
                plate_echo,
                (glass_echo, true),
                Some((plate_echo, false))
            ),
            (true, false, true)
        );
        // Mixed frame (self-echo + external window) still renders.
        assert_eq!(
            dirty_intersects_excluding_echo(
                Some(&[glass_echo, plate_echo, touching_bar[0]]),
                bar,
                (glass_echo, true),
                Some((plate_echo, true))
            ),
            (true, true, true)
        );
        // Fullscreen live wallpaper never matches `glass_echo` and always renders.
        assert_eq!(
            dirty_intersects_excluding_echo(
                Some(&fullscreen_wallpaper),
                bar,
                (glass_echo, true),
                Some((plate_echo, true))
            ),
            (true, false, false)
        );
    }

    #[test]
    fn dirty_bounds_clamps_toast_and_window_updates_while_ignoring_self_echo() {
        let strip = PhysRect {
            left: 0,
            top: 720,
            right: 3840,
            bottom: 2160,
        };
        let glass_echo = PhysRect {
            left: 0,
            top: 2022,
            right: 3840,
            bottom: 2160,
        };
        let plate_echo = PhysRect {
            left: 1200,
            top: 1500,
            right: 1620,
            bottom: 2040,
        };
        // Full-frame dirty (None) yields the entire strip.
        assert_eq!(
            dirty_bounds_excluding_echo(None, strip, (glass_echo, true), Some((plate_echo, true))),
            Some(strip)
        );
        // Updates entirely above the strip yield None.
        let top_only = [PhysRect {
            left: 100,
            top: 40,
            right: 1200,
            bottom: 600,
        }];
        assert_eq!(
            dirty_bounds_excluding_echo(
                Some(&top_only),
                strip,
                (glass_echo, true),
                Some((plate_echo, true))
            ),
            None
        );
        // Pure glass + plate self-echoes are ignored while armed.
        assert_eq!(
            dirty_bounds_excluding_echo(
                Some(&[glass_echo, plate_echo]),
                strip,
                (glass_echo, true),
                Some((plate_echo, true))
            ),
            None
        );
        // Bottom-right toast notification disappearing yields its exact clamped box.
        let toast = PhysRect {
            left: 3420,
            top: 1720,
            right: 3820,
            bottom: 1960,
        };
        assert_eq!(
            dirty_bounds_excluding_echo(
                Some(&[glass_echo, plate_echo, toast]),
                strip,
                (glass_echo, true),
                Some((plate_echo, true))
            ),
            Some(toast)
        );
        // Tall window crossing strip top clamps cleanly and unions with another dirty rect.
        let tall_win = PhysRect {
            left: 200,
            top: 100,
            right: 1600,
            bottom: 1500,
        };
        assert_eq!(
            dirty_bounds_excluding_echo(
                Some(&[tall_win, toast]),
                strip,
                (glass_echo, true),
                Some((plate_echo, true))
            ),
            Some(PhysRect {
                left: 200,
                top: 720,
                right: 3820,
                bottom: 1960,
            })
        );
    }
}

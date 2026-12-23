//! Desktop capture for the glass renderer.
//!
//! DesktopCapture is the only capture type the renderer calls. Windows Graphics
//! Capture is the primary backend. Desktop Duplication is the fallback, including
//! when SHAN_GUI_CAPTURE=dda is set. The renderer does not choose a backend.

mod dda;
mod dirty;
mod strip_cache;
mod wgc;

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
            DXGI_OUTDUPL_FRAME_INFO, IDXGIOutput, IDXGIOutput1, IDXGIOutputDuplication,
            IDXGIResource,
        },
    },
    core::Interface,
};

use crate::layout::PhysRect;

use dda::{FrameReleaseGuard, dda_forced, try_duplicate};
use dirty::{bottom_strip_bounds, dirty_bounds_excluding_echo, dirty_intersects_excluding_echo};
use strip_cache::DEFAULT_MENU_STRIP_HEIGHT;

#[derive(Clone, Copy, Debug)]
pub struct CaptureUpdate {
    pub has_frame: bool,
    /// True when the bar backdrop region updated and the taskbar needs a redraw.
    pub bar_updated: bool,
    /// True when the active menu/preview plate region updated and the plate needs a re-blur.
    pub plate_updated: bool,
    pub available: bool,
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
}

impl WgcFrameOutcome {
    fn any_updated(self) -> bool {
        self.bar_updated || self.plate_updated
    }
}


#[derive(Default)]
struct PlateCaptureSlot {
    region: Option<PhysRect>,
    cap_rect: Option<PhysRect>,
    tex: Option<ID3D11Texture2D>,
    srv: Option<ID3D11ShaderResourceView>,
    size: (u32, u32),
}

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
    wgc: Option<wgc::WgcSession>,
    /// How long WGC waits for a frame when none is queued. The glass loop
    /// shortens this while a popup fade is running so the clock can redraw.
    idle_wait_ms: u32,
    plate_slots: [PlateCaptureSlot; 2],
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
    /// Monitor-local clipped bounds of `ui_hwnd` (including the top overflow band for Dock
    /// icon magnification) so GPUI repaints on `ui_hwnd` cannot self-trigger bar/plate blurs.
    ui_local: PhysRect,
    /// Pending self-echo budget incremented whenever `glass_hwnd` presents a frame.
    self_present_echo: u8,
    /// Pending self-echo budget fed from `bridge::take_ui_present_echo()` on GPUI repaints.
    ui_present_echo: u8,
    /// Pending self-echo budget incremented whenever `GlassPlate` presents a frame, so
    /// DWM's dirty-rect echo for the excluded plate window cannot self-trigger bar/plate
    /// re-blurs on a static desktop.
    plate_present_echo: u8,
    /// Forces the next WGC frame to copy the bar/strip/plate regions unconditionally,
    /// ignoring per-frame `DirtyRegions()`, so resuming after `Asleep`, `Yield`, or a
    /// session unlock can never keep a stale pre-pause backdrop.
    force_next_copy: bool,
    last_dirty_log: Instant,
}

impl DesktopCapture {
    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        output: IDXGIOutput,
        glass_phys: PhysRect,
        ui_phys: PhysRect,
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
        let ui_local = PhysRect {
            left: (ui_phys.left - mon_rect.left).clamp(0, mon_w),
            top: (ui_phys.top - mon_rect.top).clamp(0, mon_h),
            right: (ui_phys.right - mon_rect.left).clamp(0, mon_w),
            bottom: (ui_phys.bottom - mon_rect.top).clamp(0, mon_h),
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
            crate::bar_windows::set_bar_capture_exclusion(true);
            (false, None, try_duplicate(&output1, &device))
        } else {
            match wgc::WgcSession::start(&device, mon_rect) {
                Ok(session) => {
                    crate::bar_windows::set_bar_capture_exclusion(false);
                    log::info!("capture backend=wgc");
                    (true, Some(session), None)
                }
                Err(err) => {
                    log::warn!("capture backend=dda fallback={err:#}");
                    crate::bar_windows::set_bar_capture_exclusion(true);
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
            plate_slots: [PlateCaptureSlot::default(), PlateCaptureSlot::default()],
            strip_cache_tex: None,
            strip_cache_origin_y: 0,
            strip_cache_size: (0, 0),
            strip_cache_format: tex_format,
            strip_min_height: DEFAULT_MENU_STRIP_HEIGHT,
            strip_cache_stale: true,
            glass_local,
            ui_local,
            self_present_echo: 0,
            ui_present_echo: 0,
            plate_present_echo: 0,
            force_next_copy: true,
            last_dirty_log: Instant::now() - Duration::from_secs(1),
        })
    }

    pub fn is_wgc(&self) -> bool {
        self.use_wgc
    }

    pub fn has_frame(&self) -> bool {
        self.has_frame
    }

    pub fn set_idle_wait(&mut self, wait_ms: u32) {
        self.idle_wait_ms = wait_ms.max(1);
    }

    /// Screen rect to copy out of the same display frame. `None` stops the extra copy.
    /// Immediately populates `plate_tex` from the bottom strip cache when fresh so opening
    /// a menu on a completely static desktop never stalls and never pins a 4K WGC buffer.
    /// When the strip cache is marked stale, clears `plate_tex` so the menu waits for a
    /// fresh live WGC frame instead of flashing stale black or ghost-notification pixels.

    pub fn refresh_popup_exclusion(&mut self) {
        if self.use_wgc {
            if let Some(wgc) = self.wgc.as_mut() {
                if let Err(err) = wgc.refresh_exclusion() {
                    log::warn!("WGC exclusion refresh failed: {err:#}");
                }
            }
            return;
        }
        crate::bar_windows::set_bar_capture_exclusion(true);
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
        self.strip_cache_tex = None;
        self.strip_cache_size = (0, 0);
        if self.use_wgc {
            if let Some(wgc) = self.wgc.as_mut() {
                wgc.pause();
            }
            self.self_present_echo = 0;
            self.plate_present_echo = 0;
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

    /// Pauses the WGC session and frees its 4K DWM frame pool and invalidated menu strip cache
    /// while keeping the last captured `backdrop_sharp` intact so the bar continues rendering
    /// real Liquid Glass refraction across lock/unlock with zero capture overhead.
    pub fn pause_keep_backdrop(&mut self, flush_and_trim: impl FnOnce()) {
        if !self.use_wgc {
            return;
        }
        if let Some(wgc) = self.wgc.as_mut() {
            wgc.pause();
        }
        self.strip_cache_stale = true;
        self.strip_cache_tex = None;
        self.strip_cache_size = (0, 0);
        self.self_present_echo = 0;
        self.ui_present_echo = 0;
        self.plate_present_echo = 0;
        self.force_next_copy = true;
        flush_and_trim();
    }

    /// Resumes a paused WGC session when returning to `Live`.
    pub fn resume_wgc(&mut self) -> bool {
        if !self.use_wgc {
            return false;
        }
        self.self_present_echo = 0;
        self.ui_present_echo = 0;
        self.plate_present_echo = 0;
        self.force_next_copy = true;
        let ok = self.ensure_wgc_running();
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
        self.ui_present_echo = 0;
        self.plate_present_echo = 0;
        self.force_next_copy = true;
        self.strip_cache_stale = true;
        let ok = self.ensure_wgc_running();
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

    /// Pull a newer WGC frame without waiting. Returns `(bar_updated, plate_updated)`.
    pub fn refresh_latest(&mut self) -> (bool, bool) {
        if !self.use_wgc {
            return (false, false);
        }
        self.take_wgc_frame()
            .map(|o| (o.bar_updated, o.plate_updated))
            .unwrap_or((false, false))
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
        let plate_local = self.active_plate_union().map(|r| PhysRect {
            left: (r.left - self.mon_rect.left).max(0),
            top: (r.top - self.mon_rect.top).max(0),
            right: (r.right - self.mon_rect.left).clamp(0, desc.Width as i32),
            bottom: (r.bottom - self.mon_rect.top).clamp(0, desc.Height as i32),
        });

        let dirty = latest.dirty_regions();
        let force_copy = !self.has_frame || format_changed || self.force_next_copy;
        let new_ui_echo = super::bridge::take_ui_present_echo();
        if new_ui_echo > 0 {
            self.ui_present_echo = self.ui_present_echo.saturating_add(new_ui_echo).min(4);
        }
        let suppress_echo = self.self_present_echo > 0;
        let suppress_ui_echo = self.ui_present_echo > 0;
        let suppress_plate_echo = self.plate_present_echo > 0;
        let plate_echo = plate_local.map(|r| (r, suppress_plate_echo));
        let (bar_ext_dirty, saw_glass_bar, saw_ui_bar, saw_plate_bar) =
            dirty_intersects_excluding_echo(
                dirty,
                bar_local,
                (self.glass_local, suppress_echo),
                (self.ui_local, suppress_ui_echo),
                plate_echo,
            );
        let (plate_ext_dirty, saw_glass_plate, saw_ui_plate, saw_plate_plate) = match plate_local {
            Some(rect) => dirty_intersects_excluding_echo(
                dirty,
                rect,
                (self.glass_local, suppress_echo),
                (self.ui_local, suppress_ui_echo),
                plate_echo,
            ),
            None => (false, false, false, false),
        };
        let saw_glass_echo = saw_glass_bar || saw_glass_plate;
        let saw_ui_echo = saw_ui_bar || saw_ui_plate;
        let saw_plate_echo = saw_plate_bar || saw_plate_plate;
        if saw_glass_echo && self.self_present_echo > 0 {
            self.self_present_echo -= 1;
        }
        if saw_ui_echo && self.ui_present_echo > 0 {
            self.ui_present_echo -= 1;
        }
        if saw_plate_echo && self.plate_present_echo > 0 {
            self.plate_present_echo -= 1;
        }
        let bar_dirty = force_copy || bar_ext_dirty;
        let plate_dirty = plate_local.is_some()
            && (force_copy || self.any_plate_missing_tex() || plate_ext_dirty);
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
                (self.ui_local, suppress_ui_echo),
                plate_echo,
            )
        };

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
                    "[wgc-dirty] force={force_copy} echo_seen={saw_glass_echo} rects={rects_desc}"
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
        })
    }

}

pub(super) fn create_backdrop_texture(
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


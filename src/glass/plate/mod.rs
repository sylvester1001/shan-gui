//! A second composition swap chain on the bar's D3D device.
//!
//! The plate window is pre-created hidden before WGC starts capture so it sits
//! in the initial SetWindowExclusionList and never feeds back into its own blur.
//! The menu UI (hover pill, separators, and crisp text) is composited directly on
//! top of the glass in this same swap chain so text and glass fade atomically with
//! zero capture feedback.

mod logic;
mod motion;
mod overlay;
mod surface;

use std::time::{Duration, Instant};

use anyhow::Result;
use windows::Win32::{
    Foundation::{DXGI_STATUS_OCCLUDED, HWND},
    Graphics::{
        Direct3D11::{ID3D11Buffer, ID3D11ShaderResourceView, ID3D11Texture2D},
        DirectComposition::{IDCompositionTarget, IDCompositionVisual},
        Dwm::DwmFlush,
        Dxgi::{Common::DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_PRESENT, IDXGIFactory2},
    },
};

use crate::{
    diag,
    glass::{
        blur::DualKawaseBlur,
        bridge,
        capture::DesktopCapture,
        d3d::{D3DGlassRenderer, GlassParamsCb, PresentStatus},
    },
    layout::PhysRect,
};
#[cfg(test)]
use crate::glass::{bridge::PlateRequest, shaders};

use logic::{PlateLogic, PresentOutcome};
#[cfg(test)]
use logic::PlatePhase;
use motion::{AnimTelemetry, HoverGlowAnim, MotionMode};
use overlay::OverlayPipeline;
#[cfg(test)]
use overlay::OVERLAY_HLSL;
use surface::{PlateSwapChain, apply_menu_material, create_plate_window};
#[cfg(test)]
use surface::{grow_backing_size, should_ping_pong_swap_chain};

/// Delay after a menu/preview plate completely conceals before reclaiming its standby
/// swap chain and shrinking its active swap chain and blur targets back to `16x16`.
/// Rapid back-to-back menu switches stay zero-allocation while idle memory returns to baseline.
const PLATE_IDLE_RECLAIM_DELAY: Duration = Duration::from_secs(10);
const PLATE_IDLE_BACKING_PX: u32 = 16;

fn should_reclaim_idle_buffers(
    visible: bool,
    pending_clear: bool,
    idle_since: Option<Instant>,
    now: Instant,
) -> bool {
    !visible
        && !pending_clear
        && idle_since.is_some_and(|since| now.saturating_duration_since(since) >= PLATE_IDLE_RECLAIM_DELAY)
}

pub struct GlassPlate {
    slot: bridge::PlateSlot,
    logic: PlateLogic,
    hover_glow: HoverGlowAnim,
    telemetry: AnimTelemetry,
    hwnd: Option<HWND>,
    dxgi_factory: Option<IDXGIFactory2>,
    /// Ping-pong pair of grow-only DirectComposition swap chains (slot 1 allocated lazily
    /// on the first geometry switch after a present).
    swap_chains: [Option<PlateSwapChain>; 2],
    active_swap_chain: usize,
    pending_visual_bind: bool,
    cb: Option<ID3D11Buffer>,
    _comp_target: Option<IDCompositionTarget>,
    _comp_visual: Option<IDCompositionVisual>,
    needs_comp_commit: bool,
    pending_window_rect: Option<(PhysRect, isize)>,
    current_window_rect: Option<PhysRect>,
    /// Active plate render/clip dimensions for the current popup.
    size: (u32, u32),
    overlay_pipeline: Option<OverlayPipeline>,
    overlay_tex: Option<ID3D11Texture2D>,
    overlay_srv: Option<ID3D11ShaderResourceView>,
    overlay_size: (u32, u32),
    prev_overlay_tex: Option<ID3D11Texture2D>,
    prev_overlay_srv: Option<ID3D11ShaderResourceView>,
    prev_overlay_size: (u32, u32),
    logged_present_gen: u64,
    logged_no_src_gen: u64,
    presents_in_gen: u32,
    blur: Option<DualKawaseBlur>,
    blur_dirty: bool,
    last_blur_radius: f32,
    idle_since: Option<Instant>,
}

impl GlassPlate {
    pub fn new() -> Self {
        Self::new_for_slot(bridge::PlateSlot::Primary)
    }

    pub fn new_sub() -> Self {
        Self::new_for_slot(bridge::PlateSlot::Secondary)
    }

    fn new_for_slot(slot: bridge::PlateSlot) -> Self {
        Self {
            slot,
            logic: PlateLogic::new(),
            hover_glow: HoverGlowAnim::new(),
            telemetry: AnimTelemetry::new(),
            hwnd: None,
            dxgi_factory: None,
            swap_chains: [None, None],
            active_swap_chain: 0,
            pending_visual_bind: false,
            cb: None,
            _comp_target: None,
            _comp_visual: None,
            needs_comp_commit: false,
            pending_window_rect: None,
            current_window_rect: None,
            size: (0, 0),
            overlay_pipeline: None,
            overlay_tex: None,
            overlay_srv: None,
            overlay_size: (0, 0),
            prev_overlay_tex: None,
            prev_overlay_srv: None,
            prev_overlay_size: (0, 0),
            logged_present_gen: 0,
            logged_no_src_gen: 0,
            presents_in_gen: 0,
            blur: None,
            blur_dirty: true,
            last_blur_radius: -1.0,
            idle_since: None,
        }
    }

    pub fn precreate(&mut self, renderer: &D3DGlassRenderer) -> Result<()> {
        if self.hwnd.is_some() {
            return Ok(());
        }
        let init_rect = PhysRect {
            left: 0,
            top: 0,
            right: 16,
            bottom: 16,
        };
        let hwnd = create_plate_window(init_rect)?;
        self.hwnd = Some(hwnd);
        self.rebuild_active_swapchain(renderer, hwnd, 16, 16, true)?;
        self.size = (16, 16);
        // Pre-compile both the menu overlay shader and blur shader at startup so the
        // very first right-click never blocks on FXC `D3DCompile`.
        if self.overlay_pipeline.is_none() {
            match OverlayPipeline::new(&renderer.device) {
                Ok(pipe) => self.overlay_pipeline = Some(pipe),
                Err(err) => log::warn!("precreate menu overlay pipeline failed: {err:#}"),
            }
        }
        if self.blur.is_none() {
            match DualKawaseBlur::new(
                renderer.device.clone(),
                renderer.context.clone(),
                16,
                16,
                DXGI_FORMAT_B8G8R8A8_UNORM,
            ) {
                Ok(blur) => self.blur = Some(blur),
                Err(err) => log::warn!("precreate menu blur pipeline failed: {err:#}"),
            }
        }
        unsafe {
            let _ = DwmFlush();
        }
        crate::bar_windows::register_bar_hwnd(hwnd.0 as isize);
        Ok(())
    }

    /// True while any visual popup animation is running (`LiquidOpen`, `LiquidMorph`,
    /// `LiquidClose`, preview fade, or flowing hover glow). Excludes `PendingClear`.
    pub fn is_animating(&self) -> bool {
        self.logic.motion.is_moving()
            || self.logic.clock.running()
            || (self.logic.visible() && self.hover_glow.is_active())
    }

    pub fn is_fading(&self) -> bool {
        self.logic.is_fading() || (self.logic.visible() && self.hover_glow.is_active())
    }

    fn has_draw_surface(&self) -> bool {
        self.visible()
            && self.active_chain().is_some()
            && self.cb.is_some()
            && self.logic.phase.request().is_some()
    }

    /// Single source of truth for whether `draw()` has all GPU and backdrop prerequisites
    /// needed to present a frame. Shared by `can_pace_vsync()` and `draw()`.
    fn ready_to_draw(&self, capture: &DesktopCapture) -> bool {
        self.has_draw_surface() && capture.plate_sources_for(self.slot).is_some()
    }

    /// True when the plate is actively animating and ready to present with `Present(1, 0)`
    /// so it can serve as the glass loop's single hardware VSync clock.
    pub fn can_pace_vsync(&self, capture: &DesktopCapture) -> bool {
        self.is_animating() && self.ready_to_draw(capture)
    }

    /// True when the plate has pending visual updates (animation, hover overlay, or fade)
    /// and already has all GPU + backdrop prerequisites to draw immediately without waiting
    /// for another desktop capture frame.
    pub fn has_ready_render(&self, capture: &DesktopCapture) -> bool {
        (self.is_fading() || self.needs_redraw()) && self.ready_to_draw(capture)
    }

    pub fn has_waitable_object(&self) -> bool {
        self.active_chain().is_some_and(PlateSwapChain::has_waitable)
    }

    pub fn visible(&self) -> bool {
        self.logic.visible()
    }

    pub fn needs_redraw(&self) -> bool {
        self.logic.needs_redraw() || (self.logic.visible() && self.hover_glow.is_active())
    }

    /// Apply a new open/close from the menu thread; active spring motion steps right
    /// inside `draw()` (after any bar VSync wait) so frames never render stale `dt`.
    pub fn begin_frame(&mut self, renderer: &D3DGlassRenderer, capture: &mut DesktopCapture) {
        let snap = bridge::snapshot_for(self.slot);
        if snap.generation != self.logic.seen_generation
            || snap.closing
            || self.logic.phase.is_closing()
        {
            // Advance live motion before state transitions so interruptions or closes
            // capture the exact current liquid box and reach `should_conceal()` promptly.
            self.logic.step_motion();
        }
        if snap.generation != self.logic.seen_generation {
            self.logic.seen_generation = snap.generation;
            self.hover_glow.reset();
            if snap.closing {
                self.logic.start_close();
                if self.logic.motion.mode == MotionMode::LiquidClose {
                    self.telemetry.start(MotionMode::LiquidClose);
                }
            } else if let Some(request) = snap.show {
                self.idle_since = None;
                let was_new = self.hwnd.is_none();
                let plan = self.logic.start_open(request);
                self.telemetry.start(self.logic.motion.mode);
                if plan.keep_prev_overlay {
                    // Move (never alias) the prior overlay texture so uploading the new menu
                    // bitmap cannot overwrite the fading-out previous menu even when sizes match.
                    self.prev_overlay_tex = self.overlay_tex.take();
                    self.prev_overlay_srv = self.overlay_srv.take();
                    self.prev_overlay_size = self.overlay_size;
                    self.overlay_size = (0, 0);
                } else {
                    self.clear_prev_overlay();
                }

                if let Err(err) = self.ensure(renderer, plan.canvas_plate, request.content_hwnd) {
                    diag::trace("plate", || {
                        format!("gen={} ensure failed: {err:#}", snap.generation)
                    });
                    log::warn!("glass menu plate failed: {err:#}");
                    self.logic.fail_open();
                    self.telemetry.finish();
                    self.clear_prev_overlay();
                    capture.set_plate_region_for(self.slot, None);
                } else {
                    if was_new {
                        if let Some(hwnd) = self.hwnd {
                            crate::bar_windows::register_bar_hwnd(hwnd.0 as isize);
                        }
                        capture.refresh_popup_exclusion();
                    }
                    capture.set_plate_region_for(self.slot, Some(plan.canvas_plate));
                    self.blur_dirty = true;
                    self.presents_in_gen = 0;
                    diag::trace("plate", || {
                        format!(
                            "open gen={} mode={:?} canvas=({},{},{},{}) has_src={}",
                            snap.generation,
                            self.logic.motion.mode,
                            plan.canvas_plate.left,
                            plan.canvas_plate.top,
                            plan.canvas_plate.right,
                            plan.canvas_plate.bottom,
                            capture.plate_sources_for(self.slot).is_some()
                        )
                    });
                }
            }
        } else if snap.closing {
            let was_closing = self.logic.phase.is_closing();
            self.logic.start_close();
            if !was_closing && self.logic.motion.mode == MotionMode::LiquidClose {
                self.telemetry.start(MotionMode::LiquidClose);
            }
        }

        // Release the temporary previous-menu texture as soon as a morph settles.
        if !self.logic.motion.is_moving() {
            self.telemetry.finish();
            if self.prev_overlay_tex.is_some() {
                self.clear_prev_overlay();
            }
        }

        self.hover_glow.step(if snap.closing { None } else { snap.hover_glow });

        if snap.overlay_revision != self.logic.seen_overlay_rev
            || (self.logic.phase.request().is_some() && self.overlay_tex.is_none())
        {
            if let Some(upload) = bridge::take_overlay_upload_for(
                self.slot,
                self.overlay_tex.is_none(),
                self.overlay_size,
            ) {
                self.logic.seen_overlay_rev = upload.revision();
                if let Err(err) = self.upload_overlay(renderer, &upload) {
                    diag::trace("plate", || format!("overlay upload failed: {err:#}"));
                    log::warn!("menu overlay upload failed: {err:#}");
                } else {
                    self.logic.overlay_dirty = true;
                }
            }
        }

        bridge::set_opacity_for(
            self.slot,
            self.logic.seen_generation,
            self.logic.current_content_opacity(),
        );
        if self.logic.should_conceal() {
            self.conceal(renderer, capture);
        } else if self.logic.phase.is_pending_clear() {
            let busy = self.clear_nonblocking(renderer, renderer.frame_wait_timeout_ms())
                == PresentOutcome::Busy;
            self.logic.finish_pending_clear(busy);
            if !busy {
                self.idle_since = Some(Instant::now());
                renderer.flush_unbound();
            }
        } else if should_reclaim_idle_buffers(
            self.visible(),
            self.logic.phase.is_pending_clear(),
            self.idle_since,
            Instant::now(),
        ) {
            self.reclaim_idle_buffers(renderer);
        }
    }

    /// Reclaims idle GPU memory after a popup has been concealed for `PLATE_IDLE_RECLAIM_DELAY`:
    /// drops the standby ping-pong swap chain and shrinks the bound swap chain and blur chain
    /// back to `16x16` while keeping the pre-created HWND, DComp target/visual, WGC exclusion,
    /// and compiled shaders intact.
    fn reclaim_idle_buffers(&mut self, renderer: &D3DGlassRenderer) {
        self.idle_since = None;
        let standby = self.active_swap_chain ^ 1;
        let mut reclaimed = self.swap_chains[standby].take().is_some();

        let active_oversized = self.active_chain().is_some_and(|chain| {
            chain.backing_size.0 > PLATE_IDLE_BACKING_PX
                || chain.backing_size.1 > PLATE_IDLE_BACKING_PX
        });
        if active_oversized {
            if let Some(hwnd) = self.hwnd {
                self.pending_visual_bind = false;
                if let Err(err) = self.rebuild_active_swapchain(
                    renderer,
                    hwnd,
                    PLATE_IDLE_BACKING_PX,
                    PLATE_IDLE_BACKING_PX,
                    true,
                ) {
                    log::warn!("idle shrink menu plate swap chain failed: {err:#}");
                } else {
                    self.size = (PLATE_IDLE_BACKING_PX, PLATE_IDLE_BACKING_PX);
                    reclaimed = true;
                }
            }
        }

        if let Some(blur) = self.blur.as_mut() {
            if !blur.matches(PLATE_IDLE_BACKING_PX, PLATE_IDLE_BACKING_PX) {
                if let Err(err) = blur.resize(
                    PLATE_IDLE_BACKING_PX,
                    PLATE_IDLE_BACKING_PX,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                ) {
                    log::warn!("idle shrink menu plate blur failed: {err:#}");
                } else {
                    self.blur_dirty = true;
                    reclaimed = true;
                }
            }
        }

        if reclaimed {
            renderer.flush_unbound();
            diag::trace("plate", || format!("reclaimed idle buffers slot={:?}", self.slot));
        }
    }

    /// Clear the plate to fully transparent without `SW_HIDE` or `1x1` shrink so
    /// DWM keeps both WGC exclusion and DirectComposition active across idle periods.
    pub fn conceal(&mut self, renderer: &D3DGlassRenderer, capture: &mut DesktopCapture) {
        if self.logic.phase.request().is_none() && self.hwnd.is_none() {
            return;
        }
        let already_clear = self
            .logic
            .phase
            .last_drawn_opacity()
            .is_some_and(|op| op <= 0.001);
        self.hover_glow.reset();
        self.telemetry.finish();
        self.clear_prev_overlay();
        self.clear_overlay();
        bridge::clear_overlay_for(self.slot, self.logic.seen_generation);
        if self.pending_visual_bind {
            // A geometry switch was queued before frame 0 presented; `_comp_visual` is
            // still displaying the previous slot, so clear that bound slot instead.
            self.active_swap_chain ^= 1;
            self.pending_visual_bind = false;
        }
        self.needs_comp_commit = false;
        self.pending_window_rect = None;
        bridge::set_opacity_for(self.slot, self.logic.seen_generation, 0.0);
        capture.set_plate_region_for(self.slot, None);
        let busy = if already_clear {
            false
        } else {
            self.clear_nonblocking(renderer, 0) == PresentOutcome::Busy
        };
        self.logic.finish_conceal(busy);
        self.idle_since = if busy { None } else { Some(Instant::now()) };
        renderer.flush_unbound();
        diag::trace("plate", || {
            format!(
                "concealed gen={} presents={} pending_clear={busy}",
                self.logic.seen_generation, self.presents_in_gen
            )
        });
    }


    pub fn draw(
        &mut self,
        renderer: &D3DGlassRenderer,
        capture: &DesktopCapture,
        base: &GlassParamsCb,
        glass_params: &super::params::GlassParams,
        theme_kind: crate::theme::GlassThemeKind,
        backdrop_updated: bool,
    ) -> Option<PresentStatus> {
        if !self.ready_to_draw(capture) {
            if self.has_draw_surface()
                && capture.plate_sources_for(self.slot).is_none()
                && self.logged_no_src_gen != self.logic.seen_generation
            {
                self.logged_no_src_gen = self.logic.seen_generation;
                diag::trace("plate", || {
                    format!(
                        "gen={} draw skipped: plate_sources=None",
                        self.logic.seen_generation
                    )
                });
            }
            return None;
        }
        let request = self.logic.phase.request()?;
        let (sharp_tex, sharp_srv, cap_rect) = {
            let (tex, srv, cap_rect) = capture.plate_sources_for(self.slot)?;
            (tex.clone(), srv.clone(), cap_rect)
        };
        let (plate_w, plate_h) = self.size;
        let cap_w = cap_rect.width().max(1) as u32;
        let cap_h = cap_rect.height().max(1) as u32;
        if let Some(blur) = self.blur.as_mut() {
            if !blur.matches(cap_w, cap_h) {
                if let Err(err) = blur.resize(cap_w, cap_h, capture.tex_format()) {
                    log::warn!("menu plate blur resize failed: {err:?}");
                    return None;
                }
                self.blur_dirty = true;
            }
        } else {
            match DualKawaseBlur::new(
                renderer.device.clone(),
                renderer.context.clone(),
                cap_w,
                cap_h,
                capture.tex_format(),
            ) {
                Ok(blur) => {
                    self.blur = Some(blur);
                    self.blur_dirty = true;
                }
                Err(err) => {
                    log::warn!("menu plate blur failed: {err:?}");
                    return None;
                }
            }
        }
        let material = glass_params.resolve_menu_material(theme_kind, &request.material);
        let radius = (material.blur_radius * request.scale.max(1.0)).max(1.0);
        if backdrop_updated || (radius - self.last_blur_radius).abs() > 0.05 {
            self.blur_dirty = true;
        }
        // Run DualKawase blur BEFORE acquiring the DXGI VSync slot so all 6 blur passes
        // complete on the GPU during the VBlank wait rather than eating into the tight
        // post-VBlank present window.
        let need_blur_now =
            self.blur_dirty && !(self.logic.phase.is_closing() && !self.logic.motion.is_moving());
        let blur_srv = {
            let Some(blur) = self.blur.as_mut() else {
                return None;
            };
            if need_blur_now {
                if let Err(err) = blur.run(
                    &sharp_tex,
                    &sharp_srv,
                    capture.tex_format(),
                    &renderer.sampler_clamp,
                    &renderer.blend_state,
                    radius,
                ) {
                    log::warn!("menu plate blur pass failed: {err:?}");
                } else {
                    self.blur_dirty = false;
                    self.last_blur_radius = radius;
                }
            }
            blur.output_srv().clone()
        };
        let refresh_sec = renderer.refresh_period_sec();
        // Extreme rapid-sweep guard: if we ping-ponged back onto a standby swap chain that
        // itself presented less than one VBlank ago (3+ distinct popup switches within a
        // single refresh period), wait one VBlank so its detached frame drains before
        // binding it with the new window rect.
        if self.pending_visual_bind
            && self
                .active_chain()
                .is_some_and(|chain| chain.presented_within(refresh_sec))
        {
            renderer.wait_vblank_fallback();
        }
        // Acquire the swap chain's DXGI VSync frame slot BEFORE stepping the spring so
        // every animated frame samples post-VBlank time and paces cleanly at hardware
        // refresh rate (60Hz–240Hz+) with zero desktop-wide `DwmFlush()` stalls.
        let wait_ms = if self.is_animating() {
            renderer.frame_wait_timeout_ms()
        } else {
            renderer.refresh_period_ms()
        };
        if !self.wait_for_frame(wait_ms) {
            self.telemetry.record_busy();
            return None;
        }
        // With `SetMaximumFrameLatency(2)`, waking from idle lets frame 1 pre-fill the
        // second flip-queue slot immediately (~0.5ms after frame 0) for VBlank 2. Advance
        // that pre-fill frame by one hardware refresh period so VBlank 2 displays the next
        // spring pose instead of duplicating frame 0.
        let is_prefill = self.telemetry.has_presented()
            && self.is_animating()
            && self
                .active_chain()
                .is_some_and(|chain| chain.presented_within(refresh_sec * 0.5));
        if is_prefill {
            self.logic.step_motion_with_min_dt(refresh_sec);
        } else {
            self.logic.step_motion();
        }
        let frame = self.logic.motion.eval_frame(&request, self.logic.clock.value());
        let opacity = frame.plate_opacity;
        bridge::set_opacity_for(self.slot, self.logic.seen_generation, frame.content_opacity);
        if opacity <= 0.001 && !self.needs_comp_commit {
            // Balance the acquired waitable semaphore slot with a transparent present so
            // the plate clears cleanly on this VBlank and the semaphore never drifts.
            let mut status = None;
            if let Some(chain) = self.active_chain_mut() {
                unsafe {
                    renderer
                        .context
                        .ClearRenderTargetView(&chain.rtv, &[0.0, 0.0, 0.0, 0.0]);
                    let hr = chain.swap_chain.Present(1, DXGI_PRESENT(0));
                    let _ = renderer._comp_device.Commit();
                    status = Some(if hr == DXGI_STATUS_OCCLUDED {
                        PresentStatus::Occluded
                    } else {
                        PresentStatus::Presented
                    });
                }
                chain.note_presented();
            }
            self.logic.mark_presented(0.0);
            if !self.logic.motion.is_moving() {
                self.telemetry.finish();
            }
            return status;
        }
        let canvas_plate = self.logic.motion.canvas_plate;
        let clip_center_px = [
            frame.cur_box.cx - canvas_plate.left as f32,
            frame.cur_box.cy - canvas_plate.top as f32,
        ];
        let mut params = *base;
        params.opacity = opacity;
        params.win_size = [plate_w as f32, plate_h as f32];
        params.cap_origin = [
            (canvas_plate.left - cap_rect.left) as f32,
            (canvas_plate.top - cap_rect.top) as f32,
        ];
        params.cap_size = [cap_w as f32, cap_h as f32];
        params.has_capture = 1.0;
        params.debug_view = 0;
        params.half_size = [frame.cur_box.hx.max(1.0), frame.cur_box.hy.max(1.0)];
        params.corner_radius = frame
            .cur_box
            .r
            .min(params.half_size[0])
            .min(params.half_size[1])
            .max(1.0);
        params.center_offset = [
            clip_center_px[0] - plate_w as f32 * 0.5,
            clip_center_px[1] - plate_h as f32 * 0.5,
        ];
        params._pad0 = [0.0, 0.0];
        params.dpi_scale = request.scale;
        apply_menu_material(&mut params, &material, request.scale);
        if frame.motion_energy > 0.001 {
            // Subtly thicken the glass shell into a luminous liquid droplet mid-flight,
            // then relax back to the crisp resting material as it settles.
            let e = frame.motion_energy.clamp(0.0, 1.0);
            params.bezel *= 1.0 + 0.35 * e;
            params.thickness *= 1.0 + 0.30 * e;
            params.rim_intensity *= 1.0 + 0.22 * e;
        }
        params.corner_power = request.corner_power.max(2.0);
        if self.pending_window_rect.is_none() {
            self.place_under_menu();
        }
        match self.present(renderer, &sharp_srv, &blur_srv, &params, &frame, clip_center_px) {
            Err(err) => {
                diag::trace("plate", || {
                    format!("gen={} present failed: {err:?}", self.logic.seen_generation)
                });
                log::warn!("menu plate present failed: {err:?}");
                None
            }
            Ok(PresentOutcome::Busy) => {
                // Swap chain busy (`DXGI_ERROR_WAS_STILL_DRAWING`); retry on next tick.
                self.telemetry.record_busy();
                None
            }
            Ok(outcome @ (PresentOutcome::Presented | PresentOutcome::Occluded)) => {
                self.presents_in_gen = self.presents_in_gen.saturating_add(1);
                if let Some(chain) = self.active_chain_mut() {
                    chain.note_presented();
                }
                self.telemetry.record_present(is_prefill);
                if self.logged_present_gen != self.logic.seen_generation {
                    self.logged_present_gen = self.logic.seen_generation;
                    diag::trace("plate", || {
                        format!(
                            "presented gen={} opacity={opacity:.2} size={}x{} overlay={}",
                            self.logic.seen_generation,
                            plate_w,
                            plate_h,
                            self.overlay_srv.is_some()
                        )
                    });
                }
                self.logic.mark_presented(opacity);
                if !self.logic.motion.is_moving() {
                    self.telemetry.finish();
                }
                Some(if outcome == PresentOutcome::Occluded {
                    PresentStatus::Occluded
                } else {
                    PresentStatus::Presented
                })
            }
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_request_at(left: i32, top: i32, w: i32, h: i32, kind: bridge::PopupKind) -> PlateRequest {
        let content = PhysRect {
            left,
            top,
            right: left + w,
            bottom: top + h,
        };
        let pad = 40;
        let plate = PhysRect {
            left: content.left - pad,
            top: content.top - pad,
            right: content.right + pad,
            bottom: content.bottom + pad,
        };
        let anchor = PhysRect {
            left: left + w / 2 - 40,
            top: content.bottom + 12,
            right: left + w / 2 + 40,
            bottom: content.bottom + 52,
        };
        PlateRequest {
            plate,
            content,
            corner_px: 24.0,
            corner_power: 2.8,
            scale: 1.5,
            material: crate::theme::light(),
            content_hwnd: (left as isize).wrapping_add(1),
            kind,
            anchor: Some(anchor),
        }
    }

    fn dummy_request() -> PlateRequest {
        dummy_request_at(100, 200, 300, 300, bridge::PopupKind::Menu)
    }

    #[test]
    fn plate_logic_transitions_cover_open_close_busy_clear_and_reopen() {
        let mut logic = PlateLogic::new();
        assert!(!logic.visible());
        assert!(!logic.needs_redraw());

        // Open enters Active and requests redraw.
        logic.start_open(dummy_request());
        assert!(logic.visible());
        assert!(logic.needs_redraw());
        assert!(logic.phase.request().is_some());

        // Close transitions Active -> Closing.
        logic.start_close();
        assert!(logic.phase.is_closing());

        // Busy clear keeps PendingClear so the next tick retries without blocking.
        logic.finish_conceal(true);
        assert!(logic.phase.is_pending_clear());
        assert!(logic.is_fading());
        assert!(logic.needs_redraw());

        // Once clear succeeds, returns cleanly to Concealed.
        logic.finish_pending_clear(false);
        assert!(matches!(logic.phase, PlatePhase::Concealed));
        assert!(!logic.needs_redraw());

        // Re-opening from PendingClear immediately supersedes pending clear.
        logic.finish_conceal(true);
        logic.start_open(dummy_request());
        assert!(matches!(logic.phase, PlatePhase::Active { .. }));
        assert!(logic.visible());
    }

    #[test]
    fn liquid_menu_open_pours_and_settles_crisp_then_closes() {
        let mut logic = PlateLogic::new();
        let req = dummy_request_at(200, 300, 240, 280, bridge::PopupKind::Menu);
        let plan = logic.start_open(req);
        assert_eq!(logic.motion.mode, MotionMode::LiquidOpen);
        assert!(!plan.keep_prev_overlay);
        assert!(logic.is_fading());

        // Mid-flight (~32ms into the crisp 190ms spring): glass is pouring upward and content
        // is softly focusing in with active optical rim refraction.
        for _ in 0..2 {
            logic.step_motion_dt(0.016);
        }
        let mid = logic.motion.eval_frame(&req, 1.0);
        assert!(mid.plate_opacity > 0.5);
        assert!(mid.new_blur_px > 0.0);
        assert!(mid.refract_px > 0.0);
        assert!(mid.new_scale < 1.0);

        // Settle completely: 1:1 exact geometry, zero blur, and zero refraction distortion.
        for _ in 0..100 {
            logic.step_motion_dt(0.016);
        }
        assert!(!logic.motion.is_moving());
        let settled = logic.motion.eval_frame(&req, 1.0);
        assert!((settled.cur_box.hx - 120.0).abs() < 0.2);
        assert!((settled.cur_box.hy - 140.0).abs() < 0.2);
        assert_eq!(settled.new_blur_px, 0.0);
        assert_eq!(settled.refract_px, 0.0);
        assert_eq!(settled.new_scale, 1.0);
        assert_eq!(settled.new_opacity, 1.0);

        // Close shrinks back and reaches conceal cleanly.
        logic.start_close();
        assert_eq!(logic.motion.mode, MotionMode::LiquidClose);
        assert!(!logic.should_conceal());
        for _ in 0..100 {
            logic.step_motion_dt(0.016);
        }
        assert!(logic.should_conceal());
    }

    #[test]
    fn liquid_morph_triggers_for_preview_to_menu_only_and_menus_always_open_fresh() {
        let mut logic = PlateLogic::new();
        // Preview opens in FadeOnly mode (no Preview <-> Preview morph in this iteration).
        let preview_a = dummy_request_at(300, 420, 340, 220, bridge::PopupKind::Preview);
        let plan_p1 = logic.start_open(preview_a);
        assert_eq!(logic.motion.mode, MotionMode::FadeOnly);
        assert!(!plan_p1.keep_prev_overlay);

        let preview_b = dummy_request_at(440, 420, 340, 220, bridge::PopupKind::Preview);
        let plan_p2 = logic.start_open(preview_b);
        assert_eq!(logic.motion.mode, MotionMode::FadeOnly);
        assert!(!plan_p2.keep_prev_overlay);

        // Simulate visible preview then right-click -> Menu: must morph seamlessly in place.
        logic.clock.retarget(1.0, std::time::Duration::ZERO);
        let menu_a = dummy_request_at(480, 340, 240, 300, bridge::PopupKind::Menu);
        let plan_pm = logic.start_open(menu_a);
        assert_eq!(logic.motion.mode, MotionMode::LiquidMorph);
        assert!(plan_pm.keep_prev_overlay);
        assert!(plan_pm.canvas_plate.left <= preview_b.plate.left.min(menu_a.plate.left));
        assert!(plan_pm.canvas_plate.right >= preview_b.plate.right.max(menu_a.plate.right));

        // Adjacent Menu -> Menu always opens fresh from destination anchor (no sideways morph).
        for _ in 0..12 {
            logic.step_motion_dt(0.016);
        }
        let menu_b = dummy_request_at(640, 380, 220, 260, bridge::PopupKind::Menu);
        let plan_mm = logic.start_open(menu_b);
        assert_eq!(logic.motion.mode, MotionMode::LiquidOpen);
        assert!(!plan_mm.keep_prev_overlay);

        // Distant Menu -> Menu also opens fresh from destination anchor.
        let menu_far = dummy_request_at(1600, 380, 220, 260, bridge::PopupKind::Menu);
        let plan_far = logic.start_open(menu_far);
        assert_eq!(logic.motion.mode, MotionMode::LiquidOpen);
        assert!(!plan_far.keep_prev_overlay);
    }

    #[test]
    fn overlay_and_glass_hlsl_compile_cleanly() {
        assert!(
            shaders::compile_hlsl_dynamic(
                "shaders/plate_overlay.hlsl",
                OVERLAY_HLSL,
                "vs_overlay",
                "vs_5_0"
            )
            .is_ok()
        );
        assert!(
            shaders::compile_hlsl_dynamic(
                "shaders/plate_overlay.hlsl",
                OVERLAY_HLSL,
                "ps_overlay",
                "ps_5_0"
            )
            .is_ok()
        );
        let glass_hlsl = include_str!("../../../shaders/glass.hlsl");
        assert!(
            shaders::compile_hlsl_dynamic("shaders/glass.hlsl", glass_hlsl, "vs_main", "vs_5_0")
                .is_ok()
        );
        assert!(
            shaders::compile_hlsl_dynamic("shaders/glass.hlsl", glass_hlsl, "ps_main", "ps_5_0")
                .is_ok()
        );
    }

    #[test]
    fn hover_glow_anim_glides_and_returns_to_idle() {
        let mut anim = HoverGlowAnim::new();
        assert!(!anim.is_active());

        let card0 = bridge::HoverGlowTarget {
            center: [120.0, 90.0],
            half_size: [110.0, 80.0],
            cursor: [100.0, 85.0],
        };
        anim.step_dt(Some(card0), 0.016);
        assert!(anim.is_active());
        // First activation snaps cleanly onto card0 instead of flying in from (0, 0).
        assert!((anim.center[0] - 120.0).abs() < 1e-3);

        // Moving to card1 smoothly glides instead of teleporting.
        let card1 = bridge::HoverGlowTarget {
            center: [360.0, 90.0],
            half_size: [110.0, 80.0],
            cursor: [340.0, 85.0],
        };
        anim.step_dt(Some(card1), 0.016);
        assert!(anim.center[0] > 120.0 && anim.center[0] < 360.0);

        // Leaving hover decays smoothly back to fully dormant (`is_active == false`).
        for _ in 0..80 {
            anim.step_dt(None, 0.016);
        }
        assert!(!anim.is_active());
        assert_eq!(anim.strength, 0.0);
    }

    #[test]
    fn grow_backing_size_is_monotonic_and_quantum_aligned() {
        // First real popup grows from 16x16 precreate surface to 128px multiples.
        let b1 = grow_backing_size((16, 16), (320, 460));
        assert_eq!(b1, (384, 512));

        // Switching to a smaller or slightly different menu within the quantum reuses as-is.
        assert_eq!(grow_backing_size(b1, (260, 310)), (384, 512));
        assert_eq!(grow_backing_size(b1, (384, 512)), (384, 512));

        // Exceeding only height grows height while preserving width.
        let b2 = grow_backing_size(b1, (340, 680));
        assert_eq!(b2, (384, 768));

        // Exceeding only width (e.g. wide preview) grows width while preserving height.
        let b3 = grow_backing_size(b2, (640, 260));
        assert_eq!(b3, (640, 768));

        // Returning to a tiny menu never shrinks the high-water mark.
        assert_eq!(grow_backing_size(b3, (220, 180)), (640, 768));
    }

    #[test]
    fn ping_pong_swap_chain_triggers_only_on_rect_change_after_present() {
        // First open after precreate (no prior present yet): reuse slot 0 in place.
        assert!(!should_ping_pong_swap_chain(true, false, false));
        // Same-rect redraw / animation frame: stay on active slot.
        assert!(!should_ping_pong_swap_chain(false, true, false));
        // Geometry switch after a prior present (e.g. Preview A -> Preview B): ping-pong.
        assert!(should_ping_pong_swap_chain(true, true, false));
        // Back-to-back rect update before frame 0 binds: stay on the already-selected idle slot.
        assert!(!should_ping_pong_swap_chain(true, true, true));
    }

    #[test]
    fn tooltip_to_preview_morphs_and_reveals_thumbnails_after_expansion() {
        let mut logic = PlateLogic::new();
        let tip_req = PlateRequest {
            plate: PhysRect {
                left: 80,
                top: 960,
                right: 180,
                bottom: 1010,
            },
            content: PhysRect {
                left: 96,
                top: 970,
                right: 164,
                bottom: 1000,
            },
            corner_px: 11.0,
            corner_power: 2.8,
            scale: 1.0,
            material: crate::theme::tooltip_material(crate::theme::GlassThemeKind::DarkSmoked),
            content_hwnd: 0,
            kind: bridge::PopupKind::Tooltip,
            anchor: None,
        };
        let _ = logic.start_open(tip_req);
        for _ in 0..40 {
            logic.step_motion_dt(0.016);
        }
        assert!(logic.current_opacity() > 0.95);

        let prev_req = PlateRequest {
            plate: PhysRect {
                left: 120,
                top: 800,
                right: 400,
                bottom: 1012,
            },
            content: PhysRect {
                left: 136,
                top: 820,
                right: 384,
                bottom: 1000,
            },
            corner_px: 24.0,
            corner_power: 2.8,
            scale: 1.0,
            material: crate::theme::menu_material(crate::theme::GlassThemeKind::DarkSmoked),
            content_hwnd: 0x4242,
            kind: bridge::PopupKind::Preview,
            anchor: None,
        };
        let plan = logic.start_open(prev_req);
        assert!(plan.keep_prev_overlay);
        assert_eq!(logic.motion.mode, MotionMode::LiquidMorph);
        // Glass stays opaque during morph while DWM thumbnails hold back at 0.0 initially.
        assert!((logic.current_opacity() - 1.0).abs() < 1e-4);
        assert!(logic.current_content_opacity() <= 0.001);

        // After settling, thumbnails reach full opacity.
        for _ in 0..40 {
            logic.step_motion_dt(0.016);
        }
        assert!(!logic.motion.is_moving());
        assert!((logic.current_content_opacity() - 1.0).abs() < 1e-4);

        // Closing a morphed preview switches cleanly to FadeOnly instead of snapping closed.
        logic.start_close();
        assert_eq!(logic.motion.mode, MotionMode::FadeOnly);
        assert!(!logic.should_conceal());
    }

    #[test]
    fn idle_reclaim_waits_for_delay_and_skips_active_plates() {
        let t0 = Instant::now();
        let before = t0 + PLATE_IDLE_RECLAIM_DELAY - Duration::from_millis(1);
        let at_delay = t0 + PLATE_IDLE_RECLAIM_DELAY;

        assert!(!should_reclaim_idle_buffers(false, false, None, at_delay));
        assert!(!should_reclaim_idle_buffers(false, false, Some(t0), before));
        assert!(should_reclaim_idle_buffers(false, false, Some(t0), at_delay));
        assert!(!should_reclaim_idle_buffers(true, false, Some(t0), at_delay));
        assert!(!should_reclaim_idle_buffers(false, true, Some(t0), at_delay));
    }
}

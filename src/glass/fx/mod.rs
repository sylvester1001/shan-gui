//! Pluggable click visual-effects engine running on the D3D11 glass layer.
//!
//! Effects render directly into the bar's glass swap chain beneath the GPUI
//! icon/text overlay, keeping icons crisp while delivering native display-rate
//! GPU animations with zero idle overhead.
//!
//! To add a new click effect:
//! 1. Add a variant to [`crate::config::ClickEffectKind`].
//! 2. Implement [`TabClickEffect`] in its own submodule under `src/glass/fx/`.
//! 3. Register it inside [`ClickFxEngine`].

mod flock;
mod glass_wave;

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::Result;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11SamplerState, ID3D11ShaderResourceView,
};

use crate::config::ClickEffectKind;
use crate::glass::bridge;

/// Cross-thread click trigger emitted by GPUI in bar-local logical pixels.
#[derive(Clone, Copy, Debug)]
struct TabClickTrigger {
    token: u64,
    effect: ClickEffectKind,
    /// `[x, y, width, height]` in bar-local logical pixels.
    rect_logical: [f32; 4],
    corner_radius_logical: f32,
    /// `[x, y]` pointer coordinate in bar-local logical pixels.
    click_logical: [f32; 2],
    /// When `true` (compact icon-only / Dock modes), render a restrained borderless ripple
    /// clipped only to the bar's glass pill rather than illuminating a `46×46` card outline.
    borderless: bool,
}

/// Click trigger resolved into the glass window's physical pixel space.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FxTriggerPhys {
    pub token: u64,
    /// `[left, top, right, bottom]` in glass-window physical pixels.
    pub rect_px: [f32; 4],
    pub corner_radius_px: f32,
    /// `[x, y]` in glass-window physical pixels.
    pub click_px: [f32; 2],
    pub dpi_scale: f32,
    pub borderless: bool,
}

/// Coordinate conversion context for the glass window.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FxSpace {
    /// Offset of the bar's top-left inside the glass window, in physical pixels.
    pub bar_offset_px: [f32; 2],
    /// Glass window dimensions, in physical pixels.
    pub win_size_px: [f32; 2],
    pub dpi_scale: f32,
}

impl FxSpace {
    fn resolve(&self, trigger: TabClickTrigger) -> FxTriggerPhys {
        let s = self.dpi_scale.max(1.0);
        let left = self.bar_offset_px[0] + trigger.rect_logical[0] * s;
        let top = self.bar_offset_px[1] + trigger.rect_logical[1] * s;
        let width = (trigger.rect_logical[2] * s).max(1.0);
        let height = (trigger.rect_logical[3] * s).max(1.0);
        FxTriggerPhys {
            token: trigger.token,
            rect_px: [left, top, left + width, top + height],
            corner_radius_px: (trigger.corner_radius_logical * s).max(0.0),
            click_px: [
                self.bar_offset_px[0] + trigger.click_logical[0] * s,
                self.bar_offset_px[1] + trigger.click_logical[1] * s,
            ],
            dpi_scale: s,
            borderless: trigger.borderless,
        }
    }
}

/// Active bar glass optical grading passed to click effects so refracted ripples
/// stay optically continuous with the bar surface (especially in Dark Smoked mode).
#[derive(Clone, Copy, Debug)]
pub(crate) struct FxGlassGrading {
    pub tint: [f32; 4],
    pub saturation: f32,
    pub brightness: f32,
    pub legibility_mode: f32,
    pub style_clear: f32,
    pub is_dark: bool,
}

/// Shared D3D11 frame resources available to every click effect during the overlay pass.
pub(crate) struct FxRenderCtx<'a> {
    pub space: FxSpace,
    pub cap_origin: [f32; 2],
    pub cap_size: [f32; 2],
    pub has_capture: bool,
    pub sharp_srv: Option<&'a ID3D11ShaderResourceView>,
    pub blur_srv: Option<&'a ID3D11ShaderResourceView>,
    pub sampler_clamp: &'a ID3D11SamplerState,
    /// Theme-adapted highlight tint for click effects.
    pub wave_tint: [f32; 4],
    /// Resolved optical grading of the underlying bar glass.
    pub glass: FxGlassGrading,
    /// Live glass pill bounding box `[left, top, right, bottom]` in glass-window physical pixels.
    pub pill_rect_px: [f32; 4],
    /// Live glass pill corner radius in physical pixels.
    pub pill_corner_r_px: f32,
}

/// Common interface implemented by each standalone click effect.
pub(crate) trait TabClickEffect {
    fn spawn(&mut self, trigger: FxTriggerPhys, now: Instant);
    fn cancel(&mut self, token: u64, now: Instant);
    fn is_active(&self, now: Instant) -> bool;
    fn poll_hot_reload(&mut self) -> bool;
    fn render(&mut self, ctx: &FxRenderCtx<'_>, now: Instant);
}

#[derive(Default)]
struct FxQueue {
    triggers: Vec<TabClickTrigger>,
    cancels: Vec<u64>,
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
static QUEUE: Mutex<FxQueue> = Mutex::new(FxQueue {
    triggers: Vec::new(),
    cancels: Vec::new(),
});

/// Schedules a click effect inside a taskbar tab and wakes the glass loop immediately.
/// Returns a non-zero token that can be passed to [`cancel_tab_click`] if the press turns
/// into a drag gesture.
pub fn trigger_tab_click(
    effect: ClickEffectKind,
    rect_logical: [f32; 4],
    corner_radius_logical: f32,
    click_logical: [f32; 2],
    borderless: bool,
) -> u64 {
    if effect == ClickEffectKind::None {
        return 0;
    }
    if !borderless && (rect_logical[2] <= 1.0 || rect_logical[3] <= 1.0) {
        return 0;
    }
    let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed).max(1);
    if let Ok(mut q) = QUEUE.lock() {
        if q.triggers.len() >= 16 {
            q.triggers.remove(0);
        }
        q.triggers.push(TabClickTrigger {
            token,
            effect,
            rect_logical,
            corner_radius_logical,
            click_logical,
            borderless,
        });
    }
    bridge::wake_glass_loop();
    token
}

/// Softly fades out an in-flight effect (e.g. when a tab press turns into a drag-reorder).
pub fn cancel_tab_click(token: u64) {
    if token == 0 {
        return;
    }
    if let Ok(mut q) = QUEUE.lock() {
        q.cancels.push(token);
    }
    bridge::wake_glass_loop();
}

/// Owns all registered click effects on the D3D11 glass render thread.
pub(crate) struct ClickFxEngine {
    glass_wave: glass_wave::GlassWaveEffect,
    flock: flock::FlockEffect,
    was_active: bool,
}

impl ClickFxEngine {
    pub fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Result<Self> {
        let glass_wave = glass_wave::GlassWaveEffect::new(device.clone(), context.clone())?;
        let flock = flock::FlockEffect::new(device.clone(), context.clone())?;
        Ok(Self {
            glass_wave,
            flock,
            was_active: false,
        })
    }

    pub fn poll_hot_reload(&mut self) -> bool {
        let wave_reloaded = self.glass_wave.poll_hot_reload();
        let flock_reloaded = self.flock.poll_hot_reload();
        wave_reloaded || flock_reloaded
    }

    /// Drains queued triggers/cancels from the UI thread and advances active tracking.
    /// Returns `(is_active_now, needs_final_clear_frame)`.
    pub fn update(&mut self, space: FxSpace, now: Instant) -> (bool, bool) {
        let (triggers, cancels) = {
            let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            (
                std::mem::take(&mut q.triggers),
                std::mem::take(&mut q.cancels),
            )
        };

        for trigger in triggers {
            let phys = space.resolve(trigger);
            match trigger.effect {
                ClickEffectKind::None => {}
                ClickEffectKind::GlassWave => self.glass_wave.spawn(phys, now),
                ClickEffectKind::FlockParticles => self.flock.spawn(phys, now),
            }
        }
        for token in cancels {
            self.glass_wave.cancel(token, now);
            self.flock.cancel(token, now);
        }

        let active_now = self.glass_wave.is_active(now) || self.flock.is_active(now);
        let needs_clear = self.was_active && !active_now;
        self.was_active = active_now;
        (active_now, needs_clear)
    }

    /// Draws all currently active click effects onto the bound glass RTV.
    pub fn render(&mut self, ctx: &FxRenderCtx<'_>, now: Instant) {
        if self.glass_wave.is_active(now) {
            self.glass_wave.render(ctx, now);
        }
        if self.flock.is_active(now) {
            self.flock.render(ctx, now);
        }
    }
}

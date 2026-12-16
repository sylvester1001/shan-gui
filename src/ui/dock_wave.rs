//! Continuous 1D hover magnification wave engine (macOS Dock physics).
//!
//! Pure `f32` math decoupled from GPUI/Taffy layout so:
//! - Every icon center and slot width is derived from a single continuous prefix sum (zero
//!   per-child Flex integer rounding cascade).
//! - Cursor X is mapped back to resting strip space via strictly monotonic bisection
//!   (`u = F⁻¹(cursor_x)`), eliminating feedback oscillation while keeping the cursor pinned
//!   dead-center on the magnified icon under it.
//! - Both `Center` (Dock & centered Standard bar) and `Left` (left-aligned Standard bar)
//!   anchors share the exact same kernel with automatic right-tray collision clamping.

use std::f32::consts::PI;
use std::time::Instant;

/// Cosine bell radius as an exact integer multiple of resting icon pitch so the discrete sum
/// `Σ kernel(|i * pitch - u|, R)` is algebraically constant (`≡ 3.0`) across the middle of the
/// bar — eliminating periodic Dock width pulsing and right-zone jitter between adjacent icons.
const WAVE_RADIUS_PITCHES: f32 = 3.0;
/// Slot expansion ratio relative to icon growth (`peak_icon_dp - base_icon_dp`), tuned for
/// `WAVE_RADIUS_PITCHES = 3.0` so Dock expansion stays compact and airy without crowding.
const SLOT_DELTA_RATIO: f32 = 0.78;

/// Smooth horizontal anchoring policy for the magnified icon strip.
#[derive(Clone, Copy, Debug)]
pub(super) enum WaveAnchor {
    /// Expands symmetrically around `center_x`, clamping within `[min_left, max_right]`.
    Center {
        center_x: f32,
        min_left: f32,
        max_right: f32,
    },
    /// Keeps the left edge fixed at `left_x` and expands rightward up to `max_right`.
    Left { left_x: f32, max_right: f32 },
}

/// Pure geometric input for one frame of the wave layout.
#[derive(Clone, Copy, Debug)]
pub(super) struct WaveLayoutInput {
    pub sys_count: usize,
    pub app_count: usize,
    pub base_slot: f32,
    pub base_icon_dp: f32,
    pub peak_icon_dp: f32,
    pub sys_gap: f32,
    pub app_gap: f32,
    pub divider_span: f32,
    pub anchor: WaveAnchor,
    pub gain: f32,
    pub cursor_x: f32,
}

/// Continuous `f32` layout computed for one icon (either system or app) in the wave strip.
#[derive(Clone, Copy, Debug)]
pub(super) struct WaveItemLayout {
    /// Horizontal center relative to `WaveLayoutResult::strip_left` (logical dp).
    pub center_x: f32,
    /// Live horizontal slot width (logical dp).
    pub slot_width: f32,
    /// Multiplicative icon scale (`1.0 ..= peak_icon_dp / base_icon_dp`).
    pub scale: f32,
    /// Effective normalized wave weight `gain * kernel(d)` in `[0.0, 1.0]`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub weight: f32,
}

/// Complete continuous frame solution for the unified `[sys | divider | app]` icon strip.
#[derive(Clone, Debug)]
pub(super) struct WaveLayoutResult {
    /// Exact bar-logical X of the strip's left edge.
    pub strip_left: f32,
    /// Exact live total width of the strip (`base_strip_width + extra_width`).
    pub strip_width: f32,
    /// Exact resting (`gain == 0`) width of the strip.
    #[cfg_attr(not(test), allow(dead_code))]
    pub base_strip_width: f32,
    /// Live horizontal expansion added by magnification (`>= 0.0`).
    pub extra_width: f32,
    /// Exact X coordinate of the 1px divider relative to `strip_left`, if both sides exist.
    pub divider_x: Option<f32>,
    /// Per-item layouts in order `[sys_0..sys_S, app_0..app_A]`.
    pub items: Vec<WaveItemLayout>,
}

/// Stateful exponential smoother driving the wave enter/exit gain and cursor low-pass filter.
pub(super) struct DockWaveState {
    gain: f32,
    cursor_x: f32,
    raw_cursor_x: f32,
    hovered: bool,
    animating: bool,
    last_tick: Instant,
}

impl DockWaveState {
    pub(super) fn new() -> Self {
        Self {
            gain: 0.0,
            cursor_x: 0.0,
            raw_cursor_x: 0.0,
            hovered: false,
            animating: false,
            last_tick: Instant::now(),
        }
    }

    pub(super) fn gain(&self) -> f32 {
        self.gain
    }

    pub(super) fn is_hovered(&self) -> bool {
        self.hovered
    }

    pub(super) fn is_animating(&self) -> bool {
        self.animating
    }

    pub(super) fn cursor_x(&self) -> f32 {
        self.cursor_x
    }

    /// Updates hover state and raw cursor X (bar-logical dp). Returns `true` if a repaint
    /// should be scheduled.
    pub(super) fn set_hover(&mut self, hovered: bool, raw_cursor_x: f32) -> bool {
        let was_hovered = self.hovered;
        let prev_raw = self.raw_cursor_x;
        self.hovered = hovered;
        if hovered {
            // Ignore sub-pixel micro hand tremor once settled so icons & Dock edges stay calm.
            let deadband = if self.animating || !was_hovered {
                0.2
            } else {
                0.55
            };
            let moved = (raw_cursor_x - prev_raw).abs() >= deadband;
            if !was_hovered || moved {
                self.raw_cursor_x = raw_cursor_x;
            }
            // Fresh entry from rest: snap cursor X directly to the pointer so the wave blooms
            // symmetrically under the hovered icon instead of sweeping in from the last exit X.
            if self.gain <= 0.002 && !was_hovered {
                self.cursor_x = raw_cursor_x;
            }
            if !was_hovered || moved || self.gain < 0.999 {
                return true;
            }
            false
        } else {
            // Keep `cursor_x` frozen while settling back to rest so the wave collapses straight
            // down in place instead of jerking sideways on pointer exit.
            was_hovered || self.gain > 0.001
        }
    }

    /// Immediately targets collapse (e.g. when starting a drag reorder or disabling magnify).
    pub(super) fn clear_hover(&mut self) -> bool {
        let changed = self.hovered;
        self.hovered = false;
        changed || self.gain > 0.001
    }

    /// Advances smooth gain & cursor filtering for the current frame. Returns `true` while
    /// further animation frames are required.
    pub(super) fn tick(&mut self, now: Instant) -> bool {
        let dt = if self.animating {
            now.saturating_duration_since(self.last_tick)
                .as_secs_f32()
                .clamp(0.001, 0.033)
        } else {
            1.0 / 120.0
        };
        self.last_tick = now;

        let target_gain = if self.hovered { 1.0 } else { 0.0 };
        let k_gain = if self.hovered { 18.0 } else { 14.0 };
        let gain_diff = target_gain - self.gain;
        let gain_moving = if gain_diff.abs() < 0.0015 {
            self.gain = target_gain;
            false
        } else {
            self.gain += gain_diff * (1.0 - (-k_gain * dt).exp());
            if (target_gain - self.gain).abs() < 0.0015 {
                self.gain = target_gain;
                false
            } else {
                true
            }
        };

        let cursor_moving = if self.hovered && self.gain > 0.001 {
            let cx_diff = self.raw_cursor_x - self.cursor_x;
            if cx_diff.abs() < 0.18 {
                self.cursor_x = self.raw_cursor_x;
                false
            } else {
                // Smooth ~25ms low-pass damps subtle mouse tremor while staying snappy on glides.
                self.cursor_x += cx_diff * (1.0 - (-36.0 * dt).exp());
                if (self.raw_cursor_x - self.cursor_x).abs() < 0.18 {
                    self.cursor_x = self.raw_cursor_x;
                    false
                } else {
                    true
                }
            }
        } else {
            false
        };

        self.animating = gain_moving || cursor_moving;
        self.animating
    }
}

#[inline]
fn cosine_kernel(dist: f32, radius: f32) -> f32 {
    if dist >= radius || radius <= 1e-4 {
        0.0
    } else {
        0.5 * (1.0 + (PI * dist / radius).cos())
    }
}

fn gap_after_item(idx: usize, input: &WaveLayoutInput) -> f32 {
    let total = input.sys_count + input.app_count;
    if idx + 1 >= total {
        return 0.0;
    }
    if input.sys_count > 0 && input.app_count > 0 && idx + 1 == input.sys_count {
        input.divider_span
    } else if idx + 1 < input.sys_count {
        input.sys_gap
    } else {
        input.app_gap
    }
}

fn compute_strip_left(anchor: WaveAnchor, live_w: f32) -> f32 {
    match anchor {
        WaveAnchor::Center {
            center_x,
            min_left,
            max_right,
        } => {
            let desired = center_x - 0.5 * live_w;
            let hi = (max_right - live_w).max(min_left);
            desired.clamp(min_left, hi)
        }
        WaveAnchor::Left { left_x, .. } => left_x,
    }
}

fn max_available_width(anchor: WaveAnchor) -> f32 {
    match anchor {
        WaveAnchor::Center {
            min_left,
            max_right,
            ..
        } => (max_right - min_left).max(0.0),
        WaveAnchor::Left { left_x, max_right } => (max_right - left_x).max(0.0),
    }
}

/// Evaluates the continuous 1D wave layout for the given frame input.
pub(super) fn solve_wave_layout(input: &WaveLayoutInput) -> WaveLayoutResult {
    let total = input.sys_count + input.app_count;
    if total == 0 {
        let left = compute_strip_left(input.anchor, 0.0);
        return WaveLayoutResult {
            strip_left: left,
            strip_width: 0.0,
            base_strip_width: 0.0,
            extra_width: 0.0,
            divider_x: None,
            items: Vec::new(),
        };
    }

    // 1. Resting geometry (`gain == 0`).
    let mut rest_centers = Vec::with_capacity(total);
    let mut cursor = 0.0f32;
    for i in 0..total {
        rest_centers.push(cursor + 0.5 * input.base_slot);
        cursor += input.base_slot + gap_after_item(i, input);
    }
    let base_strip_width = cursor;

    let gain = input.gain.clamp(0.0, 1.0);
    let peak_scale = (input.peak_icon_dp / input.base_icon_dp.max(1.0)).max(1.0);
    let raw_max_slot_delta = (input.peak_icon_dp - input.base_icon_dp).max(0.0) * SLOT_DELTA_RATIO;
    let pitch = input.base_slot + input.app_gap;
    let radius = pitch * WAVE_RADIUS_PITCHES;

    if gain <= 1e-4 || peak_scale <= 1.001 {
        let strip_left = compute_strip_left(input.anchor, base_strip_width);
        let divider_x = (input.sys_count > 0 && input.app_count > 0).then(|| {
            let last_sys_right = rest_centers[input.sys_count - 1] + 0.5 * input.base_slot;
            last_sys_right + 0.5 * input.divider_span - 0.5
        });
        let items = rest_centers
            .into_iter()
            .map(|c| WaveItemLayout {
                center_x: c,
                slot_width: input.base_slot,
                scale: 1.0,
                weight: 0.0,
            })
            .collect();
        return WaveLayoutResult {
            strip_left,
            strip_width: base_strip_width,
            base_strip_width,
            extra_width: 0.0,
            divider_x,
            items,
        };
    }

    // Helper: evaluate live screen-space X of resting coordinate `u` under `max_slot_delta`.
    let forward_map = |u: f32, max_slot_delta: f32| -> f32 {
        let mut weights = [0.0f32; 64];
        let mut extra_w = 0.0f32;
        if total <= 64 {
            for i in 0..total {
                let w = cosine_kernel((rest_centers[i] - u).abs(), radius);
                weights[i] = w;
                extra_w += gain * max_slot_delta * w;
            }
        } else {
            for &rc in &rest_centers {
                extra_w += gain * max_slot_delta * cosine_kernel((rc - u).abs(), radius);
            }
        }
        let strip_left = compute_strip_left(input.anchor, base_strip_width + extra_w);

        let mut prev_rc = 0.0f32;
        let mut prev_lc = 0.0f32;
        let mut x = 0.0f32;
        for i in 0..total {
            let w = if total <= 64 {
                weights[i]
            } else {
                cosine_kernel((rest_centers[i] - u).abs(), radius)
            };
            let slot_w = input.base_slot + gain * max_slot_delta * w;
            let lc = strip_left + x + 0.5 * slot_w;
            let rc = rest_centers[i];
            if i == 0 {
                if u <= rc {
                    return lc + (u - rc);
                }
            } else if u <= rc {
                let denom = (rc - prev_rc).max(1e-4);
                let t = (u - prev_rc) / denom;
                return prev_lc + (lc - prev_lc) * t;
            }
            prev_rc = rc;
            prev_lc = lc;
            x += slot_w + gap_after_item(i, input);
        }
        prev_lc + (u - prev_rc)
    };

    let solve_u = |max_slot_delta: f32, iters: usize| -> f32 {
        let mut lo = -radius;
        let mut hi = base_strip_width + radius;
        for _ in 0..iters {
            let mid = 0.5 * (lo + hi);
            if forward_map(mid, max_slot_delta) < input.cursor_x {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        0.5 * (lo + hi)
    };

    // 2. Solve resting wave center `u = F⁻¹(cursor_x)` with 16-step monotonic bisection
    //    (< 0.02dp accuracy across any monitor width).
    let mut max_slot_delta = raw_max_slot_delta;
    let mut u = solve_u(max_slot_delta, 16);

    // 3. Clamp horizontal wave expansion so crowded Standard/Dock bars never overlap right tray.
    let avail_extra = (max_available_width(input.anchor) - base_strip_width).max(0.0);
    let sum_extra = |u_val: f32, delta: f32| -> f32 {
        rest_centers
            .iter()
            .map(|&rc| gain * delta * cosine_kernel((rc - u_val).abs(), radius))
            .sum()
    };
    let raw_extra = sum_extra(u, max_slot_delta);
    if raw_extra > avail_extra && raw_extra > 1e-4 {
        max_slot_delta *= (avail_extra / raw_extra).clamp(0.0, 1.0);
        u = solve_u(max_slot_delta, 14);
        let after_extra = sum_extra(u, max_slot_delta);
        if after_extra > avail_extra && after_extra > 1e-4 {
            max_slot_delta *= (avail_extra / after_extra).clamp(0.0, 1.0);
        }
    }

    // 4. Final continuous prefix sum for exact item centers, divider X, and total width.
    let mut items = Vec::with_capacity(total);
    let mut x = 0.0f32;
    let mut divider_x = None;
    for i in 0..total {
        let k = cosine_kernel((rest_centers[i] - u).abs(), radius);
        let weight = gain * k;
        let slot_width = input.base_slot + max_slot_delta * weight;
        let center_x = x + 0.5 * slot_width;
        let scale = 1.0 + (peak_scale - 1.0) * weight;
        items.push(WaveItemLayout {
            center_x,
            slot_width,
            scale,
            weight,
        });
        let gap = gap_after_item(i, input);
        if input.sys_count > 0 && input.app_count > 0 && i + 1 == input.sys_count {
            divider_x = Some(x + slot_width + 0.5 * gap - 0.5);
        }
        x += slot_width + gap;
    }

    let strip_width = x;
    let extra_width = (strip_width - base_strip_width).max(0.0);
    let strip_left = compute_strip_left(input.anchor, strip_width);

    WaveLayoutResult {
        strip_left,
        strip_width,
        base_strip_width,
        extra_width,
        divider_x,
        items,
    }
}

/// Closed-form O(N) settled peak geometry `(abs_center_x, slot_width, scale)` for item
/// `target_idx` once the magnification wave reaches steady state (`gain = 1.0`, wave crest
/// centered directly on `target_idx`). Used so hover tooltips and window previews align
/// dead-center above the magnified icon even when triggered on frame 1 of hover entry.
pub(super) fn solve_settled_peak_item(
    input: &WaveLayoutInput,
    target_idx: usize,
) -> Option<(f32, f32, f32)> {
    let total = input.sys_count + input.app_count;
    if target_idx >= total {
        return None;
    }

    let mut rest_centers = Vec::with_capacity(total);
    let mut cursor = 0.0f32;
    for i in 0..total {
        rest_centers.push(cursor + 0.5 * input.base_slot);
        cursor += input.base_slot + gap_after_item(i, input);
    }
    let base_strip_width = cursor;
    let u = rest_centers[target_idx];
    let peak_scale = (input.peak_icon_dp / input.base_icon_dp.max(1.0)).max(1.0);
    let mut max_slot_delta = (input.peak_icon_dp - input.base_icon_dp).max(0.0) * SLOT_DELTA_RATIO;
    let radius = (input.base_slot + input.app_gap) * WAVE_RADIUS_PITCHES;

    let avail_extra = (max_available_width(input.anchor) - base_strip_width).max(0.0);
    let raw_extra: f32 = rest_centers
        .iter()
        .map(|&rc| max_slot_delta * cosine_kernel((rc - u).abs(), radius))
        .sum();
    if raw_extra > avail_extra && raw_extra > 1e-4 {
        max_slot_delta *= (avail_extra / raw_extra).clamp(0.0, 1.0);
    }

    let mut x = 0.0f32;
    let mut target_center_rel = 0.0f32;
    let mut target_slot_w = input.base_slot;
    for i in 0..total {
        let w = cosine_kernel((rest_centers[i] - u).abs(), radius);
        let slot_w = input.base_slot + max_slot_delta * w;
        if i == target_idx {
            target_center_rel = x + 0.5 * slot_w;
            target_slot_w = slot_w;
        }
        x += slot_w + gap_after_item(i, input);
    }
    let strip_left = compute_strip_left(input.anchor, x);
    Some((strip_left + target_center_rel, target_slot_w, peak_scale))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_input(anchor: WaveAnchor, gain: f32, cursor_x: f32) -> WaveLayoutInput {
        WaveLayoutInput {
            sys_count: 3,
            app_count: 8,
            base_slot: 46.0,
            base_icon_dp: 32.0,
            peak_icon_dp: 54.0,
            sys_gap: 6.0,
            app_gap: 8.0,
            divider_span: 17.0,
            anchor,
            gain,
            cursor_x,
        }
    }

    #[test]
    fn resting_layout_has_zero_extra_width_and_exact_positions() {
        let input = sample_input(
            WaveAnchor::Center {
                center_x: 960.0,
                min_left: 7.0,
                max_right: 1600.0,
            },
            0.0,
            960.0,
        );
        let res = solve_wave_layout(&input);
        assert_eq!(res.extra_width, 0.0);
        assert_eq!(res.strip_width, res.base_strip_width);
        assert_eq!(res.items.len(), 11);
        assert!((res.items[0].center_x - 23.0).abs() < 1e-4);
        assert!((res.items[1].center_x - (46.0 + 6.0 + 23.0)).abs() < 1e-4);
        assert!(res.divider_x.is_some());
    }

    #[test]
    fn cursor_locks_accurately_to_hovered_item_peak() {
        let anchor = WaveAnchor::Center {
            center_x: 960.0,
            min_left: 7.0,
            max_right: 1600.0,
        };
        let target_idx = 6;
        // Converge cursor onto item `target_idx`'s exact visual expanded center (fixed point).
        let mut cursor_x = 960.0;
        let mut solved = solve_wave_layout(&sample_input(anchor, 1.0, cursor_x));
        for _ in 0..4 {
            cursor_x = solved.strip_left + solved.items[target_idx].center_x;
            solved = solve_wave_layout(&sample_input(anchor, 1.0, cursor_x));
        }
        assert!(
            solved.items[target_idx].weight > 0.999,
            "expected peak weight > 0.999, got {}",
            solved.items[target_idx].weight
        );
    }

    #[test]
    fn middle_hover_expands_wider_than_edge_hover_like_macos() {
        let anchor = WaveAnchor::Center {
            center_x: 960.0,
            min_left: 7.0,
            max_right: 1600.0,
        };
        let rest = solve_wave_layout(&sample_input(anchor, 0.0, 960.0));
        let left_edge_x = rest.strip_left + rest.items[0].center_x;
        let middle_x = rest.strip_left + rest.items[6].center_x;
        let right_edge_x = rest.strip_left + rest.items[10].center_x;

        let at_left = solve_wave_layout(&sample_input(anchor, 1.0, left_edge_x));
        let at_mid = solve_wave_layout(&sample_input(anchor, 1.0, middle_x));
        let at_right = solve_wave_layout(&sample_input(anchor, 1.0, right_edge_x));

        assert!(at_mid.extra_width > at_left.extra_width + 8.0);
        assert!(at_mid.extra_width > at_right.extra_width + 8.0);
    }

    #[test]
    fn left_anchor_clamps_before_right_tray_without_collision() {
        let base = solve_wave_layout(&sample_input(
            WaveAnchor::Left {
                left_x: 7.0,
                max_right: 2000.0,
            },
            0.0,
            100.0,
        ));
        let tight_right = 7.0 + base.base_strip_width + 18.0;
        let clamped = solve_wave_layout(&sample_input(
            WaveAnchor::Left {
                left_x: 7.0,
                max_right: tight_right,
            },
            1.0,
            300.0,
        ));
        assert!((clamped.strip_left - 7.0).abs() < 1e-4);
        assert!(clamped.strip_left + clamped.strip_width <= tight_right + 0.1);
    }
}

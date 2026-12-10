//! Single-VSync frame clock and capture-wait selection policy for the glass loop.

/// Explicit single VSync owner for each iteration of `run_glass_loop`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FrameClock {
    /// Menu/preview plate is actively animating with ready GPU/backdrop resources:
    /// `GlassPlate` paces VSync via `Present(1, 0)`; bar stays non-blocking `Present(0, 0)`.
    PlateVsync,
    /// Bar click FX is animating without the plate owning VSync:
    /// `D3DGlassRenderer` paces VSync directly via `Present(1, 0)` across all WGC modes.
    BarVsync,
    /// Passive backdrop tracking: capture frame events / idle waits drive cadence, and
    /// the bar presents with `Present(0, 0)` for minimal backdrop lag.
    EventDriven,
}

pub(super) fn select_frame_clock(plate_can_pace_vsync: bool, fx_active: bool) -> FrameClock {
    if plate_can_pace_vsync {
        FrameClock::PlateVsync
    } else if fx_active {
        FrameClock::BarVsync
    } else {
        FrameClock::EventDriven
    }
}

pub(super) fn select_capture_wait_ms(
    clock: FrameClock,
    has_immediate_render: bool,
    fast_poll: bool,
    half_frame_ms: u32,
    one_frame_ms: u32,
) -> u32 {
    if clock != FrameClock::EventDriven || has_immediate_render {
        0
    } else if fast_poll {
        half_frame_ms
    } else {
        one_frame_ms
    }
}

/// Returns `true` when `capture.update(0)` before `wait_for_frame` is redundant because
/// `BarVsync` already guarantees a bar render and `capture.refresh_latest()` will perform
/// the single per-frame WGC drain right after `wait_for_frame`.
pub(super) fn should_defer_pre_wait_capture(
    clock: FrameClock,
    is_wgc: bool,
    has_frame: bool,
    plate_visible: bool,
    resume_settle_active: bool,
) -> bool {
    clock == FrameClock::BarVsync && is_wgc && has_frame && !plate_visible && !resume_settle_active
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_clock_selects_single_vsync_owner_across_all_states() {
        assert_eq!(select_frame_clock(false, false), FrameClock::EventDriven);
        assert_eq!(select_frame_clock(false, true), FrameClock::BarVsync);
        assert_eq!(select_frame_clock(true, false), FrameClock::PlateVsync);
        // Overlapping menu animation + tab click FX keeps `GlassPlate` as sole VSync clock.
        assert_eq!(select_frame_clock(true, true), FrameClock::PlateVsync);
    }

    #[test]
    fn capture_wait_never_blocks_when_render_work_is_ready() {
        // Any VSync-owned animation polls non-blockingly.
        assert_eq!(
            select_capture_wait_ms(FrameClock::PlateVsync, false, true, 8, 16),
            0
        );
        assert_eq!(
            select_capture_wait_ms(FrameClock::BarVsync, false, true, 8, 16),
            0
        );
        // Any ready render work in EventDriven mode (e.g. menu hover overlay, theme/param update)
        // must draw immediately with 0ms capture sleep instead of waiting for a new desktop frame.
        assert_eq!(
            select_capture_wait_ms(FrameClock::EventDriven, true, true, 8, 16),
            0
        );
        assert_eq!(
            select_capture_wait_ms(FrameClock::EventDriven, true, false, 8, 16),
            0
        );
        // Only genuinely idle states block-wait on `[wgc_frame_event, menu_event, QS_ALLINPUT]`.
        assert_eq!(
            select_capture_wait_ms(FrameClock::EventDriven, false, true, 8, 16),
            8
        );
        assert_eq!(
            select_capture_wait_ms(FrameClock::EventDriven, false, false, 8, 16),
            16
        );
    }

    #[test]
    fn bar_vsync_defers_pre_wait_wgc_poll_only_when_safe() {
        // Standalone WGC click FX with a ready backdrop defers to the single post-wait refresh.
        assert!(should_defer_pre_wait_capture(
            FrameClock::BarVsync,
            true,
            true,
            false,
            false
        ));
        // Any non-BarVsync clock, DDA backend, missing initial frame, visible plate, or active
        // post-fullscreen settle must still run `capture.update()` before `wait_for_frame`.
        assert!(!should_defer_pre_wait_capture(
            FrameClock::EventDriven,
            true,
            true,
            false,
            false
        ));
        assert!(!should_defer_pre_wait_capture(
            FrameClock::PlateVsync,
            true,
            true,
            false,
            false
        ));
        assert!(!should_defer_pre_wait_capture(
            FrameClock::BarVsync,
            false,
            true,
            false,
            false
        ));
        assert!(!should_defer_pre_wait_capture(
            FrameClock::BarVsync,
            true,
            false,
            false,
            false
        ));
        assert!(!should_defer_pre_wait_capture(
            FrameClock::BarVsync,
            true,
            true,
            true,
            false
        ));
        assert!(!should_defer_pre_wait_capture(
            FrameClock::BarVsync,
            true,
            true,
            false,
            true
        ));
    }
}

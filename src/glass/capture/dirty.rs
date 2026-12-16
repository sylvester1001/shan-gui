//! Pure dirty-rectangle echo filtering and bottom-strip bounds math.

use crate::layout::PhysRect;


/// Returns `(intersects_target, saw_glass_echo, saw_ui_echo, saw_plate_echo)` for a frame's WGC
/// dirty regions. When an echo tuple's flag is true, dirty rects equal to that exact clipped
/// window rect (`glass_hwnd`, `ui_hwnd`, or `plate_hwnd`, which DWM still reports even when
/// excluded from WGC capture) are ignored so our own `Present()` calls cannot trigger a
/// self-feeding 60fps re-blur/re-present loop.
pub(super) fn dirty_intersects_excluding_echo(
    dirty: Option<&[PhysRect]>,
    target: PhysRect,
    glass_echo: (PhysRect, bool),
    ui_echo: (PhysRect, bool),
    plate_echo: Option<(PhysRect, bool)>,
) -> (bool, bool, bool, bool) {
    let Some(rects) = dirty else {
        return (true, false, false, false);
    };
    let mut intersects = false;
    let mut saw_glass = false;
    let mut saw_ui = false;
    let mut saw_plate = false;
    for &r in rects {
        if r == glass_echo.0 {
            saw_glass = true;
            if glass_echo.1 {
                continue;
            }
        }
        if r == ui_echo.0 {
            saw_ui = true;
            if ui_echo.1 {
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
    (intersects, saw_glass, saw_ui, saw_plate)
}

/// Returns the clamped bounding rectangle of all WGC dirty regions intersecting `target`
/// (excluding armed `glass_echo` / `ui_echo` / `plate_echo` rects), or `None` when nothing in
/// `target` changed. Used to keep `strip_cache_tex` pixel-exact with a single minimal GPU copy.
pub(super) fn dirty_bounds_excluding_echo(
    dirty: Option<&[PhysRect]>,
    target: PhysRect,
    glass_echo: (PhysRect, bool),
    ui_echo: (PhysRect, bool),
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
        if ui_echo.1 && r == ui_echo.0 {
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

pub(super) fn bottom_strip_bounds(tex_h: u32, min_height: u32) -> (u32, u32) {
    let strip_h = min_height.max(1).min(tex_h);
    let origin_y = tex_h.saturating_sub(strip_h);
    (origin_y, strip_h)
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::glass::capture::strip_cache::DEFAULT_MENU_STRIP_HEIGHT;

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
        let ui_echo = PhysRect {
            left: 24,
            top: 1940,
            right: 3816,
            bottom: 2144,
        };

        assert_eq!(
            dirty_intersects_excluding_echo(
                Some(&top_window),
                bar,
                (glass_echo, true),
                (ui_echo, true),
                None
            ),
            (false, false, false, false)
        );
        assert_eq!(
            dirty_intersects_excluding_echo(
                Some(&touching_bar),
                bar,
                (glass_echo, true),
                (ui_echo, true),
                None
            ),
            (true, false, false, false)
        );
        assert_eq!(
            dirty_intersects_excluding_echo(None, bar, (glass_echo, true), (ui_echo, true), None),
            (true, false, false, false)
        );
        // Pure self-echo from `glass_hwnd.Present()` is suppressed while echo budget > 0.
        assert_eq!(
            dirty_intersects_excluding_echo(
                Some(&[glass_echo]),
                bar,
                (glass_echo, true),
                (ui_echo, true),
                None
            ),
            (false, true, false, false)
        );
        // Pure self-echo from `ui_hwnd` (including top overflow band) is suppressed while armed.
        assert_eq!(
            dirty_intersects_excluding_echo(
                Some(&[ui_echo]),
                bar,
                (glass_echo, true),
                (ui_echo, true),
                Some((plate_echo, true))
            ),
            (false, false, true, false)
        );
        assert_eq!(
            dirty_intersects_excluding_echo(
                Some(&[ui_echo]),
                plate_echo,
                (glass_echo, true),
                (ui_echo, true),
                Some((plate_echo, true))
            ),
            (false, false, true, false)
        );
        // Once echo budget is exhausted, even an identical rect passes through.
        assert_eq!(
            dirty_intersects_excluding_echo(
                Some(&[glass_echo]),
                bar,
                (glass_echo, false),
                (ui_echo, true),
                None
            ),
            (true, true, false, false)
        );
        assert_eq!(
            dirty_intersects_excluding_echo(
                Some(&[ui_echo]),
                bar,
                (glass_echo, true),
                (ui_echo, false),
                None
            ),
            (true, false, true, false)
        );
        // Pure self-echo from `plate_hwnd.Present()` (overlapping bar shadow) is suppressed
        // for both `bar` and `plate` while `plate_present_echo > 0`.
        assert_eq!(
            dirty_intersects_excluding_echo(
                Some(&[plate_echo]),
                bar,
                (glass_echo, true),
                (ui_echo, true),
                Some((plate_echo, true))
            ),
            (false, false, false, true)
        );
        assert_eq!(
            dirty_intersects_excluding_echo(
                Some(&[plate_echo]),
                plate_echo,
                (glass_echo, true),
                (ui_echo, true),
                Some((plate_echo, true))
            ),
            (false, false, false, true)
        );
        // Once plate echo budget is exhausted, an identical rect passes through.
        assert_eq!(
            dirty_intersects_excluding_echo(
                Some(&[plate_echo]),
                plate_echo,
                (glass_echo, true),
                (ui_echo, true),
                Some((plate_echo, false))
            ),
            (true, false, false, true)
        );
        // Mixed frame (self-echo + external window) still renders.
        assert_eq!(
            dirty_intersects_excluding_echo(
                Some(&[glass_echo, ui_echo, plate_echo, touching_bar[0]]),
                bar,
                (glass_echo, true),
                (ui_echo, true),
                Some((plate_echo, true))
            ),
            (true, true, true, true)
        );
        // Fullscreen live wallpaper never matches `glass_echo` and always renders.
        assert_eq!(
            dirty_intersects_excluding_echo(
                Some(&fullscreen_wallpaper),
                bar,
                (glass_echo, true),
                (ui_echo, true),
                Some((plate_echo, true))
            ),
            (true, false, false, false)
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
        let ui_echo = PhysRect {
            left: 24,
            top: 1940,
            right: 3816,
            bottom: 2144,
        };
        let plate_echo = PhysRect {
            left: 1200,
            top: 1500,
            right: 1620,
            bottom: 2040,
        };
        // Full-frame dirty (None) yields the entire strip.
        assert_eq!(
            dirty_bounds_excluding_echo(
                None,
                strip,
                (glass_echo, true),
                (ui_echo, true),
                Some((plate_echo, true))
            ),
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
                (ui_echo, true),
                Some((plate_echo, true))
            ),
            None
        );
        // Pure glass + ui + plate self-echoes are ignored while armed.
        assert_eq!(
            dirty_bounds_excluding_echo(
                Some(&[glass_echo, ui_echo, plate_echo]),
                strip,
                (glass_echo, true),
                (ui_echo, true),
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
                Some(&[glass_echo, ui_echo, plate_echo, toast]),
                strip,
                (glass_echo, true),
                (ui_echo, true),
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
                (ui_echo, true),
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

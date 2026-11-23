//! Opacity clock the glass loop samples while a popup is fading.
//!
//! The loop redraws while [`FadeClock::running`] is true, including when the
//! desktop capture has nothing new. A later 120 fps morph can reuse the same
//! clock; v1 only reads the 0..1 value as opacity.

use std::time::{Duration, Instant};

pub const DEFAULT_FADE: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug)]
pub struct FadeClock {
    from: f32,
    to: f32,
    started: Instant,
    duration: Duration,
}

impl FadeClock {
    pub fn idle() -> Self {
        Self {
            from: 0.0,
            to: 0.0,
            started: Instant::now(),
            duration: Duration::ZERO,
        }
    }

    pub fn value(&self) -> f32 {
        fade_value(
            self.from,
            self.to,
            self.started.elapsed().as_millis() as u32,
            self.duration.as_millis() as u32,
        )
    }

    pub fn target(&self) -> f32 {
        self.to
    }

    /// True until the current fade has reached its target.
    pub fn running(&self) -> bool {
        if self.duration.is_zero() {
            return false;
        }
        self.started.elapsed() < self.duration && (self.to - self.from).abs() > 0.001
    }

    pub fn retarget(&mut self, to: f32, duration: Duration) {
        self.from = self.value();
        self.to = to.clamp(0.0, 1.0);
        self.started = Instant::now();
        self.duration = if (self.to - self.from).abs() <= 0.001 {
            Duration::ZERO
        } else {
            duration
        };
    }
}

pub fn fade_value(from: f32, to: f32, elapsed_ms: u32, duration_ms: u32) -> f32 {
    if duration_ms == 0 || elapsed_ms >= duration_ms {
        return to;
    }
    let t = elapsed_ms as f32 / duration_ms as f32;
    from + (to - from) * t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fade_is_linear_and_clamps_at_the_end() {
        assert!((fade_value(0.0, 1.0, 0, 150) - 0.0).abs() < 0.001);
        assert!((fade_value(0.0, 1.0, 75, 150) - 0.5).abs() < 0.001);
        assert!((fade_value(0.0, 1.0, 150, 150) - 1.0).abs() < 0.001);
        assert!((fade_value(1.0, 0.0, 75, 150) - 0.5).abs() < 0.001);
        assert!((fade_value(0.25, 1.0, 1_000, 150) - 1.0).abs() < 0.001);
    }
}

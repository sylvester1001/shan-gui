//! 144Hz-ready 1D damped harmonic oscillator springs and color interpolation helpers.

/// 1D second-order damped harmonic oscillator integrated via 4-substep semi-implicit Euler
/// so spring motion stays identical across 60Hz, 144Hz, and 240Hz+ monitors.
#[derive(Clone, Copy, Debug)]
pub struct Spring1D {
    pub x: f32,
    pub v: f32,
}

impl Spring1D {
    pub const fn settled(x: f32) -> Self {
        Self { x, v: 0.0 }
    }

    pub fn step_dt(&mut self, target: f32, omega: f32, zeta: f32, dt: f32) -> bool {
        let dt = dt.clamp(0.0, 0.05);
        if dt <= 0.0 {
            return !self.is_settled(target);
        }
        let h = dt * 0.25;
        for _ in 0..4 {
            let acc = -omega * omega * (self.x - target) - 2.0 * zeta * omega * self.v;
            self.v += acc * h;
            self.x += self.v * h;
        }
        if self.is_settled(target) {
            self.x = target;
            self.v = 0.0;
            false
        } else {
            true
        }
    }

    pub fn is_settled(self, target: f32) -> bool {
        (self.x - target).abs() < 0.001 && self.v.abs() < 0.005
    }
}

#[inline]
pub fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
pub fn lerp_rgba(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let ch = |shift: u32| -> u32 {
        let ca = ((a >> shift) & 0xff) as f32;
        let cb = ((b >> shift) & 0xff) as f32;
        lerp_f32(ca, cb, t).round().clamp(0.0, 255.0) as u32
    };
    (ch(24) << 24) | (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn underdamped_spring_bounces_and_settles() {
        let mut s = Spring1D::settled(0.0);
        let mut peak = 0.0f32;
        for _ in 0..240 {
            let moving = s.step_dt(1.0, 16.0, 0.6, 1.0 / 144.0);
            peak = peak.max(s.x);
            if !moving {
                break;
            }
        }
        assert!(peak > 1.02 && (s.x - 1.0).abs() < 1e-3);
    }

    #[test]
    fn critically_damped_spring_does_not_overshoot() {
        let mut s = Spring1D::settled(0.0);
        let mut peak = 0.0f32;
        for _ in 0..240 {
            let moving = s.step_dt(1.0, 30.0, 1.0, 1.0 / 144.0);
            peak = peak.max(s.x);
            if !moving {
                break;
            }
        }
        assert!(peak <= 1.001 && (s.x - 1.0).abs() < 1e-3);
    }
}

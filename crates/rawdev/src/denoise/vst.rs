//! Variance stabilisation: a curve per filter colour after which noise has standard deviation 1
//! at every brightness, so one denoiser serves every camera and ISO.

use crate::noise::NoiseModel;

/// Knots of each table. The curve is smooth between them.
const N: usize = 4096;
/// Signals above this continue the curve in a straight line.
const TOP: f32 = 1.5;

pub(crate) struct Curve {
    /// Stabilised value at `x = TOP·(i/N)²`: knots crowd where the curve bends, near black.
    up: Vec<f32>,
    /// Signal at stabilised value `max·i/N`.
    down: Vec<f32>,
    /// Slopes past either end.
    first: f32,
    last: f32,
}

impl Curve {
    /// `None` when the model says there is no noise to stabilise.
    pub(crate) fn new(m: &NoiseModel, c: usize) -> Option<Curve> {
        let var = |x: f64| m.read[c] as f64 + m.gain[c] as f64 * x + m.prnu as f64 * x * x;
        // With pure photon noise the slope at black is infinite; a little read noise is assumed.
        let least = (var(TOP as f64) * 1e-7).max(1e-16);
        let slope = |x: f64| 1.0 / var(x).max(least).sqrt();
        if !(var(TOP as f64) > 1e-13 && var(TOP as f64).is_finite()) {
            return None;
        }
        let x = |i: f64| TOP as f64 * (i / N as f64).powi(2);
        let mut up = Vec::with_capacity(N + 1);
        let mut total = 0f64;
        up.push(0.0);
        for i in 0..N {
            // Simpson over the knot, in the squared variable.
            let (a, b) = (i as f64, i as f64 + 1.0);
            let g = |t: f64| slope(x(t)) * 2.0 * TOP as f64 * t / (N as f64).powi(2);
            total += (g(a) + 4.0 * g((a + b) / 2.0) + g(b)) / 6.0;
            up.push(total as f32);
        }
        let mut down = Vec::with_capacity(N + 1);
        let mut k = 0;
        for i in 0..=N {
            let u = up[N] * i as f32 / N as f32;
            while k + 1 < N && up[k + 1] < u {
                k += 1;
            }
            let t = ((u - up[k]) / (up[k + 1] - up[k])).clamp(0.0, 1.0);
            down.push(x((k as f32 + t) as f64) as f32);
        }
        Some(Curve { first: slope(0.0) as f32, last: slope(TOP as f64) as f32, up, down })
    }

    pub(crate) fn to(&self, x: f32) -> f32 {
        if !(x > 0.0) {
            return if x.is_finite() { x * self.first } else { 0.0 };
        }
        if x >= TOP {
            return self.up[N] + (x.min(1e4) - TOP) * self.last;
        }
        let t = (x / TOP).sqrt() * N as f32;
        let i = (t as usize).min(N - 1);
        self.up[i] + (self.up[i + 1] - self.up[i]) * (t - i as f32)
    }

    pub(crate) fn from(&self, u: f32) -> f32 {
        let max = self.up[N];
        if !(u > 0.0) {
            return u / self.first;
        }
        if u >= max {
            return TOP + (u - max) / self.last;
        }
        let t = u / max * N as f32;
        let i = (t as usize).min(N - 1);
        self.down[i] + (self.down[i + 1] - self.down[i]) * (t - i as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_come_back_and_noise_becomes_one() {
        for (gain, read, prnu) in [(1e-3, 1e-5, 0.0), (1e-5, 1e-8, 3e-5), (3e-2, 1e-3, 0.0), (1e-4, 0.0, 0.0)] {
            let m = NoiseModel { gain: [gain; 3], read: [read; 3], prnu, ..NoiseModel::none() };
            let c = Curve::new(&m, 1).unwrap();
            for i in -20..1400 {
                let x = i as f32 / 1000.0;
                let sd = m.variance(1, x).sqrt();
                assert!((c.from(c.to(x)) - x).abs() < 0.02 * sd + 1e-6, "{x} {} {gain}", c.from(c.to(x)));
                if x > 0.01 + 2.0 * sd {
                    let s = (c.to(x + sd * 0.5) - c.to(x - sd * 0.5)).abs();
                    assert!((0.9..1.1).contains(&s), "{x}: {s}");
                }
            }
        }
        assert!(Curve::new(&NoiseModel::none(), 0).is_none());
    }
}

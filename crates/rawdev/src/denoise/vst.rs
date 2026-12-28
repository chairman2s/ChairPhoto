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
    /// How far below the stabilised value of `x` (knots as in `up`) the mean of the stabilised
    /// noisy values of `x` lies: the curve bends, so averages on this scale come out low.
    sag: Vec<f32>,
    /// [`Curve::from_mean`] for noise of deviation 1, knots as in `down`.
    mean: Vec<f32>,
    /// Slopes past either end.
    first: f32,
    last: f32,
}

impl Curve {
    /// `None` when the model says there is no noise to stabilise.
    pub(crate) fn new(m: &NoiseModel, c: usize) -> Option<Curve> {
        let var = |x: f64| m.variance(c, x as f32) as f64;
        // With pure photon noise the slope at black is infinite; a little read noise is assumed.
        let least = (var(TOP as f64) * 1e-7).max(1e-16);
        // Near black the noise reaches over a stretch where its own size changes; a curve as steep
        // as the noise at zero would blow up the lower half of it, and noise would pass for
        // detail. So it steepens no further than at half the signal that equals its noise.
        let (read, gain) = (var(0.0), (var(1e-3) - var(0.0)).max(0.0) * 1e3);
        let foot = (gain + (gain * gain + 4.0 * read).sqrt()) / 4.0;
        let slope = |x: f64| 1.0 / var(x.max(foot)).max(least).sqrt();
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
        let mut c = Curve { first: slope(0.0) as f32, last: slope(TOP as f64) as f32, up, down, sag: Vec::new(), mean: Vec::new() };
        // Mean over normal noise, by the midpoint rule out to five deviations.
        let weights: Vec<(f32, f32)> = (0..40)
            .map(|i| (i as f32 + 0.5) / 4.0 - 5.0)
            .map(|z| (z, (-0.5 * z * z).exp()))
            .collect();
        let total: f32 = weights.iter().map(|w| w.1).sum();
        c.sag = (0..=N)
            .map(|i| {
                let x = x(i as f64) as f32;
                let sd = (var(x as f64) as f32).sqrt();
                c.to(x) - weights.iter().map(|(z, w)| w * c.to(x + z * sd)).sum::<f32>() / total
            })
            .collect();
        c.mean = (0..=N).map(|i| c.solve(c.up[N] * i as f32 / N as f32, 1.0)).collect();
        Some(c)
    }

    fn sag(&self, x: f32, size: f32) -> f32 {
        let t = (x / TOP).clamp(0.0, 1.0).sqrt() * N as f32;
        let i = (t as usize).min(N - 1);
        (self.sag[i] + (self.sag[i + 1] - self.sag[i]) * (t - i as f32)) * size * size
    }

    /// Where the noisy values of a signal average to; [`Curve::from_mean`] undoes it.
    pub(crate) fn to_mean(&self, x: f32, size: f32) -> f32 {
        self.to(x) - self.sag(x, size)
    }

    /// The signal whose noisy values average to `u`; `size` is the noise's deviation on this
    /// scale (1 for a single frame).
    pub(crate) fn from_mean(&self, u: f32, size: f32) -> f32 {
        if size == 1.0 && u > 0.0 && u < self.up[N] {
            return self.look(&self.mean, u);
        }
        self.solve(u, size)
    }

    fn solve(&self, u: f32, size: f32) -> f32 {
        let mut x = self.from(u);
        for _ in 0..6 {
            x = self.from(u + self.sag(x, size));
        }
        x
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
        self.look(&self.down, u)
    }

    /// Between two knots of a table over stabilised values.
    fn look(&self, table: &[f32], u: f32) -> f32 {
        let t = u / self.up[N] * N as f32;
        let i = (t as usize).min(N - 1);
        table[i] + (table[i + 1] - table[i]) * (t - i as f32)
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

    #[test]
    fn averages_come_back_unbiased() {
        let m = NoiseModel { gain: [1.2e-2; 3], read: [1.7e-4; 3], ..NoiseModel::none() };
        let c = Curve::new(&m, 1).unwrap();
        let z = crate::noise::tests::normals(40_000, 6);
        for (clean, size) in [(0.0, 1.0), (0.002, 1.0), (0.01, 1.0), (0.03, 1.0), (0.2, 1.0), (0.01, 0.5)] {
            let sd = m.variance(1, clean).sqrt() * size;
            // The mean of `z` itself is not quite 0: both signs of every draw.
            let of = |s: f32| z.iter().map(|z| c.to(clean + s * z * sd) as f64).sum::<f64>();
            let mean = ((of(1.0) + of(-1.0)) / (2 * z.len()) as f64) as f32;
            let back = c.from_mean(mean, size);
            assert!((back - clean).abs() < 0.01 * sd, "{clean}: {back}, plainly {}", c.from(mean));
        }
    }

    #[test]
    fn noise_near_black_is_never_blown_up() {
        // Little read noise is the hard case: without the foot this reaches 1.39.
        let m = NoiseModel { gain: [1e-3; 3], read: [2e-7; 3], ..NoiseModel::none() };
        let c = Curve::new(&m, 1).unwrap();
        let z = crate::noise::tests::normals(20_000, 2);
        for clean in [0.0, 0.0004, 0.0008, 0.0012, 0.002, 0.004, 0.01, 0.1] {
            let sd = m.variance(1, clean).sqrt();
            let u: Vec<f32> = z.iter().map(|z| c.to(clean + z * sd)).collect();
            let mean = u.iter().sum::<f32>() / u.len() as f32;
            let sd = (u.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / u.len() as f32).sqrt();
            assert!((0.45..1.2).contains(&sd), "{clean}: {sd}");
        }
    }
}

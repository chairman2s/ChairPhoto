//! Full colour from every frame's own photosites.
//!
//! A demosaic has to guess two colours at every point, and guesses wrong where detail is as
//! fine as the filter pattern. Hand shake put other photosites, of other colours, on the same
//! spot in the other frames. So the guess is held against what each of them recorded, and the
//! differences, gathered with a small kernel, are added to it: one step of iterative back
//! projection (Irani and Peleg, 1991). Where the guess was right nothing changes, so unlike a
//! picture averaged directly from the photosites it is not blurred by the kernel.

use super::align::{self, Along, Flow};
use super::eight::{self, Eight, Plain};
use super::kernel::{Kernel, Rows, REACH};
use super::{spread, Lined, Merged, MergedRgb, Tuning};
use crate::demosaic::Planes;
use crate::noise::NoiseModel;
use crate::Mosaic;
use rayon::prelude::*;

/// Rows worked on together.
const BAND: usize = 96;

pub fn refine(guess: &Planes, merged: &Merged, rf: &Mosaic, noise: &NoiseModel, lined: &[Lined], t: &Tuning) -> MergedRgb {
    let (w, h) = (rf.width, rf.height);
    let news = news(lined, t.shake);
    let still = Flow::new(w / 2, h / 2, [0.0; 2]);
    let one = Lined { m: rf, gain: 1.0, flow: still, same: vec![1.0; (w / 2) * (h / 2)], noise: *noise, sharp: 1.0 };
    let frames = std::iter::once(&one).chain(lined).map(|l| (l, l.flow.turned())).collect();
    let step = Step { guess, merged, rf, noise, frames, kernel: Kernel::new(&rf.cfa, t.back), hold: t.hold, near: t.near as usize, from: t.from, to: t.to, sure: t.sure, anchor: t.anchor, news };
    let mut out = MergedRgb {
        planes: Planes { width: w, height: h, rgb: [0; 3].map(|_| vec![0f32; w * h]) },
        variance: [0; 3].map(|_| vec![0f32; w * h]),
    };
    let ([r, g, b], [vr, vg, vb]) = (&mut out.planes.rgb, &mut out.variance);
    let rgb = r.par_chunks_mut(BAND * w).zip(g.par_chunks_mut(BAND * w)).zip(b.par_chunks_mut(BAND * w));
    let var = vr.par_chunks_mut(BAND * w).zip(vg.par_chunks_mut(BAND * w)).zip(vb.par_chunks_mut(BAND * w));
    rgb.zip(var).enumerate().for_each(|(i, (((r, g), b), ((vr, vg), vb)))| step.band(i * BAND, [r, g, b], [vr, vg, vb]));
    out
}

/// How far the frames saw other points than the reference did, 0..1. From a tripod every frame
/// puts the same photosite on the same point: the merged mosaic holds all they know, and the
/// halves would agree on nothing but the sensor's own fixed pattern.
fn news(lined: &[Lined], shake: f32) -> f32 {
    let mut far = 0.0;
    for l in lined {
        // The mean of each quarter: in the dark every single cell is off by some noise, which is
        // not movement.
        let f = &l.flow;
        let mut quarter = [([0f32; 2], 0f32); 4];
        for (p, v) in f.d.iter().enumerate() {
            let q = &mut quarter[2 * (2 * (p / f.gw) / f.gh) + 2 * (p % f.gw) / f.gw];
            *q = ([q.0[0] + v[0], q.0[1] + v[1]], q.1 + 1.0);
        }
        // Photosites, two to a pixel of the flow.
        far += quarter.iter().map(|(s, n)| 2.0 * s[0].hypot(s[1]) / n.max(1.0)).sum::<f32>() / 4.0;
    }
    let far = far / lined.len().max(1) as f32;
    ((far - shake) / shake.max(1e-3)).clamp(0.0, 1.0)
}

struct Step<'a> {
    guess: &'a Planes,
    merged: &'a Merged,
    rf: &'a Mosaic,
    noise: &'a NoiseModel,
    /// The reference first; each with its flow turned round.
    frames: Vec<(&'a Lined<'a>, Flow)>,
    kernel: Kernel,
    hold: f32,
    near: usize,
    from: f32,
    to: f32,
    sure: f32,
    anchor: f32,
    news: f32,
}

impl Step<'_> {
    fn band(&self, top: usize, rgb: [&mut [f32]; 3], variance: [&mut [f32]; 3]) {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: the processor has just been asked.
            return unsafe { self.band_avx2(top, rgb, variance) };
        }
        self.band_any::<Plain>(top, rgb, variance)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn band_avx2(&self, top: usize, rgb: [&mut [f32]; 3], variance: [&mut [f32]; 3]) {
        self.band_any::<eight::Avx>(top, rgb, variance)
    }

    #[inline(always)]
    fn band_any<V: Eight>(&self, top: usize, rgb: [&mut [f32]; 3], variance: [&mut [f32]; 3]) {
        let (w, h) = (self.rf.width, self.rf.height);
        let inner = rgb[0].len() / w;
        // Some rows more on either side, for the neighbourhood that a correction is judged by.
        let above = top.min(self.near);
        let rows = above + inner + self.near.min(h - top - inner);
        let (first, top) = (top, top - above);
        // Per half of the frames and colour: Σ weight·difference, Σ weight, Σ weight².
        let mut sum = vec![[[[0f32; 3]; 3]; 2]; w * rows];
        let mut beyond = Vec::new();
        for (k, (l, turned)) in self.frames.iter().enumerate() {
            let along: Vec<Along> = (top..top + rows).map(|y| l.flow.row((y as f32 - 0.5) / 2.0)).collect();
            // The rows of this frame that the band's points can land on.
            let (lo, hi) = along.iter().map(Along::down).fold((f32::MAX, f32::MIN), |a, b| (a.0.min(b.0), a.1.max(b.1)));
            let reach = REACH as f32 + 1.0;
            let from = (top as f32 + 2.0 * lo - reach).clamp(0.0, h as f32) as usize;
            let to = ((top + rows) as f32 + 2.0 * hi + reach).clamp(from as f32, h as f32) as usize;
            beyond.clear();
            beyond.resize((to - from) * w, 0f32);
            for (y, row) in (from..to).zip(beyond.chunks_mut(w)) {
                self.beyond(l, &turned.row((y as f32 - 0.5) / 2.0), y, row);
            }
            let data = Rows { data: &beyond, width: w, top: from };
            // A frame counts by how little noise it has.
            let worse = (l.noise.variance(1, 0.05) / self.noise.variance(1, 0.05)).max(1e-3);
            for (i, along) in along.iter().enumerate() {
                let y = top + i;
                for (x, o) in sum[i * w..(i + 1) * w].iter_mut().enumerate() {
                    let f = spread(&l.same, w / 2, h / 2, x, y) / worse;
                    if f <= 0.0 {
                        continue;
                    }
                    let [u, v] = along.at((x as f32 - 0.5) / 2.0);
                    let g = self.kernel.all::<V>(&data, x as f32 + 2.0 * u, y as f32 + 2.0 * v);
                    for (o, g) in o[k % 2].iter_mut().zip(g) {
                        o[0] += f * g[0];
                        o[1] += f * g[1];
                        o[2] += f * f * worse * g[2];
                    }
                }
            }
        }
        // What both halves of the frames ask for alike is picture; the noise of one half knows
        // nothing of the other's. Unlike a comparison with the noise model this stays right
        // where the model is off, or the camera has smoothed its RAW.
        let mut out = vec![[[0f32; 3]; 3]; w * rows];
        let mut wide = [0; 3].map(|_| vec![0f32; w * rows]);
        let mut alike = vec![0f32; w * rows];
        let mut power = vec![0f32; w * rows];
        let mut noise = vec![0f32; w * rows];
        // The correction against what the reference itself says is missing from the guess.
        let mut toward = vec![0f32; w * rows];
        let mut size = vec![0f32; w * rows];
        for (i, (sum, out)) in sum.iter().zip(&mut out).enumerate() {
            for (c, out) in out.iter_mut().enumerate() {
                let (a, b) = (sum[0][c], sum[1][c]);
                let guess = self.guess.rgb[c][top * w + i] / self.rf.wb[c];
                let n = 1.0 / (a[1] + b[1] + self.hold);
                let d = (a[0] + b[0]) * n;
                let one = self.noise.variance(c, guess + d).max(1e-14);
                wide[c][i] = d;
                *out = [guess + d, d, one * (a[2] + b[2]) * n * n];
                if a[1] > 0.02 && b[1] > 0.02 {
                    // In units of the noise, so that the three colours count alike.
                    alike[i] += (a[0] / a[1]) * (b[0] / b[1]) / one;
                    power[i] += ((a[0] + b[0]) / (a[1] + b[1])).powi(2) / one;
                    noise[i] += (a[2] + b[2]) / (a[1] + b[1]).powi(2);
                }
                let (x, y) = (i % w, top + i / w);
                let own = self.rf.data[y * w + x];
                if self.rf.cfa.at(x, y) == c && own < 0.98 {
                    // Less the reference's own noise, which is in the correction with weight n.
                    toward[i] = (d * (own - guess) - n * one) / one;
                    size[i] = d * d / one;
                }
            }
        }
        let near = |v: &[f32]| average(v, w, rows, self.near);
        // The reference decides how bright a place is; the frames only add what is finer.
        let wide = wide.map(|v| near(&v));
        let (alike, power, noise) = (near(&alike), near(&power), near(&noise));
        let (toward, size) = (near(&toward), near(&size));
        let share = |((a, p), n): ((f32, f32), f32)| {
            let r = a / p.max(1e-20);
            // A window this small finds some likeness in noise alone.
            let agreed = r.clamp(0.0, 1.0) * ((r - self.from) / (self.to - self.from)).clamp(0.0, 1.0);
            // The finest detail falls differently on each half. Several times what the model
            // calls noise is not noise either, however far the model is off.
            let over = p / n.max(1e-20);
            self.news * agreed.max((1.0 - 1.0 / over.max(1.0)) * (over / self.sure - 1.0).clamp(0.0, 1.0))
        };
        let mut mean: Vec<f32> = alike.into_iter().zip(power).zip(noise).map(share).collect();
        // The frames may agree with each other and not with the reference: a car has moved on.
        // Where the correction takes the picture further from the reference, by more than a share
        // of its noise, it is dropped.
        for (m, (t, s)) in mean.iter_mut().zip(toward.iter().zip(&size)) {
            *m *= (2.0 - (s - 2.0 * t) / self.anchor).clamp(0.0, 1.0);
        }
        for (c, (rgb, variance)) in rgb.into_iter().zip(variance).enumerate() {
            let wb = self.rf.wb[c];
            let from = (first - top) * w;
            for (i, (((o, var), s), share)) in rgb.iter_mut().zip(variance).zip(&out[from..]).zip(&mean[from..]).enumerate() {
                let [all, correction, noise] = s[c];
                let wide = wide[c][from + i];
                // The share of the correction that is picture and not noise.
                *o = wb * (all - correction + share * (correction - wide));
                // Without a correction, the noise of the guess: what the merge left, in a colour
                // made from its neighbours about half of it.
                let (x, y) = (i % w, first + i / w);
                let (own, p) = (self.rf.cfa.at(x, y), y * w + x);
                let left = self.merged.variance[p] / self.noise.variance(own, self.merged.mosaic.data[p]);
                let before = self.noise.variance(c, *o / wb) * left * if own == c { 1.0 } else { 0.5 };
                *var = wb * wb * (before + share * (noise - before));
            }
        }
    }

    /// What row `y` of a frame recorded beyond what the guess says it would.
    #[inline(always)]
    fn beyond(&self, l: &Lined, turned: &Along, y: usize, out: &mut [f32]) {
        let (w, h) = (self.rf.width, self.rf.height);
        let wb = self.rf.wb.map(|v| 1.0 / v);
        let m = &l.m.data[y * w..(y + 1) * w];
        for (x, (o, m)) in out.iter_mut().zip(m).enumerate() {
            let [u, v] = turned.at((x as f32 - 0.5) / 2.0);
            let (qx, qy) = (x as f32 + 2.0 * u, y as f32 + 2.0 * v);
            if !(qx >= 1.0 && qy >= 1.0 && qx < (w - 2) as f32 && qy < (h - 2) as f32) {
                continue;
            }
            let c = l.m.cfa.at(x, y);
            let (i, j) = (qx as usize, qy as usize);
            let (kx, ky) = (align::cubic(qx - i as f32), align::cubic(qy - j as f32));
            let mut s = 0.0;
            for (b, fy) in ky.iter().enumerate() {
                let r: &[f32; 4] = self.guess.rgb[c][(j + b - 1) * w + i - 1..][..4].try_into().unwrap();
                s += fy * (kx[0] * r[0] + kx[1] * r[1] + kx[2] * r[2] + kx[3] * r[3]);
            }
            let d = m * l.gain - s * wb[c];
            // A clipped photosite only says "at least this".
            if *m < 0.98 || d > 0.0 {
                *o = d;
            }
        }
    }
}

/// Mean over the square of `2r + 1` round each pixel, what lies outside left out.
fn average(d: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let mut across = vec![0f32; w * h];
    for (row, d) in across.chunks_mut(w).zip(d.chunks(w)) {
        for (x, o) in row.iter_mut().enumerate() {
            let d = &d[x.saturating_sub(r)..(x + r + 1).min(w)];
            *o = d.iter().sum::<f32>() / d.len() as f32;
        }
    }
    let mut out = vec![0f32; w * h];
    for (y, row) in out.chunks_mut(w).enumerate() {
        let near = y.saturating_sub(r)..(y + r + 1).min(h);
        let f = 1.0 / near.len() as f32;
        for j in near {
            row.iter_mut().zip(&across[j * w..(j + 1) * w]).for_each(|(o, v)| *o += f * v);
        }
    }
    out
}

//! Never worse than the single frame: how much of the merge to believe, place by place.
//!
//! A merged value differs from the reference's by the noise that the merge took away, and by
//! whatever it got wrong: a frame laid down a little off, detail lost between photosites, a car.
//! The reference has no such errors, only its noise, and how much of that is known. So the
//! difference says what the merge got wrong: it is what the noise does not explain.
//!
//! With r = x + n the reference and m = r + e the merged value, the share λ of e that brings
//! r + λe nearest to the truth x is E[−n·e] / E[e²]. The reference's own photosite is in m with
//! the weight `own`, so the first is σ²·(1 − own); the second is measured, over a small window.

use super::{blur, gaussian, Tuning};
use crate::noise::NoiseModel;
use crate::Mosaic;
use rayon::prelude::*;

pub struct Trust {
    /// Per half-size pixel, 0 = the reference alone, 1 = all of the merge.
    pub share: Vec<f32>,
    /// Its mean.
    pub mean: f32,
}

/// Judge the merge `data`, and draw it back to the reference where it is no better.
/// `own` is the weight of the reference's own photosite in each value.
pub fn weigh(rf: &Mosaic, noise: &NoiseModel, data: &mut [f32], variance: &mut [f32], own: &[f32], t: &Tuning) -> Trust {
    let (w, h) = (rf.width / 2, rf.height / 2);
    // Per half-size pixel, in units of the reference's noise: the difference squared, what noise
    // alone would make of it, and what of the reference's noise it takes away.
    let mut sums = vec![[0f32; 3]; w * h];
    sums.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (xx, yy) = (2 * x + dx, 2 * y + dy);
                let p = yy * rf.width + xx;
                let one = noise.variance(rf.cfa.at(xx, yy), data[p]).max(1e-14);
                let (e, a) = (data[p] - rf.data[p], own[p]);
                if e.is_finite() {
                    // One wild photosite must not decide for its neighbours.
                    o[0] += (e * e / one).min(100.0) / 4.0;
                }
                o[1] += ((1.0 - 2.0 * a) + variance[p] / one) / 4.0;
                o[2] += (1.0 - a) / 4.0;
            }
        }
    });
    let near = blur(&sums, w, h, &gaussian(t.window));
    // How far the noise model is off, from the places that differ least: flat ones, well aligned.
    let mut calm: Vec<f32> = near.iter().step_by(37).filter(|v| v[1] > 0.05).map(|v| v[0] / v[1]).collect();
    calm.sort_by(f32::total_cmp);
    let off = calm.get(calm.len() * 3 / 10).map_or(1.0, |v| v.clamp(0.6, 1.6));
    let mut share = vec![0f32; w * h];
    share.par_iter_mut().zip(&near).for_each(|(o, v)| {
        let [e, expected, taken] = *v;
        let wrong = (e / off - t.doubt * expected).max(0.0);
        let s = (taken / (expected + t.harm * wrong).max(1e-6)).min(1.0);
        // The last of it goes too: a trace of a car is still a trace.
        *o = ((s - t.least) / (1.0 - t.least)).max(0.0);
    });
    let mean = share.chunks(w).map(|r| r.iter().map(|v| *v as f64).sum::<f64>()).sum::<f64>() / (w * h).max(1) as f64;
    let rows = data.par_chunks_mut(rf.width).zip(variance.par_chunks_mut(rf.width));
    rows.enumerate().for_each(|(y, (data, variance))| {
        for (x, (d, v)) in data.iter_mut().zip(variance).enumerate() {
            let s = share[(y / 2).min(h - 1) * w + (x / 2).min(w - 1)];
            if s >= 1.0 {
                continue;
            }
            let p = y * rf.width + x;
            let one = noise.variance(rf.cfa.at(x, y), *d);
            let e = *d - rf.data[p];
            *d = rf.data[p] + s * e;
            // Both parts hold the reference's own noise, `own` of it in common.
            *v = s * s * *v + (1.0 - s) * (1.0 - s) * one + 2.0 * s * (1.0 - s) * own[p] * one;
        }
    });
    Trust { share, mean: mean as f32 }
}

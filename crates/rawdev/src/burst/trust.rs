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
/// `variance` and `grain` as in [`Merged`](super::Merged); `own` is the weight of the reference's own photosite in each value.
pub fn weigh(rf: &Mosaic, noise: &NoiseModel, data: &mut [f32], [variance, grain]: [&mut [f32]; 2], own: &[f32], t: &Tuning) -> Trust {
    let (w, h) = (rf.width / 2, rf.height / 2);
    // To the next photosite of the same colour, surely.
    let step = if matches!(rf.cfa, crate::Cfa::Bayer(_)) { 2 } else { 6 };
    // Per half-size pixel, in units of the reference's noise: the difference squared, what noise
    // alone would make of it, what of the reference's noise it takes away, the difference
    // squared as it stands, to measure the noise model by, and the finest detail in the merge
    // and in the reference, without their noise.
    let mut sums = vec![[0f32; 6]; w * h];
    sums.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (xx, yy) = (2 * x + dx, 2 * y + dy);
                let p = yy * rf.width + xx;
                let one = noise.variance(rf.cfa.at(xx, yy), data[p]).max(1e-14);
                // Light is never negative: how far the reference lies below black is its noise, and
                // no word against the merge. Held against it, the darkest noise stayed as a hole.
                let (e, a) = (data[p].max(0.0) - rf.data[p].max(0.0), own[p]);
                if data[p].is_finite() && rf.data[p].is_finite() {
                    // One wild photosite must not decide for its neighbours.
                    o[0] += (e * e / one).min(100.0) / 4.0;
                    o[3] += ((data[p] - rf.data[p]).powi(2) / one).min(100.0) / 4.0;
                }
                o[1] += ((1.0 - 2.0 * a) + variance[p] / one) / 4.0;
                o[2] += (1.0 - a) / 4.0;
                let fine = |d: &[f32], noise: f32| {
                    let next = |x: usize, y: usize| if x < rf.width && y < rf.height { d[y * rf.width + x] - d[p] } else { 0.0 };
                    (next(xx + step, yy).powi(2) + next(xx, yy + step).powi(2)) / (4.0 * one) - noise / one
                };
                let (m, r) = (fine(data, variance[p]), fine(&rf.data, one));
                if m.is_finite() && r.is_finite() {
                    o[4] += m.min(100.0) / 4.0;
                    o[5] += r.min(100.0) / 4.0;
                }
            }
        }
    });
    // A small window for what is small, wide ones for what is faint. None may take the scatter
    // of noise itself for an error: the reference's worst noise would come back in just those
    // places, and the denoiser would take it for detail.
    let near = blur(&sums, w, h, &gaussian(t.window));
    // How far the noise model is off, from the places that differ least: flat ones, well aligned.
    let mut calm: Vec<f32> = near.iter().step_by(37).filter(|v| v[1] > 0.05).map(|v| v[3] / v[1]).collect();
    calm.sort_by(f32::total_cmp);
    // But where nearly everything moves a little, water for one, the calm places hold some of that
    // too, and it would pass for noise. So the model counts as too low only as far as the calmest
    // tenth of large blocks says so, in which noise alone hardly scatters.
    let most = calmest(&sums, w).map_or(t.off, |v| v.clamp(1.0, t.off));
    let off = calm.get(calm.len() * 3 / 10).map_or(1.0, |v| v.clamp(0.6, most));
    let beyond = |difference: f32, noise: f32, doubt: f32| difference / off - doubt * noise;
    let doubt = |merge: f32| t.doubt + (t.sharp.min(t.doubt) - t.doubt) * ((merge - 1.0) / 3.0).clamp(0.0, 1.0);
    // The difference, the noise, and the detail of both. What the small window finds is dealt with
    // there and counts no more than it needs to be found: a star that only the reference saw must
    // not cast its shadow over everything around.
    let rest = |(s, near): (&[f32; 6], &[f32; 6])| [s[0] * (doubt(near[4]) * near[1] * off / near[0].max(1e-6)).clamp(0.0, 1.0), s[1], s[4], s[5]];
    let rest: Vec<[f32; 4]> = sums.par_iter().zip(&near).map(rest).collect();
    drop(sums);
    let wide = blur(&rest, w, h, &gaussian(t.wide));
    let far = blur(&rest, w, h, &gaussian(t.far));
    drop(rest);
    let mut share = vec![0f32; w * h];
    share.par_iter_mut().zip(near.par_iter().zip(&wide).zip(&far)).for_each(|(o, ((near, wide), far))| {
        let [difference, expected, taken, _, detail, _] = *near;
        let faint = |[difference, noise, merge, one]: [f32; 4], doubt: f32| {
            // Of the reference's detail, is it all there?
            let whole = ((merge / one.max(1e-6) - t.less) / (t.full - t.less)).clamp(0.0, 1.0);
            t.hurt * (beyond(difference, noise, doubt) - whole * t.kept * merge.max(0.0))
        };
        let wrong = (t.harm * beyond(difference, expected, doubt(detail))).max(faint(*wide, t.faint)).max(faint(*far, t.dim)).max(0.0);
        let s = (taken / (expected + wrong).max(1e-6)).min(1.0);
        // The last of it goes too: a trace of a car is still a trace.
        *o = ((s - t.least) / (1.0 - t.least)).max(0.0);
    });
    let drift = Drift::new(rf, noise, data, own, variance, &share, t.drift);
    let mean = share.chunks(w).map(|r| r.iter().map(|v| *v as f64).sum::<f64>()).sum::<f64>() / (w * h).max(1) as f64;
    let rows = data.par_chunks_mut(rf.width).zip(variance.par_chunks_mut(rf.width)).zip(grain.par_chunks_mut(rf.width));
    rows.enumerate().for_each(|(y, ((data, variance), grain))| {
        for (x, ((d, v), g)) in data.iter_mut().zip(variance).zip(grain).enumerate() {
            let s = share[(y / 2).min(h - 1) * w + (x / 2).min(w - 1)];
            let (c, p) = (rf.cfa.at(x, y), y * rf.width + x);
            let one = noise.variance(c, *d);
            let e = *d - rf.data[p] - drift.at(x, y, c) * one.sqrt();
            *d = rf.data[p] + s * e;
            // Both parts hold the reference's own noise, `own` of it in common.
            let rest = (1.0 - s) * (1.0 - s) * one + 2.0 * s * (1.0 - s) * own[p] * one;
            (*v, *g) = (s * s * *v + rest, s * s * *g + rest);
        }
    });
    Trust { share, mean: mean as f32 }
}

/// The difference over what noise alone would make of it, in the calmest tenth of large blocks.
/// None if the picture is too small to tell.
fn calmest(sums: &[[f32; 6]], w: usize) -> Option<f32> {
    const SIDE: usize = 24;
    let row = |rows: &[[f32; 6]]| -> Vec<f32> {
        let block = |x: usize| {
            let all = rows.chunks_exact(w).flat_map(|r| &r[x * SIDE..(x + 1) * SIDE]);
            all.fold([0f32; 2], |[d, n], v| [d + v[3], n + v[1]])
        };
        // Where nothing was merged there is no difference, and no word on the noise.
        let some = |[d, n]: [f32; 2]| (n > 0.05 * (SIDE * SIDE) as f32).then_some(d / n);
        (0..w / SIDE).filter_map(|x| some(block(x))).collect()
    };
    let mut all: Vec<f32> = sums.par_chunks_exact(SIDE * w.max(1)).flat_map_iter(row).collect();
    all.sort_by(f32::total_cmp);
    (all.len() >= 10).then(|| all[all.len() / 10])
}

/// Where the frames differ from the reference over a wide area by less than anyone sees in a
/// single place: light that changed, dirt on a window that moved. A denoiser takes the noise away
/// and leaves this. Its size is known well from so many photosites, and the reference decides.
struct Drift {
    w: usize,
    h: usize,
    /// Per cell and colour, in units of the reference's noise.
    d: Vec<[f32; 3]>,
}

const CELL: usize = 8;

impl Drift {
    fn new(rf: &Mosaic, noise: &NoiseModel, data: &[f32], own: &[f32], variance: &[f32], share: &[f32], sure: f32) -> Drift {
        let (w, h) = ((rf.width / CELL).max(1), (rf.height / CELL).max(1));
        // Per colour: the difference, its variance from noise alone, the weights.
        let mut sums = vec![[0f32; 9]; w * h];
        sums.par_chunks_mut(w).enumerate().for_each(|(cy, row)| {
            for y in cy * CELL..((cy + 1) * CELL).min(rf.height) {
                for x in 0..(w * CELL).min(rf.width) {
                    let p = y * rf.width + x;
                    let c = rf.cfa.at(x, y);
                    let s = share[(y / 2).min(rf.height / 2 - 1) * (rf.width / 2) + (x / 2).min(rf.width / 2 - 1)];
                    let one = noise.variance(c, data[p]).max(1e-14);
                    let e = (data[p] - rf.data[p]) / one.sqrt();
                    if e.is_finite() && rf.data[p] < 0.98 {
                        let o = &mut row[x / CELL];
                        o[c] += s * e.clamp(-5.0, 5.0);
                        o[3 + c] += s * s * (1.0 - 2.0 * own[p] + variance[p] / one);
                        o[6 + c] += s;
                    }
                }
            }
        });
        // The noise a cell's mean really has, over what the model says: from cells against the
        // two beside them, which no slow drift tells apart. A camera that smooths its RAW leaves
        // several times as much as single photosites suggest.
        let mut apart: Vec<f32> = Vec::new();
        for row in sums.chunks(w) {
            for cells in row.windows(3) {
                for c in 0..3 {
                    if cells.iter().all(|v| v[6 + c] > 1.0) {
                        let mean = |i: usize| cells[i][c] / cells[i][6 + c];
                        let noise = |i: usize| cells[i][3 + c] / cells[i][6 + c].powi(2);
                        let expected = noise(1) + 0.25 * (noise(0) + noise(2));
                        apart.push((mean(1) - 0.5 * (mean(0) + mean(2))).powi(2) / expected.max(1e-12));
                    }
                }
            }
        }
        apart.par_sort_by(f32::total_cmp);
        // 0.455: the median of a squared normal value.
        let more = apart.get(apart.len() / 2).map_or(1.0, |v| (v / 0.455).clamp(0.5, 30.0));
        let k = gaussian(1.5);
        // The mean's variance takes the squares of the weights: a wide mean's fall by 4πσ².
        let squares: f32 = more * k.iter().map(|v| v * v).sum::<f32>().powi(2);
        let found: Vec<[(f32, f32); 3]> = blur(&sums, w, h, &k)
            .into_par_iter()
            .map(|v| std::array::from_fn(|c| if v[6 + c] > 1.0 { (v[c] / v[6 + c], v[3 + c] * squares / v[6 + c].powi(2)) } else { (0.0, 0.0) }))
            .collect();
        // How much drift there is in this frame at all says how far to believe a small one. The
        // reference's own noise is not even over wide areas either, and looks the same: a little
        // is no drift, or the merge would lose what it gains in the dark.
        let usual: [f32; 3] = std::array::from_fn(|c| {
            let sum: f64 = found.iter().map(|v| (v[c].0.powi(2) - v[c].1) as f64).sum();
            (sum / found.len().max(1) as f64).max(0.0) as f32
        });
        let d = found
            .par_iter()
            .map(|v| {
                std::array::from_fn(|c| {
                    let (mean, by_noise) = v[c];
                    let here = 1.0 - sure * by_noise / (mean * mean).max(1e-12);
                    if sure < 0.0 { 0.0 } else { mean * here.max(1.0 - by_noise / (usual[c] - 4.0 * by_noise).max(1e-12)).max(0.0) }
                })
            })
            .collect();
        Drift { w, h, d }
    }

    #[inline]
    fn at(&self, x: usize, y: usize, c: usize) -> f32 {
        let place = |v: usize, n: usize| {
            let f = ((v as f32 + 0.5) / CELL as f32 - 0.5).clamp(0.0, (n - 1) as f32);
            let i = (f as usize).min(n.saturating_sub(2));
            (i, (i + 1).min(n - 1), f - i as f32)
        };
        let ((i, i1, u), (j, j1, v)) = (place(x, self.w), place(y, self.h));
        let at = |i: usize, j: usize| self.d[j * self.w + i][c];
        (at(i, j) * (1.0 - u) + at(i1, j) * u) * (1.0 - v) + (at(i, j1) * (1.0 - u) + at(i1, j1) * u) * v
    }
}

//! Quiet colour noise that is wider than any patch.
//!
//! In deep shadows noise has no upper size: clouds of purple and green, tens of photosites wide,
//! survive every local average and are the first thing the eye meets. A cloud differs from real
//! colour in one way: the sensor does not prove it. So the colour of each small area is
//! predicted from ever wider ones around it, at its own brightness, and keeps a difference only
//! as far as that is more than noise over an area of its size.

use super::{box_mean, clearness};
use crate::Mosaic;
use rayon::prelude::*;

/// Whole periods of both filter patterns.
const CELL: usize = 6;
/// Reach of the averages in cells, widest first; the last is the cell itself.
const REACH: [usize; 6] = [16, 8, 4, 2, 1, 0];

/// How many times the noise's own mean square a colour must stand out by to begin to count.
const PROOF: f32 = 3.0;

struct Cell {
    mean: [f32; 3],
    /// Variance of the sensor's own mean.
    var: [f32; 3],
    /// Signal over noise of one photosite.
    clear: f32,
}

/// `sigma` is the noise at a photosite of a given brightness; `wider` as in `patches::Grid`.
pub(super) fn quiet(m: &Mosaic, estimate: &mut [f32], wider: f32, sigma: &(dyn Fn(usize, f32) -> f32 + Sync)) {
    let w = m.width;
    let (cw, ch) = (w / CELL, m.height / CELL);
    if cw < 2 || ch < 2 {
        return;
    }
    let est = &*estimate;
    let cells: Vec<Cell> = (0..cw * ch)
        .into_par_iter()
        .map(|i| {
            let (mut mean, mut var, mut n) = ([0f32; 3], [0f32; 3], [0f32; 3]);
            for y in i / cw * CELL..(i / cw + 1) * CELL {
                for x in i % cw * CELL..(i % cw + 1) * CELL {
                    let (c, v) = (m.cfa.at(x, y), est[y * w + x]);
                    if v.is_finite() {
                        mean[c] += v;
                        var[c] += sigma(y * w + x, v).powi(2);
                        n[c] += 1.0;
                    }
                }
            }
            let one = (var.iter().sum::<f32>() / n.iter().sum::<f32>().max(1.0)).sqrt().max(1e-12);
            for c in 0..3 {
                mean[c] /= n[c].max(1.0);
                var[c] *= wider / n[c].max(1.0).powi(2);
            }
            Cell { mean, var, clear: mean.iter().sum::<f32>() / 3.0 / one }
        })
        .collect();
    // Dark cells tell the colour of dark cells: without the weight, one bright edge would tint
    // the shadow beside it.
    let weight: Vec<f32> = cells.iter().map(|c| 1.0 / c.var.iter().sum::<f32>().max(1e-12)).collect();
    let plane = |f: &(dyn Fn(usize) -> f32 + Sync), r: usize| {
        let v: Vec<f32> = (0..cw * ch).into_par_iter().map(f).collect();
        if r == 0 {
            v
        } else {
            box_mean(&box_mean(&v, cw, ch, r), cw, ch, r)
        }
    };
    let mut kept: Vec<([f32; 3], f32)> = Vec::new();
    for r in REACH {
        let total = plane(&|i| weight[i], r);
        let mean = [0, 1, 2].map(|c| plane(&|i| weight[i] * cells[i].mean[c], r));
        let var = [0, 1, 2].map(|c| plane(&|i| weight[i] * weight[i] * cells[i].var[c], r));
        // Sum of the squared weights of a box taken twice.
        let n = (2 * r + 1) as f32;
        let spread = ((2.0 * n * n + 1.0) / (3.0 * n * n * n)).powi(2);
        kept = (0..cw * ch)
            .into_par_iter()
            .map(|i| {
                let v: [f32; 3] = std::array::from_fn(|c| mean[c][i] / total[i]);
                let light = v.iter().sum::<f32>() / 3.0;
                let Some((wide, wide_light)) = kept.get(i) else { return (v, light) };
                let noise: [f32; 3] =
                    std::array::from_fn(|c| (var[c][i] / (total[i] * total[i]) * spread).max(1e-20));
                // The wider area's colour at this one's brightness.
                let floor = noise.iter().sum::<f32>().sqrt();
                let part = wide.map(|v| v.max(0.0) + floor);
                let step = 3.0 * (light - wide_light) / part.iter().sum::<f32>();
                let told: [f32; 3] = std::array::from_fn(|c| wide[c] + step * part[c]);
                let miss = (0..3).map(|c| (v[c] - told[c]).powi(2) / noise[c]).sum::<f32>() / 2.0;
                let keep = (1.0 - PROOF / miss.max(1e-12)).max(0.0);
                (std::array::from_fn(|c| told[c] + keep * (v[c] - told[c])), light)
            })
            .collect();
    }
    // Only where noise stands high against the picture; elsewhere patches prove more than any
    // plain average can.
    let fix: Vec<[f32; 3]> = cells
        .par_iter()
        .zip(&kept)
        .map(|(cell, (to, _))| {
            let dark = clearness(cell.clear, 1.0, 16.0);
            std::array::from_fn(|c| dark * (to[c] - cell.mean[c]))
        })
        .collect();
    let mid = (CELL as f32 - 1.0) / 2.0;
    let place = |i: usize, n: usize| {
        let t = ((i as f32 - mid) / CELL as f32).clamp(0.0, (n - 1) as f32);
        let a = (t as usize).min(n - 2);
        (a, t - a as f32)
    };
    estimate.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let (y0, fy) = place(y, ch);
        for (x, o) in row.iter_mut().enumerate() {
            let ((x0, fx), c) = (place(x, cw), m.cfa.at(x, y));
            let at = |x: usize, y: usize| fix[y * cw + x][c];
            let top = at(x0, y0) + (at(x0 + 1, y0) - at(x0, y0)) * fx;
            let low = at(x0, y0 + 1) + (at(x0 + 1, y0 + 1) - at(x0, y0 + 1)) * fx;
            *o += top + (low - top) * fy;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::noise::tests::{normals, scene, XTRANS};
    use crate::noise::NoiseModel;
    use crate::Cfa;

    const W: usize = 288;

    /// What patches leave of the noise: its slow part.
    fn slow(cfa: &Cfa, noise: &[f32]) -> Vec<f32> {
        let mut out = vec![0f32; W * W];
        for c in 0..3 {
            let on = |i: usize| cfa.at(i % W, i / W) == c;
            let sum = box_mean(&(0..W * W).map(|i| if on(i) { noise[i] } else { 0.0 }).collect::<Vec<_>>(), W, W, 6);
            let n = box_mean(&(0..W * W).map(|i| if on(i) { 1.0 } else { 0.0 }).collect::<Vec<_>>(), W, W, 6);
            (0..W * W).filter(|i| on(*i)).for_each(|i| out[i] = sum[i] / n[i]);
        }
        out
    }

    #[test]
    fn clouds_go_and_a_proven_colour_stays() {
        let s = 0.02;
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), XTRANS] {
            let mut m = scene(cfa, W, W, &NoiseModel::none(), 1).0;
            // A dim warm wall with a dim blue square on it, both below the noise.
            let clean = |i: usize| {
                let (x, y) = (i % W, i / W);
                let square = (150..222).contains(&x) && (150..222).contains(&y);
                (if square { [0.006, 0.012, 0.03] } else { [0.018, 0.014, 0.008] })[cfa.at(x, y)]
            };
            let noise: Vec<f32> = normals(W * W, 5).iter().map(|z| z * s).collect();
            m.data = (0..W * W).map(|i| clean(i) + noise[i]).collect();
            let before: Vec<f32> = slow(&cfa, &noise).iter().enumerate().map(|(i, n)| clean(i) + n).collect();
            let mut after = before.clone();
            quiet(&m, &mut after, 1.0, &|_, _| s);
            // Mean colour of 12×12 areas in a window, as R, G, B.
            let areas = |d: &[f32], from: usize, to: usize| -> Vec<[f32; 3]> {
                let at = |cx: usize, cy: usize| {
                    let mut t = [[0f32; 2]; 3];
                    for i in 0..144 {
                        let (x, y) = (cx + i % 12, cy + i / 12);
                        t[cfa.at(x, y)][0] += d[y * W + x];
                        t[cfa.at(x, y)][1] += 1.0;
                    }
                    t.map(|t| t[0] / t[1])
                };
                (from..to).step_by(12).flat_map(|y| (from..to).step_by(12).map(move |x| at(x, y))).collect()
            };
            let cloud = |d: &[f32]| {
                let a = areas(d, 12, 132);
                (a.iter().map(|v| (v[0] - v[2] - 0.010).powi(2)).sum::<f32>() / a.len() as f32).sqrt()
            };
            assert!(cloud(&after) < 0.55 * cloud(&before), "{cfa:?}: {} {}", cloud(&before), cloud(&after));
            let square = areas(&after, 168, 204);
            let blue = square.iter().map(|v| v[2] - v[0]).sum::<f32>() / square.len() as f32;
            assert!((blue / 0.024 - 1.0).abs() < 0.2, "{cfa:?}: {blue}");
            let light = |d: &[f32]| areas(d, 12, 276).iter().map(|v| v.iter().sum::<f32>()).collect::<Vec<_>>();
            let (a, b) = (light(&before), light(&after));
            let worst = a.iter().zip(&b).map(|(a, b)| (a / b - 1.0).abs()).fold(0f32, f32::max);
            assert!(worst < 0.03, "{cfa:?}: brightness {worst}");
            let (a, b) = (a.iter().sum::<f32>(), b.iter().sum::<f32>());
            assert!((a / b - 1.0).abs() < 1e-3, "{cfa:?}: brightness of the whole: {a} {b}");
        }
    }
}

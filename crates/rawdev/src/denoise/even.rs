//! Hold photosites of one colour to one local brightness.
//!
//! A denoiser compares like with like: the two greens of a Bayer cell, or the ten of X-Trans, are
//! averaged apart, and each keeps slow noise of its own. In the scene they have the same local
//! mean, so what is left between them shows as a fine mesh once interpolated. The sensor decides:
//! a difference its own values do not prove is taken out.

use super::CELL;
use crate::{Cfa, Mosaic};
use rayon::prelude::*;

/// Cells here are finer than those for brightness; 6 holds whole periods of both filters.
const SIDE: usize = CELL / 2;
/// Different places in the pattern: 4 for Bayer, 18 for X-Trans.
const MOST: usize = 18;

/// Which place in the repeating pattern (see `noise::lattice`) a photosite takes.
fn place(cfa: &Cfa, x: usize, y: usize) -> usize {
    match cfa {
        Cfa::Bayer(_) => y % 2 * 2 + x % 2,
        Cfa::XTrans(_) => (y + x / 3 % 2 * 3) % 6 * 3 + x % 3,
    }
}

/// `sigma` is the noise at a photosite of a given brightness; `wider` as in `patches::Grid`.
pub(super) fn even(m: &Mosaic, estimate: &mut [f32], wider: f32, sigma: &(dyn Fn(usize, f32) -> f32 + Sync)) {
    let (w, h) = (m.width, m.height);
    let (cw, ch) = (w / SIDE, h / SIDE);
    if cw < 3 || ch < 3 {
        return;
    }
    let places = if matches!(m.cfa, Cfa::Bayer(_)) { 4 } else { MOST };
    let mut colour = [0usize; MOST];
    // Centre of each colour within a cell, and how many places it has.
    let (mut centre, mut count, mut kinds) = ([[0f32; 2]; 3], [0f32; 3], [0f32; 3]);
    let mut seen = [false; MOST];
    for y in 0..SIDE {
        for x in 0..SIDE {
            let (p, c) = (place(&m.cfa, x, y), m.cfa.at(x, y));
            colour[p] = c;
            centre[c][0] += x as f32;
            centre[c][1] += y as f32;
            count[c] += 1.0;
            if !std::mem::replace(&mut seen[p], true) {
                kinds[c] += 1.0;
            }
        }
    }
    let centre: [[f32; 2]; 3] = std::array::from_fn(|c| centre[c].map(|v| v / count[c]));
    let est = &*estimate;
    let inner = |i: usize, n: usize| i > 0 && i + 1 < n;
    let cells = |f: &(dyn Fn(usize, usize) -> [f32; 2 * MOST] + Sync)| -> Vec<[f32; 2 * MOST]> {
        let one: Vec<[f32; 2 * MOST]> = (0..cw * ch).into_par_iter().map(|i| f(i % cw, i / cw)).collect();
        // Mean of 3×3 cells; one-sided at the border would let a slope in, so there only the cell.
        let near = |i: usize, d: isize, n: usize| if inner(i, n) { (i as isize + d) as usize } else { i };
        (0..cw * ch)
            .into_par_iter()
            .map(|i| {
                let mut t = [0f32; 2 * MOST];
                for k in 0..9isize {
                    let v = &one[near(i / cw, k / 3 - 1, ch) * cw + near(i % cw, k % 3 - 1, cw)];
                    t.iter_mut().zip(v).for_each(|(t, v)| *t += v / 9.0);
                }
                t
            })
            .collect()
    };
    let sum = |cx: usize, cy: usize, put: &mut dyn FnMut(usize, usize, usize)| {
        for y in cy * SIDE..(cy + 1) * SIDE {
            for x in cx * SIDE..(cx + 1) * SIDE {
                put(x, y, y * w + x);
            }
        }
    };
    // Per colour: local mean, and variance of the noise.
    let level = cells(&|cx, cy| {
        let mut t = [0f32; 2 * MOST];
        sum(cx, cy, &mut |x, y, i| {
            let c = m.cfa.at(x, y);
            if est[i].is_finite() {
                t[c] += est[i] / count[c];
            }
            t[3 + c] += sigma(i, est[i]).powi(2) / count[c];
        });
        t
    });
    // Cell pair and position between them; beyond the outer centres the slope goes on.
    let between = |at: f32, n: usize| {
        let a = (at.floor().max(0.0) as usize).min(n - 2);
        (a, at - a as f32)
    };
    let read = |grid: &[[f32; 2 * MOST]], k: usize, (x, fx): (usize, f32), (y, fy): (usize, f32)| {
        let g = |x: usize, y: usize| grid[y * cw + x][k];
        let top = g(x, y) + (g(x + 1, y) - g(x, y)) * fx;
        let low = g(x, y + 1) + (g(x + 1, y + 1) - g(x, y + 1)) * fx;
        top + (low - top) * fy
    };
    // Per place: how far the estimate lies from its colour's local mean, and the sensor from it.
    let miss = cells(&|cx, cy| {
        let mut t = [0f32; 2 * MOST];
        sum(cx, cy, &mut |x, y, i| {
            let (p, c) = (place(&m.cfa, x, y), m.cfa.at(x, y));
            let share = kinds[c] / count[c];
            let gx = between((x as f32 - centre[c][0]) / SIDE as f32, cw);
            let gy = between((y as f32 - centre[c][1]) / SIDE as f32, ch);
            let (e, off) = (est[i] - read(&level, c, gx, gy), m.data[i] - est[i]);
            if e.is_finite() && off.is_finite() {
                let most = 4.0 * sigma(i, est[i]);
                t[p] += e * share;
                t[MOST + p] += off.clamp(-most, most) * share;
            }
        });
        t
    });
    let fix: Vec<[f32; 2 * MOST]> = miss
        .par_iter()
        .zip(&level)
        .enumerate()
        .map(|(i, (t, l))| {
            let used = [(i % cw, cw), (i / cw, ch)].map(|(i, n)| if inner(i, n) { 3.0 } else { 1.0 });
            let mut mean = [[0f32; 2]; 3];
            for p in 0..places {
                let c = colour[p];
                mean[c][0] += t[p] / kinds[c];
                mean[c][1] += t[MOST + p] / kinds[c];
            }
            let mut out = [0f32; 2 * MOST];
            for p in 0..places {
                let c = colour[p];
                let e = t[p] - mean[c][0];
                let seen = e + t[MOST + p] - mean[c][1];
                // Noise of a place's mean over the cells, against that of its colour.
                let noise = wider * l[3 + c] * kinds[c] / (used[0] * used[1] * count[c]) * (1.0 - 1.0 / kinds[c]);
                let proven = if noise > 0.0 { (1.0 - 9.0 * noise / (seen * seen).max(1e-20)).max(0.0) } else { 1.0 };
                out[p] = e * (1.0 - proven);
            }
            out
        })
        .collect();
    let mid = (SIDE as f32 - 1.0) / 2.0;
    estimate.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let gy = between(((y as f32 - mid) / SIDE as f32).clamp(0.0, (ch - 1) as f32), ch);
        for (x, o) in row.iter_mut().enumerate() {
            let gx = between(((x as f32 - mid) / SIDE as f32).clamp(0.0, (cw - 1) as f32), cw);
            *o -= read(&fix, place(&m.cfa, x, y), gx, gy);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::noise::{lattice, tests::XTRANS};

    fn plain(cfa: Cfa, f: impl Fn(usize, usize) -> f32) -> Mosaic {
        let mut m = crate::noise::tests::scene(cfa, 120, 96, &crate::noise::NoiseModel::none(), 1).0;
        m.data = (0..120 * 96).map(|i| f(i % 120, i / 120)).collect();
        m
    }

    #[test]
    fn places_repeat_with_the_lattice_and_hold_one_colour() {
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), XTRANS] {
            let mut of = [None; MOST];
            for (x, y) in (0..144).map(|i| (6 + i % 12, 6 + i / 12)) {
                let p = place(&cfa, x, y);
                assert_eq!(*of[p].get_or_insert(cfa.at(x, y)), cfa.at(x, y));
                for (dx, dy) in lattice(&cfa) {
                    assert_eq!(p, place(&cfa, (x as isize + dx) as usize, (y as isize + dy) as usize));
                }
            }
        }
    }

    #[test]
    fn an_unproven_mesh_goes_a_proven_one_and_a_slope_stay() {
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), XTRANS] {
            let slope = |x: usize, y: usize| 0.1 + 4e-4 * x as f32 + 7e-4 * y as f32;
            let mesh = |x: usize, y: usize| if place(&cfa, x, y) % 2 == 0 { 0.004 } else { -0.004 };
            let flat = plain(cfa, slope);
            let meshed = plain(cfa, |x, y| slope(x, y) + mesh(x, y));
            let far = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
            let run = |m: &Mosaic, e: &Mosaic, s: f32| {
                let mut e = e.data.clone();
                even(m, &mut e, 1.0, &|_, _| s);
                e
            };
            assert!(far(&run(&flat, &flat, 0.01), &flat.data) < 1e-5, "{cfa:?}: slope");
            assert!(far(&run(&meshed, &meshed, 1e-4), &meshed.data) < 1e-4, "{cfa:?}: proven");
            // One offset per colour is not a mesh.
            let own = |d: &[f32]| -> Vec<f32> {
                let mut mean = [[0f32; 2]; 3];
                d.iter().enumerate().for_each(|(i, v)| {
                    let c = cfa.at(i % 120, i / 120);
                    mean[c][0] += v - slope(i % 120, i / 120);
                    mean[c][1] += 1.0;
                });
                d.iter().enumerate().map(|(i, v)| v - slope(i % 120, i / 120) - mean[cfa.at(i % 120, i / 120)][0] / mean[cfa.at(i % 120, i / 120)][1]).collect()
            };
            let left = own(&run(&flat, &meshed, 0.05));
            assert!(far(&left, &vec![0.0; left.len()]) < 4e-4, "{cfa:?}: unproven");
        }
    }
}

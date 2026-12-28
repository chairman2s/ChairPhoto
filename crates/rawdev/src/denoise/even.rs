//! Hold photosites of one colour to one local brightness.
//!
//! A denoiser compares like with like: the two greens of a Bayer cell, or the ten of X-Trans, are
//! averaged apart, and each keeps slow noise of its own. In the scene they have the same local
//! mean, so what is left between them shows as a fine mesh once interpolated. The sensor decides:
//! a difference its own values do not prove is taken out.

use super::patches::{ramp, Grid};
use super::{blend, CELL};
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

type Sums = [f32; 3 * MOST];

/// Cell pair and position between them; beyond the outer centres the slope goes on.
fn between(at: f32, n: usize) -> (usize, f32) {
    let a = (at.floor().max(0.0) as usize).min(n - 2);
    (a, at - a as f32)
}

/// Takes out all that the sensor's mean over three cells does not prove, and where noise drowns
/// the picture all of it, cell by cell: nothing so fine can be seen there.
///
/// `var` is the variance of a photosite of a given brightness.
pub(super) fn even(m: &Mosaic, estimate: &mut [f32], g: &Grid, var: &(impl Fn(usize, f32) -> f32 + Sync)) {
    let (w, h) = (m.width, m.height);
    let (cw, ch) = (w / SIDE, h / SIDE);
    if cw < 3 || ch < 3 {
        return;
    }
    // On clean photos no mesh of noise can be seen; those cells are left out, and their
    // neighbours only counted as far as others need them.
    let shows: Vec<f32> = (0..cw * ch).map(|i| ramp(g.seen(i % cw * SIDE, i / cw * SIDE), 1.0, 1.5)).collect();
    if shows.iter().all(|s| *s == 0.0) {
        return;
    }
    let wanted = |i: usize, reach: usize| {
        let (x, y) = (i % cw, i / cw);
        let rows = y.saturating_sub(reach)..(y + reach + 1).min(ch);
        rows.into_iter().any(|r| shows[r * cw + x.saturating_sub(reach)..r * cw + (x + reach + 1).min(cw)].iter().any(|s| *s > 0.0))
    };
    let places = if matches!(m.cfa, Cfa::Bayer(_)) { 4 } else { MOST };
    // The place and colour of each photosite of a cell.
    let kind: [[(usize, usize); SIDE]; SIDE] =
        std::array::from_fn(|y| std::array::from_fn(|x| (place(&m.cfa, x, y), m.cfa.at(x, y))));
    let mut colour = [0usize; MOST];
    // Centre of each colour within a cell, and how many places it has.
    let (mut centre, mut count, mut kinds) = ([[0f32; 2]; 3], [0f32; 3], [0f32; 3]);
    let mut seen = [false; MOST];
    for (y, row) in kind.iter().enumerate() {
        for (x, &(p, c)) in row.iter().enumerate() {
            colour[p] = c;
            centre[c][0] += x as f32;
            centre[c][1] += y as f32;
            count[c] += 1.0;
            if !std::mem::replace(&mut seen[p], true) {
                kinds[c] += 1.0;
            }
        }
    }
    // Where each photosite lies between the cells' centres, per colour and for a whole cell.
    let axis = |k: usize, size: usize, n: usize| -> [Vec<(usize, f32)>; 3] {
        std::array::from_fn(|c| (0..size).map(|i| between((i as f32 - centre[c][k] / count[c]) / SIDE as f32, n)).collect())
    };
    let (gx, gy) = (axis(0, w, cw), axis(1, h, ch));
    let mid = (SIDE as f32 - 1.0) / 2.0;
    let middle = |size: usize, n: usize| -> Vec<(usize, f32)> {
        (0..size).map(|i| between(((i as f32 - mid) / SIDE as f32).clamp(0.0, (n - 1) as f32), n)).collect()
    };
    let est = &*estimate;
    // Every photosite counts by one over its variance: beside a bright edge, a dark strip is
    // judged by itself.
    let count_of = |i: usize| 1.0 / var(i, est[i]).max(1e-20);
    let level: Vec<[f32; 3]> = (0..cw * ch)
        .into_par_iter()
        .map(|cell| {
            let mut t = [[0f32; 2]; 3];
            // Neighbours of neighbours are asked for the slope, at the border one further.
            if !wanted(cell, 3) {
                return [0.0; 3];
            }
            for (y, row) in kind.iter().enumerate() {
                let at = (cell / cw * SIDE + y) * w + cell % cw * SIDE;
                for (x, &(_, c)) in row.iter().enumerate() {
                    if est[at + x].is_finite() {
                        let k = count_of(at + x);
                        t[c][0] += k * est[at + x];
                        t[c][1] += k;
                    }
                }
            }
            t.map(|t| t[0] / t[1].max(1e-20))
        })
        .collect();
    // Per place: how far the estimate lies from its colour's local mean, and the sensor from it.
    let miss: Vec<Sums> = (0..cw * ch)
        .into_par_iter()
        .map(|cell| {
            let mut t = [0f32; 3 * MOST];
            if !wanted(cell, 1) {
                return t;
            }
            let (x0, y0) = (cell % cw * SIDE, cell / cw * SIDE);
            for (y, row) in kind.iter().enumerate() {
                for (x, &(p, c)) in row.iter().enumerate() {
                    let (x, y) = (x0 + x, y0 + y);
                    let i = y * w + x;
                    if est[i].is_finite() && m.data[i].is_finite() {
                        let k = count_of(i);
                        let one = k.recip().sqrt();
                        let near = blend(|i| level[i][c], cw, gx[c][x], gy[c][y]);
                        t[p] += k * (est[i] - near).clamp(-2.0 * one, 2.0 * one);
                        t[MOST + p] += k * (m.data[i] - est[i]).clamp(-4.0 * one, 4.0 * one);
                        t[2 * MOST + p] += k;
                    }
                }
            }
            t
        })
        .collect();
    // How far each place lies off, and how far the sensor says it does.
    let off = |t: &Sums| -> [[f32; 2]; MOST] {
        let mut mean = [[0f32; 2]; 3];
        let mut own = [[0f32; 2]; MOST];
        for p in 0..places {
            let (c, k) = (colour[p], t[2 * MOST + p].max(1e-20));
            own[p] = [t[p] / k, (t[p] + t[MOST + p]) / k];
            (0..2).for_each(|j| mean[c][j] += own[p][j] / kinds[c]);
        }
        (0..places).for_each(|p| (0..2).for_each(|j| own[p][j] -= mean[colour[p]][j]));
        own
    };
    let fix: Vec<[f32; MOST]> = (0..cw * ch)
        .into_par_iter()
        .map(|i| {
            let mut out = [0f32; MOST];
            if shows[i] == 0.0 {
                return out;
            }
            let (cx, cy) = (i % cw, i / cw);
            // 3×3 cells; one-sided at the border would let a slope in, so there only the cell.
            let around = |i: usize, n: usize| if i > 0 && i + 1 < n { i - 1..i + 2 } else { i..i + 1 };
            let mut wide = [0f32; 3 * MOST];
            for y in around(cy, ch) {
                for x in around(cx, cw) {
                    wide.iter_mut().zip(&miss[y * cw + x]).for_each(|(t, v)| *t += v);
                }
            }
            let (own, near) = (off(&miss[i]), off(&wide));
            for p in 0..places {
                let c = colour[p];
                let [e, seen] = near[p];
                // Noise of a place's mean against that of its colour.
                let noise = g.shared / wide[2 * MOST + p].max(1e-20) * (1.0 - 1.0 / kinds[c]);
                let unproven = e * (9.0 * noise / (seen * seen).max(1e-20)).min(1.0);
                // A cell's count sums as many photosites as the place has in it.
                let clear = level[i][c] * (miss[i][2 * MOST + p].max(1e-20) * kinds[c] / count[c]).sqrt();
                out[p] = shows[i] * (unproven + super::clearness(clear, 1.0, 6.0) * (own[p][0] - unproven));
            }
            out
        })
        .collect();
    let (gx, gy) = (middle(w, cw), middle(h, ch));
    estimate.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            let p = kind[y % SIDE][x % SIDE].0;
            *o -= blend(|i| fix[i][p], cw, gx[x], gy[y]);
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
                let g = Grid { width: 120, height: 96, steps: lattice(&cfa), shared: 1.0, seen: Vec::new(), network: Vec::new(), stop: &|| false };
                even(m, &mut e, &g, &|_, _| s * s);
                e
            };
            assert!(far(&run(&flat, &flat, 0.01), &flat.data) < 1e-5, "{cfa:?}: slope");
            // Whatever happens, no more than a miss's cap of two deviations.
            assert!(far(&run(&meshed, &meshed, 1e-4), &meshed.data) < 2.5e-4, "{cfa:?}: proven");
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

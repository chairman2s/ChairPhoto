//! Hold photosites of one colour to one local brightness.
//!
//! A denoiser compares like with like: the two greens of a Bayer cell, or the ten of X-Trans, are
//! averaged apart, and each keeps slow noise of its own. In the scene they have the same local
//! mean, so what is left between them shows as a fine mesh once interpolated. The sensor decides:
//! a difference its own values do not prove is taken out.

use super::patches::{ramp, Grid};
use super::{blend, CELL};
use crate::wide::wide;
use crate::{Cfa, Mosaic};
use rayon::prelude::*;

/// Cells here are finer than those for brightness; 6 holds whole periods of both filters.
const SIDE: usize = CELL / 2;
/// Different places in the pattern: 4 for Bayer, 18 for X-Trans.
const MOST: usize = 18;

/// Which place in the repeating pattern (see `noise::lattice`) a photosite takes.
pub(crate) fn place(cfa: &Cfa, x: usize, y: usize) -> usize {
    match cfa {
        Cfa::Bayer(_) => y % 2 * 2 + x % 2,
        Cfa::XTrans(_) => (y + x / 3 % 2 * 3) % 6 * 3 + x % 3,
    }
}

type Sums = [f32; 3 * MOST];

/// What each photosite of a row adds to its cell's level: its value times its count, one over
/// the variance, and the count. Nothing where the value is no number.
#[inline(always)]
fn weigh_all(est: &[f32], var: &[f32], sum: &mut [f32], count: &mut [f32]) {
    for (((sum, count), e), var) in sum.iter_mut().zip(count).zip(est).zip(var) {
        let k = 1.0 / var.max(1e-20);
        let fine = e.abs() < f32::INFINITY;
        (*sum, *count) = if fine { (k * e, k) } else { (0.0, 0.0) };
    }
}
wide!(fn weigh(est: &[f32], var: &[f32], sum: &mut [f32], count: &mut [f32]) = weigh_all);

/// What each photosite of a row adds to its place's sums: how far the estimate lies from
/// `near`, the sensor from the estimate, both by its count and no further than two and four
/// deviations, and the count. Nothing where either is no number.
#[inline(always)]
fn misses_all(est: &[f32], data: &[f32], var: &[f32], near: &[f32], [off, far, count]: [&mut [f32]; 3]) {
    let n = est.len();
    let (data, var, near, off, far, count) = (&data[..n], &var[..n], &near[..n], &mut off[..n], &mut far[..n], &mut count[..n]);
    for x in 0..n {
        let k = 1.0 / var[x].max(1e-20);
        let one = k.recip().sqrt();
        let fine = (est[x].abs() < f32::INFINITY) & (data[x].abs() < f32::INFINITY);
        let (a, b) = (k * bound(est[x] - near[x], 2.0 * one), k * bound(data[x] - est[x], 4.0 * one));
        (off[x], far[x], count[x]) = if fine { (a, b, k) } else { (0.0, 0.0, 0.0) };
    }
}
wide!(fn misses(est: &[f32], data: &[f32], var: &[f32], near: &[f32], out: [&mut [f32]; 3]) = misses_all);

/// For each photosite of a row the level of its own colour: for every colour, what lies
/// between two rows of cells, `(upper, lower, how far down)`.
#[inline(always)]
fn nears_all(of: [(&[f32], &[f32], f32); 3], colour: &[u8], near: &mut [f32]) {
    let n = near.len();
    let (colour, [r, g, b]) = (&colour[..n], of.map(|(top, low, fy)| (&top[..n], &low[..n], fy)));
    for x in 0..n {
        let at = |(top, low, fy): (&[f32], &[f32], f32)| top[x] + (low[x] - top[x]) * fy;
        near[x] = if colour[x] == 0 { at(r) } else if colour[x] == 1 { at(g) } else { at(b) };
    }
}
wide!(fn nears(of: [(&[f32], &[f32], f32); 3], colour: &[u8], near: &mut [f32]) = nears_all);

/// `v.clamp(-most, most)`, which does not stop at a `most` that is no number.
#[inline(always)]
fn bound(v: f32, most: f32) -> f32 {
    let v = if v < -most { -most } else { v };
    if v > most { most } else { v }
}

/// Cell pair and position between them; beyond the outer centres the slope goes on.
fn between(at: f32, n: usize) -> (usize, f32) {
    let a = (at.floor().max(0.0) as usize).min(n - 2);
    (a, at - a as f32)
}

/// Takes out all that the sensor's mean over three cells does not prove, and where noise drowns
/// the picture all of it, cell by cell: nothing so fine can be seen there.
///
/// `var(y, values, out)` gives the variances of the first photosites of row `y`, were they as
/// bright as `values`.
pub(super) fn even(m: &Mosaic, estimate: &mut [f32], g: &Grid, var: &(impl Fn(usize, &[f32], &mut [f32]) + Sync)) {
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
    // The cells of one row of cells that are `wanted`, if any is.
    let wanted_in = |cy: usize, reach: usize| -> Option<Vec<bool>> {
        let wanted: Vec<bool> = (0..cw).map(|cx| wanted(cy * cw + cx, reach)).collect();
        wanted.contains(&true).then_some(wanted)
    };
    let across = cw * SIDE;
    // The colour of every photosite of a row, for each row of a cell.
    let colours: [Vec<u8>; SIDE] = std::array::from_fn(|y| (0..across).map(|x| kind[y][x % SIDE].1 as u8).collect());
    let mut level = vec![[0f32; 3]; cw * ch];
    // Every photosite counts by one over its variance: beside a bright edge, a dark strip is
    // judged by itself. A row of photosites at a time, then cell by cell in the same order.
    level.par_chunks_mut(cw).enumerate().for_each_init(
        || [vec![0f32; across], vec![0f32; across], vec![0f32; across]],
        |[var_row, sum, count], (cy, level)| {
            // Neighbours of neighbours are asked for the slope, at the border one further.
            let Some(wanted) = wanted_in(cy, 3) else { return };
            let mut t = vec![[[0f32; 2]; 3]; cw];
            for (y, row) in kind.iter().enumerate() {
                let at = (cy * SIDE + y) * w;
                let est = &est[at..at + across];
                var(cy * SIDE + y, est, var_row);
                weigh(est, var_row, sum, count);
                for (((t, sum), count), wanted) in t.iter_mut().zip(sum.chunks_exact(SIDE)).zip(count.chunks_exact(SIDE)).zip(&wanted) {
                    if *wanted {
                        for ((s, k), &(_, c)) in sum.iter().zip(count).zip(row) {
                            t[c][0] += s;
                            t[c][1] += k;
                        }
                    }
                }
            }
            for (level, t) in level.iter_mut().zip(t) {
                *level = t.map(|t| t[0] / t[1].max(1e-20));
            }
        },
    );
    // Per place: how far the estimate lies from its colour's local mean, and the sensor from it.
    let mut miss = vec![[0f32; 3 * MOST]; cw * ch];
    miss.par_chunks_mut(cw).enumerate().for_each_init(
        || ([0; 5].map(|_| vec![0f32; across]), [0; 9].map(|_| vec![0f32; across])),
        |([var_row, near, off, far, count], along), (cy, miss)| {
            let Some(wanted) = wanted_in(cy, 1) else { return };
            // Each colour's level between the cells' centres, as `blend` has it: first along
            // the rows of cells these photosites lie between, three at most for a colour.
            let first: [usize; 3] = std::array::from_fn(|c| gy[c][cy * SIDE].0);
            for (c, along) in along.chunks_exact_mut(3).enumerate() {
                let rows = first[c]..=gy[c][cy * SIDE + SIDE - 1].0 + 1;
                for (r, along) in rows.zip(along) {
                    let level = &level[r * cw..(r + 1) * cw];
                    for (along, &(x, fx)) in along.iter_mut().zip(&gx[c][..across]) {
                        let (a, b) = (level[x][c], level[x + 1][c]);
                        *along = a + (b - a) * fx;
                    }
                }
            }
            for (y, row) in kind.iter().enumerate() {
                let (yy, at) = (cy * SIDE + y, (cy * SIDE + y) * w);
                let (est, data) = (&est[at..at + across], &m.data[at..at + across]);
                var(yy, est, var_row);
                // Then between two of those rows.
                let pairs: [(&[f32], &[f32], f32); 3] = std::array::from_fn(|c| {
                    let (r, fy) = gy[c][yy];
                    (&along[c * 3 + r - first[c]][..], &along[c * 3 + r - first[c] + 1][..], fy)
                });
                nears(pairs, &colours[y], near);
                misses(est, data, var_row, near, [off, far, count]);
                let sums = off.chunks_exact(SIDE).zip(far.chunks_exact(SIDE)).zip(count.chunks_exact(SIDE));
                for ((t, ((off, far), count)), wanted) in miss.iter_mut().zip(sums).zip(&wanted) {
                    if *wanted {
                        for (x, &(p, _)) in row.iter().enumerate() {
                            t[p] += off[x];
                            t[MOST + p] += far[x];
                            t[2 * MOST + p] += count[x];
                        }
                    }
                }
            }
        },
    );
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
                even(m, &mut e, &g, &|_, _, out| out.fill(s * s));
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

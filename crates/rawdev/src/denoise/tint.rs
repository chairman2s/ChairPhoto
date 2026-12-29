//! Quiet colour noise that is wider than any patch.
//!
//! In deep shadows noise has no upper size: clouds of purple and green, tens of photosites wide,
//! survive every local average and are the first thing the eye meets. A cloud differs from real
//! colour in one way: the sensor does not prove it. So the colour of each small area is
//! predicted from ever wider ones around it, at its own brightness, and keeps a difference only
//! as far as that is more than noise over an area of its size.

use super::{blend, box_mean, clearness};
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

/// `var_of` is the variance of a photosite of a given brightness, `mix` how much of the step to take.
pub(super) fn quiet(m: &Mosaic, estimate: &mut [f32], var_of: &(impl Fn(usize, f32) -> f32 + Sync), mix: f32) {
    quiet_by(m, estimate, var_of, mix, false)
}

/// [`quiet`]; `plain` takes each colour's mean around a photosite the long way, for tests.
fn quiet_by(m: &Mosaic, estimate: &mut [f32], var_of: &(impl Fn(usize, f32) -> f32 + Sync), mix: f32, plain: bool) {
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
                        var[c] += var_of(y * w + x, v);
                        n[c] += 1.0;
                    }
                }
            }
            let one = (var.iter().sum::<f32>() / n.iter().sum::<f32>().max(1.0)).sqrt().max(1e-12);
            for c in 0..3 {
                mean[c] /= n[c].max(1.0);
                var[c] /= n[c].max(1.0).powi(2);
            }
            Cell { mean, var, clear: mean.iter().sum::<f32>() / 3.0 / one }
        })
        .collect();
    // Only where noise stands high against the picture; elsewhere patches prove more than any
    // plain average can.
    let dark: Vec<f32> = cells.iter().map(|c| mix * clearness(c.clear, 1.0, 16.0)).collect();
    if dark.iter().all(|d| *d <= 0.0) {
        return;
    }
    // Dark cells tell the colour of dark cells: without the weight, one bright edge would tint
    // the shadow beside it.
    let weight: Vec<f32> = cells.iter().map(|c| 1.0 / c.var.iter().sum::<f32>().max(1e-12)).collect();
    // What is averaged over ever smaller areas: the weight, each colour's mean by it and each
    // colour's variance by its square.
    let own: Vec<Seven> = (0..cw * ch)
        .into_par_iter()
        .map(|i| {
            let (k, c) = (weight[i], &cells[i]);
            [k, k * c.mean[0], k * c.mean[1], k * c.mean[2], k * k * c.var[0], k * k * c.var[1], k * k * c.var[2], 0.0]
        })
        .collect();
    let mut kept: Vec<([f32; 3], f32)> = Vec::new();
    // One set of buffers for all reaches: new ones would cost each thread more than the sums do.
    let [mut along, mut once, mut twice] = [0; 3].map(|_| vec![[0f32; 8]; cw * ch]);
    for r in REACH {
        if r > 0 {
            means(&own, cw, ch, r, &mut along, &mut once);
            means(&once, cw, ch, r, &mut along, &mut twice);
        }
        let around = if r > 0 { &twice } else { &own };
        // Sum of the squared weights of a box taken twice.
        let n = (2 * r + 1) as f32;
        let spread = ((2.0 * n * n + 1.0) / (3.0 * n * n * n)).powi(2);
        kept = (0..cw * ch)
            .into_par_iter()
            .map(|i| {
                let (total, at) = (around[i][0], &around[i]);
                let v: [f32; 3] = std::array::from_fn(|c| at[1 + c] / total);
                let light = v.iter().sum::<f32>() / 3.0;
                let Some((wide, wide_light)) = kept.get(i) else { return (v, light) };
                let noise: [f32; 3] =
                    std::array::from_fn(|c| (at[4 + c] / (total * total) * spread).max(1e-20));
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
    let fix: Vec<[f32; 3]> =
        (0..cw * ch).map(|i| std::array::from_fn(|c| dark[i] * (kept[i].0[c] - cells[i].mean[c]))).collect();
    let across: Vec<(usize, f32)> = (0..w).map(|x| place(x, cw)).collect();
    estimate.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let at_y = place(y, ch);
        for (x, o) in row.iter_mut().enumerate() {
            let c = m.cfa.at(x, y);
            *o += blend(|i| fix[i][c], cw, across[x], at_y);
        }
    });
    // Where the signal is lost in its noise no photosite tells a colour of its own: there the
    // areas give the colour, and only brightness is drawn finer than them.
    let deep: Vec<f32> = cells.iter().map(|c| mix * clearness(c.clear, 0.5, 2.0)).collect();
    if deep.iter().all(|d| *d <= 0.0) {
        return;
    }
    let reach = if matches!(m.cfa, crate::Cfa::Bayer(_)) { 1 } else { 2 };
    let floor: Vec<f32> = cells.iter().map(|c| c.var.iter().sum::<f32>().sqrt()).collect();
    let kept: Vec<[f32; 3]> = kept.iter().map(|k| k.0).collect();
    let areas = Areas { cw, ch, deep: &deep, kept: &kept, floor: &floor, across: &across };
    if plain || !estimate.par_iter().all(|v| v.is_finite()) {
        deepen_plain(m, estimate, &areas, reach);
    } else {
        deepen(m, estimate, &areas, reach);
    }
}

/// Seven numbers of a cell that are averaged the same way, and a 0 to fill two registers.
type Seven = [f32; 8];

/// [`box_mean`] of seven pictures at once, with every sum in its order: the same numbers. Sums
/// along a row wait for one another, and seven of them wait no longer than one. `a` is room for
/// the means along the rows.
fn means(d: &[Seven], w: usize, h: usize, r: usize, a: &mut [Seven], out: &mut [Seven]) {
    let line = |(out, src): (&mut [Seven], &[Seven])| {
        let n = src.len();
        let mut count = r.min(n);
        let mut sum: [f64; 8] = std::array::from_fn(|p| src[..count].iter().map(|v| f64::from(v[p])).sum());
        for i in 0..n {
            if i + r < n {
                (0..8).for_each(|p| sum[p] += f64::from(src[i + r][p]));
                count += 1;
            }
            if i > r {
                (0..8).for_each(|p| sum[p] -= f64::from(src[i - r - 1][p]));
                count -= 1;
            }
            out[i] = sum.map(|s| (s / count as f64) as f32);
        }
    };
    a.par_chunks_mut(w).zip(d.par_chunks(w)).for_each(line);
    out.par_chunks_mut(w).enumerate().for_each(|(y, o)| {
        let (y0, y1, o) = (y.saturating_sub(r), (y + r + 1).min(h), o.as_flattened_mut());
        o.fill(0.0);
        for row in a[y0 * w..y1 * w].chunks_exact(w) {
            o.iter_mut().zip(row.as_flattened()).for_each(|(o, v)| *o += v);
        }
        o.iter_mut().for_each(|v| *v /= (y1 - y0) as f32);
    });
}

/// Where a photosite lies between the centres of `n` cells: the first of the two and how far on.
fn place(i: usize, n: usize) -> (usize, f32) {
    let mid = (CELL as f32 - 1.0) / 2.0;
    let t = ((i as f32 - mid) / CELL as f32).clamp(0.0, (n - 1) as f32);
    let a = (t as usize).min(n - 2);
    (a, t - a as f32)
}

/// What the areas say where the signal is lost in its noise.
struct Areas<'a> {
    cw: usize,
    ch: usize,
    /// How much of a photosite's colour the areas give, per cell.
    deep: &'a [f32],
    /// The colour kept for each cell.
    kept: &'a [[f32; 3]],
    /// Noise of a cell's mean, all colours together.
    floor: &'a [f32],
    /// [`place`] of every column.
    across: &'a [(usize, f32)],
}

impl Areas<'_> {
    /// Give one row its colour from the areas; `near` is the mean of each colour's photosites
    /// around every photosite of the row, one colour after the other.
    fn settle(&self, m: &Mosaic, y: usize, row: &mut [f32], near: &[f32]) {
        let (w, cw) = (row.len(), self.cw);
        let at_y = place(y, self.ch);
        for (x, o) in row.iter_mut().enumerate() {
            let at_x = self.across[x];
            let k = blend(|i| self.deep[i], cw, at_x, at_y);
            if k > 0.0 {
                let c = m.cfa.at(x, y);
                let to: [f32; 3] = std::array::from_fn(|c| blend(|i| self.kept[i][c], cw, at_x, at_y));
                let light = (near[x] + near[w + x] + near[2 * w + x] - to.iter().sum::<f32>()) / 3.0;
                let floor = blend(|i| self.floor[i], cw, at_x, at_y);
                let part = to.map(|v| v.max(0.0) + floor);
                *o += k * (to[c] + 3.0 * light * part[c] / part.iter().sum::<f32>() - *o);
            }
        }
    }
}

/// [`deepen`] with every mean taken over the whole picture, and photosites that are not numbers
/// left out of them.
fn deepen_plain(m: &Mosaic, estimate: &mut [f32], areas: &Areas, reach: usize) {
    let w = m.width;
    let est = &*estimate;
    let near: [Vec<f32>; 3] = std::array::from_fn(|c| {
        let part = |on: &(dyn Fn(usize) -> f32 + Sync)| {
            let pick = |i: usize| if m.cfa.at(i % w, i / w) == c && est[i].is_finite() { on(i) } else { 0.0 };
            box_mean(&(0..est.len()).into_par_iter().map(pick).collect::<Vec<_>>(), w, m.height, reach)
        };
        let (sum, n) = (part(&|i| est[i]), part(&|_| 1.0));
        sum.iter().zip(n).map(|(s, n)| s / n.max(1e-6)).collect()
    });
    estimate.par_chunks_mut(w).enumerate().for_each_init(
        || vec![0f32; 3 * w],
        |room, (y, row)| {
            for (c, to) in room.chunks_mut(w).enumerate() {
                to.copy_from_slice(&near[c][y * w..(y + 1) * w]);
            }
            areas.settle(m, y, row, room);
        },
    );
}

/// Rows worked on by one thread in one go.
const BAND: usize = 64;

/// Where the signal is lost in its noise no photosite tells a colour of its own: there the areas
/// give the colour, and only brightness is drawn finer than them. Every value must be a number.
///
/// The brightness is the mean of each colour's photosites around a photosite: a mean along rows,
/// then down them, with the sums taken in the order [`box_mean`] takes them, so both ways give
/// the same numbers. Here the three colours run along a row in one pass, only the few rows at
/// hand are kept, rows that no deep cell touches are left out, and how many photosites of a
/// colour a stretch holds is known from the filter pattern.
fn deepen(m: &Mosaic, estimate: &mut [f32], areas: &Areas, reach: usize) {
    let (w, h) = (m.width, m.height);
    // Rows with a deep cell above or below; no photosite of any other row is touched.
    let has: Vec<bool> = areas.deep.chunks(areas.cw).map(|row| row.iter().any(|d| *d > 0.0)).collect();
    let touched: Vec<bool> = (0..h).map(|y| has[place(y, areas.ch).0] || has[place(y, areas.ch).0 + 1]).collect();
    if !touched.iter().any(|t| *t) {
        return;
    }
    // The part of a stretch along a row that each colour's photosites take, for each of the six
    // rows of the filter pattern.
    let ones = vec![1f32; w];
    let mut parts = vec![0f32; CELL * 3 * w];
    parts.chunks_mut(3 * w).enumerate().for_each(|(y, to)| along_row(&m.cfa, &ones, y, reach, to));
    // A band changes its rows while others read theirs, so what a band needs of the rows beyond
    // it is taken first: the sums along the `reach` rows above and the `reach` below.
    let beyond = |b: usize| {
        let (from, to) = (b * BAND, ((b + 1) * BAND).min(h));
        (from.saturating_sub(reach)..from).chain(to..(to + reach).min(h))
    };
    let est = &*estimate;
    let edges: Vec<Vec<f32>> = (0..h.div_ceil(BAND))
        .into_par_iter()
        .map(|b| {
            if !touched[b * BAND..((b + 1) * BAND).min(h)].iter().any(|t| *t) {
                return Vec::new();
            }
            let mut sums = vec![0f32; beyond(b).count() * 3 * w];
            sums.chunks_mut(3 * w).zip(beyond(b)).for_each(|(to, y)| along_row(&m.cfa, &est[y * w..(y + 1) * w], y, reach, to));
            sums
        })
        .collect();
    estimate.par_chunks_mut(BAND * w).enumerate().for_each(|(b, band)| {
        let (from, to) = (b * BAND, b * BAND + band.len() / w);
        if !touched[from..to].iter().any(|t| *t) {
            return;
        }
        // The sums along the rows around the one at hand, each in the place of its number.
        let held = 2 * reach + 1;
        let mut sums = vec![0f32; held * 3 * w];
        let mut holds = vec![usize::MAX; held];
        let mut room = vec![0f32; 4 * w];
        for y in (from..to).filter(|y| touched[*y]) {
            let (y0, y1) = (y.saturating_sub(reach), (y + reach + 1).min(h));
            for yy in y0..y1 {
                let slot = yy % held;
                if holds[slot] != yy {
                    holds[slot] = yy;
                    let sums = &mut sums[slot * 3 * w..(slot + 1) * 3 * w];
                    match beyond(b).position(|e| e == yy) {
                        Some(e) => sums.copy_from_slice(&edges[b][e * 3 * w..(e + 1) * 3 * w]),
                        // A row of this band is read before it is changed: its own turn, the first
                        // to change it, comes no sooner than the first that needs it.
                        None => along_row(&m.cfa, &band[(yy - from) * w..(yy - from + 1) * w], yy, reach, sums),
                    }
                }
            }
            // Down the rows, as the mean of a whole picture takes them.
            let (near, part) = room.split_at_mut(3 * w);
            for (c, near) in near.chunks_mut(w).enumerate() {
                near.fill(0.0);
                part.fill(0.0);
                for yy in y0..y1 {
                    let (at, of) = ((yy % held * 3 + c) * w, (yy % CELL * 3 + c) * w);
                    near.iter_mut().zip(&sums[at..at + w]).for_each(|(o, v)| *o += v);
                    part.iter_mut().zip(&parts[of..of + w]).for_each(|(o, v)| *o += v);
                }
                let n = (y1 - y0) as f32;
                near.iter_mut().zip(&*part).for_each(|(s, k)| *s = (*s / n) / (*k / n).max(1e-6));
            }
            areas.settle(m, y, &mut band[(y - from) * w..(y - from + 1) * w], near);
        }
    });
}

/// For one row of numbers, the mean of each colour's photosites within `r` to either side of
/// every place, those of the other colours counted as 0: three rows, one for each colour.
///
/// The sums run along the row as [`box_mean`]'s do, in the same order, so the numbers are those
/// it would give for a picture of one colour's photosites.
fn along_row(cfa: &crate::Cfa, src: &[f32], y: usize, r: usize, out: &mut [f32]) {
    let n = src.len();
    // Both filter patterns repeat after six photosites.
    let colour: [usize; CELL] = std::array::from_fn(|x| cfa.at(x, y));
    // What a photosite adds to each colour's sum: itself to its own, 0 to the others.
    let of = |i: usize| -> [f64; 3] {
        let mut v = [0f64; 3];
        v[colour[i % CELL]] = f64::from(src[i]);
        v
    };
    let mut length = r.min(n);
    let mut sum: [f64; 3] = std::array::from_fn(|c| (0..length).map(|i| of(i)[c]).sum());
    for i in 0..n {
        if i + r < n {
            let v = of(i + r);
            (0..3).for_each(|c| sum[c] += v[c]);
            length += 1;
        }
        if i > r {
            let v = of(i - r - 1);
            (0..3).for_each(|c| sum[c] -= v[c]);
            length -= 1;
        }
        for c in 0..3 {
            // Nothing over a length is nothing, with its sign.
            out[c * n + i] = if sum[c] == 0.0 { sum[c] as f32 } else { (sum[c] / length as f64) as f32 };
        }
    }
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
    fn seven_means_at_once_are_the_means_of_each() {
        let (w, h) = (37, 23);
        let z = normals(w * h * 7, 11);
        let d: Vec<Seven> = (0..w * h).map(|i| std::array::from_fn(|p| if p < 7 { z[i * 7 + p] * 10f32.powi(p as i32 - 3) } else { 0.0 })).collect();
        for r in [1, 2, 4, 16, 40] {
            let [mut a, mut all] = [0; 2].map(|_| vec![[7f32; 8]; w * h]);
            means(&d, w, h, r, &mut a, &mut all);
            for p in 0..7 {
                let one = box_mean(&d.iter().map(|v| v[p]).collect::<Vec<_>>(), w, h, r);
                assert!(all.iter().zip(&one).all(|(a, b)| a[p].to_bits() == b.to_bits()), "reach {r}, number {p}");
            }
        }
    }

    /// Deep shadow in the lower part of a picture and in a corner, bright elsewhere: rows that
    /// no deep cell touches, and bands of rows that meet in and out of the shadow.
    #[test]
    fn the_short_way_to_a_colour_s_mean_gives_the_bits_of_the_long_one() {
        let s = 0.02;
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), XTRANS] {
            for (w, h) in [(288, 288), (150, 200), (13, 12), (12, 70)] {
                let mut m = scene(cfa, w, h, &NoiseModel::none(), 1).0;
                let noise = normals(w * h, 7);
                let dark = |x: usize, y: usize| y > h * 3 / 5 || (x < w / 4 && y < h / 6);
                m.data = (0..w * h)
                    .map(|i| {
                        let level = if dark(i % w, i / w) { 0.01 } else { 0.5 };
                        level * [0.9, 1.0, 0.6][cfa.at(i % w, i / w)] + s * noise[i]
                    })
                    .collect();
                let (mut short, mut long) = (m.data.clone(), m.data.clone());
                quiet_by(&m, &mut short, &|_, _| s * s, 1.0, false);
                quiet_by(&m, &mut long, &|_, _| s * s, 1.0, true);
                let differ = short.iter().zip(&long).filter(|(a, b)| a.to_bits() != b.to_bits()).count();
                assert_eq!(differ, 0, "{cfa:?} {w}×{h}: {differ} values differ");
                if w > 100 {
                    let moved = short.iter().zip(&m.data).filter(|(a, b)| a != b).count();
                    assert!(moved > w * h / 4 && moved < w * h * 3 / 4, "{cfa:?} {w}×{h}: {moved} changed");
                }
            }
        }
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
            quiet(&m, &mut after, &|_, _| s * s, 1.0);
            // Both ways to a colour's mean around a photosite give the same bits.
            let mut plain = before.clone();
            quiet_by(&m, &mut plain, &|_, _| s * s, 1.0, true);
            let differ = after.iter().zip(&plain).filter(|(a, b)| a.to_bits() != b.to_bits()).count();
            assert_eq!(differ, 0, "{cfa:?}: {differ} values differ from the plain way");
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
            // The sensor itself is 13 % unsure of the brightness of one such area.
            assert!(worst < 0.05, "{cfa:?}: brightness {worst}");
            let (a, b) = (a.iter().sum::<f32>(), b.iter().sum::<f32>());
            assert!((a / b - 1.0).abs() < 1e-3, "{cfa:?}: brightness of the whole: {a} {b}");
        }
    }
}

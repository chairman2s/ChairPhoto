//! Hold each colour's level through interpolation where noise is strong.
//!
//! The nets judge structure on a square-root scale. Where noise is as large as the signal, a
//! mean taken there is not the mean of the light, and shadows would come out darker and tinted.
//! The photosites that measured a colour know its local mean without that error, so in dark,
//! noisy areas the filled-in values are shifted to agree with them, in linear light. Where the
//! signal stands clear of the noise nothing is touched: there the nets know fine detail better
//! than an average does.

use crate::demosaic::Planes;
use crate::noise::{fit, NoiseModel, Samples};
use crate::{Cfa, Mosaic};
use rayon::prelude::*;

/// Side of the areas whose means are compared, a multiple of both colour patterns. Each is
/// taken together with its eight neighbours.
const SIDE: usize = 24;
/// Noise variance over signal² at which half the shift is applied: noise a tenth of the
/// signal, where the error is about a quarter of a percent.
const HALF: f32 = 0.03;
/// Shares below this are not worth the work: noise a seventeenth of the signal, an error under a
/// thousandth.
const LEAST: f32 = 0.1;

/// The noise of a frame from tiles scattered over it; all of it would cost as much as the
/// interpolation, and only its rough size matters here.
fn sampled_noise(m: &Mosaic) -> NoiseModel {
    const TILES: usize = 16;
    let (w, h) = (384.min(m.width), 96.min(m.height));
    if m.width * m.height <= TILES * w * h {
        return NoiseModel::measure(m);
    }
    let tiles: Vec<Samples> = (0..TILES)
        .into_par_iter()
        .map(|i| {
            // Whole pattern cells from the corner, so a tile has the frame's own pattern; 7
            // steps across per step down visits every column once.
            let x0 = (m.width - w) * (i * 7 % TILES) / (TILES - 1) / 6 * 6;
            let y0 = (m.height - h) * i / (TILES - 1) / 6 * 6;
            let data = (y0..y0 + h).flat_map(|y| &m.data[y * m.width + x0..][..w]).copied().collect();
            let camera = m.camera.clone();
            Samples::of(&Mosaic { width: w, height: h, data, cfa: m.cfa, wb: m.wb, cam_to_srgb: m.cam_to_srgb, iso: m.iso, camera })
        })
        .collect();
    fit(&tiles)
}

/// Noise variance of one colour in the block at `(x0, y0)`, from the median of its second
/// differences, which small bright detail does not move.
fn seen_noise(m: &Mosaic, x0: usize, y0: usize, c: usize) -> f32 {
    let step = if matches!(m.cfa, Cfa::Bayer(_)) { 2 } else { 6 };
    let mut d = [0f32; SIDE * 6];
    let mut n = 0;
    for y in y0..(y0 + 6).min(m.height) {
        let row = &m.data[y * m.width..(y + 1) * m.width];
        for x in x0.max(step)..(x0 + SIDE).min(m.width.saturating_sub(step)) {
            if m.cfa.at(x, y) == c {
                d[n] = (row[x - step] - 2.0 * row[x] + row[x + step]).abs();
                n += 1;
            }
        }
    }
    if n < 8 {
        return f32::INFINITY;
    }
    let median = *d[..n].select_nth_unstable_by(n / 2, f32::total_cmp).1;
    // For normal noise of variance 1 the median of the differences is 0.6745·√6.
    (median / 1.652).powi(2)
}

/// Shift the filled-in values of `out`, the interpolation of `m`, to the measured level.
pub(crate) fn hold(m: &Mosaic, out: &mut Planes) {
    let Some(level) = Level::of(m) else { return };
    let shifts = level.shifts(&level.filled(out));
    let w = m.width;
    for (c, plane) in out.rgb.iter_mut().enumerate() {
        plane.par_chunks_mut(w).enumerate().for_each(|(y, row)| shifts.shift(c, y, row));
    }
}

/// What the photosites of a frame measured, and where interpolation is to be held to it.
pub(crate) struct Level<'a> {
    m: &'a Mosaic,
    /// Areas of [`SIDE`] across and down.
    areas: [usize; 2],
    /// Per area and colour: the share of the shift to apply, and the most it can be.
    share: Vec<[(f32, f32); 3]>,
    /// The areas whose means count for one that is held.
    near: Vec<bool>,
    measured: Vec<Sums>,
}

/// By colour the sum of an area's samples and their number.
type Sums = [(f64, f64); 3];

/// Mean over an area and its neighbours; `None` without a finite sample.
fn mean(sums: &[Sums], [bw, bh]: [usize; 2], b: usize, c: usize) -> Option<f32> {
    let (bx, by) = (b % bw, b / bw);
    let (mut s, mut n) = (0.0, 0.0);
    for y in by.saturating_sub(1)..(by + 2).min(bh) {
        for x in bx.saturating_sub(1)..(bx + 2).min(bw) {
            s += sums[y * bw + x][c].0;
            n += sums[y * bw + x][c].1;
        }
    }
    (n > 0.0 && s.is_finite()).then(|| (s / n) as f32)
}

/// Every other row of cells is plenty for a mean, and both sides are taken from the same.
fn taken(y: usize) -> bool {
    y % 12 < 6
}

impl<'a> Level<'a> {
    /// `None` where the signal stands clear of the noise all over the frame.
    pub(crate) fn of(m: &'a Mosaic) -> Option<Level<'a>> {
        let noise = sampled_noise(m);
        let (w, h) = (m.width, m.height);
        let (bw, bh) = (w.div_ceil(SIDE), h.div_ceil(SIDE));
        // Six columns hold a whole period of either pattern.
        let colours = |y: usize| -> [usize; 6] { std::array::from_fn(|x| m.cfa.at(x, y)) };
        let gather = |f: &(dyn Fn(usize, &mut [Sums]) + Sync)| -> Vec<Sums> {
            let mut sums = vec![[(0.0, 0.0); 3]; bw * bh];
            sums.par_chunks_mut(bw).enumerate().for_each(|(by, row)| (by * SIDE..((by + 1) * SIDE).min(h)).for_each(|y| f(y, row)));
            sums
        };
        let measure = |y: usize, row: &mut [Sums], take: &dyn Fn(usize) -> bool| {
            let own = colours(y);
            for (bx, (line, sums)) in m.data[y * w..(y + 1) * w].chunks(SIDE).zip(row).enumerate() {
                if !take(bx) {
                    continue;
                }
                let mut six = [0f32; 6];
                for v in line.chunks(6) {
                    v.iter().zip(&mut six).for_each(|(v, s)| *s += v);
                }
                for (x, v) in six.iter().enumerate() {
                    sums[own[x]].0 += (v * m.wb[own[x]]) as f64;
                    sums[own[x]].1 += ((line.len() + 5 - x) / 6) as f64;
                }
            }
        };
        // One row of cells in four shows well enough where noise dominates.
        let rough = gather(&|y, row| {
            if y % SIDE < 6 {
                measure(y, row, &|_| true);
            }
        });
        // Per colour: the share of the shift to apply, and the most it can be. Averaging on a
        // square-root scale errs by a quarter of the noise variance over the signal; anything well
        // past that is texture falling unevenly on the filter places, which the nets got right.
        let share: Vec<[(f32, f32); 3]> = (0..bw * bh)
            .into_par_iter()
            .map(|b| {
                [0, 1, 2].map(|c| {
                    let Some(x) = mean(&rough, [bw, bh], b, c) else { return (0.0, 0.0) };
                    let raw = x / m.wb[c].max(1e-6);
                    // Without the scatter of sensitivities: that part grows with the signal.
                    let v = noise.read[c] + noise.gain[c] * raw.max(0.0);
                    let part = |v: f32| {
                        if raw <= 0.0 {
                            return if v > 0.0 { (1.0, f32::INFINITY) } else { (0.0, 0.0) };
                        }
                        let q = v / (raw * raw).max(1e-12);
                        let s = q * q / (q * q + HALF * HALF);
                        if s > LEAST { (s, (0.3 + 2.0 * q) * q * x) } else { (0.0, 0.0) }
                    };
                    // The frame's noise may be judged too high from a busy picture; the block has
                    // to show it as well.
                    if part(v).0 > 0.0 { part(v.min(1.3 * seen_noise(m, (b % bw) * SIDE, (b / bw) * SIDE, c))) } else { (0.0, 0.0) }
                })
            })
            .collect();
        let wanted: Vec<bool> = share.iter().map(|s| s.iter().any(|s| s.0 > 0.0)).collect();
        if !wanted.contains(&true) {
            return None;
        }
        let near: Vec<bool> = (0..bw * bh).map(|b| {
            let (bx, by) = (b % bw, b / bw);
            (by.saturating_sub(1)..(by + 2).min(bh)).any(|y| (bx.saturating_sub(1)..(bx + 2).min(bw)).any(|x| wanted[y * bw + x]))
        }).collect();
        let measured = gather(&|y, row| {
            if taken(y) {
                measure(y, row, &|bx| near[y / SIDE * bw + bx]);
            }
        });
        Some(Level { m, areas: [bw, bh], share, near, measured })
    }

    /// The side of the filter's cell, 2 or 6.
    pub(crate) fn cell(&self) -> usize {
        if matches!(self.m.cfa, Cfa::Bayer(_)) { 2 } else { 6 }
    }

    /// The sums of the filled-in values that count, for each area by colour, row and column of
    /// the filter's cell. The error differs between those places (red beside red, red at blue),
    /// which one shift per colour would leave as a mesh: each place is held on its own.
    fn filled(&self, out: &Planes) -> Vec<f32> {
        let Level { m, areas: [bw, bh], near, .. } = self;
        let (bw, bh, w, h) = (*bw, *bh, m.width, m.height);
        let cell = self.cell();
        let places = 3 * cell * cell;
        let mut filled = vec![0f32; bw * bh * places];
        filled.par_chunks_mut(bw * places).enumerate().for_each(|(by, row)| {
            for bx in (0..bw).filter(|bx| near[by * bw + bx]) {
                let sums = &mut row[bx * places..][..places];
                let x0 = bx * SIDE;
                for y in (by * SIDE..((by + 1) * SIDE).min(h)).filter(|y| taken(*y)) {
                    for c in 0..3 {
                        let line = &out.rgb[c][y * w + x0..y * w + (x0 + SIDE).min(w)];
                        // Six columns hold whole cells of either pattern.
                        let mut six = [0f32; 6];
                        let (whole, rest) = line.split_at(line.len() / 6 * 6);
                        for v in whole.chunks_exact(6) {
                            (0..6).for_each(|i| six[i] += v[i]);
                        }
                        rest.iter().zip(&mut six).for_each(|(v, s)| *s += v);
                        let sums = &mut sums[(c * cell + y % cell) * cell..][..cell];
                        six.iter().enumerate().for_each(|(i, v)| sums[i % cell] += v);
                    }
                }
            }
        });
        filled
    }

    /// How far each value is to be shifted, from what [`Level::filled`] says of the picture.
    pub(crate) fn shifts(&self, filled: &[f32]) -> Shifts {
        let Level { m, areas: [bw, bh], share, measured, .. } = self;
        let (bw, bh, w, h) = (*bw, *bh, m.width, m.height);
        let cell = self.cell();
        let places = 3 * cell * cell;
        // How many photosites of one place a run of the frame holds.
        let count = |from: usize, to: usize, place: usize| (to + cell - 1 - place) / cell - (from + cell - 1 - place) / cell;
        let mut shift = vec![0f32; bw * bh * places];
        shift.par_chunks_mut(places).enumerate().for_each(|(b, shift)| {
            let (bx, by) = (b % bw, b / bw);
            let (xs, ys) = (bx.saturating_sub(1)..(bx + 2).min(bw), by.saturating_sub(1)..(by + 2).min(bh));
            for (i, o) in shift.iter_mut().enumerate() {
                let (c, py, px) = (i / (cell * cell), i / cell % cell, i % cell);
                let (part, most) = share[b][c];
                if part == 0.0 || m.cfa.at(px, py) == c {
                    continue;
                }
                let sum: f64 = ys.clone().flat_map(|y| xs.clone().map(move |x| y * bw + x)).map(|b| filled[b * places + i] as f64).sum();
                let n = count(xs.start * SIDE, (xs.end * SIDE).min(w), px) * (ys.start * SIDE..(ys.end * SIDE).min(h)).filter(|y| taken(*y) && y % cell == py).count();
                if let (Some(level), true) = (mean(measured, [bw, bh], b, c), n > 0 && sum.is_finite()) {
                    *o = part * (level - (sum / n as f64) as f32).clamp(-most, most);
                }
            }
        });

        let columns = (0..w).map(|x| place(x, bw)).collect();
        Shifts { areas: [bw, bh], cell, shift, columns }
    }
}

/// The shift of each place of the filter's cell at the centre of every area.
pub(crate) struct Shifts {
    areas: [usize; 2],
    cell: usize,
    shift: Vec<f32>,
    columns: Vec<(usize, usize, f32)>,
}

/// The centres either side of a photosite, and how far it lies between them: the shifts are
/// spread from centre to centre, so no area's edge shows.
fn place(i: usize, n: usize) -> (usize, usize, f32) {
    let p = ((i as f32 + 0.5) / SIDE as f32 - 0.5).clamp(0.0, (n - 1) as f32);
    let a = p as usize;
    (a, (a + 1).min(n - 1), p - a as f32)
}

impl Shifts {
    /// Shift row `y` of the plane of colour `c`.
    pub(crate) fn shift(&self, c: usize, y: usize, row: &mut [f32]) {
        let Shifts { areas: [bw, bh], cell, shift, columns } = self;
        let (bw, bh, cell) = (*bw, *bh, *cell);
        let places = 3 * cell * cell;
        let (y0, y1, fy) = place(y, bh);
        let first = (c * cell + y % cell) * cell;
        let line: Vec<[f32; 6]> = (0..bw)
            .map(|b| {
                let at = |by: usize, x: usize| shift[(by * bw + b) * places + first + x % cell];
                std::array::from_fn(|x| at(y0, x) * (1.0 - fy) + at(y1, x) * fy)
            })
            .collect();
        if line.iter().flatten().all(|v| *v == 0.0) {
            return;
        }
        // Between two centres, which lie on borders of the cells, the shift runs straight;
        // it is zero where the photosite measured this colour itself.
        for (row, at) in row.chunks_mut(6).zip(columns.chunks(6)) {
            let (a, b) = (&line[at[0].0], &line[at[0].1]);
            if a.iter().chain(b).all(|v| *v == 0.0) {
                continue;
            }
            if let (Ok(row), Ok(at)) = (<&mut [f32; 6]>::try_from(&mut *row), <&[_; 6]>::try_from(at)) {
                for x in 0..6 {
                    row[x] += a[x] + (b[x] - a[x]) * at[x].2;
                }
            } else {
                row.iter_mut().zip(at).enumerate().for_each(|(x, (v, at))| *v += a[x] + (b[x] - a[x]) * at.2);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{frame, mesh, CFAS};
    use crate::{badpix, demosaic, highlights};

    /// Mean of each colour of the balanced mosaic.
    fn measured(m: &Mosaic) -> [f64; 3] {
        let mut sum = [(0f64, 0f64); 3];
        for (i, v) in m.data.iter().enumerate() {
            let c = m.cfa.at(i % m.width, i / m.width);
            sum[c] = (sum[c].0 + (v * m.wb[c]) as f64, sum[c].1 + 1.0);
        }
        sum.map(|(s, n)| s / n)
    }

    /// A dark tinted scene under noise two to four times as strong as the signal, values below
    /// black kept. `shapes`: 0 flat, 1 soft light and shade.
    fn dark(cfa: Cfa, (width, height): (usize, usize), shapes: f32) -> Mosaic {
        let mut m = frame(width, height, cfa, |x, y| {
            let l = 0.01 * (1.0 + 0.6 * shapes * (x / 40.0).sin() * (y / 31.0).cos());
            [1.4 * l, l, 0.6 * l]
        });
        let mut seed = 7u64;
        let mut uniform = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) as f32 + 0.5) / (1u64 << 31) as f32
        };
        for v in &mut m.data {
            let normal = (-2.0 * uniform().ln()).sqrt() * (std::f32::consts::TAU * uniform()).cos();
            *v += normal * (4e-4 + 0.01 * *v).sqrt();
        }
        m
    }

    #[test]
    fn filled_in_and_measured_places_do_not_form_a_mesh() {
        for cfa in CFAS {
            // Flat and noisy: only the mean over the whole frame settles below the noise.
            let side = if matches!(cfa, Cfa::Bayer(_)) { 2 } else { 6 };
            let m = dark(cfa, (1200, 1200), 0.0);
            let p = demosaic::interpolate(&m);
            for c in 0..3 {
                // What the photosites' own noise puts into a mean over one place of the cell.
                let noise = 0.022 * m.wb[c] / (1200.0 / side as f32) / [0.014, 0.01, 0.006][c];
                let (_, worst) = mesh(&p.rgb[c], m.width, side, 1200);
                assert!(worst < 1.5 * noise + 0.002, "{cfa:?} colour {c}: {worst}, noise explains {noise}");
            }
        }
    }

    #[test]
    fn fine_detail_under_mild_noise_is_not_spoilt() {
        for cfa in CFAS {
            // Small lights on a quiet dark ground: each falls on some filter places and not on
            // others, so the means of the places differ though the net is right.
            let scene = |x: f32, y: f32| {
                let (dx, dy) = ((x + 3.0 * (y / 29.0).floor()) % 31.0 - 15.0, y % 29.0 - 14.0);
                let l = 0.03 + 0.6 * (-(dx * dx + dy * dy) / 3.0).exp();
                [l, l, l]
            };
            let mut m = frame(480, 384, cfa, scene);
            let mut seed = 5u32;
            for v in &mut m.data {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                // Even noise with the variance of photons at a middling ISO.
                *v += ((seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * (12.0 * 2e-4 * *v).sqrt();
            }
            let error = |p: &Planes| -> f64 {
                let at = |i: usize| scene((i % m.width) as f32, (i / m.width) as f32);
                (0..m.data.len()).map(|i| (0..3).map(|c| ((p.rgb[c][i] - at(i)[c]) as f64).powi(2)).sum::<f64>()).sum()
            };
            let (bare, held) = (error(&demosaic::fill_in(&m)), error(&demosaic::interpolate(&m)));
            assert!(held < 1.2 * bare, "{cfa:?}: squared error {bare} became {held}");
        }
    }

    #[test]
    fn a_dark_noisy_flat_patch_comes_out_of_the_engine_without_a_mesh() {
        for cfa in CFAS {
            let side = if matches!(cfa, Cfa::Bayer(_)) { 2 } else { 6 };
            let m = dark(cfa, (480, 384), 0.0);
            let out = crate::develop(&m, &crate::Options { denoise: 1.0, ..Default::default() }).unwrap();
            for c in 0..3 {
                let plane: Vec<f32> = out.rgb.iter().skip(c).step_by(3).copied().collect();
                let (median, worst) = mesh(&plane, m.width, side, 48);
                assert!(median < 0.025 && worst < 0.08, "{cfa:?} colour {c}: {median}, worst {worst}");
            }
        }
    }

    #[test]
    fn every_stage_keeps_each_colours_mean_on_a_dark_noisy_frame() {
        let close = |a: [f64; 3], b: [f64; 3], what: &str| {
            (0..3).for_each(|c| assert!((b[c] / a[c] - 1.0).abs() < 0.01, "{what} colour {c}: {} to {}", a[c], b[c]))
        };
        for cfa in CFAS {
            let mut m = dark(cfa, (480, 384), 1.0);
            let start = measured(&m);
            badpix::repair(&mut m);
            close(start, measured(&m), "repair");
            highlights::rebuild(&mut m);
            close(start, measured(&m), "highlights");
            let p = demosaic::interpolate(&m);
            let whole = [0, 1, 2].map(|c| p.rgb[c].iter().map(|v| *v as f64).sum::<f64>() / p.rgb[c].len() as f64);
            close(start, whole, "interpolation");
        }
    }

    #[test]
    fn a_clean_picture_is_left_alone() {
        for cfa in CFAS {
            let m = frame(200, 150, cfa, |x, y| [0.3 + 0.2 * (x * y / 90.0).sin(), 0.3, 0.2 + 0.1 * (x / 2.0).cos()]);
            let (before, p) = (demosaic::fill_in(&m), demosaic::interpolate(&m));
            let most = (0..3).flat_map(|c| p.rgb[c].iter().zip(&before.rgb[c])).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
            assert!(most < 2e-3, "{cfa:?} moved by {most}");
        }
    }
}

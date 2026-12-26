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
use crate::Mosaic;
use rayon::prelude::*;

/// Side of the areas whose means are compared, a multiple of both colour patterns. Each is
/// taken together with its eight neighbours.
const SIDE: usize = 24;
/// Noise variance over signal² at which half the shift is applied: noise a tenth of the
/// signal, where the error is about a quarter of a percent.
const HALF: f32 = 0.01;
/// Shares below this are not worth the work.
const LEAST: f32 = 0.01;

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

/// Shift the filled-in values of `out`, the interpolation of `m`, to the measured level.
pub(crate) fn hold(m: &Mosaic, out: &mut Planes) {
    let noise = sampled_noise(m);
    let (w, h) = (m.width, m.height);
    let (bw, bh) = (w.div_ceil(SIDE), h.div_ceil(SIDE));
    // Six columns hold a whole period of either pattern.
    let colours = |y: usize| -> [usize; 6] { std::array::from_fn(|x| m.cfa.at(x, y)) };
    type Sums = [(f64, f64); 3];
    let gather = |f: &(dyn Fn(usize, &mut [Sums]) + Sync)| -> Vec<Sums> {
        let mut sums = vec![[(0.0, 0.0); 3]; bw * bh];
        sums.par_chunks_mut(bw).enumerate().for_each(|(by, row)| (by * SIDE..((by + 1) * SIDE).min(h)).for_each(|y| f(y, row)));
        sums
    };
    // Mean over a block and its neighbours; `None` without a finite sample.
    let mean = |sums: &[Sums], b: usize, c: usize| -> Option<f32> {
        let (bx, by) = (b % bw, b / bw);
        let (mut s, mut n) = (0.0, 0.0);
        for y in by.saturating_sub(1)..(by + 2).min(bh) {
            for x in bx.saturating_sub(1)..(bx + 2).min(bw) {
                s += sums[y * bw + x][c].0;
                n += sums[y * bw + x][c].1;
            }
        }
        (n > 0.0 && s.is_finite()).then(|| (s / n) as f32)
    };

    let measured = gather(&|y, row| {
        let own = colours(y);
        for (line, sums) in m.data[y * w..(y + 1) * w].chunks(SIDE).zip(row) {
            for (x, v) in line.iter().enumerate() {
                let c = own[x % 6];
                sums[c].0 += (v * m.wb[c]) as f64;
                sums[c].1 += 1.0;
            }
        }
    });
    let share: Vec<[f32; 3]> = (0..bw * bh)
        .into_par_iter()
        .map(|b| {
            [0, 1, 2].map(|c| {
                let Some(x) = mean(&measured, b, c) else { return 0.0 };
                let raw = x / m.wb[c].max(1e-6);
                // Without the scatter of sensitivities: that part grows with the signal.
                let q = (noise.read[c] + noise.gain[c] * raw.max(0.0)) / (raw * raw).max(1e-12);
                let s = if raw <= 0.0 && q > 0.0 { 1.0 } else { q * q / (q * q + HALF * HALF) };
                if s > LEAST { s } else { 0.0 }
            })
        })
        .collect();
    let wanted: Vec<bool> = share.iter().map(|s| s.iter().any(|s| *s > 0.0)).collect();
    if !wanted.contains(&true) {
        return;
    }
    let near = |b: usize| {
        let (bx, by) = (b % bw, b / bw);
        (by.saturating_sub(1)..(by + 2).min(bh)).any(|y| (bx.saturating_sub(1)..(bx + 2).min(bw)).any(|x| wanted[y * bw + x]))
    };
    let filled = gather(&|y, row| {
        let own = colours(y);
        let by = y / SIDE;
        for (bx, sums) in row.iter_mut().enumerate().filter(|(bx, _)| near(by * bw + bx)) {
            for (c, sum) in sums.iter_mut().enumerate() {
                let x0 = bx * SIDE;
                for (x, v) in out.rgb[c][y * w + x0..y * w + (x0 + SIDE).min(w)].iter().enumerate() {
                    if own[x % 6] != c {
                        sum.0 += *v as f64;
                        sum.1 += 1.0;
                    }
                }
            }
        }
    });
    let shift: Vec<[f32; 3]> = (0..bw * bh)
        .into_par_iter()
        .map(|b| {
            [0, 1, 2].map(|c| match share[b][c] {
                s if s > 0.0 => mean(&measured, b, c).zip(mean(&filled, b, c)).map_or(0.0, |(a, f)| s * (a - f)),
                _ => 0.0,
            })
        })
        .collect();

    // Spread between the centres of the blocks, so no block edge shows.
    let place = |i: usize, n: usize| -> (usize, usize, f32) {
        let p = ((i as f32 + 0.5) / SIDE as f32 - 0.5).clamp(0.0, (n - 1) as f32);
        let a = p as usize;
        (a, (a + 1).min(n - 1), p - a as f32)
    };
    let columns: Vec<(usize, usize, f32)> = (0..w).map(|x| place(x, bw)).collect();
    for (c, plane) in out.rgb.iter_mut().enumerate() {
        plane.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
            let own = colours(y);
            let (y0, y1, fy) = place(y, bh);
            let line: Vec<f32> =
                (0..bw).map(|b| shift[y0 * bw + b][c] * (1.0 - fy) + shift[y1 * bw + b][c] * fy).collect();
            if line.iter().all(|v| *v == 0.0) {
                return;
            }
            for (x, (v, (a, b, f))) in row.iter_mut().zip(&columns).enumerate() {
                if own[x % 6] != c {
                    *v += line[*a] * (1.0 - f) + line[*b] * f;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{frame, CFAS};
    use crate::{badpix, demosaic, highlights, Cfa};

    /// Mean of each colour of the balanced mosaic.
    fn measured(m: &Mosaic) -> [f64; 3] {
        let mut sum = [(0f64, 0f64); 3];
        for (i, v) in m.data.iter().enumerate() {
            let c = m.cfa.at(i % m.width, i / m.width);
            sum[c] = (sum[c].0 + (v * m.wb[c]) as f64, sum[c].1 + 1.0);
        }
        sum.map(|(s, n)| s / n)
    }

    /// A dark tinted scene with soft shapes, under noise two to four times as strong as the
    /// signal, values below black kept.
    fn dark(cfa: Cfa) -> Mosaic {
        let mut m = frame(480, 384, cfa, |x, y| {
            let l = 0.01 * (1.0 + 0.6 * (x / 40.0).sin() * (y / 31.0).cos());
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
    fn every_stage_keeps_each_colours_mean_on_a_dark_noisy_frame() {
        let close = |a: [f64; 3], b: [f64; 3], what: &str| {
            (0..3).for_each(|c| assert!((b[c] / a[c] - 1.0).abs() < 0.01, "{what} colour {c}: {} to {}", a[c], b[c]))
        };
        for cfa in CFAS {
            let mut m = dark(cfa);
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
            let mut p = demosaic::interpolate(&m);
            let before = p.clone();
            hold(&m, &mut p);
            let most = (0..3).flat_map(|c| p.rgb[c].iter().zip(&before.rgb[c])).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
            assert!(most < 2e-3, "{cfa:?} moved by {most}");
        }
    }
}

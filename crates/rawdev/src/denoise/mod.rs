//! Denoise on the mosaic, before any colour is interpolated.
//!
//! Every photosite is first put on a scale where noise has standard deviation 1 ([`vst`]), from
//! the noise measured in this frame ([`crate::noise`]) or from a map of what a burst merge left.
//! What comes out never differs from what went in by more than noise can explain, so a clean
//! photo passes through almost untouched and nothing is painted in that the sensor did not see.

mod patches;
mod vst;

use crate::noise::{lattice, NoiseModel};
use crate::{Cfa, Mosaic};
use rayon::prelude::*;
use vst::Curve;

/// What is known about the noise in a mosaic.
#[derive(Clone, Copy, Debug)]
pub struct Noise<'a> {
    pub model: NoiseModel,
    /// Variance left at each photosite, where it is not the model's (a merged burst).
    pub map: Option<&'a [f32]>,
}

impl Noise<'_> {
    /// One frame, straight from the sensor.
    pub fn frame(model: NoiseModel) -> Noise<'static> {
        Noise { model, map: None }
    }
}

/// How far, in standard deviations, a photosite may be moved: freely up to the first, never
/// past the second.
const FREE: f32 = 3.0;
const MOST: f32 = 5.0;

/// Remove noise from `m`. `strength` 0 = nothing, 1 = the measured amount; above 1 treats the
/// noise as that much stronger.
pub fn run(m: &Mosaic, noise: &Noise, strength: f32) -> Mosaic {
    if m.check().is_err() || !(strength > 0.0) || noise.map.is_some_and(|v| v.len() != m.data.len()) {
        return m.clone();
    }
    let curves = [0, 1, 2].map(|c| Curve::new(&noise.model, c));
    let [Some(r), Some(g), Some(b)] = curves else { return m.clone() };
    let curves = [r, g, b];
    let w = m.width;
    let mut stable: Vec<f32> = vec![0.0; m.data.len()];
    stable.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            *o = curves[m.cfa.at(x, y)].to(m.data[y * w + x]);
        }
    });
    let hard = strength.max(1.0);
    let unit = match noise.map {
        Some(map) => Some(local_unit(m, &noise.model, map, hard)),
        None if hard > 1.0 => Some(vec![hard; m.data.len()]),
        None => None,
    };
    if let Some(u) = &unit {
        stable.par_iter_mut().zip(u).for_each(|(v, u)| *v /= u);
    }
    let grid = patches::Grid { width: w, height: m.height, steps: lattice(&m.cfa) };
    let clean = patches::denoise(&stable, &grid);
    let mix = strength.min(1.0);
    let mut out = m.clone();
    out.data.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            let i = y * w + x;
            let u = unit.as_ref().map_or(1.0, |u| u[i]);
            let moved = limit(clean[i] - stable[i]) * mix;
            if moved != 0.0 && moved.is_finite() {
                *o = curves[m.cfa.at(x, y)].from((stable[i] + moved) * u);
            }
        }
    });
    out
}

/// Bend a correction so it never passes [`MOST`]; up to [`FREE`] it is left alone.
fn limit(d: f32) -> f32 {
    let (a, room) = (d.abs(), MOST - FREE);
    if a <= FREE {
        return d;
    }
    (FREE + room * (1.0 - (-(a - FREE) / room).exp())).copysign(d)
}

/// Noise of each photosite of a merged frame, on the model's stabilised scale, smoothed so that
/// dividing by it adds no texture of its own.
fn local_unit(m: &Mosaic, model: &NoiseModel, map: &[f32], hard: f32) -> Vec<f32> {
    let (w, h) = (m.width, m.height);
    let side = if matches!(m.cfa, Cfa::Bayer(_)) { 2 } else { 3 };
    let ratio: Vec<f32> = (0..w * h)
        .into_par_iter()
        .map(|i| {
            let v = map[i] / model.variance(m.cfa.at(i % w, i / w), m.data[i]).max(1e-14);
            if v.is_finite() {
                v.clamp(1e-3, 1e3)
            } else {
                1.0
            }
        })
        .collect();
    let smooth = box_mean(&ratio, w, h, side * 2);
    smooth.par_iter().map(|v| v.sqrt() * hard).collect()
}

/// Mean over a (2r+1)² window, shrunk at the edges.
pub(crate) fn box_mean(d: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let line = |src: &[f32], out: &mut [f32]| {
        let n = src.len();
        let mut count = r.min(n);
        let mut sum: f64 = src[..count].iter().map(|v| *v as f64).sum();
        for i in 0..n {
            if i + r < n {
                sum += src[i + r] as f64;
                count += 1;
            }
            if i > r {
                sum -= src[i - r - 1] as f64;
                count -= 1;
            }
            out[i] = (sum / count as f64) as f32;
        }
    };
    let mut a = vec![0f32; w * h];
    a.par_chunks_mut(w).zip(d.par_chunks(w)).for_each(|(o, s)| line(s, o));
    let mut out = vec![0f32; w * h];
    out.par_chunks_mut(w).enumerate().for_each(|(y, o)| {
        let (y0, y1) = (y.saturating_sub(r), (y + r + 1).min(h));
        for row in a[y0 * w..y1 * w].chunks_exact(w) {
            o.iter_mut().zip(row).for_each(|(o, v)| *o += v);
        }
        o.iter_mut().for_each(|v| *v /= (y1 - y0) as f32);
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::noise::tests::{scene, XTRANS};

    fn error(a: &Mosaic, b: &Mosaic) -> f32 {
        (a.data.iter().zip(&b.data).map(|(a, b)| (a - b).powi(2)).sum::<f32>() / a.data.len() as f32).sqrt()
    }

    fn model(gain: f32, read: f32) -> NoiseModel {
        NoiseModel { gain: [gain; 3], read: [read; 3], ..NoiseModel::none() }
    }

    #[test]
    fn noise_goes_and_the_picture_stays() {
        for cfa in [Cfa::Bayer([1, 0, 2, 1]), XTRANS] {
            let k = model(2e-3, 2e-5);
            let (noisy, clean) = scene(cfa, 192, 192, &k, 3);
            let out = run(&noisy, &Noise::frame(k), 1.0);
            let (before, after) = (error(&noisy, &clean), error(&out, &clean));
            assert!(after < 0.5 * before, "{cfa:?}: {before} -> {after}");
            assert_eq!(run(&noisy, &Noise::frame(k), 0.0).data, noisy.data);
        }
    }

    #[test]
    fn a_merged_frame_is_cleaned_by_its_own_map() {
        let k = model(2e-3, 2e-5);
        // A quarter of the variance everywhere, as four merged frames would leave.
        let quarter = model(5e-4, 5e-6);
        let (noisy, clean) = scene(Cfa::Bayer([0, 1, 1, 2]), 192, 192, &quarter, 9);
        let map: Vec<f32> =
            clean.data.iter().enumerate().map(|(i, v)| quarter.variance(noisy.cfa.at(i % 192, i / 192), *v)).collect();
        let by_map = error(&run(&noisy, &Noise { model: k, map: Some(&map) }, 1.0), &clean);
        let by_model = error(&run(&noisy, &Noise::frame(k), 1.0), &clean);
        assert!(by_map < 0.6 * error(&noisy, &clean) && by_map < by_model, "{by_map} {by_model}");
    }

    #[test]
    fn the_answer_does_not_depend_on_threads_and_odd_frames_do_not_panic() {
        let k = model(2e-3, 2e-5);
        let (noisy, _) = scene(XTRANS, 131, 97, &k, 5);
        let pool = |n| rayon::ThreadPoolBuilder::new().num_threads(n).build().unwrap();
        let one = pool(1).install(|| run(&noisy, &Noise::frame(k), 1.0));
        let four = pool(4).install(|| run(&noisy, &Noise::frame(k), 1.0));
        assert_eq!(one.data, four.data);
        let mut odd = scene(XTRANS, 17, 16, &k, 5).0;
        odd.data[40] = f32::NAN;
        odd.data[41] = f32::INFINITY;
        run(&odd, &Noise::frame(NoiseModel::measure(&odd)), 1.0);
        run(&odd, &Noise::frame(k), 2.0);
    }

    #[test]
    fn a_window_mean_is_right_at_the_edges() {
        let d: Vec<f32> = (0..20).map(|v| v as f32).collect();
        let m = box_mean(&d, 5, 4, 1);
        assert!((m[0] - (0.0 + 1.0 + 5.0 + 6.0) / 4.0).abs() < 1e-5);
        assert!((m[6] - 6.0).abs() < 1e-5 && (m[19] - (13.0 + 14.0 + 18.0 + 19.0) / 4.0).abs() < 1e-5);
    }
}

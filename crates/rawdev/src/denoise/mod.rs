//! Denoise on the mosaic, before any colour is interpolated.
//!
//! Every photosite is first put on a scale where noise has standard deviation 1 ([`vst`]), from
//! the noise measured in this frame ([`crate::noise`]) or from a map of what a burst merge left.
//! What comes out never differs from what went in by more than noise can explain, so a clean
//! photo passes through almost untouched and nothing is painted in that the sensor did not see.

mod even;
mod layers;
pub mod network;
mod patches;
pub mod small;
mod tint;
pub mod utnet;
mod vst;

use crate::noise::{lattice, NoiseModel};
use crate::{Cfa, Mosaic, Stop};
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

/// How far, in standard deviations, a photosite may be moved to a value that its neighbours did
/// not measure: freely up to the first, never past the second.
const FREE: f32 = 3.0;
const MOST: f32 = 5.0;
/// Side of the cells in which an estimate is compared with the sensor's brightness, a whole
/// number of every filter pattern; five cells, twice over, are averaged.
const CELL: usize = 12;
/// Half the side of the window that tells the level around a photosite, see [`Even`].
const AROUND: usize = 12;

/// Where the first estimate of the clean mosaic comes from.
#[derive(Clone, Copy, Default)]
pub enum Guess<'a> {
    /// `Small` with the built-in weights for this sensor's pattern, else patches.
    #[default]
    BuiltIn,
    /// Look-alike patches of the frame itself: no training.
    Patches,
    /// Patches, giving way to the engine's own network where noise drowns the picture
    /// ([`share`]). Patches alone if it was not trained for this sensor pattern.
    Small(&'a small::Small),
    /// A clean mosaic from elsewhere, in `Mosaic::data` units ([`network::estimate`]).
    Given(&'a [f32]),
}

/// Remove noise from `m`. `strength` 0 = nothing, 1 = the measured amount; above 1 treats the
/// noise as that much stronger.
pub fn run(m: &Mosaic, noise: &Noise, strength: f32) -> Mosaic {
    run_with(m, noise, strength, Guess::BuiltIn)
}

/// [`run`] from a network's first estimate. Its brightness and colour are held to the sensor's,
/// real detail it smoothed away is found in the difference and put back, and the result is
/// still bound by the noise.
pub fn run_with(m: &Mosaic, noise: &Noise, strength: f32, guess: Guess) -> Mosaic {
    run_unless(m, noise, strength, guess, &|| false).expect("nothing stops it")
}

/// [`run_with`], or `None` soon after `stop` says so.
pub fn run_unless(m: &Mosaic, noise: &Noise, strength: f32, guess: Guess, stop: Stop) -> Option<Mosaic> {
    let guess = match guess {
        Guess::BuiltIn => small::built_in(&m.cfa).map_or(Guess::Patches, Guess::Small),
        g => g,
    };
    if m.check().is_err() || !(strength > 0.0) || noise.map.is_some_and(|v| v.len() != m.data.len()) {
        return Some(m.clone());
    }
    let curves = [0, 1, 2].map(|c| Curve::new(&noise.model, c));
    let [Some(r), Some(g), Some(b)] = curves else { return Some(m.clone()) };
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
    // Divided by the noise left. Where a merge left more of it in one place than in the next, the
    // same grey would become two: see [`Even`].
    let even = noise.map.zip(unit.as_ref()).filter(|(_, u)| u.iter().any(|u| *u != 1.0)).map(|(_, u)| Even::new(m, &stable, u));
    let to = |i: usize, v: f32| even.as_ref().map_or_else(|| v / unit.as_ref().map_or(1.0, |u| u[i]), |e| e.to(i, v));
    let from = |i: usize, v: f32| even.as_ref().map_or_else(|| v * unit.as_ref().map_or(1.0, |u| u[i]), |e| e.from(i, v));
    if unit.is_some() {
        stable.par_iter_mut().enumerate().for_each(|(i, v)| *v = to(i, *v));
    }
    let shown = seen(m, &noise.model, unit.as_deref());
    // A merged frame gets as much care as its reference alone would: the less noise it has, the
    // more would stay in it otherwise, and a flat place came out rougher than from one frame.
    let seen = if noise.map.is_some() { seen(m, &noise.model, None) } else { shown.clone() };
    // Not on a clean photo, where a network would cost time for nothing one can see, and not
    // where a burst was merged: it learnt the noise of single frames.
    let allowed = |(i, seen): (usize, &f32)| {
        let across = w.div_ceil(CELL);
        let single = unit.as_ref().map_or(1.0, |u| u[i / across * CELL * w + i % across * CELL]);
        patches::ramp(*seen, 3.0, 5.0) * patches::ramp(single, 0.5, 0.9)
    };
    let network = match guess {
        Guess::Small(net) if net.suits(&m.cfa) => shown.iter().enumerate().map(allowed).collect(),
        _ => Vec::new(),
    };
    let grid = patches::Grid {
        width: w,
        height: m.height,
        steps: lattice(&m.cfa),
        shared: 1.0 + 2.0 * (noise.model.smoothed - 0.05).clamp(0.0, 0.5),
        seen,
        network,
        stop,
    };
    let stable = lift(&stable, &grid);
    let var = |i: usize, x: f32| {
        noise.model.variance(m.cfa.at(i % w, i / w), x) * unit.as_ref().map_or(1.0, |u| u[i] * u[i])
    };
    let first = match guess {
        Guess::Given(e) if e.len() == m.data.len() => {
            let e = level(m, e, &var);
            let put = |(i, v): (usize, &f32)| {
                let size = unit.as_ref().map_or(1.0, |u| u[i]);
                let u = curves[m.cfa.at(i % w, i / w)].to_mean(*v, size / hard);
                let u = to(i, u);
                if u.is_finite() {
                    u
                } else {
                    stable[i]
                }
            };
            Some(e.par_iter().enumerate().map(put).collect::<Vec<f32>>())
        }
        _ => None,
    };
    let mix = strength.min(1.0);
    // Averages over patches lie a little below their value's place on the scale, where the curve
    // bends; the network answers with the place itself.
    let light = |clean: &[f32], averaged: bool| -> Vec<f32> {
        let one = |(i, v): (usize, &f32)| {
            let (u, curve) = (unit.as_ref().map_or(1.0, |u| u[i]), &curves[m.cfa.at(i % w, i / w)]);
            let v = from(i, *v);
            if averaged {
                curve.from_mean(v, u / hard)
            } else {
                curve.from(v)
            }
        };
        clean.par_iter().enumerate().map(one).collect()
    };
    // Signal over noise around each photosite of a clean picture.
    let clear = |light: &[f32]| -> Vec<f32> {
        let near = box_mean(light, w, m.height, CELL / 2);
        near.par_iter().enumerate().map(|(i, l)| l / var(i, *l).sqrt()).collect()
    };
    // An estimate on the stabilised scale and in linear light, held to what the sensor says.
    let hold = |clean: &[f32], light: &[f32]| -> Vec<f32> {
        let back = doubt(&stable, clean, &grid);
        let mut out = m.data.clone();
        out.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
            for (x, o) in row.iter_mut().enumerate() {
                let i = y * w + x;
                // How much of the way from the sensor's value to the estimate, in linear light,
                // where a mixture of two unbiased values is unbiased.
                let mut way = (1.0 - back[i]) * mix;
                let moved = (clean[i] - stable[i]) * (1.0 - back[i]);
                // A photosite far off (hot, or hit by a cosmic ray) may go back to where its
                // neighbours are; a value none of them saw may not be made up.
                if moved.abs() > FREE {
                    let (lo, hi) = grid.around(&stable, x, y);
                    if clean[i] < lo - 2.0 || clean[i] > hi + 2.0 {
                        way *= limit(moved) / moved;
                    }
                }
                let to = light[i];
                if way > 0.0 && to.is_finite() {
                    *o = if o.is_finite() { *o + (to - *o) * way } else { to };
                }
            }
        });
        let mut out = level(m, &out, &var);
        even::even(m, &mut out, &grid, &var);
        out
    };
    let mut out = m.clone();
    if let Some(e) = first {
        // Lost detail is searched for where it can be told from noise.
        let clear = clear(&light(&e, true));
        let mut clean = patches::recover(&stable, &e, &grid);
        if stop() {
            return None;
        }
        clean.par_iter_mut().enumerate().for_each(|(i, c)| *c += (e[i] - *c) * clearness(clear[i], 0.7, 16.0));
        out.data = hold(&clean, &light(&clean, true));
        return Some(out);
    }
    let clean = patches::denoise(&stable, &grid);
    if stop() {
        return None;
    }
    let seen = light(&clean, true);
    out.data = hold(&clean, &seen);
    // For patches only: a network knows colours that no test on the frame can prove.
    tint::quiet(m, &mut out.data, &var, mix);
    if let (Guess::Small(net), true) = (guess, grid.network.iter().any(|n| *n > 0.0)) {
        let part = |(i, c): (usize, &f32)| {
            let (x, y) = (i % w, i / w);
            share(*c) * heavy(grid.seen(x, y)) * grid.network(x, y)
        };
        let share: Vec<f32> = clear(&seen).par_iter().enumerate().map(part).collect();
        let input = small::Input {
            width: w,
            height: m.height,
            cfa: m.cfa,
            stable: &stable,
            range: curves[1].to(1.0),
            unit: unit.as_deref(),
            whole: even.as_ref().map(|e| e.whole),
            share: &share,
            stop,
        };
        if let Some(e) = net.clean(&input) {
            let there = hold(&e, &light(&e, false));
            out.data.par_iter_mut().enumerate().for_each(|(i, o)| {
                if share[i] > 0.0 && there[i].is_finite() {
                    *o += (there[i] - *o) * share[i];
                }
            });
        }
    }
    if stop() {
        return None;
    }
    Some(out)
}

/// The network's part in a mixture with patches, by the local signal over its noise. Learnt from
/// 13 crops of real pairs by five cameras: patches hold fine detail better wherever they can see
/// it, the network knows what pictures look like where they cannot. The turning point is the
/// same for every camera and ISO. Never more than half, but for [`heavy`]: two different guesses
/// err less together.
fn share(clear: f32) -> f32 {
    clearness(clear, 0.7, 16.0).min(0.5)
}

/// Where the noise is as strong as in photos taken in the dark the network is the better guess of
/// the two, and gets up to 30 % more: 0.65 at most. Of 13 crops of real pairs, those of brighter
/// scenes lie at 6 to 11, those in the dark at 11 to 65.
fn heavy(seen: f32) -> f32 {
    1.0 + 0.3 * patches::ramp(seen, 12.0, 18.0)
}

/// 1 where the signal is less than `all` times its noise, 0 where it is more than `none` times,
/// even steps of the logarithm between.
fn clearness(clear: f32, all: f32, none: f32) -> f32 {
    // Black and below: nothing to see at all.
    if !(clear > all) {
        return 1.0;
    }
    ((none / clear).ln() / (none / all).ln()).max(0.0)
}

/// How strongly the noise in each [`CELL`] would show on a screen: its deviation in steps of 1/255
/// of an sRGB picture that was brightened by two stops, or by what brings its brightest parts to
/// white if that is more: a photo taken in the dark will be. Never so far that the cell clips.
/// About 1 for the cleanest cameras at base ISO, 10 and more at ISO 12800.
fn seen(m: &Mosaic, model: &NoiseModel, unit: Option<&[f32]>) -> Vec<f32> {
    let (w, h) = (m.width, m.height);
    let across = w.div_ceil(CELL);
    let means: Vec<f32> = (0..h.div_ceil(CELL) * across)
        .into_par_iter()
        .map(|i| {
            let (x, y) = (i % across * CELL, i / across * CELL);
            let (mut sum, mut n) = (0f32, 0f32);
            for row in y..(y + CELL).min(h) {
                for v in &m.data[row * w + x..row * w + (x + CELL).min(w)] {
                    if v.is_finite() {
                        sum += v;
                        n += 1.0;
                    }
                }
            }
            (sum / n.max(1.0)).max(0.0)
        })
        .collect();
    // Of means, since single photosites in the dark are bright by noise alone.
    let mut sorted = means.clone();
    let place = sorted.len() * 99 / 100;
    let bright = sorted.select_nth_unstable_by(place, f32::total_cmp).1.max(1e-4);
    let most = (1.0 / bright).max(4.0);
    let one = |(i, mean): (usize, &f32)| {
        let lift = (1.0 / mean).min(most);
        let steep = if lift * mean < 0.0031 { 12.92 } else { 0.44 * (lift * mean).powf(-0.583) };
        let noise = model.variance(1, *mean).sqrt() * unit.map_or(1.0, |u| u[i / across * CELL * w + i % across * CELL]);
        255.0 * lift * steep * noise
    };
    means.par_iter().enumerate().map(one).collect()
}

/// Raise lone values around and below black to the least their neighbours allow. Photon noise
/// falls to nothing there, so the stabilised scale makes a common dip in a dark area look ten
/// deviations deep, and every later step would keep it as detail: a black dot.
fn lift(d: &[f32], g: &patches::Grid) -> Vec<f32> {
    d.par_iter()
        .enumerate()
        .map(|(i, v)| {
            if *v < 1.0 {
                let lo = g.around(d, i % g.width, i / g.width).0;
                if lo.is_finite() && *v < lo - 3.0 {
                    return lo - 3.0;
                }
            }
            *v
        })
        .collect()
}

/// Where an estimate still misses the sensor by more than noise does, it is wrong there, not the
/// sensor: how far to go back towards the measured values, by as much as the miss proves.
fn doubt(noisy: &[f32], clean: &[f32], g: &patches::Grid) -> Vec<f32> {
    // Capped, so that a hot photosite says nothing about the ones around it.
    let miss: Vec<f32> = noisy.par_iter().zip(clean).map(|(n, c)| ((n - c) * (n - c)).min(16.0)).collect();
    // Pure noise in 49 photosites stays below this all but once in ten thousand; a wrong alarm
    // brings noise back, so it is set high.
    let most = 2.0 * g.shared;
    let mut miss = box_mean(&miss, g.width, g.height, 3);
    miss.par_iter_mut().for_each(|e| *e = if *e > most { 1.0 - most / *e } else { 0.0 });
    miss
}

/// Give an estimate the sensor's own brightness and colour over areas so wide that noise has
/// averaged out: whatever it drifts by there is its error, not the picture. `var` is the variance
/// of a photosite of a given brightness.
fn level(m: &Mosaic, estimate: &[f32], var: &(impl Fn(usize, f32) -> f32 + Sync)) -> Vec<f32> {
    let (w, h) = (m.width, m.height);
    let (cw, ch) = (w.div_ceil(CELL), h.div_ceil(CELL));
    // Sum of the misses and their number, per colour and cell.
    let cells: Vec<[f32; 6]> = (0..cw * ch)
        .into_par_iter()
        .map(|cell| {
            let (cx, cy) = (cell % cw * CELL, cell / cw * CELL);
            let mut t = [0f32; 6];
            for y in cy..(cy + CELL).min(h) {
                for x in cx..(cx + CELL).min(w) {
                    let i = y * w + x;
                    let off = m.data[i] - estimate[i];
                    if off.is_finite() {
                        // One hot photosite must not tint the dark area around it.
                        let most = 4.0 * var(i, estimate[i]).sqrt();
                        let c = m.cfa.at(x, y);
                        t[c] += off.clamp(-most, most);
                        t[3 + c] += 1.0;
                    }
                }
            }
            t
        })
        .collect();
    let wide = |k: usize| {
        let v: Vec<f32> = cells.iter().map(|t| t[k]).collect();
        box_mean(&box_mean(&v, cw, ch, 2), cw, ch, 2)
    };
    let off: [Vec<f32>; 3] = std::array::from_fn(|c| {
        wide(c).iter().zip(wide(3 + c)).map(|(s, n)| if n > 0.0 { s / n } else { 0.0 }).collect()
    });
    let place = |i: usize, n: usize| {
        let t = ((i as f32 + 0.5) / CELL as f32 - 0.5).clamp(0.0, (n - 1) as f32);
        let a = (t as usize).min(n.saturating_sub(2));
        (a, (a + 1).min(n - 1), t - a as f32)
    };
    let mut out = estimate.to_vec();
    out.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let (y0, y1, fy) = place(y, ch);
        for (x, o) in row.iter_mut().enumerate() {
            let (x0, x1, fx) = place(x, cw);
            let g = &off[m.cfa.at(x, y)];
            let (a, b) = (g[y0 * cw + x0], g[y0 * cw + x1]);
            let (c, d) = (g[y1 * cw + x0], g[y1 * cw + x1]);
            let top = a + (b - a) * fx;
            *o += top + (c + (d - c) * fx - top) * fy;
        }
    });
    out
}

/// Value between four cells of a picture `wide` cells across.
#[inline(always)]
fn blend(f: impl Fn(usize) -> f32, wide: usize, (x, fx): (usize, f32), (y, fy): (usize, f32)) -> f32 {
    let at = y * wide + x;
    let (a, b) = (f(at), f(at + 1));
    let (c, d) = (f(at + wide), f(at + wide + 1));
    let (top, low) = (a + (b - a) * fx, c + (d - c) * fx);
    top + (low - top) * fy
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

/// How a merged frame is brought to a noise of 1: as a whole by dividing its values, as if it were
/// a cleaner camera's. But the noise left by a merge also changes from place to place, and divided
/// by that, one grey would get as many brightnesses as there are frames in it: patches of one sky
/// would not be alike, and where the merge has a hole the noise would stay. So by what is left of
/// the ratio only the difference from the level around is divided.
struct Even {
    whole: f32,
    here: Vec<f32>,
    level: Vec<f32>,
}

impl Even {
    fn new(m: &Mosaic, d: &[f32], unit: &[f32]) -> Even {
        let whole = (unit.iter().map(|u| *u as f64).sum::<f64>() / unit.len().max(1) as f64) as f32;
        let here = unit.iter().map(|u| u / whole).collect();
        let level = around(m, &d.iter().map(|v| v / whole).collect::<Vec<f32>>());
        Even { whole, here, level }
    }

    fn to(&self, i: usize, v: f32) -> f32 {
        self.level[i] + (v / self.whole - self.level[i]) / self.here[i]
    }

    fn from(&self, i: usize, v: f32) -> f32 {
        (self.level[i] + (v - self.level[i]) * self.here[i]) * self.whole
    }
}

/// Per photosite the mean of `d` in its own colour over a window of [`AROUND`].
fn around(m: &Mosaic, d: &[f32]) -> Vec<f32> {
    let w = m.width;
    let mut out = vec![0f32; d.len()];
    for c in 0..3 {
        let of = |v: &(dyn Fn(f32) -> f32 + Sync)| {
            let one = |(i, x): (usize, &f32)| if m.cfa.at(i % w, i / w) == c && x.is_finite() { v(*x) } else { 0.0 };
            box_mean(&d.par_iter().enumerate().map(one).collect::<Vec<f32>>(), w, m.height, AROUND)
        };
        let (sum, n) = (of(&|v| v), of(&|_| 1.0));
        out.par_iter_mut().enumerate().filter(|(i, _)| m.cfa.at(i % w, i / w) == c).for_each(|(i, o)| {
            if n[i] > 1e-4 {
                *o = sum[i] / n[i];
            }
        });
    }
    out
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
    fn noise_of_a_photo_taken_in_the_dark_counts_as_seen() {
        // Some five electrons at its brightest: next to black after two stops, but nobody leaves
        // it at that.
        let model = NoiseModel { gain: [2e-4; 3], read: [1e-7; 3], ..NoiseModel::none() };
        let cfa = Cfa::Bayer([0, 1, 1, 2]);
        let (mut m, _) = scene(cfa, 240, 240, &NoiseModel::none(), 1);
        let shown = |m: &Mosaic| {
            let mut s = seen(m, &model, None);
            s.sort_by(f32::total_cmp);
            s[s.len() / 2]
        };
        let bright = shown(&m);
        m.data.iter_mut().for_each(|v| *v *= 1e-3);
        let dark = shown(&m);
        assert!(dark > 10.0 && dark > 2.0 * bright, "{bright} {dark}");
        m.data.fill(0.0);
        assert!(shown(&m).is_finite());
    }

    #[test]
    fn noise_goes_and_the_picture_stays() {
        for cfa in [Cfa::Bayer([1, 0, 2, 1]), XTRANS] {
            let k = model(2e-3, 2e-5);
            let (noisy, clean) = scene(cfa, 192, 192, &k, 3);
            let out = run_with(&noisy, &Noise::frame(k), 1.0, Guess::Patches);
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
        let by_map = error(&run_with(&noisy, &Noise { model: k, map: Some(&map) }, 1.0, Guess::Patches), &clean);
        let by_model = error(&run_with(&noisy, &Noise::frame(k), 1.0, Guess::Patches), &clean);
        assert!(by_map < 0.6 * error(&noisy, &clean) && by_map < by_model, "{by_map} {by_model}");
    }

    /// Where a frame was left out of the merge in a small place, all of the noise is still there.
    #[test]
    fn a_hole_in_a_merge_comes_out_as_smooth_as_the_rest() {
        let k = model(2e-3, 2e-5);
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), XTRANS] {
            let hole = |i: usize| (i % 192 % 48).abs_diff(24).pow(2) + (i / 192 % 48).abs_diff(24).pow(2) < 64;
            let (mut m, _) = scene(cfa, 192, 192, &NoiseModel::none(), 5);
            let grey = |i: usize| [0.2, 0.3, 0.15][cfa.at(i % 192, i / 192)];
            let map: Vec<f32> = (0..192 * 192).map(|i| k.variance(1, grey(i)) * if hole(i) { 1.0 } else { 0.12 }).collect();
            let z = crate::noise::tests::normals(192 * 192, 21);
            (0..192 * 192).for_each(|i| m.data[i] = grey(i) + z[i] * map[i].sqrt());
            let out = run_with(&m, &Noise { model: k, map: Some(&map) }, 1.0, Guess::Patches);
            let left = |d: &[f32]| {
                let of = (0..192 * 192).filter(|i| hole(*i)).map(|i| (d[i] - grey(i)).powi(2));
                (of.clone().sum::<f32>() / of.count() as f32).sqrt()
            };
            assert!(left(&out.data) < 0.3 * left(&m.data), "{cfa:?}: {} of {}", left(&out.data), left(&m.data));
        }
    }

    #[test]
    fn a_dark_merged_frame_keeps_its_brightness() {
        // Dark enough that a built-in network has its full share; the map says a third of the
        // frame's own noise on the left and all of it on the right.
        let k = model(2e-3, 2e-5);
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), XTRANS] {
            let (_, mut clean) = scene(cfa, 288, 288, &NoiseModel::none(), 5);
            clean.data.iter_mut().for_each(|v| *v = 0.006);
            let part = |i: usize| if i % 288 < 144 { 1.0 / 3.0 } else { 1.0 };
            let map: Vec<f32> = (0..288 * 288).map(|i| k.variance(1, 0.006) * part(i)).collect();
            let mut noisy = clean.clone();
            let z = crate::noise::tests::normals(288 * 288, 8);
            noisy.data.iter_mut().zip(z).zip(&map).for_each(|((v, z), m)| *v += z * m.sqrt());
            let out = run_with(&noisy, &Noise { model: k, map: Some(&map) }, 1.0, Guess::BuiltIn);
            assert!(error(&out, &clean) < 0.35 * error(&noisy, &clean), "{cfa:?}");
            for side in [0, 144] {
                let mean = |m: &Mosaic| {
                    let one = |y: usize| m.data[y * 288 + side..][..144].iter().map(|v| *v as f64).sum::<f64>();
                    (0..288).map(one).sum::<f64>() / (288.0 * 144.0)
                };
                let (is, was) = (mean(&out), mean(&noisy));
                assert!((is / was - 1.0).abs() < 0.02, "{cfa:?} from column {side}: {was} -> {is}");
            }
        }
    }

    #[test]
    fn an_estimate_is_held_to_the_sensor_and_gets_its_detail_back() {
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), XTRANS] {
            let k = model(2e-4, 1e-6);
            let (noisy, clean) = scene(cfa, 192, 192, &k, 11);
            // A network that shifts colours and smooths the lower half's texture away.
            let mut e = scene(cfa, 192, 192, &NoiseModel::none(), 1).0;
            for (i, v) in e.data.iter_mut().enumerate() {
                let (x, y) = (i % 192, i / 192);
                let flat = 0.01 + 0.6 * (x as f32 / 192.0).powi(2);
                *v = if y > 96 { flat * [0.6, 1.0, 0.7][cfa.at(x, y)] } else { *v } * [1.1, 1.0, 0.9][cfa.at(x, y)];
            }
            let out = run_with(&noisy, &Noise::frame(k), 1.0, Guess::Given(&e.data));
            let (net, plain, ours) = (error(&e, &clean), error(&noisy, &clean), error(&out, &clean));
            // Even after a network that erased every texture, close to as good as not denoising.
            assert!(ours < 0.3 * net && ours < 1.2 * plain, "{cfa:?}: network {net}, noisy {plain}, ours {ours}");
        }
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
    fn the_built_in_network_cleans_a_plain_picture() {
        let k = model(2e-3, 2e-5);
        for cfa in [Cfa::Bayer([1, 0, 2, 1]), XTRANS] {
            let (mut clean, _) = scene(cfa, 240, 240, &NoiseModel::none(), 1);
            for (i, v) in clean.data.iter_mut().enumerate() {
                *v = (0.05 + 0.3 * (i % 240) as f32 / 240.0) * if i / 240 > 120 { 0.5 } else { 1.0 };
            }
            let mut noisy = clean.clone();
            let z = crate::noise::tests::normals(240 * 240, 4);
            for (v, z) in noisy.data.iter_mut().zip(z) {
                *v += z * k.variance(1, *v).sqrt();
            }
            let out = run(&noisy, &Noise::frame(k), 1.0);
            let (before, after) = (error(&noisy, &clean), error(&out, &clean));
            assert!(after < 0.35 * before, "{cfa:?}: {before} -> {after}");
        }
    }

    #[test]
    fn a_dip_below_black_leaves_no_dot() {
        let k = model(6e-3, 3e-5);
        let cfa = Cfa::Bayer([0, 1, 1, 2]);
        let (mut noisy, _) = scene(cfa, 96, 96, &k, 7);
        for v in noisy.data.iter_mut() {
            *v = 0.05 + (*v - 0.05).clamp(-0.02, 0.02);
        }
        noisy.data[40 * 96 + 41] = -0.09;
        let out = run(&noisy, &Noise::frame(k), 1.0);
        assert!(out.data[40 * 96 + 41] > 0.02, "{}", out.data[40 * 96 + 41]);
    }

    #[test]
    fn deep_shadows_keep_their_brightness() {
        // A camera at its highest ISO, and areas whose signal is a fifth of the noise and up.
        let k = NoiseModel { gain: [1.2e-2; 3], read: [1.7e-4; 3], ..NoiseModel::none() };
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), XTRANS] {
            for clean in [0.003, 0.008, 0.02] {
                let mut m = scene(cfa, 288, 288, &NoiseModel::none(), 1).0;
                let z = crate::noise::tests::normals(288 * 288, 8);
                m.data.iter_mut().zip(z).for_each(|(v, z)| *v = clean + z * k.variance(1, clean).sqrt());
                for guess in [Guess::Patches, Guess::BuiltIn, Guess::Given(&vec![clean * 0.8; 288 * 288])] {
                    let out = run_with(&m, &Noise::frame(k), 1.0, guess);
                    for c in 0..3 {
                        let sum = |d: &[f32]| -> f64 {
                            d.iter().enumerate().filter(|(i, _)| cfa.at(i % 288, i / 288) == c).map(|(_, v)| *v as f64).sum()
                        };
                        let ratio = sum(&out.data) / sum(&m.data);
                        assert!((ratio - 1.0).abs() < 0.01, "{cfa:?}, {clean}, colour {c}: {ratio}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_black_frame_stays_black_through_every_stage() {
        // Half of its values lie below zero; cutting them off anywhere would leave a grey veil.
        let sigma = 0.013;
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), XTRANS] {
            let mut frames: Vec<Mosaic> = (0..3)
                .map(|k| {
                    let mut m = scene(cfa, 288, 288, &NoiseModel::none(), 1).0;
                    m.data = crate::noise::tests::normals(288 * 288, 40 + k).iter().map(|z| z * sigma).collect();
                    m
                })
                .collect();
            let mean = |m: &Mosaic| -> [f32; 3] {
                let mut t = [[0f64; 2]; 3];
                m.data.iter().enumerate().for_each(|(i, v)| {
                    let c = cfa.at(i % 288, i / 288);
                    t[c][0] += *v as f64;
                    t[c][1] += 1.0;
                });
                t.map(|t| (t[0] / t[1]) as f32 / sigma)
            };
            let same = |what: &str, a: [f32; 3], b: [f32; 3]| {
                assert!((0..3).all(|c| (a[c] - b[c]).abs() < 0.02), "{cfa:?} {what}: {a:?} {b:?}");
            };
            for f in &mut frames {
                let before = mean(f);
                crate::badpix::repair(f);
                crate::highlights::rebuild(f);
                same("bad pixels and highlights", before, mean(f));
            }
            let model = NoiseModel { gain: [1.2e-2; 3], read: [sigma * sigma; 3], ..NoiseModel::none() };
            for guess in [Guess::Patches, Guess::BuiltIn] {
                same("denoise", mean(&frames[0]), mean(&run_with(&frames[0], &Noise::frame(model), 1.0, guess)));
            }
            let merged = crate::burst::Burst::new(&frames, Some(0)).unwrap().merged;
            let of = [0, 1, 2].map(|c| frames.iter().map(|f| mean(f)[c]).sum::<f32>() / 3.0);
            // Weighted by what each area of a frame is worth, so close to the plain mean only.
            let got = mean(&merged.mosaic);
            assert!((0..3).all(|c| (got[c] - of[c]).abs() < 0.03), "{cfa:?} burst: {got:?} {of:?}");
            let noise = Noise { model, map: Some(&merged.grain) };
            same("denoised burst", got, mean(&run(&merged.mosaic, &noise, 1.0)));
        }
    }

    #[test]
    fn places_of_one_colour_agree_in_the_dark() {
        // The same high ISO; a plain dark wall. Without `even` the patches
        // leave Bayer rows 7.3 % apart (1.1 % with it) and X-Trans rows 0.7 % (0.3 %).
        let k = NoiseModel { gain: [1.2e-2; 3], read: [1.7e-4; 3], ..NoiseModel::none() };
        let clean = 0.02;
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), XTRANS] {
            let mut m = scene(cfa, 288, 288, &NoiseModel::none(), 1).0;
            let z = crate::noise::tests::normals(288 * 288, 8);
            m.data.iter_mut().zip(z).for_each(|(v, z)| *v = clean + z * k.variance(1, clean).sqrt());
            for guess in [Guess::Patches, Guess::BuiltIn] {
                let out = run_with(&m, &Noise::frame(k), 1.0, guess);
                // Greens in even rows against greens in odd rows, over areas of 24 photosites.
                let (mut sum, mut n) = (0.0, 0.0);
                for (cx, cy) in (0..144).map(|i| (i % 12 * 24, i / 12 * 24)) {
                    let mut t = [[0f32; 2]; 2];
                    for (x, y) in (0..576).map(|i| (cx + i % 24, cy + i / 24)) {
                        if cfa.at(x, y) == 1 {
                            t[y % 2][0] += out.data[y * 288 + x];
                            t[y % 2][1] += 1.0;
                        }
                    }
                    sum += (t[0][0] / t[0][1] - t[1][0] / t[1][1]).abs() / clean;
                    n += 1.0;
                }
                let apart = sum / n;
                let most = if cfa == XTRANS { 0.005 } else { 0.02 };
                assert!(apart < most, "{cfa:?}: {apart}");
            }
        }
    }

    #[test]
    fn work_follows_what_can_be_seen() {
        // Full wells of 100 000 electrons and of 400: base ISO, and very dark.
        for (electrons, low, high) in [(1e5, 0.3, 1.4), (400.0, 5.0, 40.0)] {
            let k = model(1.0 / electrons, 1.0 / electrons / electrons);
            let (m, _) = scene(Cfa::Bayer([0, 1, 1, 2]), 240, 192, &k, 4);
            let seen = seen(&m, &k, None);
            assert_eq!(seen.len(), 20 * 16);
            assert!(seen.iter().all(|s| (low..high).contains(s)), "{electrons}: {seen:?}");
            // Half the noise by the map, half as visible.
            let half = super::seen(&m, &k, Some(&vec![0.5; 240 * 192]));
            assert!(seen.iter().zip(&half).all(|(a, b)| (a / b - 2.0).abs() < 1e-3));
        }
    }

    #[test]
    fn a_window_mean_is_right_at_the_edges() {
        let d: Vec<f32> = (0..20).map(|v| v as f32).collect();
        let m = box_mean(&d, 5, 4, 1);
        assert!((m[0] - (0.0 + 1.0 + 5.0 + 6.0) / 4.0).abs() < 1e-5);
        assert!((m[6] - 6.0).abs() < 1e-5 && (m[19] - (13.0 + 14.0 + 18.0 + 19.0) / 4.0).abs() < 1e-5);
    }
}

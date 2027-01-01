//! Denoise on the mosaic, before any colour is interpolated.
//!
//! Every photosite is first put on a scale where noise has standard deviation 1 ([`vst`]), from
//! the noise measured in this frame ([`crate::noise`]) or from a map of what a burst merge left.
//! What comes out never differs from what went in by more than noise can explain, so a clean
//! photo passes through almost untouched and nothing is painted in that the sensor did not see.

pub(crate) mod even;
pub(crate) mod layers;
pub mod network;
pub(crate) mod patches;
pub mod small;
mod tint;
pub mod utnet;
pub(crate) mod vst;

use crate::gpu::{Gpu, Held};
use crate::noise::{lattice, NoiseModel};
use crate::{Cfa, Mosaic, Stop};
use rayon::prelude::*;
use crate::wide::wide;
use vst::{Curve, Lanes, Tables, LANES};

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
pub(crate) const CELL: usize = 12;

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
    match made(m, noise, strength, guess, None, stop)? {
        Made::Here(m) => Some(m),
        Made::There(_) => None,
    }
}

/// [`run_unless`] in place, with the slowest steps on a graphics card; `None` as well once that
/// fails. What the card made is there still, for the next step.
pub(crate) fn run_over(m: &mut Mosaic, noise: &Noise, strength: f32, guess: Guess, gpu: Option<&Gpu>, stop: Stop) -> Option<Option<Held>> {
    match made(m, noise, strength, guess, gpu, stop)? {
        Made::Here(new) => {
            *m = new;
            Some(None)
        }
        Made::There(held) => {
            gpu?.fetch(&held, &mut m.data, stop)?;
            Some(Some(held))
        }
    }
}

/// A clean frame, or its values on the card.
enum Made {
    Here(Mosaic),
    There(Held),
}

fn made(m: &Mosaic, noise: &Noise, strength: f32, guess: Guess, gpu: Option<&Gpu>, stop: Stop) -> Option<Made> {
    let since = std::time::Instant::now();
    let guess = match guess {
        Guess::BuiltIn => small::built_in(&m.cfa).map_or(Guess::Patches, Guess::Small),
        g => g,
    };
    if m.check().is_err() || !(strength > 0.0) || noise.map.is_some_and(|v| v.len() != m.data.len()) {
        return Some(Made::Here(m.clone()));
    }
    // One curve per colour, the three made side by side.
    let mut curves: Vec<Option<Curve>> = (0..3).into_par_iter().map(|c| Curve::new(&noise.model, c)).collect();
    let (Some(b), Some(g), Some(r)) = (curves.pop().flatten(), curves.pop().flatten(), curves.pop().flatten()) else { return Some(Made::Here(m.clone())) };
    let curves = [r, g, b];
    let w = m.width;
    let hard = strength.max(1.0);
    let unit = match noise.map {
        Some(map) => Some(local_unit(m, &noise.model, map, hard)),
        None if hard > 1.0 => Some(vec![hard; m.data.len()]),
        None => None,
    };
    let tables = Tables::new(&curves);
    let scene = Scene::new(m, &noise.model, &tables, unit.as_deref(), hard, strength.min(1.0));
    let seen = seen(m, &noise.model, unit.as_deref());
    // Not on a clean photo, where a network would cost time for nothing one can see, and not
    // where a burst was merged: it learnt the noise of single frames.
    let allowed = |(i, seen): (usize, &f32)| {
        let across = w.div_ceil(CELL);
        let single = unit.as_ref().map_or(1.0, |u| u[i / across * CELL * w + i % across * CELL]);
        patches::ramp(*seen, 3.0, 5.0) * patches::ramp(single, 0.5, 0.9)
    };
    let network = match guess {
        Guess::Small(net) if net.suits(&m.cfa) => seen.iter().enumerate().map(allowed).collect(),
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
    let held = |data: Vec<f32>| Mosaic { data, camera: m.camera.clone(), ..*m };
    // All of it on the card, but for merged bursts and whatever else has noise of its own.
    if let (Some(gpu), None, Guess::Small(_) | Guess::Patches) = (gpu, &unit, &guess) {
        let denoises = gpu.denoises(m);
        gpu.step("curves, and where noise shows", since, since.elapsed());
        if denoises {
            let net = match guess {
                Guess::Small(net) if grid.network.iter().any(|n| *n > 0.0) => Some(net),
                _ => None,
            };
            return gpu.denoise(m, &noise.model, &tables, curves[1].to(1.0), strength.min(1.0), &grid, net).map(Made::There);
        }
    }
    let stable = lift(&scene.stable(), &grid);
    // Of the photosite `i`. Its row and column without a division, which costs more than the
    // rest: half a photosite off, the product cannot round to another row.
    let across = 1.0 / w as f64;
    let var = |i: usize, x: f32| {
        let y = ((i as f64 + 0.5) * across) as usize;
        noise.model.variance(m.cfa.at(i - y * w, y), x) * unit.as_ref().map_or(1.0, |u| u[i] * u[i])
    };
    if let Guess::Given(e) = guess {
        if e.len() == m.data.len() {
            let e = scene.level(e.to_vec());
            let put = |(i, v): (usize, &f32)| {
                let size = unit.as_ref().map_or(1.0, |u| u[i]);
                let u = curves[m.cfa.at(i % w, i / w)].to_mean(*v, size / hard) / size;
                if u.is_finite() {
                    u
                } else {
                    stable[i]
                }
            };
            let e = e.par_iter().enumerate().map(put).collect::<Vec<f32>>();
            // Lost detail is searched for where it can be told from noise.
            let mut clear = scene.light(&e, true);
            scene.clear(&mut clear, &|_, _| ());
            let mut clean = patches::recover(&stable, &e, &grid);
            if stop() {
                return None;
            }
            clean.par_iter_mut().enumerate().for_each(|(i, c)| *c += (e[i] - *c) * clearness(clear[i], 0.7, 16.0));
            let mut out = scene.hold(&stable, &clean, &grid, true, None);
            even::even(m, &mut out, &grid, &|y, x, out| scene.variance(y, x, out));
            return Some(Made::Here(held(out)));
        }
    }
    let clean = match gpu {
        Some(gpu) => gpu.patches(&stable, &grid)?,
        None => patches::denoise(&stable, &grid),
    };
    if stop() {
        return None;
    }
    let net = match guess {
        Guess::Small(net) if grid.network.iter().any(|n| *n > 0.0) => Some(net),
        _ => None,
    };
    // What patches found, in linear light: kept where a network will be asked how clear it is.
    let mut seen = net.map(|_| vec![0f32; m.data.len()]);
    let mut out = scene.hold(&stable, &clean, &grid, true, seen.as_deref_mut());
    even::even(m, &mut out, &grid, &|y, x, out| scene.variance(y, x, out));
    // For patches only: a network knows colours that no test on the frame can prove.
    tint::quiet(m, &mut out, &var, scene.mix);
    if let (Some(net), Some(mut share)) = (net, seen) {
        // The signal over its noise, then the network's part by it.
        scene.clear(&mut share, &|y, row| scene.share(&grid, y, row));
        let input = small::Input {
            width: w,
            height: m.height,
            cfa: m.cfa,
            stable: &stable,
            range: curves[1].to(1.0),
            unit: unit.as_deref(),
            share: &share,
            stop,
        };
        let clean = match gpu {
            Some(gpu) => gpu.clean(net, &input),
            None => net.clean(&input),
        };
        if gpu.is_some_and(|g| g.fault().is_some()) {
            return None;
        }
        if let Some(e) = clean {
            let mut there = scene.hold(&stable, &e, &grid, false, None);
            even::even(m, &mut there, &grid, &|y, x, out| scene.variance(y, x, out));
            out.par_iter_mut().zip(&there).zip(&share).for_each(|((o, there), share)| {
                if *share > 0.0 && there.is_finite() {
                    *o += (there - *o) * share;
                }
            });
        }
    }
    if stop() {
        return None;
    }
    Some(Made::Here(held(out)))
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
    let (w, h) = (g.width, g.height);
    let one = |x: usize, y: usize| {
        let v = d[y * w + x];
        if v < 1.0 {
            let lo = g.around(d, x, y).0;
            if lo.is_finite() && v < lo - 3.0 {
                return lo - 3.0;
            }
        }
        v
    };
    // How far the eight neighbours of `around` reach.
    let [a, b] = g.steps;
    let steps = [(-1, -1), (-1, 0), (-1, 1), (0, -1), (0, 1), (1, -1), (1, 0), (1, 1)].map(|(i, j)| (i * a.0 + j * b.0, i * a.1 + j * b.1));
    let (rx, ry) = (steps.map(|s| s.0.unsigned_abs()).into_iter().max().unwrap_or(0), steps.map(|s| s.1.unsigned_abs()).into_iter().max().unwrap_or(0));
    let mut out = vec![0f32; d.len()];
    out.par_chunks_mut(w).enumerate().for_each(|(y, out)| {
        if y < ry || y + ry >= h || w <= 2 * rx {
            out.iter_mut().enumerate().for_each(|(x, o)| *o = one(x, y));
            return;
        }
        // Away from the border all eight are there, and a row is done at once.
        let n = w - 2 * rx;
        let near = steps.map(|(dx, dy)| &d[((y as isize + dy) * w as isize + rx as isize + dx) as usize..][..n]);
        lift_row(&near, &d[y * w + rx..][..n], &mut out[rx..rx + n]);
        for x in (0..rx).chain(w - rx..w) {
            out[x] = one(x, y);
        }
    });
    out
}

/// [`lift`] for photosites with all their neighbours: the second least of the eight, as
/// [`patches::Grid::around`] finds it.
#[inline(always)]
fn lift_all(near: &[&[f32]; 8], d: &[f32], out: &mut [f32]) {
    let n = out.len();
    let near = near.map(|r| &r[..n]);
    let d = &d[..n];
    for x in 0..n {
        let (mut least, mut next) = (f32::INFINITY, f32::INFINITY);
        for r in near {
            let v = r[x];
            let (first, second) = (v < least, v < next);
            next = if first {
                least
            } else if second {
                v
            } else {
                next
            };
            least = if first { v } else { least };
        }
        let v = d[x];
        out[x] = if v < 1.0 && next.abs() < f32::INFINITY && v < next - 3.0 { next - 3.0 } else { v };
    }
}
wide!(fn lift_row(near: &[&[f32]; 8], d: &[f32], out: &mut [f32]) = lift_all);

/// Rows worked on by one thread at a time: whole [`CELL`]s.
const BAND: usize = 4 * CELL;

/// The frame and what is known of its noise, for the steps that go through it row by row.
struct Scene<'a> {
    m: &'a Mosaic,
    model: &'a NoiseModel,
    /// Noise of each photosite on the stabilised scale, where it is not 1.
    unit: Option<&'a [f32]>,
    hard: f32,
    mix: f32,
    /// Rows after which the filters repeat.
    period: usize,
    /// Per row of a period, along the row: the curves, the filter colours, and the model's
    /// `read` and `gain` of each.
    lanes: Vec<Lanes<'a>>,
    colours: Vec<[usize; LANES]>,
    /// Where in a [`CELL`] each colour's photosites lie.
    places: Vec<[Vec<u8>; 3]>,
    read: Vec<[f32; LANES]>,
    gain: Vec<[f32; LANES]>,
}

/// One thread's rows.
#[derive(Default)]
struct Rows {
    windows: Windows,
    a: Vec<f32>,
    b: Vec<f32>,
    c: Vec<f32>,
    d: Vec<f32>,
}

impl Rows {
    fn of(w: usize) -> Rows {
        Rows { a: vec![0.0; w], b: vec![0.0; w], c: vec![0.0; w], d: vec![0.0; w], ..Default::default() }
    }
}

impl<'a> Scene<'a> {
    fn new(m: &'a Mosaic, model: &'a NoiseModel, tables: &'a Tables, unit: Option<&'a [f32]>, hard: f32, mix: f32) -> Self {
        let period = if matches!(m.cfa, Cfa::Bayer(_)) { 2 } else { 6 };
        let colours: Vec<[usize; LANES]> = (0..period).map(|y| std::array::from_fn(|x| m.cfa.at(x, y))).collect();
        Scene {
            m,
            model,
            unit,
            hard,
            mix,
            period,
            lanes: colours.iter().map(|c| Lanes::new(tables, *c)).collect(),
            places: colours.iter().map(|row| [0, 1, 2].map(|c| (0..CELL as u8).filter(|x| row[*x as usize] == c).collect())).collect(),
            read: colours.iter().map(|c| c.map(|c| model.read[c])).collect(),
            gain: colours.iter().map(|c| c.map(|c| model.gain[c])).collect(),
            colours,
        }
    }

    /// The frame on the scale where its noise has deviation 1.
    fn stable(&self) -> Vec<f32> {
        let w = self.m.width;
        let mut stable: Vec<f32> = vec![0.0; self.m.data.len()];
        stable.par_chunks_mut(w).zip(self.m.data.par_chunks(w)).enumerate().for_each(|(y, (row, data))| {
            vst::to_row(&self.lanes[y % self.period], data, row);
            if let Some(u) = self.unit {
                over(row, &u[y * w..][..w]);
            }
        });
        stable
    }

    /// The standard deviation of the noise of row `y`, were its true values `x`.
    fn deviation(&self, y: usize, x: &[f32], out: &mut [f32]) {
        let k = y % self.period;
        let unit = self.unit.map(|u| &u[y * self.m.width..][..x.len()]);
        deviation(&self.read[k], &self.gain[k], [self.model.prnu, self.model.spread()], x, unit, out);
    }

    /// The variance of the noise of the first photosites of row `y`, were their true values
    /// `x`: [`NoiseModel::variance`] times the square of the frame's own unit there.
    fn variance(&self, y: usize, x: &[f32], out: &mut [f32]) {
        let k = y % self.period;
        let unit = self.unit.map(|u| &u[y * self.m.width..][..x.len()]);
        variance(&self.read[k], &self.gain[k], [self.model.prnu, self.model.spread()], x, unit, out);
    }

    /// Row `y` of an estimate on the stabilised scale, in linear light. Averages over patches
    /// lie a little below their value's place on the scale, where the curve bends; a network
    /// answers with the place itself.
    fn light_row(&self, y: usize, clean: &[f32], averaged: bool, out: &mut [f32], s: &mut [Vec<f32>; 2]) {
        let lanes = &self.lanes[y % self.period];
        let w = out.len();
        let Some(unit) = self.unit.map(|u| &u[y * self.m.width..][..w]) else {
            // Then nothing was made harder either: noise of deviation 1.
            return if averaged { vst::from_mean_row(lanes, clean, out) } else { vst::from_row(lanes, clean, out) };
        };
        let [scaled, size] = s;
        scale(clean, unit, self.hard, &mut scaled[..w], &mut size[..w]);
        if averaged {
            vst::from_mean_sized_row(lanes, &scaled[..w], &size[..w], out);
        } else {
            vst::from_row(lanes, &scaled[..w], out);
        }
    }

    /// [`Scene::light_row`] of every row.
    fn light(&self, clean: &[f32], averaged: bool) -> Vec<f32> {
        let w = self.m.width;
        let mut out = vec![0f32; clean.len()];
        out.par_chunks_mut(w).zip(clean.par_chunks(w)).enumerate().for_each_init(
            || [vec![0f32; w], vec![0f32; w]],
            |s, (y, (out, clean))| self.light_row(y, clean, averaged, out, s),
        );
        out
    }

    /// Signal over noise around each photosite of a clean picture in linear light, in its
    /// place; every row is then given to `then`.
    fn clear(&self, light: &mut Vec<f32>, then: &(dyn Fn(usize, &mut [f32]) + Sync)) {
        let (w, h) = (self.m.width, self.m.height);
        let from = &light[..];
        let mut out = vec![0f32; from.len()];
        out.par_chunks_mut(BAND * w).enumerate().for_each_init(
            || Rows::of(w),
            |s, (band, out)| {
                s.windows.start(w, h, CELL / 2, band * BAND);
                for (y, out) in (band * BAND..).zip(out.chunks_exact_mut(w)) {
                    s.windows.row(y, |y, row| row.copy_from_slice(&from[y * w..][..w]), &mut s.a);
                    self.deviation(y, &s.a, &mut s.b);
                    ratio(&s.a, &s.b, out);
                    then(y, out);
                }
            },
        );
        *light = out;
    }

    /// The network's part at each photosite of row `y`, from how clear the picture is there.
    fn share(&self, g: &patches::Grid, y: usize, row: &mut [f32]) {
        for (cell, row) in row.chunks_mut(CELL).enumerate() {
            let (heavy, network) = (heavy(g.seen(cell * CELL, y)), g.network(cell * CELL, y));
            for c in row {
                *c = share(*c) * heavy * network;
            }
        }
    }

    /// An estimate on the stabilised scale (`averaged`: by patches), held to what the sensor
    /// says. `keep` is given the estimate in linear light.
    fn hold(&self, stable: &[f32], clean: &[f32], g: &patches::Grid, averaged: bool, keep: Option<&mut [f32]>) -> Vec<f32> {
        let (m, w, h) = (self.m, self.m.width, self.m.height);
        let cw = w.div_ceil(CELL);
        // Pure noise in 49 photosites stays below this all but once in ten thousand; a wrong
        // alarm brings noise back, so it is set high.
        let most = 2.0 * g.shared;
        let mut out = vec![0f32; m.data.len()];
        let mut cells = vec![[0f32; 6]; cw * h.div_ceil(CELL)];
        let band = |s: &mut (Rows, [Vec<f32>; 2]), band: usize, out: &mut [f32], cells: &mut [[f32; 6]], mut keep: Option<&mut [f32]>| {
            let (s, spare) = s;
            s.windows.start(w, h, 3, band * BAND);
            for (y, out) in (band * BAND..).zip(out.chunks_exact_mut(w)) {
                let at = y * w..(y + 1) * w;
                let (stable_row, clean_row, data) = (&stable[at.clone()], &clean[at.clone()], &m.data[at.clone()]);
                // Where an estimate still misses the sensor by more than noise does, it is wrong
                // there, not the sensor: how far to go back towards the measured values, by as
                // much as the miss proves. Capped, so that a hot photosite says nothing about
                // the ones around it.
                s.windows.row(y, |y, row| miss(&stable[y * w..][..w], &clean[y * w..][..w], row), &mut s.a);
                self.light_row(y, clean_row, averaged, &mut s.b, spare);
                // How much of the way from the sensor's value to the estimate, in linear light,
                // where a mixture of two unbiased values is unbiased.
                if ways(&s.a, most, self.mix, stable_row, clean_row, &mut s.c) {
                    // A photosite far off (hot, or hit by a cosmic ray) may go back to where its
                    // neighbours are; a value none of them saw may not be made up.
                    for x in 0..w {
                        let back = if s.a[x] > most { 1.0 - most / s.a[x] } else { 0.0 };
                        let moved = (clean_row[x] - stable_row[x]) * (1.0 - back);
                        if moved.abs() > FREE {
                            let (lo, hi) = g.around(stable, x, y);
                            if clean_row[x] < lo - 2.0 || clean_row[x] > hi + 2.0 {
                                s.c[x] *= limit(moved) / moved;
                            }
                        }
                    }
                }
                mixed(data, &s.b, &s.c, out);
                if let Some(keep) = keep.as_deref_mut() {
                    keep[(y - band * BAND) * w..][..w].copy_from_slice(&s.b);
                }
                self.misses(y, out, &mut cells[(y / CELL - band * (BAND / CELL)) * cw..][..cw], s);
            }
        };
        let rows = || (Rows::of(w), [vec![0f32; w], vec![0f32; w]]);
        let bands = out.par_chunks_mut(BAND * w).zip(cells.par_chunks_mut(BAND / CELL * cw)).enumerate();
        match keep {
            Some(keep) => bands.zip(keep.par_chunks_mut(BAND * w)).for_each_init(rows, |s, ((b, (out, cells)), keep)| band(s, b, out, cells, Some(keep))),
            None => bands.for_each_init(rows, |s, (b, (out, cells))| band(s, b, out, cells, None)),
        }
        self.settle(&mut out, &cells);
        out
    }

    /// What row `y` of an estimate misses the sensor by, added to the sums of its cells: per
    /// colour the misses, then their number.
    fn misses(&self, y: usize, estimate: &[f32], cells: &mut [[f32; 6]], s: &mut Rows) {
        let w = estimate.len();
        let colours = &self.colours[y % self.period];
        self.deviation(y, estimate, &mut s.d);
        // One hot photosite must not tint the dark area around it.
        capped(&self.m.data[y * w..][..w], estimate, &mut s.d, &mut s.c);
        // Each colour's sum in the order of its photosites; a cell does not wait for the last.
        let places = &self.places[y % self.period];
        for ((off, n), t) in s.d.chunks(CELL).zip(s.c.chunks(CELL)).zip(cells) {
            if off.len() < CELL {
                for (x, (off, n)) in off.iter().zip(n).enumerate() {
                    t[colours[x]] += off;
                    t[3 + colours[x]] += n;
                }
                continue;
            }
            for (c, places) in places.iter().enumerate() {
                let (mut sum, mut count) = (t[c], t[3 + c]);
                for &x in places {
                    sum += off[x as usize];
                    count += n[x as usize];
                }
                (t[c], t[3 + c]) = (sum, count);
            }
        }
    }

    /// Give an estimate the sensor's own brightness and colour over areas so wide that noise has
    /// averaged out: whatever it drifts by there is its error, not the picture.
    fn level(&self, mut estimate: Vec<f32>) -> Vec<f32> {
        let (w, h) = (self.m.width, self.m.height);
        let cw = w.div_ceil(CELL);
        let mut cells = vec![[0f32; 6]; cw * h.div_ceil(CELL)];
        cells.par_chunks_mut(cw).zip(estimate.par_chunks(CELL * w)).enumerate().for_each_init(
            || Rows::of(w),
            |s, (cy, (cells, rows))| {
                for (y, row) in (cy * CELL..).zip(rows.chunks_exact(w)) {
                    self.misses(y, row, cells, s);
                }
            },
        );
        self.settle(&mut estimate, &cells);
        estimate
    }

    /// The second half of [`Scene::level`]: from the sums of the misses per cell (per colour,
    /// then their number) to a shift of every photosite.
    fn settle(&self, estimate: &mut [f32], cells: &[[f32; 6]]) {
        let (w, h) = (self.m.width, self.m.height);
        let (cw, ch) = (w.div_ceil(CELL), h.div_ceil(CELL));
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
        let columns: Vec<(usize, usize, f32)> = (0..w).map(|x| place(x, cw)).collect();
        estimate.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
            let (y0, y1, fy) = place(y, ch);
            let colours = &self.colours[y % self.period];
            // The cells above and below, per colour.
            let lines: [(&[f32], &[f32]); 3] = std::array::from_fn(|c| (&off[c][y0 * cw..][..cw], &off[c][y1 * cw..][..cw]));
            for (row, columns) in row.chunks_mut(LANES).zip(columns.chunks(LANES)) {
                for ((o, &(x0, x1, fx)), colour) in row.iter_mut().zip(columns).zip(colours) {
                    let (above, below) = lines[*colour];
                    let (a, b) = (above[x0], above[x1]);
                    let (c, d) = (below[x0], below[x1]);
                    let top = a + (b - a) * fx;
                    *o += top + (c + (d - c) * fx - top) * fy;
                }
            }
        });
    }
}

/// `v / by`.
#[inline(always)]
fn over_all(v: &mut [f32], by: &[f32]) {
    v.iter_mut().zip(by).for_each(|(v, u)| *v /= u);
}
wide!(fn over(v: &mut [f32], by: &[f32]) = over_all);

/// `a / b`.
#[inline(always)]
fn ratio_all(a: &[f32], b: &[f32], out: &mut [f32]) {
    out.iter_mut().zip(a).zip(b).for_each(|((o, a), b)| *o = a / b);
}
wide!(fn ratio(a: &[f32], b: &[f32], out: &mut [f32]) = ratio_all);

/// An estimate and the noise's size as [`Curve::from_mean`] takes them: `clean · unit` and
/// `unit / hard`.
#[inline(always)]
fn scale_all(clean: &[f32], unit: &[f32], hard: f32, scaled: &mut [f32], size: &mut [f32]) {
    for (((s, z), c), u) in scaled.iter_mut().zip(size).zip(clean).zip(unit) {
        (*s, *z) = (c * u, u / hard);
    }
}
wide!(fn scale(clean: &[f32], unit: &[f32], hard: f32, scaled: &mut [f32], size: &mut [f32]) = scale_all);

/// `sqrt` of [`NoiseModel::variance`] along a row whose photosites have `read` and `gain` in
/// turn, times `unit`; `[prnu, spread]` are the model's.
#[inline(always)]
fn deviation_all(read: &[f32; LANES], gain: &[f32; LANES], [prnu, spread]: [f32; 2], x: &[f32], unit: Option<&[f32]>, out: &mut [f32]) {
    for (g, (out, x)) in out.chunks_mut(LANES).zip(x.chunks(LANES)).enumerate() {
        let unit = unit.map(|u| &u[g * LANES..][..out.len()]);
        for (k, (((o, x), read), gain)) in out.iter_mut().zip(x).zip(read).zip(gain).enumerate() {
            let x = if *x > 0.0 { *x } else { 0.0 };
            let var = (read + gain * x + prnu * x * x) * spread;
            *o = (var * unit.map_or(1.0, |u| u[k] * u[k])).sqrt();
        }
    }
}
wide!(fn deviation(read: &[f32; LANES], gain: &[f32; LANES], k: [f32; 2], x: &[f32], unit: Option<&[f32]>, out: &mut [f32]) = deviation_all);

/// [`NoiseModel::variance`] along a row whose photosites have `read` and `gain` in turn,
/// times the square of `unit`; `[prnu, spread]` are the model's.
#[inline(always)]
fn variance_all(read: &[f32; LANES], gain: &[f32; LANES], [prnu, spread]: [f32; 2], x: &[f32], unit: Option<&[f32]>, out: &mut [f32]) {
    for (g, (out, x)) in out.chunks_mut(LANES).zip(x.chunks(LANES)).enumerate() {
        let unit = unit.map(|u| &u[g * LANES..][..out.len()]);
        for (k, (((o, x), read), gain)) in out.iter_mut().zip(x).zip(read).zip(gain).enumerate() {
            let x = if *x > 0.0 { *x } else { 0.0 };
            let var = (read + gain * x + prnu * x * x) * spread;
            *o = var * unit.map_or(1.0, |u| u[k] * u[k]);
        }
    }
}
wide!(fn variance(read: &[f32; LANES], gain: &[f32; LANES], k: [f32; 2], x: &[f32], unit: Option<&[f32]>, out: &mut [f32]) = variance_all);

/// The squared miss of an estimate, capped at 16.
#[inline(always)]
fn miss_all(noisy: &[f32], clean: &[f32], out: &mut [f32]) {
    for ((o, n), c) in out.iter_mut().zip(noisy).zip(clean) {
        let q = (n - c) * (n - c);
        *o = if q < 16.0 { q } else { 16.0 };
    }
}
wide!(fn miss(noisy: &[f32], clean: &[f32], out: &mut [f32]) = miss_all);

/// How much of the way to the estimate each photosite goes, from the mean `miss` around it.
/// `true` if one of them is moved by more than [`FREE`].
#[inline(always)]
fn ways_all(miss: &[f32], most: f32, mix: f32, stable: &[f32], clean: &[f32], way: &mut [f32]) -> bool {
    let mut far = false;
    for (((way, e), n), c) in way.iter_mut().zip(miss).zip(stable).zip(clean) {
        let back = if *e > most { 1.0 - most / *e } else { 0.0 };
        *way = (1.0 - back) * mix;
        far |= ((c - n) * (1.0 - back)).abs() > FREE;
    }
    far
}
wide!(fn ways(miss: &[f32], most: f32, mix: f32, stable: &[f32], clean: &[f32], way: &mut [f32]) -> bool = ways_all);

/// The sensor's values, each gone `way` towards `to`.
#[inline(always)]
fn mixed_all(data: &[f32], to: &[f32], way: &[f32], out: &mut [f32]) {
    for (((o, v), to), way) in out.iter_mut().zip(data).zip(to).zip(way) {
        let (v, to, way) = (*v, *to, *way);
        let finite = v.abs() < f32::INFINITY;
        let there = if finite { v + (to - v) * way } else { to };
        *o = if way > 0.0 && to.abs() < f32::INFINITY { there } else { v };
    }
}
wide!(fn mixed(data: &[f32], to: &[f32], way: &[f32], out: &mut [f32]) = mixed_all);

/// What an estimate misses the sensor by, no more than four of the deviations in `off`, and 1
/// in `n`; nothing in both where it is not a number. `off` comes in as the deviations.
#[inline(always)]
fn capped_all(data: &[f32], estimate: &[f32], off: &mut [f32], n: &mut [f32]) {
    for (((off, n), v), e) in off.iter_mut().zip(n).zip(data).zip(estimate) {
        let (miss, most) = (v - e, 4.0 * *off);
        let finite = miss.abs() < f32::INFINITY;
        let within = if miss < -most {
            -most
        } else if miss > most {
            most
        } else {
            miss
        };
        (*off, *n) = if finite { (within, 1.0) } else { (0.0, 0.0) };
    }
}
wide!(fn capped(data: &[f32], estimate: &[f32], off: &mut [f32], n: &mut [f32]) = capped_all);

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

/// Mean over a (2r+1)² window, shrunk at the edges.
pub(crate) fn box_mean(d: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let mut out = vec![0f32; w * h];
    if w == 0 {
        return out;
    }
    // Bands of some 64 rows, but few enough that the rows read again where two meet cost little.
    let band = 64.max(8 * r);
    out.par_chunks_mut(band * w).enumerate().for_each_init(Windows::default, |s, (b, out)| {
        s.start(w, h, r, b * band);
        for (y, out) in (b * band..).zip(out.chunks_exact_mut(w)) {
            s.row(y, |y, row| row.copy_from_slice(&d[y * w..][..w]), out);
        }
    });
    out
}

/// Rows taken through [`across`] together.
const TOGETHER: usize = 8;

/// [`box_mean`] a row at a time, of a picture whose rows are made as they are needed: no more
/// than a few rows are held, and none of the picture is.
#[derive(Default)]
struct Windows {
    w: usize,
    h: usize,
    r: usize,
    /// The first row read, and how many were since.
    first: usize,
    read: usize,
    /// The means along the last rows read, as many as `slots`, each in the place its number
    /// from `first` gives it.
    ring: Vec<f32>,
    slots: usize,
    /// The rows being read, [`TOGETHER`] of them.
    rows: Vec<f32>,
    at: Vec<usize>,
}

impl Windows {
    /// Begin anew: rows of a `w`×`h` picture will be asked for in order, from `y` on.
    fn start(&mut self, w: usize, h: usize, r: usize, y: usize) {
        // What one row's window needs must outlast the reading of the next ones.
        let slots = (2 * r).div_ceil(TOGETHER) * TOGETHER + TOGETHER;
        self.ring.resize(slots * w, 0.0);
        self.rows.resize(TOGETHER * w, 0.0);
        (self.w, self.h, self.r, self.slots) = (w, h, r, slots);
        (self.first, self.read) = (y.saturating_sub(r), 0);
    }

    /// The means around the photosites of row `y`; `fill` writes a row of the picture.
    fn row(&mut self, y: usize, fill: impl Fn(usize, &mut [f32]), out: &mut [f32]) {
        let (w, r) = (self.w, self.r);
        let (y0, y1) = (y.saturating_sub(r), (y + r + 1).min(self.h));
        while self.first + self.read < y1 {
            let from = self.first + self.read;
            for (k, row) in self.rows.chunks_exact_mut(w).enumerate().take(self.h - from) {
                fill(from + k, row);
            }
            across(&self.rows, &mut self.ring[self.read % self.slots * w..][..TOGETHER * w], w, r);
            self.read += TOGETHER;
        }
        self.at.clear();
        self.at.extend((y0..y1).map(|row| (row - self.first) % self.slots * w));
        down(&self.ring, &self.at, out);
    }
}

/// The mean of up to `2r + 1` values along each of [`TOGETHER`] rows `w` long. A running sum,
/// which is a chain from one photosite to the next: side by side, the rows do not wait for
/// each other.
#[inline(always)]
fn across_all(rows: &[f32], out: &mut [f32], w: usize, r: usize) {
    let rows: [&[f32]; TOGETHER] = std::array::from_fn(|k| &rows[k * w..(k + 1) * w]);
    let mut count = r.min(w);
    let mut sum: [f64; TOGETHER] = std::array::from_fn(|k| rows[k][..count].iter().map(|v| *v as f64).sum());
    let mut outs = out.chunks_exact_mut(w);
    let mut outs: [&mut [f32]; TOGETHER] = std::array::from_fn(|_| outs.next().expect("a row for each"));
    let one = |i: usize, sum: &mut [f64; TOGETHER], count: &mut usize, outs: &mut [&mut [f32]; TOGETHER]| {
        if i + r < w {
            (0..TOGETHER).for_each(|k| sum[k] += rows[k][i + r] as f64);
            *count += 1;
        }
        if i > r {
            (0..TOGETHER).for_each(|k| sum[k] -= rows[k][i - r - 1] as f64);
            *count -= 1;
        }
        (0..TOGETHER).for_each(|k| outs[k][i] = (sum[k] / *count as f64) as f32);
    };
    // Where the window is whole there is nothing to ask.
    let (whole, end) = ((r + 1).min(w), w.saturating_sub(r).max((r + 1).min(w)));
    (0..whole).for_each(|i| one(i, &mut sum, &mut count, &mut outs));
    if whole < end {
        let by = count as f64;
        let add: [&[f32]; TOGETHER] = std::array::from_fn(|k| &rows[k][whole + r..end + r]);
        let sub: [&[f32]; TOGETHER] = std::array::from_fn(|k| &rows[k][whole - r - 1..end - r - 1]);
        let n = end - whole;
        let to = outs.each_mut().map(|o| &mut o[whole..end]);
        for i in 0..n {
            for k in 0..TOGETHER {
                sum[k] += add[k][i] as f64;
                sum[k] -= sub[k][i] as f64;
                to[k][i] = (sum[k] / by) as f32;
            }
        }
    }
    (end..w).for_each(|i| one(i, &mut sum, &mut count, &mut outs));
}
wide!(fn across(rows: &[f32], out: &mut [f32], w: usize, r: usize) = across_all);

/// The mean of the rows of `ring` that start at `at`, added in that order.
#[inline(always)]
fn down_all(ring: &[f32], at: &[usize], out: &mut [f32]) {
    // As many as fill the registers: each sum waits for its own last step only.
    const SOME: usize = 64;
    let (w, n) = (out.len(), at.len() as f32);
    let whole = w / SOME * SOME;
    for (i, out) in out[..whole].chunks_exact_mut(SOME).enumerate() {
        let mut sum = [0f32; SOME];
        for at in at {
            let row: &[f32; SOME] = ring[at + i * SOME..][..SOME].try_into().unwrap();
            for k in 0..SOME {
                sum[k] += row[k];
            }
        }
        for k in 0..SOME {
            out[k] = sum[k] / n;
        }
    }
    for (x, out) in out.iter_mut().enumerate().skip(whole) {
        let mut sum = 0f32;
        at.iter().for_each(|at| sum += ring[at + x]);
        *out = sum / n;
    }
}
wide!(fn down(ring: &[f32], at: &[usize], out: &mut [f32]) = down_all);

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

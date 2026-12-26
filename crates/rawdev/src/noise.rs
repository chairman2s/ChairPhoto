//! Blind noise model: how much a photosite's value scatters, measured from the frame itself.
//!
//! In sensor units the variance of one photosite is `read + gain·x + prnu·x²`: electronics,
//! photon counting, and pixel-to-pixel sensitivity. A second difference between photosites of
//! the same filter colour cancels flat areas, slopes and straight edges, so its variance in the
//! flattest blocks of each brightness is noise alone. No table per camera, no ISO needed.
//!
//! One frame seldom shows every brightness; [`Samples`] of many frames of one camera and ISO
//! can be fitted together, which is how a library calibrates its own cameras.

use crate::{Cfa, Mosaic};
use rayon::prelude::*;

/// Block side in photosites: a multiple of both colour patterns.
const BLOCK: usize = 24;
/// Second difference in two directions: noise gain of [-1 2 -1]⊗[-1 2 -1] is 6.
const W: [f32; 3] = [-1.0, 2.0, -1.0];
/// Σ of the filter's squared autocorrelation: neighbouring answers share photosites, so a
/// block of n answers knows its variance only as well as n / 3.78 independent ones.
const DOF_LOSS: f32 = 3.78;

/// Steps that lead from a photosite to the nearest ones with the same surroundings.
pub(crate) fn lattice(cfa: &Cfa) -> [(isize, isize); 2] {
    match cfa {
        Cfa::Bayer(_) => [(2, 0), (0, 2)],
        // X-Trans repeats after three pixels along each diagonal.
        Cfa::XTrans(_) => [(3, 3), (3, -3)],
    }
}

/// The variance of a photosite as a function of its true value (`Mosaic::data` units).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NoiseModel {
    /// Photon noise: variance per unit of signal, for R, G, B.
    pub gain: [f32; 3],
    /// Read noise: variance at black, for R, G, B.
    pub read: [f32; 3],
    /// Sensitivity scatter: variance per signal², all colours.
    pub prnu: f32,
    /// Noise seen between photosites two lattice steps apart over that one step apart, minus 1.
    /// 0 = independent photosites; above ~0.1 the camera has already smoothed its RAW.
    pub smoothed: f32,
}

impl NoiseModel {
    /// Variance of a photosite of filter colour `c` whose true value is `x`.
    #[inline]
    pub fn variance(&self, c: usize, x: f32) -> f32 {
        let x = x.max(0.0);
        (self.read[c] + self.gain[c] * x + self.prnu * x * x) * self.spread()
    }

    /// Neighbours that share noise differ by less than each of them is off: what the second
    /// difference misses on a camera that has smoothed its RAW.
    fn spread(&self) -> f32 {
        // Cameras that leave their RAW alone read up to 0.03.
        1.0 + (self.smoothed - 0.02).clamp(0.0, 1.0)
    }

    /// A frame known to be free of noise.
    pub fn none() -> Self {
        NoiseModel { gain: [0.0; 3], read: [0.0; 3], prnu: 0.0, smoothed: 0.0 }
    }

    /// Measure and fit one frame.
    pub fn measure(m: &Mosaic) -> Self {
        fit(&[Samples::of(m)])
    }
}

/// What one frame tells about its noise: variance at a set of brightnesses.
#[derive(Clone, Debug, Default)]
pub struct Samples {
    /// `(colour, mean, variance, blocks)`.
    points: Vec<(usize, f32, f32, f32)>,
    smoothed: f32,
}

struct Block {
    mean: f32,
    var: f32,
    dof: f32,
    /// Variance about the block's mean: noise and everything the scene has there.
    all: f32,
    /// Which block of the frame.
    place: u32,
}

impl Samples {
    pub fn of(m: &Mosaic) -> Samples {
        if m.check().is_err() {
            return Samples::default();
        }
        let near = blocks(m, 1);
        let mut points = Vec::new();
        // The first pass finds each brightness's variance; the second removes the slope of
        // the noise curve inside each group before looking at the scatter again.
        let mut model: Option<NoiseModel> = None;
        for _ in 0..2 {
            points = grouped(&near, model.as_ref());
            model = Some(fit_points(&points));
        }
        let model = model.unwrap_or_else(NoiseModel::none);
        let far = blocks(m, 2);
        // Asked only of blocks that hold noise and nothing else: any texture grows with the
        // distance at which photosites are compared, and would pass for shared noise.
        // All colours of a block are judged together, so that luck in one does not choose it.
        let mut at: std::collections::BTreeMap<u32, [f32; 4]> = Default::default();
        for (c, (near, far)) in near.iter().zip(&far).enumerate() {
            for (set, k) in [(near, 1), (far, 2)] {
                for b in set {
                    let noise = model.variance(c, b.mean).max(1e-14);
                    let t = at.entry(b.place).or_default();
                    t[k] += b.var / noise;
                    if k == 1 {
                        t[0] += b.all / noise;
                    }
                    t[3] += 1.0;
                }
            }
        }
        // Three colours, near and far.
        let mut flat: Vec<[f32; 4]> = at.into_values().filter(|t| t[3] == 6.0).collect();
        flat.sort_by(|a, b| a[0].total_cmp(&b[0]));
        // Where a camera smoothed its RAW hard, neighbours differ by little of the noise and even
        // a flat block looks rough beside that; but then all of them equally so, which texture
        // never is: the flattest tenth of real ones differ by half and more.
        let tenth = flat.len() / 10;
        if tenth >= 24 && flat[tenth][0] < (1.2 * flat[tenth / 10][0]).min(18.0) {
            flat.truncate(tenth);
        } else {
            // The flattest there are, and only if they are flat.
            flat.truncate((flat.len() / 20).max(24));
            flat.retain(|b| b[0] < 6.0);
        }
        // The middle one: beside an edge the wider comparison reaches across it.
        let mut ratio: Vec<f32> = flat.iter().map(|b| b[2] / b[1].max(1e-20)).collect();
        ratio.sort_by(f32::total_cmp);
        let smoothed = if ratio.len() >= 24 { (ratio[ratio.len() / 2] - 1.0).max(0.0) } else { 0.0 };
        Samples { points, smoothed }
    }
}

/// Mean and noise variance of every unclipped block, per filter colour. `reach` = lattice
/// steps between the photosites compared.
fn blocks(m: &Mosaic, reach: isize) -> [Vec<Block>; 3] {
    let (w, h) = (m.width, m.height);
    let [u, v] = lattice(&m.cfa).map(|(x, y)| (x * reach, y * reach));
    let margin = (u.0.abs() + v.0.abs()).max(u.1.abs() + v.1.abs()) as usize;
    let mut offs = [(0isize, 0f32); 9];
    for (i, o) in offs.iter_mut().enumerate() {
        let (a, b) = (i as isize / 3 - 1, i as isize % 3 - 1);
        let (dx, dy) = (a * u.0 + b * v.0, a * u.1 + b * v.1);
        *o = (dy * w as isize + dx, W[i / 3] * W[i % 3] / 6.0);
    }
    // A camera that cuts at black piles values up on its lowest one; their scatter is not noise.
    let least = |d: &[f32]| d.iter().copied().filter(|v| v.is_finite()).fold(f32::INFINITY, f32::min);
    let floor = m.data.par_chunks(w).map(least).reduce(|| f32::INFINITY, f32::min);
    // The pattern's colours for whole blocks: BLOCK is a multiple of both patterns.
    let colour: Vec<[u8; BLOCK]> =
        (0..BLOCK).map(|y| std::array::from_fn(|x| m.cfa.at(x, y) as u8)).collect();
    let rows: Vec<Vec<(usize, Block)>> = (0..h.div_ceil(BLOCK))
        .into_par_iter()
        .map(|by| {
            let (y0, y1) = ((by * BLOCK).max(margin), ((by + 1) * BLOCK).min(h.saturating_sub(margin)));
            // A block row at a time: the filter runs over whole lines, which is several times
            // faster than photosite by photosite.
            let mut sums = vec![[[0f64; 3]; 3]; w.div_ceil(BLOCK)];
            let mut counts = vec![[[0f32; 2]; 3]; w.div_ceil(BLOCK)];
            let (x0, x1) = (margin, w.saturating_sub(margin));
            let mut diff = vec![0f32; x1.saturating_sub(x0)];
            for y in if x0 < x1 { y0..y1 } else { 0..0 } {
                let from = |o: isize| {
                    let i = ((y * w + x0) as isize + o) as usize;
                    &m.data[i..i + (x1 - x0)]
                };
                let taps = offs.map(|(o, k)| (from(o), k));
                diff.fill(0.0);
                for (line, k) in taps {
                    diff.iter_mut().zip(line).for_each(|(d, v)| *d += k * v);
                }
                let line = from(0);
                for (bx, (sum, count)) in sums.iter_mut().zip(&mut counts).enumerate() {
                    let (a, b) = ((bx * BLOCK).max(x0), ((bx + 1) * BLOCK).min(x1));
                    for x in a..b {
                        let (c, s, d) = (colour[y % BLOCK][x % BLOCK] as usize, line[x - x0], diff[x - x0]);
                        if s < 0.97 && s > floor && d.is_finite() {
                            count[c][0] += 1.0;
                            sum[c][0] += s as f64;
                            sum[c][1] += (d * d) as f64;
                            sum[c][2] += (s * s) as f64;
                        } else {
                            count[c][1] += 1.0;
                        }
                    }
                }
            }
            let mut out = Vec::new();
            for (bx, (sum, count)) in sums.iter().zip(&counts).enumerate() {
                for c in 0..3 {
                    let ([n, cut], [sum, sq, all]) = (count[c], sum[c]);
                    if n >= 40.0 && cut < 0.01 * n {
                        let k = n as f64;
                        let (mean, var) = ((sum / k) as f32, (sq / k) as f32);
                        let all = (all / k - (sum / k).powi(2)) as f32;
                        let place = (by * w.div_ceil(BLOCK) + bx) as u32;
                        out.push((c, Block { mean, var, dof: n / DOF_LOSS, all, place }));
                    }
                }
            }
            out
        })
        .collect();
    let mut by_colour = [Vec::new(), Vec::new(), Vec::new()];
    for (c, b) in rows.into_iter().flatten() {
        by_colour[c].push(b);
    }
    by_colour
}

/// Blocks sorted into groups of like brightness, one variance each.
fn grouped(set: &[Vec<Block>; 3], model: Option<&NoiseModel>) -> Vec<(usize, f32, f32, f32)> {
    let mut points = Vec::new();
    for (c, blocks) in set.iter().enumerate() {
        let mut order: Vec<&Block> = blocks.iter().collect();
        order.sort_by(|a, b| a.mean.total_cmp(&b.mean));
        let size = (order.len() / 32).max(60);
        for group in order.chunks(size) {
            if group.len() < 24 {
                continue;
            }
            let mean = group.iter().map(|b| b.mean).sum::<f32>() / group.len() as f32;
            let expected = |x: f32| model.map_or(1.0, |m| m.variance(c, x).max(1e-14));
            let mut r: Vec<(f32, f32)> = group.iter().map(|b| (b.var / expected(b.mean), b.dof)).collect();
            if let Some(level) = flat_level(&mut r) {
                points.push((c, mean, level * expected(mean), group.len() as f32));
            }
        }
    }
    points
}

/// The variance of the flat blocks among `(variance, degrees of freedom)`, when an unknown part
/// of them holds texture as well.
///
/// Texture only ever adds, so the lowest blocks are the flat ones, but they are also the
/// luckiest. If a share `f` of the blocks is flat, the lowest `p` of all is the lowest `p/f` of
/// those, whose place in the χ² spread is known; the right `f` is the one for which several `p`
/// agree on one variance.
fn flat_level(r: &mut Vec<(f32, f32)>) -> Option<f32> {
    r.retain(|v| v.0.is_finite());
    if r.len() < 24 {
        return None;
    }
    r.sort_by(|a, b| a.0.total_cmp(&b.0));
    let dof = r.iter().map(|v| v.1).sum::<f32>() / r.len() as f32;
    let at = |p: f32| r[((p * r.len() as f32) as usize).min(r.len() - 1)].0;
    let mut best: Option<(f32, f32)> = None;
    for f in [1.0f32, 0.8, 0.6, 0.45, 0.33, 0.25, 0.18, 0.12, 0.08, 0.05, 0.03, 0.02] {
        // Too few blocks tell nothing about a small share.
        if f < 0.18 && f * r.len() as f32 <= 60.0 {
            break;
        }
        let logs = [0.08f32, 0.16, 0.3, 0.45, 0.6].map(|q| (at(q * f) / chi2_share(q, dof)).max(1e-20).ln());
        let mean = logs.iter().sum::<f32>() / logs.len() as f32;
        // The larger share wins a near tie: fewer flat blocks make a noisier estimate.
        let spread = logs.iter().map(|l| (l - mean).powi(2)).sum::<f32>().sqrt() + 0.02 / f;
        if best.is_none_or(|b| spread < b.0) {
            best = Some((spread, mean.exp()));
        }
    }
    best.map(|b| b.1)
}

/// The `p` quantile of a sample variance with `dof` degrees of freedom, true variance 1
/// (Wilson–Hilferty; the normal quantile is Abramowitz & Stegun 26.2.23).
fn chi2_share(p: f32, dof: f32) -> f32 {
    let q = p.min(1.0 - p).max(1e-6);
    let t = (-2.0 * q.ln()).sqrt();
    let z = t - (2.515_517 + 0.802_853 * t + 0.010_328 * t * t)
        / (1.0 + 1.432_788 * t + 0.189_269 * t * t + 0.001_308 * t * t * t);
    let z = if p < 0.5 { -z } else { z };
    let k = 2.0 / (9.0 * dof.max(1.0));
    (1.0 - k + z * k.sqrt()).max(0.05).powi(3)
}

/// One model for the frames given: one camera at one ISO.
pub fn fit(frames: &[Samples]) -> NoiseModel {
    let points: Vec<_> = frames.iter().flat_map(|f| f.points.iter().copied()).collect();
    let mut m = fit_points(&points);
    let mut v: Vec<f32> = frames.iter().filter(|f| !f.points.is_empty()).map(|f| f.smoothed).collect();
    v.sort_by(f32::total_cmp);
    m.smoothed = v.get(v.len() / 2).copied().unwrap_or(0.0);
    m
}

fn fit_points(points: &[(usize, f32, f32, f32)]) -> NoiseModel {
    if points.is_empty() {
        return NoiseModel::none();
    }
    // Every colour goes through the same amplifier, so one curve is fitted to all of them;
    // a camera that scales a channel digitally shows up as that channel's ratio to the curve.
    let mut scale = [1f32; 3];
    let mut k = [0f32; 3];
    for _ in 0..4 {
        k = curve(points, &scale);
        for (c, s) in scale.iter_mut().enumerate() {
            let mut r: Vec<(f32, f32)> =
                points.iter().filter(|p| p.0 == c).map(|p| (p.2 / eval(&k, p.1).max(1e-14), p.3)).collect();
            if r.is_empty() {
                continue;
            }
            r.sort_by(|a, b| a.0.total_cmp(&b.0));
            let half = r.iter().map(|v| v.1).sum::<f32>() / 2.0;
            let mut acc = 0.0;
            let mid = r
                .iter()
                .find(|v| {
                    acc += v.1;
                    acc >= half
                })
                .map_or(1.0, |v| v.0);
            // A scale of its own puts all of a colour's points off alike; points that disagree
            // among themselves show texture, not a scale, and so does more than twice the others'.
            let alike: f32 = r.iter().filter(|v| (v.0 / mid - 1.0).abs() < 0.12).map(|v| v.1).sum();
            if alike < half || !(0.5..2.0).contains(&mid) {
                *s = 1.0;
                continue;
            }
            // Under 12 % is within what texture does to the estimate: trust the shared curve.
            let l = mid.max(1e-6).ln();
            *s = (l.signum() * (l.abs() - 0.12).max(0.0)).exp();
        }
        if scale == [1.0; 3] {
            break;
        }
    }
    // `gain` is the value of one electron, and no sensor reads out more finely than about one:
    // a frame with nothing dark in it must not claim noise-free blacks.
    k[0] = k[0].max(k[1] * k[1]);
    NoiseModel {
        read: scale.map(|s| s * k[0]),
        gain: scale.map(|s| s * k[1]),
        prnu: k[2],
        ..NoiseModel::none()
    }
}

fn eval(k: &[f32; 3], x: f32) -> f32 {
    let x = x.max(0.0);
    k[0] + k[1] * x + k[2] * x * x
}

/// Non-negative `read, gain, prnu` through the points, by relative error; points above the
/// curve (texture) pull less than points below it.
fn curve(points: &[(usize, f32, f32, f32)], scale: &[f32; 3]) -> [f32; 3] {
    let floor = points.iter().map(|p| p.2).fold(f32::INFINITY, f32::min).max(1e-14);
    // Where most of a photo is texture, most points lie above the noise, each by another amount,
    // and a fit that starts among them stays there. So it starts from several levels.
    let mut level: Vec<f32> = points.iter().map(|p| p.2 / scale[p.0] / p.1.max(1e-4)).collect();
    level.sort_by(f32::total_cmp);
    // Noise is the least there can be: points that agree speak for a curve, points below it
    // speak against it.
    let score = |k: &[f32; 3]| -> f32 {
        let one = |p: &(usize, f32, f32, f32)| {
            let rel = p.2 / scale[p.0] / eval(k, p.1).max(1e-14) - 1.0;
            p.3.sqrt() * ((1.0 - (rel / 0.15).abs()).max(0.0) - 2.0 * (-rel - 0.15).clamp(0.0, 0.5))
        };
        points.iter().map(one).sum()
    };
    let find = |uneven: f32| {
        let plain = settle(points, scale, floor, None, uneven);
        let mut best = (score(&plain), plain);
        for at in [0.02, 0.1, 0.25, 0.5] {
            let start = level[((level.len() - 1) as f32 * at) as usize];
            let k = settle(points, scale, floor, Some(start), uneven);
            // The plain start wins a near tie.
            if score(&k) > best.0 + 0.05 * best.0.abs() {
                best = (score(&k), k);
            }
        }
        best
    };
    // Photosites differ in sensitivity by 1 % or so, never by 3; more is texture as a rule, and
    // would bend the curve down in the dark. But where a tenth more of the points agree on it,
    // and not just a few of them, something does scatter with the light, and a curve that leaves
    // it out reads far too little noise there. Texture reaches 10 % and more.
    let (even, uneven) = (find(1e-3), find(1e-2));
    let all: f32 = points.iter().map(|p| p.3.sqrt()).sum();
    if uneven.1[2] <= 1e-2 && uneven.0 > (1.1 * even.0).max(0.3 * all) {
        return uneven.1;
    }
    even.1
}

/// Fit again and again, each time by how well the last curve explains a point, beginning with
/// photon noise of a given gain or with every point alike. A curve that needs more than `uneven`
/// scatter of sensitivity (squared) has to fit twice as well.
fn settle(points: &[(usize, f32, f32, f32)], scale: &[f32; 3], floor: f32, gain: Option<f32>, uneven: f32) -> [f32; 3] {
    let pull = |p: &(usize, f32, f32, f32), fitted: f64| {
        let rel = (p.2 / scale[p.0]) as f64 / fitted - 1.0;
        let give = if rel > 0.0 { 0.05 } else { 0.15 };
        (p.3 as f64).sqrt() / fitted.powi(2) / (1.0 + (rel / give).powi(2))
    };
    let mut k = [floor, 0.0, 0.0];
    let mut weight: Vec<f64> = points
        .iter()
        .map(|p| match gain {
            Some(g) => pull(p, (g * p.1.max(1e-4)) as f64),
            None => (p.3 as f64).sqrt() / (p.2.max(1e-14) as f64).powi(2),
        })
        .collect();
    for _ in 0..12 {
        let mut best: Option<(f64, [f32; 3])> = None;
        // Non-negative least squares over three terms: try each subset, keep the best allowed.
        for subset in 1..8usize {
            let on: Vec<usize> = (0..3).filter(|i| subset >> i & 1 == 1).collect();
            let mut a = [[0f64; 4]; 3];
            for (p, w) in points.iter().zip(&weight) {
                let x = p.1.max(0.0) as f64;
                let (t, y) = ([1.0, x, x * x], (p.2 / scale[p.0]) as f64);
                for (r, i) in on.iter().enumerate() {
                    for (s, j) in on.iter().enumerate() {
                        a[r][s] += w * t[*i] * t[*j];
                    }
                    a[r][3] += w * t[*i] * y;
                }
            }
            let Some(sol) = solve(&mut a, on.len()) else { continue };
            if sol.iter().take(on.len()).any(|s| *s < 0.0) {
                continue;
            }
            let mut c = [0f32; 3];
            on.iter().enumerate().for_each(|(r, i)| c[*i] = sol[r] as f32);
            let err: f64 = points
                .iter()
                .zip(&weight)
                .map(|(p, w)| w * ((p.2 / scale[p.0] - eval(&c, p.1)) as f64).powi(2))
                .sum();
            // `gain` is one electron, and no camera's read noise passes some 35 of them; more is
            // texture. Not a ban: a frame that is all black shows no photon noise at all.
            let err = if c[0] > 1200.0 * c[1] * c[1] { 4.0 * err } else { err };
            let err = if c[2] > uneven { 4.0 * err } else { err };
            if best.is_none_or(|b| err < b.0) {
                best = Some((err, c));
            }
        }
        let Some((_, c)) = best else { break };
        k = c;
        for (p, w) in points.iter().zip(weight.iter_mut()) {
            *w = pull(p, eval(&k, p.1).max(floor * 0.1) as f64);
        }
    }
    k
}

/// Gauss–Jordan on the first `n` rows of `[A | b]`, after scaling to a unit diagonal.
fn solve(a: &mut [[f64; 4]; 3], n: usize) -> Option<[f64; 3]> {
    let mut d = [0f64; 3];
    for i in 0..n {
        if !(a[i][i] > 0.0 && a[i][i].is_finite()) {
            return None;
        }
        d[i] = a[i][i].sqrt();
    }
    for i in 0..n {
        (0..n).for_each(|j| a[i][j] /= d[i] * d[j]);
        a[i][3] /= d[i];
    }
    for i in 0..n {
        if a[i][i] < 1e-10 {
            return None;
        }
        let row = a[i];
        for (r, other) in a.iter_mut().enumerate().take(n) {
            if r != i {
                let f = other[i] / row[i];
                (0..4).for_each(|c| other[c] -= f * row[c]);
            }
        }
    }
    let mut out = [0.0; 3];
    (0..n).for_each(|i| out[i] = a[i][3] / a[i][i] / d[i]);
    out.iter().all(|v| v.is_finite()).then_some(out)
}

/// Banding: the standard deviation of offsets shared by whole rows and by whole columns. No
/// stage uses it yet, and it takes as long as the rest of the measurement: ask for it apart.
pub fn banding(m: &Mosaic, model: &NoiseModel) -> (f32, f32) {
    (shared_offsets(m, model, true).1, shared_offsets(m, model, false).1)
}

/// The offset of each row (or column) against its neighbours with the same colours, and the
/// standard deviation of true offsets once the photosites' own noise is taken out.
fn shared_offsets(m: &Mosaic, model: &NoiseModel, rows: bool) -> (Vec<f32>, f32) {
    let step = if matches!(m.cfa, Cfa::Bayer(_)) { 2 } else { 6 };
    let (lines, len) = if rows { (m.height, m.width) } else { (m.width, m.height) };
    let at = |l: usize, i: usize| if rows { l * m.width + i } else { i * m.width + l };
    // Columns are taken many side by side: down a single one, every photosite is a cache miss.
    let bunch = if rows { 1 } else { 64 };
    let found: Vec<(f32, f32)> = (0..lines.div_ceil(bunch))
        .into_par_iter()
        .flat_map_iter(|first| {
            let these = first * bunch..((first + 1) * bunch).min(lines);
            // Dark photosites only: banding is an offset, and there it is largest beside noise.
            let mut sums = vec![(0f64, 0f64, 0usize); these.len()];
            for i in 0..len {
                for (l, (sum, noise, n)) in these.clone().zip(&mut sums) {
                    if l < step || l + step >= lines {
                        continue;
                    }
                    let (a, b, c) = (m.data[at(l - step, i)], m.data[at(l, i)], m.data[at(l + step, i)]);
                    let mean = (a + b + c) / 3.0;
                    if !(mean < 0.2) {
                        continue;
                    }
                    let v = 1.5 * model.variance(if rows { m.cfa.at(i, l) } else { m.cfa.at(l, i) }, mean);
                    let e = b - 0.5 * (a + c);
                    if e * e < 25.0 * v {
                        *sum += e as f64;
                        *noise += v as f64;
                        *n += 1;
                    }
                }
            }
            sums.into_iter().map(move |(sum, noise, n)| {
                if n < 64 || n < len / 4 {
                    return (0.0, f32::NAN);
                }
                ((sum / n as f64) as f32, (noise / (n * n) as f64) as f32)
            })
        })
        .collect();
    let mut sq: Vec<f32> = found.iter().filter(|v| v.1.is_finite()).map(|v| v.0 * v.0 - v.1).collect();
    if sq.len() < 32 {
        return (vec![0.0; lines], 0.0);
    }
    // Rows along real edges are outliers: leave out the largest tenth.
    sq.sort_by(f32::total_cmp);
    sq.truncate(sq.len() * 9 / 10);
    let var = (sq.iter().sum::<f32>() / sq.len() as f32 / 1.5).max(0.0);
    (found.iter().map(|v| v.0).collect(), var.sqrt())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const XTRANS: Cfa = Cfa::XTrans([
        [1, 1, 0, 1, 1, 2],
        [1, 1, 2, 1, 1, 0],
        [2, 0, 1, 0, 2, 1],
        [1, 1, 2, 1, 1, 0],
        [1, 1, 0, 1, 1, 2],
        [0, 2, 1, 2, 0, 1],
    ]);

    /// Repeatable unit normal numbers.
    pub(crate) fn normals(n: usize, mut s: u64) -> Vec<f32> {
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s >> 11) as f64 / (1u64 << 53) as f64
        };
        (0..n)
            .map(|_| ((-2.0 * next().max(1e-12).ln()).sqrt() * (std::f64::consts::TAU * next()).cos()) as f32)
            .collect()
    }

    /// A ramp with texture over half of it, and noise of a known model: `(noisy, clean)`.
    pub(crate) fn scene(cfa: Cfa, w: usize, h: usize, model: &NoiseModel, seed: u64) -> (Mosaic, Mosaic) {
        let n = normals(w * h, seed);
        let clean: Vec<f32> = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                let base = 0.01 + 0.6 * (x as f32 / w as f32).powi(2);
                let busy = if y > h / 2 { 0.3 * base * (x as f32 * 0.9).sin() * (y as f32 * 0.7).sin() } else { 0.0 };
                (base + busy) * [0.6, 1.0, 0.7][cfa.at(x, y)]
            })
            .collect();
        let noisy =
            clean.iter().enumerate().map(|(i, v)| v + n[i] * model.variance(cfa.at(i % w, i / w), *v).sqrt()).collect();
        let m = Mosaic {
            width: w,
            height: h,
            data: noisy,
            cfa,
            wb: [2.0, 1.0, 1.5],
            cam_to_srgb: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            iso: None,
            camera: "test".into(),
        };
        let truth = Mosaic { data: clean, ..m.clone() };
        (m, truth)
    }

    #[test]
    fn a_known_noise_level_is_found_through_texture() {
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), XTRANS] {
            let truth = NoiseModel { gain: [1e-3; 3], read: [4e-6; 3], ..NoiseModel::none() };
            let (m, _) = scene(cfa, 960, 720, &truth, 7);
            let got = NoiseModel::measure(&m);
            for x in [0.01, 0.1, 0.3] {
                let r = got.variance(1, x) / truth.variance(1, x);
                assert!((0.85..1.15).contains(&r), "{cfa:?} at {x}: {r} ({got:?})");
            }
            assert!(got.smoothed < 0.1, "{got:?}");
            let (row, col) = banding(&m, &got);
            assert!(row < 5e-4 && col < 5e-4, "{row} {col}");
        }
    }

    #[test]
    fn foliage_is_not_noise() {
        // Texture of many strengths over the whole frame, as leaves have, but for one part in
        // twelve: the sky.
        let truth = NoiseModel { gain: [2e-5; 3], read: [2e-8; 3], ..NoiseModel::none() };
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), XTRANS] {
            let (w, h) = (1440, 960);
            let (mut m, _) = scene(cfa, w, h, &NoiseModel::none(), 1);
            let (leaves, noise) = (normals(w * h, 5), normals(w * h, 6));
            for i in 0..w * h {
                let (x, y) = (i % w, i / w);
                let light = 0.01 + 0.2 * (0.5 + 0.5 * (x as f32 / 170.0).sin() * (y as f32 / 130.0).cos());
                let rough = 0.02 + 0.3 * (0.5 + 0.5 * (x as f32 / 90.0).cos() * (y as f32 / 70.0).sin());
                let v = if y < h / 12 { 0.5 } else { light * (1.0 + rough * leaves[i]).max(0.0) };
                m.data[i] = v + noise[i] * truth.variance(1, v).sqrt();
            }
            let got = NoiseModel::measure(&m);
            for x in [0.05, 0.2, 0.5] {
                let r = got.variance(1, x) / truth.variance(1, x);
                assert!((0.7..1.6).contains(&r), "{cfa:?} at {x}: {r} ({got:?})");
            }
            assert_eq!(got.gain[0], got.gain[1], "{cfa:?}: {got:?}");
        }
    }

    #[test]
    fn noise_shared_by_neighbours_is_found_in_the_dark() {
        // A few electrons a photosite, and a camera that smoothed its RAW: no block looks flat
        // beside what the differences of neighbours show.
        let one = 0.0025f32;
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), XTRANS] {
            let (w, h) = (960, 720);
            let (mut m, _) = scene(cfa, w, h, &NoiseModel::none(), 1);
            let light = |i: usize| one * (2.0 + 2.0 * ((i % w) as f32 / 200.0).sin() * ((i / w) as f32 / 150.0).cos());
            let own: Vec<f32> =
                normals(w * h, 9).iter().enumerate().map(|(i, n)| n * (one * light(i) + 4.0 * one * one).sqrt()).collect();
            let [u, v] = lattice(&cfa).map(|(x, y)| y * w as isize + x);
            for part in [0.35f32, 0.6] {
                for i in 0..w * h {
                    let near = [u, v].map(|o| own[(i as isize + o).rem_euclid((w * h) as isize) as usize]);
                    m.data[i] = light(i) + (own[i] + part * (near[0] + near[1])) / (1.0 + 2.0 * part * part).sqrt();
                }
                let got = NoiseModel::measure(&m);
                assert!(got.smoothed > 0.5, "{cfa:?}, {part}: {got:?}");
            }
        }
    }

    #[test]
    fn printed_patterns_are_not_noise() {
        // A test chart: squares of strong, fine patterns, one in eight of them plain. The noise once read
        // from a Canon 5D Mark II's was a hundred times too much, and the photo was smoothed flat.
        let truth = NoiseModel { gain: [1.4e-5; 3], read: [2e-7; 3], ..NoiseModel::none() };
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), XTRANS] {
            let (w, h) = (1536, 1152);
            let (mut m, _) = scene(cfa, w, h, &NoiseModel::none(), 1);
            let noise = normals(w * h, 11);
            for i in 0..w * h {
                let (x, y) = (i % w, i / w);
                let square = y / 192 * 8 + x / 192;
                let any = |k: usize| (square * 40503 + k).wrapping_mul(2654435761) % 65536;
                let light = 0.02 + 0.18 * any(1) as f32 / 65536.0;
                let fine = 0.35 * (1.3 * any(2) as f32 / 65536.0).exp();
                let print = if square * 5 % 8 == 3 { 0.0 } else { (x as f32 * fine).sin() * (y as f32 * fine).cos() };
                let v = light * (1.0 + 0.6 * print);
                m.data[i] = v + noise[i] * truth.variance(1, v).sqrt();
            }
            let got = NoiseModel::measure(&m);
            for x in [0.03, 0.1, 0.18] {
                let r = got.variance(1, x) / truth.variance(1, x);
                assert!((0.8..1.3).contains(&r), "{cfa:?} at {x}: {r} ({got:?})");
            }
        }
    }

    #[test]
    fn noise_that_grows_with_the_light_is_not_left_out() {
        // Brightness, and measured over true variance, in greens of a photo with noise added where
        // photosites differ by 6 %. Most of it is one dark tone with some texture, and those many
        // points are content with a straight line, which has a quarter of the noise in the light.
        let truth = [2.14e-7f32, 1.89e-4, 3.6e-3];
        let green = [
            (0.0095f32, 1.31f32), (0.0130, 1.23), (0.0145, 1.20), (0.0147, 1.27), (0.0148, 1.17), (0.0149, 1.23),
            (0.0150, 1.17), (0.0151, 1.23), (0.0152, 1.22), (0.0152, 1.17), (0.0153, 1.11), (0.0155, 1.25),
            (0.0157, 1.17), (0.0160, 1.37), (0.0164, 2.67), (0.0168, 3.60), (0.0174, 2.18), (0.0213, 1.39),
            (0.0684, 1.22), (0.1108, 1.22), (0.1355, 1.09), (0.1476, 1.01), (0.1736, 1.04), (0.2329, 1.02),
            (0.2343, 1.03), (0.2353, 1.02), (0.2362, 1.05), (0.2374, 1.01),
        ];
        let points: Vec<_> = [(0, 0.52), (1, 1.0), (2, 0.43)]
            .into_iter()
            .flat_map(|(c, k)| green.map(|(x, off)| (c, k * x, eval(&truth, k * x) * off, 60.0)))
            .collect();
        let got = fit_points(&points);
        for x in [0.007, 0.015, 0.1, 0.23] {
            let r = got.variance(1, x) / eval(&truth, x);
            assert!((0.8..1.4).contains(&r), "at {x}: {r} ({got:?})");
        }
    }

    #[test]
    fn odd_frames_do_not_panic() {
        let (mut m, _) = scene(XTRANS, 17, 19, &NoiseModel::none(), 1);
        NoiseModel::measure(&m);
        m.data.fill(f32::NAN);
        NoiseModel::measure(&m);
        m.data.fill(1.0);
        assert_eq!(NoiseModel::measure(&m), NoiseModel::none());
    }
}

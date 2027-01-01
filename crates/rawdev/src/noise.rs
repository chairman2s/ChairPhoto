//! Blind noise model: how much a photosite's value scatters, measured from the frame itself.
//!
//! In sensor units the variance of one photosite is `read + gain·x + prnu·x²`: electronics,
//! photon counting, and pixel-to-pixel sensitivity. A second difference between photosites of
//! the same filter colour cancels flat areas, slopes and straight edges, so its variance in the
//! flattest blocks of each brightness is noise alone. No table per camera, no ISO needed.
//!
//! One frame seldom shows every brightness; [`Samples`] of many frames of one camera and ISO
//! can be fitted together, which is how a library calibrates its own cameras.

use crate::wide::wide;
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
    pub(crate) fn spread(&self) -> f32 {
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
        // A camera that cuts at black piles values up on its lowest one; their scatter is not noise.
        let floor = m.data.par_chunks(m.width).map(least).reduce(|| f32::INFINITY, f32::min);
        let near = blocks(m, 1, floor);
        let mut points = Vec::new();
        // The first pass finds each brightness's variance; the second removes the slope of
        // the noise curve inside each group before looking at the scatter again.
        let mut model: Option<NoiseModel> = None;
        for _ in 0..2 {
            points = grouped(&near, model.as_ref());
            model = Some(fit_points(&points));
        }
        let model = model.unwrap_or_else(NoiseModel::none);
        let far = blocks(m, 2, floor);
        // Asked only of blocks that hold noise and nothing else: any texture grows with the
        // distance at which photosites are compared, and would pass for shared noise.
        // All colours of a block are judged together, so that luck in one does not choose it.
        let mut at = vec![[0f32; 4]; m.width.div_ceil(BLOCK) * m.height.div_ceil(BLOCK)];
        for (c, (near, far)) in near.iter().zip(&far).enumerate() {
            for (set, k) in [(near, 1), (far, 2)] {
                for b in set {
                    let noise = model.variance(c, b.mean).max(1e-14);
                    let t = &mut at[b.place as usize];
                    t[k] += b.var / noise;
                    if k == 1 {
                        t[0] += b.all / noise;
                    }
                    t[3] += 1.0;
                }
            }
        }
        // Three colours, near and far.
        let mut flat: Vec<[f32; 4]> = at.into_iter().filter(|t| t[3] == 6.0).collect();
        flat.par_sort_by(|a, b| a[0].total_cmp(&b[0]));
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
        ratio.par_sort_by(f32::total_cmp);
        let smoothed = if ratio.len() >= 24 { (ratio[ratio.len() / 2] - 1.0).max(0.0) } else { 0.0 };
        Samples { points, smoothed }
    }
}

/// The least value of a row that is a number; infinite if none is.
#[inline(always)]
fn least_all(d: &[f32]) -> f32 {
    // Several at a time: the least of them is the same in any order.
    let mut least = [f32::INFINITY; 16];
    let whole = d.len() / 16 * 16;
    for d in d[..whole].chunks_exact(16) {
        for (l, v) in least.iter_mut().zip(d) {
            *l = if v.abs() < f32::INFINITY && *v < *l { *v } else { *l };
        }
    }
    let rest = d[whole..].iter().copied().filter(|v| v.is_finite()).fold(f32::INFINITY, f32::min);
    least.iter().fold(rest, |a, b| a.min(*b))
}
wide!(fn least(d: &[f32]) -> f32 = least_all);

/// One row's part in the sums of its blocks: for photosites `x0..` of `line`, with `taps`
/// the rows the comparison is made of, what each adds (nothing where it is cut, at the floor
/// or beside something that is no number), and whether it counts.
#[inline(always)]
fn row_all(line: &[f32], taps: &[(&[f32], f32); 9], floor: f32, s: &mut Row, x0: usize) {
    let n = line.len();
    let diff = &mut s.diff[..n];
    diff.fill(0.0);
    for (line, k) in taps {
        for (d, v) in diff.iter_mut().zip(&line[..n]) {
            *d += k * v;
        }
    }
    let (level, rough, square, good) = (&mut s.level[x0..x0 + n], &mut s.rough[x0..x0 + n], &mut s.square[x0..x0 + n], &mut s.good[x0..x0 + n]);
    for x in 0..n {
        let (v, d) = (line[x], diff[x]);
        let fine = (v < 0.97) & (v > floor) & (d.abs() < f32::INFINITY);
        good[x] = fine as u8;
        level[x] = if fine { v as f64 } else { 0.0 };
        rough[x] = if fine { (d * d) as f64 } else { 0.0 };
        square[x] = if fine { (v * v) as f64 } else { 0.0 };
    }
}
wide!(fn row(line: &[f32], taps: &[(&[f32], f32); 9], floor: f32, s: &mut Row, x0: usize) = row_all);

/// What [`row`] works in and leaves: a place for every photosite of a row, block by block.
struct Row {
    diff: Vec<f32>,
    level: Vec<f64>,
    rough: Vec<f64>,
    square: Vec<f64>,
    /// 1 where the photosite counts, 0 where it is left out.
    good: Vec<u8>,
}

/// Mean and noise variance of every unclipped block, per filter colour. `reach` = lattice
/// steps between the photosites compared; `floor`: the frame's least value.
fn blocks(m: &Mosaic, reach: isize, floor: f32) -> [Vec<Block>; 3] {
    let (w, h) = (m.width, m.height);
    let [u, v] = lattice(&m.cfa).map(|(x, y)| (x * reach, y * reach));
    let margin = (u.0.abs() + v.0.abs()).max(u.1.abs() + v.1.abs()) as usize;
    let mut offs = [(0isize, 0f32); 9];
    for (i, o) in offs.iter_mut().enumerate() {
        let (a, b) = (i as isize / 3 - 1, i as isize % 3 - 1);
        let (dx, dy) = (a * u.0 + b * v.0, a * u.1 + b * v.1);
        *o = (dy * w as isize + dx, W[i / 3] * W[i % 3] / 6.0);
    }
    // Where in a block each colour's photosites are, row by row of the pattern: BLOCK is a
    // multiple of both patterns. One colour's sums do not depend on another's, so each is
    // added up on its own, in the order of its photosites.
    let places: Vec<[Vec<u8>; 3]> = (0..BLOCK)
        .map(|y| [0, 1, 2].map(|c| (0..BLOCK as u8).filter(|x| m.cfa.at(*x as usize, y) == c).collect()))
        .collect();
    let across = w.div_ceil(BLOCK);
    let rows: Vec<Vec<(usize, Block)>> = (0..h.div_ceil(BLOCK))
        .into_par_iter()
        .map(|by| {
            let (y0, y1) = ((by * BLOCK).max(margin), ((by + 1) * BLOCK).min(h.saturating_sub(margin)));
            // A block row at a time: the filter runs over whole lines, which is several times
            // faster than photosite by photosite.
            let mut sums = vec![[[0f64; 3]; 3]; across];
            // Photosites that count, and all that were looked at.
            let mut counts = vec![[[0u32; 2]; 3]; across];
            let (x0, x1) = (margin, w.saturating_sub(margin));
            let n = x1.saturating_sub(x0);
            let wide = across * BLOCK;
            let mut s = Row { diff: vec![0.0; n], level: vec![0.0; wide], rough: vec![0.0; wide], square: vec![0.0; wide], good: vec![0; wide] };
            // Outside `x0..x1` nothing is looked at.
            let mut looked = vec![0u8; wide];
            looked[x0.min(x1)..x1].fill(1);
            for y in if x0 < x1 { y0..y1 } else { 0..0 } {
                let from = |o: isize| {
                    let i = ((y * w + x0) as isize + o) as usize;
                    &m.data[i..i + n]
                };
                row(from(0), &offs.map(|(o, k)| (from(o), k)), floor, &mut s, x0);
                let places = &places[y % BLOCK];
                for (bx, (sum, count)) in sums.iter_mut().zip(&mut counts).enumerate() {
                    let at = bx * BLOCK..(bx + 1) * BLOCK;
                    let (level, rough, square) = (&s.level[at.clone()], &s.rough[at.clone()], &s.square[at.clone()]);
                    let (good, looked) = (&s.good[at.clone()], &looked[at]);
                    for c in 0..3 {
                        let [mut a, mut b, mut d] = sum[c];
                        let [mut fine, mut all] = count[c];
                        for x in &places[c] {
                            let x = *x as usize;
                            a += level[x];
                            b += rough[x];
                            d += square[x];
                            fine += good[x] as u32;
                            all += looked[x] as u32;
                        }
                        (sum[c], count[c]) = ([a, b, d], [fine, all]);
                    }
                }
            }
            let mut out = Vec::new();
            for (bx, (sum, count)) in sums.iter().zip(&counts).enumerate() {
                for c in 0..3 {
                    let ([fine, all], [sum, sq, all_sq]) = (count[c], sum[c]);
                    let (n, cut) = (fine as f32, (all - fine) as f32);
                    if n >= 40.0 && cut < 0.01 * n {
                        let k = n as f64;
                        let (mean, var) = ((sum / k) as f32, (sq / k) as f32);
                        let all = (all_sq / k - (sum / k).powi(2)) as f32;
                        let place = (by * across + bx) as u32;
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
    // The colours side by side, and so are the groups: each is on its own.
    let of = |(c, blocks): (usize, &Vec<Block>)| {
        let mut order: Vec<&Block> = blocks.iter().collect();
        order.par_sort_by(|a, b| a.mean.total_cmp(&b.mean));
        let size = (order.len() / 32).max(60);
        let one = |group: &[&Block]| {
            if group.len() < 24 {
                return None;
            }
            let mean = group.iter().map(|b| b.mean).sum::<f32>() / group.len() as f32;
            let expected = |x: f32| model.map_or(1.0, |m| m.variance(c, x).max(1e-14));
            let mut r: Vec<(f32, f32)> = group.iter().map(|b| (b.var / expected(b.mean), b.dof)).collect();
            flat_level(&mut r).map(|level| (c, mean, level * expected(mean), group.len() as f32))
        };
        order.par_chunks(size).filter_map(one).collect::<Vec<_>>()
    };
    set.par_iter().enumerate().map(of).collect::<Vec<_>>().concat()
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
    // speak against it. All points, and the darkest third of them by themselves.
    let mut order: Vec<f32> = points.iter().map(|p| p.1).collect();
    order.sort_by(f32::total_cmp);
    let dark = order[(order.len() - 1) / 3];
    let score = |k: &[f32; 3]| -> [f32; 2] {
        let mut sum = [0.0; 2];
        for p in points {
            let rel = p.2 / scale[p.0] / eval(k, p.1).max(1e-14) - 1.0;
            let v = p.3.sqrt() * ((1.0 - (rel / 0.15).abs()).max(0.0) - 2.0 * (-rel - 0.15).clamp(0.0, 0.5));
            sum[0] += v;
            if p.1 <= dark {
                sum[1] += v;
            }
        }
        sum
    };
    let find = |uneven: f32| {
        let plain = settle(points, scale, floor, None, uneven);
        let mut best = (score(&plain), plain);
        for at in [0.02, 0.1, 0.25, 0.5] {
            let start = level[((level.len() - 1) as f32 * at) as usize];
            let k = settle(points, scale, floor, Some(start), uneven);
            // The plain start wins a near tie.
            if score(&k)[0] > best.0[0] + 0.05 * best.0[0].abs() {
                best = (score(&k), k);
            }
        }
        best
    };
    // Photosites differ in sensitivity by 1 % or so, hardly ever by 2. Texture grows with the
    // light just as such scatter does, and given room there takes the photon noise's place, which
    // then is missing in the shadows. So 2 % is believed only if a tenth more of the points agree
    // on it, not just a few of them, and no fewer in the shadows; more than that never.
    let all: f32 = points.iter().map(|p| p.3.sqrt()).sum();
    let (even, uneven) = (find(1e-4), find(4e-4));
    if uneven.0[0] > (1.1 * even.0[0]).max(0.3 * all) && uneven.0[1] >= even.0[1] {
        return uneven.1;
    }
    even.1
}

/// Fit again and again, each time by how well the last curve explains a point, beginning with
/// photon noise of a given gain or with every point alike. `uneven` is the most scatter of
/// sensitivity (squared) to believe.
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
        // `held`: the squared term at its limit, the other two fitted to what it leaves.
        for (subset, held) in (1..8usize).map(|s| (s, 0.0)).chain((1..4).map(|s| (s, uneven as f64))) {
            let on: Vec<usize> = (0..3).filter(|i| subset >> i & 1 == 1).collect();
            let mut a = [[0f64; 4]; 3];
            for (p, w) in points.iter().zip(&weight) {
                let x = p.1.max(0.0) as f64;
                let (t, y) = ([1.0, x, x * x], (p.2 / scale[p.0]) as f64 - held * x * x);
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
            let mut c = [0f32, 0.0, held as f32];
            on.iter().enumerate().for_each(|(r, i)| c[*i] = sol[r] as f32);
            if c[2] > uneven {
                continue;
            }
            let err: f64 = points
                .iter()
                .zip(&weight)
                .map(|(p, w)| w * ((p.2 / scale[p.0] - eval(&c, p.1)) as f64).powi(2))
                .sum();
            // `gain` is one electron, and no camera's read noise passes some 35 of them; more is
            // texture. Not a ban: a frame that is all black shows no photon noise at all.
            let err = if c[0] > 1200.0 * c[1] * c[1] { 4.0 * err } else { err };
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
    fn texture_in_the_lights_leaves_the_shadows_alone() {
        // Flat shadows, and lights that are all texture, in proportion to the light: just what
        // photosites of uneven sensitivity would do, only far more of it.
        let (w, h) = (1176, 816);
        let grain = normals(w * h, 21);
        let noise = normals(w * h, 22);
        for (dark, gain, read) in [(0.15f32, 1.5e-4f32, 4.5e-8f32), (0.35, 6e-5, 7.2e-8), (0.6, 1.5e-4, 4.5e-8)] {
            let truth = NoiseModel { gain: [gain; 3], read: [read; 3], ..NoiseModel::none() };
            let (mut m, _) = scene(Cfa::Bayer([0, 1, 1, 2]), w, h, &NoiseModel::none(), 1);
            for i in 0..w * h {
                let (x, y) = (i % w, i / w);
                let t = x as f32 / w as f32;
                let light = if t < dark { 0.004 + 0.03 * t / dark } else { 0.034 + 0.55 * ((t - dark) / (1.0 - dark)).powf(1.2) };
                let rough = 0.35 + 0.65 * (0.5 + 0.5 * (y as f32 * 0.05).sin() * (x as f32 * 0.04).cos());
                let v = light * (1.0 + 0.1 * rough * grain[i] * ((light - 0.03) / 0.05).clamp(0.0, 1.0)).max(0.1);
                m.data[i] = v + noise[i] * truth.variance(1, v).sqrt();
            }
            let got = NoiseModel::measure(&m);
            for x in [0.015, 0.06, 0.15, 0.34, 0.49] {
                let r = (got.variance(1, x) / truth.variance(1, x)).sqrt();
                assert!((0.9..1.4).contains(&r), "shadows {dark}, at {x}: {r} ({got:?})");
            }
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

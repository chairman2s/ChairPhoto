//! The denoiser that needs no training: groups of look-alike mosaic patches (non-local Bayes,
//! after Lebrun, Buades & Morel, "A Nonlocal Bayesian Image Denoising Algorithm", SIAM J.
//! Imaging Sciences 2013).
//!
//! A patch is taken straight from the mosaic and compared only with patches that sit on the
//! same filter colours, so nothing is interpolated and Bayer and X-Trans need no separate code.
//! Within a group the covariance tells signal (shared) from noise (known: variance 1).

use super::CELL;
use rayon::prelude::*;

#[cfg(target_arch = "x86_64")]
mod avx2;

/// Lattice steps of the colour pattern, and the picture's size.
pub(crate) struct Grid<'a> {
    pub width: usize,
    pub height: usize,
    pub steps: [(isize, isize); 2],
    /// How much further than independent noise this camera's noise can look like a pattern (≥ 1).
    pub shared: f32,
    /// How strongly noise will be seen, per cell of [`CELL`] ([`super::seen`]).
    pub seen: Vec<f32>,
    /// How far a network is let in, per cell; empty without one.
    pub network: Vec<f32>,
    /// Read before each band; once it says so the answer is unusable.
    pub stop: crate::Stop<'a>,
}

/// Estimates of a photosite after which more change nothing one can see. Every group cleans all
/// its patches, so most places are covered many times over before their own turn comes.
const ENOUGH: f32 = 6.0;
/// The same where a network's answer is mixed in, which evens out what patches differ by.
const HELPED: f32 = 3.0;

/// 0 up to `from`, 1 from `to` on.
pub(crate) fn ramp(v: f32, from: f32, to: f32) -> f32 {
    ((v - from) / (to - from)).clamp(0.0, 1.0)
}

impl Grid<'_> {
    pub(crate) fn seen(&self, x: usize, y: usize) -> f32 {
        self.seen.get(y / CELL * self.width.div_ceil(CELL) + x / CELL).copied().unwrap_or(f32::MAX)
    }

    /// Whether the second pass shows anywhere.
    pub(crate) fn twice(&self) -> bool {
        self.seen.is_empty() || self.seen.iter().any(|s| ramp(*s, 1.4, 2.2) != 0.0)
    }

    /// Part of the second pass in the result. On a clean photo the first one leaves nothing that
    /// shows.
    fn second(&self, x: usize, y: usize) -> f32 {
        ramp(self.seen(x, y), 1.4, 2.2)
    }

    pub(crate) fn network(&self, x: usize, y: usize) -> f32 {
        self.network.get(y / CELL * self.width.div_ceil(CELL) + x / CELL).copied().unwrap_or(0.0)
    }

    /// Estimates that a photosite needs.
    fn wanted(&self, x: usize, y: usize) -> f32 {
        let most = ENOUGH + (HELPED - ENOUGH) * self.network(x, y);
        1.0 + (most - 1.0) * ramp(self.seen(x, y), 1.0, 4.0)
    }

    /// Second least and second greatest value among the nearest photosites of the same colour:
    /// a range that one wild neighbour cannot stretch.
    pub(crate) fn around(&self, d: &[f32], x: usize, y: usize) -> (f32, f32) {
        let (mut lo, mut hi) = ([f32::INFINITY; 2], [f32::NEG_INFINITY; 2]);
        let [a, b] = self.steps;
        for (i, j) in [(-1, -1), (-1, 0), (-1, 1), (0, -1), (0, 1), (1, -1), (1, 0), (1, 1)] {
            let (xx, yy) = (x as isize + i * a.0 + j * b.0, y as isize + i * a.1 + j * b.1);
            if xx >= 0 && yy >= 0 && (xx as usize) < self.width && (yy as usize) < self.height {
                let n = d[yy as usize * self.width + xx as usize];
                if n < lo[0] {
                    lo = [n, lo[0]];
                } else if n < lo[1] {
                    lo[1] = n;
                }
                if n > hi[0] {
                    hi = [n, hi[0]];
                } else if n > hi[1] {
                    hi[1] = n;
                }
            }
        }
        (lo[1], hi[1])
    }
}

/// Clean a stabilised mosaic (noise standard deviation 1) with no help.
pub(crate) fn denoise(noisy: &[f32], g: &Grid) -> Vec<f32> {
    let first = pass::<4, 16, 16>(noisy, None, g, 48, 11, 3);
    if !g.twice() {
        return first;
    }
    let mut out = refine(noisy, &first, g);
    out.par_chunks_mut(g.width).zip(first.par_chunks(g.width)).enumerate().for_each(|(y, (out, first))| {
        for (x, (o, f)) in out.iter_mut().zip(first).enumerate() {
            *o = f + (*o - f) * g.second(x, y);
        }
    });
    out
}

/// Clean it again from the sensor's own values, using an earlier estimate only to find which
/// patches belong together and how much each kind of detail stands above the noise.
pub(crate) fn refine(noisy: &[f32], estimate: &[f32], g: &Grid) -> Vec<f32> {
    pass::<6, 36, 40>(noisy, Some(estimate), g, 72, 13, 4)
}

/// Give back what an estimate dropped: look-alike places (by the estimate) are searched for
/// anything in `noisy - estimate` that they share and that noise alone cannot explain.
pub(crate) fn recover(noisy: &[f32], estimate: &[f32], g: &Grid) -> Vec<f32> {
    let raw: Vec<f32> = noisy.par_iter().zip(estimate).map(|(n, e)| n - e).collect();
    // One wild photosite must not pass for a pattern that its whole group shares: no difference
    // may stand more than three deviations out of those around it.
    let mut lost = vec![0f32; raw.len()];
    lost.par_chunks_mut(g.width).zip(raw.par_chunks(g.width)).enumerate().for_each(|(y, (lost, raw_row))| {
        for (x, (o, v)) in lost.iter_mut().zip(raw_row).enumerate() {
            let (lo, hi) = g.around(&raw, x, y);
            *o = v.clamp(lo.min(0.0) - 3.0, hi.max(0.0) + 3.0);
        }
    });
    let back = groups::<4, 16, 16>(&lost, estimate, Task::Residual, g, 72, 11, 3);
    estimate.par_iter().zip(&back).map(|(e, b)| e + b).collect()
}

/// What a group is for.
#[derive(Clone, Copy, PartialEq)]
enum Task {
    /// Clean a picture that is its own guide.
    First,
    /// Clean it with a cleaner guide.
    Again,
    /// Find what is left in a difference that should be only noise.
    Residual,
}

/// `P`×`P` patches (`N` = P² values, kept in `D`: whole registers of eight, the rest 0), `keep` of them per group within `reach` pixels, one group every
/// `stride` pixels.
fn pass<const P: usize, const N: usize, const D: usize>(
    noisy: &[f32],
    pilot: Option<&[f32]>,
    g: &Grid,
    keep: usize,
    reach: isize,
    stride: usize,
) -> Vec<f32> {
    let task = if pilot.is_some() { Task::Again } else { Task::First };
    groups::<P, N, D>(noisy, pilot.unwrap_or(noisy), task, g, keep, reach, stride)
}

fn groups<const P: usize, const N: usize, const D: usize>(
    noisy: &[f32],
    guide: &[f32],
    task: Task,
    g: &Grid,
    keep: usize,
    reach: isize,
    stride: usize,
) -> Vec<f32> {
    groups_by::<P, N, D>(noisy, guide, task, g, keep, reach, stride, false)
}

/// [`groups`]; `plain` keeps to the code that every processor runs, for tests.
#[allow(clippy::too_many_arguments)]
fn groups_by<const P: usize, const N: usize, const D: usize>(
    noisy: &[f32],
    guide: &[f32],
    task: Task,
    g: &Grid,
    keep: usize,
    reach: isize,
    stride: usize,
    plain: bool,
) -> Vec<f32> {
    let (w, h) = (g.width, g.height);
    if w < P || h < P {
        return noisy.to_vec();
    }
    let by_row = steps_within(g.steps, reach);
    let mut near = by_row.clone();
    near.sort_by_key(|(x, y)| (x * x + y * y, *y, *x));
    let even = (g.steps == [(2, 0), (0, 2)]).then_some(reach as usize / 2 * 2);
    let (xs, ys) = (references::<P>(w, stride), references::<P>(h, stride));
    let mut sum = vec![0f32; w * h];
    let mut weight = vec![0f32; w * h];
    let bands: Vec<&[usize]> = ys.chunks(BAND).collect();
    // A few bands at a time, added in order: the same bytes for any number of threads. Enough of
    // them that no thread waits for the slowest of a round.
    for some in bands.chunks(16.max(2 * rayon::current_num_threads())) {
        if (g.stop)() {
            break;
        }
        let done: Vec<(usize, Vec<f32>, Vec<f32>)> = some
            .par_iter()
            .map(|rows| {
                if (g.stop)() {
                    return (0, Vec::new(), Vec::new());
                }
                let reach = reach as usize;
                let job = Band { noisy, guide, task, g, near: &near, by_row: &by_row, even, keep, reach, rows, xs: &xs, plain };
                job.run::<P, N, D>()
            })
            .collect();
        // Each row takes its bands in their order.
        let from = done.iter().filter(|d| !d.1.is_empty()).map(|d| d.0).min().unwrap_or(0);
        let to = done.iter().map(|d| d.0 + d.1.len() / w).max().unwrap_or(0).max(from);
        let rows = sum[from * w..to * w].par_chunks_mut(w).zip(weight[from * w..to * w].par_chunks_mut(w));
        rows.enumerate().for_each(|(y, (sum, weight))| {
            for (y0, s, n) in &done {
                if y + from >= *y0 && (y + from - y0) * w < s.len() {
                    let at = (y + from - y0) * w;
                    sum.iter_mut().zip(&s[at..at + w]).for_each(|(o, v)| *o += v);
                    weight.iter_mut().zip(&n[at..at + w]).for_each(|(o, v)| *o += v);
                }
            }
        });
    }
    let one = |((s, n), v): ((&f32, &f32), &f32)| {
        if *n > 0.0 {
            s / n
        } else if task == Task::Residual {
            0.0
        } else {
            *v
        }
    };
    sum.par_iter().zip(&weight).zip(noisy).map(one).collect()
}

/// Rows of reference patches in a band.
pub(crate) const BAND: usize = 8;

/// The steps of the colour pattern that reach no further than `reach`, in the order of the
/// places they lead to.
pub(crate) fn steps_within([u, v]: [(isize, isize); 2], reach: isize) -> Vec<(isize, isize)> {
    let mut near: Vec<(isize, isize)> = (-reach..=reach)
        .flat_map(|i| (-reach..=reach).map(move |j| (i * u.0 + j * v.0, i * u.1 + j * v.1)))
        .filter(|(x, y)| x.abs() <= reach && y.abs() <= reach)
        .collect();
    near.sort_by_key(|(x, y)| (*y, *x));
    near
}

/// Where the reference patches lie along a side of `n`: `stride` apart, and one at the end.
fn references<const P: usize>(n: usize, stride: usize) -> Vec<usize> {
    let mut r: Vec<usize> = (0..=n - P).step_by(stride).collect();
    if r.last() != Some(&(n - P)) {
        r.push(n - P);
    }
    r
}

/// Which reference patches of a band get a group, when somebody else finds what each group is
/// made of: the same choice, in the same order of turns, as [`groups`] makes on its way. The
/// patches of the first turn are asked for beforehand, and once their groups are known those of
/// the other turns that still need one: most never do.
#[cfg(feature = "gpu")]
pub(crate) struct Turns<'a, const P: usize> {
    band: Band<'a>,
    steps: &'a [(isize, isize)],
    stride: usize,
    /// Estimates so far, from row `y0` on.
    done: Vec<u8>,
    y0: usize,
    /// The patches whose groups are to be found next, by their numbers, in the order of their
    /// turns.
    pub asked: Vec<u32>,
    first: bool,
}

/// All the bands of a picture.
#[cfg(feature = "gpu")]
pub(crate) fn bands<const P: usize>(g: &Grid, stride: usize) -> (Vec<usize>, Vec<Vec<usize>>) {
    (references::<P>(g.width, stride), references::<P>(g.height, stride).chunks(BAND).map(<[usize]>::to_vec).collect())
}

#[cfg(feature = "gpu")]
impl<'a, const P: usize> Turns<'a, P> {
    /// `xs` and `rows` as [`bands`] has them, `steps` in the order of the places they lead to.
    pub(crate) fn new(g: &'a Grid<'a>, again: bool, steps: &'a [(isize, isize)], stride: usize, xs: &'a [usize], rows: &'a [usize]) -> Self {
        let reach = steps.iter().map(|s| s.1).max().unwrap_or(0) as usize;
        let task = if again { Task::Again } else { Task::First };
        let band = Band { noisy: &[], guide: &[], task, g, near: &[], by_row: &[], even: None, keep: 0, reach, rows, xs, plain: true };
        let y0 = rows[0].saturating_sub(reach);
        let y1 = (rows[rows.len() - 1] + reach + P).min(g.height);
        let mut all = Turns { band, steps, stride, done: vec![0u8; (y1 - y0) * g.width], y0, asked: Vec::new(), first: true };
        all.asked = all.needing(0..1);
        all
    }

    /// The patches of some turns that need a group as things stand.
    fn needing(&self, turns: std::ops::Range<usize>) -> Vec<u32> {
        let across = self.band.xs.len();
        self.band
            .turns(turns)
            .filter(|(x, y)| self.band.needs::<P>(&self.done, self.y0, *x, *y))
            .map(|(x, y)| (y.div_ceil(self.stride) * across + x.div_ceil(self.stride)) as u32)
            .collect()
    }

    /// Of the patches that were `asked` for, those that get a group, given a bit for each step
    /// that leads to one of the group, `words` of them for each patch. From then on others are
    /// asked for.
    pub(crate) fn go(&mut self, members: &[u32]) -> Vec<u32> {
        let (w, h) = (self.band.g.width, self.band.g.height);
        let words = self.steps.len().div_ceil(32);
        let across = self.band.xs.len();
        let place = |n: usize, end: usize| (n * self.stride).min(end - P);
        let mut out = Vec::new();
        for (me, bits) in std::mem::take(&mut self.asked).into_iter().zip(members.chunks_exact(words)) {
            let (x, y) = (place(me as usize % across, w), place(me as usize / across, h));
            if !self.band.needs::<P>(&self.done, self.y0, x, y) {
                continue;
            }
            out.push(me);
            let here = (y - self.y0) * w + x;
            for (k, word) in bits.iter().enumerate() {
                let mut left = *word;
                while left != 0 {
                    let (dx, dy) = self.steps[k * 32 + left.trailing_zeros() as usize];
                    left &= left - 1;
                    let at = here.wrapping_add_signed(dy * w as isize + dx);
                    for r in 0..P {
                        if let Ok(row) = <&mut [u8; P]>::try_from(&mut self.done[at + r * w..][..P]) {
                            *row = row.map(|n| n.saturating_add(1));
                        }
                    }
                }
            }
        }
        if std::mem::replace(&mut self.first, false) {
            self.asked = self.needing(1..4);
        }
        out
    }
}

/// The groups of a few reference rows; the unit of parallel work.
struct Band<'a> {
    noisy: &'a [f32],
    guide: &'a [f32],
    task: Task,
    g: &'a Grid<'a>,
    near: &'a [(isize, isize)],
    /// The same steps in the order of the places they lead to.
    by_row: &'a [(isize, isize)],
    /// Where patches lie two photosites apart both ways: the longest such step within reach.
    even: Option<usize>,
    keep: usize,
    reach: usize,
    rows: &'a [usize],
    xs: &'a [usize],
    plain: bool,
}

impl Band<'_> {
    /// First row, weighted sums and weights of the rows this band touches.
    fn run<const P: usize, const N: usize, const D: usize>(&self) -> (usize, Vec<f32>, Vec<f32>) {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            // The sizes written out by hand: 4×4 for any task, 6×6 with a guide.
            let by_hand = (N, D) == (16, 16) || (N, D, self.task) == (36, 40, Task::Again);
            // SAFETY: the processor was just asked for both. The plain code is the same Rust as
            // without them; the last bits differ from a processor without fused multiply-add,
            // never between threads, and never between the plain code and that by hand.
            return unsafe {
                if by_hand && !self.plain {
                    avx2::run::<P, N, D>(self)
                } else {
                    self.run_fma::<P, N, D>()
                }
            };
        }
        self.body::<P, N, D, false>()
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,fma")]
    unsafe fn run_fma<const P: usize, const N: usize, const D: usize>(&self) -> (usize, Vec<f32>, Vec<f32>) {
        self.body::<P, N, D, true>()
    }

    #[inline(always)]
    fn body<const P: usize, const N: usize, const D: usize, const FMA: bool>(&self) -> (usize, Vec<f32>, Vec<f32>) {
        let Band { noisy, guide, task, g, near, keep, reach, rows, .. } = *self;
        let (w, h) = (g.width, g.height);
        let y0 = rows[0].saturating_sub(reach);
        let y1 = (rows[rows.len() - 1] + reach + P).min(h);
        let mut s = vec![0f32; (y1 - y0) * w];
        let mut n = vec![0f32; (y1 - y0) * w];
        let mut found: Vec<(f32, u32)> = Vec::with_capacity(near.len());
        let mut group: Vec<[f32; D]> = Vec::with_capacity(keep);
        let mut like: Vec<[f32; D]> = Vec::with_capacity(keep);
        // Estimates so far. Every other reference patch first, so that the rest often find their
        // place covered.
        let mut done = vec![0u8; (y1 - y0) * w];
        for (x, y) in self.order() {
            if !self.needs::<P>(&done, y0, x, y) {
                continue;
            }
            let here = take::<P, D>(guide, w, x, y);
            found.clear();
            for &(dx, dy) in near {
                let (px, py) = (x as isize + dx, y as isize + dy);
                if px < 0 || py < 0 || px as usize + P > w || py as usize + P > h {
                    continue;
                }
                let at = py as usize * w + px as usize;
                let mut d = 0f32;
                for r in 0..P {
                    let row = &guide[at + r * w..at + r * w + P];
                    for c in 0..P {
                        let e = row[c] - here[r * P + c];
                        d += e * e;
                    }
                }
                found.push((d, at as u32));
            }
            let k = keep.min(found.len());
            if k < found.len() {
                found.select_nth_unstable_by(k - 1, |a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            }
            found.truncate(k);
            found.sort_unstable_by_key(|f| f.1);
            group.clear();
            like.clear();
            for f in &found {
                let (px, py) = (f.1 as usize % w, f.1 as usize / w);
                group.push(take::<P, D>(noisy, w, px, py));
                if task == Task::Again {
                    like.push(take::<P, D>(guide, w, px, py));
                }
            }
            let trust = if task == Task::Residual { keep_shared::<N, D, FMA>(&mut group, 1.6 * g.shared) } else { shrink::<N, D, FMA>(&mut group, (task == Task::Again).then_some(&like[..])) };
            for (f, p) in found.iter().zip(&group) {
                let at = f.1 as usize - y0 * w;
                for r in 0..P {
                    let to = at + r * w..at + r * w + P;
                    s[to.clone()].iter_mut().zip(&p[r * P..]).for_each(|(s, p)| *s += trust * p);
                    n[to.clone()].iter_mut().for_each(|n| *n += trust);
                    done[to].iter_mut().for_each(|n| *n = n.saturating_add(1));
                }
            }
        }
        (y0, s, n)
    }

    /// Where the band's reference patches are, in the order of their turns: every other one
    /// first, so that the rest often find their place covered.
    fn order(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.turns(0..4)
    }

    /// Those of some of the four turns.
    fn turns(&self, which: std::ops::Range<usize>) -> impl Iterator<Item = (usize, usize)> + '_ {
        let turns = [(0, 0), (1, 1), (1, 0), (0, 1)].into_iter().skip(which.start).take(which.len());
        turns.flat_map(move |(odd_x, odd_y)| {
            let rows = self.rows.iter().copied().skip(odd_y).step_by(2);
            rows.flat_map(move |y| self.xs.iter().copied().skip(odd_x).step_by(2).map(move |x| (x, y)))
        })
    }

    /// Does the patch at `x`, `y` still need a group, given the estimates `done` from row `y0` on?
    #[inline(always)]
    fn needs<const P: usize>(&self, done: &[u8], y0: usize, x: usize, y: usize) -> bool {
        let g = self.g;
        let wanted = match self.task {
            Task::Residual => return true,
            Task::Again if (0..4).all(|k| g.second(x + k % 2 * (P - 1), y + k / 2 * (P - 1)) == 0.0) => return false,
            _ => g.wanted(x + P / 2, y + P / 2),
        };
        // Whole numbers reach `wanted` where they reach the next whole one: 6 at most.
        let enough = wanted.ceil() as u8;
        let there = |r: usize| (y - y0 + r) * g.width + x;
        !(0..P).all(|r| done[there(r)..][..P].iter().fold(true, |all, n| all & (*n >= enough)))
    }
}

/// The largest variance that pure noise shows in a group of `n` patches of `N` values
/// (Marchenko–Pastur edge), `wider` because patches that overlap are not independent.
#[inline(never)]
fn edge<const N: usize>(n: f32, wider: f32) -> f32 {
    wider * (1.0 + (N as f32 / n).sqrt()).powi(2)
}

#[inline(always)]
fn take<const P: usize, const D: usize>(d: &[f32], w: usize, x: usize, y: usize) -> [f32; D] {
    let mut p = [0f32; D];
    for r in 0..P {
        p[r * P..r * P + P].copy_from_slice(&d[(y + r) * w + x..(y + r) * w + x + P]);
    }
    p
}

/// Numbers the processor takes at once; `D` is a multiple of it.
const LANES: usize = 8;

/// `to += k·v`
#[inline(always)]
fn add<const D: usize, const FMA: bool>(to: &mut [f32; D], k: f32, v: &[f32; D]) {
    for i in 0..D {
        to[i] = if FMA { k.mul_add(v[i], to[i]) } else { to[i] + k * v[i] };
    }
}

#[inline(always)]
fn dot<const D: usize, const FMA: bool>(a: &[f32; D], b: &[f32; D]) -> f32 {
    let mut t = [0f32; LANES];
    for i in 0..D / LANES {
        for l in 0..LANES {
            let (a, b) = (a[i * LANES + l], b[i * LANES + l]);
            t[l] = if FMA { a.mul_add(b, t[l]) } else { t[l] + a * b };
        }
    }
    ((t[0] + t[1]) + (t[2] + t[3])) + ((t[4] + t[5]) + (t[6] + t[7]))
}

/// `Σ p·pᵀ / n` over a group from which `centre` is taken off.
#[inline(always)]
fn square<const N: usize, const D: usize, const FMA: bool>(group: &[[f32; D]], centre: &[f32; D]) -> [[f32; D]; D] {
    let mut out = [[0f32; D]; D];
    for p in group {
        let mut d = *p;
        (0..D).for_each(|i| d[i] -= centre[i]);
        for i in 0..N {
            add::<D, FMA>(&mut out[i], d[i], &d);
        }
    }
    let n = group.len() as f32;
    out[..N].iter_mut().for_each(|row| row.iter_mut().for_each(|v| *v /= n));
    out
}

/// Replace each patch by its most likely clean value given the group; returns how much the
/// result is worth against overlapping groups (one over the noise left in it).
#[inline(always)]
fn shrink<const N: usize, const D: usize, const FMA: bool>(group: &mut [[f32; D]], pilot: Option<&[[f32; D]]>) -> f32 {
    let n = group.len() as f32;
    let mean = |set: &[[f32; D]]| {
        let mut m = [0f32; D];
        for p in set {
            (0..D).for_each(|i| m[i] += p[i]);
        }
        m.map(|v| v / n)
    };
    let centre = mean(group);
    let Some(like) = pilot else {
        let mut cov = square::<N, D, FMA>(group, &centre);
        let found = clip::<N, D, FMA>(&mut cov, n, 1.0);
        found.keep::<FMA>(group, &centre, &centre);
        return 1.0 / (found.kept() + N as f32 / n).max(0.05);
    };
    let mut cov = square::<N, D, FMA>(like, &mean(like));
    let filter = wiener::<N, D, FMA>(&mut cov);
    let left = (0..N).map(|i| filter[i][i]).sum::<f32>() + N as f32 / n;
    for p in group.iter_mut() {
        let mut d = *p;
        (0..D).for_each(|i| d[i] -= centre[i]);
        *p = centre;
        for j in 0..N {
            add::<D, FMA>(p, d[j], &filter[j]);
        }
    }
    1.0 / left.max(0.05)
}

/// Keep of each patch of a residual only the directions the group shares beyond noise.
#[inline(always)]
fn keep_shared<const N: usize, const D: usize, const FMA: bool>(group: &mut [[f32; D]], wider: f32) -> f32 {
    let mut power = square::<N, D, FMA>(group, &[0.0; D]);
    let found = clip::<N, D, FMA>(&mut power, group.len() as f32, wider);
    found.keep::<FMA>(group, &[0.0; D], &[0.0; D]);
    1.0
}

/// `C(C+1)⁻¹` for the covariance of an already clean group.
#[inline(always)]
fn wiener<const N: usize, const D: usize, const FMA: bool>(c: &mut [[f32; D]; D]) -> [[f32; D]; D] {
    // = 1 - (C+1)⁻¹, inverted in place by Gauss–Jordan; C+1 is positive with a unit floor, so no
    // pivoting.
    for i in 0..N {
        c[i][i] += 1.0;
    }
    for i in 0..N {
        let k = 1.0 / c[i][i].max(1e-6);
        c[i][i] = 1.0;
        c[i].iter_mut().for_each(|v| *v *= k);
        let row = c[i];
        for (r, line) in c[..N].iter_mut().enumerate() {
            if r != i {
                let f = std::mem::replace(&mut line[i], 0.0);
                add::<D, FMA>(line, -f, &row);
            }
        }
    }
    for (i, row) in c[..N].iter_mut().enumerate() {
        row.iter_mut().for_each(|v| *v = -*v);
        row[i] += 1.0;
    }
    *c
}

/// The directions in which a group differs by more than noise, and how much of each to keep.
struct Found<const D: usize> {
    dirs: [[f32; D]; D],
    gain: [f32; D],
    n: usize,
}

impl<const D: usize> Found<D> {
    fn kept(&self) -> f32 {
        self.gain[..self.n].iter().sum()
    }

    /// Each patch of a group becomes `to` plus what it has along these directions from `from`.
    #[inline(always)]
    fn keep<const FMA: bool>(&self, group: &mut [[f32; D]], from: &[f32; D], to: &[f32; D]) {
        for p in group.iter_mut() {
            let mut d = *p;
            (0..D).for_each(|i| d[i] -= from[i]);
            *p = *to;
            for (dir, gain) in self.dirs[..self.n].iter().zip(&self.gain) {
                add::<D, FMA>(p, gain * dot::<D, FMA>(&d, dir), dir);
            }
        }
    }
}

/// The same filter from a noisy group: directions whose variance noise alone could explain are
/// dropped, the others keep their excess over 1.
#[inline(always)]
fn clip<const N: usize, const D: usize, const FMA: bool>(c: &mut [[f32; D]; D], n: f32, wider: f32) -> Found<D> {
    let edge = edge::<N>(n, wider);
    let mut out = Found { dirs: [[0f32; D]; D], gain: [0.0; D], n: 0 };
    // Few directions stand out, mostly none to three: they are taken off one by one, the
    // strongest first, until a cheap exact test says that none is left.
    for _ in 0..N {
        if below::<N, D, FMA>(c, edge) {
            break;
        }
        // The strongest direction outgrows the others in the powers of the matrix: first its
        // fourth, then a vector sent through that a few times.
        let mut p = *c;
        for _ in 0..2 {
            let size = (0..N).map(|i| p[i][i]).fold(1e-20f32, f32::max);
            let mut q = [[0f32; D]; D];
            for i in 0..N {
                for k in 0..N {
                    add::<D, FMA>(&mut q[i], p[i][k] / size, &p[k]);
                }
            }
            p = q;
        }
        let through = |m: &[[f32; D]; D], v: &[f32; D]| {
            let mut to = [0f32; D];
            (0..N).for_each(|k| add::<D, FMA>(&mut to, v[k], &m[k]));
            to
        };
        let unit = |v: [f32; D]| {
            let size = dot::<D, FMA>(&v, &v).sqrt().max(1e-20);
            v.map(|v| v / size)
        };
        let most = (0..N).fold(0, |a, i| if p[i][i] > p[a][a] { i } else { a });
        let mut dir = unit(p[most]);
        for _ in 0..4 {
            dir = unit(through(&p, &dir));
        }
        let l = dot::<D, FMA>(&through(c, &dir), &dir);
        if !(l > edge) {
            break;
        }
        for i in 0..N {
            add::<D, FMA>(&mut c[i], -l * dir[i], &dir);
        }
        out.dirs[out.n] = dir;
        out.gain[out.n] = 1.0 - 1.0 / l;
        out.n += 1;
    }
    out
}

/// Is every variance in `c` below `edge`? Then `edge - c` is positive and has a Cholesky factor.
#[inline(always)]
fn below<const N: usize, const D: usize, const FMA: bool>(c: &[[f32; D]; D], edge: f32) -> bool {
    let mut a = [[0f32; D]; D];
    for i in 0..N {
        for j in 0..D {
            a[i][j] = -c[i][j];
        }
        a[i][i] += edge;
    }
    for i in 0..N {
        if !(a[i][i] > 0.0) {
            return false;
        }
        let row = a[i];
        for r in i + 1..N {
            let f = row[r] / row[i];
            add::<D, FMA>(&mut a[r], -f, &row);
        }
    }
    true
}

//! The denoiser that needs no training: groups of look-alike mosaic patches (non-local Bayes,
//! after Lebrun, Buades & Morel, "A Nonlocal Bayesian Image Denoising Algorithm", SIAM J.
//! Imaging Sciences 2013).
//!
//! A patch is taken straight from the mosaic and compared only with patches that sit on the
//! same filter colours, so nothing is interpolated and Bayer and X-Trans need no separate code.
//! Within a group the covariance tells signal (shared) from noise (known: variance 1).

use rayon::prelude::*;

/// Lattice steps of the colour pattern, and the picture's size.
pub(crate) struct Grid<'a> {
    pub width: usize,
    pub height: usize,
    pub steps: [(isize, isize); 2],
    /// How much further than independent noise this camera's noise can look like a pattern (≥ 1).
    pub shared: f32,
    /// Read before each band; once it says so the answer is unusable.
    pub stop: crate::Stop<'a>,
}

impl Grid<'_> {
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
    refine(noisy, &pass::<4, 16>(noisy, None, g, 48, 11, 3), g)
}

/// Clean it again from the sensor's own values, using an earlier estimate only to find which
/// patches belong together and how much each kind of detail stands above the noise.
pub(crate) fn refine(noisy: &[f32], estimate: &[f32], g: &Grid) -> Vec<f32> {
    pass::<6, 36>(noisy, Some(estimate), g, 72, 13, 4)
}

/// Give back what an estimate dropped: look-alike places (by the estimate) are searched for
/// anything in `noisy - estimate` that they share and that noise alone cannot explain.
pub(crate) fn recover(noisy: &[f32], estimate: &[f32], g: &Grid) -> Vec<f32> {
    let raw: Vec<f32> = noisy.par_iter().zip(estimate).map(|(n, e)| n - e).collect();
    // One wild photosite must not pass for a pattern that its whole group shares: no difference
    // may stand more than three deviations out of those around it.
    let lost: Vec<f32> = raw
        .par_iter()
        .enumerate()
        .map(|(i, v)| {
            let (lo, hi) = g.around(&raw, i % g.width, i / g.width);
            v.clamp(lo.min(0.0) - 3.0, hi.max(0.0) + 3.0)
        })
        .collect();
    let back = groups::<4, 16>(&lost, estimate, Task::Residual, g, 72, 11, 3);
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

/// `P`×`P` patches (`D` = P²), `keep` of them per group within `reach` pixels, one group every
/// `stride` pixels.
fn pass<const P: usize, const D: usize>(
    noisy: &[f32],
    pilot: Option<&[f32]>,
    g: &Grid,
    keep: usize,
    reach: isize,
    stride: usize,
) -> Vec<f32> {
    let task = if pilot.is_some() { Task::Again } else { Task::First };
    groups::<P, D>(noisy, pilot.unwrap_or(noisy), task, g, keep, reach, stride)
}

fn groups<const P: usize, const D: usize>(
    noisy: &[f32],
    guide: &[f32],
    task: Task,
    g: &Grid,
    keep: usize,
    reach: isize,
    stride: usize,
) -> Vec<f32> {
    let (w, h) = (g.width, g.height);
    if w < P || h < P {
        return noisy.to_vec();
    }
    let [u, v] = g.steps;
    let mut near: Vec<(isize, isize)> = (-reach..=reach)
        .flat_map(|i| (-reach..=reach).map(move |j| (i * u.0 + j * v.0, i * u.1 + j * v.1)))
        .filter(|(x, y)| x.abs() <= reach && y.abs() <= reach)
        .collect();
    near.sort_by_key(|(x, y)| (x * x + y * y, *y, *x));
    let refs = |n: usize| -> Vec<usize> {
        let mut r: Vec<usize> = (0..=n - P).step_by(stride).collect();
        if r.last() != Some(&(n - P)) {
            r.push(n - P);
        }
        r
    };
    let (xs, ys) = (refs(w), refs(h));
    let mut sum = vec![0f32; w * h];
    let mut weight = vec![0f32; w * h];
    let bands: Vec<&[usize]> = ys.chunks(8).collect();
    // A few bands at a time, added in order: the same bytes for any number of threads.
    for some in bands.chunks(16) {
        if (g.stop)() {
            break;
        }
        let done: Vec<(usize, Vec<f32>, Vec<f32>)> = some
            .par_iter()
            .map(|rows| {
                if (g.stop)() {
                    return (0, Vec::new(), Vec::new());
                }
                let job = Band { noisy, guide, task, g, near: &near, keep, reach: reach as usize, rows, xs: &xs };
                job.run::<P, D>()
            })
            .collect();
        for (y0, s, n) in done {
            sum[y0 * w..].iter_mut().zip(&s).for_each(|(o, v)| *o += v);
            weight[y0 * w..].iter_mut().zip(&n).for_each(|(o, v)| *o += v);
        }
    }
    sum.iter().zip(&weight).zip(noisy).map(|((s, n), v)| if *n > 0.0 { s / n } else if task == Task::Residual { 0.0 } else { *v }).collect()
}

/// The groups of a few reference rows; the unit of parallel work.
struct Band<'a> {
    noisy: &'a [f32],
    guide: &'a [f32],
    task: Task,
    g: &'a Grid<'a>,
    near: &'a [(isize, isize)],
    keep: usize,
    reach: usize,
    rows: &'a [usize],
    xs: &'a [usize],
}

impl Band<'_> {
    /// First row, weighted sums and weights of the rows this band touches.
    fn run<const P: usize, const D: usize>(&self) -> (usize, Vec<f32>, Vec<f32>) {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            // SAFETY: the processor was just asked for both. The code is the same Rust; the last
            // bits differ from a processor without fused multiply-add, never between threads.
            return unsafe { self.run_fma::<P, D>() };
        }
        self.body::<P, D, false>()
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,fma")]
    unsafe fn run_fma<const P: usize, const D: usize>(&self) -> (usize, Vec<f32>, Vec<f32>) {
        self.body::<P, D, true>()
    }

    #[inline(always)]
    fn body<const P: usize, const D: usize, const FMA: bool>(&self) -> (usize, Vec<f32>, Vec<f32>) {
        let Band { noisy, guide, task, g, near, keep, reach, rows, xs } = *self;
        let (w, h) = (g.width, g.height);
        let y0 = rows[0].saturating_sub(reach);
        let y1 = (rows[rows.len() - 1] + reach + P).min(h);
        let mut s = vec![0f32; (y1 - y0) * w];
        let mut n = vec![0f32; (y1 - y0) * w];
        let mut found: Vec<(f32, u32)> = Vec::with_capacity(near.len());
        let mut group: Vec<[f32; D]> = Vec::with_capacity(keep);
        let mut like: Vec<[f32; D]> = Vec::with_capacity(keep);
        for &y in rows {
            for &x in xs {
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
                let trust = if task == Task::Residual { keep_shared::<D, FMA>(&mut group, 1.6 * g.shared) } else { shrink::<D, FMA>(&mut group, (task == Task::Again).then_some(&like[..])) };
                for (f, p) in found.iter().zip(&group) {
                    let at = f.1 as usize - y0 * w;
                    for r in 0..P {
                        for c in 0..P {
                            s[at + r * w + c] += trust * p[r * P + c];
                            n[at + r * w + c] += trust;
                        }
                    }
                }
            }
        }
        (y0, s, n)
    }
}

#[inline(always)]
fn take<const P: usize, const D: usize>(d: &[f32], w: usize, x: usize, y: usize) -> [f32; D] {
    let mut p = [0f32; D];
    for r in 0..P {
        p[r * P..r * P + P].copy_from_slice(&d[(y + r) * w + x..(y + r) * w + x + P]);
    }
    p
}

/// `to += k·v`
#[inline(always)]
fn add<const D: usize, const FMA: bool>(to: &mut [f32; D], k: f32, v: &[f32; D]) {
    for i in 0..D {
        to[i] = if FMA { k.mul_add(v[i], to[i]) } else { to[i] + k * v[i] };
    }
}

/// Replace each patch by its most likely clean value given the group; returns how much the
/// result is worth against overlapping groups (one over the noise left in it).
#[inline(always)]
fn shrink<const D: usize, const FMA: bool>(group: &mut [[f32; D]], pilot: Option<&[[f32; D]]>) -> f32 {
    let n = group.len() as f32;
    let mean = |set: &[[f32; D]]| {
        let mut m = [0f32; D];
        for p in set {
            (0..D).for_each(|i| m[i] += p[i]);
        }
        m.map(|v| v / n)
    };
    let centre = mean(group);
    let model = pilot.unwrap_or(group);
    let model_centre = if pilot.is_some() { mean(model) } else { centre };
    let mut cov = [[0f32; D]; D];
    for p in model {
        let mut d = *p;
        (0..D).for_each(|i| d[i] -= model_centre[i]);
        for i in 0..D {
            add::<D, FMA>(&mut cov[i], d[i], &d);
        }
    }
    cov.iter_mut().flatten().for_each(|v| *v /= n);
    let filter = if pilot.is_some() { wiener::<D, FMA>(&mut cov) } else { clip::<D, FMA>(&mut cov, n, 1.0) };
    let left: f32 = (0..D).map(|i| filter[i][i]).sum::<f32>() + D as f32 / n;
    for p in group.iter_mut() {
        let mut d = *p;
        (0..D).for_each(|i| d[i] -= centre[i]);
        let mut out = centre;
        for j in 0..D {
            add::<D, FMA>(&mut out, d[j], &filter[j]);
        }
        *p = out;
    }
    1.0 / left.max(0.05)
}

/// Keep of each patch of a residual only the directions the group shares beyond noise.
#[inline(always)]
fn keep_shared<const D: usize, const FMA: bool>(group: &mut [[f32; D]], wider: f32) -> f32 {
    let n = group.len() as f32;
    let mut power = [[0f32; D]; D];
    for p in group.iter() {
        for i in 0..D {
            add::<D, FMA>(&mut power[i], p[i] / n, p);
        }
    }
    let filter = clip::<D, FMA>(&mut power, n, wider);
    for p in group.iter_mut() {
        let d = std::mem::replace(p, [0f32; D]);
        for j in 0..D {
            add::<D, FMA>(p, d[j], &filter[j]);
        }
    }
    1.0
}

/// `C(C+1)⁻¹` for the covariance of an already clean group.
#[inline(always)]
fn wiener<const D: usize, const FMA: bool>(c: &mut [[f32; D]; D]) -> [[f32; D]; D] {
    // = 1 - (C+1)⁻¹, inverted in place by Gauss–Jordan; C+1 is positive with a unit floor, so no
    // pivoting.
    for i in 0..D {
        c[i][i] += 1.0;
    }
    for i in 0..D {
        let k = 1.0 / c[i][i].max(1e-6);
        c[i][i] = 1.0;
        c[i].iter_mut().for_each(|v| *v *= k);
        let row = c[i];
        for (r, line) in c.iter_mut().enumerate() {
            if r != i {
                let f = std::mem::replace(&mut line[i], 0.0);
                add::<D, FMA>(line, -f, &row);
            }
        }
    }
    for (i, row) in c.iter_mut().enumerate() {
        row.iter_mut().for_each(|v| *v = -*v);
        row[i] += 1.0;
    }
    *c
}

/// The same filter from a noisy group: directions whose variance noise alone could explain are
/// dropped, the others keep their excess over 1.
#[inline(always)]
fn clip<const D: usize, const FMA: bool>(c: &mut [[f32; D]; D], n: f32, wider: f32) -> [[f32; D]; D] {
    // The largest variance that pure noise shows in a group of n (Marchenko–Pastur edge),
    // `wider` because patches that overlap are not independent.
    let edge = wider * (1.0 + (D as f32 / n).sqrt()).powi(2);
    let mut out = [[0f32; D]; D];
    // Few directions stand out, mostly none to three: they are taken off one by one, the
    // strongest first, until a cheap exact test says that none is left.
    for _ in 0..D {
        if below::<D, FMA>(c, edge) {
            break;
        }
        // The strongest direction outgrows the others in the matrix's 16th power.
        let mut p = *c;
        for _ in 0..4 {
            let size = (0..D).map(|i| p[i][i]).fold(1e-20f32, f32::max);
            let mut q = [[0f32; D]; D];
            for i in 0..D {
                for k in 0..D {
                    add::<D, FMA>(&mut q[i], p[i][k] / size, &p[k]);
                }
            }
            p = q;
        }
        let most = (0..D).fold(0, |a, i| if p[i][i] > p[a][a] { i } else { a });
        let mut dir = p[most];
        let mut l = 0.0;
        for _ in 0..3 {
            let size = dir.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-20);
            dir.iter_mut().for_each(|v| *v /= size);
            let mut next = [0f32; D];
            for k in 0..D {
                add::<D, FMA>(&mut next, dir[k], &c[k]);
            }
            l = (0..D).map(|j| next[j] * dir[j]).sum::<f32>();
            // The last round only measures.
            p[0] = dir;
            dir = next;
        }
        let dir = p[0];
        if !(l > edge) {
            break;
        }
        let gain = 1.0 - 1.0 / l;
        for i in 0..D {
            add::<D, FMA>(&mut out[i], gain * dir[i], &dir);
            add::<D, FMA>(&mut c[i], -l * dir[i], &dir);
        }
    }
    out
}

/// Is every variance in `c` below `edge`? Then `edge - c` is positive and has a Cholesky factor.
#[inline(always)]
fn below<const D: usize, const FMA: bool>(c: &[[f32; D]; D], edge: f32) -> bool {
    let mut a = [[0f32; D]; D];
    for i in 0..D {
        for j in 0..D {
            a[i][j] = -c[i][j];
        }
        a[i][i] += edge;
    }
    for i in 0..D {
        if !(a[i][i] > 0.0) {
            return false;
        }
        let row = a[i];
        for r in i + 1..D {
            let f = row[r] / row[i];
            add::<D, FMA>(&mut a[r], -f, &row);
        }
    }
    true
}

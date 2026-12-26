//! Burst merge: several frames of one scene become one cleaner frame, still a mosaic.
//!
//! The reference frame decides the picture: its geometry, its moment, its framing. Every other
//! frame is lined up with it to a fraction of a pixel, and adds light only where the noise
//! model says it shows the same thing; elsewhere the reference stands alone, so what moved can
//! not ghost and no place gets worse than the single frame.
//!
//! A shifted frame samples the scene between the reference's photosites, and in other colours.
//! So each output point gathers the photosites that landed near it, from every frame, with a
//! kernel that narrows where the picture changes faster than the noise (after Wronski et al.,
//! "Handheld Multi-Frame Super-Resolution", SIGGRAPH 2019). That gives both a merged mosaic for
//! the later stages and a full-colour picture in which little had to be interpolated.

mod align;
mod eight;
#[cfg(test)]
mod tests;

use crate::noise::NoiseModel;
use crate::{Cfa, Mosaic};
use align::{Flow, Plane};
use eight::{Eight, Lanes, Plain};
use rayon::prelude::*;

/// What the merge did with one input frame.
#[derive(Clone, Debug, PartialEq)]
pub enum Used {
    Reference,
    /// The share of the picture this frame contributed to.
    Merged(f32),
    /// Left out, and why.
    Rejected(&'static str),
}

#[derive(Clone, Debug)]
pub struct Report {
    pub reference: usize,
    pub frames: Vec<Used>,
    /// Mean over the picture of how many frames the noise fell by: 1 = a single frame.
    pub effective_frames: f32,
}

/// The merged burst as one cleaner frame.
pub struct Merged {
    /// Same colour filter, size and white balance as the reference frame.
    pub mosaic: Mosaic,
    /// Variance of the noise left in each photosite, in `mosaic.data` units squared.
    pub variance: Vec<f32>,
    pub report: Report,
}

/// The merged burst in full colour, straight from every frame's photosites: where hand shake
/// moved other colours onto a point, nothing has to be guessed there.
pub struct MergedRgb {
    pub width: usize,
    pub height: usize,
    /// Interleaved camera RGB: white-balanced, before the colour matrix, 1.0 = sensor white on
    /// green, not clamped.
    pub rgb: Vec<f32>,
    /// Variance of the noise left in each value of `rgb`.
    pub variance: Vec<f32>,
    /// 0..1 per pixel: how far `rgb` can be trusted over a demosaic of the merged mosaic. 0 where
    /// the reference stands alone (something moved), 1 where three or more frames agree.
    pub support: Vec<f32>,
}

/// Merge `frames` onto `reference` (the sharpest frame when `None`).
pub fn merge(frames: &[Mosaic], reference: Option<usize>) -> Result<Merged, String> {
    merge_with(frames, reference, &Tuning::default(), &mut Lab::default()).map(|m| m.0)
}

/// [`merge`], and the same frames in full colour from the same pass.
pub fn merge_rgb(frames: &[Mosaic], reference: Option<usize>) -> Result<(Merged, MergedRgb), String> {
    merge_with(frames, reference, &Tuning::default(), &mut Lab::default())
}

/// The colours at half size, each averaged with a small round window that the filter pattern
/// can not disturb: what the frames are compared by.
struct Small {
    w: usize,
    h: usize,
    d: Vec<[f32; 3]>,
}

/// Weights of the 6×6 photosites round a half-size pixel, per place in the filter pattern.
struct Window {
    period: usize,
    /// Per phase: (dx, dy, colour, weight), weights summing to 1 per colour.
    k: Vec<Vec<(isize, isize, usize, f32)>>,
}

impl Small {
    fn brighten(&mut self, gain: f32) {
        self.d.par_iter_mut().for_each(|v| *v = v.map(|v| v * gain));
    }
}

impl Window {
    fn new(cfa: &Cfa) -> Window {
        let (period, sigma) = match cfa {
            Cfa::Bayer(_) => (1, 1.0f32),
            Cfa::XTrans(_) => (3, 1.2),
        };
        let k = (0..period * period)
            .map(|p| {
                let (px, py) = (p % period * 2, p / period * 2);
                let mut v = Vec::new();
                let mut sum = [0f32; 3];
                for dy in -2isize..4 {
                    for dx in -2isize..4 {
                        let c = cfa.at((px as isize + dx + 6) as usize, (py as isize + dy + 6) as usize);
                        let r = (dx as f32 - 0.5).powi(2) + (dy as f32 - 0.5).powi(2);
                        let f = (-r / (2.0 * sigma * sigma)).exp();
                        sum[c] += f;
                        v.push((dx, dy, c, f));
                    }
                }
                v.iter_mut().for_each(|s| s.3 /= sum[s.2]);
                v
            })
            .collect();
        Window { period, k }
    }

    fn small(&self, m: &Mosaic, gain: f32) -> Small {
        let (w, h) = (m.width / 2, m.height / 2);
        let mut d = vec![[0f32; 3]; w * h];
        d.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
            for (x, o) in row.iter_mut().enumerate() {
                let k = &self.k[y % self.period * self.period + x % self.period];
                let (fx, fy) = (2 * x as isize, 2 * y as isize);
                let mut s = [0f32; 3];
                if x >= 1 && y >= 1 && x + 2 < w && y + 2 < h {
                    for &(dx, dy, c, f) in k {
                        s[c] += f * m.data[((fy + dy) * m.width as isize + fx + dx) as usize];
                    }
                } else {
                    let mut n = [1e-9f32; 3];
                    for &(dx, dy, c, f) in k {
                        let (xx, yy) = (fx + dx, fy + dy);
                        if xx >= 0 && yy >= 0 && xx < m.width as isize && yy < m.height as isize {
                            s[c] += f * m.data[yy as usize * m.width + xx as usize];
                            n[c] += f;
                        }
                    }
                    (0..3).for_each(|c| s[c] /= n[c]);
                }
                *o = s.map(|v| v * gain);
            }
        });
        Small { w, h, d }
    }

    /// Noise of a half-size pixel after a further blur, as a share of one photosite's variance.
    fn noise_after(&self, blur: &[f32]) -> [f32; 3] {
        let r = blur.len() as isize / 2;
        let mut out = [0f32; 3];
        for p in 0..self.period * self.period {
            let (px, py) = ((p % self.period) as isize, (p / self.period) as isize);
            let side = 4 * r + 6;
            let mut sum = vec![(0f32, 0usize); (side * side) as usize];
            for j in -r..=r {
                for i in -r..=r {
                    let n = self.period as isize;
                    let k = &self.k[((py + j).rem_euclid(n) * n + (px + i).rem_euclid(n)) as usize];
                    let f = blur[(i + r) as usize] * blur[(j + r) as usize];
                    for &(dx, dy, c, g) in k {
                        let q = &mut sum[((2 * (j + r) + dy + 2) * side + 2 * (i + r) + dx + 2) as usize];
                        *q = (q.0 + f * g, c);
                    }
                }
            }
            sum.iter().for_each(|(v, c)| out[*c] += v * v / (self.period * self.period) as f32);
        }
        out
    }
}

fn gaussian(sigma: f32) -> Vec<f32> {
    let r = (2.5 * sigma).ceil() as isize;
    let k: Vec<f32> = (-r..=r).map(|i| (-((i * i) as f32) / (2.0 * sigma * sigma)).exp()).collect();
    let s: f32 = k.iter().sum();
    k.iter().map(|v| v / s).collect()
}

/// Separable blur with mirrored edges, `N` interleaved channels.
fn blur<const N: usize>(d: &[[f32; N]], w: usize, h: usize, k: &[f32]) -> Vec<[f32; N]> {
    let r = k.len() as isize / 2;
    let edge = |v: isize, n: usize| (if v < 0 { -v } else { v }).min(2 * n as isize - 2 - v.max(n as isize - 1)).max(0) as usize;
    let mut a = vec![[0f32; N]; w * h];
    a.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let src = &d[y * w..(y + 1) * w];
        for (x, o) in row.iter_mut().enumerate() {
            for (i, f) in k.iter().enumerate() {
                let s = &src[edge(x as isize + i as isize - r, w).min(w - 1)];
                (0..N).for_each(|c| o[c] += f * s[c]);
            }
        }
    });
    let mut b = vec![[0f32; N]; w * h];
    b.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (i, f) in k.iter().enumerate() {
            let yy = edge(y as isize + i as isize - r, h).min(h - 1);
            for (o, s) in row.iter_mut().zip(&a[yy * w..(yy + 1) * w]) {
                (0..N).for_each(|c| o[c] += f * s[c]);
            }
        }
    });
    b
}

/// The mean of the three small colours has variance a·mean + b.
fn guide_noise(noise: &NoiseModel, share: [f32; 3]) -> (f32, f32) {
    let sum = |v: [f32; 3]| (0..3).map(|c| v[c] * share[c]).sum::<f32>() / 9.0;
    (sum(noise.gain).max(1e-9), sum(noise.read).max(1e-12))
}

/// Brightness on a scale where the noise has the same strength everywhere, about 1.
fn guide(s: &Small, noise: &NoiseModel, share: [f32; 3]) -> Plane {
    let (a, b) = guide_noise(noise, share);
    let d = s.d.par_iter().map(|v| 2.0 / a * (a * (v[0] + v[1] + v[2]) / 3.0 + b).max(b * 0.1 + 1e-12).sqrt()).collect();
    Plane { w: s.w, h: s.h, d }
}

/// Levels to divide `m` by the reference's brightness, from the coarsest guides once shifted:
/// the median over the frame, so what moved does not count.
fn exposure(r: &Plane, m: &Plane, shift: [f32; 2], light: impl Fn(f32) -> f32) -> f32 {
    let (dx, dy) = (shift[0] as isize, shift[1] as isize);
    let mut v = Vec::new();
    for y in 0..r.h as isize {
        for x in 0..r.w as isize {
            let (xx, yy) = (x + dx, y + dy);
            if xx >= 0 && yy >= 0 && xx < m.w as isize && yy < m.h as isize {
                let a = light(r.d[(y * r.w as isize + x) as usize]);
                let b = light(m.d[(yy * m.w as isize + xx) as usize]);
                v.push((a, b));
            }
        }
    }
    ratio(v)
}

/// Median of a/b over the brighter half of the pairs, 1 when there is nothing to compare.
fn ratio(mut v: Vec<(f32, f32)>) -> f32 {
    v.retain(|(a, b)| a.is_finite() && b.is_finite() && a.max(*b) < 0.8);
    v.sort_by(|p, q| (p.0 + p.1).total_cmp(&(q.0 + q.1)));
    let mut r: Vec<f32> = v[v.len() / 2..].iter().filter(|(a, b)| *a > 0.0 && *b > 0.0).map(|(a, b)| a / b).collect();
    if r.len() < 16 {
        return 1.0;
    }
    r.sort_by(f32::total_cmp);
    r[r.len() / 2]
}

/// The same median once the frames are lined up, on every fourth half-size pixel.
fn exposure_fine(r: &Small, m: &Small, flow: &Flow) -> f32 {
    let mut v = Vec::new();
    for y in (2..r.h).step_by(4) {
        let along = flow.row(y as f32);
        for x in (2..r.w).step_by(4) {
            let [du, dv] = along.at(x as f32);
            if let Some(s) = sample3(m, x as f32 + du, y as f32 + dv) {
                let a = r.d[y * r.w + x];
                v.push((a.iter().sum::<f32>() / 3.0, s.iter().sum::<f32>() / 3.0));
            }
        }
    }
    ratio(v)
}

/// What differs between experiments; the defaults are the engine.
#[derive(Clone, Debug)]
pub struct Tuning {
    /// Kernel width in photosites: for the full-colour picture, for the mosaic.
    pub sigma: f32,
    pub site: f32,
    pub slack: f32,
    pub t0: f32,
    pub t1: f32,
    pub robust: bool,
    /// How strongly detail across an edge narrows the kernel, and in every direction.
    pub across: f32,
    pub around: f32,
    /// The same for detail too fine for the half-size picture.
    pub fine: f32,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning { sigma: 0.8, site: 0.8, slack: 0.2, t0: 4.0, t1: 8.0, robust: true, across: 4.0, around: 0.4, fine: 2.0 }
    }
}

/// One accepted frame, lined up.
struct Lined<'a> {
    m: &'a Mosaic,
    gain: f32,
    flow: Flow,
    /// 0..1 per half-size pixel: does this frame show what the reference shows?
    same: Vec<f32>,
    noise: NoiseModel,
}

/// Alignments kept between experiments on the same frames.
#[doc(hidden)]
#[derive(Default)]
pub struct Lab {
    flows: Vec<Flow>,
    pub gains: Vec<f32>,
}

#[doc(hidden)]
pub fn merge_with(
    frames: &[Mosaic],
    reference: Option<usize>,
    t: &Tuning,
    lab: &mut Lab,
) -> Result<(Merged, MergedRgb), String> {
    if frames.is_empty() {
        return Err("no frames to merge".into());
    }
    frames.iter().try_for_each(Mosaic::check)?;
    let r = match reference {
        Some(r) if r < frames.len() => r,
        Some(r) => return Err(format!("reference {r} of {} frames", frames.len())),
        None => sharpest(frames),
    };
    let rf = &frames[r];
    let window = Window::new(&rf.cfa);
    let noise = NoiseModel::measure(rf);
    let share_of_noise = window.noise_after(&[1.0]);
    let share = share_of_noise;
    let rs = window.small(rf, 1.0);
    let rp = align::pyramid(guide(&rs, &noise, share));
    let top = rp.len() - 1;
    let (ga, gb) = guide_noise(&noise, share);
    let light = |g: f32| ((g * ga / 2.0).powi(2) - gb) / ga;
    let mut lined = Vec::new();
    let mut mean = Mean { sum: vec![[0.0; 3]; rs.d.len()], n: vec![0.0; rs.d.len()] };
    let mut used = vec![Used::Reference; frames.len()];
    for (i, f) in frames.iter().enumerate().filter(|(i, _)| *i != r) {
        if !same_camera(f, rf) {
            used[i] = Used::Rejected("another camera or crop");
            continue;
        }
        let mut s = window.small(f, 1.0);
        let mut pyr = align::pyramid(guide(&s, &noise, share));
        let (shift, _) = align::shift(&rp[top], &pyr[top]);
        let rough = exposure(&rp[top], &pyr[top], shift, light);
        if !(0.4..2.5).contains(&rough) {
            used[i] = Used::Rejected("another exposure");
            continue;
        }
        let mut gain = 1.0;
        if (rough - 1.0).abs() > 0.02 {
            gain = rough;
            s.brighten(gain);
            pyr = align::pyramid(guide(&s, &noise, share));
        }
        if lab.flows.len() <= lined.len() {
            lab.flows.push(align::align(&rp, &pyr, shift));
        }
        drop(pyr);
        let flow = lab.flows[lined.len()].clone();
        let fine = exposure_fine(&rs, &s, &flow);
        s.brighten(fine);
        gain *= fine;
        // Another ISO has another noise; another shutter time only another place on the curve.
        let at = if f.iso == rf.iso { noise } else { NoiseModel::measure(f) };
        let own = NoiseModel { gain: at.gain.map(|v| v * gain), read: at.read.map(|v| v * gain * gain), ..at };
        let (same, apart) = agreement(&rs, &s, &flow, &noise, &own, &window, t);
        let share = same.iter().sum::<f32>() / same.len() as f32;
        if share < 0.05 {
            used[i] = Used::Rejected("another scene");
            continue;
        }
        if t.robust && sharpness(&rs, &s, &flow, &same, &noise, share_of_noise) < 0.6 {
            used[i] = Used::Rejected("blurred");
            continue;
        }
        mean.add(&rs, &apart, &same);
        lab.gains.push(gain);
        used[i] = Used::Merged(share);
        lined.push(Lined { m: f, gain, flow, same, noise: own });
    }
    let shapes = shapes(rf, &mean.finish(&rs), &noise, t);
    let (mosaic, variance, rgb) = add(rf, &noise, &lined, &shapes, t);
    // Summed row by row, so the thread count can not change the last digits.
    let rows: Vec<f64> = (0..rf.height)
        .into_par_iter()
        .map(|y| {
            (0..rf.width)
                .map(|x| {
                    let p = y * rf.width + x;
                    (noise.variance(rf.cfa.at(x, y), mosaic[p]) / variance[p].max(1e-20)) as f64
                })
                .sum()
        })
        .collect();
    let effective_frames = (rows.iter().sum::<f64>() / mosaic.len() as f64) as f32;
    let report = Report { reference: r, frames: used, effective_frames };
    Ok((Merged { mosaic: Mosaic { data: mosaic, ..rf.clone() }, variance, report }, rgb))
}

fn same_camera(a: &Mosaic, b: &Mosaic) -> bool {
    (a.width, a.height, a.cfa, &a.camera) == (b.width, b.height, b.cfa, &b.camera)
}

/// The frame with the most fine detail among those exposed like most of the others and
/// showing the same scene as they do.
fn sharpest(frames: &[Mosaic]) -> usize {
    if frames.len() < 2 {
        return 0;
    }
    // The camera most frames came from; the first such frame stands for the noise.
    let alike = |a: &Mosaic| frames.iter().filter(|b| same_camera(a, b)).count();
    let most = frames.iter().map(alike).max().unwrap_or(0);
    let Some(first) = frames.iter().find(|f| alike(f) == most) else { return 0 };
    let window = Window::new(&first.cfa);
    let noise = NoiseModel::measure(first);
    let share = window.noise_after(&[1.0]);
    let seen: Vec<Option<(f32, f64, Plane)>> = frames
        .iter()
        .map(|f| {
            if !same_camera(f, first) {
                return None;
            }
            let s = window.small(f, 1.0);
            let mut v: Vec<f32> = s.d.iter().step_by(37).map(|p| p[1]).collect();
            v.sort_by(f32::total_cmp);
            let pyr = align::pyramid(guide(&s, &noise, share));
            let half = pyr.get(1).unwrap_or(&pyr[0]);
            let fine = detail(half).iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / half.d.len() as f64;
            Some((v[v.len() / 2].max(1e-6), fine, pyr[pyr.len() - 1].half()))
        })
        .collect();
    let mut l: Vec<f32> = seen.iter().flatten().map(|s| s.0).collect();
    l.sort_by(f32::total_cmp);
    let mid = l[(l.len() - 1) / 2];
    // How well each frame fits a middling other one.
    let fit: Vec<f32> = seen
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let Some(a) = a else { return 0.0 };
            let others = seen.iter().enumerate().filter(|(j, _)| *j != i).filter_map(|(_, b)| b.as_ref());
            let mut v: Vec<f32> =
                others.filter(|b| (b.2.w, b.2.h) == (a.2.w, a.2.h)).map(|b| align::shift(&a.2, &b.2).1).collect();
            v.sort_by(f32::total_cmp);
            v.get(v.len() / 2).copied().unwrap_or(0.0)
        })
        .collect();
    let best = fit.iter().copied().fold(0.0, f32::max);
    let belongs = |i: &usize| fit[*i] >= 0.7 * best && seen[*i].as_ref().is_some_and(|s| (s.0 / mid).ln().abs() < 0.2);
    let fine = |i: &usize| seen[*i].as_ref().map_or(0.0, |s| s.1);
    (0..frames.len()).filter(belongs).max_by(|a, b| fine(a).total_cmp(&fine(b))).unwrap_or(0)
}

/// What is finer than about four pixels of the plane; 0 on the edge.
fn detail(p: &Plane) -> Vec<f32> {
    let mut out = vec![0f32; p.d.len()];
    for y in 1..p.h.saturating_sub(1) {
        for x in 1..p.w.saturating_sub(1) {
            let at = |dx: usize, dy: usize| p.d[(y + dy - 1) * p.w + x + dx - 1];
            let v = at(1, 1) - 0.25 * (at(0, 1) + at(2, 1) + at(1, 0) + at(1, 2));
            out[y * p.w + x] = if v.is_finite() { v } else { 0.0 };
        }
    }
    out
}

/// How much of the reference's fine detail a lined-up frame keeps: 1 = as sharp, 0 = none.
///
/// With r = s + n and m = b·s + n′, `⟨r²⟩ − ⟨m²⟩ = (1 − b²)⟨s²⟩` and `⟨r·m⟩ = b⟨s²⟩`: the
/// noise, equally strong in both, drops out and leaves b.
fn sharpness(r: &Small, m: &Small, flow: &Flow, same: &[f32], noise: &NoiseModel, share: [f32; 3]) -> f32 {
    let (rg, mg) = (guide(r, noise, share).half(), guide(m, noise, share).half());
    let half = Flow { d: flow.d.iter().map(|v| v.map(|v| v / 2.0)).collect(), ..flow.clone() };
    let (rd, md) = (detail(&rg), Plane { w: mg.w, h: mg.h, d: detail(&mg) });
    let (mut rr, mut mm, mut rm) = (0f64, 0f64, 0f64);
    for y in 2..rg.h.saturating_sub(2) {
        let along = half.row(2.0 * y as f32 + 0.5);
        for x in 2..rg.w.saturating_sub(2) {
            if same[2 * y * r.w + 2 * x] < 0.5 {
                continue;
            }
            // The flow's own pixels are half the size of these.
            let [u, v] = along.at(2.0 * x as f32 + 0.5);
            let (px, py) = (x as f32 + u, y as f32 + v);
            let (e, a) = (align::sample(&md, px, py), rd[y * rg.w + x]);
            if !e.is_finite() {
                continue;
            }
            rr += (a * a) as f64;
            // Energy from the photosite nearest, the product from between them: interpolation
            // must not pass for blur.
            mm += (md.d[(py.round() as usize).min(md.h - 1) * md.w + (px.round() as usize).min(md.w - 1)] as f64).powi(2);
            rm += (a * e) as f64;
        }
    }
    if rm <= 0.02 * rr {
        return 1.0; // Nothing but noise at this scale: no detail to lose.
    }
    let q = (rr - mm) / rm; // (1 − b²) / b
    ((-q + (q * q + 4.0).sqrt()) / 2.0) as f32
}

/// Per half-size pixel, how sure it is that the frame shows the same thing as the reference:
/// differences the noise explains count as the same. Also the differences themselves.
#[allow(clippy::too_many_arguments)]
fn agreement(r: &Small, m: &Small, flow: &Flow, noise: &NoiseModel, own: &NoiseModel, window: &Window, t: &Tuning) -> (Vec<f32>, Vec<[f32; 3]>) {
    let (w, h) = (r.w, r.h);
    let mut d = vec![[0f32; 3]; w * h];
    let mut out: Vec<f32> = vec![1.0; w * h];
    d.par_chunks_mut(w).zip(out.par_chunks_mut(w)).enumerate().for_each(|(y, (row, inside))| {
        let along = flow.row(y as f32);
        for x in 0..w {
            let [u, v] = along.at(x as f32);
            match sample3(m, x as f32 + u, y as f32 + v) {
                Some(s) => row[x] = std::array::from_fn(|c| s[c] - r.d[y * w + x][c]),
                None => inside[x] = 0.0,
            }
        }
    });
    if !t.robust {
        return (out, d);
    }
    // Two sizes of window: the small one sees what moved, the large one what differs too faintly
    // to stand out of the noise in the small one (a shadow, a slow drift).
    let test = |d: &[[f32; 3]], r: &[[f32; 3]], w: usize, h: usize, k: &[f32], share: [f32; 3], slack: f32| -> Vec<f32> {
        let (d, mean) = (blur(d, w, h, k), blur(r, w, h, k));
        let mut same = vec![0f32; w * h];
        same.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
            for (x, o) in row.iter_mut().enumerate() {
                let p = y * w + x;
                let mut s = 0.0;
                for c in 0..3 {
                    let at = |x: usize, y: usize| r[y * w + x][c];
                    let gx = at((x + 1).min(w - 1), y) - at(x.saturating_sub(1), y);
                    let gy = at(x, (y + 1).min(h - 1)) - at(x, y.saturating_sub(1));
                    let edge = t.slack * t.slack * 0.25 * (gx * gx + gy * gy);
                    let light = noise.variance(c, mean[p][c]) + own.variance(c, mean[p][c]);
                    s += d[p][c] * d[p][c] / (light * share[c] + edge + (slack * mean[p][c]).powi(2)) / 3.0;
                }
                *o = ((t.t1 - s) / (t.t1 - t.t0)).clamp(0.0, 1.0);
            }
        });
        same
    };
    let k = gaussian(1.5);
    let mut same = test(&d, &r.d, w, h, &k, window.noise_after(&k), 0.005);
    let ((dq, qw, qh), (rq, _, _)) = (quarter(&d, w, h), quarter(&r.d, w, h));
    let wide = test(&dq, &rq, qw, qh, &k, window.noise_after(&gaussian(6.1)), 0.01);
    same.par_chunks_mut(w).zip(out.par_chunks(w)).enumerate().for_each(|(y, (row, inside))| {
        for (x, o) in row.iter_mut().enumerate() {
            let q = |v: usize| (v as f32 - 1.5) / 4.0;
            *o *= bilinear(&wide, qw, qh, q(x), q(y)) * inside[x];
        }
    });
    // A doubtful spot takes its surroundings with it: the rim of a moving thing is partly it.
    let e = erode(&same, w, h, 2);
    let soft = blur(&e.iter().map(|v| [*v]).collect::<Vec<_>>(), w, h, &gaussian(1.0));
    (soft.iter().zip(&out).map(|(s, i)| s[0] * i).collect(), d)
}

/// The frames' small pictures averaged where they agree.
struct Mean {
    sum: Vec<[f32; 3]>,
    n: Vec<f32>,
}

impl Mean {
    /// A frame that differs from the reference `r` by `apart`.
    fn add(&mut self, r: &Small, apart: &[[f32; 3]], same: &[f32]) {
        let all = self.sum.par_iter_mut().zip(&mut self.n).zip(&r.d).zip(apart).zip(same);
        all.for_each(|((((sum, n), r), d), k)| {
            (0..3).for_each(|c| sum[c] += k * (r[c] + d[c]));
            *n += k;
        });
    }

    fn finish(self, r: &Small) -> Small {
        let d = self.sum.iter().zip(&self.n).zip(&r.d).map(|((s, n), r)| std::array::from_fn(|c| (s[c] + r[c]) / (n + 1.0)));
        Small { w: r.w, h: r.h, d: d.collect() }
    }
}

/// Smallest value within `r` pixels, rows then columns.
fn erode(d: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let mut a = vec![0f32; w * h];
    a.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let s = &d[y * w..(y + 1) * w];
        for (x, o) in row.iter_mut().enumerate() {
            *o = s[x.saturating_sub(r)..(x + r + 1).min(w)].iter().copied().fold(1.0, f32::min);
        }
    });
    let mut b = vec![1f32; w * h];
    b.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for yy in y.saturating_sub(r)..(y + r + 1).min(h) {
            row.iter_mut().zip(&a[yy * w..(yy + 1) * w]).for_each(|(o, v)| *o = o.min(*v));
        }
    });
    b
}

fn sample3(m: &Small, x: f32, y: f32) -> Option<[f32; 3]> {
    if !(x >= 1.0 && y >= 1.0 && x < (m.w - 2) as f32 && y < (m.h - 2) as f32) {
        return None;
    }
    let (i, j) = (x as usize, y as usize);
    let (kx, ky) = (align::cubic(x - i as f32), align::cubic(y - j as f32));
    let mut s = [0f32; 3];
    for (b, fy) in ky.iter().enumerate() {
        let row = &m.d[(j + b - 1) * m.w + i - 1..][..4];
        for (v, fx) in row.iter().zip(kx) {
            (0..3).for_each(|c| s[c] += fy * fx * v[c]);
        }
    }
    Some(s)
}

/// Averages of 4×4.
fn quarter(d: &[[f32; 3]], w: usize, h: usize) -> (Vec<[f32; 3]>, usize, usize) {
    let (qw, qh) = (w.div_ceil(4), h.div_ceil(4));
    let mut out = vec![[0f32; 3]; qw * qh];
    out.par_chunks_mut(qw).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            for j in 0..4 {
                for i in 0..4 {
                    let s = &d[(y * 4 + j).min(h - 1) * w + (x * 4 + i).min(w - 1)];
                    (0..3).for_each(|c| o[c] += s[c] / 16.0);
                }
            }
        }
    });
    (out, qw, qh)
}

/// Half-size weights at full size.
#[inline(always)]
fn spread(s: &[f32], w: usize, h: usize, x: usize, y: usize) -> f32 {
    bilinear(s, w, h, (x as f32 - 0.5) / 2.0, (y as f32 - 0.5) / 2.0)
}

#[inline(always)]
fn bilinear(s: &[f32], w: usize, h: usize, x: f32, y: f32) -> f32 {
    let (fx, fy) = (x.max(0.0), y.max(0.0));
    let (i, j) = ((fx as usize).min(w - 2), (fy as usize).min(h - 2));
    let (u, v) = ((fx - i as f32).min(1.0), (fy - j as f32).min(1.0));
    let p = j * w + i;
    (s[p] * (1.0 - u) + s[p + 1] * u) * (1.0 - v) + (s[p + w] * (1.0 - u) + s[p + w + 1] * u) * v
}

/// Photosites covered on each side of a point.
const REACH: usize = 2;
/// Kernel table entries per photosite: a position is rounded to 1/64 pixel.
const FINE: f32 = 64.0;

/// Two round Gaussians over the photosites near a point, tabulated: one for the full-colour
/// picture, a narrower one for the mosaic.
struct Kernel {
    colour: Vec<Lanes>,
    site: Vec<Lanes>,
    period: usize,
    /// Per filter phase, colour and row (padded to a register): 1 where the photosite has that colour.
    mask: Vec<[[Lanes; 5]; 3]>,
}

/// What one frame says near one point. Per colour: Σ weight·value, Σ weight, Σ weight².
#[derive(Default)]
struct Near {
    sum: [f32; 3],
    weight: [f32; 3],
    square: [f32; 3],
    /// The same for the mosaic's own colour, and Σ weight had the detail not narrowed it.
    site: [f32; 4],
}

impl Kernel {
    fn new(cfa: &Cfa, t: &Tuning) -> Kernel {
        let bell = |sigma: f32| -> Vec<Lanes> {
            (0..=FINE as usize)
                .map(|i| {
                    let f = i as f32 / FINE - 0.5 + REACH as f32;
                    let at = |j: usize| (-(j as f32 - f).powi(2) / (2.0 * sigma * sigma)).exp();
                    std::array::from_fn(|j| if j < 5 { at(j) } else { 0.0 })
                })
                .collect()
        };
        let period = if matches!(cfa, Cfa::Bayer(_)) { 2 } else { 6 };
        let mask = (0..period * period)
            .map(|p| {
                let is = |c: usize, i: usize, j: usize| i < 5 && cfa.at(p % period + i, p / period + j) == c;
                std::array::from_fn(|c| std::array::from_fn(|j| std::array::from_fn(|i| is(c, i, j) as u8 as f32)))
            })
            .collect();
        Kernel { colour: bell(t.sigma), site: bell(t.site), period, mask }
    }

    /// Gather `m`'s photosites round `(x, y)`. `shape` = (xx, xy, yy): one at distance d counts
    /// 1/(1 + dᵀ·shape·d) of its Gaussian weight.
    #[inline(always)]
    fn gather<V: Eight>(&self, m: &Mosaic, x: f32, y: f32, own: usize, shape: [f32; 3]) -> Near {
        // The nearest photosite; the detour keeps the cast rounding down below zero too.
        let near = |v: f32| (v + 4096.5) as i32 - 4096;
        let (cx, cy) = (near(x), near(y));
        let (fx, fy) = (x - cx as f32, y - cy as f32);
        let slot = |f: f32| (((f + 0.5) * FINE + 0.5) as usize).min(FINE as usize);
        let (sx, sy) = (slot(fx), slot(fy));
        let (ix, iy) = (cx - REACH as i32, cy - REACH as i32);
        let n = self.period as i32;
        let phase = (iy.rem_euclid(n) * n + ix.rem_euclid(n)) as usize;
        let mask = &self.mask[phase];
        if ix >= 0 && iy >= 0 && ix + 8 <= m.width as i32 && iy + 5 <= m.height as i32 {
            let p = iy as usize * m.width + ix as usize;
            let row = |j: usize| -> &Lanes { m.data[p + j * m.width..][..8].try_into().unwrap() };
            return self.sum::<V>([row(0), row(1), row(2), row(3), row(4)], mask, own, fx, fy, sx, sy, shape);
        }
        let (mut v, mut mask) = ([[0f32; 8]; 5], *mask);
        for (j, row) in v.iter_mut().enumerate() {
            for (i, v) in row.iter_mut().enumerate().take(5) {
                let (xx, yy) = (ix + i as i32, iy + j as i32);
                if xx >= 0 && yy >= 0 && xx < m.width as i32 && yy < m.height as i32 {
                    *v = m.data[yy as usize * m.width + xx as usize];
                } else {
                    mask.iter_mut().for_each(|m| m[j][i] = 0.0);
                }
            }
        }
        self.sum::<V>(v.each_ref(), &mask, own, fx, fy, sx, sy, shape)
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn sum<V: Eight>(&self, v: [&Lanes; 5], mask: &[[Lanes; 5]; 3], own: usize, fx: f32, fy: f32, sx: usize, sy: usize, shape: [f32; 3]) -> Near {
        const STEPS: Lanes = [-2.0, -1.0, 0.0, 1.0, 2.0, 3.0, 4.0, 5.0];
        let (bx, by) = (V::load(&self.colour[sx]), &self.colour[sy]);
        let (tx, ty) = (V::load(&self.site[sx]), &self.site[sy]);
        let dx = V::load(&STEPS).add(V::all(-fx));
        let bend = V::all(shape[0]).mul(dx);
        let zero = V::all(0.0);
        let (mut s, mut n, mut q, mut o) = ([zero; 3], [zero; 3], [zero; 3], [zero; 4]);
        for j in 0..5 {
            let dy = j as f32 - REACH as f32 - fy;
            let away = V::all(1.0 + shape[2] * dy * dy).add(dx.mul(V::all(shape[1] * dy).add(bend)));
            let (v, narrow) = (V::load(v[j]), V::all(1.0).div(away));
            let f = bx.mul(V::all(by[j])).mul(narrow);
            for (c, mask) in mask.iter().enumerate() {
                let f = f.mul(V::load(&mask[j]));
                s[c] = s[c].add(f.mul(v));
                n[c] = n[c].add(f);
                q[c] = q[c].add(f.mul(f));
            }
            let k = tx.mul(V::all(ty[j])).mul(V::load(&mask[own][j]));
            let g = k.mul(narrow);
            o = [o[0].add(g.mul(v)), o[1].add(g), o[2].add(g.mul(g)), o[3].add(k)];
        }
        // Spelled out: `map` with a function value does not get inlined into vector code.
        let three = |v: [V; 3]| [v[0].total(), v[1].total(), v[2].total()];
        let site = [o[0].total(), o[1].total(), o[2].total(), o[3].total()];
        Near { sum: three(s), weight: three(n), square: three(q), site }
    }
}

/// How the picture changes round each half-size pixel, in units of one photosite's noise:
/// the kernel narrows where a neighbour would differ by more than its own noise.
fn shapes(rf: &Mosaic, mean: &Small, noise: &NoiseModel, t: &Tuning) -> Vec<[f32; 3]> {
    let (w, h) = (mean.w, mean.h);
    // What the reference holds beyond the half-size picture, over what noise alone would.
    let mut rest = vec![[0f32]; w * h];
    rest.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (xx, yy) = (2 * x + dx, 2 * y + dy);
                let c = rf.cfa.at(xx, yy);
                let (fx, fy) = ((x as f32 + dx as f32 / 2.0 - 0.25).max(0.0), (y as f32 + dy as f32 / 2.0 - 0.25).max(0.0));
                let (i, j) = ((fx as usize).min(w - 2), (fy as usize).min(h - 2));
                let (u, v, p) = (fx - i as f32, fy - j as f32, j * w + i);
                let m = &mean.d;
                let s = (m[p][c] * (1.0 - u) + m[p + 1][c] * u) * (1.0 - v) + (m[p + w][c] * (1.0 - u) + m[p + w + 1][c] * u) * v;
                o[0] += (rf.data[yy * rf.width + xx] - s).powi(2) / noise.variance(c, s).max(1e-12) / 4.0;
            }
        }
    });
    let rest = blur(&rest, w, h, &gaussian(2.0));
    let g = blur(&guide(mean, noise, [3.0; 3]).d.iter().map(|v| [*v]).collect::<Vec<_>>(), w, h, &gaussian(0.6));
    let mut out = vec![[0f32; 3]; w * h];
    out.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            let at = |x: usize, y: usize| g[y.min(h - 1) * w + x.min(w - 1)][0];
            // Per full-size pixel: the two samples are four pixels apart.
            let gx = (at(x + 1, y) - at(x.saturating_sub(1), y)) / 4.0;
            let gy = (at(x, y + 1) - at(x, y.saturating_sub(1))) / 4.0;
            // 1.3: noise alone, with the scatter of a window this size.
            let r = t.around * (gx * gx + gy * gy) + t.fine * (rest[y * w + x][0] - 1.3).max(0.0);
            *o = [t.across * gx * gx + r, 2.0 * t.across * gx * gy, t.across * gy * gy + r];
        }
    });
    out
}

/// One row of every output.
struct Row<'a> {
    data: &'a mut [f32],
    variance: &'a mut [f32],
    rgb: &'a mut [f32],
    rgb_variance: &'a mut [f32],
    support: &'a mut [f32],
}

/// The sum itself, point by point: the reference's photosites with what the other frames say
/// about them, and the full colours from every photosite near the point.
fn add(rf: &Mosaic, noise: &NoiseModel, lined: &[Lined], shapes: &[[f32; 3]], t: &Tuning) -> (Vec<f32>, Vec<f32>, MergedRgb) {
    let (w, h) = (rf.width, rf.height);
    let sum = Sum { rf, noise, lined, shapes, kernel: Kernel::new(&rf.cfa, t) };
    let (mut data, mut variance) = (vec![0f32; w * h], vec![0f32; w * h]);
    let mut out = MergedRgb {
        width: w,
        height: h,
        rgb: vec![0f32; w * h * 3],
        variance: vec![0f32; w * h * 3],
        support: vec![0f32; w * h],
    };
    let rows = data
        .par_chunks_mut(w)
        .zip(variance.par_chunks_mut(w))
        .zip(out.rgb.par_chunks_mut(3 * w))
        .zip(out.variance.par_chunks_mut(3 * w))
        .zip(out.support.par_chunks_mut(w))
        .map(|((((data, variance), rgb), rgb_variance), support)| Row { data, variance, rgb, rgb_variance, support });
    rows.enumerate().for_each(|(y, row)| sum.row(y, row));
    (data, variance, out)
}

/// Everything the sum reads.
struct Sum<'a> {
    rf: &'a Mosaic,
    noise: &'a NoiseModel,
    lined: &'a [Lined<'a>],
    shapes: &'a [[f32; 3]],
    kernel: Kernel,
}

impl Sum<'_> {
    fn row(&self, y: usize, row: Row) {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: the processor has just been asked. No fused multiply-add: every machine
            // must give the same bytes.
            return unsafe { self.row_avx2(y, row) };
        }
        self.row_any::<Plain>(y, row)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn row_avx2(&self, y: usize, row: Row) {
        self.row_any::<eight::Avx>(y, row)
    }

    #[inline(always)]
    fn row_any<V: Eight>(&self, y: usize, row: Row) {
        let Sum { rf, noise, lined, shapes, kernel } = self;
        let (w, h) = (rf.width, rf.height);
        let along: Vec<_> = lined.iter().map(|l| l.flow.row((y as f32 - 0.5) / 2.0)).collect();
        for x in 0..w {
            let half = (y / 2).min(h / 2 - 1) * (w / 2) + (x / 2).min(w / 2 - 1);
            let shape = shapes[half];
            let own = rf.cfa.at(x, y);
            let g = kernel.gather::<V>(rf, x as f32, y as f32, own, shape);
            let (mut s, mut n, mut q) = (g.sum, g.weight.map(|v| v + 1e-12), g.square);
            // The photosite itself: its own value counts once, each frame's answer up to once.
            let (mut a, mut b, mut left, mut frames) = (rf.data[y * w + x], 1f32, 1f32, 0f32);
            for (l, along) in lined.iter().zip(&along) {
                let same = spread(&l.same, w / 2, h / 2, x, y);
                if same <= 0.0 {
                    continue;
                }
                let [u, v] = along.at((x as f32 - 0.5) / 2.0);
                // A frame counts by how little noise it has at this brightness.
                let light = s[own] / n[own];
                let worse = (l.noise.variance(own, light) / noise.variance(own, light)).max(1e-3);
                let f = same / worse;
                frames += same;
                let g = kernel.gather::<V>(l.m, x as f32 + 2.0 * u, y as f32 + 2.0 * v, own, shape);
                for c in 0..3 {
                    s[c] += f * l.gain * g.sum[c];
                    n[c] += f * g.weight[c];
                    q[c] += f * f * worse * g.square[c];
                }
                let g = g.site;
                if g[1] > 1e-6 {
                    // Less when the detail is finer than the distance to its photosites.
                    let f = f * g[1] / g[3];
                    a += f * l.gain * g[0] / g[1];
                    b += f;
                    left += f * f * worse * g[2] / (g[1] * g[1]);
                }
            }
            row.data[x] = a / b;
            row.variance[x] = noise.variance(own, a / b) * left / (b * b);
            for c in 0..3 {
                let v = s[c] / n[c];
                row.rgb[3 * x + c] = v * rf.wb[c];
                row.rgb_variance[3 * x + c] = noise.variance(c, v) * q[c] / (n[c] * n[c]) * rf.wb[c] * rf.wb[c];
            }
            row.support[x] = ((frames - 0.5) / 2.0).clamp(0.0, 1.0);
        }
    }
}

/// Lined-up movement for the scoring tools: where each reference pixel lies in `m`.
#[doc(hidden)]
pub fn movement(r: &Mosaic, m: &Mosaic) -> impl Fn(usize, usize) -> [f32; 2] {
    let window = Window::new(&r.cfa);
    let noise = NoiseModel::measure(r);
    let share = window.noise_after(&[1.0]);
    let p = |m: &Mosaic| align::pyramid(guide(&window.small(m, 1.0), &noise, share));
    let (r, m) = (p(r), p(m));
    let flow = align::align(&r, &m, align::shift(&r[r.len() - 1], &m[m.len() - 1]).0);
    move |x, y| flow.at((x as f32 - 0.5) / 2.0, (y as f32 - 0.5) / 2.0).map(|v| 2.0 * v)
}

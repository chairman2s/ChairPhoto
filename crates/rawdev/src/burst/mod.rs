//! Burst merge: several frames of one scene become one cleaner frame, still a mosaic.
//!
//! The reference frame decides the picture: its geometry, its moment, its framing. Every other
//! frame is lined up with it to a fraction of a pixel, and adds light only where the noise
//! model says it shows the same thing; elsewhere the reference stands alone. So what moved
//! rarely ghosts, and nearly every place gets better than the single frame; not every one. Where
//! detail repeats as finely as the filter pattern, a small error of the alignment can cost more
//! than the light gains.
//!
//! A shifted frame samples the scene between the reference's photosites, and in other colours.
//! So each photosite of the merged mosaic gathers those of its colour that landed near it, from
//! every frame, with a kernel that narrows where the picture changes faster than the noise
//! (after Wronski et al., "Handheld Multi-Frame Super-Resolution", SIGGRAPH 2019). The other
//! colours correct what a demosaic of the merged mosaic had to guess: see [`colour`].
//!
//! Repair bad pixels in every frame first: they stay put while the scene moves, and the frames
//! would disagree about them.

mod align;
mod colour;
mod eight;
mod kernel;
mod lone;
#[cfg(test)]
mod tests;
mod gains;
mod trust;

use crate::demosaic::{self, Planes};
use crate::noise::NoiseModel;
use crate::{Cfa, Mosaic, Options, Stop};
use align::{Flow, Plane};
use eight::{Eight, Plain};
use kernel::{Kernel, Rows};
use rayon::prelude::*;
use std::borrow::Cow;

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
    /// How many times the reference frame's light the average point is made of: at most the number
    /// of frames when all are exposed alike. The noise falls further than this, because each
    /// photosite also gathers from its neighbours; [`Merged::variance`] has that.
    pub light: f32,
}

/// The merged burst as one cleaner frame.
pub struct Merged {
    /// Same colour filter, size and white balance as the reference frame.
    pub mosaic: Mosaic,
    /// Variance of the noise left in each photosite, in `mosaic.data` units squared.
    pub variance: Vec<f32>,
    /// The noise to tell a denoiser. `variance` is what a photosite has by itself; over wider areas
    /// more is left, because neighbours share it. A denoiser that looks at patches needs a little of
    /// that: with none it leaves blotches in the dark, with all of it the detail goes too.
    pub grain: Vec<f32>,
    pub report: Report,
}

/// The merged burst in full colour, with the frames' other colours used where hand shake moved
/// them onto a point.
pub struct MergedRgb {
    pub planes: Planes,
    /// Variance of the noise left in each value of `planes`, had the guess been a demosaic of the
    /// merged mosaic itself; a denoised one has less.
    pub variance: [Vec<f32>; 3],
}

/// A burst lined up and merged, kept so that a picture made from the merged mosaic can be held
/// against the frames once more.
pub struct Burst<'a> {
    pub merged: Merged,
    rf: &'a Mosaic,
    /// `rf` without its [`lone`] photosites.
    clean: Cow<'a, Mosaic>,
    noise: NoiseModel,
    lined: Vec<Lined<'a>>,
    tuning: Tuning,
}

impl<'a> Burst<'a> {
    /// Merge `frames` onto `reference` (the sharpest frame when `None`).
    pub fn new(frames: &'a [Mosaic], reference: Option<usize>) -> Result<Burst<'a>, String> {
        Burst::new_unless(frames, reference, &|| false)
    }

    /// [`Burst::new`], given up with [`STOPPED`](crate::STOPPED) soon after `stop` says so: it is
    /// asked once per frame and before each step on all of them.
    pub fn new_unless(frames: &'a [Mosaic], reference: Option<usize>, stop: Stop) -> Result<Burst<'a>, String> {
        merge_unless(frames, reference, &Tuning::default(), &mut Lab::default(), stop)
    }

    /// The reference alone, whatever was merged before: hardly anywhere were the others of use.
    fn alone(rf: &'a Mosaic, reference: usize, mut frames: Vec<Used>, noise: NoiseModel) -> Burst<'a> {
        frames.iter_mut().filter(|u| matches!(u, Used::Merged(_))).for_each(|u| *u = Used::Rejected("no better than the reference alone"));
        let variance: Vec<f32> = rf.data.iter().enumerate().map(|(p, v)| noise.variance(rf.cfa.at(p % rf.width, p / rf.width), *v)).collect();
        let report = Report { reference, frames, light: 1.0 };
        Burst { merged: Merged { mosaic: rf.clone(), grain: variance.clone(), variance, report }, rf, clean: Cow::Borrowed(rf), noise, lined: Vec::new(), tuning: Tuning::default() }
    }

    /// The burst, or its reference alone where a frame left out of the merge shows that the
    /// single frame, developed with the same `options`, comes closer to it.
    pub fn if_it_gains(self, options: &Options, stop: Stop) -> Result<Burst<'a>, String> {
        if !(options.denoise > 0.0) || gains::gains(&self, options, stop)? {
            return Ok(self);
        }
        let Report { reference, frames, .. } = self.merged.report;
        Ok(Burst::alone(self.rf, reference, frames, self.noise))
    }

    /// Correct `guess`, a demosaic of the merged mosaic, by what every frame's own photosites
    /// recorded.
    pub fn full_colour(&self, guess: &Planes) -> Result<MergedRgb, String> {
        self.full_colour_with(guess, &self.tuning)
    }

    #[doc(hidden)]
    pub fn full_colour_with(&self, guess: &Planes, t: &Tuning) -> Result<MergedRgb, String> {
        let (w, h) = (self.rf.width, self.rf.height);
        if (guess.width, guess.height) != (w, h) || guess.rgb.iter().any(|p| p.len() != w * h) {
            return Err("the picture and the burst differ in size".into());
        }
        Ok(colour::refine(guess, &self.merged, &self.clean, &self.noise, &self.lined, t))
    }
}

/// Merge `frames` onto `reference` (the sharpest frame when `None`).
pub fn merge(frames: &[Mosaic], reference: Option<usize>) -> Result<Merged, String> {
    Burst::new(frames, reference).map(|b| b.merged)
}

/// [`merge`], and the same frames in full colour.
pub fn merge_rgb(frames: &[Mosaic], reference: Option<usize>) -> Result<(Merged, MergedRgb), String> {
    let b = Burst::new(frames, reference)?;
    let rgb = b.full_colour(&demosaic::interpolate(&b.merged.mosaic))?;
    Ok((b.merged, rgb))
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
    /// Kernel width in photosites: for the mosaic, for the correction in full colour.
    pub site: f32,
    pub back: f32,
    /// Weight of the guess against the frames' corrections of it.
    pub hold: f32,
    /// The share of the corrections near a point that both halves of the frames must agree on
    /// before they count at all, and to count in full; and how near.
    pub from: f32,
    pub to: f32,
    /// Corrections this many times the model's noise begin to count without agreement.
    pub sure: f32,
    /// The share of the reference's noise by which a correction may lead away from it.
    pub anchor: f32,
    /// Movement between the frames, in photosites, from which they know more than the merged
    /// mosaic; twice this counts in full.
    pub shake: f32,
    pub near: f32,
    pub slack: f32,
    pub t0: f32,
    pub t1: f32,
    pub robust: bool,
    /// What the merge is judged by, see [`trust`]: the window, how far beyond the noise a
    /// difference counts as wrong, how much worse a wrong value is than a noisy one (the denoiser
    /// takes noise away afterwards, and no error), and the share below which nothing is taken.
    pub window: f32,
    pub doubt: f32,
    /// `doubt` where the merge shows detail stronger than the noise. On flat ground the reference's
    /// worst noise would pass for an error there; and it comes back as dots.
    pub sharp: f32,
    /// The same two for a wide window, which sees fainter errors.
    pub wide: f32,
    pub faint: f32,
    /// And for one still wider: ripples on water or a weave too fine for shaken frames lie far
    /// below the noise of a photosite, and only a large area shows that the merge has lost them.
    pub far: f32,
    pub dim: f32,
    /// `harm` for what these two find.
    pub hurt: f32,
    /// How much of an error the wide windows forgive, as a share of the detail that is in the
    /// merge: where there is much, the single frame's denoiser would lose more of it than this.
    /// Only where the merge has nearly all of the reference's detail; none is forgiven where it
    /// has less than the first of these, all from the second on.
    pub kept: f32,
    pub less: f32,
    pub full: f32,
    /// The most by which the noise model is taken to be too low.
    pub off: f32,
    /// How much more strictly to judge when the frames are softer than the reference, see
    /// [`Tuning::strict`].
    pub soft: f32,
    pub harm: f32,
    pub least: f32,
    /// Differences over a wide area are left out when this many times their variance from noise,
    /// or as far as the frame shows such drift in general; never when this is negative.
    pub drift: f32,
    /// How far [`Merged::grain`] goes from a photosite's own noise (0) to that of wide areas (1).
    pub coarse: f32,
    /// How many times its noise a photosite of the reference must be off, alone against the other
    /// frames, to be left out; 0 = never.
    pub lone: f32,
    /// How strongly detail across an edge narrows the kernel, and in every direction.
    pub across: f32,
    pub around: f32,
    /// The same for detail too fine for the half-size picture.
    pub fine: f32,
}

impl Tuning {
    /// Settings by name, for the scoring tools.
    pub fn set(&mut self, key: &str, v: f32) {
        match key {
            "site" => self.site = v,
            "back" => self.back = v,
            "hold" => self.hold = v,
            "from" => self.from = v,
            "near" => self.near = v,
            "to" => self.to = v,
            "sure" => self.sure = v,
            "anchor" => self.anchor = v,
            "shake" => self.shake = v,
            "slack" => self.slack = v,
            "t0" => self.t0 = v,
            "t1" => self.t1 = v,
            "window" => self.window = v,
            "doubt" => self.doubt = v,
            "sharp" => self.sharp = v,
            "wide" => self.wide = v,
            "faint" => self.faint = v,
            "far" => self.far = v,
            "hurt" => self.hurt = v,
            "kept" => self.kept = v,
            "less" => self.less = v,
            "full" => self.full = v,
            "off" => self.off = v,
            "soft" => self.soft = v,
            "dim" => self.dim = v,
            "harm" => self.harm = v,
            "least" => self.least = v,
            "drift" => self.drift = v,
            "robust" => self.robust = v > 0.0,
            "coarse" => self.coarse = v,
            "lone" => self.lone = v,
            "across" => self.across = v,
            "around" => self.around = v,
            "fine" => self.fine = v,
            _ => panic!("no setting {key}"),
        }
    }
}

impl Tuning {
    /// These settings for frames most of which are less sharp than the reference. They agree with
    /// each other on what they lost, so none of them gives it away; and where that is nearly
    /// everywhere, it looks as if the noise were stronger than the model says.
    fn strict(&self, lined: &[Lined]) -> Tuning {
        let mut sharp: Vec<f32> = lined.iter().map(|l| l.sharp).collect();
        sharp.sort_by(f32::total_cmp);
        let soft = self.soft * sharp.get(sharp.len() / 2).map_or(0.0, |v| ((0.9 - v) / 0.1).clamp(0.0, 1.0));
        let part = |plain: f32, strict: f32| plain + (strict - plain) * soft;
        Tuning { harm: part(self.harm, 9.0), hurt: part(self.hurt, 30.0), doubt: part(self.doubt, 1.3), off: part(self.off, 1.1), ..self.clone() }
    }
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning { site: 0.8, back: 0.7, hold: 0.3, from: 0.4, to: 0.8, sure: 3.0, shake: 0.5, anchor: 0.6, near: 4.0, slack: 0.2, t0: 4.0, t1: 8.0, window: 1.5, doubt: 2.0, sharp: 1.15, wide: 4.0, faint: 1.35, far: 12.0, dim: 1.05, hurt: 6.0, kept: 0.02, less: 0.9, full: 1.0, off: 1.6, soft: 1.0, harm: 3.0, least: 0.2, drift: 10.0, robust: true, coarse: 0.25, lone: 5.0, across: 4.0, around: 0.4, fine: 2.0 }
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
    /// How much of the reference's finest detail it keeps, see [`sharpness`].
    sharp: f32,
}

/// Alignments kept between experiments on the same frames.
#[doc(hidden)]
#[derive(Default)]
pub struct Lab {
    /// By the frame's place in the burst: a rejected frame must not hand its own to the next.
    flows: Vec<Option<Flow>>,
    pub gains: Vec<f32>,
    /// The reference's noise, when it is known better than from the frame at hand.
    noise: Option<NoiseModel>,
}

#[doc(hidden)]
pub fn merge_with<'a>(
    frames: &'a [Mosaic],
    reference: Option<usize>,
    t: &Tuning,
    lab: &mut Lab,
) -> Result<Burst<'a>, String> {
    merge_unless(frames, reference, t, lab, &|| false)
}

fn merge_unless<'a>(
    frames: &'a [Mosaic],
    reference: Option<usize>,
    t: &Tuning,
    lab: &mut Lab,
    stop: Stop,
) -> Result<Burst<'a>, String> {
    let go_on = || if stop() { Err(crate::STOPPED.to_string()) } else { Ok(()) };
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
    let noise = lab.noise.unwrap_or_else(|| NoiseModel::measure(rf));
    let share_of_noise = window.noise_after(&[1.0]);
    let share = share_of_noise;
    let rs = window.small(rf, 1.0);
    let rp = align::pyramid(guide(&rs, &noise, share));
    let top = rp.len() - 1;
    let (ga, gb) = guide_noise(&noise, share);
    let light = |g: f32| ((g * ga / 2.0).powi(2) - gb) / ga;
    let mut lined = Vec::new();
    let mut others = Others::new(rs.d.len());
    let mut judged = Vec::new();
    let mut mean = Mean { sum: vec![[0.0; 3]; rs.d.len()], n: vec![0.0; rs.d.len()] };
    let mut used = vec![Used::Reference; frames.len()];
    lab.flows.resize_with(frames.len(), || None);
    for (i, f) in frames.iter().enumerate().filter(|(i, _)| *i != r) {
        go_on()?;
        if !same_camera(f, rf) {
            used[i] = Used::Rejected("another camera or crop");
            continue;
        }
        let mut s = window.small(f, 1.0);
        let mut pyr = align::pyramid(guide(&s, &noise, share));
        let (shift, _) = align::shift(&rp[top], &pyr[top]);
        let rough = exposure(&rp[top], &pyr[top], shift, light);
        // Up to about three stops: a bracketed frame still adds light, by its own noise.
        if !(0.14..7.0).contains(&rough) {
            used[i] = Used::Rejected("another exposure");
            continue;
        }
        let mut gain = 1.0;
        if (rough - 1.0).abs() > 0.02 {
            gain = rough;
            s.brighten(gain);
            pyr = align::pyramid(guide(&s, &noise, share));
        }
        let flow = lab.flows[i].get_or_insert_with(|| align::align(&rp, &pyr, shift)).clone();
        drop(pyr);
        let fine = exposure_fine(&rs, &s, &flow);
        s.brighten(fine);
        gain *= fine;
        // Another ISO has another noise; another shutter time only another place on the curve.
        let at = if f.iso == rf.iso { noise } else { NoiseModel::measure(f) };
        let own = NoiseModel { gain: at.gain.map(|v| v * gain), read: at.read.map(|v| v * gain * gain), ..at };
        let (seen, apart) = agreement(&rs, &s, &flow, &noise, &own, &window, t);
        let same = seen.same(rs.w, rs.h, None);
        let share = same.iter().sum::<f32>() / same.len() as f32;
        if share < 0.05 {
            used[i] = Used::Rejected("another scene");
            continue;
        }
        let sharp = if t.robust { sharpness(&rs, &s, &flow, &same, &noise, &own, share_of_noise) } else { [1.0; 2] };
        if sharp[1] < 0.6 {
            used[i] = Used::Rejected("blurred");
            continue;
        }
        mean.add(&rs, &apart, &same);
        if let Some(rest) = &seen.rest {
            others.add(&blur(&apart, rs.w, rs.h, &gaussian(NEAR)), rest, own.variance(1, 0.05) / noise.variance(1, 0.05).max(1e-14));
        }
        lab.gains.push(gain);
        used[i] = Used::Merged(share);
        lined.push(Lined { m: f, gain, flow, same, noise: own, sharp: sharp[0] });
        judged.push((i, seen));
    }
    let mut mean = mean.finish(&rs);
    if t.robust && lined.len() > 1 {
        let odd = others.odd(&rs, &noise, window.noise_after(&gaussian(NEAR)));
        for (l, (_, seen)) in lined.iter_mut().zip(&judged) {
            l.same = seen.same(rs.w, rs.h, Some(&odd));
        }
        // Nor may the reference's worst noise pass for detail there.
        mean.d.par_iter_mut().zip(&rs.d).zip(odd.par_iter().zip(&others.sum).zip(&others.n)).for_each(|((m, r), ((odd, sum), n))| {
            (0..3).for_each(|c| m[c] += odd * (r[c] + sum[c] / (n + 1.0) - m[c]));
        });
    }
    drop(others);
    for (l, (i, _)) in lined.iter().zip(&judged) {
        used[*i] = Used::Merged(l.same.iter().sum::<f32>() / l.same.len() as f32);
    }
    drop(judged);
    go_on()?;
    let shapes = shapes(rf, &mean, &noise, t);
    let (clean, lone) = lone::settle(rf, &noise, &mut lined, &Kernel::new(&rf.cfa, t.site), t.lone);
    let [mut mosaic, mut variance, mut grain, own] = add(&clean, &lone, &noise, &lined, &shapes, t);
    drop(shapes);
    go_on()?;
    if t.robust {
        let trust = trust::weigh(&clean, &noise, &mut mosaic, [&mut variance, &mut grain], &own, &t.strict(&lined));
        if !lined.is_empty() && trust.mean < 0.25 {
            return Ok(Burst::alone(rf, r, used, noise));
        }
        for l in &mut lined {
            l.same.par_iter_mut().zip(&trust.share).for_each(|(s, t)| *s *= t);
        }
    }
    drop(own);
    let light = lined.iter().map(|l| l.same.iter().sum::<f32>() / l.same.len() as f32 * noise.variance(1, 0.05) / l.noise.variance(1, 0.05));
    let light = 1.0 + light.sum::<f32>();
    let report = Report { reference: r, frames: used, light };
    let merged = Merged { mosaic: Mosaic { data: mosaic, ..rf.clone() }, variance, grain, report };
    Ok(Burst { merged, rf, clean, noise, lined, tuning: t.clone() })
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
        .par_iter()
        .map(|f| {
            if !same_camera(f, first) {
                return None;
            }
            let s = window.small(f, 1.0);
            let mut v: Vec<f32> = s.d.iter().step_by(37).map(|p| p[1]).collect();
            v.sort_by(f32::total_cmp);
            // Detail over the frame's own noise: noise is no sharpness, and of two equally sharp
            // frames the cleaner is the better picture.
            let own = if f.iso == first.iso { noise } else { NoiseModel::measure(f) };
            let pyr = align::pyramid(guide(&s, &own, share));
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
    out.par_chunks_mut(p.w).enumerate().filter(|(y, _)| *y > 0 && y + 1 < p.h).for_each(|(y, row)| {
        for x in 1..p.w.saturating_sub(1) {
            let at = |dx: usize, dy: usize| p.d[(y + dy - 1) * p.w + x + dx - 1];
            let v = at(1, 1) - 0.25 * (at(0, 1) + at(2, 1) + at(1, 0) + at(1, 2));
            row[x] = if v.is_finite() { v } else { 0.0 };
        }
    });
    out
}

/// How much of the reference's fine detail a lined-up frame keeps, at two scales: 1 = as sharp,
/// 0 = none. The first is detail of about four photosites, the second of eight.
///
/// With r = s + n and m = b·s + n′, `⟨r²⟩ − ⟨m²⟩ = (1 − b²)⟨s²⟩ + (⟨n²⟩ − ⟨n′²⟩)` and
/// `⟨r·m⟩ = b⟨s²⟩`. The noise is nearly alike in both frames; in the dark, what it is not alike
/// by is still more than all the detail there is. But it is the same in busy places and in calm
/// ones, and the detail is not. So the line through all places, busy to calm, tells them apart.
fn sharpness(r: &Small, m: &Small, flow: &Flow, same: &[f32], noise: &NoiseModel, own: &NoiseModel, share: [f32; 3]) -> [f32; 2] {
    let (r0, m0) = (guide(r, noise, share), guide(m, noise, share));
    let (r1, m1) = (r0.half(), m0.half());
    // Where a frame agrees nowhere for long, the reason may be its blur.
    let any = same.iter().filter(|s| **s >= 0.5).count() * 10 < same.len();
    let keep = |x: usize, y: usize| any || same[y * r.w + x] >= 0.5;
    let less = 1.0 - own.variance(1, 0.05) / noise.variance(1, 0.05).max(1e-14);
    [kept(&r0, &m0, flow, 1, less as f64, &keep), kept(&r1, &m1, flow, 2, less as f64, &keep)]
}

/// [`sharpness`] at one scale, whose pixels are `size` of the flow's. `quieter`: by what share the
/// frame should have less noise than the reference.
fn kept(rg: &Plane, mg: &Plane, flow: &Flow, size: usize, quieter: f64, keep: &(impl Fn(usize, usize) -> bool + Sync)) -> f32 {
    const BLOCK: usize = 16;
    let (rd, md) = (detail(rg), Plane { w: mg.w, h: mg.h, d: detail(mg) });
    let middle = (size - 1) as f32 / 2.0;
    let (bw, bh) = (rg.w / BLOCK, rg.h / BLOCK);
    let mut blocks = vec![[0f64; 4]; bw * bh];
    blocks.par_chunks_mut(bw.max(1)).enumerate().for_each(|(by, blocks)| {
        for y in (by * BLOCK).max(2)..((by + 1) * BLOCK).min(rg.h - 2) {
            let along = flow.row((size * y) as f32 + middle);
            for x in 2..(bw * BLOCK).min(rg.w.saturating_sub(2)) {
                if !keep(size * x, size * y) {
                    continue;
                }
                let [u, v] = along.at((size * x) as f32 + middle);
                let (px, py) = (x as f32 + u / size as f32, y as f32 + v / size as f32);
                let (e, a) = (align::sample(&md, px, py), rd[y * rg.w + x]);
                if !e.is_finite() {
                    continue;
                }
                // Energy from the pixel nearest, the product from between them: interpolation
                // must not pass for blur.
                let near = md.d[(py.round() as usize).min(md.h - 1) * md.w + (px.round() as usize).min(md.w - 1)];
                let o = &mut blocks[x / BLOCK];
                *o = [o[0] + (a * a) as f64, o[1] + (near * near) as f64, o[2] + (a * e) as f64, o[3] + 1.0];
            }
        }
    });
    blocks.retain(|b| b[3] >= (BLOCK * BLOCK / 2) as f64);
    let all = blocks.iter().fold([0.0; 4], |s, b| std::array::from_fn(|i| s[i] + b[i]));
    if all[2] <= 0.01 * all[0] {
        return 1.0; // Nothing but noise at this scale: no detail to lose.
    }
    // Weighted least squares of rr − mm on (1, rm), per pixel. Busy blocks scatter more.
    let one = all[0] / all[3];
    let mut a = [0f64; 5];
    for b in &blocks {
        let (less, both) = ((b[0] - b[1]) / b[3], b[2] / b[3]);
        let w = b[3] / (b[0] / b[3] + one).powi(2);
        a = [a[0] + w, a[1] + w * both, a[2] + w * both * both, a[3] + w * less, a[4] + w * less * both];
    }
    // That the noise is what the exposures say, to a per cent or so, is known without looking:
    // it decides where a picture is all texture.
    let known = 1.0 / (0.01 * one).powi(2);
    a[0] += known;
    a[3] += known * quieter * (all[0] - all[2]).max(0.0) / all[3];
    let det = (a[0] * a[2] - a[1] * a[1]).max(1e-30);
    let q = (a[0] * a[4] - a[1] * a[3]) / det; // (1 − b²) / b
    // Neighbouring pixels of the detail share noise, hence 8 and not 4. What chance can make of
    // the same sharpness is no blur.
    let chance = 2.0 * (8.0 * a[0] / det).sqrt();
    let q = q.signum() * (q.abs() - chance).max(0.0);
    ((-q + (q * q + 4.0).sqrt()) / 2.0) as f32
}

/// Per half-size pixel, how sure it is that the frame shows the same thing as the reference:
/// differences the noise explains count as the same. Also the differences themselves.
#[allow(clippy::too_many_arguments)]
fn agreement(r: &Small, m: &Small, flow: &Flow, noise: &NoiseModel, own: &NoiseModel, window: &Window, t: &Tuning) -> (Seen, Vec<[f32; 3]>) {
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
        return (Seen { near: out, rest: None }, d);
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
    let k = gaussian(NEAR);
    let near = test(&d, &r.d, w, h, &k, window.noise_after(&k), 0.005);
    let ((dq, qw, qh), (rq, _, _)) = (quarter(&d, w, h), quarter(&r.d, w, h));
    let wide = test(&dq, &rq, qw, qh, &k, window.noise_after(&gaussian(6.1)), 0.01);
    out.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            let q = |v: usize| (v as f32 - 1.5) / 4.0;
            *o *= bilinear(&wide, qw, qh, q(x), q(y));
        }
    });
    (Seen { near, rest: Some(out) }, d)
}

/// What the two windows say about one frame, per half-size pixel.
struct Seen {
    near: Vec<f32>,
    /// The wide window, 0 where the frame does not reach; none when nothing is judged.
    rest: Option<Vec<f32>>,
}

impl Seen {
    /// How far to believe the frame. `odd`: where the reference is the one that is off.
    fn same(&self, w: usize, h: usize, odd: Option<&[f32]>) -> Vec<f32> {
        let Some(rest) = &self.rest else { return self.near.clone() };
        let near = |p: usize| odd.map_or(self.near[p], |o| self.near[p].max(o[p]));
        let same: Vec<f32> = rest.par_iter().enumerate().map(|(p, v)| v * near(p)).collect();
        // A doubtful spot takes its surroundings with it: the rim of a moving thing is partly it.
        let e = erode(&same, w, h, 2);
        let soft = blur(&e.par_iter().map(|v| [*v]).collect::<Vec<_>>(), w, h, &gaussian(1.0));
        soft.par_iter().zip(rest).map(|(s, i)| if *i > 0.0 { s[0] } else { 0.0 }).collect()
    }
}

/// Width of the small window, in half-size pixels.
const NEAR: f32 = 1.5;

/// How all the other frames together differ from the reference, in the small window.
///
/// Each frame is judged against the reference, so where the reference's own noise is at its
/// worst they all fail at once, and that worst noise would be all that is left: in the dark, a
/// black dot. There the frames agree with each other, and the reference is the odd one out.
struct Others {
    /// Per colour: Σ difference, Σ difference².
    sum: Vec<[f32; 6]>,
    n: Vec<f32>,
    /// Σ of the frames' noise over the reference's, one number per frame.
    noise: f32,
    frames: f32,
}

impl Others {
    fn new(len: usize) -> Others {
        Others { sum: vec![[0.0; 6]; len], n: vec![0.0; len], noise: 0.0, frames: 0.0 }
    }

    /// `apart` blurred by [`NEAR`]; `rest` is 0 where the frame does not reach.
    fn add(&mut self, apart: &[[f32; 3]], rest: &[f32], worse: f32) {
        self.sum.par_iter_mut().zip(&mut self.n).zip(apart).zip(rest).for_each(|(((o, n), d), k)| {
            if *k > 0.0 {
                (0..3).for_each(|c| {
                    o[c] += d[c];
                    o[3 + c] += d[c] * d[c];
                });
                *n += 1.0;
            }
        });
        self.noise += worse;
        self.frames += 1.0;
    }

    /// 0..1 per half-size pixel: how sure it is that the reference is off, not the frames. Only
    /// where that is by less than about one photosite's noise: a small thing which only the
    /// reference saw looks the same, and must be told from its noise by its strength.
    fn odd(&self, r: &Small, noise: &NoiseModel, share: [f32; 3]) -> Vec<f32> {
        let worse = self.noise / self.frames.max(1.0);
        let mean = blur(&r.d, r.w, r.h, &gaussian(NEAR));
        let place = |((o, n), mean): ((&[f32; 6], &f32), &[f32; 3])| {
            if *n < 2.0 || !o.iter().all(|v| v.is_finite()) {
                return 0.0;
            }
            let (mut off, mut scatter) = (0f32, 0f32);
            for c in 0..3 {
                let d = o[c] / n;
                let one = noise.variance(c, mean[c] + d).max(1e-14);
                off = off.max(d * d / one);
                scatter += ((o[3 + c] - o[c] * d) / (n - 1.0)).max(0.0) / (one * worse * share[c]) / 3.0;
            }
            ((4.0 - off) / 3.0).clamp(0.0, 1.0) * ((6.0 - scatter) / 3.0).clamp(0.0, 1.0)
        };
        self.sum.par_iter().zip(&self.n).zip(&mean).map(place).collect()
    }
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
        let d = self.sum.par_iter().zip(&self.n).zip(&r.d).map(|((s, n), r)| std::array::from_fn(|c| (s[c] + r[c]) / (n + 1.0)));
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
    let g = blur(&guide(mean, noise, [3.0; 3]).d.par_iter().map(|v| [*v]).collect::<Vec<_>>(), w, h, &gaussian(0.6));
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

/// The reference's photosites with what the other frames say about them, their variance, that
/// over wider areas ([`Merged::grain`]), and the weight that the photosite itself has in each:
/// none for those in `lone`.
fn add(rf: &Mosaic, lone: &[usize], noise: &NoiseModel, lined: &[Lined], shapes: &[[f32; 3]], t: &Tuning) -> [Vec<f32>; 4] {
    let (w, h) = (rf.width, rf.height);
    let sum = Sum { rf, lone, noise, lined, shapes, kernel: Kernel::new(&rf.cfa, t.site), coarse: t.coarse };
    let [mut data, mut variance, mut grain, mut weight] = [(); 4].map(|_| vec![0f32; w * h]);
    let rows = data.par_chunks_mut(w).zip(variance.par_chunks_mut(w)).zip(grain.par_chunks_mut(w)).zip(weight.par_chunks_mut(w));
    rows.enumerate().for_each(|(y, (((data, variance), grain), weight))| sum.row(y, [data, variance, grain, weight]));
    [data, variance, grain, weight]
}

/// Everything the sum reads.
struct Sum<'a> {
    rf: &'a Mosaic,
    /// Ascending.
    lone: &'a [usize],
    noise: &'a NoiseModel,
    lined: &'a [Lined<'a>],
    shapes: &'a [[f32; 3]],
    kernel: Kernel,
    coarse: f32,
}

impl Sum<'_> {
    fn row(&self, y: usize, out: [&mut [f32]; 4]) {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: the processor has just been asked. No fused multiply-add: every machine
            // must give the same bytes.
            return unsafe { self.row_avx2(y, out) };
        }
        self.row_any::<Plain>(y, out)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn row_avx2(&self, y: usize, out: [&mut [f32]; 4]) {
        self.row_any::<eight::Avx>(y, out)
    }

    #[inline(always)]
    fn row_any<V: Eight>(&self, y: usize, out: [&mut [f32]; 4]) {
        let Sum { rf, lone, noise, lined, shapes, kernel, coarse } = self;
        let [data, variance, grain, weight] = out;
        let (w, h) = (rf.width, rf.height);
        let along: Vec<_> = lined.iter().map(|l| l.flow.row((y as f32 - 0.5) / 2.0)).collect();
        let mut lone = lone[lone.partition_point(|p| *p < y * w)..].iter().peekable();
        for x in 0..w {
            let half = (y / 2).min(h / 2 - 1) * (w / 2) + (x / 2).min(w / 2 - 1);
            let shape = shapes[half];
            let own = rf.cfa.at(x, y);
            // The photosite itself: its own value counts once, each frame's answer up to once.
            // One left out has a trace of weight, for what the frames compare themselves with.
            let first = if lone.next_if_eq(&&(y * w + x)).is_some() { 1e-4f32 } else { 1.0 };
            let (mut a, mut b, mut left, mut wide) = (first * rf.data[y * w + x], first, first * first, first * first);
            for (l, along) in lined.iter().zip(&along) {
                let same = spread(&l.same, w / 2, h / 2, x, y);
                if same <= 0.0 {
                    continue;
                }
                let [u, v] = along.at((x as f32 - 0.5) / 2.0);
                let rows = Rows { data: &l.m.data, width: w, top: 0 };
                let g = kernel.own::<V>(&rows, x as f32 + 2.0 * u, y as f32 + 2.0 * v, own, shape);
                if g[1] > 1e-6 {
                    // A frame counts by how little noise it has at this brightness, and less
                    // when the detail is finer than the distance to its photosites.
                    let light = a / b;
                    let worse = (l.noise.variance(own, light) / noise.variance(own, light)).max(1e-3);
                    let f = same / worse * g[1] / g[3];
                    a += f * l.gain * g[0] / g[1];
                    b += f;
                    left += f * f * worse * g[2] / (g[1] * g[1]);
                    // Each of the frame's photosites goes, in parts, into as many answers as an
                    // answer has photosites: over a wide area nothing is gained by that.
                    wide += f * f * worse;
                }
            }
            data[x] = a / b;
            weight[x] = first / b;
            let one = noise.variance(own, a / b) / (b * b);
            (variance[x], grain[x]) = (one * left, one * (left + coarse * (wide - left)));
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

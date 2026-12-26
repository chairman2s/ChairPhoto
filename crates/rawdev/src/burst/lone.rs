//! Photosites of the reference that flicker: far off in this one frame, and nowhere else.
//!
//! Some photosites jump for one exposure. A single frame cannot tell a weak one from the noise's
//! tail, so [`badpix`](crate::badpix) leaves it, and the merge would keep it as a dot: there the
//! frames differ from the reference, and the reference decides. The other frames can tell.
//!
//! What only the reference saw may also be real: a glint, a firefly, a lamp that went by. Light
//! comes through a lens, though, and spills into the photosites beside the one it lands on. So
//! the reference gives way only where its neighbours, of whatever colour, know nothing of it.

use super::kernel::{Kernel, Rows};
use super::{eight::Plain, Lined};
use crate::badpix::SameColour;
use crate::noise::NoiseModel;
use crate::Mosaic;
use rayon::prelude::*;
use std::borrow::Cow;

/// Frames that must agree against the reference.
const FRAMES: usize = 3;
/// The sharpest light (1 photosite wide at half its height) puts 0.63 of what its photosite holds
/// into the four beside it, together. Less than this is no light.
const SPILL: f32 = 0.4;

/// What the other frames say about one photosite.
struct Others {
    value: f32,
    variance: f32,
    /// How many, where they agree within their noise.
    agree: Option<usize>,
}

struct Look<'a> {
    rf: &'a Mosaic,
    noise: &'a NoiseModel,
    lined: &'a [Lined<'a>],
    kernel: &'a Kernel,
}

/// How far a frame is believed round a photosite. Not at it: what is odd there made the frame
/// doubtful there too, and up to [`TAINT`] half-size pixels about.
fn believed(l: &Lined, w: usize, h: usize, x: usize, y: usize) -> f32 {
    const ROUND: [(isize, isize); 8] = [(-6, 0), (6, 0), (0, -6), (0, 6), (-4, -4), (4, -4), (-4, 4), (4, 4)];
    let at = |v: usize, d: isize, n: usize| (v / 2).saturating_add_signed(d).min(n / 2 - 1);
    ROUND.iter().map(|(dx, dy)| l.same[at(y, *dy, h) * (w / 2) + at(x, *dx, w)]).sum::<f32>() / 8.0
}

/// See [`believed`].
const TAINT: usize = 3;

impl Look<'_> {
    /// `None` where no frame is believed.
    fn others(&self, x: usize, y: usize) -> Option<Others> {
        let (w, h) = (self.rf.width, self.rf.height);
        let c = self.rf.cfa.at(x, y);
        let mut said: Vec<[f32; 2]> = Vec::with_capacity(self.lined.len());
        for l in self.lined {
            if believed(l, w, h, x, y) < 0.5 {
                continue;
            }
            let [u, v] = l.flow.at((x as f32 - 0.5) / 2.0, (y as f32 - 0.5) / 2.0);
            let rows = Rows { data: &l.m.data, width: w, top: 0 };
            let g = self.kernel.own::<Plain>(&rows, x as f32 + 2.0 * u, y as f32 + 2.0 * v, c, [0.0; 3]);
            let value = l.gain * g[0] / g[1];
            if g[1] > 1e-3 && value.is_finite() {
                said.push([value, l.noise.variance(c, value) / self.noise.variance(c, value).max(1e-14) * g[2] / (g[1] * g[1])]);
            }
        }
        let weight: f32 = said.iter().map(|s| 1.0 / s[1]).sum();
        let value = said.iter().map(|s| s[0] / s[1]).sum::<f32>() / weight;
        let one = self.noise.variance(c, value);
        let agree = said.iter().all(|s| (s[0] - value).powi(2) < 9.0 * one * s[1]);
        (!said.is_empty()).then_some(Others { value, variance: one / weight, agree: agree.then_some(said.len()) })
    }

    /// The other frames' value for a photosite that is `sure` times the noise off, alone. Its nearest of the same colour lie
    /// from `lo` to `hi`.
    fn lone(&self, x: usize, y: usize, [lo, hi]: [f32; 2], sure: f32) -> Option<f32> {
        let at = |x: usize, y: usize| (self.rf.data[y * self.rf.width + x], self.rf.cfa.at(x, y));
        let (v, c) = at(x, y);
        let o = self.others(x, y).filter(|o| o.agree.is_some_and(|n| n >= FRAMES))?;
        let off = v - o.value;
        if off * off < sure * sure * (self.noise.variance(c, o.value) + o.variance) {
            return None;
        }
        // A star that every frame has, laid down a little off, differs too: leave what stands out.
        if (o.value - o.value.clamp(lo, hi)).abs() > 0.2 * off.abs() {
            return None;
        }
        // The neighbours, in units of what a grey light would add to this photosite.
        let (mut sum, mut all, mut wild, mut n) = (0.0, 0.0, 0.0, 0.0);
        for (dx, dy) in [(0, -1), (-1, 0), (1, 0), (0, 1), (-1, -1), (1, -1), (-1, 1), (1, 1)] {
            let (x, y) = (x.wrapping_add_signed(dx), y.wrapping_add_signed(dy));
            if x >= self.rf.width || y >= self.rf.height {
                return None;
            }
            let (near, d) = at(x, y);
            let o = self.others(x, y)?;
            let var = self.noise.variance(d, o.value) + o.variance;
            wild += (near - o.value).powi(2) / var;
            if dx == 0 || dy == 0 {
                let grey = self.rf.wb[d] / self.rf.wb[c];
                sum += (near - o.value) * grey * off.signum() / (var * grey * grey);
                all += 1.0 / (var * grey * grey);
                n += 1.0;
            }
        }
        // Where the reference and the others see different things, nothing is said about one site.
        let (spill, doubt) = (n * sum / all, n / all.sqrt());
        let limit = SPILL * off.abs();
        (wild < 30.0 && spill + doubt < limit && spill > -limit - doubt).then_some(o.value)
    }
}

/// The reference with its lone photosites as the other frames have them, and which those are. The frames are
/// believed there again.
pub fn settle<'a>(rf: &'a Mosaic, noise: &NoiseModel, lined: &mut [Lined], kernel: &Kernel, sure: f32) -> (Cow<'a, Mosaic>, Vec<usize>) {
    let (w, h) = (rf.width, rf.height);
    if lined.len() < FRAMES || sure <= 0.0 {
        return (Cow::Borrowed(rf), Vec::new());
    }
    let (same, look) = (SameColour::new(&rf.cfa), Look { rf, noise, lined: &*lined, kernel });
    let found: Vec<(usize, f32)> = (4..h.max(8) - 4)
        .into_par_iter()
        .flat_map_iter(|y| {
            let look = &look;
            let same = &same;
            (4..w.max(8) - 4).filter_map(move |x| {
                let p = y * w + x;
                let v = rf.data[p];
                // Only what stands clear of the nearest of its colour is worth asking about.
                let near = &same.at(x, y)[..4];
                let (lo, hi) = near.iter().fold((f32::MAX, f32::MIN), |(lo, hi), (dx, dy)| {
                    let n = rf.data[(p as isize + *dy as isize * w as isize + *dx as isize) as usize];
                    (lo.min(n), hi.max(n))
                });
                let off = (v - hi).max(lo - v);
                (off > 0.0 && off * off > 4.0 * noise.variance(rf.cfa.at(x, y), hi)).then(|| look.lone(x, y, [lo, hi], sure)).flatten().map(|v| (p, v))
            })
        })
        .collect();
    if found.is_empty() {
        return (Cow::Borrowed(rf), Vec::new());
    }
    for l in lined.iter_mut() {
        let again: Vec<f32> = found.iter().map(|(p, _)| believed(l, w, h, p % w, p / w)).collect();
        for ((p, _), s) in found.iter().zip(again) {
            let (x, y) = (p % w / 2, p / w / 2);
            for y in y.saturating_sub(TAINT)..(y + TAINT + 1).min(h / 2) {
                let row = &mut l.same[y * (w / 2)..][..w / 2];
                row[x.saturating_sub(TAINT)..(x + TAINT + 1).min(w / 2)].iter_mut().for_each(|v| *v = v.max(s));
            }
        }
    }
    let mut clean = rf.clone();
    found.iter().for_each(|(p, v)| clean.data[*p] = *v);
    (Cow::Owned(clean), found.into_iter().map(|f| f.0).collect())
}

//! Capture sharpening: takes back the blur that lens, filter stack, pixels and demosaic put
//! into every photo. The last step, on the developed picture and on its brightness alone.
//!
//! [`Capture::measure`] reads the blur's radius from the photo's own edges while the frame is
//! being developed. [`run`] needs only that small [`Capture`] and the picture, so the caller can
//! keep the unsharpened picture and choose the amount afterwards.
//!
//! The blur is undone by Richardson-Lucy steps in linear light, as RawTherapee's capture
//! sharpening does (GPL-3.0-or-later, Ingo Weyrich); this is a separate implementation with
//! another way to the radius and other safeguards:
//! - detail fainter than the noise the sensor had there is left alone (`Room::trust`), so flat and
//!   out-of-focus areas keep their calm;
//! - no pixel leaves the range its neighbours span, except where the picture already has a line
//!   or a dot (`limit`): that is real detail getting its contrast back, while at the side of
//!   an edge it would be a halo;
//! - nothing changes at and beside clipped pixels, whose true brightness nobody knows;
//! - a weave from pixel to pixel, the filter mosaic showing through, does not grow
//!   (`Room::unmesh`).

use crate::wide::wide;
use crate::{highlights, noise::NoiseModel, Cfa, Linear, Mosaic};
use rayon::prelude::*;

const LUMA: [f32; 3] = [0.2126, 0.7152, 0.0722];
/// Radii to believe. Pixel area and demosaic alone give the first; past the second the detail is
/// gone, and undoing more only draws rings.
const RADIUS: std::ops::RangeInclusive<f32> = 0.5..=1.05;
/// For a photo without a clean edge to measure.
const USUAL: f32 = 0.55;
/// The blur of one pixel's area, 1/√12: with the aperture's, less than this cannot be.
const PIXEL: f32 = 0.289;
/// And that of all but the aperture in a usual good photo: pixels, filter stack, lens, demosaic.
const REST: f32 = 0.5;
/// How far each step goes: as far as two plain ones.
const STRIDE: f32 = 2.0;
/// Pixels are worked on in squares, with a border for what reaches in from outside.
const TILE: usize = 192;
const PAD: usize = 12;
/// How close to its ceiling a filter counts as clipped; interpolation spreads the edge.
const NEAR: f32 = 0.95;

/// What the photo's own data say of the lens and the sensor, for a better [`Capture::radius`].
/// Rounded values will do. One that no camera has makes the whole of it count as unknown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Optics {
    /// The aperture set, 8 for f/8.
    pub f_number: f32,
    /// From one pixel of the RAW file to the next, in micrometres. Files the camera made smaller
    /// have larger pixels than its sensor.
    pub pitch_um: f32,
}

impl Optics {
    /// The blur of light bent at the aperture, as the radius of the Gaussian that leaves the same
    /// contrast at four pixels per line pair. No lens can be sharper.
    fn diffraction(&self) -> Option<f32> {
        if !(0.7..=64.0).contains(&self.f_number) || !(0.5..=20.0).contains(&self.pitch_um) {
            return None;
        }
        // Contrast of a perfect lens with a round aperture, in green light (0.54 µm).
        let x = (0.25 * 0.54 * f64::from(self.f_number) / f64::from(self.pitch_um)).min(0.99);
        let contrast = 2.0 / std::f64::consts::PI * (x.acos() - x * (1.0 - x * x).sqrt());
        Some(((-contrast.ln() / 2.0).sqrt() / (std::f64::consts::PI * 0.25)) as f32)
    }
}

/// What sharpening needs to know about a photo, measured while it was developed: 13 numbers for
/// the caller to keep beside the unsharpened picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Capture {
    /// The blur as the radius (standard deviation) of a Gaussian, in pixels. 0 = do not sharpen.
    pub radius: f32,
    /// The sensor's noise in the picture's brightness `y`: variance `n[0] + n[1]·y + n[2]·y²`.
    pub noise: [f32; 3],
    /// Filter `c` was at its ceiling where `full[c] · rgb` is 1 or more.
    pub full: [[f32; 3]; 3],
}

impl Capture {
    /// A photo to be left as it is.
    pub const NONE: Capture = Capture { radius: 0.0, noise: [0.0; 3], full: [[0.0; 3]; 3] };

    /// `frame` as it was before its highlights were rebuilt, `picture` developed from it.
    /// `left` = the share of the noise's variance that is left to see, 1 for a denoised frame.
    /// X-Trans pictures are not sharpened.
    pub fn measure(frame: &Mosaic, model: &NoiseModel, left: f32, picture: &Linear, optics: Option<Optics>) -> Capture {
        Capture::with(frame, model, highlights::ceilings(frame), left, picture, optics)
    }

    pub(crate) fn with(
        frame: &Mosaic,
        model: &NoiseModel,
        ceilings: [f32; 3],
        left: f32,
        picture: &Linear,
        optics: Option<Optics>,
    ) -> Capture {
        if matches!(frame.cfa, Cfa::XTrans(_)) || !left.is_finite() {
            return Capture::NONE;
        }
        let k = &frame.cam_to_srgb;
        // Of a grey: each filter's value is brightness over its gain, and counts by its share.
        let mut noise = [0f32; 3];
        for c in 0..3 {
            let part = (LUMA[0] * k[0][c] + LUMA[1] * k[1][c] + LUMA[2] * k[2][c]) * frame.wb[c];
            let level = |x: f32| part * part * left * model.variance(c, x / frame.wb[c]);
            let (dark, half, full) = (level(0.0), level(0.5), level(1.0));
            noise[0] += dark;
            noise[1] += 4.0 * half - 3.0 * dark - full;
            noise[2] += 2.0 * (full + dark) - 4.0 * half;
        }
        let mut full = inverse(k);
        for (c, row) in full.iter_mut().enumerate() {
            row.iter_mut().for_each(|v| *v /= frame.wb[c] * ceilings[c] * NEAR);
        }
        if noise.iter().chain(full.as_flattened()).any(|v| !v.is_finite()) {
            return Capture::NONE;
        }
        Capture { radius: radius(picture, &noise, optics), noise, full }
    }

    fn is_usable(&self) -> bool {
        self.radius > 0.0 && self.radius <= 4.0 && self.noise.iter().chain(self.full.as_flattened()).all(|v| v.is_finite())
    }

    /// The sensor's noise at a brightness, as a variance.
    #[inline(always)]
    fn noise_at(&self, y: f32) -> f32 {
        variance(&self.noise, y)
    }
}

/// [`Capture::measure`]'s `left` for a denoise strength. Noise the user kept is as strong as the
/// faintest detail, and must not be sharpened for it: it counts several times.
pub(crate) fn left(denoise: f32) -> f32 {
    1.0 + 5.0 * (1.0 - denoise.clamp(0.0, 1.0))
}

/// The share of one frame's noise that is left in a merged burst, by variance.
pub(crate) fn merged(m: &Mosaic, model: &NoiseModel, grain: &[f32]) -> f32 {
    // A sample will do; the middle one, since what moved comes from one frame alone.
    let mut r: Vec<f32> = (0..grain.len().min(m.data.len()))
        .step_by(97)
        .map(|i| grain[i] / model.variance(m.cfa.at(i % m.width, i / m.width), m.data[i]).max(1e-14))
        .filter(|v| v.is_finite())
        .collect();
    if r.is_empty() {
        return 1.0;
    }
    let half = r.len() / 2;
    r.select_nth_unstable_by(half, f32::total_cmp).1.clamp(0.02, 1.0)
}

#[inline(always)]
fn variance(n: &[f32; 3], y: f32) -> f32 {
    let y = y.max(0.0);
    (n[0] + y * (n[1] + y * n[2])).max(1e-12)
}

/// All zeros for a matrix that has no inverse: such a camera shows no clipping.
fn inverse(m: &[[f32; 3]; 3]) -> [[f32; 3]; 3] {
    let m = m.map(|r| r.map(f64::from));
    let minor = |r: usize, c: usize| {
        let (a, b, i, j) = ((r + 1) % 3, (r + 2) % 3, (c + 1) % 3, (c + 2) % 3);
        m[a][i] * m[b][j] - m[a][j] * m[b][i]
    };
    let det: f64 = (0..3).map(|c| m[0][c] * minor(0, c)).sum();
    if !(det.abs() > 1e-9) {
        return [[0.0; 3]; 3];
    }
    std::array::from_fn(|r| std::array::from_fn(|c| (minor(c, r) / det) as f32))
}

// ── The radius ──────────────────────────────────────────────────────────────

/// The blur to undo. The photo's edges decide; `optics` only ever makes it larger, since a lens
/// may be as soft as it likes (pulling such readings down cost up to 9 points of detail error in
/// simulations of soft lenses) but no sharper than its aperture allows.
fn radius(picture: &Linear, noise: &[f32; 3], optics: Option<Optics>) -> f32 {
    let (sharp, n) = seen(picture, noise).unwrap_or((USUAL, 0));
    // What is wide is mostly the lens aperture's own blur, which has longer tails than a Gaussian
    // of the same steepness: a wider one undoes it better (0.72 to 1.1 in simulations of f/2 to
    // f/16).
    let wide = sharp + 0.5 * (sharp - 0.72).max(0.0);
    // Few edges only nudge the usual value.
    let trust = n as f32 / (n as f32 + 40.0);
    let mut radius = USUAL + (wide - USUAL) * trust;
    if let Some(bent) = optics.and_then(|o| o.diffraction()) {
        // Fine texture passes for sharper edges than there are: a reading below what is usual at
        // this aperture is met half-way, one from few edges further.
        radius += (bent.hypot(REST) - radius).max(0.0) * (1.0 - 0.5 * trust);
        radius = radius.max(bent.hypot(PIXEL));
    }
    radius.clamp(*RADIUS.start(), *RADIUS.end())
}

/// The blur of the sharpest clean edges, and how many there were: steps that are level on both
/// sides, so that lines and texture, which look sharper than they are, do not take part.
///
/// At its steepest point a step blurred by `s` rises by 1/√(s² + 1/12) from one pixel to the next
/// (the twelfth is the pixel distance itself). Blurred once more by 1 it rises less, and the two
/// rises give `s` whatever the step's height.
fn seen(picture: &Linear, noise: &[f32; 3]) -> Option<(f32, usize)> {
    let (w, h) = (picture.width, picture.height);
    if w < 32 || h < 32 || picture.rgb.len() != w * h * 3 {
        return None;
    }
    let blur = Blur::new(1.0);
    // Every second strip is plenty.
    let strips: Vec<usize> = (0..h.div_ceil(2 * STRIP)).map(|i| i * 2 * STRIP).collect();
    let mut found: Vec<f32> = strips
        .into_par_iter()
        .flat_map_iter(|y0| {
            let rows = (h - y0).min(STRIP);
            if rows < 16 {
                return Vec::new();
            }
            strip(&picture.rgb[y0 * w * 3..(y0 + rows) * w * 3], w, rows, noise, &blur)
        })
        .collect();
    let n = found.len();
    if n == 0 {
        return None;
    }
    // Photos have depth: the sharpest tenth lies in focus.
    let (_, sharp, _) = found.select_nth_unstable_by(n / 10, f32::total_cmp);
    Some((*sharp, n))
}

/// Rows looked at together, and as many skipped.
const STRIP: usize = 64;
/// How far from a step its sides must be level.
const REACH: usize = 5;

/// The blurs of the clean steps in some rows of a picture.
#[inline(always)]
fn strip_all(rgb: &[f32], w: usize, rows: usize, noise: &[f32; 3], blur: &Blur) -> Vec<f32> {
    let mut y = vec![0f32; w * rows];
    for (y, p) in y.iter_mut().zip(rgb.chunks_exact(3)) {
        *y = luma(p).max(0.0);
    }
    let (mut soft, mut line) = (vec![0f32; y.len()], vec![0f32; 9 * w]);
    blur.run(&y, &mut soft, &mut line, w, rows);
    let mut out = Vec::new();
    edges(&y, &soft, w, rows, [1, w], noise, &mut out);
    edges(&y, &soft, w, rows, [w, 1], noise, &mut out);
    out
}
wide!(fn strip(rgb: &[f32], w: usize, rows: usize, noise: &[f32; 3], blur: &Blur) -> Vec<f32> = strip_all);

/// The blur at every clean step across `along`, with `side` the way along it.
#[inline(always)]
fn edges(y: &[f32], soft: &[f32], w: usize, h: usize, [along, side]: [usize; 2], noise: &[f32; 3], out: &mut Vec<f32>) {
    const M: usize = REACH + 1;
    let n = w - 2 * M - 1;
    let mut maybe = vec![0u8; n.next_multiple_of(8)];
    for row in M..h - M - 1 {
        let first = row * w + M;
        // Cheap refusals first, a row of them at once: most pixels end here.
        {
            let (before, here, next, after) = (&y[first - along..][..n], &y[first..][..n], &y[first + along..][..n], &y[first + 2 * along..][..n]);
            let maybe = &mut maybe[..n];
            for x in 0..n {
                let steep = (next[x] - here[x]).abs();
                let out = !(steep > 0.02 * (here[x] + next[x])) | (steep < (here[x] - before[x]).abs()) | (steep <= (after[x] - next[x]).abs());
                maybe[x] = !out as u8;
            }
        }
        for (some, eight) in maybe.chunks_exact(8).enumerate() {
            let mut left = u64::from_le_bytes(eight.try_into().unwrap());
            while left != 0 {
                let i = first + some * 8 + left.trailing_zeros() as usize / 8;
                left &= left - 1;
                edge(y, soft, i, [along, side], noise, out);
            }
        }
    }
}

/// The blur of the step at `i`, if it is a clean one.
#[inline(always)]
fn edge(y: &[f32], soft: &[f32], i: usize, [along, side]: [usize; 2], noise: &[f32; 3], out: &mut Vec<f32>) {
    let rise = y[i + along] - y[i];
    let steep = rise.abs();
    let up = rise.signum();
    let below = |k: usize| y[i - k * along];
    let above = |k: usize| y[i + (k + 1) * along];
    let (low, high) = (0.5 * (below(3) + below(5)), 0.5 * (above(3) + above(5)));
    let step = (high - low) * up;
    let level = 0.5 * (low + high);
    if !(step > 0.8 * level) || step * step < 100.0 * variance(noise, level) || low.max(high) > 0.9 {
        return;
    }
    let give = 0.05 * step;
    // From two pixels out: a step too wide for that is out of focus, or a shadow.
    let clean = (2..=REACH).all(|k| (below(k) - low).abs() < give && (above(k) - high).abs() < give)
        && (below(1) - low) * up > -give
        && (high - above(1)) * up > -give;
    // Nearly straight across: a slant would pass for blur.
    let turn = 0.5 * (y[i + side] - y[i - side]).abs().max((y[i + along + side] - y[i + along - side]).abs());
    if !clean || turn >= 0.4 * steep {
        return;
    }
    let ratio = steep / (soft[i + along] - soft[i]).abs().max(1e-9);
    let s = (1.0 / (ratio * ratio - 1.0).max(1e-3) - 1.0 / 12.0).max(0.0).sqrt();
    if s.is_finite() {
        out.push(s);
    }
}

#[inline(always)]
fn luma(p: &[f32]) -> f32 {
    LUMA[0] * p[0] + LUMA[1] * p[1] + LUMA[2] * p[2]
}

// ── Sharpening ──────────────────────────────────────────────────────────────

/// Sharpen a developed picture in place. `amount` 0 = not at all, the same bytes; 1 = the
/// measured amount; up to 2 goes further, within the same limits.
pub fn run(picture: &mut Linear, about: &Capture, amount: f32) {
    run_until(picture, about, amount, &|| false);
}

/// [`run`], given up as soon as `stop` says so: `picture` is then of no use, and the answer
/// `false`.
pub fn run_until(picture: &mut Linear, about: &Capture, amount: f32, stop: &(dyn Fn() -> bool + Sync)) -> bool {
    let (w, h) = (picture.width, picture.height);
    if !(amount > 0.0) || !about.is_usable() || w == 0 || h == 0 || picture.rgb.len() != w * h * 3 {
        return true;
    }
    let amount = amount.min(2.0);
    // Neighbouring strips are changed at the same time, so what they read is set aside first.
    let mut y = vec![0f32; w * h];
    let mut cut = vec![0u8; w * h];
    y.par_chunks_mut(w).zip(cut.par_chunks_mut(w)).zip(picture.rgb.par_chunks(w * 3)).for_each(|((y, cut), rgb)| set_aside(rgb, &about.full, y, cut));
    let source = Source { y: &y, cut: &cut, w, h };
    let blur = Blur::new(about.radius);
    // A tile at a time, not a strip of them: with more than a few cores the last strips would
    // keep some busy while the others wait.
    let mut tiles: Vec<([usize; 2], Vec<&mut [f32]>)> = picture.rgb.par_chunks_mut(w * 3 * TILE).enumerate().flat_map_iter(|(row, rgb)| strip_of_tiles(row * TILE, rgb, w)).collect();
    let tile_unless_stopped = |room: &mut Room, (at, rows): &mut ([usize; 2], Vec<&mut [f32]>)| {
        if stop() {
            return None;
        }
        tile(room, &source, about, &blur, amount, *at, rows);
        Some(())
    };
    tiles.par_iter_mut().map_init(Room::default, tile_unless_stopped).while_some().count() == tiles_in(w, h)
}

fn tiles_in(w: usize, h: usize) -> usize {
    w.div_ceil(TILE) * h.div_ceil(TILE)
}

/// The tiles of the rows `rgb` of a picture `w` wide, of which the first is row `y0`: where each
/// begins, and its part of every row.
fn strip_of_tiles(y0: usize, rgb: &mut [f32], w: usize) -> Vec<([usize; 2], Vec<&mut [f32]>)> {
    let rows = rgb.len() / (w * 3);
    let mut tiles: Vec<_> = (0..w).step_by(TILE).map(|x0| ([x0, y0], Vec::with_capacity(rows))).collect();
    for row in rgb.chunks_exact_mut(w * 3) {
        for (tile, part) in tiles.iter_mut().zip(row.chunks_mut(TILE * 3)) {
            tile.1.push(part);
        }
    }
    tiles
}

/// The brightness of a row of pixels, 0 where it is not a number, and whether each is cut:
/// that, or a filter at its ceiling.
#[inline(always)]
fn set_aside_all(rgb: &[f32], full: &[[f32; 3]; 3], y: &mut [f32], cut: &mut [u8]) {
    for ((y, cut), p) in y.iter_mut().zip(cut).zip(rgb.chunks_exact(3)) {
        let (r, g, b) = (p[0], p[1], p[2]);
        let v = LUMA[0] * r + LUMA[1] * g + LUMA[2] * b;
        let red = full[0][0] * r + full[0][1] * g + full[0][2] * b;
        let green = full[1][0] * r + full[1][1] * g + full[1][2] * b;
        let blue = full[2][0] * r + full[2][1] * g + full[2][2] * b;
        let top = red.max(green).max(blue);
        let fine = v.abs() < f32::INFINITY;
        *y = if fine { v } else { 0.0 };
        *cut = (!fine || top >= 1.0) as u8;
    }
}
wide!(fn set_aside(rgb: &[f32], full: &[[f32; 3]; 3], y: &mut [f32], cut: &mut [u8]) = set_aside_all);

/// One tile, at the widest the processor has: no step of it fuses or reorders, so the bits
/// are the same at any width.
#[inline(always)]
fn tile_all(room: &mut Room, s: &Source<'_>, about: &Capture, blur: &Blur, amount: f32, at: [usize; 2], rows: &mut [&mut [f32]]) {
    room.tile(s, about, blur, amount, at, rows);
}
wide!(fn tile(room: &mut Room, s: &Source<'_>, about: &Capture, blur: &Blur, amount: f32, at: [usize; 2], rows: &mut [&mut [f32]]) = tile_all);

struct Source<'a> {
    y: &'a [f32],
    cut: &'a [u8],
    w: usize,
    h: usize,
}

/// One thread's working memory.
#[derive(Default)]
struct Room {
    y: Vec<f32>,
    cut: Vec<f32>,
    a: Vec<f32>,
    b: Vec<f32>,
    c: Vec<f32>,
    line: Vec<f32>,
    x: Vec<f32>,
    trust: Vec<f32>,
    signs: Vec<f32>,
}

impl Room {
    #[inline(always)]
    fn tile(&mut self, s: &Source, about: &Capture, blur: &Blur, amount: f32, [x0, y0]: [usize; 2], rows: &mut [&mut [f32]]) {
        let (tw, th) = (TILE.min(s.w - x0), TILE.min(s.h - y0));
        let (w, h) = (tw + 2 * PAD, th + 2 * PAD);
        for v in [&mut self.y, &mut self.cut, &mut self.a, &mut self.b, &mut self.c, &mut self.x, &mut self.trust] {
            v.resize(w * h, 0.0);
        }
        // Rows for the blurs, nine of them at most.
        self.line.resize(9 * w, 0.0);
        // The picture's border is repeated outwards.
        let mut any_cut = 0;
        // The columns that lie in the picture, as they are; what is left and right of it after.
        let (left, right) = (PAD.saturating_sub(x0), (x0 + w - PAD).min(s.w) + PAD - x0);
        for y in 0..h {
            let from = (y0 + y).saturating_sub(PAD).min(s.h - 1) * s.w;
            let (to, to_cut) = (&mut self.y[y * w..(y + 1) * w], &mut self.cut[y * w..(y + 1) * w]);
            let inside = from + x0 + left - PAD..from + x0 + right - PAD;
            to[left..right].copy_from_slice(&s.y[inside.clone()]);
            for (to, cut) in to_cut[left..right].iter_mut().zip(&s.cut[inside]) {
                *to = *cut as f32;
                any_cut |= *cut;
            }
            for x in (0..left).chain(right..w) {
                let i = from + (x0 + x).saturating_sub(PAD).min(s.w - 1);
                to[x] = s.y[i];
                to_cut[x] = s.cut[i] as f32;
                any_cut |= s.cut[i];
            }
        }
        let most = self.trust(about, any_cut != 0, w, h);
        // Nothing here to sharpen: sky, blur, burnt-out light.
        if most < 0.02 {
            return;
        }
        let lift = self.lucy(about, blur, w, h);
        let part = &mut self.line[..tw];
        for (y, row) in rows.iter_mut().enumerate() {
            let first = (y + PAD) * w + PAD;
            let trust = &self.trust[first..first + tw];
            let (old, x) = (&self.y[first..first + tw], &self.x[first..first + tw]);
            // No pixel leaves the range the 3×3 around it span, but by as much as it already
            // stands above both its neighbours in some direction, or below both: a line's
            // blurred peak has lost at least that. Beside a straight edge that is nothing. One
            // direction after the other: along the row, both diagonals, the column.
            let (old, x, trust, part) = (&old[..tw], &x[..tw], &trust[..tw], &mut part[..tw]);
            let (low, high, above, below) = (&mut self.a[..tw], &mut self.b[..tw], &mut self.c[..tw], &mut self.cut[..tw]);
            low.copy_from_slice(old);
            high.copy_from_slice(old);
            above.fill(0.0);
            below.fill(0.0);
            for d in [1, w - 1, w, w + 1] {
                let y = &self.y;
                let (a, b, a2, b2) = (&y[first - d..][..tw], &y[first + d..][..tw], &y[first - 2 * d..][..tw], &y[first + 2 * d..][..tw]);
                for j in 0..tw {
                    let own = old[j];
                    let (a, b, a2, b2) = (a[j], b[j], a2[j], b2[j]);
                    low[j] = low[j].min(a).min(b);
                    high[j] = high[j].max(a).max(b);
                    above[j] = above[j].max(own - a.max(b)).max(own - a2.max(b2));
                    below[j] = below[j].max(a.min(b) - own).max(a2.min(b2) - own);
                }
            }
            for j in 0..tw {
                let own = old[j];
                let to = own + (x[j] - (own + lift).max(0.25 * lift)) * amount;
                let new = to.max(low[j] - below[j]).min(high[j] + above[j]);
                let more = (new - own) * trust[j];
                // Brightness changes by `more`: by a factor, which keeps the colour, where there
                // is light, and evenly in the dark, where a factor would multiply colour noise.
                part[j] = more / (own.max(0.0) + lift);
            }
            for ((p, part), trust) in row.chunks_exact_mut(3).zip(&*part).zip(trust) {
                for v in p {
                    *v = if *trust > 0.0 { *v + (*v + lift) * part } else { *v };
                }
            }
        }
    }

    /// How far each pixel's fine detail stands out from the noise the sensor had there, 0 to 1,
    /// and 0 at and around clipped pixels. Returns the largest.
    ///
    /// The denoiser has taken most of that noise out, but what is left of a texture weaker than
    /// the noise is as much its guess as the scene's, so it is measured against all of it.
    #[inline(always)]
    fn trust(&mut self, about: &Capture, any_cut: bool, w: usize, h: usize) -> f32 {
        let (fine, wide) = (Blur::new(1.0), Blur::new(1.4));
        fine.run(&self.y, &mut self.a, &mut self.line, w, h);
        for ((b, y), a) in self.b.iter_mut().zip(&self.y).zip(&self.a) {
            *b = (y - a) * (y - a);
        }
        let a = &self.a;
        wide.run_then(
            &self.b,
            &mut self.trust,
            &mut self.line,
            [w, h],
            #[inline(always)]
            |y| &a[y * w..][..w],
            #[inline(always)]
            |c, a, _| {
                let r = c / (FAINT * about.noise_at(a));
                let r = r * r * r;
                r / (r + 1.0)
            },
        );
        // The largest of them, which does not depend on the order they are asked in: several
        // at a time.
        let mut most = [0f32; 16];
        for t in self.trust.chunks(16) {
            for (m, t) in most.iter_mut().zip(t) {
                *m = m.max(*t);
            }
        }
        let most = most.iter().fold(0f32, |a, b| a.max(*b));
        if any_cut {
            wide.run(&self.cut, &mut self.b, &mut self.line, w, h);
            for ((t, b), c) in self.trust.iter_mut().zip(&self.b).zip(&self.cut) {
                *t *= (1.0 - 6.0 * b).max(0.0) * (1.0 - c);
            }
        }
        most
    }

    /// Richardson-Lucy on `y`, lifted off black by the returned amount: next to nothing, ratios
    /// are noise.
    #[inline(always)]
    fn lucy(&mut self, about: &Capture, blur: &Blur, w: usize, h: usize) -> f32 {
        let lift = (4.0 * about.noise[0].max(0.0).sqrt()).clamp(1e-4, 0.05);
        // `c` = what was seen, `x` = what is thought to have been there.
        for (c, y) in self.c.iter_mut().zip(&self.y) {
            *c = (y + lift).max(0.25 * lift);
        }
        self.x.copy_from_slice(&self.c);
        let c = &self.c;
        for _ in 0..steps(about.radius) {
            // What `x` would look like, and what was seen over that.
            blur.run_then(
                &self.x,
                &mut self.a,
                &mut self.line,
                [w, h],
                #[inline(always)]
                |y| &c[y * w..][..w],
                #[inline(always)]
                |a, c, _| c / a,
            );
            // By the blur of that ratio `x` is put right.
            blur.run_then(
                &self.a,
                &mut self.x,
                &mut self.line,
                [w, h],
                #[inline(always)]
                |y| &c[y * w..][..w],
                #[inline(always)]
                |b, _, x| x * (1.0 + STRIDE * (b - 1.0)).max(0.2),
            );
        }
        self.unmesh(w, h);
        lift
    }

    /// Takes out of what sharpening added every pattern of light and dark lines that alternate
    /// from one pixel to the next over a wider area. No lens draws that; it is the filter
    /// mosaic showing through (seen on a Canon 7D; perhaps its two greens differ), and would
    /// become a visible weave.
    #[inline(always)]
    fn unmesh(&mut self, w: usize, h: usize) {
        let wide = Blur::new(MESH);
        // Pairs leave out the last column of an odd width: that is border, too far out to matter.
        // Turning every other line over makes the pattern even and all else alternate, so that a
        // blur keeps the pattern alone.
        for turned in [[1.0, 1.0, -1.0, -1.0], [1.0, -1.0, 1.0, -1.0]] {
            if w % 2 == 1 {
                let signs = |row: usize| (turned[row % 2 * 2], turned[row % 2 * 2 + 1]);
                for (row, a) in self.a.chunks_exact_mut(w).enumerate() {
                    let (even, odd) = signs(row);
                    let (x, c) = (&self.x[row * w..][..w], &self.c[row * w..][..w]);
                    for ((a, x), c) in a.chunks_exact_mut(2).zip(x.chunks_exact(2)).zip(c.chunks_exact(2)) {
                        a[0] = even * (x[0] - c[0]);
                        a[1] = odd * (x[1] - c[1]);
                    }
                }
                wide.run(&self.a, &mut self.b, &mut self.line, w, h);
                for (row, x) in self.x.chunks_exact_mut(w).enumerate() {
                    let (even, odd) = signs(row);
                    for (x, b) in x.chunks_exact_mut(2).zip(self.b[row * w..][..w].chunks_exact(2)) {
                        x[0] -= even * b[0];
                        x[1] -= odd * b[1];
                    }
                }
                continue;
            }
            // The same for an even width, a row at a time: the signs of an even row, then of
            // an odd one.
            self.signs.clear();
            self.signs.extend((0..2 * w).map(|i| turned[i / w * 2 + i % w % 2]));
            let signs = &self.signs;
            for (row, a) in self.a.chunks_exact_mut(w).enumerate() {
                let (x, c, sign) = (&self.x[row * w..][..w], &self.c[row * w..][..w], &signs[row % 2 * w..][..w]);
                for (((a, x), c), sign) in a.iter_mut().zip(x).zip(c).zip(sign) {
                    *a = sign * (x - c);
                }
            }
            wide.run_then(
                &self.a,
                &mut self.x,
                &mut self.line,
                [w, h],
                #[inline(always)]
                |y| &signs[y % 2 * w..][..w],
                #[inline(always)]
                |b, sign, x| x - sign * b,
            );
        }
    }
}

/// A wide blur takes more steps to undo; after a narrow one, more would only find noise.
fn steps(radius: f32) -> usize {
    (4.0 + (radius - 0.7) / 0.35 * 4.0).round().clamp(4.0, 8.0) as usize
}

/// How far a pattern must reach to count as one, as the deviation of a Gaussian.
const MESH: f32 = 3.0;

/// Fine detail (what a blur of 1 takes away) with this share of the noise's variance is trusted
/// by half. White noise would leave more of itself there, interpolated noise about this.
const FAINT: f32 = 0.3;

/// A Gaussian blur, rows then columns. The outermost pixels are copied, not blurred: tiles have
/// a border to spare.
struct Blur {
    /// Weights from the middle outwards.
    k: [f32; 5],
    reach: usize,
}

impl Blur {
    fn new(sigma: f32) -> Blur {
        let reach = ((3.0 * sigma).round() as usize).clamp(1, 4);
        let mut k = [0f32; 5];
        for (i, k) in k.iter_mut().enumerate().take(reach + 1) {
            *k = (-0.5 * (i as f32 / sigma).powi(2)).exp();
        }
        let sum = k[0] + 2.0 * k[1..].iter().sum::<f32>();
        Blur { k: k.map(|v| v / sum), reach }
    }

    #[inline(always)]
    fn run(&self, from: &[f32], to: &mut [f32], line: &mut [f32], w: usize, h: usize) {
        self.run_then(
            from,
            to,
            line,
            [w, h],
            #[inline(always)]
            |y| &from[y * w..][..w],
            #[inline(always)]
            |v, _, _| v,
        );
    }

    /// The blur of each pixel, given to `then` with the pixel of `beside`'s row at its place
    /// and what `to` had there; `to` gets the answer. Saves going over the picture once more.
    #[inline(always)]
    fn run_then<'a>(
        &self,
        from: &[f32],
        to: &mut [f32],
        line: &mut [f32],
        [w, h]: [usize; 2],
        beside: impl Fn(usize) -> &'a [f32],
        then: impl Fn(f32, f32, f32) -> f32,
    ) {
        match self.reach {
            1 => self.run_by::<1>(from, to, line, [w, h], beside, then),
            2 => self.run_by::<2>(from, to, line, [w, h], beside, then),
            3 => self.run_by::<3>(from, to, line, [w, h], beside, then),
            _ => self.run_by::<4>(from, to, line, [w, h], beside, then),
        }
    }

    #[inline(always)]
    fn run_by<'a, const R: usize>(
        &self,
        from: &[f32],
        to: &mut [f32],
        line: &mut [f32],
        [w, h]: [usize; 2],
        beside: impl Fn(usize) -> &'a [f32],
        then: impl Fn(f32, f32, f32) -> f32,
    ) {
        // The rows blurred along, only as many as one row's blur across them needs: each in
        // the place its number gives it, and made just before the first row that asks for it.
        let slots = 2 * R + 1;
        let ring = &mut line[..slots * w];
        let mut made = 0;
        for (y, to) in to[..w * h].chunks_exact_mut(w).enumerate() {
            while made <= (y + R).min(h - 1) {
                let (to, from) = (&mut ring[made % slots * w..][..w], &from[made * w..][..w]);
                if w > 2 * R {
                    let n = w - 2 * R;
                    to[..R].copy_from_slice(&from[..R]);
                    to[R + n..].copy_from_slice(&from[R + n..]);
                    let (mut before, mut after) = ([&from[..0]; R], [&from[..0]; R]);
                    for k in 0..R {
                        (before[k], after[k]) = (&from[R - k - 1..][..n], &from[R + k + 1..][..n]);
                    }
                    let middle = &from[R..R + n];
                    self.sums(
                        middle,
                        &before,
                        &after,
                        middle,
                        &mut to[R..R + n],
                        #[inline(always)]
                        |v, _, _| v,
                    );
                } else {
                    to.copy_from_slice(from);
                }
                made += 1;
            }
            let ring = &*ring;
            let middle = &ring[y % slots * w..][..w];
            let beside = &beside(y)[..w];
            if y < R || y + R >= h {
                for x in 0..w {
                    to[x] = then(middle[x], beside[x], to[x]);
                }
                continue;
            }
            let (mut before, mut after) = ([middle; R], [middle; R]);
            for k in 0..R {
                (before[k], after[k]) = (&ring[(y - k - 1) % slots * w..][..w], &ring[(y + k + 1) % slots * w..][..w]);
            }
            self.sums(middle, &before, &after, beside, to, &then);
        }
    }

    /// `k[0] * middle + k[1] * (before[0] + after[0]) + ...`, added up in that order and given
    /// to `then` as [`Blur::run_then`] says.
    #[inline(always)]
    fn sums<const R: usize>(
        &self,
        middle: &[f32],
        before: &[&[f32]; R],
        after: &[&[f32]; R],
        beside: &[f32],
        to: &mut [f32],
        then: impl Fn(f32, f32, f32) -> f32,
    ) {
        let (k, n) = (self.k, to.len());
        let (middle, beside) = (&middle[..n], &beside[..n]);
        let (mut a, mut b) = (*before, *after);
        for t in 0..R {
            (a[t], b[t]) = (&a[t][..n], &b[t][..n]);
        }
        for x in 0..n {
            let mut v = k[0] * middle[x];
            for t in 0..R {
                v += k[t + 1] * (a[t][x] + b[t][x]);
            }
            to[x] = then(v, beside[x], to[x]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{frame, CFAS};
    use crate::{develop, develop_burst_unless, develop_measured, Options};

    /// A grey picture of `scene`, blurred by a Gaussian of `sigma`.
    fn blurred(w: usize, h: usize, sigma: f32, scene: impl Fn(usize, usize) -> f32) -> Linear {
        let y: Vec<f32> = (0..w * h).map(|i| scene(i % w, i / w)).collect();
        let (mut out, mut line) = (vec![0.0; w * h], vec![0.0; w * h]);
        Blur::new(sigma).run(&y, &mut out, &mut line, w, h);
        Linear { width: w, height: h, rgb: out.iter().flat_map(|v| [*v; 3]).collect() }
    }

    fn about(radius: f32, noise: f32) -> Capture {
        Capture { radius, noise: [noise * noise, 0.0, 0.0], full: [[0.0; 3]; 3] }
    }

    fn sharpened(p: &Linear, about: &Capture) -> Linear {
        let mut p = p.clone();
        run(&mut p, about, 1.0);
        p
    }

    /// Repeatable noise of deviation 1.
    fn bell(i: usize) -> f32 {
        let mut s = (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x5bd1_e995;
        (0..12)
            .map(|_| {
                s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                (s >> 40) as f32 / (1u64 << 24) as f32
            })
            .sum::<f32>()
            - 6.0
    }

    /// Boxes on a grey ground, with a little shot noise.
    fn boxes(cfa: Cfa) -> Mosaic {
        let mut m = frame(240, 216, cfa, |x, y| {
            let v = if (x as usize / 24 + y as usize / 24) % 2 == 0 { 0.5 } else { 0.1 };
            [v, v * 0.8, v * 0.6]
        });
        m.data.iter_mut().enumerate().for_each(|(i, v)| *v += bell(i) * (*v / 20_000.0).sqrt());
        m
    }

    #[test]
    fn nothing_changes_at_zero() {
        for cfa in CFAS {
            let m = boxes(cfa);
            let (picture, about) = develop_measured(&m, &Options::default(), None, &|| false).unwrap();
            assert_eq!(picture, develop(&m, &Options::default()).unwrap());
            for amount in [0.0, -1.0, f32::NAN] {
                let mut p = picture.clone();
                run(&mut p, &about, amount);
                assert_eq!(p, picture);
            }
            let mut p = picture.clone();
            run(&mut p, &about, 1.0);
            // X-Trans is left alone.
            assert_eq!(p == picture, matches!(cfa, Cfa::XTrans(_)));
        }
    }

    #[test]
    fn it_stops_when_told() {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        let (picture, about) = develop_measured(&boxes(CFAS[0]), &Options::default(), None, &|| false).unwrap();
        let (mut a, mut b) = (picture.clone(), picture.clone());
        run(&mut a, &about, 1.0);
        assert!(run_until(&mut b, &about, 1.0, &|| false) && a == b);
        assert!(!run_until(&mut b, &about, 1.0, &|| true));
        let asked = AtomicUsize::new(0);
        let last = tiles_in(picture.width, picture.height) - 1;
        assert!(!run_until(&mut picture.clone(), &about, 1.0, &|| asked.fetch_add(1, Relaxed) == last), "at the last tile as well");
    }

    #[test]
    fn threads_make_no_difference() {
        let all = || {
            let (mut p, about) = develop_measured(&boxes(CFAS[0]), &Options::default(), None, &|| false).unwrap();
            run(&mut p, &about, 1.0);
            (p, about)
        };
        let on = |n| rayon::ThreadPoolBuilder::new().num_threads(n).build().unwrap().install(all);
        assert!(on(1) == on(3));
    }

    /// The plain processor, AVX2 and AVX-512 measure and draw the same bits: odd and even
    /// widths, less than a tile and more, with noise, clipped pixels and one that is no number.
    #[test]
    fn every_processor_draws_the_same() {
        for (w, h) in [(33, 40), (200, 77), (391, 230)] {
            let mut p = blurred(w, h, 0.8, |x, y| if (x / 17 + y / 23) % 2 == 0 { 0.6 } else { 0.08 });
            for (i, v) in p.rgb.iter_mut().enumerate() {
                *v = (*v * (1.0 + 0.02 * bell(i / 3)) * [1.0, 0.8, 1.3][i % 3]).min(1.0);
            }
            p.rgb[(h / 2 * w + w / 2) * 3] = f32::NAN;
            let about = Capture { radius: 0.8, noise: [1e-6, 1e-4, 0.0], full: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]] };
            let at = |tier| {
                crate::wide::at_most(tier);
                let mut q = p.clone();
                run(&mut q, &about, 1.3);
                let bits: Vec<u32> = q.rgb.iter().map(|v| v.to_bits()).collect();
                (bits, seen(&p, &about.noise).map(|(s, n)| (s.to_bits(), n)))
            };
            let plain = at(0);
            assert!(plain.0.iter().zip(&p.rgb).any(|(a, b)| *a != b.to_bits()), "{w}×{h}: nothing was sharpened");
            assert!(at(1) == plain, "{w}×{h}: AVX2 differs");
            assert!(at(2) == plain, "{w}×{h}: AVX-512 differs");
        }
    }

    /// The radius is that of the blur, within an eighth of a pixel, with and without noise.
    #[test]
    fn the_blur_is_read_from_the_edges() {
        for noise in [0.0f32, 0.004] {
            let mut last = 0.0;
            for sigma in [0.5f32, 0.6, 0.7, 0.8] {
                // Steps of many heights at many fractions of a pixel.
                let w = 400;
                let scene = |x: usize, y: usize| {
                    let at = x as f32 + 0.05 * y as f32;
                    let part = (at / 20.0).fract() * 20.0;
                    let level = |k: usize| 0.1 + 0.07 * ((k * 7) % 9) as f32;
                    let k = (at / 20.0) as usize;
                    level(k) + (level(k + 1) - level(k)) * (part - 19.0).clamp(0.0, 1.0)
                };
                let mut p = blurred(w, 256, sigma, scene);
                p.rgb.chunks_exact_mut(3).enumerate().for_each(|(i, v)| v.iter_mut().for_each(|v| *v += noise * bell(i)));
                // The scene's own edges are a pixel wide: that much blur more.
                let there = (sigma * sigma + 1.0 / 12.0).sqrt();
                let got = radius(&p, &[noise * noise, 0.0, 0.0], None);
                assert!((got - there).abs() < 0.12 && got > last, "{got} for {there}, noise {noise}");
                last = got;
            }
        }
    }

    #[test]
    fn noise_is_not_sharpened() {
        let noise = 0.01;
        let mut p = blurred(300, 260, 0.5, |_, _| 0.3);
        // What a denoiser leaves is weaker than the sensor's noise.
        p.rgb.chunks_exact_mut(3).enumerate().for_each(|(i, v)| v.iter_mut().for_each(|v| *v += 0.3 * noise * bell(i)));
        let after = sharpened(&p, &about(0.8, noise));
        let spread = |p: &Linear| (p.rgb.iter().map(|v| (v - 0.3) * (v - 0.3)).sum::<f32>() / p.rgb.len() as f32).sqrt();
        assert!(spread(&after) < 1.05 * spread(&p), "{} from {}", spread(&after), spread(&p));
    }

    /// A step gets steeper, and neither side leaves its level by more than 1 % of the step, not
    /// even with a radius that is too large.
    #[test]
    fn an_edge_gets_no_halo() {
        for slant in [0.0, 0.2, 1.0] {
            for radius in [0.7, 0.9] {
                let p = blurred(96, 96, 0.7, |x, y| if x as f32 + slant * (y as f32 - 48.0) < 48.0 { 0.1 } else { 0.6 });
                let q = sharpened(&p, &about(radius, 0.001));
                let inside = |p: &Linear| -> Vec<f32> { (8..88).flat_map(|y| (8..88).map(move |x| (y * 96 + x) * 3)).map(|i| p.rgb[i]).collect() };
                let v = inside(&q);
                let (low, high) = (v.iter().copied().fold(1.0, f32::min), v.iter().copied().fold(0.0, f32::max));
                assert!(low > 0.1 - 0.005 && high < 0.6 + 0.005, "{low}..{high}, slant {slant}, radius {radius}");
                let steepest = |p: &Linear| (8..88).map(|x| (p.rgb[(48 * 96 + x + 1) * 3] - p.rgb[(48 * 96 + x) * 3]).abs()).fold(0.0, f32::max);
                assert!(steepest(&q) > 1.15 * steepest(&p), "{} from {}", steepest(&q), steepest(&p));
            }
        }
    }

    /// A thin line does get past its neighbours: back towards what it was, and not beyond.
    #[test]
    fn a_line_gets_its_contrast_back() {
        let p = blurred(64, 64, 0.7, |x, _| if x == 32 { 0.6 } else { 0.2 });
        let q = sharpened(&p, &about(0.7, 0.001));
        let at = |p: &Linear| p.rgb[(32 * 64 + 32) * 3];
        assert!(at(&q) > at(&p) + 0.35 * (0.6 - at(&p)) && at(&q) <= 0.6, "{} from {}", at(&q), at(&p));
    }

    #[test]
    fn colours_keep_their_hue() {
        let mut p = blurred(64, 64, 0.7, |x, y| if (x / 7 + y / 9) % 2 == 0 { 0.5 } else { 0.2 });
        p.rgb.chunks_exact_mut(3).for_each(|p| (p[0], p[2]) = (p[0] * 1.2, p[2] * 0.4));
        let q = sharpened(&p, &about(0.7, 1e-5));
        assert!(p != q);
        for (a, b) in p.rgb.chunks_exact(3).zip(q.rgb.chunks_exact(3)) {
            assert!((a[0] / a[1] - b[0] / b[1]).abs() < 0.002 && (a[2] / a[1] - b[2] / b[1]).abs() < 0.002, "{a:?} {b:?}");
        }
    }

    #[test]
    fn clipped_pixels_stay() {
        // White discs on a dark ground, clipped at 0.95, and grey ones that are not.
        let scene = |x: usize, y: usize| {
            let (dx, dy) = ((x % 40) as f32 - 20.0, (y % 40) as f32 - 20.0);
            let bright = if (x / 40) % 2 == 0 { 1.2 } else { 0.5 };
            if dx * dx + dy * dy < 64.0 { bright } else { 0.1 }
        };
        let p = blurred(320, 240, 0.7, scene);
        let mut about = about(0.7, 0.001);
        about.full = [[1.0 / 0.95, 0.0, 0.0], [0.0, 1.0 / 0.95, 0.0], [0.0, 0.0, 1.0 / 0.95]];
        let q = sharpened(&p, &about);
        let mut grey = 0;
        for (i, (a, b)) in p.rgb.chunks_exact(3).zip(q.rgb.chunks_exact(3)).enumerate() {
            // The clipped ones and all that touch them.
            let near = [0, 1, 320, 319, 321].iter().any(|d| [i + d, i.saturating_sub(*d)].iter().any(|j| p.rgb.get(j * 3).is_some_and(|v| *v >= 0.95)));
            assert!(!near || a == b, "{i}");
            grey += (a != b && i % 320 / 40 % 2 == 1) as usize;
        }
        assert!(grey > 500, "{grey}");
    }

    /// Clipping is found again in the finished picture, whatever the colour matrix mixed.
    #[test]
    fn clipping_is_seen_through_the_colour_matrix() {
        let mut m = frame(240, 216, CFAS[0], |x, y| {
            let v = if (x as usize / 24 + y as usize / 24) % 2 == 0 { 1.6 } else { 0.2 };
            [v * 0.9, v, v * 0.8]
        });
        m.cam_to_srgb = [[1.6, -0.5, -0.1], [-0.2, 1.5, -0.3], [0.0, -0.4, 1.4]];
        m.data.iter_mut().enumerate().for_each(|(i, v)| *v = (*v + bell(i) * (*v / 20_000.0).sqrt()).min(1.0));
        let (p, about) = develop_measured(&m, &Options::default(), None, &|| false).unwrap();
        let mut q = p.clone();
        run(&mut q, &about, 1.0);
        assert!(p != q);
        for (i, (a, b)) in p.rgb.chunks_exact(3).zip(q.rgb.chunks_exact(3)).enumerate() {
            assert!(m.data[i] < 0.999 || a == b, "{i}: {a:?} {b:?}");
        }
    }

    /// A weave from pixel to pixel is the filter mosaic's, and must not grow with the detail.
    #[test]
    fn a_weave_does_not_grow() {
        let scene = |x: usize, y: usize| 0.4 + 0.1 * ((x as f32 * 0.9).sin() * (y as f32 * 0.7).cos());
        let p = blurred(128, 128, 0.7, scene);
        for weave in [|_: usize, y: usize| y % 2, |x: usize, _: usize| x % 2] {
            let mut q = p.clone();
            q.rgb.iter_mut().enumerate().for_each(|(i, v)| *v += 0.004 * (weave(i / 3 % 128, i / 3 / 128) as f32 - 0.5));
            let strength = |p: &Linear| {
                let inner = (20..108).flat_map(|y| (20..108).map(move |x| (x, y)));
                inner.map(|(x, y)| p.rgb[(y * 128 + x) * 3] * (weave(x, y) as f32 - 0.5)).sum::<f32>() / (88.0 * 88.0) * 4.0
            };
            let (before, after) = (strength(&q) - strength(&p), strength(&sharpened(&q, &about(0.7, 1e-4))) - strength(&sharpened(&p, &about(0.7, 1e-4))));
            assert!(before > 0.0039 && after < 1.1 * before, "{before} to {after}");
        }
    }

    /// f/11 and f/16 cannot read as sharp; what no camera has is as good as nothing; and a soft
    /// lens stays as soft as it was seen.
    #[test]
    fn the_aperture_sets_the_least_radius() {
        let scene = |x: usize, y: usize| if (x / 24 + y / 24) % 2 == 0 { 0.6 } else { 0.1 };
        let optics = |f_number, pitch_um| Some(Optics { f_number, pitch_um });
        let of = |p: &Linear, o| radius(p, &[1e-8, 0.0, 0.0], o);
        let (sharp, soft) = (blurred(256, 256, 0.5, scene), blurred(256, 256, 0.8, scene));
        let alone = of(&sharp, None);
        assert!(of(&sharp, optics(11.0, 3.33)) > alone + 0.15 && of(&sharp, optics(16.0, 5.36)) > alone + 0.15);
        assert!(of(&sharp, optics(8.0, 4.35)) >= of(&sharp, optics(7.1, 4.35)));
        assert_eq!(of(&soft, optics(2.0, 5.93)), of(&soft, None));
        assert_eq!(of(&sharp, optics(64.0, 1.0)), *RADIUS.end());
        let odd = [0.0, -8.0, 0.5, 1000.0, f32::INFINITY, f32::NAN];
        for v in odd {
            assert_eq!(of(&sharp, optics(v, 5.0)), alone, "f/{v}");
            assert_eq!(of(&sharp, optics(8.0, if v == 0.5 { 0.1 } else { v })), alone, "pitch {v}");
        }
        // No edges at all: what the aperture lets expect.
        let flat = blurred(64, 64, 0.5, |_, _| 0.3);
        assert_eq!(of(&flat, None), USUAL);
        assert!((of(&flat, optics(8.0, 5.97)) - 0.68).abs() < 0.01);
    }

    /// Every value of the picture is in one tile, at its place there.
    #[test]
    fn the_tiles_make_up_the_picture() {
        for (w, h) in [(1, 1), (TILE, TILE), (TILE + 1, 2 * TILE - 1), (3 * TILE - 5, 7)] {
            let mut rgb: Vec<f32> = (0..w * h * 3).map(|i| i as f32).collect();
            let mut seen = 0;
            for (row, strip) in rgb.chunks_mut(w * 3 * TILE).enumerate() {
                for ([x0, y0], rows) in strip_of_tiles(row * TILE, strip, w) {
                    assert_eq!(rows.len(), TILE.min(h - y0));
                    for (y, part) in rows.iter().enumerate() {
                        assert_eq!(part.len(), 3 * TILE.min(w - x0));
                        assert!(part.iter().enumerate().all(|(i, v)| *v == (((y0 + y) * w + x0) * 3 + i) as f32), "{w}x{h}: tile {x0}, {y0}");
                        seen += part.len();
                    }
                }
            }
            assert_eq!(seen, w * h * 3);
        }
    }

    /// Squares are worked on one by one and must not show: the picture moved by 50 pixels comes
    /// out the same.
    #[test]
    fn no_seams() {
        let scene = |x: usize, y: usize| 0.3 + 0.25 * ((x as f32 * 0.9).sin() * (y as f32 * 0.7).cos()) + if (x / 11 + y / 13) % 3 == 0 { 0.2 } else { 0.0 };
        let (a, b) = (blurred(500, 300, 1.0, scene), blurred(450, 250, 1.0, |x, y| scene(x + 50, y + 50)));
        let (a, b) = (sharpened(&a, &about(1.0, 0.001)), sharpened(&b, &about(1.0, 0.001)));
        let mut most = 0f32;
        for y in 20..230 {
            for x in 20..430 {
                most = most.max((b.rgb[(y * 450 + x) * 3] - a.rgb[((y + 50) * 500 + x + 50) * 3]).abs());
            }
        }
        assert!(most < 5e-4, "{most}");
    }

    #[test]
    fn odd_input_does_no_harm() {
        let mut p = blurred(200, 40, 0.7, |x, _| if x / 9 % 2 == 0 { 0.5 } else { 0.1 });
        p.rgb[3000] = f32::NAN;
        p.rgb[9000] = f32::INFINITY;
        p.rgb[12_000] = -5.0;
        let q = sharpened(&p, &about(0.7, 0.001));
        let odd = |p: &Linear| p.rgb.iter().filter(|v| !v.is_finite()).count();
        assert_eq!((odd(&q), q == p), (2, false));
        assert!(radius(&p, &[1e-6, 0.0, 0.0], None).is_finite());
        for (w, h) in [(1, 1), (3, 1), (1, 40), (17, 5), (0, 0)] {
            let p = Linear { width: w, height: h, rgb: (0..w * h * 3).map(|i| (i % 2) as f32).collect() };
            assert!(sharpened(&p, &about(0.7, 0.001)).rgb.iter().all(|v| v.is_finite()));
            assert_eq!(radius(&p, &[0.0; 3], None), USUAL);
        }
        for bad in [f32::NAN, f32::INFINITY, -1.0, 1e9] {
            assert!(sharpened(&p, &about(bad, 0.001)).rgb.iter().zip(&p.rgb).all(|(a, b)| a.to_bits() == b.to_bits()));
        }
        let short = Linear { width: 90, height: 90, rgb: vec![0.5; 12] };
        assert_eq!(sharpened(&short, &about(0.7, 0.001)), short);
    }

    /// A burst is measured like a frame, with the noise that merging left.
    #[test]
    fn a_burst_can_be_sharpened() {
        let shot = |seed: usize| {
            let mut m = boxes(CFAS[0]);
            m.data.iter_mut().enumerate().for_each(|(i, v)| *v += 0.01 * bell(i + seed * 1_000_000));
            m
        };
        let frames: Vec<Mosaic> = (0..4).map(shot).collect();
        let one = develop_measured(&frames[0], &Options::default(), None, &|| false).unwrap().1;
        let made = develop_burst_unless(frames, Some(0), &Options::default(), &|| false).unwrap();
        let burst = made.capture;
        assert!((burst.radius - one.radius).abs() < 0.15, "{burst:?} {one:?}");
        assert!(burst.noise_at(0.3) < 0.6 * one.noise_at(0.3), "{burst:?} {one:?}");
        assert!(sharpened(&made.picture, &burst) != made.picture);
    }
}

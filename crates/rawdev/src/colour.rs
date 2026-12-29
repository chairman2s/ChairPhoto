//! Colour: from the scene-linear picture to the display picture the camera itself would have
//! made, learned per camera from the JPEGs the camera embedded in the user's own RAWs.
//!
//! A [`CameraLook`] is three small, smooth parts, applied in this order:
//! 1. a 3×3 matrix in linear light whose rows sum to 1 (greys stay grey);
//! 2. one tone curve for all three channels, monotone by construction, on a log scale that
//!    is linear near black, so shadows neither band nor lift;
//! 3. a smooth shift that depends on the colour (hue, saturation and lightness together) and
//!    is zero on the grey axis: what a camera does to greens or skin that no matrix can.
//!
//! [`fit`] separates what belongs to the camera from what belongs to one photo. Each photo
//! gets its own exposure, a mild light fall-off (the camera corrects vignetting in its JPEG,
//! the plain decode does not) and a mild white-balance offset, all thrown away after the fit.
//! Local tone mapping, misaligned edges and odd photos are outliers to a robust loss, at the
//! level of pixels and of whole photos.
//!
//! The look is never fitted from nothing: every part is pulled toward a prior — the general
//! look ([`CameraLook::general`]), or the camera's own look when one photo is matched — so few
//! photos give a plausible look and colours never seen keep the prior's rendering.

use crate::Linear;
use rayon::prelude::*;

/// A display picture: sRGB-encoded RGB in 0..=1, interleaved.
#[derive(Clone, Debug, PartialEq)]
pub struct Display {
    pub width: usize,
    pub height: usize,
    pub rgb: Vec<f32>,
}

/// Control points of the tone curve.
pub const CURVE: usize = 26;
/// The colour shift's lattice: lightness × red-ness × blue-ness.
pub const LATTICE: [usize; 3] = [6, 9, 9];
const NODES: usize = LATTICE[0] * LATTICE[1] * LATTICE[2];

/// How one camera renders its JPEGs. Plain numbers, so the caller can store it as it likes.
#[derive(Clone, Debug, PartialEq)]
pub struct CameraLook {
    /// Exposure of a typical photo: stops between the scene-linear picture and the curve.
    pub baseline_ev: f32,
    /// Linear light, rows sum to 1, under the light in `light`.
    pub matrix: [[f32; 3]; 3],
    /// What is added to `matrix` per unit of [`light`] above `light` (rows sum to 0): cameras
    /// mix colours differently under lamps than under the sky.
    pub matrix_light: [[f32; 3]; 3],
    /// The middle of the lights it was taught under, see [`light`].
    pub light: f32,
    /// [`CURVE`] control points of the tone curve, never falling. The first is the second
    /// mirrored, so that black is black.
    pub curve: Vec<f32>,
    /// The colour shift at each lattice node, R, G, B in encoded units.
    pub shift: Vec<[f32; 3]>,
    /// How many photos taught it. 0 = the general look.
    pub photos: u32,
}

/// The colour of the light, from a file's white-balance gains (R, G, B): stops of red gain over
/// blue gain. Rises from lamps to shade. `NaN` = unknown, rendered as the look's middle light.
pub fn light(wb: [f32; 3]) -> f32 {
    let v = (wb[0] / wb[2]).log2();
    if v.is_finite() {
        v
    } else {
        f32::NAN
    }
}

const LUMA: [f64; 3] = [0.2126, 0.7152, 0.0722];

// ── The curve's axis ────────────────────────────────────────────────────────
// log2(x/ε + 1): linear below ε, a log scale above it. Odd, so a colour outside sRGB (a
// negative channel) keeps its order instead of being cut to zero before the colour shift.
const EPS: f64 = 1.0 / 256.0;
/// 16× display white, where the curve ends.
const T_MAX: f64 = 12.000_352_2;

#[inline]
fn axis(x: f64) -> f64 {
    let t = (x.abs() / EPS + 1.0).log2().min(T_MAX);
    if x < 0.0 {
        -t
    } else {
        t
    }
}

/// Quadratic B-spline: the first of three control points and their weights, for `u` in 0..=1
/// over `n` points. Smooth in value and slope, and never outside its control points.
#[inline]
fn spline(u: f64, n: usize) -> (usize, [f64; 3]) {
    let p = u.clamp(0.0, 1.0) * (n - 2) as f64;
    let i = (p as usize).min(n - 3);
    let f = p - i as f64;
    (i, [0.5 * (1.0 - f) * (1.0 - f), 0.5 + f * (1.0 - f), 0.5 * f * f])
}

/// The curve's basis at `|x|`. Control point 0 is always −1 × control point 1: the curve then
/// passes through 0 and runs smoothly into its mirror image for negative values.
#[inline]
fn curve_basis(x: f64) -> (usize, [f64; 3]) {
    spline(axis(x.abs()) / T_MAX, CURVE)
}

fn curve_at(c: &[f64], x: f64) -> f64 {
    let (i, w) = curve_basis(x);
    let v = w[0] * c[i] + w[1] * c[i + 1] + w[2] * c[i + 2];
    if x < 0.0 {
        -v
    } else {
        v
    }
}

/// The curve tabulated: 512 even steps in each octave of `x/ε + 1`, straight lines between.
/// Finding the step takes the number's own exponent bits instead of a logarithm.
#[derive(Clone)]
struct Tone(std::sync::Arc<Vec<f64>>);

const STEP_BITS: u32 = 9;

impl Tone {
    fn of(c: &[f64]) -> Tone {
        let steps = 1usize << STEP_BITS;
        let n = T_MAX.ceil() as usize * steps + 2;
        Tone(std::sync::Arc::new((0..n).map(|i| curve_at(c, (((i / steps) as f64).exp2() * (1.0 + (i % steps) as f64 / steps as f64) - 1.0) * EPS)).collect()))
    }

    /// The curve and its slope at `x`.
    #[inline]
    fn at(&self, x: f64) -> (f64, f64) {
        let v = x.abs() / EPS + 1.0;
        let bits = v.to_bits();
        let i = ((bits >> (52 - STEP_BITS)) - (1023u64 << STEP_BITS)) as usize;
        if i + 2 >= self.0.len() {
            return (1f64.copysign(x) * self.0[self.0.len() - 1], 0.0);
        }
        let rest = 52 - STEP_BITS;
        let f = (bits & ((1u64 << rest) - 1)) as f64 / (1u64 << rest) as f64;
        let rise = self.0[i + 1] - self.0[i];
        // One step spans octave / 2^STEP_BITS.
        let span = f64::from_bits((bits >> 52) << 52) * EPS / (1u64 << STEP_BITS) as f64;
        ((self.0[i] + f * rise).copysign(x), rise / span)
    }
}

/// Where a colour lies in the lattice. Red-ness and blue-ness are squeezed into −1..1, finer
/// near grey and bounded for any input, so no colour can run off the lattice.
#[inline]
fn place(e: [f64; 3]) -> [f64; 3] {
    let l = LUMA[0] * e[0] + LUMA[1] * e[1] + LUMA[2] * e[2];
    let squeeze = |d: f64| 0.5 + 0.5 * d / (0.25 + d.abs());
    [l, squeeze(e[0] - l), squeeze(e[2] - l)]
}

/// The lattice basis at `e`: up to 54 (node, weight) entries. The value on the grey axis at the same
/// lightness is subtracted, so the shift is exactly zero for greys.
#[inline]
fn lattice_basis(e: [f64; 3], mut put: impl FnMut(usize, f64)) {
    let p = place(e);
    let (l, wl) = spline(p[0], LATTICE[0]);
    let (a, wa) = spline(p[1], LATTICE[1]);
    let (b, wb) = spline(p[2], LATTICE[2]);
    let (z, wz) = spline(0.5, LATTICE[1]);
    let at = |l: usize, a: usize, b: usize| (l * LATTICE[1] + a) * LATTICE[2] + b;
    for i in 0..3 {
        for j in 0..3 {
            for k in 0..3 {
                put(at(l + i, a + j, b + k), wl[i] * wa[j] * wb[k]);
                put(at(l + i, z + j, z + k), -wl[i] * wz[j] * wz[k]);
            }
        }
    }
}

/// Make the shift zero on the grey axis at every lightness, by taking each lightness level's
/// grey value from the whole level. [`lattice_basis`] describes the same function.
fn settle_greys(shift: &mut [[f64; 3]]) {
    let (z, w) = spline(0.5, LATTICE[1]);
    for level in shift.chunks_exact_mut(LATTICE[1] * LATTICE[2]) {
        let mut g = [0.0; 3];
        for j in 0..3 {
            for k in 0..3 {
                (0..3).for_each(|c| g[c] += w[j] * w[k] * level[(z + j) * LATTICE[2] + z + k][c]);
            }
        }
        level.iter_mut().for_each(|s| (0..3).for_each(|c| s[c] -= g[c]));
    }
}

/// The look in double precision, for the fit and the lookup tables.
#[derive(Clone)]
struct Model {
    m: [[f64; 3]; 3],
    /// Change of `m` per unit of light above `mid`.
    tilt: [[f64; 3]; 3],
    mid: f64,
    curve: Vec<f64>,
    /// `curve`, tabulated; made again whenever it changes.
    tone: Tone,
    shift: Vec<[f64; 3]>,
}

impl Model {
    fn of(l: &CameraLook) -> Model {
        let mut curve: Vec<f64> = l.curve.iter().map(|v| *v as f64).collect();
        curve.resize(CURVE, 1.0);
        let mut shift: Vec<[f64; 3]> = l.shift.iter().map(|s| s.map(|v| v as f64)).collect();
        shift.resize(NODES, [0.0; 3]);
        settle_greys(&mut shift);
        let wide = |m: &[[f32; 3]; 3]| m.map(|r| r.map(|v| v as f64));
        Model { m: wide(&l.matrix), tilt: wide(&l.matrix_light), mid: l.light as f64, tone: Tone::of(&curve), curve, shift }
    }

    /// How far a photo's light lies from the look's middle; no further than looks are taught.
    fn away(&self, light: f32) -> f64 {
        if light.is_finite() {
            (light as f64 - self.mid).clamp(-2.0, 2.0)
        } else {
            0.0
        }
    }

    /// The same look with the matrix that belongs to this light.
    fn under(&self, light: f32) -> Model {
        let w = self.away(light);
        let mut m = self.clone();
        (0..9).for_each(|i| m.m[i / 3][i % 3] += w * self.tilt[i / 3][i % 3]);
        m
    }

    /// Encoded RGB before the colour shift; `x` already carries the exposure.
    #[inline]
    fn base(&self, x: [f64; 3]) -> [f64; 3] {
        [0, 1, 2].map(|r| self.tone.at(self.m[r][0] * x[0] + self.m[r][1] * x[1] + self.m[r][2] * x[2]).0)
    }

    fn shift_at(&self, e: [f64; 3]) -> [f64; 3] {
        let p = place(e);
        let ((l, wl), (a, wa), (b, wb)) = (spline(p[0], LATTICE[0]), spline(p[1], LATTICE[1]), spline(p[2], LATTICE[2]));
        let mut d = [0.0; 3];
        for i in 0..3 {
            for j in 0..3 {
                let n = ((l + i) * LATTICE[1] + a + j) * LATTICE[2] + b;
                let w = wl[i] * wa[j];
                for (s, wb) in self.shift[n..n + 3].iter().zip(&wb) {
                    for c in 0..3 {
                        d[c] += w * wb * s[c];
                    }
                }
            }
        }
        d
    }

    fn render(&self, x: [f64; 3]) -> [f64; 3] {
        let e = self.base(x);
        let d = self.shift_at(e);
        [0, 1, 2].map(|c| (e[c] + d[c]).clamp(0.0, 1.0))
    }
}

// ── Bringing a photo and its JPEG together ──────────────────────────────────

/// Long edge of the pictures the fit looks at: colour needs no more, and small pictures
/// forgive noise reduction, sharpening and small misalignment.
const EDGE: usize = 256;

fn decode(e: f32) -> f32 {
    if e <= 0.040_45 {
        e / 12.92
    } else {
        ((e + 0.055) / 1.055).powf(2.4)
    }
}

fn encode(x: f32) -> f32 {
    if x <= 0.003_130_8 {
        12.92 * x.max(0.0)
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    }
}

/// Area-average an interleaved RGB picture, its values read through `value`, to `ow`×`oh`
/// (never larger than the input).
fn shrink_of<T: Sync>(rgb: &[T], value: impl Fn(&T) -> f32 + Sync, w: usize, h: usize, ow: usize, oh: usize) -> Vec<f32> {
    let spans = |n_out: usize, n_in: usize| -> Vec<(usize, Vec<f32>)> {
        let r = n_in as f64 / n_out as f64;
        (0..n_out)
            .map(|i| {
                let (a, b) = (i as f64 * r, (i + 1) as f64 * r);
                let first = (a as usize).min(n_in - 1);
                let last = (b.ceil() as usize).clamp(first + 1, n_in);
                let v: Vec<f32> = (first..last).map(|x| ((b.min(x as f64 + 1.0) - a.max(x as f64)).max(1e-6) / r) as f32).collect();
                (first, v)
            })
            .collect()
    };
    let (xs, ys) = (spans(ow, w), spans(oh, h));
    let mut out = vec![0f32; ow * oh * 3];
    out.par_chunks_mut(ow * 3).zip(&ys).for_each(|(row, (y0, wy))| {
        for (dy, vy) in wy.iter().enumerate() {
            let src = &rgb[(y0 + dy) * w * 3..(y0 + dy + 1) * w * 3];
            for (px, (x0, wx)) in row.chunks_exact_mut(3).zip(&xs) {
                for (dx, vx) in wx.iter().enumerate() {
                    for c in 0..3 {
                        px[c] += value(&src[(x0 + dx) * 3 + c]) * vx * vy;
                    }
                }
            }
        }
    });
    out
}

/// Small version of a picture, at most `edge` long.
fn small(rgb: &[f32], w: usize, h: usize, edge: usize) -> (Vec<f32>, usize, usize) {
    small_of(rgb, |v| *v, w, h, edge)
}

/// [`small`] of a picture whose values are read through `value`.
fn small_of<T: Sync>(rgb: &[T], value: impl Fn(&T) -> f32 + Sync, w: usize, h: usize, edge: usize) -> (Vec<f32>, usize, usize) {
    let s = (edge as f64 / w.max(h) as f64).min(1.0);
    let (ow, oh) = (((w as f64 * s).round() as usize).max(1), ((h as f64 * s).round() as usize).max(1));
    (shrink_of(rgb, value, w, h, ow, oh), ow, oh)
}

/// An 8-bit RGB picture made small, at most `edge` long: each pixel the mean of the values it
/// covers, as they are (no light is computed), rounded. A picture that fits comes back as it
/// is. For a camera's full-size JPEG on its way to [`match_photo_rgb8`], which looks at a
/// picture of 512.
pub fn shrink_rgb8(rgb: &[u8], width: usize, height: usize, edge: usize) -> (Vec<u8>, usize, usize) {
    if width.max(height) <= edge || width == 0 || height == 0 || rgb.len() != width * height * 3 {
        return (rgb.to_vec(), width, height);
    }
    let (small, w, h) = small_of(rgb, |v| *v as f32, width, height, edge);
    (small.iter().map(|v| (v + 0.5).clamp(0.0, 255.0) as u8).collect(), w, h)
}

/// An 8-bit picture in Adobe RGB (1998) turned into sRGB in place: Adobe's gamma undone, the
/// primaries changed as light, the sRGB curve put on. What cannot be shown in sRGB is cut off.
pub fn adobe_rgb8_to_srgb(rgb: &mut [u8]) {
    const ADOBE_GAMMA: f32 = 2.199_218_8; // 2 + 51/256
    let light: [f32; 256] = std::array::from_fn(|i| (i as f32 / 255.0).powf(ADOBE_GAMMA));
    let srgb = |c: f32| -> u8 {
        let c = c.clamp(0.0, 1.0);
        let e = if c <= 0.003_130_8 { 12.92 * c } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 };
        (e * 255.0).round() as u8
    };
    rgb.par_chunks_mut(3 * 4096).for_each(|part| {
        for px in part.chunks_exact_mut(3) {
            let (r, g, b) = (light[px[0] as usize], light[px[1] as usize], light[px[2] as usize]);
            px[0] = srgb(1.398_25 * r - 0.398_25 * g);
            px[1] = srgb(g);
            px[2] = srgb(-0.042_93 * g + 1.042_93 * b);
        }
    });
}

/// Where the JPEG's picture lies on the plain decode: the camera corrects distortion and trims
/// the frame, so the two differ by a zoom, a shift and a little barrel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Warp {
    /// 1 = the JPEG shows the whole frame; more = it is trimmed.
    pub zoom: f64,
    pub dx: f64,
    pub dy: f64,
    pub barrel: f64,
}

/// A photo ready for the fit or for scoring: decode and JPEG on one small grid.
pub struct Matched {
    pub width: usize,
    pub height: usize,
    /// Scene-linear.
    pub linear: Vec<f32>,
    /// sRGB-encoded, `NaN` where the JPEG does not reach.
    pub jpeg: Vec<f32>,
    pub warp: Warp,
    /// The photo's [`light`]; the caller sets it, `NaN` until then.
    pub light: f32,
    /// How well the two agree in detail, −1..1. Below ~0.5 they are not the same picture.
    pub agreement: f64,
}

/// `v` minus its box blur of radius `r`, divided by the local contrast: detail alone, so tone
/// and local tone mapping do not steer the alignment.
fn detail(v: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let blur = |v: &[f32]| -> Vec<f32> {
        let mut t = vec![0f32; w * h];
        for y in 0..h {
            for x in 0..w {
                let (a, b) = (x.saturating_sub(r), (x + r + 1).min(w));
                t[y * w + x] = v[y * w + a..y * w + b].iter().sum::<f32>() / (b - a) as f32;
            }
        }
        let mut o = vec![0f32; w * h];
        for y in 0..h {
            let (a, b) = (y.saturating_sub(r), (y + r + 1).min(h));
            for x in 0..w {
                o[y * w + x] = (a..b).map(|j| t[j * w + x]).sum::<f32>() / (b - a) as f32;
            }
        }
        o
    };
    let m = blur(v);
    let d: Vec<f32> = v.iter().zip(&m).map(|(a, b)| a - b).collect();
    let e = blur(&d.iter().map(|x| x * x).collect::<Vec<_>>());
    d.iter().zip(&e).map(|(d, e)| d / (e.sqrt() + 0.01)).collect()
}

fn luma_of(rgb: &[f32], f: impl Fn(f32) -> f32) -> Vec<f32> {
    rgb.chunks_exact(3).map(|p| f(0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2])).collect()
}

/// Bilinear sample of one channel of an interleaved picture; `None` outside it.
fn sample(v: &[f32], w: usize, h: usize, ch: usize, c: usize, x: f64, y: f64) -> Option<f32> {
    if !(x >= -0.5 && y >= -0.5 && x <= w as f64 - 0.5 && y <= h as f64 - 0.5) {
        return None;
    }
    let (x, y) = (x.clamp(0.0, (w - 1) as f64), y.clamp(0.0, (h - 1) as f64));
    let (x0, y0) = ((x as usize).min(w.saturating_sub(2)), (y as usize).min(h.saturating_sub(2)));
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (fx, fy) = ((x - x0 as f64) as f32, (y - y0 as f64) as f32);
    let g = |x: usize, y: usize| v[(y * w + x) * ch + c];
    Some((g(x0, y0) * (1.0 - fx) + g(x1, y0) * fx) * (1.0 - fy) + (g(x0, y1) * (1.0 - fx) + g(x1, y1) * fx) * fy)
}

impl Warp {
    /// The JPEG pixel that shows decode pixel `(x, y)`. Pixels are square in both, so one
    /// zoom covers a JPEG of another shape: it is a crop.
    #[inline]
    fn jpeg_pixel(&self, x: f64, y: f64, from: (usize, usize), to: (usize, usize)) -> (f64, f64) {
        self.jpeg_pixel_at(self.across(x, from), self.down(y, from), to)
    }

    /// Column `x` of the decode, from the JPEG's centre in half long edges.
    #[inline]
    fn across(&self, x: f64, from: (usize, usize)) -> f64 {
        (x + 0.5 - 0.5 * from.0 as f64) / (0.5 * from.0.max(from.1) as f64) - self.dx
    }

    /// Row `y`, likewise.
    #[inline]
    fn down(&self, y: f64, from: (usize, usize)) -> f64 {
        (y + 0.5 - 0.5 * from.1 as f64) / (0.5 * from.0.max(from.1) as f64) - self.dy
    }

    /// [`jpeg_pixel`](Self::jpeg_pixel) of a point given by [`across`](Self::across) and
    /// [`down`](Self::down).
    #[inline]
    fn jpeg_pixel_at(&self, u: f64, v: f64, to: (usize, usize)) -> (f64, f64) {
        let k = self.zoom * (1.0 + self.barrel * (u * u + v * v)) * 0.5 * to.0.max(to.1) as f64;
        (u * k + 0.5 * to.0 as f64 - 0.5, v * k + 0.5 * to.1 as f64 - 0.5)
    }
}

fn align(a: &[f32], from: (usize, usize), b: &[f32], to: (usize, usize)) -> (Warp, f64) {
    // Mean product of the two detail pictures over the overlap, normalized; a warp that
    // leaves little overlap cannot win.
    // Row by row, the rows' sums added in their order: the same answer on any number of threads.
    let score = |p: &Warp, step: usize| -> f64 {
        let rows: Vec<usize> = (step / 2..from.1).step_by(step).collect();
        // Where each column lies is the same in every row.
        let columns: Vec<(usize, f64)> = (step / 2..from.0).step_by(step).map(|x| (x, p.across(x as f64, from))).collect();
        let across = columns.len();
        let sums: Vec<([f64; 3], usize)> = rows
            .par_iter()
            .map(|&y| {
                let (mut ab, mut aa, mut bb, mut n) = (0f64, 0f64, 0f64, 0usize);
                let v = p.down(y as f64, from);
                for &(x, u) in &columns {
                    let (jx, jy) = p.jpeg_pixel_at(u, v, to);
                    if let Some(v) = sample(b, to.0, to.1, 1, 0, jx, jy) {
                        let (s, v) = (a[y * from.0 + x] as f64, v as f64);
                        ab += s * v;
                        aa += s * s;
                        bb += v * v;
                        n += 1;
                    }
                }
                ([ab, aa, bb], n)
            })
            .collect();
        let (mut ab, mut aa, mut bb, mut n) = (0f64, 1e-9, 1e-9, 0usize);
        for (row, seen) in &sums {
            ab += row[0];
            aa += row[1];
            bb += row[2];
            n += seen;
        }
        if n * 2 < rows.len() * across {
            return -1.0;
        }
        ab / (aa * bb).sqrt()
    };
    // The zoom that makes the JPEG cover its own share of the frame when nothing was trimmed.
    // A JPEG of another shape keeps either the frame's width or its height.
    let (ra, rb) = (from.0 as f64 / from.1 as f64, to.0 as f64 / to.1 as f64);
    let fit = (from.0.max(from.1) as f64 / to.0.max(to.1) as f64) * (to.0 as f64 / from.0 as f64).min(to.1 as f64 / from.1 as f64);
    let fill = (from.0.max(from.1) as f64 / to.0.max(to.1) as f64) * (to.0 as f64 / from.0 as f64).max(to.1 as f64 / from.1 as f64);
    let mut starts = vec![fill];
    if (ra / rb - 1.0).abs() > 0.02 {
        starts.push(fit);
    }
    let mut best = (Warp { zoom: fill, dx: 0.0, dy: 0.0, barrel: 0.0 }, -2.0);
    for z in starts {
        for i in -4..=12 {
            let p = Warp { zoom: z * (1.0 + 0.01 * i as f64), dx: 0.0, dy: 0.0, barrel: 0.0 };
            let s = score(&p, 2);
            if s > best.1 {
                best = (p, s);
            }
        }
    }
    let mut step = [0.008, 0.008, 0.008, 0.01];
    for round in 0..7 {
        let grid = if round < 3 { 2 } else { 1 };
        best.1 = score(&best.0, grid);
        for _ in 0..8 {
            let mut moved = false;
            for i in 0..4 {
                for d in [step[i], -step[i]] {
                    let mut p = best.0;
                    match i {
                        0 => p.zoom *= 1.0 + d,
                        1 => p.dx += d,
                        2 => p.dy += d,
                        // The zoom that keeps the half-way ring in place: barrel and zoom
                        // are otherwise one valley that this search crawls along.
                        _ => {
                            p.barrel += d;
                            p.zoom *= 1.0 - 0.5 * d;
                        }
                    }
                    if p.barrel.abs() > 0.25 {
                        continue;
                    }
                    let s = score(&p, grid);
                    if s > best.1 {
                        best = (p, s);
                        moved = true;
                    }
                }
            }
            if !moved {
                break;
            }
        }
        step = step.map(|s| s * 0.5);
    }
    best
}

/// Bring a photo and its camera JPEG onto one small grid. Both must be in the same
/// orientation (the sensor's); the JPEG may be of another size, crop or lens correction.
pub fn match_photo(linear: &Linear, jpeg: &Display) -> Result<Matched, String> {
    match_photo_at(linear, jpeg, EDGE)
}

/// [`match_photo`] with the JPEG as its decoder gives it, 8 bits a channel: the same answer as
/// for those values divided by 255, without the two full-size pictures in between.
pub fn match_photo_rgb8(linear: &Linear, width: usize, height: usize, jpeg: &[u8]) -> Result<Matched, String> {
    let light: [f32; 256] = std::array::from_fn(|i| decode(i as f32 / 255.0));
    matched(linear, (width, height, jpeg.len()), EDGE, |edge| small_of(jpeg, |v| light[*v as usize], width, height, edge))
}

/// [`match_photo`] on a grid of another size, for pictures to look at.
pub fn match_photo_at(linear: &Linear, jpeg: &Display, edge: usize) -> Result<Matched, String> {
    // Averaged as light, like the picture it is compared with.
    let light = |e: &f32| if e.is_finite() { decode(e.clamp(0.0, 1.0)) } else { 0.0 };
    matched(linear, (jpeg.width, jpeg.height, jpeg.rgb.len()), edge, |edge| small_of(&jpeg.rgb, light, jpeg.width, jpeg.height, edge))
}

/// [`match_photo_at`], `fine(edge)` giving the JPEG of size `jpeg` as light, at most `edge` long.
fn matched(linear: &Linear, jpeg: (usize, usize, usize), edge: usize, fine: impl FnOnce(usize) -> (Vec<f32>, usize, usize)) -> Result<Matched, String> {
    for (what, w, h, n) in [("picture", linear.width, linear.height, linear.rgb.len()), ("JPEG", jpeg.0, jpeg.1, jpeg.2)] {
        if w < 32 || h < 32 || n != w * h * 3 {
            return Err(format!("unusable {what} ({w}x{h}, {n} values)"));
        }
    }
    let clean = |x: &f32| if x.is_finite() { *x } else { 0.0 };
    let (lin, w, h) = small_of(&linear.rgb, clean, linear.width, linear.height, edge.max(32));
    let (fine, fw, fh) = fine(2 * edge.max(32));
    let (jpg, jw, jh) = small(&fine, fw, fh, edge.max(32));
    let r = (w.max(h) / 24).max(2);
    // The decode's exposure is unknown, so lift its median to a mid grey before the log-like
    // encoding that detail is measured in.
    let mut l = luma_of(&lin, |x| x.max(0.0));
    let mut sorted = l.clone();
    sorted.sort_by(f32::total_cmp);
    let mid = sorted[sorted.len() / 2].max(1e-6);
    l.iter_mut().for_each(|x| *x = encode((*x * 0.18 / mid).min(4.0)));
    let a = detail(&l, w, h, r);
    let b = detail(&luma_of(&jpg, encode), jw, jh, r);
    let (warp, agreement) = align(&a, (w, h), &b, (jw, jh));
    let mut out = vec![f32::NAN; w * h * 3];
    out.par_chunks_mut(w * 3).enumerate().for_each(|(y, out)| {
        for x in 0..w {
            // Four points of the twice finer picture: as sharp as the decode beside it, where
            // one point of the small one would be softer.
            let mut sum = [0f32; 3];
            let mut n = 0;
            for (sx, sy) in [(-0.25, -0.25), (0.25, -0.25), (-0.25, 0.25), (0.25, 0.25)] {
                let (jx, jy) = warp.jpeg_pixel(x as f64 + sx, y as f64 + sy, (w, h), (fw, fh));
                for c in 0..3 {
                    if let Some(v) = sample(&fine, fw, fh, 3, c, jx, jy) {
                        sum[c] += v;
                        n += 1;
                    }
                }
            }
            if n == 12 {
                (0..3).for_each(|c| out[x * 3 + c] = encode(sum[c] / 4.0));
            }
        }
    });
    Ok(Matched { width: w, height: h, linear: lin, jpeg: out, warp, light: f32::NAN, agreement })
}

// ── The fit ─────────────────────────────────────────────────────────────────

/// How hard the parts are held to the prior, in units of one photo's evidence (a photo's
/// samples weigh 1 in total). Chosen by leaving whole scenes out, see `examples/colour_score.rs`.
#[derive(Clone, Debug, PartialEq)]
pub struct FitOptions {
    pub matrix: f64,
    pub matrix_light: f64,
    pub curve: f64,
    /// Smoothness of the curve's difference from the prior.
    pub curve_smooth: f64,
    pub shift: f64,
    pub shift_smooth: f64,
}

impl Default for FitOptions {
    fn default() -> Self {
        FitOptions { matrix: 0.003, matrix_light: 0.002, curve: 0.0003, curve_smooth: 0.005, shift: 0.00015, shift_smooth: 0.0005 }
    }
}

/// What the fit made of one photo.
#[derive(Clone, Debug, PartialEq)]
pub struct PhotoFit {
    /// Stops this photo lies from the look's baseline.
    pub ev: f32,
    /// 0 = left out, 1 = fully believed.
    pub weight: f32,
    /// Mean absolute difference to the camera JPEG after the fit, 0..1 encoded units.
    pub error: f32,
    /// The JPEG has no colour: a monochrome style. It teaches the curve only.
    pub monochrome: bool,
    /// Decode and JPEG could not be aligned, so the photo was left out.
    pub misaligned: bool,
}

/// One pixel pair with its weight.
#[derive(Clone, Copy)]
struct Sample {
    x: [f64; 3],
    y: [f64; 3],
    /// Squared distance from the picture's centre, 1 = the middle of the long edge.
    r2: f64,
    w: f64,
}

/// What belongs to one photo: exposure, light fall-off (stops at r² = 1 and at r⁴ = 1), and
/// white balance (stops of red and blue against green).
#[derive(Clone, Copy, Default)]
struct Own {
    ev: f64,
    fall: [f64; 2],
    wb: [f64; 2],
}

impl Own {
    #[inline]
    fn light(&self, s: &Sample) -> [f64; 3] {
        let g = self.ev + self.fall[0] * s.r2 + self.fall[1] * s.r2 * s.r2;
        [s.x[0] * (g + self.wb[0]).exp2(), s.x[1] * g.exp2(), s.x[2] * (g + self.wb[1]).exp2()]
    }
}

/// Smallest agreement in detail at which a JPEG is taken to show the same picture.
const MIN_AGREEMENT: f64 = 0.4;

/// Pixel pairs taken from one photo.
const SAMPLES: usize = 3000;

fn samples_of(m: &Matched) -> Vec<Sample> {
    let (w, h) = (m.width, m.height);
    let luma = luma_of(&m.jpeg, |x| x);
    let half = 0.5 * w.max(h) as f64;
    let mut out = Vec::new();
    let mut bins = Vec::new();
    let mut count = vec![0u32; 12 * 12 * 12];
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let i = y * w + x;
            let j = &m.jpeg[i * 3..i * 3 + 3];
            let around = [luma[i - 1], luma[i + 1], luma[i - w], luma[i + w]];
            if j.iter().any(|v| v.is_nan()) || around.iter().any(|v| v.is_nan()) {
                continue;
            }
            // Edges carry misalignment, sharpening and halos: count flat areas most.
            let slope = around.iter().map(|v| (v - luma[i]).abs()).fold(0.0, f32::max) as f64 / 0.03;
            let px = &m.linear[i * 3..i * 3 + 3];
            let (dx, dy) = ((x as f64 + 0.5) / half - w as f64 * 0.5 / half, (y as f64 + 0.5) / half - h as f64 * 0.5 / half);
            let y = [j[0] as f64, j[1] as f64, j[2] as f64];
            let b = y.iter().fold(0, |b, v| b * 12 + ((v * 12.0) as usize).min(11));
            count[b] += 1;
            bins.push(b);
            out.push(Sample { x: [px[0] as f64, px[1] as f64, px[2] as f64], y, r2: dx * dx + dy * dy, w: 1.0 / (1.0 + slope * slope) });
        }
    }
    // Enough is enough: a stride that shares no factor with the row length spreads the choice.
    let mut step = (out.len() / SAMPLES).max(1);
    while step > 1 && w % step == 0 {
        step += 1;
    }
    let mut out: Vec<Sample> = out.into_iter().step_by(step).collect();
    let bins: Vec<usize> = bins.into_iter().step_by(step).collect();
    // A grey wall must not outvote a small red flower: weight falls with the square root of
    // how common a colour is in the picture.
    for (s, b) in out.iter_mut().zip(&bins) {
        s.w /= (count[*b] as f64).sqrt();
    }
    let total: f64 = out.iter().map(|s| s.w).sum();
    out.iter_mut().for_each(|s| s.w /= total.max(1e-12));
    out
}

/// Is this JPEG without colour, though the scene had some?
fn is_monochrome(s: &[Sample]) -> bool {
    let chroma = |v: &[f64; 3]| v[0].max(v[1]).max(v[2]) - v[0].min(v[1]).min(v[2]);
    let jpeg: f64 = s.iter().map(|s| s.w * chroma(&s.y)).sum();
    // Against the brightest channel, so that the unknown exposure does not matter.
    let scene: f64 = s.iter().map(|s| s.w * (chroma(&s.x) / s.x[0].max(s.x[1]).max(s.x[2]).max(1e-6)).min(1.0)).sum();
    jpeg < 0.012 && scene > 0.12
}

/// Difference to the JPEG; none where both are at the same end of the range.
#[inline]
fn miss(p: f64, y: f64) -> f64 {
    if (y >= 0.996 && p > y) || (y <= 0.004 && p < y) {
        0.0
    } else {
        p - y
    }
}

/// Cauchy weight: full for a small error, fading for local tone mapping and edges.
#[inline]
fn trust(e: f64, scale: f64) -> f64 {
    1.0 / (1.0 + (e / scale) * (e / scale))
}

/// `Σ a[k]·b[k]`, in four sums that are added at the end: the same on every machine and any
/// number of threads, and several times as fast as one sum.
#[inline]
fn dot(a: &[f64], b: &[f64]) -> f64 {
    let mut s = [0f64; 4];
    let (a4, b4) = (a.chunks_exact(4), b.chunks_exact(4));
    let (ra, rb) = (a4.remainder(), b4.remainder());
    for (a, b) in a4.zip(b4) {
        for i in 0..4 {
            s[i] += a[i] * b[i];
        }
    }
    let mut rest = 0.0;
    for (a, b) in ra.iter().zip(rb) {
        rest += a * b;
    }
    (s[0] + s[1]) + (s[2] + s[3]) + rest
}

/// Solve A·x = b for each column of `b` (A symmetric positive definite, row-major, its lower
/// half given). The factor is zero wherever a row of A starts with zeros, so those are skipped:
/// the lattice's systems are two thirds empty that way.
fn solve<const K: usize>(a: &mut [f64], n: usize, b: &mut [[f64; K]]) -> bool {
    // Where each row begins.
    let first: Vec<usize> = (0..n).map(|i| a[i * n..i * n + i].iter().position(|v| *v != 0.0).unwrap_or(i)).collect();
    for i in 0..n {
        let (done, rest) = a.split_at_mut(i * n);
        let row = &mut rest[..n];
        for j in first[i]..i {
            let from = first[i].max(first[j]);
            let pivot = &done[j * n..j * n + j + 1];
            row[j] = (row[j] - dot(&row[from..j], &pivot[from..j])) / pivot[j];
        }
        let d = row[i] - dot(&row[first[i]..i], &row[first[i]..i]);
        if !(d > 1e-14) {
            return false;
        }
        row[i] = d.sqrt();
    }
    for i in 0..n {
        for k in first[i]..i {
            let l = a[i * n + k];
            for c in 0..K {
                b[i][c] -= l * b[k][c];
            }
        }
        (0..K).for_each(|c| b[i][c] /= a[i * n + i]);
    }
    for i in (0..n).rev() {
        (0..K).for_each(|c| b[i][c] /= a[i * n + i]);
        let x = b[i];
        for k in first[i]..i {
            let l = a[i * n + k];
            for c in 0..K {
                b[k][c] -= l * x[c];
            }
        }
    }
    true
}

/// Weighted median of `(value, weight)`.
fn median(mut v: Vec<(f64, f64)>) -> f64 {
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    let half = 0.5 * v.iter().map(|p| p.1).sum::<f64>();
    let mut sum = 0.0;
    for (x, w) in &v {
        sum += w;
        if sum >= half {
            return *x;
        }
    }
    v.last().map_or(0.0, |p| p.0)
}

fn mean_error(model: &Model, own: &Own, s: &[Sample]) -> f64 {
    s.iter()
        .map(|s| {
            let p = model.render(own.light(s));
            s.w * (0..3).map(|c| miss(p[c], s.y[c]).abs()).sum::<f64>() / 3.0
        })
        .sum()
}

/// Typical error of the look on these samples: the scale of the robust weights.
fn spread(model: &Model, own: &Own, s: &[Sample]) -> f64 {
    let e = s.iter().map(|s| {
        let p = model.render(own.light(s));
        ((0..3).map(|c| miss(p[c], s.y[c]).abs()).fold(0.0, f64::max), s.w)
    });
    (1.5 * median(e.collect())).clamp(1.5 / 255.0, 0.08)
}

/// The exposure alone, coarse to fine: robust to any starting point.
fn find_ev(model: &Model, s: &[Sample], mono: bool, few: usize) -> f64 {
    let few: Vec<&Sample> = s.iter().step_by((s.len() / few).max(1)).collect();
    let err = |ev: f64| -> f64 {
        let own = Own { ev, ..Own::default() };
        few.iter()
            .map(|s| {
                let p = model.render(own.light(s));
                let l = |v: &[f64; 3]| LUMA[0] * v[0] + LUMA[1] * v[1] + LUMA[2] * v[2];
                let e = if mono { (l(&p) - l(&s.y)).abs() } else { (0..3).map(|c| miss(p[c], s.y[c]).abs()).sum::<f64>() / 3.0 };
                s.w * e
            })
            .sum()
    };
    let mut best = (0.0, f64::MAX);
    for i in -16..=24 {
        let ev = i as f64 * 0.25;
        let e = err(ev);
        if e < best.1 {
            best = (ev, e);
        }
    }
    let mut step = 0.125;
    while step > 0.002 {
        for d in [-step, step] {
            let e = err(best.0 + d);
            if e < best.1 {
                best = (best.0 + d, e);
            }
        }
        step *= 0.5;
    }
    best.0
}

/// One Gauss–Newton step on what belongs to the photo, the look held fixed.
fn refine_own(model: &Model, own: &mut Own, s: &[Sample], scale: f64, mono: bool) {
    const N: usize = 5;
    // Stops a photo may plausibly differ by: held loosely for fall-off, tightly for colour.
    let hold = [1e-9, 2e-4, 2e-4, 2e-2, 2e-2];
    let mut a = vec![0f64; N * N];
    let mut b = vec![[0f64; 1]; N];
    let now = [own.ev, own.fall[0], own.fall[1], own.wb[0], own.wb[1]];
    let ln2 = std::f64::consts::LN_2;
    for s in s {
        let x = own.light(s);
        let lin = [0, 1, 2].map(|r| model.m[r][0] * x[0] + model.m[r][1] * x[1] + model.m[r][2] * x[2]);
        let p = model.render(x);
        let g = [1.0, s.r2, s.r2 * s.r2];
        for c in 0..3 {
            let e = miss(p[c], s.y[c]);
            let slope = model.tone.at(lin[c]).1 * ln2;
            let mut j = [0.0; N];
            for k in 0..3 {
                j[k] = slope * lin[c] * g[k];
            }
            if !mono {
                j[3] = slope * model.m[c][0] * x[0];
                j[4] = slope * model.m[c][2] * x[2];
            }
            let w = s.w * trust(e, scale);
            for i in 0..N {
                for k in 0..=i {
                    a[i * N + k] += w * j[i] * j[k];
                }
                b[i][0] -= w * j[i] * e;
            }
        }
    }
    for i in 0..N {
        a[i * N + i] += hold[i];
        b[i][0] -= hold[i] * if i == 0 { 0.0 } else { now[i] };
    }
    if solve(&mut a, N, &mut b) && b.iter().all(|v| v[0].is_finite()) {
        let d: Vec<f64> = b.iter().map(|v| v[0].clamp(-0.5, 0.5)).collect();
        own.ev += d[0];
        own.fall = [(own.fall[0] + d[1]).clamp(-1.5, 1.5), (own.fall[1] + d[2]).clamp(-1.5, 1.5)];
        own.wb = [(own.wb[0] + d[3]).clamp(-0.3, 0.3), (own.wb[1] + d[4]).clamp(-0.3, 0.3)];
    }
}

struct Photo {
    s: Vec<Sample>,
    own: Own,
    mono: bool,
    weight: f64,
    scale: f64,
    light: f32,
}

/// Unknowns of the tone step: six matrix entries, how six change with the light, then curve
/// points 1…
const TONE: usize = 12 + CURVE - 1;
const OFF: [(usize, usize); 6] = [(0, 1), (0, 2), (1, 0), (1, 2), (2, 0), (2, 1)];

/// One Gauss–Newton step on matrix and curve, everything else held.
fn step_tone(model: &mut Model, prior: &Model, photos: &[Photo], o: &FitOptions) {
    let parts: Vec<(Vec<f64>, Vec<[f64; 1]>)> = photos
        .par_iter()
        .map(|ph| {
            let mut a = vec![0f64; TONE * TONE];
            let mut b = vec![[0f64; 1]; TONE];
            if ph.weight <= 0.0 {
                return (a, b);
            }
            let away = model.away(ph.light);
            let model = &model.under(ph.light);
            for s in &ph.s {
                let x = ph.own.light(s);
                let lin = [0, 1, 2].map(|r| model.m[r][0] * x[0] + model.m[r][1] * x[1] + model.m[r][2] * x[2]);
                let p = model.render(x);
                let grey = LUMA[0] * s.y[0] + LUMA[1] * s.y[1] + LUMA[2] * s.y[2];
                for r in 0..3 {
                    // A monochrome JPEG says what a grey of this lightness looks like: only its
                    // own greys can teach the curve.
                    let mut w = s.w * ph.weight;
                    if ph.mono {
                        let hi = lin[0].max(lin[1]).max(lin[2]);
                        let lo = lin[0].min(lin[1]).min(lin[2]);
                        if hi - lo > 0.1 * hi.max(1e-6) {
                            continue;
                        }
                        w *= 0.3;
                    }
                    let e = miss(p[r], if ph.mono { grey } else { s.y[r] });
                    let w = w * trust(e, ph.scale);
                    let (i, bw) = curve_basis(lin[r]);
                    let sign = if lin[r] < 0.0 { -1.0 } else { 1.0 };
                    let mut idx = [(0usize, 0f64); 7];
                    let slope = model.tone.at(lin[r]).1;
                    let mut n = 0;
                    if !ph.mono {
                        for (k, (row, col)) in OFF.iter().enumerate() {
                            if *row == r {
                                idx[n] = (k, slope * (x[*col] - x[r]));
                                idx[n + 1] = (6 + k, away * slope * (x[*col] - x[r]));
                                n += 2;
                            }
                        }
                    }
                    let mut c = [bw[0], bw[1], bw[2]];
                    if i == 0 {
                        c[1] -= c[0];
                        c[0] = 0.0;
                    }
                    for k in 0..3 {
                        if i + k > 0 {
                            idx[n] = (12 + i + k - 1, sign * c[k]);
                            n += 1;
                        }
                    }
                    for (p, jp) in &idx[..n] {
                        for (q, jq) in &idx[..n] {
                            if q <= p {
                                a[p * TONE + q] += w * jp * jq;
                            }
                        }
                        b[*p][0] -= w * jp * e;
                    }
                }
            }
            (a, b)
        })
        .collect();
    let mut a = vec![0f64; TONE * TONE];
    let mut b = vec![[0f64; 1]; TONE];
    for (pa, pb) in &parts {
        a.iter_mut().zip(pa).for_each(|(a, p)| *a += p);
        b.iter_mut().zip(pb).for_each(|(b, p)| b[0] += p[0]);
    }
    for (k, (r, c)) in OFF.iter().enumerate() {
        a[k * TONE + k] += o.matrix;
        b[k][0] -= o.matrix * (model.m[*r][*c] - prior.m[*r][*c]);
        a[(6 + k) * TONE + 6 + k] += o.matrix_light;
        b[6 + k][0] -= o.matrix_light * (model.tilt[*r][*c] - prior.tilt[*r][*c]);
    }
    let gap: Vec<f64> = (0..CURVE).map(|i| model.curve[i] - prior.curve[i]).collect();
    for i in 1..CURVE {
        let k = 12 + i - 1;
        a[k * TONE + k] += o.curve;
        b[k][0] -= o.curve * gap[i];
    }
    for i in 2..CURVE - 1 {
        let (t, v) = ([i - 1, i, i + 1], [1.0, -2.0, 1.0]);
        let bend = gap[i - 1] - 2.0 * gap[i] + gap[i + 1];
        for p in 0..3 {
            for q in 0..=p {
                a[(11 + t[p]) * TONE + 11 + t[q]] += o.curve_smooth * v[p] * v[q];
            }
            b[11 + t[p]][0] -= o.curve_smooth * v[p] * bend;
        }
    }
    if !solve(&mut a, TONE, &mut b) || b.iter().any(|v| !v[0].is_finite()) {
        return;
    }
    for (k, (r, c)) in OFF.iter().enumerate() {
        let d = b[k][0].clamp(-0.2, 0.2);
        model.m[*r][*c] += d;
        model.m[*r][*r] -= d;
        let d = b[6 + k][0].clamp(-0.2, 0.2);
        model.tilt[*r][*c] += d;
        model.tilt[*r][*r] -= d;
    }
    for i in 1..CURVE {
        model.curve[i] += b[11 + i][0].clamp(-0.2, 0.2);
    }
    rising(&mut model.curve);
    model.tone = Tone::of(&model.curve);
}

/// Make the control points never fall (which makes the curve never fall), by the nearest
/// such sequence: pool neighbours that are out of order to their mean.
fn rising(c: &mut [f64]) {
    let mut runs: Vec<(f64, usize)> = Vec::new();
    for v in &c[1..] {
        runs.push((v.clamp(0.0, 1.05), 1));
        while runs.len() > 1 && runs[runs.len() - 2].0 > runs[runs.len() - 1].0 {
            let (b, a) = (runs.pop().unwrap(), runs.pop().unwrap());
            runs.push(((a.0 * a.1 as f64 + b.0 * b.1 as f64) / (a.1 + b.1) as f64, a.1 + b.1));
        }
    }
    let mut i = 1;
    for (v, n) in runs {
        c[i..i + n].fill(v);
        i += n;
    }
    c[0] = -c[1];
}

/// Solve for the colour shift that the matrix and curve leave over.
fn step_shift(model: &mut Model, prior: &Model, photos: &[Photo], o: &FitOptions) {
    let parts: Vec<(Vec<f64>, Vec<[f64; 3]>)> = photos
        .par_iter()
        .map(|ph| {
            if ph.weight <= 0.0 || ph.mono {
                return (Vec::new(), Vec::new());
            }
            let model = &model.under(ph.light);
            // A photo fitted alone has the threads to itself: its samples are summed in a
            // fixed number of parts, added in their order.
            let parts = if photos.len() == 1 { 4 } else { 1 };
            let sums: Vec<(Vec<f64>, Vec<[f64; 3]>)> = ph.s.par_chunks(ph.s.len().div_ceil(parts).max(1)).map(|some| {
            let mut a = vec![0f64; NODES * NODES];
            let mut b = vec![[0f64; 3]; NODES];
            let mut row = vec![0f64; NODES];
            let mut used: Vec<usize> = Vec::with_capacity(54);
            for s in some {
                let e = model.base(ph.own.light(s));
                let d = model.shift_at(e);
                let err = [0, 1, 2].map(|c| miss((e[c] + d[c]).clamp(0.0, 1.0), s.y[c]));
                let w = s.w * ph.weight * trust(err[0].abs().max(err[1].abs()).max(err[2].abs()), ph.scale);
                used.clear();
                lattice_basis(e, |n, v| {
                    if row[n] == 0.0 && !used.contains(&n) {
                        used.push(n);
                    }
                    row[n] += v;
                });
                // Where the camera clipped and the look agrees, ask for no change.
                let want = [0, 1, 2].map(|c| d[c] - err[c]);
                used.sort_unstable();
                for (at, &i) in used.iter().enumerate() {
                    for &j in &used[..=at] {
                        a[i * NODES + j] += w * row[i] * row[j];
                    }
                    for c in 0..3 {
                        b[i][c] += w * row[i] * want[c];
                    }
                }
                used.iter().for_each(|&i| row[i] = 0.0);
            }
            (a, b)
            }).collect();
            let mut sums = sums.into_iter();
            let (mut a, mut b) = sums.next().unwrap_or_else(|| (vec![0f64; NODES * NODES], vec![[0f64; 3]; NODES]));
            for (pa, pb) in sums {
                a.iter_mut().zip(&pa).for_each(|(a, p)| *a += p);
                b.iter_mut().zip(&pb).for_each(|(b, p)| (0..3).for_each(|c| b[c] += p[c]));
            }
            (a, b)
        })
        .collect();
    let mut a = vec![0f64; NODES * NODES];
    let mut b = vec![[0f64; 3]; NODES];
    for (pa, pb) in &parts {
        a.iter_mut().zip(pa).for_each(|(a, p)| *a += p);
        b.iter_mut().zip(pb).for_each(|(b, p)| (0..3).for_each(|c| b[c] += p[c]));
    }
    // Solve for the difference from the prior: move the prior to the right-hand side.
    for i in 0..NODES {
        for j in 0..NODES {
            let v = if j <= i { a[i * NODES + j] } else { a[j * NODES + i] };
            if v != 0.0 {
                (0..3).for_each(|c| b[i][c] -= v * prior.shift[j][c]);
            }
        }
    }
    for i in 0..NODES {
        a[i * NODES + i] += o.shift;
    }
    let stride = [LATTICE[1] * LATTICE[2], LATTICE[2], 1];
    for l in 0..LATTICE[0] {
        for r in 0..LATTICE[1] {
            for bl in 0..LATTICE[2] {
                let at = [l, r, bl];
                let n = l * stride[0] + r * stride[1] + bl;
                for ax in 0..3 {
                    if at[ax] == 0 || at[ax] + 1 == LATTICE[ax] {
                        continue;
                    }
                    let (t, v) = ([n - stride[ax], n, n + stride[ax]], [1.0, -2.0, 1.0]);
                    for p in 0..3 {
                        for q in 0..=p {
                            a[t[p] * NODES + t[q]] += o.shift_smooth * v[p] * v[q];
                        }
                    }
                }
            }
        }
    }
    if solve(&mut a, NODES, &mut b) && b.iter().flatten().all(|v| v.is_finite()) {
        for (n, d) in b.iter().enumerate() {
            model.shift[n] = [0, 1, 2].map(|c| (prior.shift[n][c] + d[c]).clamp(-0.5, 0.5));
        }
        settle_greys(&mut model.shift);
    }
}

/// Shrink the colour shift until more light never makes any colour darker.
fn keep_tone_rising(model: &mut Model) {
    let mut rays: Vec<[f64; 3]> = Vec::new();
    for hue in 0..24 {
        let h = hue as f64 / 4.0;
        let full = [(h - 3.0).abs() - 1.0, 2.0 - (h - 2.0).abs(), 2.0 - (h - 4.0).abs()].map(|v| v.clamp(0.0, 1.0));
        for sat in [0.1, 0.3, 0.6, 0.9, 1.0, 1.15] {
            rays.push(full.map(|v| 1.0 - sat * (1.0 - v)));
        }
    }
    let falls = |m: &Model| -> bool {
        rays.par_iter().any(|r| {
            let mut last = -1.0;
            for i in 0..=112 {
                let k = (-10.0 + i as f64 * 0.125).exp2();
                let p = m.render(r.map(|v| v * k));
                let l = LUMA[0] * p[0] + LUMA[1] * p[1] + LUMA[2] * p[2];
                if l < last - 1e-3 {
                    return true;
                }
                last = l;
            }
            false
        })
    };
    let full = model.shift.clone();
    let mut keep = 1.0f64;
    while falls(model) && keep > 0.05 {
        keep -= 0.1;
        let k = keep.max(0.0);
        model.shift.iter_mut().zip(&full).for_each(|(s, f)| *s = f.map(|v| v * k));
    }
}

/// Learn how a camera renders from matched photos (see [`match_photo`]). `prior` fills in what
/// they do not show. The answer never depends on the thread count.
///
/// Photos in another picture style than most are outliers and lose their weight; a caller
/// that knows the styles gets one look per style by fitting each group on its own.
pub fn fit(photos: &[Matched], prior: &CameraLook, o: &FitOptions) -> (CameraLook, Vec<PhotoFit>) {
    let before = Model::of(prior);
    let mut model = before.clone();
    let mut set: Vec<Photo> = photos
        .par_iter()
        .map(|m| {
            let s = samples_of(m);
            let usable = m.agreement >= MIN_AGREEMENT && s.len() >= 400;
            let mono = is_monochrome(&s);
            Photo { own: Own::default(), mono, weight: if usable { 1.0 } else { 0.0 }, scale: 0.05, light: m.light, s }
        })
        .collect();
    // Only the photos know what the middle light is; the prior's change with it is kept.
    let lights: Vec<(f64, f64)> = set.iter().filter(|p| p.weight > 0.0 && p.light.is_finite()).map(|p| (p.light as f64, 1.0)).collect();
    if lights.len() > 1 {
        model.mid = median(lights);
    }
    const ROUNDS: usize = 12;
    for round in 0..ROUNDS {
        let m = &model;
        set.par_iter_mut().filter(|p| p.weight > 0.0).for_each(|p| {
            let m = &m.under(p.light);
            if round < 2 {
                p.own.ev = find_ev(m, &p.s, p.mono, 500);
            }
            p.scale = spread(m, &p.own, &p.s);
            for _ in 0..2 {
                refine_own(m, &mut p.own, &p.s, p.scale, p.mono);
            }
        });
        // A photo far worse than its fellows is of another style or strongly tone-mapped.
        if round >= 3 {
            let errors: Vec<f64> = set.par_iter().map(|p| if p.weight > 0.0 && !p.mono { mean_error(&m.under(p.light), &p.own, &p.s) } else { 0.0 }).collect();
            let typical = median(errors.iter().filter(|e| **e > 0.0).map(|e| (*e, 1.0)).collect()).max(1.0 / 255.0);
            for (p, e) in set.iter_mut().zip(&errors) {
                if p.weight > 0.0 && !p.mono {
                    let far = (e / typical / 2.0).powi(4);
                    p.weight = (1.0 / (1.0 + far)).max(1e-6);
                }
            }
        }
        if set.iter().all(|p| p.weight <= 0.0) {
            break;
        }
        // Colour offsets shared by all photos belong to the camera, not to the photos.
        step_tone(&mut model, &before, &set, o);
        if round >= 3 {
            step_shift(&mut model, &before, &set, o);
        }
    }
    // Few JPEGs are certain about the last levels: well above display white, white is white.
    model.curve[CURVE - 4..].fill(1.0);
    rising(&mut model.curve);
    model.tone = Tone::of(&model.curve);
    keep_tone_rising(&mut model);
    let believed: Vec<(f64, f64)> = set.iter().filter(|p| p.weight > 0.0).map(|p| (p.own.ev, p.weight)).collect();
    let baseline = if believed.is_empty() { prior.baseline_ev as f64 } else { median(believed) };
    let look = CameraLook {
        baseline_ev: baseline as f32,
        matrix: model.m.map(|r| r.map(|v| v as f32)),
        matrix_light: model.tilt.map(|r| r.map(|v| v as f32)),
        light: model.mid as f32,
        curve: model.curve.iter().map(|v| *v as f32).collect(),
        shift: model.shift.iter().map(|s| s.map(|v| v as f32)).collect(),
        photos: set.iter().filter(|p| p.weight > 0.3).count() as u32,
    };
    let m = &model;
    let report = set
        .par_iter()
        .map(|p| {
            let used = p.weight > 0.0;
            PhotoFit {
                ev: if used { (p.own.ev - baseline) as f32 } else { 0.0 },
                weight: p.weight as f32,
                error: if used { mean_error(&m.under(p.light), &p.own, &p.s) as f32 } else { f32::NAN },
                monochrome: p.mono,
                misaligned: !used,
            }
        })
        .collect();
    (look, report)
}

/// The exposure, in stops from the look's baseline, at which `look` best matches this photo's
/// own camera JPEG. `None` when the two do not show the same picture.
pub fn exposure(look: &CameraLook, photo: &Matched) -> Option<f32> {
    let s = samples_of(photo);
    if photo.agreement < MIN_AGREEMENT || s.len() < 400 {
        return None;
    }
    Some((find_ev(&Model::of(look).under(photo.light), &s, is_monochrome(&s), 2500) - look.baseline_ev as f64) as f32)
}

/// The look of one photo: `camera`, refined by the photo's own JPEG. It takes in what the
/// camera's look cannot know — another picture style, the share of the tone mapping that was
/// the same everywhere — and starts from [`CameraLook::general`] for a body never seen.
/// Render it at `ev` 0: the photo's exposure is its baseline. `None` when the JPEG does not
/// show the same picture; use `camera` as it is then.
pub fn photo_look(camera: &CameraLook, photo: &Matched) -> Option<CameraLook> {
    let (mut look, report) = fit(std::slice::from_ref(photo), camera, &FitOptions::default());
    if report[0].misaligned {
        return None;
    }
    // The fit's exposure is that of the middle: it takes a difference in light fall-off (a
    // lens correction in the camera) for the photo's own and drops it. A picture painted
    // without that correction is closest at the best exposure of the whole.
    look.baseline_ev += exposure(&look, photo).unwrap_or(0.0);
    Some(look)
}

// ── Rendering ───────────────────────────────────────────────────────────────

/// A look ready to paint with.
pub struct Painter {
    model: Model,
    gain: f64,
    /// The light at which the curve is as good as white.
    white: f64,
}

/// How much of its distance from white a colour keeps when its brightest channel is `over`
/// times the light of white: all of it up to 1, then less, so that this times `over` never
/// passes 2. Without it a channel at or below zero stays there however bright the others are,
/// and a hair beside it the same light is white: a hard edge.
#[inline]
fn colour_kept(over: f64) -> f64 {
    if over > 1.0 {
        2.0 * over / (over * over + 1.0)
    } else {
        1.0
    }
}

impl Painter {
    /// `ev`: stops from the look's baseline — the photo's own match plus the user's exposure.
    /// `light`: the photo's [`light`], or `NaN`.
    pub fn new(look: &CameraLook, ev: f32, light: f32) -> Painter {
        let model = Model::of(look).under(light);
        let white = (0..160).map(|i| (i as f64 / 16.0 - 5.0).exp2()).find(|x| model.tone.at(*x).0 >= 0.98).unwrap_or(32.0);
        Painter { model, gain: ((look.baseline_ev + ev) as f64).exp2(), white }
    }

    /// One pixel, scene-linear in, sRGB-encoded 0..=1 out.
    #[inline]
    pub fn pixel(&self, x: [f32; 3]) -> [f32; 3] {
        let x = x.map(|v| if v.is_finite() { v as f64 * self.gain } else { 0.0 });
        let brightest = self.model.m.iter().map(|m| m[0] * x[0] + m[1] * x[1] + m[2] * x[2]).fold(0.0, f64::max);
        let keep = colour_kept(brightest / self.white);
        self.model.render(x).map(|v| (1.0 - (1.0 - v) * keep) as f32)
    }
}

/// [`apply`] to 8 bits a channel, from pixels as they lie in memory.
pub fn paint(look: &CameraLook, rgb: &[f32], ev: f32, light: f32) -> Vec<u8> {
    let p = Painter::new(look, ev, light);
    let mut out = vec![0u8; rgb.len()];
    out.par_chunks_mut(3 * 4096).zip(rgb.par_chunks(3 * 4096)).for_each(|(d, s)| {
        for (d, s) in d.chunks_exact_mut(3).zip(s.chunks_exact(3)) {
            d.copy_from_slice(&p.pixel([s[0], s[1], s[2]]).map(|v| (v * 255.0).round().clamp(0.0, 255.0) as u8));
        }
    });
    out
}

/// Render a picture through a look.
pub fn apply(look: &CameraLook, linear: &Linear, ev: f32, light: f32) -> Display {
    let p = Painter::new(look, ev, light);
    let mut rgb = vec![0f32; linear.rgb.len()];
    rgb.par_chunks_mut(3 * 4096).zip(linear.rgb.par_chunks(3 * 4096)).for_each(|(d, s)| {
        for (d, s) in d.chunks_exact_mut(3).zip(s.chunks_exact(3)) {
            d.copy_from_slice(&p.pixel([s[0], s[1], s[2]]));
        }
    });
    Display { width: linear.width, height: linear.height, rgb }
}

impl CameraLook {
    /// How a typical camera renders: what a body never seen starts from.
    pub fn general() -> CameraLook {
        static LOOK: std::sync::OnceLock<CameraLook> = std::sync::OnceLock::new();
        LOOK.get_or_init(|| CameraLook::from_text(include_str!("colour_general.txt")).unwrap_or_else(CameraLook::plain)).clone()
    }

    /// Numbers only, one part a line: baseline and light, matrix, its change with the light,
    /// curve, colour shift.
    pub fn to_text(&self) -> String {
        let line = |v: &[f32]| v.iter().map(|v| format!("{v:.5}").trim_end_matches('0').trim_end_matches('.').replace("-0.", "-.").to_string()).collect::<Vec<_>>().join(" ");
        [
            line(&[self.baseline_ev, self.light, self.photos as f32]),
            line(self.matrix.as_flattened()),
            line(self.matrix_light.as_flattened()),
            line(&self.curve),
            line(self.shift.as_flattened()),
        ]
        .join("\n")
            + "\n"
    }

    /// What [`CameraLook::to_text`] wrote; `None` for anything else.
    pub fn from_text(t: &str) -> Option<CameraLook> {
        let mut l = t.lines().map(|l| l.split_whitespace().map(|v| v.parse::<f32>().ok().filter(|v| v.is_finite())).collect::<Option<Vec<f32>>>());
        let head = l.next()??;
        let (m, d, curve, shift) = (l.next()??, l.next()??, l.next()??, l.next()??);
        if head.len() != 3 || m.len() != 9 || d.len() != 9 || curve.len() != CURVE || shift.len() != NODES * 3 {
            return None;
        }
        let square = |v: &[f32]| [[v[0], v[1], v[2]], [v[3], v[4], v[5]], [v[6], v[7], v[8]]];
        Some(CameraLook {
            baseline_ev: head[0],
            light: head[1],
            photos: head[2] as u32,
            matrix: square(&m),
            matrix_light: square(&d),
            curve,
            shift: shift.chunks_exact(3).map(|c| [c[0], c[1], c[2]]).collect(),
        })
    }

    /// A plain starting point: no matrix, no colour shift, a filmic curve near sRGB in the
    /// midtones with a shoulder of about two stops.
    pub fn plain() -> CameraLook {
        let f = |t: f64| -> f64 {
            let x = (t.exp2() - 1.0) * EPS;
            encode((1.0 - (-1.15 * x).exp()).clamp(0.0, 1.0) as f32) as f64
        };
        let mut curve: Vec<f64> = (0..CURVE).map(|i| f((i as f64 - 0.5).max(0.0) * T_MAX / (CURVE - 2) as f64)).collect();
        rising(&mut curve);
        CameraLook {
            baseline_ev: 1.4,
            matrix: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            matrix_light: [[0.0; 3]; 3],
            light: 0.0,
            curve: curve.iter().map(|v| *v as f32).collect(),
            shift: vec![[0.0; 3]; NODES],
            photos: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A made-up camera: a matrix, a contrasty curve and greens pushed toward blue.
    fn camera(x: [f32; 3]) -> [f32; 3] {
        let m = [[1.2, -0.15, -0.05], [-0.1, 1.15, -0.05], [0.0, -0.25, 1.25]];
        let v = [0, 1, 2].map(|r: usize| (m[r][0] * x[0] + m[r][1] * x[1] + m[r][2] * x[2]).max(0.0));
        let mut e = v.map(|v| encode(1.0 - (-1.3 * v * (1.0 + 0.3 * v)).exp()));
        let green = (e[1] - e[0].max(e[2])).max(0.0);
        e[1] -= 0.1 * green;
        e[2] += 0.2 * green;
        e.map(|v| v.clamp(0.0, 1.0))
    }

    /// Smooth random blobs of colour over four stops of light, `seed` picks the picture.
    fn scene(seed: u32, ev: f32) -> (Linear, Display) {
        let (w, h) = (240usize, 160usize);
        let mut state = seed.wrapping_mul(0x9E37_79B9) | 1;
        let mut rnd = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 8) as f32 / 16_777_216.0
        };
        let blobs: Vec<[f32; 6]> = (0..60).map(|_| [rnd() * 240.0, rnd() * 160.0, 8.0 + 14.0 * rnd(), rnd(), rnd(), rnd()]).collect();
        let mut lin = Vec::new();
        let mut jpg = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let mut c = [0.18f32; 3];
                for b in &blobs {
                    let d = ((x as f32 - b[0]).powi(2) + (y as f32 - b[1]).powi(2)) / (b[2] * b[2]);
                    let k = 1.0 / (1.0 + (4.0 * (d - 1.0)).exp());
                    (0..3).for_each(|i| c[i] += k * (0.9 * b[3 + i] * b[3 + i] + 0.01 - c[i]));
                }
                let light = c.map(|v| v * (3.0 * x as f32 / w as f32 - 2.5).exp2());
                jpg.extend(camera(light));
                lin.extend(light.map(|v| v * (-1.0 - ev).exp2()));
            }
        }
        (Linear { width: w, height: h, rgb: lin }, Display { width: w, height: h, rgb: jpg })
    }

    /// A flat picture stays flat, a fitting one is untouched, and a checkerboard of two
    /// values comes out as their mean.
    #[test]
    fn an_eight_bit_picture_is_made_small_by_averaging() {
        let flat = vec![200u8; 90 * 60 * 3];
        assert_eq!(shrink_rgb8(&flat, 90, 60, 30), (vec![200u8; 30 * 20 * 3], 30, 20));
        assert_eq!(shrink_rgb8(&flat, 90, 60, 90), (flat.clone(), 90, 60));
        let board: Vec<u8> = (0..64 * 64).flat_map(|i| [if (i % 64 + i / 64) % 2 == 0 { 10u8 } else { 21 }; 3]).collect();
        assert_eq!(shrink_rgb8(&board, 64, 64, 32), (vec![16u8; 32 * 32 * 3], 32, 32));
    }

    /// Grey stays grey, and a red of Adobe RGB needs a larger number in sRGB.
    #[test]
    fn adobe_rgb_becomes_srgb() {
        let mut px = [128u8, 128, 128, 200, 100, 100, 0, 0, 0, 255, 255, 255];
        adobe_rgb8_to_srgb(&mut px);
        assert!(px[0] == px[1] && px[1] == px[2] && px[0].abs_diff(128) <= 4, "{px:?}");
        assert!(px[3] > 200 && px[6..] == [0, 0, 0, 255, 255, 255], "{px:?}");
    }

    fn matched(seed: u32, ev: f32) -> Matched {
        let (l, d) = scene(seed, ev);
        match_photo(&l, &d).unwrap()
    }

    /// The camera lifted the corners of its JPEG, the decode's stay dark.
    #[test]
    fn a_photos_look_has_the_exposure_of_the_whole_picture() {
        let (mut l, d) = scene(5, 0.0);
        for (i, px) in l.rgb.chunks_exact_mut(3).enumerate() {
            let (x, y) = ((i % l.width) as f32 / 120.0 - 1.0, (i / l.width) as f32 / 120.0 - 2.0 / 3.0);
            px.iter_mut().for_each(|v| *v *= (-1.0 * (x * x + y * y)).exp2());
        }
        let m = match_photo(&l, &d).unwrap();
        let look = photo_look(&CameraLook::general(), &m).unwrap();
        let there = off(&look, &m, 0.0);
        assert!(there <= off(&look, &m, 0.1) && there <= off(&look, &m, -0.1), "{there}");
        assert_eq!(exposure(&look, &m).map(|ev| ev.abs() < 0.01), Some(true));
    }

    fn off(look: &CameraLook, m: &Matched, ev: f32) -> f32 {
        let d = apply(look, &Linear { width: m.width, height: m.height, rgb: m.linear.clone() }, ev, m.light);
        let e: Vec<f32> = d.rgb.iter().zip(&m.jpeg).filter(|(_, j)| !j.is_nan()).map(|(a, b)| (a - b).abs()).collect();
        255.0 * e.iter().sum::<f32>() / e.len() as f32
    }

    #[test]
    fn a_camera_is_learned_and_its_exposure_told_apart_from_each_photos() {
        // One photo was exposed a stop brighter and pulled down in the camera.
        let set: Vec<Matched> = (1..7).map(|s| matched(s, if s == 3 { -1.0 } else { 0.0 })).collect();
        let (look, report) = fit(&set, &CameraLook::plain(), &FitOptions::default());
        assert!((report[2].ev + 1.0).abs() < 0.05, "{report:?}");
        assert!(report.iter().enumerate().all(|(i, r)| i == 2 || r.ev.abs() < 0.05), "{report:?}");
        let own = photo_look(&look, &set[2]).unwrap();
        assert!((own.baseline_ev - look.baseline_ev + 1.0).abs() < 0.1, "a photo's look holds its exposure");
        assert!(off(&own, &set[2], 0.0) <= off(&look, &set[2], -1.0) + 0.05);
        let new = matched(99, 0.0);
        let (was, now) = (off(&CameraLook::plain(), &new, exposure(&CameraLook::plain(), &new).unwrap()), off(&look, &new, 0.0));
        // Not zero: the made-up camera cuts colours outside sRGB off hard, a smooth look cannot.
        assert!(now < 2.0 && now < 0.3 * was, "a photo it never saw: {was} -> {now} levels");
    }

    #[test]
    fn the_table_is_the_curve() {
        let c: Vec<f64> = CameraLook::plain().curve.iter().map(|v| *v as f64).collect();
        let t = Tone::of(&c);
        for i in 0..20_000 {
            let x = (i as f64 * 0.001 - 15.0).exp2();
            assert!((t.at(x).0 - curve_at(&c, x)).abs() < 1e-5, "{x}: {} {}", t.at(x).0, curve_at(&c, x));
            assert_eq!(t.at(-x).0, -t.at(x).0);
        }
        assert_eq!(t.at(0.0).0, 0.0);
    }

    #[test]
    fn greys_stay_grey_and_more_light_is_never_darker() {
        let set: Vec<Matched> = (1..4).map(|s| matched(s, 0.0)).collect();
        for look in [CameraLook::general(), fit(&set, &CameraLook::plain(), &FitOptions::default()).0] {
            let p = Painter::new(&look, 0.0, f32::NAN);
            let mut last = 0.0;
            for i in 0..4000 {
                let v = (i as f32 * 0.005 - 14.0).exp2();
                let o = p.pixel([v; 3]);
                assert!((o[0] - o[1]).abs() < 1e-5 && (o[2] - o[1]).abs() < 1e-5, "{v}: {o:?}");
                assert!(o[1] >= last, "{v}");
                assert!(o[1] - last < 1.0 / 255.0, "no step a screen can show: {v}");
                last = o[1];
            }
            assert_eq!(p.pixel([0.0; 3]), [0.0; 3]);
            assert!(last > 0.999, "white is white: {last}");
            // Round the colour circle at several strengths of light: inputs a hair apart (about a
            // 16-bit step) never land half a level apart, so nothing can band. A channel crossing
            // zero beside two bright ones is steep in code values, as in any display encoding,
            // but not in light.
            for (light, sat) in [(0.02, 0.5), (0.2, 0.3), (0.2, 1.1), (1.0, 0.9), (4.0, 0.9)] {
                let at = |i: f32| {
                    let h = i * std::f32::consts::TAU / 3000.0;
                    p.pixel([0.0, 2.094, 4.189].map(|o: f32| light * (1.0 + sat * (h + o).cos()) / 2.0))
                };
                for i in 0..3000 {
                    let (a, b) = (at(i as f32), at(i as f32 + 0.05));
                    let same = |c: usize| (a[c] - b[c]).abs() < 0.5 / 255.0 || (decode(a[c]) - decode(b[c])).abs() < 5e-4;
                    assert!((0..3).all(same), "{light} {sat} at {i}: {a:?} {b:?}");
                }
            }
            for c in [[1.0f32, 0.2, 0.1], [0.1, 0.8, 0.2], [0.05, 0.1, 1.0], [1.0, 0.6, 0.5], [1.0, 0.9, -0.1]] {
                let mut last = 0.0;
                for i in 0..160 {
                    let k = (i as f32 * 0.1 - 12.0).exp2();
                    let o = p.pixel(c.map(|v| v * k));
                    let l = 0.2126 * o[0] + 0.7152 * o[1] + 0.0722 * o[2];
                    assert!(l >= last - 2e-3, "{c:?} at {k}: {l} after {last}");
                    last = l;
                }
            }
        }
    }

    /// Strongly coloured light, in and beyond sRGB, from well below white to six stops above:
    /// going round the hues, no step is larger than twice the display encoding's below white,
    /// and the brightest is white for every hue.
    #[test]
    fn coloured_light_fades_to_white_without_an_edge() {
        let set: Vec<Matched> = (1..4).map(|s| matched(s, 0.0)).collect();
        for look in [CameraLook::general(), fit(&set, &CameraLook::plain(), &FitOptions::default()).0] {
            let p = Painter::new(&look, 0.0, f32::NAN);
            for sat in [0.9f32, 1.0, 1.25, 1.6] {
                let round = |light: f32| -> (f32, f32) {
                    let at = |i: usize| {
                        let h = i as f32 * std::f32::consts::TAU / 1440.0;
                        p.pixel([0.0, 2.094, 4.189].map(|o: f32| light * (1.0 - sat + sat * (0.5 + 0.5 * (h + o).cos()))))
                    };
                    let all: Vec<[f32; 3]> = (0..=1440).map(at).collect();
                    let step = all.windows(2).flat_map(|w| [0, 1, 2].map(|c| (w[0][c] - w[1][c]).abs())).fold(0.0, f32::max);
                    (step, all.iter().flatten().fold(1.0, |a: f32, b| a.min(*b)))
                };
                let white = p.white as f32 / p.gain as f32;
                let below = (0..24).map(|i| round(white * (-(i as f32) / 4.0).exp2()).0).fold(0.0, f32::max);
                for i in 1..=24 {
                    let step = round(white * (i as f32 / 4.0).exp2()).0;
                    assert!(step <= 2.0 * below, "saturation {sat}, {} stops above white: {step} against {below}", i as f32 / 4.0);
                }
                assert!(round(white * 256.0).1 > 0.98);
            }
        }
    }

    #[test]
    fn odd_photos_do_not_spoil_the_look() {
        let mut set: Vec<Matched> = (1..8).map(|s| matched(s, 0.0)).collect();
        let clean = fit(&set, &CameraLook::plain(), &FitOptions::default()).0;
        // One in black and white, one of another scene altogether, one with a red cast.
        let (l, mut d) = scene(8, 0.0);
        d.rgb.chunks_exact_mut(3).for_each(|p| p.fill(0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2]));
        set.push(match_photo(&l, &d).unwrap());
        set.push(match_photo(&scene(9, 0.0).0, &scene(10, 0.0).1).unwrap());
        let (l, mut d) = scene(11, 0.0);
        d.rgb.chunks_exact_mut(3).for_each(|p| p[1] *= 0.7);
        set.push(match_photo(&l, &d).unwrap());
        let (look, report) = fit(&set, &CameraLook::plain(), &FitOptions::default());
        assert!(report[7].monochrome && report[8].misaligned && report[9].weight < 0.1, "{report:?}");
        let new = matched(99, 0.0);
        let (a, b) = (off(&clean, &new, 0.0), off(&look, &new, 0.0));
        assert!(b < a + 0.4, "{a} -> {b}");
    }

    #[test]
    fn a_trimmed_and_straightened_jpeg_is_found() {
        let (l, d) = scene(5, 0.0);
        // Show the inner 90 % with some barrel taken out.
        let p = Warp { zoom: 1.0 / 0.9, dx: 0.01, dy: -0.01, barrel: 0.05 };
        let mut out = Display { width: 240, height: 160, rgb: vec![0.0; 240 * 160 * 3] };
        for y in 0..160 {
            for x in 0..240 {
                // Invert the warp by a few fixed-point steps.
                let (mut sx, mut sy) = (x as f64, y as f64);
                for _ in 0..30 {
                    let (jx, jy) = p.jpeg_pixel(sx, sy, (240, 160), (240, 160));
                    sx += 0.8 * (x as f64 - jx);
                    sy += 0.8 * (y as f64 - jy);
                }
                for c in 0..3 {
                    out.rgb[(y * 240 + x) * 3 + c] = sample(&d.rgb, 240, 160, 3, c, sx, sy).unwrap_or(0.0);
                }
            }
        }
        let m = match_photo(&l, &out).unwrap();
        assert!(m.agreement > 0.9, "{}", m.agreement);
        for (x, y) in [(120.0, 80.0), (40.0, 40.0), (200.0, 130.0)] {
            let (a, b) = (p.jpeg_pixel(x, y, (240, 160), (240, 160)), m.warp.jpeg_pixel(x, y, (240, 160), (240, 160)));
            assert!((a.0 - b.0).hypot(a.1 - b.1) < 0.6, "{a:?} {b:?} {:?}", m.warp);
        }
    }

    #[test]
    fn the_answer_does_not_depend_on_threads_and_odd_input_is_refused() {
        let set: Vec<Matched> = (1..4).map(|s| matched(s, 0.0)).collect();
        let run = |n| rayon::ThreadPoolBuilder::new().num_threads(n).build().unwrap().install(|| fit(&set, &CameraLook::general(), &FitOptions::default()));
        assert_eq!(run(1), run(3));
        let look = run(1).0;
        let back = CameraLook::from_text(&look.to_text()).unwrap();
        assert!(back.shift.iter().flatten().zip(look.shift.iter().flatten()).all(|(a, b)| (a - b).abs() < 1e-5));
        assert_eq!((back.photos, CameraLook::from_text("1 2")), (look.photos, None));
        let (look, report) = fit(&[], &CameraLook::general(), &FitOptions::default());
        assert!(report.is_empty() && look.photos == 0);
        let (l, mut d) = scene(1, 0.0);
        d.rgb.truncate(10);
        assert!(match_photo(&l, &d).is_err());
        let black = Linear { width: 64, height: 64, rgb: vec![0.0; 64 * 64 * 3] };
        let flat = Display { width: 64, height: 64, rgb: vec![f32::NAN; 64 * 64 * 3] };
        let m = match_photo(&black, &flat).unwrap();
        assert_eq!(exposure(&look, &m), None);
        assert_eq!(photo_look(&look, &m), None);
        let (_, r) = fit(&[m], &look, &FitOptions::default());
        assert!(r[0].misaligned);
        let p = Painter::new(&look, 3.0, f32::NAN);
        for x in [[f32::NAN, 1.0, 1.0], [f32::INFINITY; 3], [-5.0, 1e9, 0.0]] {
            assert!(p.pixel(x).iter().all(|v| (0.0..=1.0).contains(v)));
        }
    }

    /// One photo fitted alone, as when its look is measured: the same on any number of
    /// threads, and the same from the JPEG's bytes as from their values as fractions.
    #[test]
    fn a_photos_own_look_does_not_depend_on_threads_or_on_how_its_jpeg_is_given() {
        let (l, d) = scene(5, 0.3);
        let bytes: Vec<u8> = d.rgb.iter().map(|v| (v * 255.0).round() as u8).collect();
        let as_fractions = Display { width: d.width, height: d.height, rgb: bytes.iter().map(|v| *v as f32 / 255.0).collect() };
        let run = |n: usize, rgb8: bool| {
            rayon::ThreadPoolBuilder::new().num_threads(n).build().unwrap().install(|| {
                let m = if rgb8 { match_photo_rgb8(&l, d.width, d.height, &bytes) } else { match_photo(&l, &as_fractions) }.unwrap();
                let look = photo_look(&CameraLook::general(), &m).expect("the same picture");
                (m.warp, m.agreement.to_bits(), m.jpeg.iter().map(|v| v.to_bits()).collect::<Vec<_>>(), look)
            })
        };
        let one = run(1, true);
        assert!(one == run(3, true) && one == run(2, false));
        assert!(match_photo_rgb8(&l, d.width, d.height, &bytes[..30]).is_err());
    }

    /// The solver skips where a row starts with zeros; the answer is that of the whole system.
    #[test]
    fn a_system_that_is_mostly_empty_is_solved_like_a_full_one() {
        let n = 40;
        // Banded, with one row that reaches far back and one that stands alone.
        let mut a = vec![0f64; n * n];
        for i in 0..n {
            a[i * n + i] = 4.0 + i as f64 * 0.1;
            for k in i.saturating_sub(3)..i {
                a[i * n + k] = 0.3 / (1 + i - k) as f64;
            }
        }
        a[30 * n + 2] = 0.5;
        (0..17).for_each(|k| a[17 * n + k] = 0.0);
        let full: Vec<f64> = (0..n * n).map(|i| if i % n <= i / n { a[i] } else { a[(i % n) * n + i / n] }).collect();
        let x: Vec<[f64; 2]> = (0..n).map(|i| [(i as f64 * 0.7).sin(), 1.0 + i as f64]).collect();
        let mut b: Vec<[f64; 2]> = (0..n).map(|i| [0, 1].map(|c| (0..n).map(|k| full[i * n + k] * x[k][c]).sum())).collect();
        assert!(solve(&mut a, n, &mut b));
        assert!(b.iter().zip(&x).all(|(b, x)| (b[0] - x[0]).abs() < 1e-10 && (b[1] - x[1]).abs() < 1e-9), "{b:?}");
        // Not positive definite: refused.
        let mut bad = vec![1.0, 0.0, 2.0, 1.0];
        assert!(!solve(&mut bad, 2, &mut [[1.0], [1.0]]));
    }
}

//! A picture at screen size, long before the develop is done: the same sensor data, binned by
//! filter colour to a `scale`-th of the frame's width and height, with the develop's black
//! level, highlights, white balance and colour. For the view that waits for [`crate::develop`].
//!
//! Nothing is interpolated: every pixel is a weighted mean of the photosites of each colour
//! around its centre, so a 24 MP frame takes a few hundredths of a second and each pixel holds
//! the light of `scale`² photosites. It is not a revision of the engine and no saved edit is
//! drawn from it; it only has to look like the developed picture shrunk to its size.

use crate::noise::{fit, NoiseModel, Samples};
use crate::{black, highlights, Cfa, Linear, Mosaic};
use rayon::prelude::*;

/// The largest whole `scale` that leaves the longer side at `long_side` pixels or more; 1 when
/// the frame is no larger than that, and then there is nothing to gain: [`develop`] refuses it.
pub fn scale_for(width: usize, height: usize, long_side: usize) -> usize {
    (width.max(height) / long_side.max(1)).clamp(1, MOST)
}

/// The smallest and largest `scale`.
pub const LEAST: usize = 2;
pub const MOST: usize = 8;

/// As [`highlights`]: a photosite this close to its ceiling counts as clipped.
const NEAR: f32 = 0.992;

/// What is gathered for one pixel and colour: weighted sum, weights, weights of the clipped.
const PARTS: usize = 3;
const SLOTS: usize = 3 * PARTS;

/// The frame at one `scale`-th of its size (2 to 8; sizes round down), developed for a first
/// look. `denoise` as in [`crate::Options`]: 0 leaves the binned picture as it is.
pub fn develop(frame: &Mosaic, scale: usize, denoise: f32) -> Result<Linear, String> {
    frame.check()?;
    if !(LEAST..=MOST).contains(&scale) {
        return Err(format!("a draft at 1/{scale} of the frame is not made"));
    }
    let (w, h) = (frame.width / scale, frame.height / scale);
    if w < 8 || h < 8 {
        return Err(format!("frame too small for a draft ({}x{} at 1/{scale})", frame.width, frame.height));
    }
    let top = highlights::ceilings(frame);
    let offset = if dim(frame) { black::offset(frame) } else { 0.0 };
    let (mut rgb, clipped) = bin(frame, scale, offset, top);
    lights(&mut rgb, &clipped, w, h);
    if denoise > 0.0 {
        let model = sampled_noise(frame);
        calm(&mut rgb, w, h, frame, &model, shares(&frame.cfa, scale), denoise.min(1.0));
    }
    Ok(to_linear(&rgb, w, h, &frame.cam_to_srgb))
}

/// Weights of the photosites along one axis around a pixel's centre: a tent as wide as two
/// pixels. First photosite relative to `scale * i`, then the weights. Photosites of one colour
/// lie evenly around the centre for odd scales and for Bayer at even ones, so no colour is
/// shifted against another.
fn taps(scale: usize) -> (isize, Vec<f32>) {
    let (k, centre) = (scale as isize, (scale as f32 - 1.0) / 2.0);
    let weights: Vec<(isize, f32)> = (-k..2 * k).map(|x| (x, 1.0 - (x as f32 - centre).abs() / scale as f32)).filter(|(_, w)| *w > 1e-6).collect();
    (weights[0].0, weights.iter().map(|(_, w)| *w).collect())
}

/// Whether the frame is dark enough for [`black::offset`] to find anything: it leaves alone
/// every photo whose middle green lies above 30 counts of a 14-bit sensor, and reading that
/// from one row in sixteen costs a twentieth of asking it. Four times that is allowed for what
/// a sample can be off by.
fn dim(m: &Mosaic) -> bool {
    let mut rows: Vec<f32> = (0..m.height / 16)
        .into_par_iter()
        .map(|i| {
            let y = i * 16 + i % 2;
            let (mut sum, mut n) = (0f32, 0f32);
            for (x, v) in m.data[y * m.width..][..m.width].iter().enumerate().step_by(3) {
                if m.cfa.at(x, y) == 1 && v.is_finite() {
                    sum += v;
                    n += 1.0;
                }
            }
            sum / n.max(1.0)
        })
        .collect();
    rows.sort_by(f32::total_cmp);
    rows[rows.len() / 4] < 4.0 * 30.0 / 15360.0
}

/// How the photosites around the pixels are weighted and which colour each has.
struct Bins<'a> {
    m: &'a Mosaic,
    scale: usize,
    first: isize,
    weights: Vec<f32>,
    period: usize,
    offset: f32,
    /// A photosite at or above this is clipped, per colour.
    clip: [f32; 3],
}

impl Bins<'_> {
    /// What the photosites around pixel `(i, j)` say, one at a time: the meaning of
    /// [`Bins::rows`], and its way out where a sample is not a number.
    fn gather(&self, i: usize, j: usize) -> [f32; SLOTS] {
        let m = self.m;
        let mut px = [0f32; SLOTS];
        for (t, wy) in self.weights.iter().enumerate() {
            let y = (j * self.scale) as isize + self.first + t as isize;
            if y < 0 || y >= m.height as isize {
                continue;
            }
            for (t, wx) in self.weights.iter().enumerate() {
                let x = (i * self.scale) as isize + self.first + t as isize;
                if x < 0 || x >= m.width as isize {
                    continue;
                }
                let (v, c) = (m.data[y as usize * m.width + x as usize], m.cfa.at(x as usize, y as usize));
                if v.is_finite() {
                    let k = wy * wx;
                    // What clipped stays clipped, as in `black::settle`.
                    px[c * PARTS] += k * if v < 0.99 { v - self.offset } else { v };
                    px[c * PARTS + 1] += k;
                    px[c * PARTS + 2] += if v >= self.clip[c] { k } else { 0.0 };
                }
            }
        }
        px
    }

    /// White-balanced camera RGB of every pixel, the weighted mean of the photosites of each
    /// colour around it, and how much of each colour was clipped there (0 to 255).
    ///
    /// Rows are added up first, those of each row of the pattern apart, which the processor
    /// does eight photosites at a time; the few sums across are then taken once per pixel.
    fn rows(&self) -> (Vec<f32>, Vec<u8>) {
        let (m, scale, period, taps) = (self.m, self.scale, self.period, self.weights.len());
        let (w, h) = (m.width / scale, m.height / scale);
        let pad = 2 * scale;
        let wide = m.width + 2 * pad + taps;
        // The colour under each tap, by the row of the pattern and the place of the first tap.
        let colour: Vec<u8> = (0..period * period * taps).map(|n| m.cfa.at(n / taps % period + n % taps, n / taps / period) as u8).collect();
        let limits: Vec<Vec<f32>> = (0..period).map(|y| (0..m.width).map(|x| self.clip[m.cfa.at(x, y)]).collect()).collect();
        let clips = self.clip.iter().any(|c| c.is_finite());
        // Pixels whose photosites all lie inside the frame.
        let last = m.width as isize - taps as isize - self.first;
        let inside = ((-self.first).max(0) as usize).div_ceil(scale).min(w)..if last < 0 { 0 } else { (last as usize / scale + 1).min(w) };
        let mut rgb = vec![0f32; w * h * 3];
        let mut clipped = vec![0u8; w * h * 3];
        rgb.par_chunks_mut(w * 3).zip(clipped.par_chunks_mut(w * 3)).enumerate().for_each_init(
            || (vec![0f32; period * wide], vec![0f32; period * wide]),
            |(sums, full), (j, (out, clipped))| {
                sums.fill(0.0);
                full.fill(0.0);
                let mut down = [0f32; 6];
                for (t, wy) in self.weights.iter().enumerate() {
                    let y = (j * scale) as isize + self.first + t as isize;
                    if y < 0 || y >= m.height as isize {
                        continue;
                    }
                    let (y, wy) = (y as usize, *wy);
                    let row = &m.data[y * m.width..][..m.width];
                    down[y % period] += wy;
                    let to = &mut sums[y % period * wide + pad..][..m.width];
                    if self.offset == 0.0 {
                        to.iter_mut().zip(row).for_each(|(s, v)| *s += wy * v);
                    } else {
                        to.iter_mut().zip(row).for_each(|(s, v)| *s += wy * if *v < 0.99 { v - self.offset } else { *v });
                    }
                    if clips {
                        let to = &mut full[y % period * wide + pad..][..m.width];
                        to.iter_mut().zip(row).zip(&limits[y % period]).for_each(|((f, v), l)| *f += if v >= l { wy } else { 0.0 });
                    }
                }
                let any_full = clips && full.iter().any(|f| *f > 0.0);
                // The weights of each colour, the same for every pixel inside the frame that
                // starts at the same place of the pattern.
                let mut counts = [[0f32; 3]; 6];
                for (place, n) in counts.iter_mut().enumerate().take(period) {
                    for p in (0..period).filter(|p| down[*p] > 0.0) {
                        let c = &colour[(p * period + place) * taps..][..taps];
                        c.iter().zip(&self.weights).for_each(|(c, k)| n[*c as usize] += down[p] * k);
                    }
                }
                for (i, (o, lost)) in out.chunks_exact_mut(3).zip(clipped.chunks_exact_mut(3)).enumerate() {
                    let x0 = (i * scale) as isize + self.first;
                    let place = x0.rem_euclid(period as isize) as usize;
                    let at = (x0 + pad as isize) as usize;
                    let mut px = [0f32; SLOTS];
                    for p in (0..period).filter(|p| down[*p] > 0.0) {
                        let c = &colour[(p * period + place) * taps..][..taps];
                        let v = &sums[p * wide + at..][..taps];
                        for t in 0..taps {
                            px[c[t] as usize * PARTS] += self.weights[t] * v[t];
                        }
                        if any_full {
                            let f = &full[p * wide + at..][..taps];
                            for t in 0..taps {
                                px[c[t] as usize * PARTS + 2] += self.weights[t] * f[t];
                            }
                        }
                    }
                    if !inside.contains(&i) || !(px[0] + px[PARTS] + px[2 * PARTS]).is_finite() {
                        px = self.gather(i, j);
                    } else {
                        (0..3).for_each(|c| px[c * PARTS + 1] = counts[place][c]);
                    }
                    o.copy_from_slice(&balanced(&px, &m.wb));
                    if any_full {
                        (0..3).for_each(|c| lost[c] = (255.0 * px[c * PARTS + 2] / px[c * PARTS + 1].max(1e-20)).ceil().min(255.0) as u8);
                    }
                }
            },
        );
        (rgb, clipped)
    }
}

fn bin(m: &Mosaic, scale: usize, offset: f32, top: [f32; 3]) -> (Vec<f32>, Vec<u8>) {
    let (first, weights) = taps(scale);
    let period = if matches!(m.cfa, Cfa::Bayer(_)) { 2 } else { 6 };
    Bins { m, scale, first, weights, period, offset, clip: top.map(|t| t * NEAR) }.rows()
}

/// One pixel from what was gathered for it.
#[inline]
fn balanced(px: &[f32], wb: &[f32; 3]) -> [f32; 3] {
    let part = |c: usize, p: usize| px[c * PARTS + p];
    let mut v: [f32; 3] = std::array::from_fn(|c| if part(c, 1) > 0.0 { part(c, 0) / part(c, 1) * wb[c] } else { f32::NAN });
    // A colour with no photosite here (at the border) takes the mean of the others.
    if v.iter().any(|x| x.is_nan()) {
        let (sum, n) = v.iter().filter(|x| !x.is_nan()).fold((0f32, 0f32), |(s, n), x| (s + x, n + 1.0));
        v.iter_mut().filter(|x| x.is_nan()).for_each(|x| *x = sum / n.max(1.0));
    }
    v
}

/// Side of the cells in which the colour beside a clipped area is read, in pixels.
const CELL: usize = 8;

/// Rebuild the clipped colours as [`highlights::rebuild`] does, at the draft's size: a clipped
/// colour is told by those that did not clip, and how far it lies above or below them (on a
/// cube-root scale) is read where nothing clipped, most from the brightest pixels there, and
/// spread into the clipped area. Where all three clipped the pixel becomes white at the
/// brightest of them. No colour is ever put below what was measured.
fn lights(rgb: &mut [f32], clipped: &[u8], w: usize, h: usize) {
    if !clipped.par_iter().any(|c| *c > 0) {
        return;
    }
    let root = |v: f32| v.max(0.0).cbrt();
    let (cw, ch) = (w.div_ceil(CELL), h.div_ceil(CELL));
    // Per cell: red and blue above green, and the weight of what was read.
    let cells: Vec<[f32; 3]> = (0..cw * ch)
        .into_par_iter()
        .map(|i| {
            let mut t = [0f32; 3];
            for y in i / cw * CELL..((i / cw + 1) * CELL).min(h) {
                for x in i % cw * CELL..((i % cw + 1) * CELL).min(w) {
                    let (v, lost) = (&rgb[(y * w + x) * 3..][..3], &clipped[(y * w + x) * 3..][..3]);
                    if lost.iter().all(|l| *l == 0) && v.iter().all(|v| v.is_finite()) {
                        let k = v[1].max(0.0).powi(6) + 1e-12;
                        t[0] += k * (root(v[0]) - root(v[1]));
                        t[1] += k * (root(v[2]) - root(v[1]));
                        t[2] += k;
                    }
                }
            }
            t
        })
        .collect();
    let offsets = fill(&cells, cw, ch);
    let place = |i: usize, n: usize| {
        let t = ((i as f32 + 0.5) / CELL as f32 - 0.5).clamp(0.0, (n - 1) as f32);
        let a = (t as usize).min(n.saturating_sub(2));
        (a, (a + 1).min(n - 1), t - a as f32)
    };
    rgb.par_chunks_mut(w * 3).zip(clipped.par_chunks(w * 3)).enumerate().for_each(|(y, (row, lost))| {
        let (y0, y1, fy) = place(y, ch);
        for (x, (v, lost)) in row.chunks_exact_mut(3).zip(lost.chunks_exact(3)).enumerate() {
            if lost.iter().all(|l| *l == 0) {
                continue;
            }
            let (x0, x1, fx) = place(x, cw);
            let off: [f32; 2] = std::array::from_fn(|k| {
                let at = |x: usize, y: usize| offsets[y * cw + x][k];
                let (top, low) = (at(x0, y0) + (at(x1, y0) - at(x0, y0)) * fx, at(x0, y1) + (at(x1, y1) - at(x0, y1)) * fx);
                top + (low - top) * fy
            });
            let off = [off[0], 0.0, off[1]];
            let full = [0, 1, 2].map(|c| f32::from(lost[c]) / 255.0);
            // Green as each colour that is still there tells it.
            let (mut green, mut n) = (0f32, 0f32);
            for c in 0..3 {
                let k = (1.0 - full[c]) * (1.0 - full[c]);
                green += k * (root(v[c]) - off[c]);
                n += k;
            }
            let most = v[0].max(v[1]).max(v[2]);
            for c in 0..3 {
                let told = if n > 0.0 { (green / n + off[c]).max(0.0).powi(3) } else { most };
                v[c] += full[c] * (told.max(if n > 0.0 { v[c] } else { most }) - v[c]);
            }
        }
    });
}

/// Fill the cells that read nothing (`[.., .., 0]`) from those around them: sums are halved up
/// a pyramid, and each cell takes the finest level that knows something, smoothly.
fn fill(cells: &[[f32; 3]], w: usize, h: usize) -> Vec<[f32; 2]> {
    let own = |t: &[f32; 3]| [t[0] / t[2].max(1e-20), t[1] / t[2].max(1e-20)];
    if w <= 1 && h <= 1 {
        return cells.iter().map(own).collect();
    }
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let mut coarse = vec![[0f32; 3]; cw * ch];
    for (i, t) in cells.iter().enumerate() {
        let to = &mut coarse[i / w / 2 * cw + i % w / 2];
        (0..3).for_each(|k| to[k] += t[k]);
    }
    let wider = fill(&coarse, cw, ch);
    // A cell counts for itself as far as it read as much as one bright pixel in four would.
    let enough = cells.iter().map(|t| t[2]).fold(0f32, f32::max) / 16.0;
    cells
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let (x, y) = ((i % w) as f32, (i / w) as f32);
            let at = |x: f32, y: f32| wider[(y.clamp(0.0, (ch - 1) as f32) as usize) * cw + x.clamp(0.0, (cw - 1) as f32) as usize];
            let (sx, sy) = ((x - 0.5) * 0.5, (y - 0.5) * 0.5);
            let (fx, fy) = (sx - sx.floor(), sy - sy.floor());
            let (a, b, c, d) = (at(sx.floor(), sy.floor()), at(sx.floor() + 1.0, sy.floor()), at(sx.floor(), sy.floor() + 1.0), at(sx.floor() + 1.0, sy.floor() + 1.0));
            let k = if enough > 0.0 { (t[2] / enough).min(1.0) } else { 0.0 };
            let mine = own(t);
            std::array::from_fn(|j| {
                let around = (a[j] * (1.0 - fx) + b[j] * fx) * (1.0 - fy) + (c[j] * (1.0 - fx) + d[j] * fx) * fy;
                k * mine[j] + (1.0 - k) * around
            })
        })
        .collect()
}

fn to_linear(rgb: &[f32], w: usize, h: usize, k: &[[f32; 3]; 3]) -> Linear {
    let mut out = vec![0f32; rgb.len()];
    out.par_chunks_mut(3).zip(rgb.par_chunks(3)).for_each(|(o, v)| {
        for (o, k) in o.iter_mut().zip(k) {
            *o = k[0] * v[0] + k[1] * v[1] + k[2] * v[2];
        }
    });
    Linear { width: w, height: h, rgb: out }
}

/// The frame's noise from sixteen tiles scattered over it: a measurement of all of it would
/// take longer than the draft.
fn sampled_noise(m: &Mosaic) -> NoiseModel {
    const TILES: usize = 16;
    let (w, h) = (384.min(m.width), 96.min(m.height));
    if m.width * m.height <= TILES * w * h {
        return NoiseModel::measure(m);
    }
    let tiles: Vec<Samples> = (0..TILES)
        .into_par_iter()
        .map(|i| {
            let x0 = (m.width - w) * (i * 7 % TILES) / (TILES - 1) / 6 * 6;
            let y0 = (m.height - h) * i / (TILES - 1) / 6 * 6;
            let data = (y0..y0 + h).flat_map(|y| &m.data[y * m.width + x0..][..w]).copied().collect();
            Samples::of(&Mosaic { width: w, height: h, data, cfa: m.cfa, wb: m.wb, cam_to_srgb: m.cam_to_srgb, iso: m.iso, camera: String::new() })
        })
        .collect();
    fit(&tiles)
}

/// How many times the noise's own size a difference between neighbours must have to be kept,
/// for brightness and for colour, and over how many pixels to each side that is judged. Chosen
/// on photos at ISO 1600 to 65535 for the least difference to the developed picture.
const PROOF: [f32; 2] = [2.0, 3.0];
const REACH: isize = 2;
/// Noise that moves an 8-bit pixel by less than this anywhere is left in: nobody sees it.
const SHOWS: f32 = 0.5;

/// How far the noise of a pixel's brightness moves an sRGB value of 0 to 255, where it shows most.
fn shows(m: &Mosaic, model: &NoiseModel, share: [f32; 3]) -> f32 {
    [0.002f32, 0.01, 0.05, 0.18, 0.5]
        .map(|x| {
            let var = (0..3).map(|c| share[c] * m.wb[c] * m.wb[c] * model.variance(c, x / m.wb[c])).sum::<f32>() / 9.0;
            let steep = if x < 0.0031 { 12.92 } else { 0.44 * x.powf(-0.583) };
            255.0 * steep * var.sqrt()
        })
        .into_iter()
        .fold(0.0, f32::max)
}

/// One picture of a pyramid: brightness and two colour differences per pixel.
struct Level {
    w: usize,
    h: usize,
    v: Vec<f32>,
}

impl Level {
    /// Half the size, each pixel the mean of the four (at an odd border, two or one) it covers.
    fn halve(&self) -> Level {
        let (w, h) = (self.w.div_ceil(2), self.h.div_ceil(2));
        let mut v = vec![0f32; w * h * 3];
        v.par_chunks_mut(w * 3).enumerate().for_each(|(y, row)| {
            let (a, b) = (2 * y, (2 * y + 1).min(self.h - 1));
            let (a, b) = (&self.v[a * self.w * 3..][..self.w * 3], &self.v[b * self.w * 3..][..self.w * 3]);
            for (x, o) in row.chunks_exact_mut(3).enumerate() {
                let (l, r) = (6 * x, 3 * (2 * x + 1).min(self.w - 1));
                (0..3).for_each(|c| o[c] = 0.25 * (a[l + c] + a[r + c] + b[l + c] + b[r + c]));
            }
        });
        Level { w, h, v }
    }

    /// Row `y` of the picture at twice the size (`w` across, `h` down), smoothly.
    fn double_row(&self, y: usize, h: usize, across: &[(u32, u32, f32)], row: &mut [f32]) {
        let (a, b, k) = between(y, self.h.min(h));
        let (a, b) = (&self.v[a as usize * self.w * 3..][..self.w * 3], &self.v[b as usize * self.w * 3..][..self.w * 3]);
        for (o, &(l, r, kx)) in row.chunks_exact_mut(3).zip(across) {
            let (l, r) = (3 * l as usize, 3 * r as usize);
            for c in 0..3 {
                let (top, low) = (a[l + c] * kx + a[r + c] * (1.0 - kx), b[l + c] * kx + b[r + c] * (1.0 - kx));
                o[c] = top * k + low * (1.0 - k);
            }
        }
    }

    /// Where each pixel of a picture `w` across lies between the pixels of this one.
    fn across(&self, w: usize) -> Vec<(u32, u32, f32)> {
        (0..w).map(|x| between(x, self.w)).collect()
    }
}

/// The two pixels of a picture `n` long that pixel `i` of one twice as long lies between, and
/// the share of the first.
fn between(i: usize, n: usize) -> (u32, u32, f32) {
    if i % 2 == 0 {
        ((i / 2).saturating_sub(1) as u32, (i / 2).min(n - 1) as u32, 0.25)
    } else {
        ((i / 2).min(n - 1) as u32, (i / 2 + 1).min(n - 1) as u32, 0.75)
    }
}

/// Rows worked on together, with their own memory.
const BAND: usize = 32;

/// Take out the noise that binning left, as far as the sensor's noise explains it: the picture
/// is split into ever coarser ones, and what a finer one adds is kept by as much as it stands
/// above the noise expected there. Means over wide areas are not touched.
fn calm(rgb: &mut Vec<f32>, w: usize, h: usize, m: &Mosaic, model: &NoiseModel, share: [f32; 3], mix: f32) {
    if !(shows(m, model, share) > SHOWS) {
        return;
    }
    rgb.par_chunks_mut(3).for_each(|v| {
        let y = (v[0] + v[1] + v[2]) / 3.0;
        v.copy_from_slice(&[y, v[0] - y, v[2] - y]);
    });
    let mut levels = vec![Level { w, h, v: std::mem::take(rgb) }];
    while levels.len() < 6 && levels[levels.len() - 1].w.min(levels[levels.len() - 1].h) >= 32 {
        levels.push(levels[levels.len() - 1].halve());
    }
    // What each picture adds to the next coarser one.
    let details: Vec<Vec<f32>> = levels
        .windows(2)
        .map(|pair| {
            let (fine, coarse) = (&pair[0], &pair[1]);
            let across = coarse.across(fine.w);
            let mut d = vec![0f32; fine.v.len()];
            d.par_chunks_mut(fine.w * 3).zip(fine.v.par_chunks(fine.w * 3)).enumerate().for_each(|(y, (d, f))| {
                coarse.double_row(y, fine.h, &across, d);
                d.iter_mut().zip(f).for_each(|(d, f)| *d = f - *d);
            });
            d
        })
        .collect();
    let reach = REACH as usize;
    let window = (2 * reach + 1) * (2 * reach + 1);
    for l in (0..levels.len() - 1).rev() {
        let (fine, coarse) = levels.split_at_mut(l + 1);
        let (fine, coarse, detail) = (&mut fine[l], &coarse[0], &details[l]);
        let (w, h) = (fine.w, fine.h);
        let across = coarse.across(w);
        // Each coarser picture has a quarter of the noise; a difference to the smooth one a
        // little less than the picture's own.
        let less = 0.8 / (1u32 << (2 * l)) as f32 * window as f32;
        let wide = (w + 2 * reach) * 3;
        fine.v.par_chunks_mut(BAND * w * 3).enumerate().for_each_init(
            || (vec![0f32; wide], vec![0f32; (BAND + 2 * reach) * w * 3], vec![0f32; w * 3]),
            |(square, along, e), (band, out)| {
                let y0 = band * BAND;
                let rows = out.len() / (w * 3);
                // The squares summed along each row this band reads.
                for (i, to) in along.chunks_exact_mut(w * 3).take(rows + 2 * reach).enumerate() {
                    let y = (y0 + i).saturating_sub(reach).min(h - 1);
                    let d = &detail[y * w * 3..][..w * 3];
                    square[3 * reach..][..w * 3].iter_mut().zip(d).for_each(|(s, d)| *s = d * d);
                    for i in 0..reach {
                        square.copy_within(3 * reach..3 * reach + 3, 3 * i);
                        square.copy_within(3 * (reach + w - 1)..3 * (reach + w), 3 * (reach + w + i));
                    }
                    to.fill(0.0);
                    for k in 0..=2 * reach {
                        to.iter_mut().zip(&square[3 * k..]).for_each(|(t, s)| *t += s);
                    }
                }
                for (i, row) in out.chunks_exact_mut(w * 3).enumerate() {
                    let y = y0 + i;
                    e.fill(0.0);
                    for from in along[i * w * 3..].chunks_exact(w * 3).take(2 * reach + 1) {
                        e.iter_mut().zip(from).for_each(|(e, f)| *e += f);
                    }
                    coarse.double_row(y, h, &across, row);
                    let d = &detail[y * w * 3..][..w * 3];
                    for ((o, e), d) in row.chunks_exact_mut(3).zip(e.chunks_exact(3)).zip(d.chunks_exact(3)) {
                        let v: [f32; 3] = [o[0] + o[1], o[0] - o[1] - o[2], o[0] + o[2]];
                        let n: [f32; 3] = std::array::from_fn(|c| share[c] * m.wb[c] * m.wb[c] * model.variance(c, v[c] / m.wb[c]) * less);
                        let noise = [(n[0] + n[1] + n[2]) / 9.0, (4.0 * n[0] + n[1] + n[2]) / 9.0, (n[0] + n[1] + 4.0 * n[2]) / 9.0];
                        let keep_y = (1.0 - PROOF[0] * noise[0] / e[0].max(1e-30)).max(0.0);
                        let keep_c = (1.0 - PROOF[1] * 2.0 / (e[1] / noise[1].max(1e-30) + e[2] / noise[2].max(1e-30)).max(1e-30)).max(0.0);
                        o[0] += d[0] * (1.0 - mix * (1.0 - keep_y));
                        o[1] += d[1] * (1.0 - mix * (1.0 - keep_c));
                        o[2] += d[2] * (1.0 - mix * (1.0 - keep_c));
                    }
                }
            },
        );
    }
    *rgb = std::mem::take(&mut levels[0].v);
    rgb.par_chunks_mut(3).for_each(|v| v.copy_from_slice(&[v[0] + v[1], v[0] - v[1] - v[2], v[0] + v[2]]));
}

/// The variance of a pixel's mean of one colour over that of a photosite: the sum of the
/// squared weights over the square of their sum, averaged over the places of the pattern.
fn shares(cfa: &Cfa, scale: usize) -> [f32; 3] {
    let (first, weights) = taps(scale);
    let mut all = [0f32; 3];
    for place in 0..36 {
        let (mut sum, mut square) = ([0f32; 3], [0f32; 3]);
        for (ty, wy) in weights.iter().enumerate() {
            for (tx, wx) in weights.iter().enumerate() {
                let at = |i: usize, t: usize| ((i * scale + t) as isize + first + 12 * scale as isize) as usize;
                let c = cfa.at(at(place % 6, tx), at(place / 6, ty));
                sum[c] += wy * wx;
                square[c] += wy * wx * wy * wx;
            }
        }
        (0..3).for_each(|c| all[c] += square[c] / (sum[c] * sum[c]).max(1e-20) / 36.0);
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::noise::tests::{normals, scene};
    use crate::testing::{frame, CFAS};

    /// Mean and largest difference of two pictures of one size.
    fn apart(a: &[f32], b: &[f32]) -> (f32, f32) {
        let d = a.iter().zip(b).map(|(a, b)| (a - b).abs());
        (d.clone().sum::<f32>() / a.len() as f32, d.fold(0.0, f32::max))
    }

    /// `p` shrunk by area average.
    fn shrunk(p: &Linear, scale: usize) -> Linear {
        let (w, h) = (p.width / scale, p.height / scale);
        let mut rgb = vec![0f32; w * h * 3];
        for (i, o) in rgb.iter_mut().enumerate() {
            let (x, y, c) = (i / 3 % w * scale, i / 3 / w * scale, i % 3);
            let sum: f32 = (0..scale * scale).map(|k| p.rgb[((y + k / scale) * p.width + x + k % scale) * 3 + c]).sum();
            *o = sum / (scale * scale) as f32;
        }
        Linear { width: w, height: h, rgb }
    }

    #[test]
    fn a_flat_frame_keeps_its_colour_at_every_scale() {
        for cfa in CFAS {
            for scale in LEAST..=MOST {
                let mut m = frame(200, 150, cfa, |_, _| [0.2, 0.3, 0.1]);
                m.cam_to_srgb = [[1.5, -0.4, -0.1], [-0.2, 1.4, -0.2], [0.0, -0.5, 1.5]];
                let d = develop(&m, scale, 1.0).unwrap();
                assert_eq!((d.width, d.height, d.rgb.len()), (200 / scale, 150 / scale, 200 / scale * (150 / scale) * 3));
                let want = [0.3 - 0.12 - 0.01, -0.04 + 0.42 - 0.02, -0.15 + 0.15];
                assert!(d.rgb.chunks(3).all(|p| p.iter().zip(want).all(|(a, b)| (a - b).abs() < 2e-5)), "{cfa:?} 1/{scale}: {:?}", &d.rgb[..3]);
            }
        }
    }

    #[test]
    fn rows_added_first_give_what_each_pixel_gathers() {
        for cfa in CFAS {
            for scale in [2, 3, 5] {
                let mut m = frame(131, 97, cfa, |x, y| [0.2 + 0.002 * x, 0.1 + 0.004 * y, 0.3 + 0.001 * (x + y)]);
                // Clipped photosites, one that is not a number, and a black offset.
                (0..40).for_each(|i| m.data[60 * 131 + 20 + i] = 1.0);
                m.data[30 * 131 + 77] = f32::NAN;
                let (first, weights) = taps(scale);
                let period = if matches!(cfa, Cfa::Bayer(_)) { 2 } else { 6 };
                let bins = Bins { m: &m, scale, first, weights, period, offset: 0.003, clip: [0.9; 3] };
                let (rgb, clipped) = bins.rows();
                let w = 131 / scale;
                let mut lost = 0;
                for (i, (v, c)) in rgb.chunks(3).zip(clipped.chunks(3)).enumerate() {
                    let px = bins.gather(i % w, i / w);
                    let want = balanced(&px, &m.wb);
                    assert!(v.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-5), "{cfa:?} 1/{scale} at {i}: {v:?} {want:?}");
                    for k in 0..3 {
                        let full = 255.0 * px[k * PARTS + 2] / px[k * PARTS + 1].max(1e-20);
                        assert!((f32::from(c[k]) - full.ceil()).abs() <= 1.0, "{cfa:?} 1/{scale} at {i}: {c:?} {full}");
                        lost += usize::from(c[k] > 0);
                    }
                }
                assert!(lost > 0);
            }
        }
    }

    #[test]
    fn it_looks_like_the_developed_picture_made_smaller() {
        let soft = |x: f32, y: f32| {
            let wave = (x / 23.0).sin() * (y / 17.0).cos();
            [0.25 + 0.15 * wave, 0.2 + 0.1 * (x / 31.0).cos(), 0.15 - 0.1 * wave]
        };
        for cfa in CFAS {
            let m = frame(360, 288, cfa, soft);
            let whole = crate::develop(&m, &crate::Options::default()).unwrap();
            for scale in [2, 3, 4] {
                let d = develop(&m, scale, 1.0).unwrap();
                let (mean, most) = apart(&d.rgb, &shrunk(&whole, scale).rgb);
                assert!(mean < 1.5e-3 && most < 0.02, "{cfa:?} 1/{scale}: {mean} {most}");
            }
        }
    }

    #[test]
    fn burnt_out_light_is_white_and_a_clipped_colour_follows_the_others() {
        for cfa in CFAS {
            // A grey ramp to four times white: green clips first, then blue, then red.
            let ramp = |x: f32, _: f32| [0.3 + x / 60.0; 3];
            let mut m = frame(240, 120, cfa, ramp);
            m.data.iter_mut().for_each(|v| *v = v.min(1.0));
            let d = develop(&m, 3, 1.0).unwrap();
            for (x, p) in d.rgb[20 * 80 * 3..][..80 * 3].chunks(3).enumerate().skip(2).take(76) {
                let grey = 0.3 + (3.0 * x as f32 + 1.0) / 60.0;
                let spread = p.iter().fold(f32::MIN, |a, b| a.max(*b)) - p.iter().fold(f32::MAX, |a, b| a.min(*b));
                assert!(spread < 0.04 * grey, "{cfa:?} at {x}: {p:?}");
                // Never below what was measured, and right as long as one colour still tells.
                assert!(p[0] > grey.min(2.0) * 0.97, "{cfa:?} at {x}: {p:?} {grey}");
                if grey < 1.9 {
                    assert!((p[1] / grey - 1.0).abs() < 0.04, "{cfa:?} at {x}: {p:?} {grey}");
                }
            }
        }
    }

    #[test]
    fn noise_goes_and_brightness_stays() {
        for cfa in CFAS {
            let model = NoiseModel { gain: [3e-3; 3], read: [3e-5; 3], ..NoiseModel::none() };
            let (noisy, clean) = scene(cfa, 480, 384, &model, 3);
            let truth = develop(&clean, 3, 0.0).unwrap();
            let (binned, calmed) = (develop(&noisy, 3, 0.0).unwrap(), develop(&noisy, 3, 1.0).unwrap());
            let (before, after) = (apart(&binned.rgb, &truth.rgb).0, apart(&calmed.rgb, &truth.rgb).0);
            assert!(after < 0.75 * before, "{cfa:?}: {before} -> {after}");
            let mean = |p: &Linear| p.rgb.iter().sum::<f32>() / p.rgb.len() as f32;
            assert!((mean(&calmed) / mean(&binned) - 1.0).abs() < 2e-3, "{cfa:?}: {} {}", mean(&binned), mean(&calmed));
            // A clean frame is left as it was binned.
            assert_eq!(develop(&clean, 3, 1.0).unwrap(), truth);
        }
    }

    #[test]
    fn threads_make_no_difference() {
        for cfa in CFAS {
            let model = NoiseModel { gain: [3e-3; 3], read: [3e-5; 3], ..NoiseModel::none() };
            let (mut m, _) = scene(cfa, 480, 384, &model, 5);
            m.data.iter_mut().for_each(|v| *v = (*v * 3.0).min(1.0));
            let on = |n| rayon::ThreadPoolBuilder::new().num_threads(n).build().unwrap().install(|| develop(&m, 2, 1.0).unwrap());
            assert_eq!(on(1), on(4), "{cfa:?}");
        }
    }

    #[test]
    fn odd_frames_are_refused_or_drawn() {
        let m = frame(64, 40, CFAS[0], |_, _| [0.2; 3]);
        assert!(develop(&m, 1, 1.0).is_err() && develop(&m, 9, 1.0).is_err());
        assert!(develop(&m, 8, 1.0).is_err(), "5 rows are no picture");
        assert!(develop(&frame(16, 16, CFAS[1], |_, _| [0.2; 3]), 2, 1.0).is_ok());
        assert_eq!((scale_for(6000, 4000, 1600), scale_for(4000, 6000, 2560), scale_for(1200, 800, 1600), scale_for(60000, 100, 10)), (3, 2, 1, 8));
        // Nothing but noise around black, and samples that are not numbers: no panic, no NaN out.
        let mut dark = frame(96, 72, CFAS[0], |_, _| [0.0; 3]);
        let n = normals(96 * 72, 1);
        dark.data.iter_mut().zip(&n).for_each(|(v, n)| *v = 1e-3 * n);
        dark.data[500] = f32::NAN;
        dark.data[1000] = f32::INFINITY;
        assert!(develop(&dark, 3, 1.0).unwrap().rgb.iter().all(|v| v.is_finite()));
    }
}

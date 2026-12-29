//! Demosaic: the two colours every photosite is missing.
//!
//! A very small trained net does it, one for Bayer and one for Fujifilm's X-Trans. A few
//! convolutions at half resolution look at the structure around each quad and choose how to
//! blend several linear interpolations over a 10×10 window, then add a small correction. That
//! choice is where direction, and the refusal of zipper, maze and false colour, was learned.
//! It was trained on real photographs shrunk until every pixel had true red, green and blue,
//! then thinned back to a mosaic; `train/demosaic` makes it.
//!
//! What was measured is passed through untouched; only the missing colours are computed. The
//! net works on a square-root scale, so exposure hardly matters to it and values above 1.0
//! (rebuilt highlights) are ordinary input. Averages taken on that scale are not averages of
//! light, which shows where noise drowns the signal; [`crate::level`] puts that right.

use crate::conv::{Pass, Weights, BLOCK};
use crate::gpu::Gpu;
use crate::{level, Cfa, Linear, Mosaic, Stop};
use rayon::prelude::*;
use std::sync::OnceLock;

/// White-balanced camera RGB at every pixel, before the camera matrix.
#[derive(Clone, Debug, PartialEq)]
pub struct Planes {
    pub width: usize,
    pub height: usize,
    /// Red, green, blue; each `width * height`.
    pub rgb: [Vec<f32>; 3],
}

impl Planes {
    /// Through the camera matrix to the engine's output picture.
    pub fn to_linear(&self, k: &[[f32; 3]; 3]) -> Linear {
        let w = self.width;
        let mut rgb = vec![0f32; w * self.height * 3];
        rgb.par_chunks_mut(w * 3).enumerate().for_each(|(y, row)| {
            mixed([0, 1, 2].map(|c| &self.rgb[c][y * w..(y + 1) * w]), k, row);
        });
        Linear { width: w, height: self.height, rgb }
    }
}

/// A row of pixels through the matrix `k`.
#[inline(always)]
fn mixed_all([r, g, b]: [&[f32]; 3], k: &[[f32; 3]; 3], row: &mut [f32]) {
    let n = row.len() / 3;
    let (r, g, b) = (&r[..n], &g[..n], &b[..n]);
    for (x, o) in row.chunks_exact_mut(3).enumerate() {
        o[0] = k[0][0] * r[x] + k[0][1] * g[x] + k[0][2] * b[x];
        o[1] = k[1][0] * r[x] + k[1][1] * g[x] + k[1][2] * b[x];
        o[2] = k[2][0] * r[x] + k[2][1] * g[x] + k[2][2] * b[x];
    }
}
crate::wide::wide!(fn mixed(rgb: [&[f32]; 3], k: &[[f32; 3]; 3], row: &mut [f32]) = mixed_all);

/// Interpolate a frame. Never fails: a filter pattern the nets do not know, or a sliver of a
/// frame, is averaged from its neighbours instead.
pub fn interpolate(m: &Mosaic) -> Planes {
    let mut out = fill_in(m);
    level::hold(m, &mut out);
    out
}

/// [`interpolate`], the net on a graphics card where there is one; `None` once that fails or
/// `stop` says so.
pub(crate) fn interpolate_on(m: &Mosaic, gpu: Option<&Gpu>, stop: Stop) -> Option<Planes> {
    let Some(gpu) = gpu else { return Some(interpolate(m)) };
    let mut out = gpu.fill_in(m, stop)?;
    level::hold(m, &mut out);
    Some(out)
}

/// [`interpolate`] without the correction for strong noise.
pub(crate) fn fill_in(m: &Mosaic) -> Planes {
    match Net::of(m) {
        Some((net, sx, sy)) => net.run(m, sx, sy),
        None => average(m),
    }
}

/// White balance, interpolation and the camera matrix: the engine with nothing else in it.
pub fn develop_plain(m: &Mosaic) -> Linear {
    interpolate(m).to_linear(&m.cam_to_srgb)
}

/// The pattern each net was trained on; frames are lined up with it by whole photosites.
const BAYER: [[u8; 2]; 2] = [[0, 1], [1, 2]];
const XTRANS: [[u8; 6]; 6] = [
    [1, 1, 0, 1, 1, 2],
    [1, 1, 2, 1, 1, 0],
    [2, 0, 1, 0, 2, 1],
    [1, 1, 2, 1, 1, 0],
    [1, 1, 0, 1, 1, 2],
    [0, 2, 1, 2, 0, 1],
];
/// The two colours missing under each filter, in the order the nets give them.
pub(crate) const MISSING: [[usize; 2]; 3] = [[1, 2], [0, 2], [0, 1]];

/// The square-root scale: `x / sqrt(|x| + E)`, smooth through zero, defined for noise below
/// black.
pub(crate) const E: f32 = 4e-4;

#[inline(always)]
fn encode_all(v: &mut [f32]) {
    for v in v {
        *v /= (v.abs() + E).sqrt();
    }
}
#[inline(always)]
fn decode_all(v: &mut [f32]) {
    for v in v {
        let s = *v * *v;
        *v = 0.5 * (s + (s * s + 4.0 * E * s).sqrt()).copysign(*v);
    }
}
/// Compile a loop twice and take the wide one where the CPU has it. No fused operations
/// inside, so both give the same bits.
macro_rules! wide {
    ($name:ident, $body:ident, $of:ty) => {
        fn $name(v: $of) {
            #[cfg(target_arch = "x86_64")]
            {
                #[target_feature(enable = "avx2")]
                fn wide(v: $of) {
                    $body(v)
                }
                if is_x86_feature_detected!("avx2") {
                    // SAFETY: the feature is present.
                    return unsafe { wide(v) };
                }
            }
            $body(v)
        }
    };
}
/// What one row of quads is blended from, eight outputs `stride` apart: the linear windows'
/// answers (the first counts in full), then the features': a correction and the gates.
struct Blend<'a> {
    windows: &'a [f32],
    features: &'a [f32],
    extra: usize,
    stride: usize,
}

/// `out = window 0 + correction + sum_k gate_k / (|gate_K| + SOFT) * window_k`. Dividing by the
/// strength of the features makes the choice depend on their proportions, not on contrast.
#[inline(always)]
fn blend_all((out, b): (&mut [f32], &Blend)) {
    let row = |v: &'_ [f32], i: usize, x: usize| -> [f32; BLOCK] { v[i * b.stride + x..][..BLOCK].try_into().unwrap() };
    for x in (0..b.stride / BLOCK).map(|x| x * BLOCK) {
        let strength = row(b.features, 8 + b.extra, x);
        let mut gates = [[0f32; BLOCK]; MOST_EXTRA];
        for (k, g) in gates.iter_mut().enumerate().take(b.extra) {
            *g = row(b.features, 8 + k, x);
            for (g, s) in g.iter_mut().zip(&strength) {
                *g /= s.abs() + SOFT;
            }
        }
        for o in 0..8 {
            let (mut sum, fix) = (row(b.windows, o, x), row(b.features, o, x));
            for (k, g) in gates.iter().enumerate().take(b.extra) {
                let v = row(b.windows, 8 * (k + 1) + o, x);
                for l in 0..BLOCK {
                    sum[l] += g[l] * v[l];
                }
            }
            for l in 0..BLOCK {
                sum[l] += fix[l];
            }
            out[o * b.stride + x..][..BLOCK].copy_from_slice(&sum);
        }
    }
}
pub(crate) const SOFT: f32 = 0.05;
const MOST_EXTRA: usize = 7;

wide!(encode, encode_all, &mut [f32]);
wide!(decode, decode_all, &mut [f32]);
wide!(blend, blend_all, (&mut [f32], &Blend));

/// One trained net. Layers work on quads (2×2 photosites); the first and last have a weight
/// set for each of the `phases`² ways a quad can lie on the pattern (Bayer 1, X-Trans 3).
pub(crate) struct Net {
    pub(crate) phases: usize,
    pub(crate) channels: usize,
    pub(crate) first_side: usize,
    pub(crate) skip_side: usize,
    pub(crate) first: Vec<Weights>,
    pub(crate) body: Vec<Weights>,
    /// The last convolution, 3×3 quads of every channel: the correction, then the gates and
    /// what they are measured against.
    pub(crate) last: Vec<Weights>,
    /// The linear windows, eight outputs each: the one that always counts, then `extra` more.
    pub(crate) windows: Vec<Weights>,
    pub(crate) extra: usize,
}

/// Quads per tile, multiples of 3. A tile's rows sit in the processor's near caches, and the
/// width, with its margin, fills whole blocks of [`conv`] for both patterns.
const TILE_W: usize = 564;
const TILE_H: usize = 192;
const STRIP: usize = 2 * BLOCK;

impl Net {
    fn bayer() -> &'static Net {
        static NET: OnceLock<Net> = OnceLock::new();
        NET.get_or_init(|| Net::parse(include_bytes!("demosaic_bayer.bin")))
    }
    fn xtrans() -> &'static Net {
        static NET: OnceLock<Net> = OnceLock::new();
        NET.get_or_init(|| Net::parse(include_bytes!("demosaic_xtrans.bin")))
    }

    /// The net for a frame, and how far into the net's pattern the frame begins. `None` for a
    /// pattern the nets do not know and for a sliver.
    pub(crate) fn of(m: &Mosaic) -> Option<(&'static Net, usize, usize)> {
        let (net, side) = match m.cfa {
            Cfa::Bayer(_) => (Net::bayer(), 2),
            Cfa::XTrans(_) => (Net::xtrans(), 6),
        };
        let home = |x: usize, y: usize| if side == 2 { BAYER[y][x] } else { XTRANS[y][x] };
        let (ox, oy) = (0..side * side).map(|i| (i % side, i / side)).find(|&(ox, oy)| {
            (0..side * side).all(|i| m.cfa.at(i % side + ox, i / side + oy) as u8 == home(i % side, i / side))
        })?;
        (m.width >= 16 && m.height >= 16).then_some((net, (side - ox) % side, (side - oy) % side))
    }

    /// `u32` phases, channels, body layers, first and linear window sides, extra windows; then
    /// `f32` weights in the order first (weights, bias), body, last, windows, each
    /// `[phase][out][in][y][x]`.
    fn parse(b: &[u8]) -> Net {
        let u = |i: usize| u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap()) as usize;
        let (phases, c, depth, k1, ks, extra) = (u(0), u(1), u(2), u(3), u(4), u(5));
        assert!(extra <= MOST_EXTRA);
        let mut at = 6usize;
        let mut take = |n: usize| -> Vec<f32> {
            let v = (at..at + n).map(|i| f32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap())).collect();
            at += n;
            v
        };
        let sets = phases * phases;
        let (fw, fb) = (take(sets * c * k1 * k1), take(sets * c));
        // One set of weights per phase, `n_in` rows in and `n_out` out.
        let split = |n_in: usize, n_out: usize, w: &[f32], bias: Option<&[f32]>| -> Vec<Weights> {
            let bias = |p: usize| bias.map(|b| &b[p * n_out..(p + 1) * n_out]);
            (0..sets).map(|p| Weights::new(n_in, n_out, &w[p * n_in * n_out..][..n_in * n_out], bias(p))).collect()
        };
        let first = split(k1 * k1, c, &fw, Some(&fb));
        let body = (0..depth)
            .map(|_| {
                let (w, bias) = (take(c * c * 9), take(c));
                Weights::new(c * 9, c, &w, Some(&bias))
            })
            .collect();
        let n_last = 8 + extra + 1;
        let (lw, lb) = (take(sets * n_last * c * 9), take(sets * n_last));
        let last = split(c * 9, n_last, &lw, Some(&lb));
        let windows = split(ks * ks, 8 * (extra + 1), &take(sets * 8 * (extra + 1) * ks * ks), None);
        assert_eq!(at * 4, b.len(), "demosaic weights");
        Net { phases, channels: c, first_side: k1, skip_side: ks, first, body, last, windows, extra }
    }

    /// `(sx, sy)`: how far into the home pattern the frame's first photosite lies.
    fn run(&self, m: &Mosaic, sx: usize, sy: usize) -> Planes {
        let (w, h) = (m.width, m.height);
        let side = 2 * self.phases;
        let mut rgb = [0; 3].map(|_| vec![0f32; w * h]);
        let quads_w = (w + sx).div_ceil(side) * self.phases;
        let rows = TILE_H * 2;
        let [r, g, b] = &mut rgb;
        r.par_chunks_mut(rows * w)
            .zip(g.par_chunks_mut(rows * w))
            .zip(b.par_chunks_mut(rows * w))
            .enumerate()
            .for_each_init(Scratch::default, |s, (band, ((r, g), b))| {
                // This band's rows in the home pattern, widened to whole pattern cells.
                let y0 = band * rows + sy;
                let y1 = y0 + r.len() / w;
                let (q0, q1) = (y0 / side * self.phases, y1.div_ceil(side) * self.phases);
                let mut out = Band { rgb: [r, g, b], w, y0, y1, sx };
                for x0 in (0..quads_w).step_by(TILE_W) {
                    self.tile(m, (sx, sy), (x0, (x0 + TILE_W).min(quads_w)), (q0, q1), s, &mut out);
                }
            });
        Planes { width: w, height: h, rgb }
    }

    /// Quads `[qx.0, qx.1) × [qy.0, qy.1)` of the home pattern, both whole pattern cells.
    fn tile(&self, m: &Mosaic, (sx, sy): (usize, usize), qx: (usize, usize), qy: (usize, usize), s: &mut Scratch, out: &mut Band) {
        let (p, c, depth) = (self.phases as isize, self.channels, self.body.len());
        let step = 2 * self.phases;
        let reach = depth as isize + 1;
        let (qx0, qx1) = (qx.0 as isize, qx.1 as isize);
        let (qy0, qy1) = (qy.0 as isize, qy.1 as isize);
        let (c1, cs) = ((self.first_side as isize - 2) / 2, (self.skip_side as isize - 2) / 2);
        let margin = (2 * reach + c1).max(cs);

        // The photosites under the tile, balanced and on the root scale, each row split into
        // every `step`-th sample so a pattern-aware filter reads plain rows.
        let f0 = (qx0 - reach).div_euclid(p) * p;
        let left = (2 * f0 - c1).min(2 * qx0 - cs).div_euclid(step as isize) * step as isize;
        let cols = ((2 * qx1 + margin - left) as usize).div_ceil(step) + 1;
        let part = cols.div_ceil(BLOCK) * BLOCK + 2 * BLOCK;
        let top = 2 * qy0 - margin;
        let lines = (2 * (qy1 - qy0) + 2 * margin) as usize;
        s.input.resize(lines * step * part, 0.0);
        s.measured.resize(lines * step * part, 0.0);
        let mx = Mirror::new(m.width, sx, step);
        let my = Mirror::new(m.height, sy, step);
        s.columns.clear();
        s.columns.extend((0..cols * step).map(|x| mx.at(left + x as isize)));
        for l in 0..lines {
            let y = my.at(top + l as isize);
            let src = &m.data[y * m.width..(y + 1) * m.width];
            let dst = &mut s.input[l * step * part..(l + 1) * step * part];
            for j in 0..step {
                // `step` is the pattern's width, so within one row each part is one colour.
                let gain = m.wb[m.cfa.at(s.columns[j], y)];
                for (o, x) in dst[j * part..].iter_mut().zip(s.columns[j..].iter().step_by(step)) {
                    *o = src[*x] * gain;
                }
            }
            s.measured[l * step * part..(l + 1) * step * part].copy_from_slice(dst);
            encode(dst);
        }

        // Rows of features, split by column phase like the input: a ring of three rows per
        // layer. Cell 0 of a row is quad `f0 - p`, so a 3-wide window never starts before it.
        let cells = ((qx1 + reach - f0) as usize).div_ceil(self.phases);
        let stride = (cells + 1).div_ceil(BLOCK) * BLOCK + 2 * BLOCK;
        let groups = c.div_ceil(8) * 8;
        let row_len = self.phases * groups * stride;
        s.rings.resize_with(depth + 1, Vec::new);
        for r in &mut s.rings {
            r.resize(3 * row_len, 0.0);
        }
        let n_out = (qx1 - qx0) as usize / self.phases;
        s.out.resize(self.phases * 8 * stride, 0.0);
        s.fix.resize(16 * stride, 0.0);
        s.linear.resize(8 * (self.extra + 1) * stride, 0.0);
        s.line.resize(2 * (qx1 - qx0) as usize, 0.0);

        // Where each column of a window falls in the split rows: (part, offset), per phase.
        // Worked out once; these divisions would cost more than the arithmetic.
        let split_at = |x: isize, n: usize| (x as usize % n, x as usize / n);
        s.at_first.clear();
        s.at_skip.clear();
        s.at_body.clear();
        s.at_last.clear();
        for f in 0..p {
            s.at_first.extend((0..self.first_side as isize).map(|t| split_at(2 * (f0 + f) - c1 + t - left, step)));
            s.at_skip.extend((0..self.skip_side as isize).map(|t| split_at(2 * (qx0 + f) - cs + t - left, step)));
            s.at_body.extend((0..3).map(|t| split_at(p + f - 1 + t, self.phases)));
            s.at_last.extend((0..3).map(|t| split_at(qx0 + f - 1 + t - (f0 - p), self.phases)));
        }

        for y in qy0 - reach..qy1 + reach {
            // First layer, row y, one pass per column phase.
            for f in 0..self.phases {
                let k = &self.first[y.rem_euclid(p) as usize * self.phases + f];
                let mut rows = Rows::with_capacity(k.inputs);
                self.window(&s.input, part, (2 * y - c1 - top) as usize, &s.at_first[f * self.first_side..][..self.first_side], &mut rows);
                let to = &mut s.rings[0][y.rem_euclid(3) as usize * row_len + f * groups * stride + 1..];
                Pass::new(k, &rows, cells, true, None).run(to, stride);
            }
            // The body: each layer lags one row behind the one before it.
            for (d, k) in self.body.iter().enumerate() {
                let yy = y - 1 - d as isize;
                if yy < qy0 - reach + 1 + d as isize {
                    break;
                }
                let (from, to) = s.rings.split_at_mut(d + 1);
                let from = &from[d];
                let sets: Vec<(Rows, Rows)> = (0..self.phases)
                    .map(|f| {
                        let mut rows = Rows::with_capacity(k.inputs);
                        features(from, (c, groups, stride, row_len), yy, &s.at_body[f * 3..][..3], &mut rows);
                        let same = &from[yy.rem_euclid(3) as usize * row_len + f * groups * stride..];
                        (rows, (0..c).map(|ch| &same[ch * stride + 1..][..stride - 1]).collect())
                    })
                    .collect();
                let passes: Vec<Pass> =
                    sets.iter().map(|(rows, keep)| Pass::new(k, rows, cells, true, Some(keep))).collect();
                // The phases read the same features: go through them together, a strip at a
                // time, while those are in the nearest cache.
                for x in (0..cells).step_by(STRIP) {
                    for (f, pass) in passes.iter().enumerate() {
                        let to = &mut to[0][yy.rem_euclid(3) as usize * row_len + f * groups * stride + 1..];
                        pass.piece(x..x + STRIP, to, stride);
                    }
                }
            }
            // The last layer, on the newest row whose neighbours are ready.
            let yy = y - depth as isize - 1;
            if yy < qy0 {
                continue;
            }
            for f in 0..self.phases {
                let set = yy.rem_euclid(p) as usize * self.phases + f;
                let (k, kw) = (&self.last[set], &self.windows[set]);
                let mut rows = Rows::with_capacity(k.inputs);
                features(&s.rings[depth], (c, groups, stride, row_len), yy, &s.at_last[f * 3..][..3], &mut rows);
                let mut under = Rows::with_capacity(kw.inputs);
                self.window(&s.input, part, (2 * yy - cs - top) as usize, &s.at_skip[f * self.skip_side..][..self.skip_side], &mut under);
                let (last, windows) = (Pass::new(k, &rows, n_out, false, None), Pass::new(kw, &under, n_out, false, None));
                for x in (0..n_out).step_by(STRIP) {
                    last.piece(x..x + STRIP, &mut s.fix, stride);
                    windows.piece(x..x + STRIP, &mut s.linear, stride);
                }
                blend((&mut s.out[f * 8 * stride..], &Blend { windows: &s.linear, features: &s.fix, extra: self.extra, stride }));
            }
            decode(&mut s.out);

            // Two pixel rows. Every colour of a row is woven from `step` sources in turn: the
            // measured samples where the filter had that colour, the net's answer elsewhere.
            for dy in 0..2 {
                let home = 2 * yy as usize + dy;
                if home < out.y0 || home >= out.y1 {
                    continue;
                }
                for c in 0..3 {
                    let from: [&[f32]; 6] = std::array::from_fn(|i| {
                        let i = i % step;
                        let own = m.cfa.at(i + step - sx, home + step - sy);
                        if own == c {
                            return self.row(&s.measured, part, home as isize - top, 2 * qx0 + i as isize - left);
                        }
                        let o = (dy * 2 + i % 2) * 2 + (MISSING[own][1] == c) as usize;
                        &s.out[(i / 2 * 8 + o) * stride..][..stride]
                    });
                    weave(&from[..step], n_out, &mut s.line);
                    out.put(c, home, 2 * qx.0, &s.line);
                }
            }
        }
    }

    /// The rows of a square window over the split input, its first line at `line`.
    fn window<'a>(&self, input: &'a [f32], part: usize, line: usize, at: &[(usize, usize)], rows: &mut Rows<'a>) {
        let step = 2 * self.phases;
        for l in line..line + at.len() {
            rows.extend(at.iter().map(|&(j, k)| &input[(l * step + j) * part + k..][..part - k]));
        }
    }

    /// Input row `line`, starting at sample `x`, taking every pattern-width-th sample.
    #[inline]
    fn row<'a>(&self, input: &'a [f32], part: usize, line: isize, x: isize) -> &'a [f32] {
        let step = 2 * self.phases;
        let (line, x) = (line as usize, x as usize);
        &input[(line * step + x % step) * part + x / step..][..part - x / step]
    }
}

type Rows<'a> = Vec<&'a [f32]>;

/// The rows of a 3×3 window over every channel of a ring of features, centred on row `y`.
fn features<'a>(
    ring: &'a [f32],
    (channels, groups, stride, row_len): (usize, usize, usize, usize),
    y: isize,
    at: &[(usize, usize)],
    rows: &mut Rows<'a>,
) {
    let slots = [y - 1, y, y + 1].map(|y| y.rem_euclid(3) as usize * row_len);
    for ch in 0..channels {
        for slot in slots {
            rows.extend(at.iter().map(|&(j, k)| &ring[slot + (j * groups + ch) * stride + k..][..stride - k]));
        }
    }
}

/// Buffers one worker reuses from tile to tile.
#[derive(Default)]
struct Scratch {
    /// Balanced samples on the root scale, and as they are.
    input: Vec<f32>,
    measured: Vec<f32>,
    columns: Vec<usize>,
    at_first: Vec<(usize, usize)>,
    at_skip: Vec<(usize, usize)>,
    at_body: Vec<(usize, usize)>,
    at_last: Vec<(usize, usize)>,
    rings: Vec<Vec<f32>>,
    fix: Vec<f32>,
    linear: Vec<f32>,
    out: Vec<f32>,
    line: Vec<f32>,
}

/// The rows of the picture one worker owns. `y0..y1` are home-pattern rows.
struct Band<'a> {
    rgb: [&'a mut [f32]; 3],
    w: usize,
    y0: usize,
    y1: usize,
    sx: usize,
}

impl Band<'_> {
    /// Store the part of a home-pattern row that lies inside the frame.
    fn put(&mut self, c: usize, y: usize, x: usize, line: &[f32]) {
        let row = &mut self.rgb[c][(y - self.y0) * self.w..][..self.w];
        let skip = self.sx.saturating_sub(x);
        let at = x + skip - self.sx;
        let n = (self.w - at).min(line.len() - skip);
        row[at..at + n].copy_from_slice(&line[skip..skip + n]);
    }
}

/// `line[i] = from[i % n][i / n]`.
fn weave(from: &[&[f32]], cells: usize, line: &mut [f32]) {
    if let [a, b] = from {
        for ((o, a), b) in line.chunks_exact_mut(2).zip(&a[..cells]).zip(&b[..cells]) {
            (o[0], o[1]) = (*a, *b);
        }
    } else if let [a, b, c, d, e, f] = from {
        let (a, b, c, d, e, f) = (&a[..cells], &b[..cells], &c[..cells], &d[..cells], &e[..cells], &f[..cells]);
        for (i, o) in line.chunks_exact_mut(6).enumerate().take(cells) {
            (o[0], o[1], o[2], o[3], o[4], o[5]) = (a[i], b[i], c[i], d[i], e[i], f[i]);
        }
    }
}

/// Positions outside the frame, folded back in about a line the pattern is symmetric around,
/// so a mirrored photosite keeps its colour.
pub(crate) struct Mirror {
    shift: isize,
    lo: isize,
    hi: isize,
    n: isize,
}

impl Mirror {
    /// `shift`: how far into the home pattern the axis starts; `side`: the pattern's.
    pub(crate) fn new(n: usize, shift: usize, side: usize) -> Self {
        let (n, shift) = (n as isize, shift as isize);
        // Bayer mirrors about any photosite; X-Trans about every third, home column 2, 5, …
        let (lo, hi) = if side == 2 {
            (0, n - 1)
        } else {
            let lo = (2 - shift).rem_euclid(3);
            (lo, lo + (n - 1 - lo) / 3 * 3)
        };
        Mirror { shift, lo, hi, n }
    }
    #[inline]
    pub(crate) fn at(&self, home: isize) -> usize {
        let mut i = home - self.shift;
        while i < 0 || i >= self.n {
            i = if i < 0 { 2 * self.lo - i } else { 2 * self.hi - i };
        }
        i as usize
    }
}

/// The mean of the nearest photosites of each colour.
fn average(m: &Mosaic) -> Planes {
    let (w, h) = (m.width, m.height);
    let r = if matches!(m.cfa, Cfa::Bayer(_)) { 1isize } else { 2 };
    let mut rgb = [0; 3].map(|_| vec![0f32; w * h]);
    for y in 0..h {
        for x in 0..w {
            let (mut sum, mut n) = ([0f32; 3], [0f32; 3]);
            for dy in -r..=r {
                for dx in -r..=r {
                    let (xx, yy) = (x as isize + dx, y as isize + dy);
                    if xx < 0 || yy < 0 || xx >= w as isize || yy >= h as isize {
                        continue;
                    }
                    let c = m.cfa.at(xx as usize, yy as usize);
                    sum[c] += m.data[yy as usize * w + xx as usize];
                    n[c] += 1.0;
                }
            }
            let own = m.cfa.at(x, y);
            for c in 0..3 {
                let v = if c == own { m.data[y * w + x] } else { sum[c] / n[c].max(1.0) };
                rgb[c][y * w + x] = v * m.wb[c];
            }
        }
    }
    Planes { width: w, height: h, rgb }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{frame, CFAS};

    /// The pattern as seen by a crop that starts at `(ox, oy)`.
    fn shifted(cfa: Cfa, ox: usize, oy: usize) -> Cfa {
        match cfa {
            Cfa::Bayer(_) => Cfa::Bayer(std::array::from_fn(|i| cfa.at(i % 2 + ox, i / 2 + oy) as u8)),
            Cfa::XTrans(_) => {
                Cfa::XTrans(std::array::from_fn(|y| std::array::from_fn(|x| cfa.at(x + ox, y + oy) as u8)))
            }
        }
    }

    /// The worst error in each colour, away from the frame's edge.
    fn worst(p: &Planes, scene: impl Fn(f32, f32) -> [f32; 3]) -> f32 {
        let mut e = 0f32;
        for y in 12..p.height - 12 {
            for x in 12..p.width - 12 {
                let t = scene(x as f32, y as f32);
                (0..3).for_each(|c| e = e.max((p.rgb[c][y * p.width + x] - t[c]).abs()));
            }
        }
        e
    }

    #[test]
    fn a_flat_patch_stays_exactly_as_flat() {
        for cfa in CFAS {
            for level in [[0.002, 0.002, 0.002], [0.6, 0.2, 0.05], [3.0, 3.0, 3.0]] {
                let p = interpolate(&frame(64, 50, cfa, |_, _| level));
                for c in 0..3 {
                    assert!(p.rgb[c].iter().all(|v| (v / level[c] - 1.0).abs() < 1e-3), "{cfa:?} {level:?}");
                }
            }
        }
    }

    #[test]
    fn soft_colour_comes_back_wherever_the_crop_starts() {
        let scene = |x: f32, y: f32| {
            [0.4 + 0.2 * (x / 9.0).sin(), 0.35 + 0.1 * (y / 11.0).cos(), 0.3 + 0.1 * ((x + y) / 14.0).sin()]
        };
        for cfa in CFAS {
            let side = if matches!(cfa, Cfa::Bayer(_)) { 2 } else { 6 };
            for i in 0..side * side {
                let p = interpolate(&frame(61, 53, shifted(cfa, i % side, i / side), scene));
                let e = worst(&p, scene);
                assert!(e < 0.03, "{cfa:?} from {} {}: {e}", i % side, i / side);
            }
        }
    }

    #[test]
    fn measured_samples_pass_through_and_rebuilt_highlights_are_not_cut() {
        for cfa in CFAS {
            let m = frame(400, 250, cfa, |x, _| [x / 80.0, x / 80.0, x / 80.0]);
            let p = interpolate(&m);
            for i in 0..m.data.len() {
                let c = m.cfa.at(i % 400, i / 400);
                assert_eq!(p.rgb[c][i], m.data[i] * m.wb[c]);
            }
            assert!(p.rgb.iter().all(|c| c[250 * 200 + 390] > 4.5), "{cfa:?}");
        }
    }

    #[test]
    fn the_answer_does_not_depend_on_threads() {
        for cfa in CFAS {
            let m = frame(431, 409, cfa, |x, y| [(x * y).sin().abs(), (x + y).cos().abs(), 0.2]);
            let on = |n| rayon::ThreadPoolBuilder::new().num_threads(n).build().unwrap().install(|| interpolate(&m));
            assert_eq!(on(1), on(4));
        }
    }

    #[test]
    fn slivers_and_unknown_patterns_are_averaged() {
        for (w, h) in [(1, 1), (3, 40), (16, 16), (17, 23)] {
            for cfa in [CFAS[0], CFAS[1], Cfa::Bayer([1, 1, 1, 1]), Cfa::XTrans([[1; 6]; 6])] {
                let p = interpolate(&frame(w, h, cfa, |_, _| [0.5; 3]));
                assert!(p.rgb.iter().all(|c| c.len() == w * h && c.iter().all(|v| v.is_finite())));
            }
        }
    }
}

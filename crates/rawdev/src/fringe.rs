//! Colour fringes at the edges of the frame. A lens draws red, green and blue at slightly
//! different sizes, so away from the centre an edge falls on other photosites in red and in blue
//! than in green: up to two or three pixels in the corners of a kit zoom, seen as a red or blue
//! seam along every branch and roof. This moves red onto green, and blue half of what is read
//! for it where red is moved (see [`align`]).
//!
//! Nothing but the frame is asked. **How far** is read from it: on small planes of the frame,
//! each colour beside the green at its own photosites, every tile says by how much its detail
//! sits further out than green's. A lens does this in rings round the centre, so the tiles are
//! made to agree on one law of the radius (`a·r + b·r³`). Where they agree to a quarter of a
//! pixel the colour is moved by all of it, by less as they scatter more, and from 0.4 px not
//! at all: tiles out of focus show colours side by side for another reason, and their answers
//! scatter. A noisy frame is moved by less too ([`calm`]), and a law that moves nothing by
//! 0.6 px is not worth the risk. **Moving** is done before the demosaic, on the
//! colour's difference to green: that is smooth where the colour itself has detail, so reading it
//! between photosites loses little.
//!
//! Bayer frames only. A merged burst is left alone: its colours are read again from the frames
//! it was made of.

use crate::{Cfa, Mosaic};
use rayon::prelude::*;

/// Tile side, in pixels of the quarter-size planes (128 photosites).
const TILE: usize = 32;
/// A place this bright (mean of its four photosites and their greens) may be clipped.
const BRIGHT: f32 = 0.9;
/// A place this dark is ruled by noise.
const DARK: f32 = 0.004;
/// The least detail (mean squared slope of the relative detail, per pixel) a tile needs to count.
const TEXTURE: f64 = 2e-5;
/// Tiles that count, and how many of them beyond 0.7 of the way to the corner, for a law: with
/// no more than these nothing is said of the corners, and only with twice as many is the law
/// believed in full (so that a tile more or less does not switch a frame on or off).
const TILES: usize = 100;
const OUTER: usize = 20;
/// The tiles' scatter round the law (px) up to which it is believed in full, and from which
/// not at all; between the two the colour is moved by a falling share of the law, so that two
/// frames of one series do not come out one moved and one not.
const SPREAD: f64 = 0.25;
const DOUBT: f64 = 0.40;
/// How alike (correlation) the colour's and green's detail, and their slopes, must be in a
/// tile for it to count.
const ALIKE: f64 = 0.5;
/// A law that moves nothing this far (px) is left out: below it there is little to see, and
/// what the frame reads can be twice what is there where the colour's outline is softer than
/// green's (a phone's lens read 0.5 px for 0.25, and moving by that left thin cyan edges). One
/// that moves anything further than [`MOST`] is no lens's.
const LEAST: f64 = 0.6;
const MOST: f64 = 4.0;

/// How far apart a colour and green are drawn: at `r` of the way from the centre to a corner the
/// colour shows what green shows `a * r + b * r³` pixels further out. So a negative value is a
/// colour drawn larger than green, a positive one a colour drawn smaller.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Law {
    pub a: f64,
    pub b: f64,
}

impl Law {
    pub fn at(&self, r: f64) -> f64 {
        self.a * r + self.b * r * r * r
    }
}

/// Where red and blue are in the 2×2 pattern, as (x, y).
fn places(m: &Mosaic) -> Option<[(usize, usize); 2]> {
    let Cfa::Bayer(p) = m.cfa else { return None };
    let at = |c: u8| p.iter().position(|v| *v == c).map(|i| (i % 2, i / 2));
    let (r, b) = (at(0)?, at(2)?);
    (p.iter().filter(|v| **v == 1).count() == 2 && r.0 != b.0 && r.1 != b.1 && m.width >= 8 * TILE && m.height >= 8 * TILE).then_some([r, b])
}

/// `i`, mirrored into `0..n` without repeating the border.
#[inline]
fn mirror(i: isize, n: usize) -> usize {
    let n = n as isize;
    (if i < 0 { -i } else if i >= n { 2 * n - 2 - i } else { i }) as usize
}

fn kernel(sigma: f32, radius: usize) -> Vec<f32> {
    let k: Vec<f32> = (0..=2 * radius).map(|i| (-((i as f32 - radius as f32) / sigma).powi(2) / 2.0).exp()).collect();
    let sum: f32 = k.iter().sum();
    k.into_iter().map(|v| v / sum).collect()
}

/// A Gaussian blur of a `w`-wide plane, mirrored at the borders.
fn blur(src: &[f32], w: usize, k: &[f32]) -> Vec<f32> {
    let (h, r) = (src.len() / w, k.len() / 2);
    let mut across = vec![0f32; src.len()];
    across.par_chunks_mut(w).zip(src.par_chunks(w)).for_each(|(out, row)| {
        // The middle a tap at a time, which the compiler turns into wide sums; the ends by
        // mirroring.
        if w > 2 * r {
            for (i, k) in k.iter().enumerate() {
                out[r..w - r].iter_mut().zip(&row[i..]).for_each(|(o, v)| *o += k * v);
            }
        }
        for x in (0..r.min(w)).chain(w.saturating_sub(r).max(r)..w) {
            out[x] = k.iter().enumerate().map(|(i, k)| k * row[mirror(x as isize + i as isize - r as isize, w)]).sum();
        }
    });
    let mut out = vec![0f32; src.len()];
    out.par_chunks_mut(w).enumerate().for_each(|(y, out)| {
        for (i, k) in k.iter().enumerate() {
            let from = &across[mirror(y as isize + i as isize - r as isize, h) * w..][..w];
            out.iter_mut().zip(from).for_each(|(o, v)| *o += k * v);
        }
    });
    out
}

/// One tile's answer: its place (share of the way to the corner), the shift it shows, and how
/// much detail said so.
struct Tile {
    r: f64,
    shift: f64,
    detail: f64,
}

/// What each tile of the frame says about the colour at `(px, py)`.
fn tiles(m: &Mosaic, (px, py): (usize, usize)) -> Vec<Tile> {
    let (w, h) = (m.width, m.height);
    let (qw, qh) = (w / 4, h / 4);
    let at = |x: isize, y: isize| m.data[mirror(y, h) * w + mirror(x, w)];
    // Quarter-size planes: the colour, the green at its photosites, and how bright the place is.
    let n = qw * qh;
    let (mut colour, mut green, mut top) = (vec![0f32; n], vec![0f32; n], vec![0f32; n]);
    (colour.par_chunks_mut(qw), green.par_chunks_mut(qw), top.par_chunks_mut(qw)).into_par_iter().enumerate().for_each(|(qy, (c, g, t))| {
        for qx in 0..qw {
            let (mut sc, mut sg, mut st) = (0f32, 0f32, 0f32);
            for (dx, dy) in [(0, 0), (2, 0), (0, 2), (2, 2)] {
                let (x, y) = ((px + 4 * qx + dx).min(w - 1) as isize, (py + 4 * qy + dy).min(h - 1) as isize);
                let own = at(x, y);
                let beside = 0.25 * (at(x - 1, y) + at(x + 1, y) + at(x, y - 1) + at(x, y + 1));
                sc += own;
                sg += beside;
                st += own.max(beside);
            }
            (c[qx], g[qx], t[qx]) = (0.25 * sc, 0.25 * sg, 0.25 * st);
        }
    });
    let (fine, wide) = (kernel(0.75, 3), kernel(2.5, 8));
    // Detail relative to the surroundings, so that a colour cast or the white balance is no
    // difference between the planes.
    let detail = |plane: &[f32]| -> (Vec<f32>, Vec<f32>) {
        let (f, low) = (blur(plane, qw, &fine), blur(plane, qw, &wide));
        (f.iter().zip(&low).map(|(f, low)| (f - low) / low.max(1e-3)).collect(), low)
    };
    let ((dc, low_c), (dg, low_g)) = rayon::join(|| detail(&colour), || detail(&green));
    let usable: Vec<bool> = (0..n).map(|i| top[i] < BRIGHT && low_c[i].min(low_g[i]) > DARK).collect();
    // A place counts when all of its 5×5 does.
    let good = |x: usize, y: usize| (y.saturating_sub(2)..(y + 3).min(qh)).all(|v| (x.saturating_sub(2)..(x + 3).min(qw)).all(|u| usable[v * qw + u]));
    let (cx, cy, half) = ((w as f64 - 1.0) / 2.0, (h as f64 - 1.0) / 2.0, 0.5 * (w as f64).hypot(h as f64));
    let (tw, th) = (qw / TILE, qh / TILE);
    (0..tw * th)
        .into_par_iter()
        .filter_map(|t| {
            let (x0, y0) = (t % tw * TILE, t / tw * TILE);
            // Sums over the tile: the slopes squared and multiplied, each slope times each
            // detail, and the details squared and multiplied.
            let (mut cc, mut cg, mut gg, mut count) = (0f64, 0f64, 0f64, 0usize);
            let (mut sc_c, mut sc_g, mut sg_c, mut sg_g) = (0f64, 0f64, 0f64, 0f64);
            let (mut vc, mut vg, mut vcg) = (0f64, 0f64, 0f64);
            for y in y0.max(1)..(y0 + TILE).min(qh - 1) {
                let ry = (4 * y + py + 1) as f64 - cy;
                for x in x0.max(1)..(x0 + TILE).min(qw - 1) {
                    if !good(x, y) {
                        continue;
                    }
                    let i = y * qw + x;
                    let rx = (4 * x + px + 1) as f64 - cx;
                    // Each plane's slope along the radius, per photosite.
                    let along = |d: &[f32]| ((d[i + 1] - d[i - 1]) as f64 * rx + (d[i + qw] - d[i - qw]) as f64 * ry) / (8.0 * rx.hypot(ry).max(1e-6));
                    let (sc, sg, c, g) = (along(&dc), along(&dg), dc[i] as f64, dg[i] as f64);
                    cc += sc * sc;
                    cg += sc * sg;
                    gg += sg * sg;
                    sc_c += sc * c;
                    sc_g += sc * g;
                    sg_c += sg * c;
                    sg_g += sg * g;
                    vc += c * c;
                    vg += g * g;
                    vcg += c * g;
                    count += 1;
                }
            }
            let r = ((4 * (y0 + TILE / 2) + py + 1) as f64 - cy).hypot((4 * (x0 + TILE / 2) + px + 1) as f64 - cx) / half;
            // The colour shows `k · green(x - s)`: its contrast is its own (a red roof has much
            // of it, a leaf little), and read against its own slope alone the shift comes out
            // as `s / k`. So the colour is first brought to green's contrast (`k` from how much
            // detail each has), and the shift is then what it shows more than green over the
            // mean of the two slopes, which stays true for shifts as large as the detail is
            // fine. A tile where the two do not show the same thing (red flowers on leaves)
            // says nothing.
            let alike = vcg > ALIKE * (vc * vg).sqrt() && cg > ALIKE * (cc * gg).sqrt();
            if !(2 * count >= TILE * TILE && cc > 1e-9 && alike && vg > 0.0) {
                return None;
            }
            let k = (vc / vg).sqrt();
            let more = (sc_c / (k * k) - sc_g / k) + (sg_c / k - sg_g);
            let slope = 0.5 * (cc / (k * k) + 2.0 * cg / k + gg);
            Some(Tile { r, shift: more / slope, detail: cc.min(gg) / count as f64 })
        })
        .collect()
}

/// The law most tiles agree on, `None` where they are too few or too scattered, or it is too
/// small to matter.
fn law(tiles: &[Tile], calm: f64) -> Option<Part> {
    let (law, spread, n) = fit(tiles)?;
    let most = (3..=10).map(|i| law.at(i as f64 / 10.0).abs()).fold(0.0, f64::max);
    let outer = tiles.iter().filter(|t| t.detail > TEXTURE && t.r > 0.7).count();
    let enough = |have: usize, least: usize| ((have as f64 - least as f64) / least as f64).clamp(0.0, 1.0);
    let share = calm * enough(n, TILES) * enough(outer, OUTER) * ((DOUBT - spread) / (DOUBT - SPREAD)).min(1.0);
    (share > 0.0 && (LEAST..=MOST).contains(&(share * most))).then_some(Part { law: Law { a: share * law.a, b: share * law.b }, share })
}

/// The law the tiles with detail give, their scatter round it (px) and their number; `None`
/// where they are too few.
fn fit(tiles: &[Tile]) -> Option<(Law, f64, usize)> {
    let t: Vec<&Tile> = tiles.iter().filter(|t| t.detail > TEXTURE).collect();
    if t.len() < TILES || t.iter().filter(|t| t.r > 0.7).count() < OUTER {
        return None;
    }
    let weight: Vec<f64> = t.iter().map(|t| t.detail.min(50.0 * TEXTURE).sqrt()).collect();
    let mut trust = vec![1f64; t.len()];
    let (mut law, mut spread) = (Law { a: 0.0, b: 0.0 }, 0.0);
    for _ in 0..8 {
        // Least squares for `shift = a r + b r³`, each tile by its detail and by how well it
        // agreed last time.
        let (mut s11, mut s13, mut s33, mut y1, mut y3) = (0f64, 0f64, 0f64, 0f64, 0f64);
        for ((t, w), k) in t.iter().zip(&weight).zip(&trust) {
            let (w2, r, r3) = ((w * k).powi(2), t.r, t.r.powi(3));
            s11 += w2 * r * r;
            s13 += w2 * r * r3;
            s33 += w2 * r3 * r3;
            y1 += w2 * r * t.shift;
            y3 += w2 * r3 * t.shift;
        }
        let det = s11 * s33 - s13 * s13;
        if !(det > 1e-12 * s11 * s33) {
            return None;
        }
        law = Law { a: (y1 * s33 - y3 * s13) / det, b: (y3 * s11 - y1 * s13) / det };
        let mut off: Vec<f64> = t.iter().map(|t| (t.shift - law.at(t.r)).abs()).collect();
        let errors = off.clone();
        let middle = off.len() / 2;
        spread = 1.4826 * *off.select_nth_unstable_by(middle, f64::total_cmp).1 + 1e-3;
        for (k, e) in trust.iter_mut().zip(&errors) {
            *k = if *e < 1.5 * spread { 1.0 } else { 1.5 * spread / e };
        }
    }
    (law.a.is_finite() && law.b.is_finite()).then_some((law, spread, t.len()))
}

/// For study: each colour's law as the tiles give it before any threshold, the tiles' scatter
/// round it (px) and their number.
pub fn study(m: &Mosaic) -> [Option<(Law, f64, usize)>; 2] {
    let Some(at) = places(m) else { return [None, None] };
    at.map(|place| fit(&tiles(m, place)))
}

/// How far red and blue lie outside green in this frame, each `None` where the frame does not
/// say so clearly.
pub fn measure(m: &Mosaic) -> [Option<Law>; 2] {
    let Some([red, blue]) = places(m) else { return [None, None] };
    let (r, b) = rayon::join(|| law(&tiles(m, red), 1.0), || law(&tiles(m, blue), 1.0));
    [r.map(|p| p.law), b.map(|p| p.law)]
}

/// Green at every photosite: where the filter is red or blue, from the two neighbours along
/// the flatter direction, bent by the photosite's own colour (Hamilton and Adams).
fn green_everywhere(m: &Mosaic) -> Vec<f32> {
    let (w, h) = (m.width, m.height);
    let mut out = vec![0f32; w * h];
    out.par_chunks_mut(w).enumerate().for_each(|(y, out)| {
        let row = |dy: isize| &m.data[mirror(y as isize + dy, h) * w..][..w];
        let (far_up, up, here, down, far_down) = (row(-2), row(-1), row(0), row(1), row(2));
        out.copy_from_slice(here);
        let first = (0..2).find(|x| m.cfa.at(*x, y) != 1).unwrap_or(0);
        let one = |x: usize, l2: f32, l: f32, r: f32, r2: f32| -> f32 {
            let c = here[x];
            let (bend_h, bend_v) = (2.0 * c - l2 - r2, 2.0 * c - far_up[x] - far_down[x]);
            let (gh, gv) = (0.5 * (l + r) + 0.25 * bend_h, 0.5 * (up[x] + down[x]) + 0.25 * bend_v);
            let (dh, dv) = ((l - r).abs() + bend_h.abs(), (up[x] - down[x]).abs() + bend_v.abs());
            if dh < dv {
                gh
            } else if dv < dh {
                gv
            } else {
                0.5 * (gh + gv)
            }
        };
        for x in (first..w).step_by(2) {
            out[x] = if x >= 2 && x + 2 < w {
                one(x, here[x - 2], here[x - 1], here[x + 1], here[x + 2])
            } else {
                let col = |dx: isize| here[mirror(x as isize + dx, w)];
                one(x, col(-2), col(-1), col(1), col(2))
            };
        }
    });
    out
}

/// Shifts below [`NOTHING`] pixels are not made at all, and grow to their full size at
/// [`WHOLE`]: the middle of the frame, where there is nothing to gain, stays as it was.
const NOTHING: f32 = 0.1;
const WHOLE: f32 = 0.3;

/// Catmull-Rom weights for a place `t` of the way from the second of four samples to the third.
#[inline]
fn cubic(t: f32) -> [f32; 4] {
    let (t2, t3) = (t * t, t * t * t);
    [-0.5 * t3 + t2 - 0.5 * t, 1.5 * t3 - 2.5 * t2 + 1.0, -1.5 * t3 + 2.0 * t2 + 0.5 * t, 0.5 * t3 - 0.5 * t2]
}

/// Move the colour at `(px, py)` by `law`, so that it lies on `green`.
fn shift(m: &mut Mosaic, green: &[f32], (px, py): (usize, usize), law: Law) {
    let (w, h) = (m.width, m.height);
    let (pw, ph) = ((w - px).div_ceil(2), (h - py).div_ceil(2));
    if pw < 2 || ph < 2 {
        return;
    }
    let (cx, cy, half) = ((w as f32 - 1.0) / 2.0, (h as f32 - 1.0) / 2.0, 0.5 * (w as f32).hypot(h as f32));
    let (a, b) = (law.a as f32 / half, law.b as f32 / (half * half * half));
    // The shift at a photosite, in pixels along x and y; `None` where it is too small to make.
    let moved = |x: usize, y: usize| -> Option<(f32, f32)> {
        let (rx, ry) = (x as f32 - cx, y as f32 - cy);
        let r2 = rx * rx + ry * ry;
        let s = a + b * r2;
        let size = s.abs() * r2.sqrt();
        if size <= NOTHING {
            return None;
        }
        let part = ((size - NOTHING) / (WHOLE - NOTHING)).min(1.0);
        Some((part * s * rx, part * s * ry))
    };
    // What each photosite of the colour holds more than the green of the place its light came
    // from.
    let mut over = vec![0f32; pw * ph];
    over.par_chunks_mut(pw).enumerate().for_each(|(j, over)| {
        let y = py + 2 * j;
        for (i, o) in over.iter_mut().enumerate() {
            let x = px + 2 * i;
            let (sx, sy) = moved(x, y).unwrap_or((0.0, 0.0));
            let (u, v) = ((x as f32 + sx).clamp(0.0, w as f32 - 1.0), (y as f32 + sy).clamp(0.0, h as f32 - 1.0));
            let (x0, y0) = ((u as usize).min(w - 2), (v as usize).min(h - 2));
            let (fx, fy) = (u - x0 as f32, v - y0 as f32);
            let g = &green[y0 * w + x0..];
            let there = (g[0] * (1.0 - fx) + g[1] * fx) * (1.0 - fy) + (g[w] * (1.0 - fx) + g[w + 1] * fx) * fy;
            *o = m.data[y * w + x] - there;
        }
    });
    let data = &m.data;
    let new: Vec<f32> = (0..pw * ph)
        .into_par_iter()
        .with_min_len(4 * pw)
        .map(|n| {
            let (i, j) = (n % pw, n / pw);
            let (x, y) = (px + 2 * i, py + 2 * j);
            let old = data[y * w + x];
            let Some((sx, sy)) = moved(x, y) else { return old };
            let (u, v) = ((i as f32 - 0.5 * sx).clamp(0.0, pw as f32 - 1.0), (j as f32 - 0.5 * sy).clamp(0.0, ph as f32 - 1.0));
            let (i0, j0) = ((u as usize).min(pw - 2), (v as usize).min(ph - 2));
            let (fx, fy) = (u - i0 as f32, v - j0 as f32);
            // The colour's own photosites round the place its value comes from.
            let c = &data[(py + 2 * j0) * w + px + 2 * i0..];
            let four = [c[0], c[2], c[2 * w], c[2 * w + 2]];
            let (low, high) = four.iter().fold((old, old), |(l, h), v| (l.min(*v), h.max(*v)));
            // Beside anything clipped the colour says nothing of the green there; nor does a
            // value that is no number.
            if high > BRIGHT || !(low <= high) || four.iter().any(|v| !v.is_finite()) {
                return old;
            }
            let (kx, ky) = (cubic(fx), cubic(fy));
            let mut more = 0f32;
            for (dj, ky) in ky.iter().enumerate() {
                let row = &over[mirror(j0 as isize + dj as isize - 1, ph) * pw..][..pw];
                let line: f32 = if i0 >= 1 && i0 + 2 < pw {
                    kx.iter().zip(&row[i0 - 1..]).map(|(k, v)| k * v).sum()
                } else {
                    kx.iter().enumerate().map(|(di, k)| k * row[mirror(i0 as isize + di as isize - 1, pw)]).sum()
                };
                more += ky * line;
            }
            // Never beyond what the colour itself read there: green's detail may shape the
            // value between them, not invent a new one.
            let new = green[y * w + x] + more;
            if new.is_finite() { new.clamp(low, high) } else { old }
        })
        .collect();
    m.data.par_chunks_mut(w).enumerate().filter(|(y, _)| y % 2 == py && y / 2 < ph).for_each(|(y, row)| {
        let from = &new[(y - py) / 2 * pw..][..pw];
        row.iter_mut().skip(px).step_by(2).zip(from).for_each(|(o, v)| *o = *v);
    });
}

/// One colour as [`align`] moved it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Part {
    /// The law it was moved by.
    pub law: Law,
    /// The share of its distance from green this is taken to have removed: 1, less where the
    /// tiles scattered or the frame was noisy and the colour was moved by less to be safe.
    pub share: f64,
}

/// What [`align`] moved; `None` = the colour was left where it was.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Moved {
    pub red: Option<Part>,
    pub blue: Option<Part>,
}

/// Blue is moved by this share of what the frame reads for it. On photos the measure was not
/// tuned on the reading for blue was one to four times what the developed picture showed,
/// about twice in the middle (blue is the colour a lens focuses least well, and its soft
/// outline is not a mere displacement), so half of it is the full distance on most and never
/// leaves more than there was.
const BLUE: f64 = 0.5;

/// Noise (standard deviation of green at a tenth of white, before the denoiser) up to which a
/// frame is moved in full, and from which not at all. The denoiser draws the colours of a
/// noisy frame towards each other where it finds detail and not elsewhere: the same scene read
/// 0.94 px at ISO 100, 0.79 at ISO 3200 (0.0065) and 0.42 at ISO 25600 (0.018), and what is
/// left is no longer one law of the radius.
const QUIET: f64 = 0.004;
const LOUD: f64 = 0.008;

/// How much of a shift to make in a frame with this noise, 1 to 0.
pub fn calm(noise: &crate::noise::NoiseModel) -> f64 {
    let sigma = f64::from(noise.variance(1, 0.1).max(0.0)).sqrt();
    ((LOUD - sigma) / (LOUD - QUIET)).clamp(0.0, 1.0)
}

/// Move red, and with it blue, onto green where the frame says clearly that they lie apart;
/// `calm` (1 = a clean frame, see [`calm`]) scales what is done. Returns what was moved.
///
/// Blue is moved only where red is, and by [`BLUE`] of its reading: where red is moved alone
/// and both lay outside green, a soft purple seam turns into a harder blue one.
pub fn align(m: &mut Mosaic, calm: f64) -> Moved {
    let Some([red_at, blue_at]) = places(m) else { return Moved::default() };
    let Some(red) = law(&tiles(m, red_at), calm) else { return Moved::default() };
    let blue = law(&tiles(m, blue_at), calm).map(|p| Part { law: Law { a: BLUE * p.law.a, b: BLUE * p.law.b }, ..p });
    let green = green_everywhere(m);
    shift(m, &green, red_at, red.law);
    if let Some(blue) = blue {
        shift(m, &green, blue_at, blue.law);
    }
    Moved { red: Some(red), blue }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BAYER: Cfa = Cfa::Bayer([0, 1, 1, 2]);

    /// Soft blobs of many colours, red drawn `red` times and blue `blue` times the size of green.
    fn scene(w: usize, h: usize, cfa: Cfa, red: f32, blue: f32) -> Mosaic {
        scene_of(w, h, cfa, red, blue, &|_, v| v)
    }

    /// As [`scene`], each colour's light passed through `through(colour, light)`.
    fn scene_of(w: usize, h: usize, cfa: Cfa, red: f32, blue: f32, through: &dyn Fn(usize, f32) -> f32) -> Mosaic {
        let (cx, cy) = ((w as f32 - 1.0) / 2.0, (h as f32 - 1.0) / 2.0);
        let wb = [2.0, 1.0, 1.5];
        let light = |x: f32, y: f32, c: usize| -> f32 {
            // Blobs some 30 pixels across: detail of the size the measure reads.
            let (u, v) = (0.019 * x + 0.007 * y, 0.0163 * y - 0.0057 * x);
            let cell = (u.floor() as i32 * 31 + v.floor() as i32 * 17).rem_euclid(7) as f32 / 7.0;
            let (fu, fv) = (u - u.floor() - 0.5, v - v.floor() - 0.5);
            let blob = (1.0 - (fu * fu + fv * fv) * 5.0).clamp(0.0, 1.0);
            (0.08 + 0.5 * blob * (0.4 + 0.6 * cell)) * ([0.9, 1.0, 0.8][c] + 0.2 * (cell - 0.5) * [1.0, 0.0, -1.0][c])
        };
        let data = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                let c = cfa.at(x, y);
                let size = [1.0 / red, 1.0, 1.0 / blue][c];
                through(c, light(cx + (x as f32 - cx) * size, cy + (y as f32 - cy) * size, c)) / wb[c]
            })
            .collect();
        Mosaic { width: w, height: h, data, cfa, wb, cam_to_srgb: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]], iso: None, camera: String::new() }
    }

    /// Red drawn 0.15 % larger and blue 0.1 % smaller than green are found to a fifth of a pixel in
    /// the corners, in every Bayer pattern; red is moved onto green, blue half of its way.
    #[test]
    fn colours_a_lens_spread_are_found_and_moved_back() {
        let (w, h) = (2400, 2000);
        let half = 0.5 * (w as f64).hypot(h as f64);
        for pattern in [[0, 1, 1, 2], [1, 0, 2, 1], [2, 1, 1, 0], [1, 2, 0, 1]] {
            let mut m = scene(w, h, Cfa::Bayer(pattern), 1.0015, 0.999);
            let [red, blue] = measure(&m).map(|l| l.expect("a clear shift"));
            assert!((red.at(1.0) + 0.0015 * half).abs() < 0.2, "{pattern:?}: red {red:?}");
            assert!((blue.at(1.0) - 0.001 * half).abs() < 0.2, "{pattern:?}: blue {blue:?}");
            let green: Vec<f32> = (0..w * h).filter(|i| m.cfa.at(i % w, i / w) == 1).map(|i| m.data[i]).collect();
            let halved = Law { a: BLUE * blue.a, b: BLUE * blue.b };
            assert_eq!(align(&mut m, 1.0), Moved { red: Some(Part { law: red, share: 1.0 }), blue: Some(Part { law: halved, share: 1.0 }) });
            assert!(green.iter().eq((0..w * h).filter(|i| m.cfa.at(i % w, i / w) == 1).map(|i| &m.data[i])), "green is the measure and stays");
            // What is left, read without the thresholds.
            let [red_at, blue_at] = places(&m).unwrap();
            for (name, place, left) in [("red", red_at, 0.0), ("blue", blue_at, 1.0 - BLUE)] {
                let t = tiles(&m, place);
                let outer: Vec<(f64, f64)> = t.iter().filter(|t| t.r > 0.6 && t.detail > TEXTURE).map(|t| (t.shift, left * 0.001 * half * t.r)).collect();
                let off = outer.iter().map(|(shift, due)| shift - due).sum::<f64>() / outer.len() as f64;
                assert!(outer.len() > 20 && off.abs() < 0.2, "{pattern:?}: {name} {off} px from where it should be now, in {} tiles", outer.len());
            }
        }
    }

    /// A subject with more contrast in red than in green (green lifted by a level share of
    /// light, which halves its detail against its surroundings) is read as far out as it is.
    #[test]
    fn more_contrast_in_red_than_in_green_reads_the_same_shift() {
        let (w, h) = (2400, 2000);
        let half = 0.5 * (w as f64).hypot(h as f64);
        let m = scene_of(w, h, BAYER, 1.0015, 1.0, &|c, v| if c == 1 { v + 0.25 } else { v });
        let [red, _] = measure(&m);
        let red = red.expect("a clear shift");
        assert!((red.at(1.0) + 0.0015 * half).abs() < 0.25, "red {red:?}, {} expected", -0.0015 * half);
    }

    /// Where red shows another thing than green (bright where green is dark), a shift is not
    /// read out of it.
    #[test]
    fn red_that_shows_another_thing_than_green_is_left() {
        let mut m = scene_of(2400, 2000, BAYER, 1.0015, 1.0, &|c, v| if c == 0 { 0.7 - v } else { v });
        let before = m.data.clone();
        assert_eq!(align(&mut m, 1.0), Moved::default());
        assert!(before == m.data);
    }

    /// Values that are no numbers stop nothing and spread nowhere.
    #[test]
    fn values_that_are_no_numbers_are_stepped_over() {
        let (w, h) = (2400, 2000);
        let mut m = scene(w, h, BAYER, 1.002, 1.0);
        for i in [5 * w + 7, 700 * w + 100, 701 * w + 101, 1900 * w + 2300] {
            m.data[i] = f32::NAN;
        }
        m.data[900 * w + 300] = f32::INFINITY;
        let odd = m.data.iter().filter(|v| !v.is_finite()).count();
        align(&mut m, 1.0);
        assert_eq!(m.data.iter().filter(|v| !v.is_finite()).count(), odd);
    }

    /// A noisy frame is moved by less, and a very noisy one not at all; blue never without red.
    #[test]
    fn noise_and_a_red_that_stays_hold_the_rest_back() {
        let (w, h) = (2400, 2000);
        let clean = scene(w, h, BAYER, 1.0015, 0.999);
        let (mut whole, mut part, mut none) = (clean.clone(), clean.clone(), clean.clone());
        let (all, some) = (align(&mut whole, 1.0).red.unwrap(), align(&mut part, 0.5).red.unwrap());
        assert!((some.law.at(1.0) - 0.5 * all.law.at(1.0)).abs() < 1e-9 && (some.share, all.share) == (0.5, 1.0));
        assert_eq!(align(&mut none, 0.0), Moved::default());
        assert!(none.data == clean.data);
        let model = |gain: f32| crate::noise::NoiseModel { gain: [gain; 3], ..crate::noise::NoiseModel::none() };
        assert_eq!((calm(&model(1e-5)), calm(&model(1e-2))), (1.0, 0.0));
        assert!((0.2..0.8).contains(&calm(&model(3.6e-4))), "{}", calm(&model(3.6e-4)));
        // Blue alone lies apart: nothing is touched.
        let mut blue = scene(w, h, BAYER, 1.0, 0.998);
        let before = blue.data.clone();
        assert_eq!(align(&mut blue, 1.0), Moved::default());
        assert!(before == blue.data);
    }

    /// Colours that lie on each other, a frame with nothing in it, an X-Trans frame and a small
    /// one are left exactly as they are.
    #[test]
    fn nothing_is_moved_without_a_clear_shift() {
        let xtrans = Cfa::XTrans([[1, 1, 0, 1, 1, 2], [1, 1, 2, 1, 1, 0], [2, 0, 1, 0, 2, 1], [1, 1, 2, 1, 1, 0], [1, 1, 0, 1, 1, 2], [0, 2, 1, 2, 0, 1]]);
        let mut flat = scene(2400, 2000, BAYER, 1.0, 1.0);
        flat.data.iter_mut().for_each(|v| *v = 0.2);
        for mut m in [scene(2400, 2000, BAYER, 1.0, 1.0), flat, scene(2400, 2000, xtrans, 1.002, 0.998), scene(480, 400, BAYER, 1.002, 0.998)] {
            let before = m.data.clone();
            assert_eq!(align(&mut m, 1.0), Moved::default());
            assert!(before == m.data);
        }
    }

    /// Clipped photosites keep their values, and no value leaves the range of the colour's own
    /// photosites round it.
    #[test]
    fn what_clipped_stays_and_nothing_overshoots() {
        let (w, h) = (2400, 2000);
        let mut m = scene(w, h, BAYER, 1.002, 0.998);
        for y in 900..1000 {
            for x in 100..260 {
                m.data[y * w + x] = 1.0;
            }
        }
        let before = m.clone();
        assert!(align(&mut m, 1.0).red.is_some());
        let (low, high) = before.data.iter().fold((f32::MAX, f32::MIN), |(l, h), v| (l.min(*v), h.max(*v)));
        for (i, (a, b)) in before.data.iter().zip(&m.data).enumerate() {
            assert!(*a < BRIGHT || a == b, "clipped value at {}, {} moved", i % w, i / w);
            assert!((low..=high).contains(b));
        }
        assert!(before.data != m.data);
    }

    /// The same bytes whatever the number of threads.
    #[test]
    fn the_threads_do_not_show() {
        let run = |n| {
            rayon::ThreadPoolBuilder::new().num_threads(n).build().unwrap().install(|| {
                let mut m = scene(2400, 2000, BAYER, 1.0015, 0.999);
                (align(&mut m, 1.0), m.data)
            })
        };
        assert!(run(1) == run(3));
    }
}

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
const SPREAD: f64 = 0.21;
const DOUBT: f64 = 0.33;
/// Tiles that read a large shift scatter more, in proportion: for each pixel that the law's
/// typical shift is beyond one, this much more scatter is allowed. (A lens that drew red 2 to
/// 4 px outside green was read by 1300 tiles to 0.47 px, and left alone for it.)
const GROWS: f64 = 0.2;
/// How alike (correlation) the colour's and green's detail, and their slopes, must be in a
/// tile for it to count.
const ALIKE: f64 = 0.5;
/// A law that moves nothing this far (px) is left out: below it there is little to see, and
/// where the colour's outline is softer than green's what is read is no plain shift (a
/// phone's lens, moved by its reading, got thin cyan edges). One that moves anything further
/// than [`FAR`] of the way from the centre to a corner is no lens's.
const LEAST: f64 = 0.5;
const FAR: f64 = 0.003;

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

/// Compile a loop twice and take the wide one where the CPU has it. Nothing is fused inside,
/// so both give the same bits.
macro_rules! wide {
    ($name:ident, $body:ident, ($($arg:ident: $of:ty),*)) => {
        #[inline]
        fn $name($($arg: $of),*) {
            #[cfg(target_arch = "x86_64")]
            {
                #[target_feature(enable = "avx2")]
                fn wide($($arg: $of),*) {
                    $body($($arg),*)
                }
                if is_x86_feature_detected!("avx2") {
                    // SAFETY: the feature is present.
                    return unsafe { wide($($arg),*) };
                }
            }
            $body($($arg),*)
        }
    };
}

/// `out += k * from`.
#[inline(always)]
fn add_all(out: &mut [f32], from: &[f32], k: f32) {
    out.iter_mut().zip(from).for_each(|(o, v)| *o += k * v);
}
wide!(add, add_all, (out: &mut [f32], from: &[f32], k: f32));

/// Along one row of a plane of detail, `rows` being the row above, the row itself and the row
/// below, each from one place before the row's first: the slope along the radius and the
/// value, as the tiles read them. A difference of neighbours is the mean slope over the two
/// pixels between them, so it is less than the slope of fine detail, and a shift read from
/// values at one place over such slopes came out a fifth too large. So the difference is
/// smoothed across, 1 4 1, and the value both ways: then both are the mean over the same two
/// pixels each way. `of` is the first place's offset from the centre, in full-size pixels.
/// Neither is divided by what its weights add up to.
#[inline(always)]
fn seen_row_all(slope: &mut [f32], value: &mut [f32], rows: [&[f32]; 3], of: [f32; 2]) {
    let n = slope.len();
    let (up, here, down, value) = (&rows[0][..n + 2], &rows[1][..n + 2], &rows[2][..n + 2], &mut value[..n]);
    for x in 0..n {
        let across = (up[x + 2] - up[x]) + 4.0 * (here[x + 2] - here[x]) + (down[x + 2] - down[x]);
        let downwards = (down[x] - up[x]) + 4.0 * (down[x + 1] - up[x + 1]) + (down[x + 2] - up[x + 2]);
        let (rx, ry) = (of[0] + 4.0 * x as f32, of[1]);
        slope[x] = (across * rx + downwards * ry) / (rx * rx + ry * ry).sqrt().max(1e-6);
        value[x] = (up[x] + up[x + 2] + down[x] + down[x + 2]) + 4.0 * (up[x + 1] + here[x] + here[x + 2] + down[x + 1]) + 16.0 * here[x + 1];
    }
}
/// Add one row of a tile to its sums: the slopes squared and multiplied, each slope times each
/// value, the values squared and multiplied. `row` is the colour's slopes and values and
/// green's; every eighth place goes to the same one of eight sums, whatever the CPU.
#[inline(always)]
fn sums_row_all(sums: &mut [[f32; 8]; 10], [slope_c, value_c, slope_g, value_g]: [&[f32; TILE]; 4]) {
    for from in (0..TILE).step_by(8) {
        let eight = |row: &[f32; TILE]| -> [f32; 8] { row[from..from + 8].try_into().unwrap() };
        let (sc, c, sg, g) = (eight(slope_c), eight(value_c), eight(slope_g), eight(value_g));
        for (sum, (a, b)) in sums.iter_mut().zip([(sc, sc), (sc, sg), (sg, sg), (sc, c), (sc, g), (sg, c), (sg, g), (c, c), (g, g), (c, g)]) {
            for lane in 0..8 {
                sum[lane] += a[lane] * b[lane];
            }
        }
    }
}
const _: () = assert!(TILE % 8 == 0);
wide!(sums_row, sums_row_all, (sums: &mut [[f32; 8]; 10], row: [&[f32; TILE]; 4]));
wide!(seen_row, seen_row_all, (slope: &mut [f32], value: &mut [f32], rows: [&[f32]; 3], of: [f32; 2]));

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

/// Make `v` hold `n` numbers, whatever they are. New memory is handed over uncleared by the
/// system and cleared by whoever writes to it first, so by all threads and not by one.
fn sized(v: &mut Vec<f32>, n: usize) {
    if v.len() != n {
        *v = vec![0f32; n];
    }
}

/// A Gaussian blur of a `w`-wide plane into `out`, mirrored at the borders; `across` is memory
/// to work in.
fn blur(src: &[f32], w: usize, k: &[f32], across: &mut Vec<f32>, out: &mut Vec<f32>) {
    let (h, r) = (src.len() / w, k.len() / 2);
    sized(across, src.len());
    sized(out, src.len());
    across.par_chunks_mut(w).zip(src.par_chunks(w)).for_each(|(out, row)| {
        out.fill(0.0);
        // The middle a tap at a time, which the compiler turns into wide sums; the ends by
        // mirroring.
        if w > 2 * r {
            for (i, k) in k.iter().enumerate() {
                add(&mut out[r..w - r], &row[i..], *k);
            }
        }
        for x in (0..r.min(w)).chain(w.saturating_sub(r).max(r)..w) {
            out[x] = k.iter().enumerate().map(|(i, k)| k * row[mirror(x as isize + i as isize - r as isize, w)]).sum();
        }
    });
    let across = &*across;
    out.par_chunks_mut(w).enumerate().for_each(|(y, out)| {
        out.fill(0.0);
        for (i, k) in k.iter().enumerate() {
            let from = &across[mirror(y as isize + i as isize - r as isize, h) * w..][..w];
            add(out, from, *k);
        }
    });
}

/// Memory [`tiles`] works in, kept from one colour to the next: fresh memory costs more than
/// the sums made in it.
#[derive(Default)]
struct Room {
    /// The quarter-size planes: the colour, the green beside it, and how bright the place is.
    planes: [Vec<f32>; 3],
    /// For the colour and for green: a blur's first pass, the plane's detail, and its surroundings.
    sides: [[Vec<f32>; 3]; 2],
}

/// One tile's answer: its place (share of the way to the corner), the shift it shows, and how
/// much detail said so.
struct Tile {
    r: f64,
    shift: f64,
    detail: f64,
    /// Which tile of the frame, counted along its rows.
    at: usize,
}

/// What each tile of the frame says about the colour at `(px, py)`.
fn tiles(m: &Mosaic, (px, py): (usize, usize), room: &mut Room) -> Vec<Tile> {
    let (w, h) = (m.width, m.height);
    let (qw, qh) = (w / 4, h / 4);
    let at = |x: isize, y: isize| m.data[mirror(y, h) * w + mirror(x, w)];
    // Quarter-size planes: the colour, the green at its photosites, and how bright the place is.
    let n = qw * qh;
    let [colour, green, top] = &mut room.planes;
    for v in [&mut *colour, &mut *green, &mut *top] {
        sized(v, n);
    }
    (colour.par_chunks_mut(qw), green.par_chunks_mut(qw), top.par_chunks_mut(qw)).into_par_iter().enumerate().for_each(|(qy, (c, g, t))| {
        let y0 = py + 4 * qy;
        for qx in 0..qw {
            let x0 = px + 4 * qx;
            let (mut sc, mut sg, mut st) = (0f32, 0f32, 0f32);
            if x0 >= 1 && x0 + 3 < w && y0 >= 1 && y0 + 3 < h {
                // Away from the borders nothing is mirrored.
                for i in [y0 * w + x0, y0 * w + x0 + 2, (y0 + 2) * w + x0, (y0 + 2) * w + x0 + 2] {
                    let d = &m.data[i - w..i + w + 1];
                    let own = d[w];
                    let beside = 0.25 * (d[w - 1] + d[w + 1] + d[0] + d[2 * w]);
                    sc += own;
                    sg += beside;
                    st += own.max(beside);
                }
            } else {
                for (dx, dy) in [(0, 0), (2, 0), (0, 2), (2, 2)] {
                    let (x, y) = ((x0 + dx).min(w - 1) as isize, (y0 + dy).min(h - 1) as isize);
                    let own = at(x, y);
                    let beside = 0.25 * (at(x - 1, y) + at(x + 1, y) + at(x, y - 1) + at(x, y + 1));
                    sc += own;
                    sg += beside;
                    st += own.max(beside);
                }
            }
            (c[qx], g[qx], t[qx]) = (0.25 * sc, 0.25 * sg, 0.25 * st);
        }
    });
    let (fine, wide) = (kernel(0.75, 3), kernel(2.5, 8));
    // Detail relative to the surroundings, so that a colour cast or the white balance is no
    // difference between the planes.
    let detail = |plane: &[f32], [across, detail, low]: &mut [Vec<f32>; 3]| {
        blur(plane, qw, &fine, across, detail);
        blur(plane, qw, &wide, across, low);
        detail.par_iter_mut().zip(&*low).with_min_len(1 << 14).for_each(|(f, low)| *f = (*f - low) / low.max(1e-3));
    };
    let [side_c, side_g] = &mut room.sides;
    rayon::join(|| detail(colour, side_c), || detail(green, side_g));
    let ([_, dc, low_c], [_, dg, low_g]) = (&*side_c, &*side_g);
    let usable: Vec<bool> = (0..n).into_par_iter().with_min_len(1 << 14).map(|i| top[i] < BRIGHT && low_c[i].min(low_g[i]) > DARK).collect();
    // A place counts when all of its 5×5 does: five along the row, then five rows of that.
    let mut along_row = vec![false; n];
    along_row.par_chunks_mut(qw).zip(usable.par_chunks(qw)).for_each(|(out, row)| {
        for x in (0..qw.min(2)).chain(qw.saturating_sub(2).max(2)..qw) {
            out[x] = row[x.saturating_sub(2)..(x + 3).min(qw)].iter().all(|v| *v);
        }
        if qw > 4 {
            for (o, five) in out[2..qw - 2].iter_mut().zip(row.windows(5)) {
                *o = five[0] & five[1] & five[2] & five[3] & five[4];
            }
        }
    });
    let mut good = vec![false; n];
    good.par_chunks_mut(qw).enumerate().for_each(|(y, out)| {
        out.copy_from_slice(&along_row[y * qw..][..qw]);
        for v in (y.saturating_sub(2)..(y + 3).min(qh)).filter(|v| *v != y) {
            out.iter_mut().zip(&along_row[v * qw..][..qw]).for_each(|(o, a)| *o &= *a);
        }
    });
    let (cx, cy, half) = ((w as f64 - 1.0) / 2.0, (h as f64 - 1.0) / 2.0, 0.5 * (w as f64).hypot(h as f64));
    let (tw, th) = (qw / TILE, qh / TILE);
    (0..tw * th)
        .into_par_iter()
        .filter_map(|t| {
            let (x0, y0) = (t % tw * TILE, t / tw * TILE);
            // Sums over the tile: the slopes squared and multiplied, each slope times each
            // detail, and the details squared and multiplied.
            let (mut sums, mut count) = ([[0f32; 8]; 10], 0usize);
            let (xa, xb) = (x0.max(1), (x0 + TILE).min(qw - 1));
            // A row of the tile at a time; where the frame's border cuts the row short, the
            // rest stays nought and adds nothing.
            let mut row = [[0f32; TILE]; 4];
            let [slope_c, value_c, slope_g, value_g] = &mut row;
            for y in y0.max(1)..(y0 + TILE).min(qh - 1) {
                let (i, n) = (y * qw + xa, xb - xa);
                let of = [((4 * xa + px + 1) as f64 - cx) as f32, ((4 * y + py + 1) as f64 - cy) as f32];
                seen_row(&mut slope_c[..n], &mut value_c[..n], [&dc[i - qw - 1..], &dc[i - 1..], &dc[i + qw - 1..]], of);
                seen_row(&mut slope_g[..n], &mut value_g[..n], [&dg[i - qw - 1..], &dg[i - 1..], &dg[i + qw - 1..]], of);
                // A place that does not count adds nothing: all four are nought there.
                for (x, _) in good[i..i + n].iter().enumerate().filter(|(_, good)| !**good) {
                    (slope_c[x], value_c[x], slope_g[x], value_g[x]) = (0.0, 0.0, 0.0, 0.0);
                }
                count += good[i..i + n].iter().filter(|good| **good).count();
                sums_row(&mut sums, [&*slope_c, &*value_c, &*slope_g, &*value_g]);
            }
            // Eight sums side by side for each, as the rows were added; together here.
            let [mut cc, mut cg, mut gg, mut sc_c, mut sc_g, mut sg_c, mut sg_g, mut vc, mut vg, mut vcg] = sums.map(|lanes| lanes.iter().map(|v| *v as f64).sum::<f64>());
            // The rows' slopes are sums of 6 differences over 2 quarter-size pixels, 48 times
            // the slope per pixel; their values are sums of 36.
            let (per_slope, per_value) = (1.0 / 48.0, 1.0 / 36.0);
            for (sum, k) in [(&mut cc, per_slope * per_slope), (&mut cg, per_slope * per_slope), (&mut gg, per_slope * per_slope)] {
                *sum *= k;
            }
            for sum in [&mut sc_c, &mut sc_g, &mut sg_c, &mut sg_g] {
                *sum *= per_slope * per_value;
            }
            for sum in [&mut vc, &mut vg, &mut vcg] {
                *sum *= per_value * per_value;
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
            Some(Tile { r, shift: more / slope, detail: cc.min(gg) / count as f64, at: t })
        })
        .collect()
}

/// The law most tiles agree on, `None` where they are too few or too scattered, or it is too
/// small to matter.
fn law(tiles: &[Tile], calm: f64, half: f64) -> Option<Part> {
    scattered(tiles, calm, half).map(|(part, _)| part)
}

/// [`law`], with the tiles' scatter round it (px).
fn scattered(tiles: &[Tile], calm: f64, half: f64) -> Option<(Part, f64)> {
    let (law, spread, n) = fit(tiles)?;
    let scatter = spread;
    let most = (3..=10).map(|i| law.at(i as f64 / 10.0).abs()).fold(0.0, f64::max);
    // The shift of the tile in the middle, when they are put in order of their shifts.
    let mut sizes: Vec<f64> = tiles.iter().filter(|t| t.detail > TEXTURE).map(|t| law.at(t.r).abs()).collect();
    let middle = sizes.len() / 2;
    let typical = *sizes.select_nth_unstable_by(middle, f64::total_cmp).1; // `fit` had tiles enough
    let spread = spread - GROWS * (typical - 1.0).max(0.0);
    let outer = tiles.iter().filter(|t| t.detail > TEXTURE && t.r > 0.7).count();
    let enough = |have: usize, least: usize| ((have as f64 - least as f64) / least as f64).clamp(0.0, 1.0);
    let share = calm * enough(n, TILES) * enough(outer, OUTER) * ((DOUBT - spread) / (DOUBT - SPREAD)).min(1.0);
    (share > 0.0 && (LEAST..=FAR * half).contains(&(share * most))).then_some((Part { law: Law { a: share * law.a, b: share * law.b }, share }, scatter))
}

/// Of the scatter of the tiles round the law, how much a tile may read less than the law
/// before the move is held back there.
const SHORT: f64 = 0.5;

/// How much of the law's move to make round each tile of the frame, 1 to 0, in rows of
/// [`Caps::across`]. The law is one curve about the frame's centre, and a lens is not that
/// regular (its axis off the centre, a corner of its own): where the detail of a place itself
/// reads less than the law, moving by the law puts the colour on green's other side. Dense
/// ripples that lay on each other came out teal and red that way, in a corner whose tiles
/// read a third of the law. So no place is moved further than its own tile reads, but for
/// [`SHORT`] of the tiles' scatter, and none at all where the tile reads the other way. A
/// tile without detail enough to say holds nothing back.
struct Caps {
    share: Vec<f32>,
    across: usize,
    down: usize,
}

fn caps(m: &Mosaic, tiles: &[Tile], law: Law, scatter: f64) -> Caps {
    let (across, down) = (m.width / 4 / TILE, m.height / 4 / TILE);
    let mut share = vec![1f32; across * down];
    for t in tiles.iter().filter(|t| t.detail > TEXTURE && t.shift.is_finite() && t.at < across * down) {
        let by_law = law.at(t.r);
        if by_law.abs() > 1e-6 {
            share[t.at] = ((t.shift * by_law.signum() + SHORT * scatter) / by_law.abs()).clamp(0.0, 1.0) as f32;
        }
    }
    Caps { share, across, down }
}

impl Caps {
    /// Hold back the shifts `(sx, sy)` of row `y` of the frame, whose photosites lie at
    /// `px`, `px + 2`, ...: each by the share of the tiles round it.
    fn hold(&self, y: usize, px: usize, sx: &mut [f32], sy: &mut [f32]) {
        if self.across == 0 || self.down == 0 {
            return;
        }
        let v = ((y as f32 + 0.5) / (4 * TILE) as f32 - 0.5).clamp(0.0, self.down as f32 - 1.0);
        let v0 = (v as usize).min(self.down - 1);
        let (v1, fv) = ((v0 + 1).min(self.down - 1), v - v0 as f32);
        let (upper, lower) = (&self.share[v0 * self.across..][..self.across], &self.share[v1 * self.across..][..self.across]);
        if upper.iter().chain(lower).all(|s| *s >= 1.0) {
            return;
        }
        // Between the middles of two tiles side by side the share runs evenly from the one's to
        // the other's; before the first middle and after the last it is theirs.
        let (side, across, n) = ((4 * TILE) as isize, self.across as isize, sx.len());
        let at = |k: isize| {
            let k = k.clamp(0, across - 1) as usize;
            upper[k] * (1.0 - fv) + lower[k] * fv
        };
        // The first photosite of the row at or after column `x`.
        let from = |x: isize| ((x.max(0) as usize + 1).saturating_sub(px) / 2).min(n);
        for k in -1..across {
            let (s0, s1) = (at(k), at(k + 1));
            if s0 >= 1.0 && s1 >= 1.0 {
                continue;
            }
            let x0 = side * k + side / 2;
            let (first, last) = (from(x0), if k == across - 1 { n } else { from(x0 + side) });
            let step = (s1 - s0) * 2.0 / side as f32;
            let base = s0 + (s1 - s0) * ((px + 2 * first) as f32 - x0 as f32 + 0.5) / side as f32;
            for (j, (sx, sy)) in sx[first..last].iter_mut().zip(&mut sy[first..last]).enumerate() {
                let share = base + step * j as f32;
                *sx *= share;
                *sy *= share;
            }
        }
    }
}

/// Half the frame's diagonal, in pixels.
fn half(m: &Mosaic) -> f64 {
    0.5 * (m.width as f64).hypot(m.height as f64)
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
    at.map(|place| fit(&tiles(m, place, &mut Room::default())))
}

/// How far red and blue lie outside green in this frame, each `None` where the frame does not
/// say so clearly.
pub fn measure(m: &Mosaic) -> [Option<Law>; 2] {
    let Some([red, blue]) = places(m) else { return [None, None] };
    let (r, b) = rayon::join(|| law(&tiles(m, red, &mut Room::default()), 1.0, half(m)), || law(&tiles(m, blue, &mut Room::default()), 1.0, half(m)));
    [r.map(|p| p.law), b.map(|p| p.law)]
}

/// The green of every place of a row but its two first and last, as if each were red or blue:
/// `rows` are the rows two above, above, below and two below, from the third place on.
#[inline(always)]
fn green_row_all(all: &mut [f32], here: &[f32], rows: [&[f32]; 4]) {
    let n = all.len();
    let (l2, l, c, r, r2) = (&here[..n], &here[1..n + 1], &here[2..n + 2], &here[3..n + 3], &here[4..n + 4]);
    let [fu, u, d, fd] = rows.map(|v| &v[..n]);
    for i in 0..n {
        let c = c[i];
        let (bend_h, bend_v) = (2.0 * c - l2[i] - r2[i], 2.0 * c - fu[i] - fd[i]);
        let (gh, gv) = (0.5 * (l[i] + r[i]) + 0.25 * bend_h, 0.5 * (u[i] + d[i]) + 0.25 * bend_v);
        let (dh, dv) = ((l[i] - r[i]).abs() + bend_h.abs(), (u[i] - d[i]).abs() + bend_v.abs());
        let both = 0.5 * (gh + gv);
        let flat = if dv < dh { gv } else { both };
        all[i] = if dh < dv { gh } else { flat };
    }
}
wide!(green_row, green_row_all, (all: &mut [f32], here: &[f32], rows: [&[f32]; 4]));

/// Green at every photosite, into `out`: where the filter is red or blue, from the two
/// neighbours along the flatter direction, bent by the photosite's own colour (Hamilton and Adams).
fn green_everywhere(m: &Mosaic, out: &mut [f32]) {
    let (w, h) = (m.width, m.height);
    out.par_chunks_mut(w).enumerate().for_each_init(Vec::new, |all: &mut Vec<f32>, (y, out)| {
        let row = |dy: isize| &m.data[mirror(y as isize + dy, h) * w..][..w];
        let (far_up, up, here, down, far_down) = (row(-2), row(-1), row(0), row(1), row(2));
        let first = (0..2).find(|x| m.cfa.at(*x, y) != 1).unwrap_or(0);
        if w >= 8 {
            // Away from the borders: the green of every place as if it were red or blue,
            // which the compiler works out many at a time, and of those every second kept.
            let n = w - 4;
            all.resize(n, 0.0);
            green_row(all, here, [&far_up[2..n + 2], &up[2..n + 2], &down[2..n + 2], &far_down[2..n + 2]]);
            out.copy_from_slice(here);
            out[2..n + 2].iter_mut().zip(&*all).skip(first).step_by(2).for_each(|(o, v)| *o = *v);
        } else {
            out.copy_from_slice(here);
        }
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
            if !(w >= 8 && x >= 2 && x + 2 < w) {
                let col = |dx: isize| here[mirror(x as isize + dx, w)];
                out[x] = one(x, col(-2), col(-1), col(1), col(2));
            }
        }
    });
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

/// The shifts of a row of a colour's photosites along x and y, in pixels; both nothing where
/// the shift is too small to make. `of` is the first photosite's x, the centre's x, the row's
/// distance from the centre, and the law per pixel (`a + b r²` of the distance).
#[inline(always)]
fn moved_row_all(sx: &mut [f32], sy: &mut [f32], [px, cx, ry, a, b]: [f32; 5]) {
    for (i, (sx, sy)) in sx.iter_mut().zip(sy.iter_mut()).enumerate() {
        let rx = (px + (2 * i) as i32 as f32) - cx;
        let r2 = rx * rx + ry * ry;
        let s = a + b * r2;
        let size = s.abs() * r2.sqrt();
        let part = ((size - NOTHING) / (WHOLE - NOTHING)).min(1.0);
        let made = size > NOTHING;
        (*sx, *sy) = (if made { part * s * rx } else { 0.0 }, if made { part * s * ry } else { 0.0 });
    }
}
wide!(moved_row, moved_row_all, (sx: &mut [f32], sy: &mut [f32], of: [f32; 5]));

/// Where in the green plane the light of each photosite of a row came from: the place of the
/// first of the four greens round it (`at`) and how far along x and y it lies between them.
/// `of` is the first photosite's x, the row's y, and the last column and row.
#[inline(always)]
fn from_row_all(at: &mut [u32], fx: &mut [f32], fy: &mut [f32], sx: &[f32], sy: &[f32], [px, y, right, bottom]: [f32; 4]) {
    let (w, h) = (right as i32 + 1, bottom as i32 + 1);
    for (i, ((at, (fx, fy)), (sx, sy))) in at.iter_mut().zip(fx.iter_mut().zip(fy.iter_mut())).zip(sx.iter().zip(sy)).enumerate() {
        let x = px + (2 * i) as i32 as f32;
        let (u, v) = ((x + sx).max(0.0).min(right), (y + sy).max(0.0).min(bottom));
        let (x0, y0) = ((u as i32).min(w - 2), (v as i32).min(h - 2));
        (*fx, *fy) = (u - x0 as f32, v - y0 as f32);
        *at = (y0 * w + x0) as u32;
    }
}
wide!(from_row, from_row_all, (at: &mut [u32], fx: &mut [f32], fy: &mut [f32], sx: &[f32], sy: &[f32], of: [f32; 4]));

/// Where among the colour's own photosites each value of a row is read: the second of the four
/// columns and rows (`at`), and the four weights along x and along y (`k`). `of` is the row's
/// number and the last column and row of the colour's photosites.
#[inline(always)]
fn to_row_all(at: [&mut [u32]; 2], k: [&mut [f32]; 8], sx: &[f32], sy: &[f32], [j, right, bottom]: [f32; 3]) {
    let (pw, ph) = (right as i32 + 1, bottom as i32 + 1);
    let n = sx.len();
    let [i0, j0] = at.map(|v| &mut v[..n]);
    let [x0, x1, x2, x3, y0, y1, y2, y3] = k.map(|v| &mut v[..n]);
    let sy = &sy[..n];
    for i in 0..n {
        let (u, v) = ((i as i32 as f32 - 0.5 * sx[i]).max(0.0).min(right), (j - 0.5 * sy[i]).max(0.0).min(bottom));
        let (a, b) = ((u as i32).min(pw - 2), (v as i32).min(ph - 2));
        let (kx, ky) = (cubic(u - a as f32), cubic(v - b as f32));
        (i0[i], j0[i]) = (a as u32, b as u32);
        (x0[i], x1[i], x2[i], x3[i]) = (kx[0], kx[1], kx[2], kx[3]);
        (y0[i], y1[i], y2[i], y3[i]) = (ky[0], ky[1], ky[2], ky[3]);
    }
}
wide!(to_row, to_row_all, (at: [&mut [u32]; 2], k: [&mut [f32]; 8], sx: &[f32], sy: &[f32], of: [f32; 3]));

/// Photosites taken together where their light came from places side by side.
const RUN: usize = 8;

/// What [`runs::new`] reads: all start at the run's first photosite.
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
struct Read<'a> {
    /// The row itself and its green, every second place.
    here: &'a [f32],
    green: &'a [f32],
    /// The two rows of the colour's own photosites round where the values come from, every
    /// second place.
    own: [&'a [f32]; 2],
    /// The four rows of what the colour holds more than green, from one place before.
    over: [&'a [f32]; 4],
    /// The weights along x and along y, and the shifts.
    kx: [&'a [f32]; 4],
    ky: [&'a [f32]; 4],
    shift: [&'a [f32]; 2],
}

/// Whether this CPU works out runs of photosites together ([`runs`]).
fn has_runs() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// [`RUN`] photosites at once, each worked out as the single one in [`shift`] is: the same
/// sums in the same order and nothing fused, so the same values.
#[cfg(target_arch = "x86_64")]
mod runs {
    use super::{Read, BRIGHT, RUN};
    use std::arch::x86_64::*;

    /// Every second of sixteen values, from the first (`ODD` = false) or the second.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn alternate<const ODD: bool>(v: &[f32]) -> __m256 {
        let v = &v[..2 * RUN];
        // SAFETY: sixteen values are there.
        let (a, b) = unsafe { (_mm256_loadu_ps(v.as_ptr()), _mm256_loadu_ps(v.as_ptr().add(RUN))) };
        let mixed = if ODD { _mm256_shuffle_ps::<0b11_01_11_01>(a, b) } else { _mm256_shuffle_ps::<0b10_00_10_00>(a, b) };
        _mm256_castpd_ps(_mm256_permute4x64_pd::<0b11_01_10_00>(_mm256_castps_pd(mixed)))
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn eight(v: &[f32]) -> __m256 {
        let v = &v[..RUN];
        // SAFETY: eight values are there.
        unsafe { _mm256_loadu_ps(v.as_ptr()) }
    }

    /// What each photosite of a run holds more than the green of the place its light came
    /// from. `here` starts at the first photosite, `greens` at the first green of the upper
    /// and of the lower row; sixteen values of each are read.
    #[target_feature(enable = "avx2")]
    pub fn over(over: &mut [f32], here: &[f32], greens: [&[f32]; 2], fx: &[f32], fy: &[f32]) {
        let (fx, fy, one) = (eight(fx), eight(fy), _mm256_set1_ps(1.0));
        let (left, top) = (_mm256_sub_ps(one, fx), _mm256_sub_ps(one, fy));
        let row = |g: &[f32]| _mm256_add_ps(_mm256_mul_ps(alternate::<false>(g), left), _mm256_mul_ps(alternate::<true>(g), fx));
        let there = _mm256_add_ps(_mm256_mul_ps(row(greens[0]), top), _mm256_mul_ps(row(greens[1]), fy));
        let over = &mut over[..RUN];
        // SAFETY: eight values are there.
        unsafe { _mm256_storeu_ps(over.as_mut_ptr(), _mm256_sub_ps(alternate::<false>(here), there)) };
    }

    /// The new values of a run of photosites.
    #[target_feature(enable = "avx2")]
    pub fn new(new: &mut [f32], of: &Read) {
        let old = alternate::<false>(of.here);
        let four = [alternate::<false>(of.own[0]), alternate::<false>(&of.own[0][2..]), alternate::<false>(of.own[1]), alternate::<false>(&of.own[1][2..])];
        // As `f32::min` and `max` give wherever the four are numbers, which is where they count.
        let low = four.iter().fold(old, |l, v| _mm256_min_ps(l, *v));
        let high = four.iter().fold(old, |h, v| _mm256_max_ps(h, *v));
        let kx = of.kx.map(|v| eight(v));
        let line = |row: &[f32]| {
            let tap = |i: usize| _mm256_mul_ps(kx[i], eight(&row[i..]));
            _mm256_add_ps(_mm256_add_ps(_mm256_add_ps(tap(0), tap(1)), tap(2)), tap(3))
        };
        let mut more = _mm256_setzero_ps();
        for (ky, row) in of.ky.iter().zip(of.over) {
            more = _mm256_add_ps(more, _mm256_mul_ps(eight(ky), line(row)));
        }
        let moved = _mm256_add_ps(alternate::<false>(of.green), more);
        let held = _mm256_blendv_ps(moved, low, _mm256_cmp_ps::<_CMP_LT_OQ>(moved, low));
        let held = _mm256_blendv_ps(held, high, _mm256_cmp_ps::<_CMP_GT_OQ>(held, high));
        let (zero, endless) = (_mm256_setzero_ps(), _mm256_set1_ps(f32::INFINITY));
        let size = |v: __m256| _mm256_andnot_ps(_mm256_set1_ps(-0.0), v);
        // Not below infinity: endless, or no number.
        let wild = |v: __m256| _mm256_cmp_ps::<_CMP_NLT_UQ>(size(v), endless);
        let still = _mm256_and_ps(_mm256_cmp_ps::<_CMP_EQ_OQ>(eight(of.shift[0]), zero), _mm256_cmp_ps::<_CMP_EQ_OQ>(eight(of.shift[1]), zero));
        let mut keep = _mm256_or_ps(still, _mm256_cmp_ps::<_CMP_GT_OQ>(high, _mm256_set1_ps(BRIGHT)));
        keep = _mm256_or_ps(keep, _mm256_cmp_ps::<_CMP_NLE_UQ>(low, high));
        for v in four {
            keep = _mm256_or_ps(keep, wild(v));
        }
        keep = _mm256_or_ps(keep, wild(moved));
        let new = &mut new[..RUN];
        // SAFETY: eight values are there.
        unsafe { _mm256_storeu_ps(new.as_mut_ptr(), _mm256_blendv_ps(held, old, keep)) };
    }
}

/// Move the colour at `(px, py)` by `law`, so that it lies on `green`. `room` is memory to
/// work in, half as long as `green`; what is in it does not matter.
fn shift(m: &mut Mosaic, green: &[f32], (px, py): (usize, usize), law: Law, caps: &Caps, room: &mut [f32], runs: bool) {
    let (w, h) = (m.width, m.height);
    let (pw, ph) = ((w - px).div_ceil(2), (h - py).div_ceil(2));
    // Places are counted in 32 bits below; no sensor has two thousand million photosites.
    if pw < 2 || ph < 2 || !(law.a.is_finite() && law.b.is_finite()) || m.data.len() > i32::MAX as usize {
        return;
    }
    let (cx, cy, half) = ((w as f32 - 1.0) / 2.0, (h as f32 - 1.0) / 2.0, 0.5 * (w as f32).hypot(h as f32));
    let (a, b) = (law.a as f32 / half, law.b as f32 / (half * half * half));
    // The shifts of one row of the colour's photosites, in pixels along x and y; both nothing
    // where the shift is too small to make. A row at a time, here and below, so that what
    // can be is worked out many photosites at once.
    let moved = |j: usize, sx: &mut [f32], sy: &mut [f32]| {
        moved_row(sx, sy, [px as f32, cx, (py + 2 * j) as f32 - cy, a, b]);
        caps.hold(py + 2 * j, px, sx, sy);
    };
    let (over, new) = room.split_at_mut(pw * ph);
    let new = &mut new[..pw * ph];
    // What each photosite of the colour holds more than the green of the place its light came
    // from.
    over.par_chunks_mut(pw).enumerate().for_each_init(
        || (vec![0u32; pw], [(); 4].map(|_| vec![0f32; pw])),
        |(at, [sx, sy, fx, fy]), (j, over)| {
            let y = py + 2 * j;
            moved(j, sx, sy);
            from_row(at, fx, fy, sx, sy, [px as f32, y as f32, w as f32 - 1.0, h as f32 - 1.0]);
            let here = &m.data[y * w..][..w];
            let one = |i: usize| {
                let (fx, fy) = (fx[i], fy[i]);
                let g = &green[at[i] as usize..][..w + 2];
                let there = (g[0] * (1.0 - fx) + g[1] * fx) * (1.0 - fy) + (g[w] * (1.0 - fx) + g[w + 1] * fx) * fy;
                here[px + 2 * i] - there
            };
            let mut i = 0;
            while i < pw {
                // Mostly the light of neighbours came from neighbours, and a run of them is
                // worked out together; where the shift steps over a photosite, one by one.
                let first = at[i] as usize;
                let side_by_side = runs
                    && px + 2 * (i + RUN) <= w
                    && first + w + 2 * RUN <= green.len()
                    && at[i..i + RUN].iter().enumerate().all(|(k, v)| *v as usize == first + 2 * k);
                #[cfg(target_arch = "x86_64")]
                if side_by_side {
                    // SAFETY: `runs` is set only where the CPU has what this needs.
                    unsafe { runs::over(&mut over[i..], &here[px + 2 * i..], [&green[first..], &green[first + w..]], &fx[i..], &fy[i..]) };
                    i += RUN;
                    continue;
                }
                let _ = side_by_side;
                over[i] = one(i);
                i += 1;
            }
        },
    );
    let (data, over) = (&m.data, &*over);
    new.par_chunks_mut(pw).enumerate().for_each_init(
        || ([(); 2].map(|_| vec![0u32; pw]), [(); 10].map(|_| vec![0f32; pw])),
        |([i0, j0], [sx, sy, k @ ..]), (j, new)| {
            let y = py + 2 * j;
            moved(j, sx, sy);
            to_row([&mut i0[..], &mut j0[..]], k.each_mut().map(|v| &mut v[..]), sx, sy, [j as f32, pw as f32 - 1.0, ph as f32 - 1.0]);
            let (here, green) = (&data[y * w..][..w], &green[y * w..][..w]);
            let [x0, x1, x2, x3, y0, y1, y2, y3] = &*k;
            let one = |i: usize| -> f32 {
                let x = px + 2 * i;
                let old = here[x];
                if sx[i] == 0.0 && sy[i] == 0.0 {
                    return old;
                }
                let (i0, j0) = (i0[i] as usize, j0[i] as usize);
                // The colour's own photosites round the place its value comes from.
                let c = &data[(py + 2 * j0) * w + px + 2 * i0..][..2 * w + 3];
                let four = [c[0], c[2], c[2 * w], c[2 * w + 2]];
                let (low, high) = four.iter().fold((old, old), |(l, h), v| (l.min(*v), h.max(*v)));
                // Beside anything clipped the colour says nothing of the green there; nor does
                // a value that is no number.
                if high > BRIGHT || !(low <= high) || four.iter().any(|v| !v.is_finite()) {
                    return old;
                }
                let (kx, ky) = ([x0[i], x1[i], x2[i], x3[i]], [y0[i], y1[i], y2[i], y3[i]]);
                let mut more = 0f32;
                if i0 >= 1 && i0 + 2 < pw && j0 >= 1 && j0 + 2 < ph {
                    let mut line = [0f32; 4];
                    for (dj, line) in line.iter_mut().enumerate() {
                        let row: &[f32; 4] = over[(j0 + dj - 1) * pw + i0 - 1..][..4].try_into().unwrap();
                        *line = kx[0] * row[0] + kx[1] * row[1] + kx[2] * row[2] + kx[3] * row[3];
                    }
                    more = more + ky[0] * line[0] + ky[1] * line[1] + ky[2] * line[2] + ky[3] * line[3];
                } else {
                    for (dj, ky) in ky.iter().enumerate() {
                        let row = &over[mirror(j0 as isize + dj as isize - 1, ph) * pw..][..pw];
                        let line: f32 = if i0 >= 1 && i0 + 2 < pw {
                            kx.iter().zip(&row[i0 - 1..]).map(|(k, v)| k * v).sum()
                        } else {
                            kx.iter().enumerate().map(|(di, k)| k * row[mirror(i0 as isize + di as isize - 1, pw)]).sum()
                        };
                        more += ky * line;
                    }
                }
                // Never beyond what the colour itself read there: green's detail may shape the
                // value between them, not invent a new one.
                let new = green[x] + more;
                if new.is_finite() { new.clamp(low, high) } else { old }
            };
            let mut i = 0;
            while i < pw {
                // As above: a run of photosites whose values come from places side by side,
                // none of them at the border, together.
                let (a, b) = (i0[i] as usize, j0[i] as usize);
                let side_by_side = runs
                    && px + 2 * (i + RUN) <= w
                    && b >= 1
                    && b + 2 < ph
                    && a >= 1
                    && a + RUN + 1 < pw
                    && i0[i..i + RUN].iter().zip(&j0[i..i + RUN]).enumerate().all(|(k, (c, r))| *c as usize == a + k && *r as usize == b);
                #[cfg(target_arch = "x86_64")]
                if side_by_side {
                    let own = (py + 2 * b) * w + px + 2 * a;
                    let rows = [b - 1, b, b + 1, b + 2].map(|r| &over[r * pw + a - 1..]);
                    let read = Read {
                        here: &here[px + 2 * i..],
                        green: &green[px + 2 * i..],
                        own: [&data[own..], &data[own + 2 * w..]],
                        over: rows,
                        kx: [&x0[i..], &x1[i..], &x2[i..], &x3[i..]],
                        ky: [&y0[i..], &y1[i..], &y2[i..], &y3[i..]],
                        shift: [&sx[i..], &sy[i..]],
                    };
                    // SAFETY: `runs` is set only where the CPU has what this needs.
                    unsafe { runs::new(&mut new[i..], &read) };
                    i += RUN;
                    continue;
                }
                let _ = side_by_side;
                new[i] = one(i);
                i += 1;
            }
        },
    );
    let new = &*new;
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

/// What [`align`] is to move: for red, and where there is anything to do for blue, the
/// place of the colour in the pattern, the law and how much of it is held back where.
pub(crate) struct Plan {
    red: Colour,
    blue: Option<Colour>,
}

type Colour = ((usize, usize), Part, Caps);

/// Move red, and with it blue, onto green where the frame says clearly that they lie apart;
/// `calm` (1 = a clean frame, see [`calm`]) scales what is done. Returns what was moved.
///
/// Blue is moved only where red is, and by [`BLUE`] of its reading: where red is moved alone
/// and both lay outside green, a soft purple seam turns into a harder blue one.
pub fn align(m: &mut Mosaic, calm: f64) -> Moved {
    plan(m, calm).map_or_else(Moved::default, |p| p.carry_out(m, &mut Vec::new()))
}

/// The first half of [`align`], which only reads the frame; `None` where nothing is to move.
pub(crate) fn plan(m: &Mosaic, calm: f64) -> Option<Plan> {
    let [red_at, blue_at] = places(m)?;
    let mut kept = Room::default();
    let read = tiles(m, red_at, &mut kept);
    let (red, scatter) = scattered(&read, calm, half(m))?;
    let red_caps = caps(m, &read, red.law, scatter);
    let read = tiles(m, blue_at, &mut kept);
    let blue = scattered(&read, calm, half(m)).map(|(p, scatter)| {
        let part = Part { law: Law { a: BLUE * p.law.a, b: BLUE * p.law.b }, ..p };
        (blue_at, part, caps(m, &read, part.law, scatter))
    });
    Some(Plan { red: (red_at, red, red_caps), blue })
}

impl Plan {
    /// The second half. `memory` is used to work in and made long enough; what is in it does not
    /// matter.
    pub(crate) fn carry_out(&self, m: &mut Mosaic, memory: &mut Vec<f32>) -> Moved {
        let n = m.data.len();
        // Green, and twice a colour's photosites.
        let most = n + 2 * m.width.div_ceil(2) * m.height.div_ceil(2);
        if memory.len() < most {
            *memory = vec![0f32; most];
        }
        let (green, room) = memory.split_at_mut(n);
        green_everywhere(m, green);
        for (at, part, caps) in [Some(&self.red), self.blue.as_ref()].into_iter().flatten() {
            shift(m, green, *at, part.law, caps, room, has_runs());
        }
        Moved { red: Some(self.red.1), blue: self.blue.as_ref().map(|b| b.1) }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const BAYER: Cfa = Cfa::Bayer([0, 1, 1, 2]);

    /// Soft blobs of many colours, red drawn `red` times and blue `blue` times the size of green.
    pub(crate) fn scene(w: usize, h: usize, cfa: Cfa, red: f32, blue: f32) -> Mosaic {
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
                let t = tiles(&m, place, &mut Room::default());
                let outer: Vec<(f64, f64)> = t.iter().filter(|t| t.r > 0.6 && t.detail > TEXTURE).map(|t| (t.shift, left * 0.001 * half * t.r)).collect();
                let off = outer.iter().map(|(shift, due)| shift - due).sum::<f64>() / outer.len() as f64;
                assert!(outer.len() > 20 && off.abs() < 0.2, "{pattern:?}: {name} {off} px from where it should be now, in {} tiles", outer.len());
            }
        }
    }

    /// Fine detail (blobs some 8 pixels across, which a difference of neighbours takes for
    /// flatter than it is) is read as far out as it is: red drawn 0.1 % larger, 1.56 px in
    /// the corners, to a tenth of that.
    #[test]
    fn fine_detail_reads_the_shift_it_has() {
        let (w, h) = (2400, 2000);
        let (cx, cy, half) = ((w as f32 - 1.0) / 2.0, (h as f32 - 1.0) / 2.0, 0.5 * (w as f64).hypot(h as f64));
        let light = |x: f32, y: f32| -> f32 {
            let (u, v) = (0.071 * x + 0.026 * y, 0.061 * y - 0.021 * x);
            let cell = (u.floor() as i32 * 31 + v.floor() as i32 * 17).rem_euclid(7) as f32 / 7.0;
            let (fu, fv) = (u - u.floor() - 0.5, v - v.floor() - 0.5);
            0.08 + 0.5 * (1.0 - (fu * fu + fv * fv) * 5.0).clamp(0.0, 1.0) * (0.4 + 0.6 * cell)
        };
        let mut m = scene(w, h, BAYER, 1.0, 1.0);
        for i in 0..w * h {
            let (x, y) = ((i % w) as f32, (i / w) as f32);
            let c = m.cfa.at(i % w, i / w);
            let size = [1.0 / 1.001, 1.0, 1.0][c];
            // Each photosite takes in the light of its whole square.
            let seen = (0..16).map(|k| light(cx + (x + (k % 4) as f32 / 4.0 - 0.375 - cx) * size, cy + (y + (k / 4) as f32 / 4.0 - 0.375 - cy) * size)).sum::<f32>() / 16.0;
            m.data[i] = seen / m.wb[c];
        }
        let (red, ..) = study(&m)[0].expect("tiles enough");
        let due = -0.001 * half;
        assert!((red.at(1.0) / due - 1.0).abs() < 0.1, "red read {:.2} px in the corners for {due:.2}", red.at(1.0));
    }

    /// A lens is not as regular as one law for the frame: in a corner where red lies on green
    /// while the rest of the frame has it 0.15 % larger, red stays on green. (Moved by the law
    /// it ended some 2 px on the other side.)
    #[test]
    fn a_corner_that_reads_nothing_is_not_moved_past_green() {
        let (w, h) = (2400, 2000);
        let (mut m, level) = (scene(w, h, BAYER, 1.0015, 1.0), scene(w, h, BAYER, 1.0, 1.0));
        for y in 1408..h {
            m.data[y * w..][..640].copy_from_slice(&level.data[y * w..][..640]);
        }
        let [red_at, _] = places(&m).unwrap();
        // The tiles that lie wholly in that corner.
        let across = w / 4 / TILE;
        let mean = |m: &Mosaic| {
            let read: Vec<f64> = tiles(m, red_at, &mut Room::default()).iter().filter(|t| t.detail > TEXTURE && t.at % across < 4 && t.at / across >= 12).map(|t| t.shift).collect();
            assert!(read.len() >= 6, "{} tiles in the corner", read.len());
            read.iter().sum::<f64>() / read.len() as f64
        };
        let before = mean(&m);
        let moved = align(&mut m, 1.0).red.expect("the rest of the frame says so clearly");
        assert!(moved.law.at(0.9).abs() > 1.5, "{moved:?}");
        let after = mean(&m);
        assert!(before.abs() < 0.1 && after.abs() < 0.2, "red lay {before:.2} px from green in the corner and ended {after:.2} px from it");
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

    /// Photosites worked out eight at a time come out bit for bit as one by one, clipped
    /// places, values that are no numbers and odd frame sizes included.
    #[test]
    fn runs_of_photosites_come_out_as_one_by_one() {
        for (w, h, law) in [(2400, 2000, Law { a: -1.3, b: -0.9 }), (1203, 997, Law { a: 0.4, b: 3.1 }), (611, 420, Law { a: 3.9, b: 0.0 })] {
            let mut m = scene(w, h, BAYER, 1.0015, 0.999);
            for (n, v) in [(5 * w + 7, f32::NAN), (300 * w + 100, f32::NAN), (301 * w + 101, f32::INFINITY), (200 * w + 301, 0.97), (202 * w + 304, -0.0)] {
                m.data[n] = v;
            }
            let mut green = vec![0f32; w * h];
            green_everywhere(&m, &mut green);
            let moved = |runs: bool| {
                let (mut m, mut room) = (m.clone(), vec![f32::NAN; 2 * w.div_ceil(2) * h.div_ceil(2)]);
                for at in places(&m).unwrap() {
                    shift(&mut m, &green, at, law, &Caps { share: Vec::new(), across: 0, down: 0 }, &mut room, runs);
                }
                m.data.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
            };
            assert!(moved(false) != m.data.iter().map(|v| v.to_bits()).collect::<Vec<_>>());
            assert!(moved(has_runs()) == moved(false), "{w}x{h}");
        }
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

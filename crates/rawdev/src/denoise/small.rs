//! The engine's own network: a small U-shape on the mosaic itself, trained on real noisy/clean
//! pairs after stabilisation (`crates/rawdev/train/`). Because every frame reaches it with
//! noise of standard deviation 1, one set of weights serves every camera and ISO.
//!
//! It answers with the noise, not the picture: an untrained or unsure network changes nothing.

use super::layers::{leak, Conv, Field, Level, Lists, Step};
use super::utnet::half;
use crate::Cfa;
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

/// Tile side in photosites (a multiple of 16 for Bayer and 24 for X-Trans) and what two
/// neighbouring tiles share.
pub(crate) const TILE: usize = 768;
pub(crate) const SHARED: usize = 96;
/// Outermost photosites of a tile, which saw nothing beyond it.
pub(crate) const TRIM: isize = 8;
/// The pattern the weights were trained on starts on this colour row.
const BAYER: [[u8; 6]; 6] = {
    let (a, b) = ([0, 1, 0, 1, 0, 1], [1, 2, 1, 2, 1, 2]);
    [a, b, a, b, a, b]
};
const XTRANS: [[u8; 6]; 6] = [
    [1, 1, 0, 1, 1, 2],
    [1, 1, 2, 1, 1, 0],
    [2, 0, 1, 0, 2, 1],
    [1, 1, 2, 1, 1, 0],
    [1, 1, 0, 1, 1, 2],
    [0, 2, 1, 2, 0, 1],
];

/// Two convolutions with a ReLU between, added to what went in.
struct Block(Conv, Conv);

impl Block {
    /// In place. What the ReLU leaves is mostly zero, so it is kept as lists only.
    ///
    /// The second convolution follows one row behind the first, while that row's lists and
    /// its own row of `x` are still in the cache; the first has read a row of `x` for the last
    /// time when the second writes it.
    fn run(&self, level: Level, x: &mut Field, lists: &mut Lists, row: &mut [f32]) {
        let (w, h, pw) = (x.w, x.h, x.w + 2);
        let row = &mut row[..w * self.0.stride().max(self.1.stride())];
        let second = |y: usize, x: &mut Field, lists: &Lists, row: &mut [f32]| {
            let row = &mut row[..w * self.1.stride()];
            self.1.listed_row(level, lists, y * pw, row);
            x.row(y).iter_mut().zip(row.iter()).for_each(|(x, v)| *x += *v);
        };
        lists.begin(pw, h + 2, self.0.outputs(), self.1.scale());
        lists.empty(pw + 1);
        for y in 0..h {
            self.0.same_row(level, x, y, &mut row[..w * self.0.stride()]);
            lists.push(level, &row[..w * self.0.stride()], self.0.stride());
            lists.empty(2);
            if y > 0 {
                second(y - 1, x, lists, row);
            }
        }
        lists.empty(pw - 1);
        if h > 0 {
            second(h - 1, x, lists, row);
        }
    }
}

/// What one tile needs to run, made once per thread and frame.
struct Bench {
    /// What the network reads, then its three sizes.
    x: Field,
    at: [Field; 3],
    lists: Lists,
    row: Vec<f32>,
}

pub struct Small {
    /// Photosites per side that become one pixel of the network: 4 (Bayer) or 6 (X-Trans).
    cell: usize,
    head: Conv,
    tail: Conv,
    halve: [Conv; 2],
    double: [Conv; 2],
    /// Down at 1, 1/2; the bottom; up at 1/2, 1.
    blocks: [Vec<Block>; 5],
}

/// Weight files that ship with the engine, one per kind of sensor.
const BUILT_IN: &[&[u8]] = &[include_bytes!("../../denoise_bayer.bin"), include_bytes!("../../denoise_xtrans.bin")];

/// The network that comes with the engine for this pattern.
pub fn built_in(cfa: &Cfa) -> Option<&'static Small> {
    static NETS: OnceLock<Vec<Small>> = OnceLock::new();
    NETS.get_or_init(|| BUILT_IN.iter().filter_map(|b| Small::read(b).ok()).collect()).iter().find(|n| n.suits(cfa))
}

/// What the network reads: a stabilised frame (noise 1), and for every photosite the
/// stabilised value of full scale (so 1 / it is how large noise is beside white).
pub(crate) struct Input<'a> {
    pub width: usize,
    pub height: usize,
    pub cfa: Cfa,
    pub stable: &'a [f32],
    pub range: f32,
    pub unit: Option<&'a [f32]>,
    /// How much of the answer is wanted at each photosite.
    pub share: &'a [f32],
    /// Read before each round of tiles.
    pub stop: crate::Stop<'a>,
}

/// The tiles of a frame.
pub(crate) struct Tiles {
    /// Where columns and rows of tiles begin.
    xs: Vec<isize>,
    ys: Vec<isize>,
    /// Of every tile, row after row, whether its answer is asked for.
    wanted: Vec<bool>,
    /// The first photosites of those that are.
    pub at: Vec<(isize, isize)>,
    /// Photosites after which the filters repeat.
    pub period: usize,
}

/// The network's layers, to be run elsewhere.
#[cfg(feature = "gpu")]
pub(crate) struct Layers<'a> {
    pub head: &'a Conv,
    pub tail: &'a Conv,
    pub halve: &'a [Conv; 2],
    pub double: &'a [Conv; 2],
    pub blocks: [Vec<(&'a Conv, &'a Conv)>; 5],
}

impl Small {
    /// `CPN1`, u32 3 (Bayer) or 4 (X-Trans), u32 channels ×3, u32 blocks ×5, then the tensors
    /// as half floats in the order the training script lists them.
    pub fn read(bytes: &[u8]) -> Result<Small, String> {
        let word = |i: usize| bytes.get(4 + 4 * i..8 + 4 * i).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
        if bytes.get(..4) != Some(b"CPN1") || bytes.len() < 40 {
            return Err("not a network file".into());
        }
        let cell = match word(0) {
            3 => 4,
            4 => 6,
            _ => return Err("another kind of network".into()),
        };
        let c = [word(1), word(2), word(3)];
        let n: Vec<usize> = (4..9).map(word).collect();
        if c.iter().any(|c| !(1..=1024).contains(c)) || n.iter().any(|n| *n > 64) {
            return Err("implausible network".into());
        }
        let mut rest = bytes[40..].chunks_exact(2).map(|b| half(u16::from_le_bytes([b[0], b[1]])));
        let mut conv = |step: Step, side: usize, i: usize, o: usize| -> Result<Conv, String> {
            let w: Vec<f32> = rest.by_ref().take(side * side * i * o).collect();
            let b: Vec<f32> = rest.by_ref().take(o).collect();
            Conv::new(step, side, i, o, &w, &b).ok_or_else(|| "the network file is damaged".to_string())
        };
        let cells = cell * cell;
        let head = conv(Step::Same, 3, 2 * cells + 1, c[0])?;
        let tail = conv(Step::Same, 3, c[0], cells)?;
        let halve = [conv(Step::Halve, 2, c[0], c[1])?, conv(Step::Halve, 2, c[1], c[2])?];
        let double = [conv(Step::Same, 1, c[2], 4 * c[1])?, conv(Step::Same, 1, c[1], 4 * c[0])?];
        let mut blocks: [Vec<Block>; 5] = Default::default();
        for (l, b) in blocks.iter_mut().enumerate() {
            let k = c[[0, 1, 2, 1, 0][l]];
            for _ in 0..n[l] {
                b.push(Block(conv(Step::Same, 3, k, k)?, conv(Step::Same, 3, k, k)?.listed()));
            }
        }
        if rest.next().is_some() {
            return Err("the network file is too long".into());
        }
        Ok(Small { cell, head, tail, halve, double, blocks })
    }

    /// Does it read this filter pattern?
    pub fn suits(&self, cfa: &Cfa) -> bool {
        self.origin(cfa).is_some()
    }

    /// How far left of and above the frame the trained pattern starts.
    pub(crate) fn origin(&self, cfa: &Cfa) -> Option<(usize, usize)> {
        let trained = match cfa {
            Cfa::Bayer(_) if self.cell == 4 => &BAYER,
            Cfa::XTrans(_) if self.cell == 6 => &XTRANS,
            _ => return None,
        };
        (0..36).map(|i| (i % 6, i / 6)).find(|(ox, oy)| {
            (0..36).all(|i| cfa.at(i % 6, i / 6) == trained[(i / 6 + oy) % 6][(i % 6 + ox) % 6] as usize)
        })
    }

    /// Where the tiles lie, and which of them are asked for; `None` if none is, or if the network
    /// was trained for other sensors.
    pub(crate) fn tiles(&self, f: &Input) -> Option<Tiles> {
        self.tiles_where(&f.cfa, [f.width, f.height], |xs, mut ys| ys.any(|y| f.share[y * f.width..][xs.clone()].iter().any(|s| *s > 0.0)))
    }

    /// [`Small::tiles`] for a frame of `[w, h]`; `asks` tells whether anything in the part
    /// `(columns, rows)` of it is asked for.
    pub(crate) fn tiles_where(&self, cfa: &Cfa, [w, h]: [usize; 2], asks: impl Fn(Range<usize>, Range<usize>) -> bool) -> Option<Tiles> {
        let (ox, oy) = self.origin(cfa)?;
        let period = if self.cell == 4 { 2 } else { 6 };
        let starts = |n: usize, o: usize| -> Vec<isize> {
            let mut v = vec![-(o as isize) - 2 * period as isize * 6];
            while v[v.len() - 1] + (TILE as isize) - TRIM < n as isize {
                v.push(v[v.len() - 1] + (TILE - SHARED) as isize);
            }
            v
        };
        let (xs, ys) = (starts(w, ox), starts(h, oy));
        let tiles: Vec<(isize, isize)> = ys.iter().flat_map(|y| xs.iter().map(move |x| (*x, *y))).collect();
        // Patches do the rest: tiles where the answer has no share are skipped.
        let wanted = |t: &(isize, isize)| {
            let cut = |a: isize, n: usize| (a.max(0) as usize).min(n)..((a + TILE as isize).max(0) as usize).min(n);
            asks(cut(t.0, w), cut(t.1, h))
        };
        let wanted: Vec<bool> = tiles.iter().map(wanted).collect();
        let at: Vec<(isize, isize)> = tiles.into_iter().zip(&wanted).filter(|(_, w)| **w).map(|(t, _)| t).collect();
        (!at.is_empty()).then_some(Tiles { xs, ys, wanted, at, period })
    }

    #[cfg(feature = "gpu")]
    pub(crate) fn cell(&self) -> usize {
        self.cell
    }

    #[cfg(feature = "gpu")]
    pub(crate) fn layers(&self) -> Layers<'_> {
        let blocks = std::array::from_fn(|l| self.blocks[l].iter().map(|b| (&b.0, &b.1)).collect());
        Layers { head: &self.head, tail: &self.tail, halve: &self.halve, double: &self.double, blocks }
    }

    /// The clean stabilised frame wherever `share` is above 0; `None` if that is nowhere, or if
    /// it was trained for other sensors.
    pub(crate) fn clean(&self, f: &Input) -> Option<Vec<f32>> {
        let Tiles { xs, ys, wanted, at: tiles, period } = self.tiles(f)?;
        let (w, h) = (f.width, f.height);
        let mean = local_mean(f);
        let sum = vec![0f32; w * h];
        let ramp = |i: isize| {
            let edge = (i.min(TILE as isize - 1 - i) - TRIM).max(0) as f32 + 0.5;
            (edge / (SHARED as isize - 2 * TRIM) as f32).min(1.0)
        };
        let ramps: Vec<f32> = (0..TILE as isize).map(ramp).collect();
        // Tiles finish in any order and are added in their own, so that the sums round the
        // same way however many threads there are.
        struct Sums {
            next: usize,
            waiting: BTreeMap<usize, Vec<f32>>,
            sum: Vec<f32>,
        }
        let sums = Mutex::new(Sums { next: 0, waiting: BTreeMap::new(), sum });
        let benches: Mutex<Vec<Bench>> = Mutex::new(Vec::new());
        let stopped = AtomicBool::new(false);
        let level = Level::here();
        tiles.par_iter().enumerate().with_max_len(1).for_each(|(i, t)| {
            if stopped.load(Ordering::Relaxed) || (f.stop)() {
                return stopped.store(true, Ordering::Relaxed);
            }
            let bench = benches.lock().expect("no panic with the benches").pop();
            let mut bench = bench.unwrap_or_else(|| self.bench());
            let noise = self.tile(level, f, &mean, *t, period, &mut bench);
            benches.lock().expect("no panic with the benches").push(bench);
            let mut sums = sums.lock().expect("no panic with the sums");
            sums.waiting.insert(i, noise);
            while let Some(noise) = { let next = sums.next; sums.waiting.remove(&next) } {
                let (tx, ty) = tiles[sums.next];
                sums.next += 1;
                let xs = inside(tx, w);
                for y in inside(ty, h) {
                    let to = &mut sums.sum[(ty + y as isize) as usize * w + tx.max(0) as usize..];
                    let from = noise[y * TILE..][xs.clone()].iter().zip(&ramps[xs.clone()]);
                    to.iter_mut().zip(from).for_each(|(s, (v, r))| *s += r * ramps[y] * v);
                }
            }
        });
        if stopped.load(Ordering::Relaxed) {
            return None;
        }
        let mut sum = sums.into_inner().expect("no panic with the sums").sum;
        // What the tiles weigh together at each photosite, added as their answers were: tile
        // after tile, rows of tiles from the top.
        let rows = sum.par_chunks_mut(w).zip(f.stable.par_chunks(w)).enumerate();
        rows.for_each_init(
            || vec![0f32; w],
            |weight, (y, (sum, stable))| {
                weight.fill(0.0);
                for (ty, wanted) in ys.iter().zip(wanted.chunks(xs.len())) {
                    if !inside(*ty, h).contains(&y.wrapping_add_signed(-ty)) {
                        continue;
                    }
                    let down = ramps[y.wrapping_add_signed(-ty)];
                    for (tx, _) in xs.iter().zip(wanted).filter(|(_, w)| **w) {
                        let (xs, to) = (inside(*tx, w), &mut weight[(*tx).max(0) as usize..]);
                        to.iter_mut().zip(&ramps[xs]).for_each(|(k, r)| *k += r * down);
                    }
                }
                sum.iter_mut().zip(weight.iter()).zip(stable).for_each(|((s, k), v)| *s = v - *s / k.max(1e-6));
            },
        );
        Some(sum)
    }

    fn bench(&self) -> Bench {
        let n = TILE / self.cell;
        let at = [Field::new(n, n, self.head.stride()), Field::new(n / 2, n / 2, self.halve[0].stride()), Field::new(n / 4, n / 4, self.halve[1].stride())];
        let row = [n * at[0].s, n * self.tail.stride(), n / 2 * at[1].s, n / 4 * at[2].s, n / 4 * self.double[0].stride(), n / 2 * self.double[1].stride()];
        Bench { x: Field::new(n, n, 2 * self.cell * self.cell + 1), at, lists: Lists::default(), row: vec![0.0; row.into_iter().max().unwrap_or(0)] }
    }

    /// The noise in one tile.
    fn tile(&self, level: Level, f: &Input, mean: &[f32], (tx, ty): (isize, isize), period: usize, bench: &mut Bench) -> Vec<f32> {
        let (s, n) = (self.cell, TILE / self.cell);
        let Bench { x, at: [a, b, c], lists, row } = bench;
        let xs: Vec<usize> = (0..TILE).map(|i| repeat(tx + i as isize, f.width, period)).collect();
        // A row of photosites at a time: what the network reads of each, then each to its place.
        let (mut noise, mut bright, mut scale) = ([0f32; TILE], [0f32; TILE], [0f32; TILE]);
        for y in 0..TILE {
            let from = repeat(ty + y as isize, f.height, period) * f.width;
            if tx >= 0 && tx as usize + TILE <= f.width {
                let at = from + tx as usize..from + tx as usize + TILE;
                noise.copy_from_slice(&f.stable[at.clone()]);
                bright.copy_from_slice(&mean[at.clone()]);
                match f.unit {
                    Some(u) => scale.copy_from_slice(&u[at]),
                    None => scale.fill(1.0),
                }
            } else {
                for (i, px) in xs.iter().enumerate() {
                    let at = from + px;
                    (noise[i], bright[i], scale[i]) = (f.stable[at], mean[at], f.unit.map_or(1.0, |u| u[at]));
                }
            }
            for ((v, m), k) in noise.iter_mut().zip(&mut bright).zip(&mut scale) {
                let range = f.range / *k;
                let d = (*v - *m) / 4.0;
                *v = if d.is_finite() { d.clamp(-4.0, 4.0) } else { 0.0 };
                // Rebuilt highlights go far above white, where it was never trained.
                *m = (*m / range).min(1.2);
                *k = 4.0 / range;
            }
            let (stride, k) = (x.s, y % s * s);
            let from = noise.chunks_exact(s).zip(bright.chunks_exact(s)).zip(scale.chunks_exact(s));
            for (to, ((noise, bright), scale)) in x.row(y / s).chunks_exact_mut(stride).zip(from) {
                let (to, rest) = to[k..].split_at_mut(s * s);
                to.iter_mut().zip(noise).for_each(|(t, v)| *t = *v);
                rest.iter_mut().zip(bright).for_each(|(t, v)| *t = *v);
                if k == 0 {
                    rest[s * s - k] = scale[0];
                }
            }
        }
        let [d0, d1, mid, u1, u0] = &self.blocks;
        for y in 0..n {
            self.head.same_row(level, x, y, a.row(y));
            leak(a.row(y), 0.0);
        }
        d0.iter().for_each(|k| k.run(level, a, lists, row));
        (0..n / 2).for_each(|y| self.halve[0].halve_row(level, a, y, b.row(y)));
        d1.iter().for_each(|k| k.run(level, b, lists, row));
        (0..n / 4).for_each(|y| self.halve[1].halve_row(level, b, y, c.row(y)));
        mid.iter().for_each(|k| k.run(level, c, lists, row));
        double(level, &self.double[0], c, b, row);
        u1.iter().for_each(|k| k.run(level, b, lists, row));
        double(level, &self.double[1], b, a, row);
        u0.iter().for_each(|k| k.run(level, a, lists, row));
        let mut out = vec![0f32; TILE * TILE];
        let (row, os) = (&mut row[..n * self.tail.stride()], self.tail.stride());
        for y in 0..n {
            self.tail.same_row(level, a, y, row);
            for (i, o) in out[y * s * TILE..(y + 1) * s * TILE].iter_mut().enumerate() {
                let (px, py) = (i % TILE, i / TILE);
                let v = row[px / s * os + py * s + px % s];
                *o = if v.is_finite() { v } else { 0.0 };
            }
        }
        out
    }
}

/// The part of a tile that starts at `t` which lies in a frame of `n`, counted from `t`.
fn inside(t: isize, n: usize) -> std::ops::Range<usize> {
    let end = (n as isize - t).clamp(0, TILE as isize) as usize;
    ((-t).clamp(0, TILE as isize) as usize).min(end)..end
}

/// `to` plus `from` at twice the size: a 1×1 convolution whose every four channels are the
/// four pixels of one.
fn double(level: Level, k: &Conv, from: &Field, to: &mut Field, row: &mut [f32]) {
    let (os, c) = (k.stride(), to.s.min(k.stride() / 4));
    let row = &mut row[..from.w * os];
    for y in 0..from.h {
        k.same_row(level, from, y, row);
        for (x, v) in row.chunks_exact(os).enumerate() {
            for sub in 0..4 {
                let at = to.at(2 * x + sub % 2, 2 * y + sub / 2);
                to.d[at..at + c].iter_mut().zip(v[sub..].iter().step_by(4)).for_each(|(t, v)| *t += *v);
            }
        }
    }
}

/// The mean of the photosites of the same filter colour in a 9×9 window.
///
/// To the bit what [`super::box_mean`] makes of each colour's photosites, over what it makes
/// of their number: sums that run along each row, then the rows of the window added from the
/// top. The colours of a row go along it together, a row without a colour adds nothing to it
/// (its sums are zero, and no sum here is ever a negative zero that a zero would change), and
/// how many of a colour a window holds is worked out once for each row of the pattern.
fn local_mean(f: &Input) -> Vec<f32> {
    const R: usize = MEAN;
    /// Rows a thread does at a time: many more than the eight it reads beside them.
    const BAND: usize = 64;
    let (w, h) = (f.width, f.height);
    if w == 0 || h == 0 {
        return Vec::new();
    }
    // Both patterns repeat within six.
    let colour: [[usize; 6]; 6] = std::array::from_fn(|y| std::array::from_fn(|x| f.cfa.at(x, y)));
    let has = |y: usize, c: usize| colour[y % 6].contains(&c);
    // Then down, for the colours of row `y`: the rows of the window, from the top. `at` is
    // where a row lies in `rows`, three colours each.
    let window = |y: usize| y.saturating_sub(R)..(y + R + 1).min(h);
    let down = |y: usize, rows: &[f32], at: &dyn Fn(usize) -> usize, sums: &mut [f32]| {
        for (c, sums) in sums.chunks_exact_mut(w).enumerate().filter(|(c, _)| has(y, *c)) {
            sums.fill(0.0);
            for from in window(y).filter(|from| has(*from, c)) {
                sums.iter_mut().zip(&rows[(at(from) * 3 + c) * w..][..w]).for_each(|(s, v)| *s += v);
            }
            let rows = window(y).len() as f32;
            sums.iter_mut().for_each(|s| *s /= rows);
        }
    };
    let mut number = vec![0f32; 6 * 3 * w];
    for (y, n) in number.chunks_exact_mut(3 * w).enumerate() {
        along(&colour[y], |_| 1.0, n, w);
    }
    let mut out = vec![0f32; w * h];
    out.par_chunks_mut(BAND * w).enumerate().for_each(|(band, out)| {
        let top = band * BAND;
        // The rows of one window, each where its number puts it.
        let mut sums = vec![0f32; (2 * R + 1) * 3 * w];
        let mut done = window(top).start;
        // The number of a photosite's own colour around it, by the window's shape and the row
        // of the pattern.
        let mut numbers: Vec<((usize, usize, usize), Vec<f32>)> = Vec::new();
        let mut all = vec![0f32; 3 * w];
        for (y, out) in out.chunks_exact_mut(w).enumerate() {
            let y = top + y;
            while done < window(y).end {
                let values = &f.stable[done * w..(done + 1) * w];
                let of = |x: usize| if values[x].is_finite() { values[x] } else { 0.0 };
                along(&colour[done % 6], of, &mut sums[done % (2 * R + 1) * 3 * w..][..3 * w], w);
                done += 1;
            }
            let key = (y - window(y).start, window(y).end - y, y % 6);
            if !numbers.iter().any(|(k, _)| *k == key) {
                down(y, &number, &|from| from % 6, &mut all);
                numbers.push((key, (0..w).map(|x| all[colour[y % 6][x % 6] * w + x]).collect()));
            }
            let n = &numbers.iter().find(|(k, _)| *k == key).expect("just made").1;
            down(y, &sums, &|from| from % (2 * R + 1), &mut all);
            for (x, (o, n)) in out.iter_mut().zip(n).enumerate() {
                *o = all[colour[y % 6][x % 6] * w + x] / n.max(1e-6);
            }
        }
    });
    out
}

/// Photosites either side of one that count for [`local_mean`].
const MEAN: usize = 4;

/// [`super::box_mean`] along a row of `w`, for the colours of the row at once: `of` is the
/// value at a place and `colour` whose it is, by the place in the pattern; the others see a
/// zero there. `out` is three rows, one per colour; that of a colour the row has not is left.
fn along(colour: &[usize; 6], of: impl Fn(usize) -> f32, out: &mut [f32], w: usize) {
    const R: usize = MEAN;
    let live: [bool; 3] = std::array::from_fn(|c| colour.contains(&c));
    let part = |x: usize| -> [f64; 3] {
        let (k, v) = (colour[x % 6], of(x) as f64);
        [if k == 0 { v } else { 0.0 }, if k == 1 { v } else { 0.0 }, if k == 2 { v } else { 0.0 }]
    };
    let mut count = R.min(w);
    let [mut a, mut b, mut c]: [f64; 3] = std::array::from_fn(|c| (0..count).map(|x| part(x)[c]).sum());
    // The sums of a stretch, then their divisions together.
    let mut sums = [[0f64; 3]; 64];
    let mut counts = [0f64; 64];
    for first in (0..w).step_by(64) {
        let some = (w - first).min(64);
        for (i, (s, n)) in sums.iter_mut().zip(&mut counts).enumerate().take(some) {
            let x = first + i;
            if x + R < w {
                let p = part(x + R);
                (a, b, c) = (a + p[0], b + p[1], c + p[2]);
                count += 1;
            }
            if x > R {
                let p = part(x - R - 1);
                (a, b, c) = (a - p[0], b - p[1], c - p[2]);
                count -= 1;
            }
            (*s, *n) = ([a, b, c], count as f64);
        }
        for (k, out) in out.chunks_exact_mut(w).enumerate().filter(|(k, _)| live[*k]) {
            for ((o, s), n) in out[first..first + some].iter_mut().zip(&sums).zip(&counts) {
                *o = (s[k] / n) as f32;
            }
        }
    }
}

/// A coordinate past the edge, brought back in on the same place of the pattern.
fn repeat(i: isize, n: usize, period: usize) -> usize {
    let (n, p) = (n as isize, period as isize);
    if i < 0 {
        i.rem_euclid(p) as usize
    } else if i >= n {
        (i - ((i - n) / p + 1) * p).max(0) as usize
    } else {
        i as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::noise::tests::normals;

    /// A tiny network with random weights, as the training script would write it.
    fn random(kind: u32) -> Vec<u8> {
        let (c, n) = ([8u32, 16, 20], [1u32, 0, 1, 1, 0]);
        let cells = if kind == 3 { 16usize } else { 36 };
        let size = |s: usize, i: u32, o: u32| s * (i * o) as usize + o as usize;
        let mut len = 9 * (2 * cells + 1) * 8 + 8 + 9 * 8 * cells + cells;
        len += size(4, c[0], c[1]) + size(4, c[1], c[2]) + size(1, c[2], 4 * c[1]) + size(1, c[1], 4 * c[0]);
        for (l, k) in [(0, c[0]), (2, c[2]), (3, c[1])] {
            len += 2 * n[l] as usize * size(9, k, k);
        }
        let mut b = b"CPN1".to_vec();
        for v in [kind].iter().chain(&c).chain(&n) {
            b.extend(v.to_le_bytes());
        }
        for v in normals(len, 3) {
            // ±0.03-ish as a half float: sign, exponent of 2^-5 or 2^-6.
            let h = if v < 0.0 { 0x8000u16 } else { 0 } | if v.abs() > 0.7 { 10 << 10 } else { 9 << 10 };
            b.extend(h.to_le_bytes());
        }
        b
    }

    #[test]
    fn tiles_meet_without_a_seam_for_every_pattern() {
        let x = match crate::noise::tests::XTRANS {
            Cfa::XTrans(t) => t,
            _ => unreachable!(),
        };
        let mut turned = x;
        (0..36).for_each(|i| turned[i / 6][i % 6] = x[(i / 6 + 2) % 6][(i % 6 + 5) % 6]);
        for (kind, cfa) in [(3, Cfa::Bayer([1, 2, 0, 1])), (3, Cfa::Bayer([0, 1, 1, 2])), (4, Cfa::XTrans(x)), (4, Cfa::XTrans(turned))] {
            let net = Small::read(&random(kind)).unwrap();
            assert!(net.suits(&cfa));
            let (w, h) = (900, 100);
            let stable = normals(w * h, 5);
            let all = vec![1.0; w * h];
            let f = Input { width: w, height: h, cfa, stable: &stable, range: 50.0, unit: None, share: &all, stop: &|| false };
            let out = net.clean(&f).unwrap();
            assert!(out.iter().all(|v| v.is_finite()));
            // The same content seen by one tile only must give the same answer around x = 700,
            // where the full frame blends two.
            let cut = 300 / 12 * 12;
            let part: Vec<f32> = (0..h).flat_map(|y| stable[y * w + cut..(y + 1) * w].to_vec()).collect();
            let g = Input { width: w - cut, height: h, cfa, stable: &part, range: 50.0, unit: None, share: &all, stop: &|| false };
            let one = net.clean(&g).unwrap();
            for y in 0..h {
                for px in 640..760 {
                    let (a, b) = (out[y * w + px], one[y * (w - cut) + px - cut]);
                    assert!((a - b).abs() < 0.02, "{cfa:?} {px},{y}: {a} {b}");
                }
            }
            // Wanted in one corner only: the same there.
            let share: Vec<f32> = (0..w * h).map(|i| if i % w < 40 && i / w < 40 { 1.0 } else { 0.0 }).collect();
            let corner = net.clean(&Input { share: &share, ..f }).unwrap();
            assert!((0..w * h).filter(|i| share[*i] > 0.0).all(|i| corner[i] == out[i]));
        }
        // One that ships for each kind of sensor.
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), Cfa::XTrans(x), Cfa::XTrans(turned)] {
            assert!(built_in(&cfa).is_some(), "{cfa:?}");
        }
        assert!(Small::read(&random(3)[..300]).is_err());
        assert!(!Small::read(&random(3)).unwrap().suits(&Cfa::XTrans(x)));
    }

    // --- the mean around a photosite

    /// `cargo test --release -p chairphoto-rawdev --lib mean_speed -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn mean_speed() {
        let (w, h) = (3000, 2004);
        let stable = normals(w * h, 9);
        let all = vec![1.0; w * h];
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), crate::noise::tests::XTRANS] {
            let f = Input { width: w, height: h, cfa, stable: &stable, range: 50.0, unit: None, share: &all, stop: &|| false };
            let best = (0..5).map(|_| {
                let t = std::time::Instant::now();
                std::hint::black_box(local_mean(&f));
                t.elapsed().as_secs_f64()
            });
            println!("the mean of {w}x{h}: {:.1} ms", 1e3 * best.fold(f64::MAX, f64::min));
        }
    }

    /// As it was first written: one colour at a time, through `box_mean`.
    fn mean_by_box(f: &Input) -> Vec<f32> {
        use crate::denoise::box_mean;
        let (w, h) = (f.width, f.height);
        let mut out = vec![0f32; w * h];
        for c in 0..3 {
            let on = |i: usize| f.cfa.at(i % w, i / w) == c;
            let part = |i: usize| if on(i) && f.stable[i].is_finite() { f.stable[i] } else { 0.0 };
            let sum = box_mean(&(0..w * h).map(part).collect::<Vec<_>>(), w, h, 4);
            let one = |i: usize| if on(i) { 1.0 } else { 0.0 };
            let n = box_mean(&(0..w * h).map(one).collect::<Vec<_>>(), w, h, 4);
            (0..w * h).filter(|i| on(*i)).for_each(|i| out[i] = sum[i] / n[i].max(1e-6));
        }
        out
    }

    #[test]
    fn the_mean_around_a_photosite_is_what_box_mean_gives_to_the_bit() {
        // Smaller than the window, odd, and more rows than a thread takes at a time.
        for (w, h) in [(1, 1), (2, 3), (5, 4), (9, 9), (10, 7), (37, 70), (23, 131)] {
            for cfa in [Cfa::Bayer([0, 1, 1, 2]), Cfa::Bayer([1, 2, 0, 1]), crate::noise::tests::XTRANS] {
                let mut stable: Vec<f32> = normals(w * h, 9).iter().map(|v| 3.0 + 40.0 * v).collect();
                stable[w * h / 2] = f32::NAN;
                stable[w * h / 3] = f32::INFINITY;
                stable[0] = -0.0;
                let all = vec![1.0; w * h];
                let f = Input { width: w, height: h, cfa, stable: &stable, range: 50.0, unit: None, share: &all, stop: &|| false };
                let (new, old) = (local_mean(&f), mean_by_box(&f));
                assert!(new.iter().zip(&old).all(|(a, b)| a.to_bits() == b.to_bits()), "{w}x{h} {cfa:?}");
            }
        }
    }
}

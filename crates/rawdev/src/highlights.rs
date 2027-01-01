//! Highlight rebuilding, on the mosaic, before the demosaic.
//!
//! The filters clip at different brightnesses once white balance is applied: green first as a
//! rule, so a bright cloud turns magenta, or flat white if everything is cut at the lowest
//! ceiling. Here a clipped photosite is rebuilt from the colours beside it that did not clip.
//! Their detail and gradient carry over; how far the missing colour sits above or below them
//! is learned just outside the clipped area and spread smoothly across it. Where all three
//! clipped there is nothing left to read: the surroundings are carried in, never below what
//! the sensor proves was there, which makes white things white.
//!
//! Photosites that did not clip are never touched, and a rebuilt one is never below its
//! ceiling, so the picture meets itself at the edge of the clipped area.
//!
//! The idea of predicting a clipped colour from its opposed ones follows darktable's
//! "inpaint opposed" (GPL-3.0-or-later, Iain Fergusson, Hanno Schwalm); this is a separate
//! implementation with local offsets and a treatment of fully clipped areas.

use crate::wide::wide;
use crate::{Cfa, Mosaic};
use rayon::prelude::*;

/// A photosite this close to its ceiling counts as clipped.
const NEAR: f32 = 0.992;

#[inline]
fn root(v: f32) -> f32 {
    v.max(0.0).cbrt()
}
#[inline]
fn cube(v: f32) -> f32 {
    let v = v.max(0.0);
    v * v * v
}

/// The level at which each colour stops recording, in sensor units; infinite where the frame
/// shows no clipping. Some cameras stop short of the white level their files name.
pub fn ceilings(m: &Mosaic) -> [f32; 3] {
    const N: usize = 1200; // 0.001 per bin
    let w = m.width;
    let hist = m
        .data
        .par_chunks(w)
        .enumerate()
        .fold(
            || vec![[0u32; 3]; N + 1],
            |mut t, (y, row)| {
                // Most of a photo is darker: a stretch at a time is passed over.
                for (i, some) in row.chunks(SOME).enumerate() {
                    if !any_above(some, 0.7) {
                        continue;
                    }
                    for (x, v) in some.iter().enumerate() {
                        if *v > 0.7 {
                            t[((v * 1000.0) as usize).min(N)][m.cfa.at(i * SOME + x, y)] += 1;
                        }
                    }
                }
                t
            },
        )
        .reduce(
            || vec![[0u32; 3]; N + 1],
            |mut a, b| {
                a.iter_mut().zip(b).for_each(|(a, b)| (0..3).for_each(|c| a[c] += b[c]));
                a
            },
        );
    // Only a pile-up is a ceiling: far more photosites at the top than just under it.
    std::array::from_fn(|c| {
        let Some(top) = (0..=N).rev().find(|&i| hist[i][c] > 0) else { return f32::INFINITY };
        let level = (top as f32 + 0.5) / 1000.0;
        // A bright wall ends sharply too, but not in one step; a sensor's ceiling does.
        let sum = |r: std::ops::RangeInclusive<usize>| r.map(|i| hist[i][c] as u64).sum::<u64>();
        let (pile, under) = (sum(top - 1..=top), sum(top - 31..=top - 2));
        if level > 0.8 && pile > 200 && pile > 2 * under {
            level.min(1.0)
        } else if level > 0.99 {
            1.0 // The file's own white level, reached here and there.
        } else {
            f32::INFINITY
        }
    })
}

/// Photosites looked at together.
const SOME: usize = 64;

/// Whether any of `v` is above `limit`.
#[inline(always)]
fn any_above_all(v: &[f32], limit: f32) -> bool {
    v.iter().fold(false, |any, v| any | (*v > limit))
}
wide!(fn any_above(v: &[f32], limit: f32) -> bool = any_above_all);

/// 1 for every photosite of `row` that is at its `limit` or above, 0 for the others; how many.
#[inline(always)]
fn mark_all(row: &[f32], limit: &[f32], out: &mut [u8]) -> usize {
    let mut n = 0;
    for ((o, v), l) in out.iter_mut().zip(row).zip(limit) {
        *o = (*v >= *l) as u8;
        n += *o as usize;
    }
    n
}
wide!(fn mark(row: &[f32], limit: &[f32], out: &mut [u8]) -> usize = mark_all);

/// A coarse map: per cell, values with a weight; holes have weight 0.
struct Map<const N: usize> {
    w: usize,
    h: usize,
    v: Vec<[f32; N]>,
    k: Vec<f32>,
}

impl<const N: usize> Map<N> {
    /// Fill the holes: average up a pyramid, then let each hole take the finest level that
    /// knows something. A cell weighing 1 or more keeps its own value, a lighter one shares.
    fn fill(&mut self) {
        if self.w <= 1 && self.h <= 1 {
            return;
        }
        let mut c = self.coarser();
        c.fill();
        let w = self.w;
        self.v.par_chunks_mut(w).zip(self.k.par_chunks(w)).enumerate().for_each(|(y, (vr, kr))| {
            for x in 0..w {
                if kr[x] < 1.0 {
                    let a = c.sample((x as f32 - 0.5) * 0.5, (y as f32 - 0.5) * 0.5);
                    (0..N).for_each(|j| vr[x][j] = kr[x] * vr[x][j] + (1.0 - kr[x]) * a[j]);
                }
            }
        });
    }

    /// The map of half the size.
    fn coarser(&self) -> Map<N> {
        let (cw, ch) = (self.w.div_ceil(2), self.h.div_ceil(2));
        let mut c = Map { w: cw, h: ch, v: vec![[0.0; N]; cw * ch], k: vec![0.0; cw * ch] };
        c.v.par_chunks_mut(cw).zip(c.k.par_chunks_mut(cw)).enumerate().for_each(|(y, (vr, kr))| {
            for x in 0..cw {
                (vr[x], kr[x]) = self.four(x, y);
            }
        });
        c
    }

    /// The mean of the cells that make up the cell at `x`, `y` of the coarser map, and its weight.
    #[inline]
    fn four(&self, x: usize, y: usize) -> ([f32; N], f32) {
        let (mut s, mut n) = ([0f32; N], 0f32);
        for yy in (2 * y)..(2 * y + 2).min(self.h) {
            for xx in (2 * x)..(2 * x + 2).min(self.w) {
                let i = yy * self.w + xx;
                n += self.k[i];
                (0..N).for_each(|j| s[j] += self.k[i] * self.v[i][j]);
            }
        }
        (if n > 0.0 { s.map(|s| s / n) } else { [0.0; N] }, n)
    }

    /// The four cells round a place, and how far it lies between them.
    #[inline]
    fn round(&self, x: f32, y: f32) -> ([usize; 4], [f32; 2]) {
        let (x, y) = (x.clamp(0.0, (self.w - 1) as f32), y.clamp(0.0, (self.h - 1) as f32));
        let (x0, y0) = (x as usize, y as usize);
        let (x1, y1) = ((x0 + 1).min(self.w - 1), (y0 + 1).min(self.h - 1));
        let at = [(x0, y0), (x1, y0), (x0, y1), (x1, y1)].map(|(x, y)| y * self.w + x);
        (at, [x - x0 as f32, y - y0 as f32])
    }

    #[inline]
    fn sample(&self, x: f32, y: f32) -> [f32; N] {
        let (at, [fx, fy]) = self.round(x, y);
        let [a, b, c, d] = at.map(|i| &self.v[i]);
        std::array::from_fn(|j| {
            (a[j] * (1.0 - fx) + b[j] * fx) * (1.0 - fy) + (c[j] * (1.0 - fx) + d[j] * fx) * fy
        })
    }
}

/// A map and all its coarser ones, from which single cells can be filled as [`Map::fill`] fills
/// them all: most photos have a few small spots that clipped, and the rest is of no interest.
struct Pyramid<const N: usize> {
    levels: Vec<Map<N>>,
}

/// In order, each once.
fn sorted(mut cells: Vec<u32>) -> Vec<u32> {
    cells.par_sort_unstable();
    cells.dedup();
    cells
}

impl<const N: usize> Pyramid<N> {
    fn of(finest: Map<N>) -> Pyramid<N> {
        let mut levels = vec![finest];
        while let Some(last) = levels.last().filter(|m| m.w > 1 || m.h > 1) {
            let next = last.coarser();
            levels.push(next);
        }
        Pyramid { levels }
    }

    /// Give some cells of the finest map other values and weights.
    fn set(&mut self, cells: &[u32], new: Vec<([f32; N], f32)>) {
        for (i, (v, k)) in cells.iter().zip(new) {
            (self.levels[0].v[*i as usize], self.levels[0].k[*i as usize]) = (v, k);
        }
        let mut cells = cells.to_vec();
        for l in 1..self.levels.len() {
            let (fine, coarse) = self.levels.split_at_mut(l);
            let (fine, coarse) = (&fine[l - 1], &mut coarse[0]);
            cells = sorted(cells.par_iter().map(|i| (*i as usize / fine.w / 2 * coarse.w + *i as usize % fine.w / 2) as u32).collect());
            let new: Vec<_> = cells.par_iter().map(|i| fine.four(*i as usize % coarse.w, *i as usize / coarse.w)).collect();
            for (i, (v, k)) in cells.iter().zip(new) {
                (coarse.v[*i as usize], coarse.k[*i as usize]) = (v, k);
            }
        }
    }

    /// The cells of each map that it takes to fill some of the finest.
    fn wanted(&self, cells: &[u32]) -> Vec<Vec<u32>> {
        let mut wanted = vec![cells.to_vec()];
        for (l, m) in self.levels.iter().enumerate().take(self.levels.len() - 1) {
            let next = &self.levels[l + 1];
            let holes = wanted[l].par_iter().filter(|i| m.k[**i as usize] < 1.0);
            wanted.push(sorted(holes.flat_map_iter(|i| next.round(Self::above(*i as usize % m.w), Self::above(*i as usize / m.w)).0.map(|i| i as u32)).collect()));
        }
        wanted
    }

    /// What some cells of the finest map hold once the holes are filled.
    fn filled(&self, cells: &[u32]) -> Vec<[f32; N]> {
        let wanted = self.wanted(cells);
        // From the coarsest to the finest; `known`: the cells of the map above that were wanted.
        let mut known: Option<Map<N>> = None;
        let mut values = Vec::new();
        for (m, cells) in self.levels.iter().zip(&wanted).rev() {
            values = cells
                .par_iter()
                .map(|i| {
                    let i = *i as usize;
                    let (v, k) = (m.v[i], m.k[i]);
                    match &known {
                        Some(c) if k < 1.0 => {
                            let a = c.sample(Self::above(i % m.w), Self::above(i / m.w));
                            std::array::from_fn(|j| k * v[j] + (1.0 - k) * a[j])
                        }
                        _ => v,
                    }
                })
                .collect();
            let mut here = Map { w: m.w, h: m.h, v: vec![[0.0; N]; m.v.len()], k: Vec::new() };
            cells.iter().zip(&values).for_each(|(i, v)| here.v[*i as usize] = *v);
            known = Some(here);
        }
        values
    }

    /// Where a cell's column or row lies in the coarser map.
    #[inline]
    fn above(x: usize) -> f32 {
        (x as f32 - 0.5) * 0.5
    }
}

/// Rebuild the clipped photosites in place, above 1.0 where the scene was. Returns how many
/// were clipped; 0 means the frame was left exactly as it came.
pub fn rebuild(m: &mut Mosaic) -> usize {
    rebuild_as(m, crate::REVISION)
}

/// [`rebuild`] as engine `revision` does it. From 11 on, on Bayer frames, a clipped neighbour
/// counts for the light its ceiling proves. Before, a photosite on the edge of something blown
/// followed its few unclipped neighbours, which are the dark side of the edge: green stayed at
/// its ceiling between a red and a blue at their higher ones, a violet dot.
pub(crate) fn rebuild_as(m: &mut Mosaic, revision: u32) -> usize {
    let new = rebuilt(m, ceilings(m), revision);
    put(m, &new)
}

/// What clipped of each row, column by column, and what was there.
pub(crate) type New = Vec<Vec<(usize, f32)>>;

/// Write into the frame what [`rebuilt`] found for it; how many photosites that is.
pub(crate) fn put(m: &mut Mosaic, new: &New) -> usize {
    m.data.par_chunks_mut(m.width).zip(new).for_each(|(row, list)| {
        for (x, v) in list {
            row[*x] = row[*x].max(*v);
        }
    });
    new.iter().map(Vec::len).sum()
}

/// What [`rebuild_as`] puts in place of the clipped photosites, whose [`ceilings`] are `top`.
pub(crate) fn rebuilt(m: &Mosaic, top: [f32; 3], revision: u32) -> New {
    let edges = revision >= 11 && matches!(m.cfa, Cfa::Bayer(_));
    let (w, h) = (m.width, m.height);
    let clip: [f32; 3] = std::array::from_fn(|c| top[c] * NEAR);
    let clipped = |x: usize, y: usize, v: f32| v >= clip[m.cfa.at(x, y)];
    // Every column's limit, for each row of the colour pattern.
    let side = if matches!(m.cfa, Cfa::Bayer(_)) { 2 } else { 6 };
    let limits: Vec<Vec<f32>> = (0..side).map(|y| (0..w).map(|x| clip[m.cfa.at(x, y)]).collect()).collect();
    let marked = |y: usize, out: &mut [u8]| mark(&m.data[y * w..][..w], &limits[y % side], out);
    let counts: Vec<usize> = (0..h).into_par_iter().map_init(|| vec![0u8; w], |marks, y| marked(y, marks)).collect();
    let count = counts.iter().sum::<usize>();
    if count == 0 {
        return Vec::new();
    }
    let wb = m.wb;
    // The balanced ceiling of each colour, and on the root scale.
    let lid: [f32; 3] = std::array::from_fn(|c| if top[c].is_finite() { top[c] * wb[c] } else { 0.0 });
    let lid_root = lid.map(root);

    // 1. Coarse cells: the mean of each colour, and which colours clipped.
    let s = if matches!(m.cfa, Cfa::Bayer(_)) { 4 } else { 6 };
    let (cw, ch) = (w / s, h / s);
    // Third: how even the cell is, so an edge's mixed colours count for little.
    // A cell is a whole number of patterns: the colours lie in every one as in the first.
    let colours: [[usize; 6]; 6] = std::array::from_fn(|y| std::array::from_fn(|x| m.cfa.at(x, y)));
    let mut many = [0f32; 3];
    colours[..s].iter().flat_map(|row| &row[..s]).for_each(|c| many[*c] += 1.0);
    let mut cells: Vec<Cell> = vec![([0f32; 3], [0f32; 3], 0f32); cw * ch];
    cells.par_chunks_mut(cw.max(1)).enumerate().for_each(|(cy, cells)| {
        for (cx, cell) in cells.iter_mut().enumerate() {
            let (mut sum, mut hit) = ([0f32; 3], [0u32; 3]);
            let (mut lo, mut hi) = (f32::MAX, 1e-6f32);
            for (y, colours) in colours[..s].iter().enumerate() {
                let row = &m.data[(cy * s + y) * w + cx * s..][..s];
                for (v, c) in row.iter().zip(colours) {
                    sum[*c] += v;
                    hit[*c] += (*v >= clip[*c]) as u32;
                    if *c == 1 {
                        (lo, hi) = (lo.min(*v), hi.max(*v));
                    }
                }
            }
            let n = many;
            *cell = (std::array::from_fn(|c| root(sum[c] * wb[c] / n[c])), std::array::from_fn(|c| hit[c] as f32 / n[c]), (lo / hi).clamp(1e-3, 1.0));
        }
    });

    let at = |q: usize| (q as f32 + 0.5) / s as f32 - 0.5;
    let around = Around { cells: &cells, size: [cw, ch], lid, lid_root };
    let (hue, lum) = if count < w * h / FEW && cw > 1 && ch > 1 {
        // The cells that a clipped photosite is read from.
        let map = Map { w: cw, h: ch, v: Vec::<[f32; 0]>::new(), k: Vec::new() };
        let of = |marks: &mut Vec<u8>, y: usize| {
            let mut own: Vec<u32> = Vec::new();
            if counts[y] > 0 {
                marked(y, marks);
                for x in (0..w).filter(|x| marks[*x] != 0) {
                    own.extend(map.round(at(x), at(y)).0.map(|i| i as u32));
                }
                own.sort_unstable();
                own.dedup();
            }
            own
        };
        around.some(sorted((0..h).into_par_iter().map_init(|| vec![0u8; w], of).flatten_iter().collect()))
    } else {
        around.all()
    };

    // 4. Each clipped photosite, from its unclipped neighbours of the other colours.
    (0..h)
        .into_par_iter()
        .map_init(
            || vec![0u8; w],
            |marks, y| {
            let mut out = Vec::with_capacity(counts[y]);
            if counts[y] == 0 {
                return out;
            }
            marked(y, marks);
            for x in (0..w).filter(|x| marks[*x] != 0) {
                let c = m.cfa.at(x, y);
                let (mut sum, mut n, mut all, mut least) = ([0f32; 3], [0f32; 3], [0f32; 3], [0f32; 3]);
                for yy in y.saturating_sub(1)..(y + 2).min(h) {
                    for xx in x.saturating_sub(1)..(x + 2).min(w) {
                        let (d, v) = (m.cfa.at(xx, yy), m.data[yy * w + xx]);
                        all[d] += 1.0;
                        least[d] += v;
                        if !clipped(xx, yy, v) {
                            sum[d] += v;
                            n[d] += 1.0;
                        }
                    }
                }
                let d = hue.sample(at(x), at(y));
                let off = [d[0], 0.0, d[1]];
                // The coarse answer holds the place where nothing near is left.
                let (mut a, mut k) = (0.02 * lum.sample(at(x), at(y))[0], 0.02);
                for q in 0..3 {
                    if q != c && n[q] > 0.0 {
                        let sure = (n[q] / all[q]).powi(2);
                        a += sure * (root(sum[q] * wb[q] / n[q]) - off[q]);
                        k += sure;
                    }
                }
                let mut g = a / k;
                if edges && (0..3).any(|q| q != c && n[q] < all[q]) {
                    // What both other colours prove, so one that ran out alone (a blue sky's)
                    // does not lift the rest.
                    let proven = (0..3).filter(|q| *q != c && all[*q] > 0.0).map(|q| root(least[q] * wb[q] / all[q]) - off[q]);
                    g = g.max(proven.fold(f32::INFINITY, f32::min).min(1e3));
                }
                let v = cube(g + off[c]).max(lid[c]);
                out.push((x, v / wb[c]));
            }
            out
        })
        .collect()
}

/// Up to one clipped photosite in this many is few: only what they are read from is worked out.
const FEW: usize = 256;

/// Of a cell: each colour's mean on the root scale, how much of it clipped, and how even it is.
type Cell = ([f32; 3], [f32; 3], f32);

/// The cells of a frame, from which the colours and the brightness of clipped places come.
struct Around<'a> {
    cells: &'a [Cell],
    size: [usize; 2],
    /// The balanced ceiling of each colour, and on the root scale.
    lid: [f32; 3],
    lid_root: [f32; 3],
}

fn lost(hit: &[f32; 3]) -> usize {
    hit.iter().filter(|x| **x > 0.0).count()
}

/// Green on the root scale from what did not clip, given the colour offsets, and how sure it is.
fn green_from(v: &[f32; 3], hit: &[f32; 3], d: &[f32; 2]) -> (f32, f32) {
    let off = [d[0], 0.0, d[1]];
    let (mut a, mut n) = (0f32, 0f32);
    for c in 0..3 {
        let k = 1.0 - hit[c];
        a += k * k * (v[c] - off[c]);
        n += k * k;
    }
    (if n > 0.0 { a / n } else { 0.0 }, n)
}

impl Around<'_> {
    // Colour offsets R-G and B-G on the root scale. Known where nothing clipped; spread
    // from there, most from cells close to a ceiling themselves, they complete the cells
    // with one clipped colour, those the cells with two, and so on inwards. Each step
    // starts from the last one's result, so no seam shows where a second colour gives out.

    /// The offsets of a cell where nothing clipped, and how much they count.
    fn known(&self, (v, _, even): &Cell) -> ([f32; 2], f32) {
        let l = (0..3).map(|c| if self.lid[c] > 0.0 { cube(v[c]) / self.lid[c] } else { 0.0 }).fold(0.0, f32::max);
        ([v[0] - v[1], v[2] - v[1]], (l * even).powi(12).clamp(1e-20, 1.0))
    }

    /// Those of a cell where something did, from the offsets `d` that were spread to it.
    fn completed(&self, (v, hit, even): &Cell, d: [f32; 2]) -> ([f32; 2], f32) {
        // Trust the measured colours; the clipped ones follow the spread offsets.
        let (g, sure) = green_from(v, hit, &d);
        // A ceiling may prove more light than the offsets give that colour. Raising it
        // alone would turn a blue sky violet: light between blue and red is some
        // kind of daylight, so a green that is gone too follows half way.
        let lid = &self.lid_root;
        let short = (hit[0] * (lid[0] - g - d[0])).max(hit[2] * (lid[2] - g - d[1]));
        let g = g + 0.5 * hit[1] * short.max(0.0);
        let of = |c: usize, off: f32| {
            if hit[c] > 0.0 { (g + off).max(lid[c]) } else { v[c] }
        };
        let g = of(1, 0.0);
        if sure > 0.0 { ([of(0, d[0]) - g, of(2, d[1]) - g], even.powi(6)) } else { ([0.0; 2], 0.0) }
    }

    // A brightness (green, on the root scale) for every cell: what the unclipped colours
    // say, else the surroundings, never below what the ceilings prove.

    fn proven(&self, (_, hit, _): &Cell, d: &[f32; 2], mut g: f32) -> f32 {
        let off = [d[0], 0.0, d[1]];
        for c in 0..3 {
            if hit[c] >= 1.0 {
                g = g.max(self.lid_root[c] - off[c]);
            }
        }
        g
    }

    fn holes<const N: usize>(&self) -> Map<N> {
        let ([w, h], n) = (self.size, self.cells.len());
        Map { w, h, v: vec![[0f32; N]; n], k: vec![0f32; n] }
    }

    /// The offsets and the brightness of every cell.
    fn all(&self) -> (Map<2>, Map<1>) {
        let mut hue = self.holes::<2>();
        for pass in 0..3 {
            let last = std::mem::replace(&mut hue.v, vec![[0f32; 2]; self.cells.len()]);
            hue.v.par_iter_mut().zip(hue.k.par_iter_mut()).enumerate().for_each(|(i, (o, k))| {
                let cell = &self.cells[i];
                (*o, *k) = match lost(&cell.1) {
                    0 => self.known(cell),
                    n if n <= pass => self.completed(cell, last[i]),
                    _ => ([0.0; 2], 0.0),
                };
            });
            hue.fill();
        }
        let mut lum = self.holes::<1>();
        lum.v.par_iter_mut().zip(lum.k.par_iter_mut()).enumerate().for_each(|(i, (o, k))| {
            let (v, hit, _) = &self.cells[i];
            let (g, n) = green_from(v, hit, &hue.v[i]);
            *o = [g];
            *k = n.min(1.0);
        });
        lum.fill();
        lum.v.par_iter_mut().enumerate().for_each(|(i, o)| o[0] = self.proven(&self.cells[i], &hue.v[i], o[0]));
        (hue, lum)
    }

    /// The same for the cells `wanted` alone, given in their order; the others are nought.
    fn some(&self, wanted: Vec<u32>) -> (Map<2>, Map<1>) {
        let cell = |i: &u32| &self.cells[*i as usize];
        let mut hue = self.holes::<2>();
        hue.v.par_iter_mut().zip(hue.k.par_iter_mut()).zip(self.cells).for_each(|((o, k), cell)| {
            if lost(&cell.1) == 0 {
                (*o, *k) = self.known(cell);
            }
        });
        let mut hue = Pyramid::of(hue);
        for pass in 1..3 {
            let gone: Vec<u32> = (0..self.cells.len() as u32).into_par_iter().filter(|i| (1..=pass).contains(&lost(&cell(i).1))).collect();
            let new = gone.par_iter().zip(hue.filled(&gone)).map(|(i, d)| self.completed(cell(i), d)).collect();
            hue.set(&gone, new);
        }

        // How sure the brightness is does not depend on the colour, so it tells first which
        // cells' brightness the wanted ones take theirs from.
        let mut sure = self.holes::<0>();
        sure.k.par_iter_mut().zip(self.cells).for_each(|(k, (v, hit, _))| *k = green_from(v, hit, &[0.0; 2]).1.min(1.0));
        let sure = Pyramid::of(sure);
        let mut read = sure.wanted(&wanted);
        for l in (1..read.len()).rev() {
            let (coarse, fine) = (&sure.levels[l], &sure.levels[l - 1]);
            let below = read[l].par_iter().flat_map_iter(|i| {
                let (x, y) = (*i as usize % coarse.w * 2, *i as usize / coarse.w * 2);
                (y..(y + 2).min(fine.h)).flat_map(move |y| (x..(x + 2).min(fine.w)).map(move |x| (y * fine.w + x) as u32))
            });
            let mut both: Vec<u32> = below.collect();
            both.extend(&read[l - 1]);
            read[l - 1] = sorted(both);
        }
        let colours = hue.filled(&read[0]);
        let mut offsets = self.holes::<2>();
        let of = |m: &Map<0>| Map { w: m.w, h: m.h, v: vec![[0f32; 1]; m.k.len()], k: m.k.clone() };
        let mut lum = Pyramid { levels: sure.levels.iter().map(of).collect() };
        for (i, d) in read[0].iter().zip(&colours) {
            let (v, hit, _) = cell(i);
            lum.levels[0].v[*i as usize] = [green_from(v, hit, d).0];
            offsets.v[*i as usize] = *d;
        }
        for (l, cells) in read.iter().enumerate().skip(1) {
            for i in cells {
                let (x, y) = (*i as usize % lum.levels[l].w, *i as usize / lum.levels[l].w);
                lum.levels[l].v[*i as usize] = lum.levels[l - 1].four(x, y).0;
            }
        }
        let bright = lum.filled(&wanted);
        let mut lum = self.holes::<1>();
        for (i, g) in wanted.iter().zip(bright) {
            lum.v[*i as usize] = [self.proven(cell(i), &offsets.v[*i as usize], g[0])];
        }
        (offsets, lum)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{frame, CFAS};

    /// A bright patch with a gradient, of one colour, brighter than green can record.
    fn scene(x: f32, y: f32) -> [f32; 3] {
        let d = ((x - 60.0).powi(2) + (y - 50.0).powi(2)).sqrt();
        let l = 0.25 + 1.3 * (-(d / 25.0).powi(2)).exp();
        [l * 0.95, l, l * 0.9]
    }

    #[test]
    fn a_blown_patch_gets_its_colour_and_gradient_back() {
        for cfa in CFAS {
            let truth = frame(120, 102, cfa, scene);
            let mut m = truth.clone();
            m.data.iter_mut().for_each(|v| *v = v.min(1.0));
            let cut = m.clone();
            let n = rebuild(&mut m);
            assert!(n > 200, "{n}");
            for (i, (v, t)) in m.data.iter().zip(&truth.data).enumerate() {
                if cut.data[i] < 0.99 {
                    assert_eq!(*v, cut.data[i], "an unclipped photosite moved");
                } else {
                    assert!((v / t - 1.0).abs() < 0.05, "{cfa:?} at {i}: {v} for {t}");
                }
            }
            assert!(m.data.iter().cloned().fold(0.0, f32::max) > 1.3);
        }
    }

    #[test]
    fn a_frame_without_clipping_is_untouched() {
        let mut m = frame(64, 60, CFAS[0], |x, _| [0.3 + x / 200.0; 3]);
        let before = m.data.clone();
        assert_eq!(rebuild(&mut m), 0);
        assert_eq!(before, m.data);
    }

    #[test]
    fn what_clipped_in_every_colour_turns_white_not_magenta() {
        let mut m = frame(96, 96, CFAS[0], |x, y| {
            if (30.0..70.0).contains(&x) && (30.0..70.0).contains(&y) { [9.0; 3] } else { [0.4; 3] }
        });
        m.data.iter_mut().for_each(|v| *v = v.min(1.0));
        rebuild(&mut m);
        let at = |x: usize, y: usize| m.data[y * 96 + x] * m.wb[m.cfa.at(x, y)];
        let (r, g, b) = (at(50, 50), at(51, 50), at(51, 51));
        // The highest ceiling proves this much light, and grey surroundings make it white.
        assert!((r - 2.0).abs() < 0.05 && (g - 2.0).abs() < 0.05 && (b - 2.0).abs() < 0.05, "{r} {g} {b}");
    }

    /// Working out only the cells that clipped photosites are read from gives what working out all
    /// of them gives there, bit for bit: cells with one, two and three colours gone, at the frame's
    /// border too, in maps of even and odd sides.
    #[test]
    fn a_few_cells_are_filled_as_all_of_them_are() {
        let mut dice = 0x9e37_79b9_7f4a_7c15u64;
        let mut roll = move || {
            dice ^= dice << 13;
            dice ^= dice >> 7;
            dice ^= dice << 17;
            (dice >> 40) as f32 / (1u64 << 24) as f32
        };
        for size @ [w, h] in [[2, 2], [37, 23], [64, 48], [101, 7], [3, 90]] {
            for share in [0.01, 0.1, 0.6, 1.0] {
                let cells: Vec<Cell> = (0..w * h)
                    .map(|_| {
                        let gone = if roll() < share { [roll(), roll(), roll()] } else { [0.0; 3] };
                        let hit = gone.map(|g| if g > 0.8 { 1.0 } else if g > 0.4 { 0.5 } else { 0.0 });
                        ([roll(), roll(), roll()], hit, 0.2 + 0.8 * roll())
                    })
                    .collect();
                let lid = [2.0, 1.0, 1.5];
                let around = Around { cells: &cells, size, lid, lid_root: lid.map(root) };
                let (hue, lum) = around.all();
                let wanted: Vec<u32> = (0..(w * h) as u32).filter(|_| roll() < 0.2).collect();
                let (few_hue, few_lum) = around.some(wanted.clone());
                for i in wanted {
                    let i = i as usize;
                    assert_eq!(hue.v[i].map(f32::to_bits), few_hue.v[i].map(f32::to_bits), "{size:?} {share} at {i}");
                    assert_eq!(lum.v[i][0].to_bits(), few_lum.v[i][0].to_bits(), "{size:?} {share} at {i}");
                }
            }
        }
    }

    /// A blown bar with hard edges on a dark ground, as a handrail in the sun.
    #[test]
    fn the_edge_of_something_blown_turns_white_not_violet() {
        let violet = |revision| {
            let mut m = frame(96, 96, CFAS[0], |x, y| if (y - 0.3 * x - 30.0).abs() < 6.0 { [3.0; 3] } else { [0.2; 3] });
            let wb = m.wb;
            m.data.iter_mut().for_each(|v| *v = v.min(1.0));
            let was = m.data.clone();
            rebuild_as(&mut m, revision);
            let low = wb[0].min(wb[2]);
            let (mut n, mut all) = (0, 0);
            for y in 2..94 {
                for x in 2..94 {
                    let at = y * 96 + x;
                    // Greens at their ceiling with three of their four red and blue neighbours at theirs.
                    let near = [at - 1, at + 1, at - 96, at + 96].iter().filter(|i| was[**i] >= 1.0).count();
                    if m.cfa.at(x, y) == 1 && was[at] >= 1.0 && near == 3 {
                        all += 1;
                        n += (m.data[at] * wb[1] < 0.8 * low) as usize;
                    }
                }
            }
            (n, all)
        };
        let ((before, all), (now, _)) = (violet(10), violet(11));
        assert!(all > 20 && before > all / 2, "{before} of {all}");
        assert_eq!(now, 0, "of {all}");
    }

    #[test]
    fn a_blown_blue_sky_among_grey_things_does_not_turn_violet() {
        for cfa in CFAS {
            // Green and blue are lost in the sky, and nothing near tells of its colour.
            let mut m = frame(96, 96, cfa, |x, y| {
                if (30.0..70.0).contains(&x) && (30.0..70.0).contains(&y) { [1.0, 1.3, 1.8] } else { [0.4; 3] }
            });
            m.data.iter_mut().for_each(|v| *v = v.min(1.0));
            rebuild(&mut m);
            let (mut sum, mut n) = ([0f32; 3], [0f32; 3]);
            for y in 42..60 {
                for x in 42..60 {
                    let c = m.cfa.at(x, y);
                    sum[c] += m.data[y * 96 + x] * m.wb[c];
                    n[c] += 1.0;
                }
            }
            let [r, g, b] = [0, 1, 2].map(|c| sum[c] / n[c]);
            assert!(b > 1.4 * r, "{cfa:?}: not blue: {r} {g} {b}");
            assert!(g > 0.95 * (r * b).sqrt(), "{cfa:?}: violet: {r} {g} {b}");
        }
    }

    #[test]
    fn a_frame_blown_from_edge_to_edge_does_not_break() {
        for cfa in CFAS {
            let mut m = frame(17, 19, cfa, |_, _| [5.0; 3]);
            m.data.iter_mut().for_each(|v| *v = v.min(1.0));
            rebuild(&mut m);
            assert!(m.data.iter().all(|v| v.is_finite() && *v >= 1.0));
        }
    }
}

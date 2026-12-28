//! The engine's own network: a small U-shape on the mosaic itself, trained on real noisy/clean
//! pairs after stabilisation (`crates/rawdev/train/`). Because every frame reaches it with
//! noise of standard deviation 1, one set of weights serves every camera and ISO.
//!
//! It answers with the noise, not the picture: an untrained or unsure network changes nothing.

use super::layers::{Conv, Map, Step};
use super::{box_mean, utnet::half};
use crate::Cfa;
use rayon::prelude::*;
use std::sync::OnceLock;

/// Tile side in photosites (a multiple of 16 for Bayer and 24 for X-Trans) and what two
/// neighbouring tiles share.
const TILE: usize = 768;
const SHARED: usize = 96;
/// Outermost photosites of a tile, which saw nothing beyond it.
const TRIM: isize = 8;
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

struct Block(Conv, Conv);

impl Block {
    fn run(&self, x: Map) -> Map {
        self.1.run(&self.0.run(&x).leak(0.0)).add(&x)
    }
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
                b.push(Block(conv(Step::Same, 3, k, k)?, conv(Step::Same, 3, k, k)?));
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
    fn origin(&self, cfa: &Cfa) -> Option<(usize, usize)> {
        let trained = match cfa {
            Cfa::Bayer(_) if self.cell == 4 => &BAYER,
            Cfa::XTrans(_) if self.cell == 6 => &XTRANS,
            _ => return None,
        };
        (0..36).map(|i| (i % 6, i / 6)).find(|(ox, oy)| {
            (0..36).all(|i| cfa.at(i % 6, i / 6) == trained[(i / 6 + oy) % 6][(i % 6 + ox) % 6] as usize)
        })
    }

    /// The clean stabilised frame wherever `share` is above 0; `None` if that is nowhere, or if
    /// it was trained for other sensors.
    pub(crate) fn clean(&self, f: &Input) -> Option<Vec<f32>> {
        let (ox, oy) = self.origin(&f.cfa)?;
        let (w, h) = (f.width, f.height);
        let mean = local_mean(f);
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
        let mut sum = vec![0f32; w * h];
        let mut weight = vec![0f32; w * h];
        let ramp = |i: isize| {
            let edge = (i.min(TILE as isize - 1 - i) - TRIM).max(0) as f32 + 0.5;
            (edge / (SHARED as isize - 2 * TRIM) as f32).min(1.0)
        };
        // Patches do the rest: tiles where the answer has no share are skipped.
        let wanted = |t: &(isize, isize)| {
            let cut = |a: isize, n: usize| (a.max(0) as usize).min(n)..((a + TILE as isize).max(0) as usize).min(n);
            cut(t.1, h).any(|y| f.share[y * w..][cut(t.0, w)].iter().any(|s| *s > 0.0))
        };
        let tiles: Vec<(isize, isize)> = tiles.into_iter().filter(wanted).collect();
        if tiles.is_empty() {
            return None;
        }
        for some in tiles.chunks(rayon::current_num_threads().max(1)) {
            if (f.stop)() {
                return None;
            }
            let done: Vec<Vec<f32>> = some.par_iter().map(|t| self.tile(f, &mean, *t, period)).collect();
            for ((tx, ty), noise) in some.iter().zip(done) {
                for y in 0..TILE as isize {
                    let py = ty + y;
                    if py < 0 || py >= h as isize {
                        continue;
                    }
                    for x in 0..TILE as isize {
                        let px = tx + x;
                        if px >= 0 && px < w as isize {
                            let (i, k) = (py as usize * w + px as usize, ramp(x) * ramp(y));
                            sum[i] += k * noise[y as usize * TILE + x as usize];
                            weight[i] += k;
                        }
                    }
                }
            }
        }
        sum.par_iter_mut().zip(&weight).zip(f.stable).for_each(|((s, k), v)| *s = v - *s / k.max(1e-6));
        Some(sum)
    }

    /// The noise in one tile.
    fn tile(&self, f: &Input, mean: &[f32], (tx, ty): (isize, isize), period: usize) -> Vec<f32> {
        let (s, n) = (self.cell, TILE / self.cell);
        let mut x = Map::new(n, n, 2 * s * s + 1);
        let xs: Vec<usize> = (0..TILE).map(|i| repeat(tx + i as isize, f.width, period)).collect();
        for y in 0..TILE {
            let row = repeat(ty + y as isize, f.height, period) * f.width;
            for (i, px) in xs.iter().enumerate() {
                let at = row + px;
                let range = f.range / f.unit.map_or(1.0, |u| u[at]);
                let k = (y % s) * s + i % s;
                let to = x.at(i / s, y / s);
                let v = (f.stable[at] - mean[at]) / 4.0;
                to[k] = if v.is_finite() { v.clamp(-4.0, 4.0) } else { 0.0 };
                // Rebuilt highlights go far above white, where it was never trained.
                to[s * s + k] = (mean[at] / range).min(1.2);
                if k == 0 {
                    to[2 * s * s] = 4.0 / range;
                }
            }
        }
        let all = |b: &[Block], x: Map| b.iter().fold(x, |x, b| b.run(x));
        let [d0, d1, mid, u1, u0] = &self.blocks;
        let a = all(d0, self.head.run(&x).leak(0.0));
        let b = all(d1, self.halve[0].run(&a));
        let c = all(mid, self.halve[1].run(&b));
        let b = all(u1, self.double[0].run(&c).spread().add(&b));
        let a = all(u0, self.double[1].run(&b).spread().add(&a));
        let mut y = self.tail.run(&a);
        let mut out = vec![0f32; TILE * TILE];
        for (i, o) in out.iter_mut().enumerate() {
            let (px, py) = (i % TILE, i / TILE);
            let v = y.at(px / s, py / s)[(py % s) * s + px % s];
            *o = if v.is_finite() { v } else { 0.0 };
        }
        out
    }
}

/// The mean of the photosites of the same filter colour in a 9×9 window.
fn local_mean(f: &Input) -> Vec<f32> {
    let (w, h) = (f.width, f.height);
    let mut out = vec![0f32; w * h];
    for c in 0..3 {
        let on = |i: usize| f.cfa.at(i % w, i / w) == c;
        let part = |i: usize| if on(i) && f.stable[i].is_finite() { f.stable[i] } else { 0.0 };
        let sum = box_mean(&(0..w * h).into_par_iter().map(part).collect::<Vec<_>>(), w, h, 4);
        let one = |i: usize| if on(i) { 1.0 } else { 0.0 };
        let n = box_mean(&(0..w * h).into_par_iter().map(one).collect::<Vec<_>>(), w, h, 4);
        out.par_iter_mut().enumerate().filter(|(i, _)| on(*i)).for_each(|(i, o)| *o = sum[i] / n[i].max(1e-6));
    }
    out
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
}

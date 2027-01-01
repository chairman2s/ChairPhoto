//! The two greens of a Bayer sensor sit in different rows, one beside red and one beside blue,
//! and on some bodies they do not read alike: a Canon 7D's differ by 2.3 % at ISO 100. Every
//! second green is then too bright, which the demosaic keeps as a faint weave over anything
//! smooth. This measures the difference on the frame itself and takes it out.
//!
//! One number for the frame: the difference is the sensor's, not the scene's. It is taken
//! from blocks of a fair brightness that hold nothing clipped, and believed only where most of
//! them agree on its direction, so that a pattern in the picture does not pass for it.

use crate::{Cfa, Mosaic};
use rayon::prelude::*;

/// Photosites along a block's side.
const BLOCK: usize = 64;
/// Blocks darker than this say more about noise and the black level than about the greens.
const DARK: f32 = 0.02;
/// A block with anything this bright in it may hold clipped greens.
const BRIGHT: f32 = 0.9;
/// The least difference worth taking out, and the most a sensor has: beyond it something
/// else is wrong with the frame.
const LEAST: f32 = 0.003;
const MOST: f32 = 0.08;
/// Values up to here get the whole correction; it fades out towards [`END`], so that what
/// clipped stays at its ceiling.
const FULL: f32 = 0.8;
const END: f32 = 0.95;

/// The greens of the red rows over those of the blue rows, less 1: 0 where the frame does not
/// show a difference clearly, or is not a Bayer frame.
pub fn difference(m: &Mosaic) -> f32 {
    let Some(first) = places(m) else { return 0.0 };
    let (w, h) = (m.width, m.height);
    let (bw, bh) = (w / BLOCK, h / BLOCK);
    if bw * bh < 16 {
        return 0.0;
    }
    // Per block: the sum of each green, added up in the block's own order whatever the threads
    // do. A row of blocks at a time, row by row, so that the frame is read as it lies.
    let mut seen: Vec<f32> = (0..bh)
        .into_par_iter()
        .flat_map_iter(|by| {
            let mut sums = vec![(0f32, 0f32, 0f32); bw];
            for y in (by * BLOCK..(by + 1) * BLOCK).step_by(2) {
                // The green of this row pair's first row, then the one below it.
                let one = &m.data[(y + first.1) * w..][..bw * BLOCK];
                let two = &m.data[(y + 1 - first.1) * w..][..bw * BLOCK];
                for ((a, c, top), (one, two)) in sums.iter_mut().zip(one.chunks_exact(BLOCK).zip(two.chunks_exact(BLOCK))) {
                    for x in (0..BLOCK).step_by(2) {
                        let (p, q) = (one[x + first.0], two[x + 1 - first.0]);
                        *a += p;
                        *c += q;
                        *top = top.max(p).max(q);
                    }
                }
            }
            sums.into_iter().filter_map(|(a, c, top)| {
                let mean = (a + c) / (BLOCK * BLOCK / 2) as f32;
                (top < BRIGHT && mean > DARK).then(|| (a - c) / (0.5 * (a + c)))
            })
        })
        .collect();
    if seen.len() < 16 {
        return 0.0;
    }
    seen.sort_by(f32::total_cmp);
    let at = |share: usize| seen[(seen.len() - 1) * share / 4];
    let (low, middle, high) = (at(1), at(2), at(3));
    let agreed = low * high > 0.0;
    if agreed && (LEAST..=MOST).contains(&middle.abs()) {
        middle
    } else {
        0.0
    }
}

/// Where the green of the red rows is, as (x, y) in the 2×2 pattern.
fn places(m: &Mosaic) -> Option<(usize, usize)> {
    let Cfa::Bayer(p) = m.cfa else { return None };
    let red = p.iter().position(|c| *c == 0)?;
    let row = red / 2;
    let x = 1 - red % 2;
    (p[row * 2 + x] == 1 && p[(1 - row) * 2 + (1 - x)] == 1 && m.width >= 2 * BLOCK && m.height >= 2 * BLOCK).then_some((x, row))
}

/// Make the two greens read alike, each moved half the way. Returns what was taken out.
pub fn even(m: &mut Mosaic) -> f32 {
    let d = difference(m);
    let Some((gx, gy)) = places(m).filter(|_| d != 0.0) else { return 0.0 };
    let w = m.width;
    // The red rows' green over the mean of both is 1 + d/2 to first order.
    let gains = [1.0 / (1.0 + 0.5 * d), 1.0 / (1.0 - 0.5 * d)];
    m.data.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let (gain, x0) = if y % 2 == gy { (gains[0], gx) } else { (gains[1], 1 - gx) };
        for v in row.iter_mut().skip(x0).step_by(2) {
            let keep = ((*v - FULL) / (END - FULL)).clamp(0.0, 1.0);
            if keep < 1.0 {
                *v *= gain + (1.0 - gain) * keep;
            }
        }
    });
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(pattern: [u8; 4], lift: f32) -> Mosaic {
        let (w, h) = (512, 384);
        let cfa = Cfa::Bayer(pattern);
        let red_row = pattern.iter().position(|c| *c == 0).unwrap() / 2;
        let mut s = 7u64;
        let data = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                let noise = ((s >> 40) as f32 / (1u64 << 24) as f32 - 0.5) * 0.004;
                // Level steps and no slope: the two greens lie a row apart, so a slope down the
                // whole frame would itself read as a difference between them.
                let scene = 0.1 + 0.5 * (x / 64 % 3) as f32 / 3.0 + 0.2 * (y / 32 % 2) as f32;
                let scene = if x >= 400 && y >= 300 { 1.0 } else { scene };
                let own = if cfa.at(x, y) == 1 && y % 2 == red_row { 1.0 + lift } else { 1.0 };
                if scene >= 1.0 { 1.0 } else { scene * own + noise }
            })
            .collect();
        Mosaic { width: w, height: h, data, cfa, wb: [2.0, 1.0, 1.5], cam_to_srgb: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]], iso: None, camera: String::new() }
    }

    /// A difference between the greens is found in every Bayer pattern and taken out; red, blue
    /// and what clipped are not touched.
    #[test]
    fn greens_that_differ_are_made_alike() {
        for pattern in [[0, 1, 1, 2], [1, 0, 2, 1], [2, 1, 1, 0], [1, 2, 0, 1]] {
            for lift in [0.023f32, -0.01] {
                let mut m = frame(pattern, lift);
                let before = m.clone();
                let found = difference(&m);
                assert!((found - lift).abs() < 0.002, "{pattern:?}: {found} for {lift}");
                even(&mut m);
                assert!(difference(&m) == 0.0, "{pattern:?}");
                let sum = |row: usize| -> f64 {
                    (0..m.width * m.height).filter(|i| m.cfa.at(i % m.width, i / m.width) == 1 && i / m.width % 2 == row && before.data[*i] < 0.7).map(|i| m.data[i] as f64).sum()
                };
                let left = sum(0) / sum(1) - 1.0;
                assert!(left.abs() < 0.001, "{pattern:?}: {left} left of {lift}");
                for (i, (a, b)) in before.data.iter().zip(&m.data).enumerate() {
                    let (x, y) = (i % m.width, i / m.width);
                    if m.cfa.at(x, y) != 1 || *a >= 1.0 {
                        assert_eq!(a, b, "{pattern:?} at {x}, {y}");
                    }
                }
            }
        }
    }

    /// Greens that agree, an X-Trans frame and a frame too small to tell are left as they are.
    #[test]
    fn nothing_is_done_without_a_clear_difference() {
        for mut m in [frame([0, 1, 1, 2], 0.0), frame([0, 1, 1, 2], 0.001)] {
            let before = m.data.clone();
            assert_eq!(even(&mut m), 0.0);
            assert_eq!(before, m.data);
        }
        let mut x = frame([0, 1, 1, 2], 0.03);
        x.cfa = Cfa::XTrans([[1, 1, 0, 1, 1, 2], [1, 1, 2, 1, 1, 0], [2, 0, 1, 0, 2, 1], [1, 1, 2, 1, 1, 0], [1, 1, 0, 1, 1, 2], [0, 2, 1, 2, 0, 1]]);
        assert_eq!(even(&mut x), 0.0);
        let mut small = frame([0, 1, 1, 2], 0.03);
        (small.width, small.height) = (64, 64);
        small.data.truncate(64 * 64);
        assert_eq!(even(&mut small), 0.0);
    }
}

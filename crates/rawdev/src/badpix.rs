//! Hot, dead and stuck photosites: found by one question a lens cannot fake.
//!
//! Light reaches the sensor through a lens, so even the smallest star spills into the
//! photosites around the one it lands on. A defect does not: the site itself is far off and
//! its neighbours know nothing about it. A site is repaired only when it stands out hugely
//! from the sites of its own colour **and** the ring around it is undisturbed, measured
//! against the frame's own noise. When noise makes the two cases hard to tell apart the site
//! is left alone: a weak defect is the denoiser's problem, an erased star is nobody's to undo.

use crate::wide::wide;
use crate::{Cfa, Mosaic};
use rayon::prelude::*;

/// The least the ring of eight must hold, as a share of the site's own excess, for the excess
/// to be light. Real lenses put 0.3 or more there; see the star test.
const SPILL: f32 = 0.12;
/// How far (in noise sigmas) a site must stand out before its ring can settle the question.
const SIGMAS: f32 = 30.0;

/// Offsets to the nearest photosites of the same colour, nearest first, per pattern phase.
pub(crate) struct SameColour {
    side: usize,
    near: Vec<[(i32, i32); 8]>,
}

impl SameColour {
    pub(crate) fn new(cfa: &Cfa) -> Self {
        let side = if matches!(cfa, Cfa::Bayer(_)) { 2 } else { 6 };
        let near = (0..side * side)
            .map(|p| {
                let (x, y) = (p % side, p / side);
                let own = cfa.at(x, y);
                let mut v: Vec<(i32, i32)> = (-4i32..=4)
                    .flat_map(|dy| (-4i32..=4).map(move |dx| (dx, dy)))
                    .filter(|&(dx, dy)| {
                        (dx, dy) != (0, 0)
                            && cfa.at((x as i32 + dx + 12) as usize, (y as i32 + dy + 12) as usize) == own
                    })
                    .collect();
                v.sort_by_key(|&(dx, dy)| (dx * dx + dy * dy, dy, dx));
                std::array::from_fn(|i| v[i])
            })
            .collect();
        SameColour { side, near }
    }

    #[inline]
    pub(crate) fn at(&self, x: usize, y: usize) -> &[(i32, i32); 8] {
        &self.near[(y % self.side) * self.side + x % self.side]
    }
}

/// Noise variance as `shot * level + read`, measured from the frame: enough to say what "far
/// off" means here. Taken from the smaller differences, so detail does not pass for noise.
fn noise(m: &Mosaic) -> (f32, f32) {
    let same = SameColour::new(&m.cfa);
    const BINS: usize = 24;
    // Level bins spaced in the square root, where shot noise is even.
    let step = (m.width * m.height / 400_000).max(1) | 1;
    let mut bins: Vec<Vec<f32>> = vec![Vec::new(); BINS];
    let (mut lev, w, h) = (vec![0f64; BINS], m.width, m.height);
    let look = |i: usize| -> Option<(usize, f32, f32)> {
        let (x, y) = (i % w, i / w);
        if x < 4 || x >= w - 4 {
            return None;
        }
        let v = m.data[y * w + x];
        let near = same.at(x, y);
        let mut n = [0f32; 4];
        for (o, &(dx, dy)) in n.iter_mut().zip(near) {
            *o = m.data[(y as i32 + dy) as usize * w + (x as i32 + dx) as usize];
        }
        let mean = (n[0] + n[1] + n[2] + n[3]) * 0.25;
        if !(mean < 0.9) || !v.is_finite() {
            return None;
        }
        let b = ((mean.max(0.0).sqrt() * BINS as f32) as usize).min(BINS - 1);
        // Var(v - mean of four) = 1.25 sigma².
        Some((b, (v - mean).abs(), mean.max(0.0)))
    };
    // Reaching all over the frame takes the time, so all threads do that; added up in order.
    let (first, end) = (4 * w + 4, w * (h - 4));
    let looks: Vec<_> = (0..end.saturating_sub(first).div_ceil(step)).into_par_iter().with_min_len(1 << 10).filter_map(|k| look(first + k * step)).collect();
    for (b, off, mean) in looks {
        bins[b].push(off);
        lev[b] += mean as f64;
    }
    let mut pts: Vec<(f64, f64, f64)> = Vec::new();
    for (b, mut d) in bins.into_iter().enumerate() {
        if d.len() < 200 {
            continue;
        }
        let k = d.len() / 4;
        let n = d.len() as f64;
        // The lower quartile of |N(0,1)| is 0.3186.
        let q = *d.select_nth_unstable_by(k, f32::total_cmp).1 as f64 / 0.3186;
        pts.push((lev[b] / n, q * q / 1.25, n));
    }
    if pts.is_empty() {
        return (0.0, 1e-6);
    }
    // Weighted line, relative errors, both terms kept non-negative.
    let (mut sw, mut sx, mut sy, mut sxx, mut sxy) = (0f64, 0f64, 0f64, 0f64, 0f64);
    for &(x, y, n) in &pts {
        let wt = n.min(20_000.0) / (y + 1e-9).powi(2);
        sw += wt;
        sx += wt * x;
        sy += wt * y;
        sxx += wt * x * x;
        sxy += wt * x * y;
    }
    let det = sw * sxx - sx * sx;
    let mut a = if det > 1e-12 * sw * sxx { (sw * sxy - sx * sy) / det } else { 0.0 };
    let mut b = (sy - a * sx) / sw;
    if a < 0.0 {
        a = 0.0;
        b = sy / sw;
    }
    if b < 0.0 {
        b = 0.0;
        a = sxy / sxx.max(1e-30);
    }
    (a as f32, (b as f32).max(1e-9))
}

fn median(v: &mut [f32]) -> f32 {
    v.sort_unstable_by(f32::total_cmp);
    let n = v.len();
    if n % 2 == 1 { v[n / 2] } else { 0.5 * (v[n / 2 - 1] + v[n / 2]) }
}

/// The cheap screen for a row of photosites `v` with the four nearest of their colour `n`:
/// sets `out` where one stands beyond those four by a clear margin, or is no number, and is
/// of the `kind` asked for. The noise is `shot * level + read`.
#[inline(always)]
fn screen_row_all(v: &[f32], n: [&[f32]; 4], [shot, read]: [f32; 2], (kind, k): (&[u8], u8), out: &mut [u8]) {
    let len = out.len();
    let (v, kind, [a, b, c, d]) = (&v[..len], &kind[..len], n.map(|n| &n[..len]));
    for x in 0..len {
        let lo = a[x].min(b[x]).min(c[x].min(d[x]));
        let hi = a[x].max(b[x]).max(c[x].max(d[x]));
        let far = (v[x] - hi).max(lo - v[x]);
        let beyond = (far > 0.0) & (far * far > 100.0 * (shot * lo.max(0.0) + read));
        out[x] |= ((beyond | !(v[x].abs() < f32::INFINITY)) & (kind[x] == k)) as u8;
    }
}
wide!(fn screen_row(v: &[f32], n: [&[f32]; 4], noise: [f32; 2], kind: (&[u8], u8), out: &mut [u8]) = screen_row_all);

/// Indices of the defective photosites, ascending.
pub fn find(m: &Mosaic) -> Vec<usize> {
    let (w, h) = (m.width, m.height);
    if w < 16 || h < 16 || m.data.len() != w * h {
        return Vec::new();
    }
    let (shot, read) = noise(m);
    let same = SameColour::new(&m.cfa);
    let get = |x: i32, y: i32| -> Option<f32> {
        (x >= 0 && y >= 0 && x < w as i32 && y < h as i32).then(|| m.data[y as usize * w + x as usize])
    };
    // The median of a site's own colour around it, leaving out `skip` (the suspect).
    let level = |x: i32, y: i32, skip: (i32, i32)| -> f32 {
        let mut v = [0f32; 8];
        let mut n = 0;
        for &(dx, dy) in same.at(x as usize, y as usize) {
            if (x + dx, y + dy) != skip {
                if let Some(s) = get(x + dx, y + dy).filter(|s| s.is_finite()) {
                    v[n] = s;
                    n += 1;
                }
            }
        }
        if n == 0 { 0.0 } else { median(&mut v[..n]) }
    };
    let judge = |x: usize, y: usize| -> bool {
        let v = m.data[y * w + x];
        if !v.is_finite() {
            return true;
        }
        let (xi, yi) = (x as i32, y as i32);
        let base = level(xi, yi, (xi, yi));
        let excess = v - base;
        let var = shot * base.max(0.0) + read;
        // A dark site can only prove itself against a bright surround.
        if excess.abs() < SIGMAS * var.sqrt() || excess.abs() < 0.15 * base.abs() {
            return false;
        }
        // The spread of its own colour nearby: texture is not a defect.
        let mut spread = 0f32;
        let mut top = 0f32;
        for &(dx, dy) in same.at(x, y) {
            if let Some(s) = get(xi + dx, yi + dy) {
                let d = (s - base).abs();
                spread += d;
                top = top.max(d);
            }
        }
        if spread - top > 0.8 * excess.abs() {
            return false;
        }
        // The ring. White balance puts every colour on one scale, so a grey spill is even.
        let own = m.cfa.at(x, y);
        let (mut spill, mut signed, mut worst, mut var_ring) = (0f32, 0f32, 0f32, 0f32);
        for dy in -1..=1 {
            for dx in -1..=1 {
                if (dx, dy) == (0, 0) {
                    continue;
                }
                let Some(s) = get(xi + dx, yi + dy).filter(|s| s.is_finite()) else { continue };
                let g = m.wb[m.cfa.at((xi + dx) as usize, (yi + dy) as usize)] / m.wb[own];
                let l = level(xi + dx, yi + dy, (xi, yi));
                let e = (s - l) * g * excess.signum();
                spill += e.abs();
                signed += e;
                worst = worst.max(e.abs());
                var_ring += (shot * l.max(0.0) + read) * g * g;
            }
        }
        // One neighbour may itself be defective; it is no evidence then.
        if worst > 0.4 * excess.abs() {
            signed -= worst;
        }
        // Noise alone gives each site 0.8 sigma.
        let floor = 0.8 * (var_ring * 8.0).sqrt();
        // Busy surroundings disturb the ring too, but not all in the site's own direction.
        let busy = 1.3 * floor + 0.8 * (spread - top);
        spill - worst < 1.8 * SPILL * excess.abs() + busy && signed < SPILL * excess.abs()
    };
    // For each row of the pattern: the kinds of place in it (the four nearest of the own
    // colour lie differently around each), and which kind every column is.
    let rows: Vec<(Vec<[(i32, i32); 4]>, Vec<u8>)> = (0..same.side)
        .map(|y| {
            let mut kinds: Vec<[(i32, i32); 4]> = Vec::new();
            let of: Vec<u8> = (0..same.side)
                .map(|x| {
                    let o: [(i32, i32); 4] = same.at(x, y)[..4].try_into().unwrap();
                    let k = kinds.iter().position(|k| *k == o).unwrap_or_else(|| {
                        kinds.push(o);
                        kinds.len() - 1
                    });
                    k as u8
                })
                .collect();
            (kinds, (0..w).map(|x| of[x % same.side]).collect())
        })
        .collect();
    (0..h)
        .into_par_iter()
        .flat_map_iter(|y| {
            let mut found = Vec::new();
            let screen = |found: &mut Vec<usize>, x: usize, v: f32, n: [f32; 4]| {
                let lo = n[0].min(n[1]).min(n[2].min(n[3]));
                let hi = n[0].max(n[1]).max(n[2].max(n[3]));
                // Cheap screen: beyond the four nearest of its colour, by a clear margin.
                let d = (v - hi).max(lo - v);
                let out = d > 0.0 && d * d > 100.0 * (shot * lo.max(0.0) + read);
                if (out || !v.is_finite()) && judge(x, y) {
                    found.push(y * w + x);
                }
            };
            let near = |x: usize| same.at(x, y)[..4].iter();
            let edge = |x: usize| {
                let mut n = [f32::NAN; 4];
                for (o, &(dx, dy)) in n.iter_mut().zip(near(x)) {
                    *o = get(x as i32 + dx, y as i32 + dy).unwrap_or(f32::NAN);
                }
                n
            };
            if y < 4 || y + 4 >= h {
                (0..w).for_each(|x| screen(&mut found, x, m.data[y * w + x], edge(x)));
                return found;
            }
            (0..4).for_each(|x| screen(&mut found, x, m.data[y * w + x], edge(x)));
            // Inside, the offsets repeat with the pattern and need no edge checks: the whole
            // row is screened once for each kind of place the pattern has in it, and every
            // photosite keeps the answer of its own kind.
            let n = w - 8;
            let (kinds, kind) = &rows[y % same.side];
            let mut out = vec![0u8; n.next_multiple_of(8)];
            let from = |(dx, dy): (i32, i32)| &m.data[((y as i32 + dy) * w as i32 + 4 + dx) as usize..][..n];
            for (k, o) in kinds.iter().enumerate() {
                screen_row(from((0, 0)), o.map(from), [shot, read], (&kind[4..4 + n], k as u8), &mut out[..n]);
            }
            for (some, eight) in out.chunks_exact(8).enumerate() {
                let mut left = u64::from_le_bytes(eight.try_into().unwrap());
                while left != 0 {
                    let x = 4 + some * 8 + left.trailing_zeros() as usize / 8;
                    left &= left - 1;
                    if judge(x, y) {
                        found.push(y * w + x);
                    }
                }
            }
            (w - 4..w).for_each(|x| screen(&mut found, x, m.data[y * w + x], edge(x)));
            found
        })
        .collect()
}

/// Replace the listed photosites from good ones of their own colour, along the direction in
/// which the picture changes least.
pub fn patch(m: &mut Mosaic, bad: &[usize]) {
    let (w, h) = (m.width, m.height);
    let same = SameColour::new(&m.cfa);
    let is_bad = |i: usize| bad.binary_search(&i).is_ok();
    let fixed: Vec<f32> = bad
        .iter()
        .map(|&i| {
            let (x, y) = ((i % w) as i32, (i / w) as i32);
            let get = |dx: i32, dy: i32| -> Option<f32> {
                let (xx, yy) = (x + dx, y + dy);
                if xx < 0 || yy < 0 || xx >= w as i32 || yy >= h as i32 {
                    return None;
                }
                let j = yy as usize * w + xx as usize;
                (!is_bad(j) && m.data[j].is_finite()).then(|| m.data[j])
            };
            let near = same.at(x as usize, y as usize);
            let mut best: Option<(f32, f32)> = None;
            for &(dx, dy) in near {
                if !near.contains(&(-dx, -dy)) {
                    continue;
                }
                if let (Some(a), Some(b)) = (get(dx, dy), get(-dx, -dy)) {
                    let cost = (a - b).abs() * ((dx * dx + dy * dy) as f32).sqrt();
                    if best.is_none_or(|(c, _)| cost < c) {
                        best = Some((cost, 0.5 * (a + b)));
                    }
                }
            }
            best.map(|(_, v)| v).unwrap_or_else(|| {
                let (mut s, mut n) = (0f32, 0f32);
                for &(dx, dy) in near {
                    if let Some(v) = get(dx, dy) {
                        let k = 1.0 / (dx * dx + dy * dy) as f32;
                        s += k * v;
                        n += k;
                    }
                }
                if n > 0.0 { s / n } else { 0.0 }
            })
        })
        .collect();
    for (&i, v) in bad.iter().zip(fixed) {
        m.data[i] = v;
    }
}

/// Find and repair; returns how many photosites were replaced.
pub fn repair(m: &mut Mosaic) -> usize {
    let bad = find(m);
    patch(m, &bad);
    bad.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{frame, CFAS};

    /// Repeatable noise in -0.5..0.5.
    fn grain(i: usize) -> f32 {
        let mut s = (i as u32).wrapping_mul(2654435761) ^ 0x9e37;
        s ^= s >> 15;
        s = s.wrapping_mul(2246822519);
        ((s ^ (s >> 13)) & 0xffff) as f32 / 65535.0 - 0.5
    }

    fn sky(cfa: Cfa, stars: &[(f32, f32, f32)]) -> Mosaic {
        let mut m = frame(198, 180, cfa, |x, y| {
            let mut l = 0.05 + 0.0004 * x;
            for (sx, sy, a) in stars {
                // A lens as sharp as lenses get: 1.2 photosites across at half height.
                let r2 = (x - sx).powi(2) + (y - sy).powi(2);
                l += a * (-r2 / (2.0 * 0.51f32.powi(2))).exp();
            }
            [l; 3]
        });
        m.data.iter_mut().enumerate().for_each(|(i, v)| *v += 0.002 * grain(i));
        m
    }

    #[test]
    fn planted_defects_are_found_and_repaired_and_nothing_else() {
        for cfa in CFAS {
            let clean = sky(cfa, &[]);
            let mut m = clean.clone();
            // Hot, stuck, dead, a pair, and one at the very corner.
            let bad = [(0, 0, 0.7), (40, 50, 0.6), (41, 50, 0.9), (90, 77, 1.0), (150, 20, 0.0), (197, 179, 0.5)];
            for (x, y, v) in bad {
                m.data[y * 198 + x] = v;
            }
            let found = find(&m);
            let mut want: Vec<usize> = bad.iter().map(|(x, y, _)| y * 198 + x).collect();
            want.sort();
            assert_eq!(found, want, "{cfa:?}");
            assert_eq!(repair(&mut m), 6);
            for i in want {
                assert!((m.data[i] - clean.data[i]).abs() < 0.01, "{} for {}", m.data[i], clean.data[i]);
            }
        }
    }

    #[test]
    fn stars_are_left_alone() {
        for cfa in CFAS {
            let stars: Vec<(f32, f32, f32)> = (0..300)
                .map(|i| (10.0 + 178.0 * (grain(i) + 0.5), 10.0 + 160.0 * (grain(i + 999) + 0.5), 0.05 + 0.9 * (grain(i + 5000) + 0.5)))
                .collect();
            assert_eq!(find(&sky(cfa, &stars)), Vec::<usize>::new(), "{cfa:?}");
        }
    }

    #[test]
    fn a_sample_that_is_not_a_number_is_repaired() {
        let mut m = sky(CFAS[0], &[]);
        m.data[5000] = f32::NAN;
        assert_eq!(repair(&mut m), 1);
        assert!(m.data.iter().all(|v| v.is_finite()));
    }
}

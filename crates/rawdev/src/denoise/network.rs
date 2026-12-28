//! A neural network as a first estimate for [`super::run_with`]: what goes into it, how a frame
//! is cut into tiles, and how its picture is put back on the mosaic.
//!
//! The crate runs no network runtime. A caller that has one (ONNX Runtime with a GPU) wraps it
//! in [`Network`]; [`super::utnet`] is one that runs here, on the processor.
//!
//! The two inputs are those the published RAW denoisers were trained on (RawNIND, Brummer & De
//! Vleeschouwer 2025, and Okeinla, both GPL-3.0): sensor values without white balance, the
//! answer at a brightness of the network's own choosing.

use crate::{Cfa, Mosaic};
use rayon::prelude::*;

/// What a network reads and writes; all planes one after the other, row by row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reads {
    /// Four planes R, G, G, B of `side`² (Bayer, starting on red) → camera R, G, B of (2·side)².
    Bayer,
    /// Linear Rec.2020 R, G, B of `side`² (any sensor, simply demosaiced) → the same, clean.
    Rec2020,
}

pub trait Network: Sync {
    fn reads(&self) -> Reads;
    /// Side of the square tile it takes.
    fn side(&self) -> usize;
    /// One tile.
    fn run(&self, tile: &[f32]) -> Result<Vec<f32>, String>;
    /// May several tiles run at once? No for a GPU session.
    fn many(&self) -> bool {
        false
    }
}

/// Linear sRGB → linear Rec.2020 (ITU-R BT.2087).
const TO_2020: [[f64; 3]; 3] =
    [[0.6274, 0.3293, 0.0433], [0.0691, 0.9195, 0.0114], [0.0164, 0.0880, 0.8956]];

/// The clean mosaic as the network sees it, in `Mosaic::data` units. The caller asks between
/// tiles (`stop`) whether to go on.
pub fn estimate(m: &Mosaic, net: &dyn Network, stop: &(dyn Fn() -> bool + Sync)) -> Result<Vec<f32>, String> {
    m.check()?;
    let side = net.side();
    let (w, h) = (m.width as isize, m.height as isize);
    // Pixels of the frame per tile side, and the origin that puts red first.
    let (span, ox, oy) = match (net.reads(), m.cfa) {
        (Reads::Bayer, Cfa::Bayer(p)) => {
            let red = p.iter().position(|c| *c == 0).ok_or("no red photosite")?;
            (2 * side as isize, -((red as isize) & 1), -((red as isize) >> 1))
        }
        (Reads::Bayer, _) => return Err("this network reads Bayer frames only".into()),
        (Reads::Rec2020, _) => (side as isize, 0, 0),
    };
    if !(64..=4096).contains(&side) {
        return Err(format!("unusable tile side {side}"));
    }
    let overlap = 64.min(span / 4);
    // The outermost pixels of a tile saw nothing beyond it: they get no say where another has.
    let trim = 8;
    let starts = |n: isize, o: isize| -> Vec<isize> {
        let mut v = vec![o - trim];
        while v[v.len() - 1] + span - trim < n {
            v.push(v[v.len() - 1] + span - overlap);
        }
        v
    };
    // An even start keeps a Bayer tile on red.
    let align = |v: Vec<isize>, o: isize| -> Vec<isize> { v.into_iter().map(|s| o + (s - o) / 2 * 2).collect() };
    let (xs, ys) = (align(starts(w, ox), ox), align(starts(h, oy), oy));
    let tiles: Vec<(isize, isize)> = ys.iter().flat_map(|y| xs.iter().map(move |x| (*x, *y))).collect();
    let colour = Colour::of(m)?;
    let mut sum = vec![0f32; m.data.len()];
    let mut weight = vec![0f32; m.data.len()];
    let one = |&(tx, ty): &(isize, isize)| -> Result<Vec<f32>, String> {
        if stop() {
            return Err("stopped".into());
        }
        let input = match net.reads() {
            Reads::Bayer => packed(m, tx, ty, side),
            Reads::Rec2020 => colour.tile(m, tx, ty, side),
        };
        let out = net.run(&input)?;
        let n = (span * span) as usize;
        if out.len() != 3 * n {
            return Err(format!("the network returned {} values, not {}", out.len(), 3 * n));
        }
        // Only the filter colour of each photosite is kept.
        let mut kept = vec![0f32; n];
        for y in ty.max(0)..(ty + span).min(h) {
            for x in tx.max(0)..(tx + span).min(w) {
                let i = ((y - ty) * span + x - tx) as usize;
                let c = m.cfa.at(x as usize, y as usize);
                kept[i] = match net.reads() {
                    Reads::Bayer => out[c * n + i],
                    Reads::Rec2020 => colour.back(c, [out[i], out[n + i], out[2 * n + i]]),
                };
            }
        }
        // These networks answer on a scale of their own, some even negative, which drifts with what
        // a tile shows (by a tenth in Okeinla's): the sensor says what it is.
        let (mut have, mut want) = (0f64, 0f64);
        for y in ty.max(0)..(ty + span).min(h) {
            for x in tx.max(0)..(tx + span).min(w) {
                let (e, v) = (kept[((y - ty) * span + x - tx) as usize], m.data[(y * w + x) as usize]);
                if e.is_finite() && v.is_finite() {
                    have += e as f64;
                    want += v as f64;
                }
            }
        }
        // A black tile says nothing about scale, and needs none.
        let gain = if want > 0.0 { (want / have) as f32 } else { 0.0 };
        if !gain.is_finite() {
            return Err("the network returned an empty picture".into());
        }
        kept.iter_mut().for_each(|v| *v *= gain);
        Ok(kept)
    };
    let ramp = |i: isize| ((i.min(span - 1 - i) - trim).max(0) as f32 + 0.5) / (overlap - 2 * trim).max(1) as f32;
    let at_once = if net.many() { rayon::current_num_threads().max(1) } else { 1 };
    for some in tiles.chunks(at_once) {
        let done: Vec<Result<Vec<f32>, String>> =
            if at_once > 1 { some.par_iter().map(one).collect() } else { some.iter().map(one).collect() };
        for ((tx, ty), kept) in some.iter().zip(done) {
            let kept = kept?;
            for y in (*ty).max(0)..(ty + span).min(h) {
                for x in (*tx).max(0)..(tx + span).min(w) {
                    let v = kept[((y - ty) * span + x - tx) as usize];
                    let k = ramp(x - tx).min(1.0) * ramp(y - ty).min(1.0);
                    let i = (y * w + x) as usize;
                    sum[i] += k * v;
                    weight[i] += k;
                }
            }
        }
    }
    sum.par_iter_mut().zip(&weight).for_each(|(s, w)| *s /= w.max(1e-6));
    Ok(sum)
}

/// A coordinate outside the frame, mirrored back in on the same filter colour.
fn mirror(i: isize, n: usize) -> usize {
    let last = n as isize - 1;
    let i = i.rem_euclid(2 * last);
    (if i > last { 2 * last - i } else { i }) as usize
}

/// Values below black stay: cut off, they would tell the network of light that is not there.
fn packed(m: &Mosaic, tx: isize, ty: isize, side: usize) -> Vec<f32> {
    let mut t = vec![0f32; 4 * side * side];
    for (p, plane) in t.chunks_exact_mut(side * side).enumerate() {
        for (y, row) in plane.chunks_exact_mut(side).enumerate() {
            let yy = mirror(ty + (2 * y + p / 2) as isize, m.height);
            for (x, o) in row.iter_mut().enumerate() {
                let v = m.data[yy * m.width + mirror(tx + (2 * x + p % 2) as isize, m.width)];
                *o = if v.is_finite() { v.min(1.0) } else { 0.0 };
            }
        }
    }
    t
}

/// White-balanced camera colour ↔ Rec.2020.
struct Colour {
    wb: [f32; 3],
    to: [[f32; 3]; 3],
    from: [[f32; 3]; 3],
}

impl Colour {
    fn of(m: &Mosaic) -> Result<Colour, String> {
        let mut to = [[0f64; 3]; 3];
        for (r, row) in to.iter_mut().enumerate() {
            for (c, v) in row.iter_mut().enumerate() {
                *v = (0..3).map(|k| TO_2020[r][k] * m.cam_to_srgb[k][c] as f64).sum();
            }
        }
        let cof = |r: usize, c: usize| {
            let (a, b, x, y) = ((r + 1) % 3, (r + 2) % 3, (c + 1) % 3, (c + 2) % 3);
            to[a][x] * to[b][y] - to[a][y] * to[b][x]
        };
        let det: f64 = (0..3).map(|c| to[0][c] * cof(0, c)).sum();
        if !(det.abs() > 1e-6) {
            return Err("unusable colour matrix".into());
        }
        let mut from = [[0f32; 3]; 3];
        for (r, row) in from.iter_mut().enumerate() {
            for (c, v) in row.iter_mut().enumerate() {
                *v = (cof(c, r) / det) as f32;
            }
        }
        Ok(Colour { wb: m.wb, to: to.map(|r| r.map(|v| v as f32)), from })
    }

    /// Camera value under filter `c` of a Rec.2020 colour.
    fn back(&self, c: usize, v: [f32; 3]) -> f32 {
        (self.from[c][0] * v[0] + self.from[c][1] * v[1] + self.from[c][2] * v[2]) / self.wb[c]
    }

    /// A tile with every missing colour averaged from the photosites around it, nearer ones
    /// counting more.
    fn tile(&self, m: &Mosaic, tx: isize, ty: isize, side: usize) -> Vec<f32> {
        let n = side * side;
        let r = if matches!(m.cfa, Cfa::Bayer(_)) { 1isize } else { 2 };
        let mut t = vec![0f32; 3 * n];
        for y in 0..side {
            for x in 0..side {
                let (cx, cy) = (mirror(tx + x as isize, m.width) as isize, mirror(ty + y as isize, m.height) as isize);
                let (mut s, mut k) = ([0f32; 3], [0f32; 3]);
                for dy in -r..=r {
                    for dx in -r..=r {
                        let (xx, yy) = (cx + dx, cy + dy);
                        if xx < 0 || yy < 0 || xx >= m.width as isize || yy >= m.height as isize {
                            continue;
                        }
                        let v = m.data[yy as usize * m.width + xx as usize];
                        if v.is_finite() {
                            let near = ((r + 1 - dx.abs()) * (r + 1 - dy.abs())) as f32;
                            let c = m.cfa.at(xx as usize, yy as usize);
                            s[c] += near * v;
                            k[c] += near;
                        }
                    }
                }
                let own = m.cfa.at(cx as usize, cy as usize);
                let v = m.data[cy as usize * m.width + cx as usize];
                if v.is_finite() {
                    (s[own], k[own]) = (v, 1.0);
                }
                let cam: [f32; 3] = std::array::from_fn(|c| s[c] / k[c].max(1e-6) * self.wb[c]);
                for (c, row) in self.to.iter().enumerate() {
                    t[c * n + y * side + x] = row[0] * cam[0] + row[1] * cam[1] + row[2] * cam[2];
                }
            }
        }
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::noise::{tests::scene, tests::XTRANS, NoiseModel};

    /// Gives its input back, at a brightness of its own.
    struct Echo(Reads, bool);

    /// A scale that differs from tile to tile.
    fn scale(t: &[f32]) -> f32 {
        -3e6 * (1.0 + t[0] + t[t.len() / 2])
    }

    impl Network for Echo {
        fn reads(&self) -> Reads {
            self.0
        }
        fn side(&self) -> usize {
            64
        }
        fn many(&self) -> bool {
            self.1
        }
        fn run(&self, t: &[f32]) -> Result<Vec<f32>, String> {
            if self.0 == Reads::Rec2020 {
                return Ok(t.iter().map(|v| v * scale(t)).collect());
            }
            // Each colour at its own photosites, nonsense everywhere else.
            let mut out = vec![9.0; 3 * 128 * 128];
            for (p, c) in [0, 1, 1, 2].into_iter().enumerate() {
                for i in 0..64 * 64 {
                    out[c * 128 * 128 + (2 * (i / 64) + p / 2) * 128 + 2 * (i % 64) + p % 2] = scale(t) * t[p * 64 * 64 + i];
                }
            }
            Ok(out)
        }
    }

    #[test]
    fn tiles_go_back_where_they_came_from() {
        for (reads, cfa) in [
            (Reads::Bayer, Cfa::Bayer([0, 1, 1, 2])),
            (Reads::Bayer, Cfa::Bayer([1, 2, 0, 1])),
            (Reads::Bayer, Cfa::Bayer([2, 1, 1, 0])),
            (Reads::Rec2020, XTRANS),
            (Reads::Rec2020, Cfa::Bayer([1, 0, 2, 1])),
        ] {
            let (mut m, _) = scene(cfa, 301, 207, &NoiseModel::none(), 1);
            m.cam_to_srgb = [[1.6, -0.5, -0.1], [-0.2, 1.5, -0.3], [0.0, -0.5, 1.5]];
            let one = estimate(&m, &Echo(reads, false), &|| false).unwrap();
            let worst = one.iter().zip(&m.data).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
            assert!(worst < 2e-3, "{reads:?} {cfa:?}: {worst}");
            assert_eq!(one, estimate(&m, &Echo(reads, true), &|| false).unwrap());
            assert!(estimate(&m, &Echo(reads, false), &|| true).is_err());
        }
        let (m, _) = scene(XTRANS, 64, 64, &NoiseModel::none(), 1);
        assert!(estimate(&m, &Echo(Reads::Bayer, false), &|| false).is_err());
    }
}

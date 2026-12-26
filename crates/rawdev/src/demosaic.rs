//! Demosaic. This first version averages the nearest photosites of each colour; it exists so
//! the other stages have something to run on.

use crate::{Linear, Mosaic};
use rayon::prelude::*;

/// White balance, neighbour averaging and the camera matrix: the engine with nothing in it.
pub fn develop_plain(m: &Mosaic) -> Linear {
    let (w, h) = (m.width, m.height);
    let r = if matches!(m.cfa, crate::Cfa::Bayer(_)) { 1isize } else { 2 };
    let mut rgb = vec![0f32; w * h * 3];
    rgb.par_chunks_mut(w * 3).enumerate().for_each(|(y, row)| {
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
            let mut cam = [0f32; 3];
            for c in 0..3 {
                let v = if c == own { m.data[y * w + x] } else { sum[c] / n[c].max(1.0) };
                cam[c] = v * m.wb[c];
            }
            for (o, k) in row[x * 3..x * 3 + 3].iter_mut().zip(&m.cam_to_srgb) {
                *o = k[0] * cam[0] + k[1] * cam[1] + k[2] * cam[2];
            }
        }
    });
    Linear { width: w, height: h, rgb }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cfa;

    #[test]
    fn a_flat_grey_frame_stays_flat_grey() {
        for cfa in [
            Cfa::Bayer([0, 1, 1, 2]),
            Cfa::XTrans([
                [1, 1, 0, 1, 1, 2],
                [1, 1, 2, 1, 1, 0],
                [2, 0, 1, 0, 2, 1],
                [1, 1, 2, 1, 1, 0],
                [1, 1, 0, 1, 1, 2],
                [0, 2, 1, 2, 0, 1],
            ]),
        ] {
            let wb = [2.0, 1.0, 1.5];
            let data = (0..32 * 32).map(|i| 0.3 / wb[cfa.at(i % 32, i / 32)]).collect();
            let m = Mosaic {
                width: 32,
                height: 32,
                data,
                cfa,
                wb,
                cam_to_srgb: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
                iso: None,
                camera: "test".into(),
            };
            let out = develop_plain(&m);
            assert!(out.rgb.iter().all(|v| (v - 0.3).abs() < 1e-5));
        }
    }
}

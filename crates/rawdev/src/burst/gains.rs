//! Does this burst gain at all? The last line, for whatever is wrong with a burst and shows in
//! no frame by itself: hide a frame, merge the others, develop that and the reference alone, and
//! see which of the two comes closer to what the hidden frame recorded.
//!
//! The hidden frame's own noise is in both comparisons and cancels. A few places stand for the
//! whole picture: that costs about as much as a develop of 1.3 megapixels, twice.

use super::{align, merge_unless, Burst, Lab, Lined};
use crate::demosaic::Planes;
use crate::{denoise, finish, Mosaic, Options, Stop};
use rayon::prelude::*;

/// Side of a place in photosites, a multiple of both filter patterns.
const SIDE: usize = 576;
/// The colour pattern repeats after 2 or after 6; whole blocks of this many keep its phase.
const STEP: usize = 12;
/// Neighbours are off together, so the places are judged by blocks of this side.
const BLOCK: usize = 48;

/// Whether the burst, developed with `options`, is clearly better than its reference alone. True as well
/// where that can not be told.
pub(crate) fn gains(b: &Burst, options: &Options, stop: Stop) -> Result<bool, String> {
    // A frame less sharp than the reference would speak for whatever is blurred.
    let fit = |l: &Lined| l.sharp >= 0.9 && (0.7..1.5).contains(&l.gain);
    let fit: Vec<usize> = (0..b.lined.len()).filter(|i| fit(&b.lined[*i])).collect();
    let (w, h) = (b.rf.width, b.rf.height);
    let side = SIDE.min(w / STEP * STEP).min(h / STEP * STEP);
    if fit.is_empty() || b.lined.len() < 2 || side < 4 * BLOCK {
        return Ok(true);
    }
    let mut places: Vec<(usize, usize)> = [(1, 1), (3, 1), (1, 3), (3, 3)]
        .map(|(i, j)| [(w, i), (h, j)].map(|(n, i)| (n * i / 4).saturating_sub(side / 2).min(n - side) / STEP * STEP))
        .map(|[x, y]| (x, y))
        .to_vec();
    places.dedup();
    let mut worse: Vec<f32> = Vec::new();
    for (k, (x, y)) in places.iter().copied().enumerate() {
        // Another frame at every place, from all of the burst. Light that changes slowly makes the
        // frame next to the reference look like it and like no other.
        let hidden = fit[(2 * k + 1) * fit.len() / (2 * places.len())];
        let back = b.lined[hidden].flow.turned();
        let middle = |v: usize| (v + side / 2) as f32 / 2.0;
        let mut frames = vec![cut(b.rf, x, y, side)];
        for (_, l) in b.lined.iter().enumerate().filter(|(i, _)| *i != hidden) {
            // The same part of the scene, as far as the frame has it.
            let d = l.flow.at(middle(x), middle(y));
            let to = |v: usize, d: f32, n: usize| {
                let v = v as isize + (2.0 * d / STEP as f32).round() as isize * STEP as isize;
                v.clamp(0, (n - side) as isize) as usize / STEP * STEP
            };
            frames.push(cut(l.m, to(x, d[0], w), to(y, d[1], h), side));
        }
        // A place is too small to measure the noise by.
        let mut lab = Lab { noise: Some(b.noise), ..Lab::default() };
        let merged = merge_unless(&frames, Some(0), &b.tuning, &mut lab, stop)?;
        let develop = |m: &Mosaic, map| finish(&mut m.clone(), Some(denoise::Noise { model: b.noise, map }), options, crate::MERGED, stop);
        let one = develop(&frames[0], None)?;
        let all = merged.full_colour(&develop(&merged.merged.mosaic, Some(&merged.merged.grain))?)?.planes;
        compare(b, &b.lined[hidden], &back, (x, y), &one, &all, &mut worse);
    }
    if worse.len() < 16 {
        return Ok(true);
    }
    // Something that moved can fill a few blocks with any value.
    let mut size: Vec<f32> = worse.iter().map(|v| v.abs()).collect();
    size.sort_by(f32::total_cmp);
    let most = 5.0 * size[size.len() / 2];
    let worse: Vec<f32> = worse.iter().map(|v| v.clamp(-most, most)).collect();
    let mean = worse.iter().sum::<f32>() / worse.len() as f32;
    let error = worse.iter().map(|v| (v - mean).powi(2)).sum::<f32>().sqrt() / worse.len() as f32;
    // In doubt the single frame: it has nothing in it that was not there.
    Ok(mean < -3.0 * error)
}

fn cut(m: &Mosaic, x: usize, y: usize, side: usize) -> Mosaic {
    let data = (y..y + side).flat_map(|r| m.data[r * m.width + x..][..side].iter().copied()).collect();
    Mosaic { width: side, height: side, data, camera: m.camera.clone(), ..*m }
}

/// Per block of the hidden frame `l`: how much further from its photosites `all` is than `one`,
/// squared, in units of its noise. Both are pictures of the place at `at` of the reference.
fn compare(b: &Burst, l: &Lined, back: &align::Flow, at: (usize, usize), one: &Planes, all: &Planes, worse: &mut Vec<f32>) {
    let (w, h, side) = (l.m.width, l.m.height, one.width);
    let shift = l.flow.at((at.0 + side / 2) as f32 / 2.0, (at.1 + side / 2) as f32 / 2.0).map(|v| (2.0 * v) as isize);
    let blocks = side / BLOCK;
    let block = |i: usize| -> Option<f32> {
        let from = |at: usize, d: isize, i: usize| at as isize + d + (i * BLOCK) as isize;
        let (x0, y0) = (from(at.0, shift[0], i % blocks), from(at.1, shift[1], i / blocks));
        if x0 < 0 || y0 < 0 || x0 as usize + BLOCK > w || y0 as usize + BLOCK > h {
            return None;
        }
        let (mut sum, mut n) = (0f32, 0f32);
        for y in y0 as usize..y0 as usize + BLOCK {
            let along = back.row((y as f32 - 0.5) / 2.0);
            for x in x0 as usize..x0 as usize + BLOCK {
                let [u, v] = along.at((x as f32 - 0.5) / 2.0);
                let (px, py) = (x as f32 + 2.0 * u - at.0 as f32, y as f32 + 2.0 * v - at.1 as f32);
                let inside = |v: f32| v >= 8.0 && v < (side - 9) as f32;
                let seen = l.m.data[y * w + x];
                if !(inside(px) && inside(py) && seen < 0.8) {
                    continue;
                }
                let c = l.m.cfa.at(x, y);
                let [one, all] = [one, all].map(|p| sample(&p.rgb[c], side, px, py) / b.rf.wb[c]);
                let seen = seen * l.gain;
                if one < 0.8 && all < 0.8 {
                    let v = l.noise.variance(c, 0.5 * (one + all)).max(1e-14);
                    sum += ((all - seen).powi(2) - (one - seen).powi(2)) / v;
                    n += 1.0;
                }
            }
        }
        (n > (BLOCK * BLOCK / 2) as f32 && sum.is_finite()).then(|| sum / n)
    };
    worse.par_extend((0..blocks * blocks).into_par_iter().filter_map(block));
}

/// Bicubic, well inside the picture.
fn sample(d: &[f32], w: usize, x: f32, y: f32) -> f32 {
    let (i, j) = (x as usize, y as usize);
    let (kx, ky) = (align::cubic(x - i as f32), align::cubic(y - j as f32));
    let row = |b: usize| -> f32 { d[(j + b - 1) * w + i - 1..][..4].iter().zip(&kx).map(|(v, k)| v * k).sum() };
    (0..4).map(|b| ky[b] * row(b)).sum()
}

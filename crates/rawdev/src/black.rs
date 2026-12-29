//! The black level a file states is a whole number, and the sensor's own is not: it was found up
//! to 1.3 counts off, a tenth to a half of all the light in a photo taken in the dark, and then
//! the whole of its shadows is green or grey. This reads the rest of it off the photo itself.
//!
//! Two things are known without a clean photo. Light is never negative, so the darkest places
//! bound the offset from above. And places next to each other are mostly lit alike, so a dark one
//! and a bright one should share their colour; an offset pulls the dark one towards grey, by an
//! amount that says how large it is.
//!
//! Haze and lens flare do the same, only in proportion to the light. So a photo with any light to
//! speak of is left alone: what is taken off is at most two counts of a 14-bit sensor, and only
//! where that is a good part of the photo's middle brightness.

use crate::Mosaic;
use rayon::prelude::*;

const TILE: usize = 48;
/// One step of a 14-bit sensor.
const COUNT: f32 = 1.0 / 15360.0;
const MOST: f32 = 2.0 * COUNT;

type Tiles = Vec<[f32; 3]>;

/// What is left of the black level in `m.data`, 0 where the photo does not show it clearly.
pub fn offset(m: &Mosaic) -> f32 {
    look(m).filter(|f| f.clear).map_or(0.0, |f| f.offset)
}

/// Take what each frame shows off it, and return that. Frames of one burst differ, by a whole
/// count at worst. Where most of them show an offset clearly, the rest are believed too.
pub fn settle(frames: &mut [Mosaic]) -> Vec<f32> {
    settle_seen(frames).1
}

/// [`settle`], with what was seen, for [`offsets`] of a part of the frames.
pub(crate) fn settle_seen(frames: &mut [Mosaic]) -> (Vec<Option<Found>>, Vec<f32>) {
    let seen: Vec<Option<Found>> = frames.iter().map(look).collect();
    let offsets = offsets(&seen);
    for (m, &offset) in frames.iter_mut().zip(&offsets).filter(|(_, o)| **o != 0.0) {
        // What clipped stays clipped.
        m.data.par_chunks_mut(1 << 14).for_each(|part| {
            for v in part {
                *v = if *v < 0.99 { *v - offset } else { *v };
            }
        });
    }
    (seen, offsets)
}

/// What [`settle`] takes off frames that look like this.
pub(crate) fn offsets(seen: &[Option<Found>]) -> Vec<f32> {
    let clear = seen.iter().flatten().filter(|f| f.clear).count();
    let most = 2 * clear > seen.len();
    seen.iter().map(|f| f.as_ref().filter(|f| f.clear || most).map_or(0.0, |f| f.offset)).collect()
}

#[derive(Clone, Copy)]
pub(crate) struct Found {
    offset: f32,
    clear: bool,
}

fn look(m: &Mosaic) -> Option<Found> {
    let (tw, th) = (m.width / TILE, m.height / TILE);
    if tw < 4 || th < 4 {
        return None;
    }
    let halves = tiles(m, tw, th);
    let mut green: Vec<f32> = halves[0].iter().map(|t| t[1]).filter(|v| v.is_finite()).collect();
    if green.len() < 200 {
        return None;
    }
    green.sort_by(f32::total_cmp);
    let middle = green[green.len() / 2];
    // Two counts are nothing to a photo brighter than this, and no reason to look further.
    if middle > 15.0 * MOST {
        return None;
    }
    let (low, low_error) = darkest(&halves);
    if low < -4.0 * low_error {
        let offset = low + 2.0 * low_error;
        // Far below nothing, something else is wrong with the file.
        return (offset > -1.5 * MOST).then(|| Found { offset: offset.max(-MOST), clear: offset < -0.2 * COUNT });
    }
    let (mix, error) = mixed(&halves, tw, th, middle)?;
    let (sure, offset) = (mix - 3.0 * error, (mix - 3.0 * error).min(low));
    // More than this is no black level: the shadows have a colour of their own.
    (mix < 1.5 * MOST && offset > 0.0 && offset < MOST).then_some(Found { offset, clear: sure > 0.15 * middle && offset > 0.2 * COUNT })
}

/// Mean of each colour per tile, from either half of the photosites: one half chooses, the other
/// is measured, so that noise can not choose itself. NaN where something clipped.
fn tiles(m: &Mosaic, tw: usize, th: usize) -> [Tiles; 2] {
    let period = if matches!(m.cfa, crate::Cfa::Bayer(_)) { 2 } else { 6 };
    // Where in a tile the photosites of each half and colour are, for every row of two
    // periods (a tile is a whole number of those): each sum is added up on its own, in the
    // order of its photosites.
    let places: Vec<[[Vec<u8>; 3]; 2]> = (0..2 * period)
        .map(|y| [0, 1].map(|half| [0, 1, 2].map(|c| (0..TILE).filter(|x| (x / period + y / period) % 2 == half && m.cfa.at(*x, y) == c).map(|x| x as u8).collect())))
        .collect();
    let rows: Vec<Vec<[[f32; 3]; 2]>> = (0..th)
        .into_par_iter()
        .map(|ty| {
            let mut sum = vec![[[(0f64, 0f64); 3]; 2]; tw];
            let mut bad = vec![false; tw];
            for y in ty * TILE..(ty + 1) * TILE {
                let places = &places[y % (2 * period)];
                let row = m.data[y * m.width..][..tw * TILE].chunks_exact(TILE);
                for ((v, sum), bad) in row.zip(&mut sum).zip(&mut bad) {
                    let v: &[f32; TILE] = v.try_into().unwrap();
                    for (sum, places) in sum.iter_mut().flatten().zip(places.iter().flatten()) {
                        let mut s = sum.0;
                        for x in places {
                            s += v[*x as usize % TILE] as f64;
                        }
                        *sum = (s, sum.1 + places.len() as f64);
                    }
                    *bad |= v.iter().fold(false, |bad, v| bad | !(*v < 0.9));
                }
            }
            sum.iter().zip(bad).map(|(s, bad)| s.map(|s| s.map(|(s, n)| if bad { f32::NAN } else { (s / n) as f32 }))).collect()
        })
        .collect();
    [0, 1].map(|k| rows.iter().flatten().map(|t| t[k]).collect())
}

/// Mean of the darkest hundredth of the tiles, in the colour where it is least, and its error.
fn darkest(halves: &[Tiles; 2]) -> (f32, f32) {
    let (mut low, mut error) = (f32::MAX, 0f32);
    for (choose, measure) in [(0, 1), (1, 0)] {
        for c in 0..3 {
            let mut v: Vec<(f32, f32)> = halves[choose].iter().zip(&halves[measure]).map(|(a, b)| (a[c], b[c])).filter(|v| v.0.is_finite() && v.1.is_finite()).collect();
            v.sort_by(|a, b| a.0.total_cmp(&b.0));
            v.truncate((v.len() / 100).max(8));
            let n = v.len() as f32;
            let mean = v.iter().map(|v| v.1).sum::<f32>() / n;
            let var = v.iter().map(|v| (v.1 - mean).powi(2)).sum::<f32>() / n;
            low = low.min(mean);
            error = error.max((var / n).sqrt());
        }
    }
    (low, error)
}

/// The offset at which near tiles of unlike brightness have the same colour, and its error.
///
/// For tiles i and j, (Rᵢ − o)(Gⱼ − o) = (Rⱼ − o)(Gᵢ − o), which is linear in o. Summed over
/// each part of the photo; the middle of the parts is the answer, so that a coloured shadow here
/// and there does not count.
fn mixed(halves: &[Tiles; 2], tw: usize, th: usize, middle: f32) -> Option<(f32, f32)> {
    const PART: usize = 8;
    const APART: [(usize, isize); 10] = [(0, 1), (1, 0), (1, 1), (1, -1), (0, 2), (2, 0), (2, 2), (2, -2), (0, 3), (3, 0)];
    let pw = tw.div_ceil(PART);
    let mut parts = vec![[0f64; 3]; pw * th.div_ceil(PART) * 2];
    for (choose, measure) in [(&halves[0], &halves[1]), (&halves[1], &halves[0])] {
        for y in 0..th {
            for x in 0..tw {
                for (dy, dx) in APART {
                    let Some(xx) = x.checked_add_signed(dx).filter(|xx| *xx < tw && y + dy < th) else { continue };
                    let (i, j) = (y * tw + x, (y + dy) * tw + xx);
                    let (a, b, p, q) = (choose[i], choose[j], measure[i], measure[j]);
                    if !(a[1] + b[1]).is_finite() {
                        continue;
                    }
                    let most = |v: [f32; 3]| v.iter().fold(0f32, |m, v| m.max(v.abs()));
                    let level = most(a).max(most(b)).max(1e-12);
                    for (s, c) in [0, 2].into_iter().enumerate() {
                        let unlike = |a: [f32; 3], b: [f32; 3]| a[c] + b[1] - b[c] - a[1];
                        let by = unlike(a, b);
                        if by.abs() < 0.15 * level {
                            continue;
                        }
                        let w = (by / (level * level * (1.0 + level / middle.max(1e-12)))) as f64;
                        let part = &mut parts[2 * (y / PART * pw + x / PART) + s];
                        part[0] += w * (p[c] * q[1] - q[c] * p[1]) as f64;
                        part[1] += w * unlike(p, q) as f64;
                        part[2] += (w * by as f64).abs();
                    }
                }
            }
        }
    }
    let mut v: Vec<(f64, f64)> = parts.iter().filter(|p| p[2] > 0.0 && p[1] > 0.3 * p[2]).map(|p| (p[0] / p[1], p[1])).collect();
    if v.len() < 20 {
        return None;
    }
    let total: f64 = v.iter().map(|v| v.1).sum();
    let many = total * total / v.iter().map(|v| v.1 * v.1).sum::<f64>();
    let mix = weighted_middle(&mut v, total);
    v.iter_mut().for_each(|v| v.0 = (v.0 - mix).abs());
    let error = 1.48 * weighted_middle(&mut v, total) / many.sqrt();
    Some((mix as f32, error as f32))
}

fn weighted_middle(v: &mut [(f64, f64)], total: f64) -> f64 {
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut sum = 0.0;
    let at = v.iter().position(|v| {
        sum += v.1;
        sum >= total / 2.0
    });
    v[at.unwrap_or(v.len() - 1)].0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::CFAS;
use crate::Cfa;

    /// Coloured patches under a light that falls off, `light` counts in the middle, with noise.
    fn photo(cfa: Cfa, light: f32, black: f32) -> Mosaic {
        let (w, h) = (1536, 1200);
        let noise = |i: usize| {
            let mut z = (i as u64).wrapping_mul(0x9E3779B97F4A7C15);
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
            ((z ^ (z >> 31)) >> 40) as f32 / (1u64 << 24) as f32 - 0.5
        };
        let mut m = crate::testing::frame(w, h, cfa, |x, y| {
            let patch = (x as usize / 300 + 5 * (y as usize / 300)) as f32;
            let shade = light * COUNT * (1.0 + 0.95 * (x / 60.0).sin() * (y / 75.0).cos());
            [(1.0 + 0.4 * (patch * 1.7).sin()) * shade, shade, (0.7 + 0.3 * (patch * 2.3).cos()) * shade]
        });
        m.data.iter_mut().enumerate().for_each(|(i, v)| *v += (black + 8.0 * noise(i)) * COUNT);
        m
    }

    #[test]
    fn a_wrong_black_level_is_found_in_the_dark_and_only_there() {
        for cfa in CFAS {
            for black in [-1.2f32, 0.0, 1.0] {
                let found = offset(&photo(cfa, 6.0, black)) / COUNT;
                assert!((found - black).abs() < 0.5 && found.abs() < black.abs() + 0.3, "{cfa:?}: {black} read as {found}");
                assert_eq!(offset(&photo(cfa, 600.0, black)), 0.0);
            }
            // Three counts are not a black level that was rounded.
            assert_eq!(offset(&photo(cfa, 6.0, 4.0)), 0.0);
        }
    }

    #[test]
    fn each_frame_of_a_burst_gets_its_own() {
        let cfa = CFAS[0];
        let mut frames = [photo(cfa, 6.0, -1.0), photo(cfa, 6.0, -1.0), photo(cfa, 6.0, -0.3)];
        let first = frames[0].data[0];
        let found = settle(&mut frames);
        assert!(found[0] < -0.5 * COUNT && found[2] > found[0] / 2.0 && found[2] <= 0.1 * COUNT, "{found:?}");
        assert_eq!(frames[0].data[0], first - found[0]);
    }

    #[test]
    fn small_and_broken_photos_are_left_alone() {
        let mut m = photo(Cfa::Bayer([0, 1, 1, 2]), 6.0, 1.0);
        m.data.fill(f32::NAN);
        assert_eq!(offset(&m), 0.0);
        m.data.fill(0.0);
        assert_eq!(offset(&m), 0.0);
        assert!(settle(&mut []).is_empty());
    }
}

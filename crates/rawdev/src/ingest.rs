//! The sensor's readout as a [`Mosaic`](crate::Mosaic)'s samples: black subtracted, scaled
//! to the white level, and where it clipped. Here rather than with the decoder because these
//! are loops over every photosite, and this crate is optimized even in a dev build.

use crate::wide::wide;
use crate::{Linear, Mosaic};
use rayon::prelude::*;

/// Integer sensor values as the decoder unpacked them, and the rectangle of them to use.
pub struct Readout<'a> {
    pub samples: &'a [u16],
    /// Samples per readout row, masked borders and padding included.
    pub stride: usize,
    pub left: usize,
    pub top: usize,
    pub width: usize,
    pub height: usize,
    /// The black level over a repeating `black_rows` × `black_cols` tile whose first entry is
    /// the rectangle's top-left photosite.
    pub black: Vec<f32>,
    pub black_rows: usize,
    pub black_cols: usize,
    /// The file's stated white level, in readout values (black not subtracted).
    pub white: f32,
}

impl Readout<'_> {
    fn check(&self) -> Result<(), String> {
        let fits = self.width > 0
            && self.height > 0
            && self.left + self.width <= self.stride
            && (self.top + self.height).checked_mul(self.stride).is_some_and(|n| n <= self.samples.len());
        if !fits {
            return Err(format!("a {}x{} picture at {},{} does not fit the sensor readout", self.width, self.height, self.left, self.top));
        }
        if self.black.is_empty() || self.black.len() != self.black_rows * self.black_cols {
            return Err("the black level pattern is malformed".into());
        }
        if self.common_black() >= self.white {
            return Err(format!("white level {} is not above black {}", self.white, self.common_black()));
        }
        Ok(())
    }

    /// The black every photosite shares: what the white level is measured from, so that a
    /// per-channel black offset does not turn into a per-channel gain.
    fn common_black(&self) -> f32 {
        self.black.iter().copied().fold(f32::INFINITY, f32::min)
    }

    fn row(&self, y: usize) -> &[u16] {
        let at = (self.top + y) * self.stride + self.left;
        &self.samples[at..at + self.width]
    }

    /// Black-subtracted samples with 1.0 at the level the sensor clips at. Values below black
    /// stay negative: cutting them would lift the noise's mean in the shadows.
    pub fn normalize(&self) -> Result<Vec<f32>, String> {
        self.check()?;
        let scale = 1.0 / (self.clip_level() - self.common_black());
        // Each row of the black tile, laid out as wide as the picture: the loop below then
        // has no remainder to take per photosite, and the compiler makes vectors of it. The
        // arithmetic of a photosite is what it always was, so the values are too.
        let black: Vec<f32> =
            self.black.chunks(self.black_cols).flat_map(|tile| tile.iter().copied().cycle().take(self.width)).collect();
        let mut out = vec![0f32; self.width * self.height];
        out.par_chunks_mut(self.width).enumerate().for_each(|(y, dst)| {
            let black = &black[(y % self.black_rows) * self.width..][..self.width];
            for ((d, &s), b) in dst.iter_mut().zip(self.row(y)).zip(black) {
                *d = (s as f32 - b) * scale;
            }
        });
        Ok(out)
    }

    /// How many photosites of the rectangle hold each value. Counted in as many bands of rows
    /// as there are threads, and within a band into four tables in turn, so that a run of
    /// equal values does not wait for its own last count to be stored; whole numbers add up
    /// the same either way.
    fn counts(&self) -> Vec<u32> {
        const VALUES: usize = 65536;
        let band = self.height.div_ceil(rayon::current_num_threads().max(1)).max(1);
        let bands: Vec<usize> = (0..self.height).step_by(band).collect();
        bands
            .par_iter()
            .map(|&from| {
                let mut counts = vec![0u32; 4 * VALUES];
                let (a, rest) = counts.split_at_mut(VALUES);
                let (b, rest) = rest.split_at_mut(VALUES);
                let (c, d) = rest.split_at_mut(VALUES);
                for y in from..(from + band).min(self.height) {
                    let fours = self.row(y).chunks_exact(4);
                    for &s in fours.remainder() {
                        a[s as usize] += 1;
                    }
                    for s in fours {
                        a[s[0] as usize] += 1;
                        b[s[1] as usize] += 1;
                        c[s[2] as usize] += 1;
                        d[s[3] as usize] += 1;
                    }
                }
                (0..VALUES).map(|v| a[v] + b[v] + c[v] + d[v]).collect::<Vec<u32>>()
            })
            .reduce(
                || vec![0u32; VALUES],
                |mut sum, part| {
                    sum.iter_mut().zip(&part).for_each(|(s, p)| *s += p);
                    sum
                },
            )
    }

    /// The value the sensor clips at: the stated white level, or a lower one when the picture
    /// itself shows it — a wall of equal values with next to nothing above it. A bright
    /// picture that merely ends below white has no such wall and keeps the stated level, so
    /// its exposure is never rescaled by its content.
    fn clip_level(&self) -> f32 {
        let counts = self.counts();
        let n = (self.width * self.height) as u64;
        let range = self.white - self.common_black();
        // Hot photosites may sit above the wall.
        let mut above = 0u64;
        let mut top = 65535usize;
        while top > 0 && above + (counts[top] as u64) <= n / 100_000 {
            above += counts[top] as u64;
            top -= 1;
        }
        if top as f32 >= self.white - 0.005 * range || (top as f32) < self.white - 0.25 * range {
            return self.white;
        }
        let band = ((range / 256.0) as usize).max(1);
        let sum = |to: usize| -> u64 { counts[to.saturating_sub(band - 1)..=to].iter().map(|&c| c as u64).sum() };
        let wall = sum(top);
        let before = sum(top.saturating_sub(band));
        if wall * 1000 >= n && wall >= 8 * before.max(1) {
            top as f32
        } else {
            self.white
        }
    }
}

/// The frame at a sixth of its size, white-balanced and in linear sRGB like a developed one,
/// without a demosaic: each pixel is the mean of what its 6×6 photosites (a whole number of
/// either filter pattern) recorded of each colour. For matching a file with its camera's JPEG
/// ([`crate::colour::match_photo`]) at a small part of the cost of a develop.
pub fn reduced(m: &Mosaic) -> Result<Linear, String> {
    const CELL: usize = 6;
    m.check()?;
    let (w, h) = (m.width / CELL, m.height / CELL);
    let mut rgb = vec![0f32; w * h * 3];
    rgb.par_chunks_mut(w * 3).enumerate().for_each(|(cy, row)| {
        for (cx, px) in row.chunks_exact_mut(3).enumerate() {
            let (mut sum, mut n) = ([0f32; 3], [0f32; 3]);
            for y in cy * CELL..(cy + 1) * CELL {
                for x in cx * CELL..(cx + 1) * CELL {
                    let c = m.cfa.at(x, y);
                    sum[c] += m.data[y * m.width + x];
                    n[c] += 1.0;
                }
            }
            let cam = [0, 1, 2].map(|c| sum[c] / n[c].max(1.0) * m.wb[c]);
            for (v, r) in px.iter_mut().zip(&m.cam_to_srgb) {
                *v = r[0] * cam[0] + r[1] * cam[1] + r[2] * cam[2];
            }
        }
    });
    Ok(Linear { width: w, height: h, rgb })
}

/// One byte per flag (0 or 1) as one bit each, most significant first.
pub fn pack_bits(flags: &[u8]) -> Vec<u8> {
    flags.par_chunks(8).with_min_len(1 << 12).map(byte_of).collect()
}

/// Up to eight flags as one byte.
fn byte_of(flags: &[u8]) -> u8 {
    flags.iter().enumerate().fold(0, |b, (i, v)| b | (v & 1) << (7 - i))
}

/// The first `n` of [`pack_bits`]' flags; bits that are not there read as 0.
pub fn unpack_bits(bits: &[u8], n: usize) -> Vec<u8> {
    let mut flags = vec![0u8; n];
    flags.par_chunks_mut(8).with_min_len(1 << 12).zip(bits).for_each(|(flags, byte)| {
        if *byte != 0 {
            flags.iter_mut().enumerate().for_each(|(i, f)| *f = byte >> (7 - i) & 1);
        }
    });
    flags
}

/// Just under white: a compressed RAW lands a step below it.
const AT: f32 = 0.999;

/// Where the sensor clipped, one bit per pixel as [`pack_bits`] packs them, row-major: set when
/// any photosite within a pixel's 3×3 neighbourhood is at white, which is every pixel whose
/// colour a clipped photosite can have reached.
pub fn clip_bits(data: &[f32], width: usize, height: usize) -> Vec<u8> {
    let mut bits = vec![0u8; (width * height).div_ceil(8)];
    if bits.is_empty() {
        return bits;
    }
    // Eight rows are a whole number of bytes, whatever the width.
    bits.par_chunks_mut(width).enumerate().for_each_init(
        || [vec![0u8; width], vec![0u8; width], vec![0u8; width], vec![0u8; width.next_multiple_of(8)]],
        |[above, here, below, flags], (i, bits)| {
            let hot = |y: usize, to: &mut [u8]| y < height && hot_row(to, &data[y * width..][..width]);
            let first = 8 * i;
            let mut any = [first > 0 && hot(first - 1, above), hot(first, here), false];
            for y in first..(first + 8).min(height) {
                any[2] = hot(y + 1, below);
                if any != [false; 3] {
                    flags[..width].fill(0);
                    for (row, _) in [&*above, here, below].into_iter().zip(any).filter(|(_, any)| *any) {
                        spread(&mut flags[..width], row);
                    }
                    // Eight flags, 0 or 1 each, become a byte whose first bit is the first of them.
                    for (x, eight) in (0..).step_by(8).zip(flags.as_chunks::<8>().0) {
                        let byte = (u64::from_le_bytes(*eight).wrapping_mul(0x8040_2010_0804_0201) >> 56) as u8;
                        if byte != 0 {
                            let at = (y - first) * width + x;
                            bits[at / 8] |= byte >> (at % 8);
                            if let (Some(next), 1..) = (bits.get_mut(at / 8 + 1), at % 8) {
                                *next |= byte << (8 - at % 8);
                            }
                        }
                    }
                }
                std::mem::swap(above, here);
                std::mem::swap(here, below);
                any = [any[1], any[2], false];
            }
        },
    );
    bits
}

/// Which photosites of a row are at white (0 or 1), and whether any is.
#[inline(always)]
fn hot_row_all(to: &mut [u8], row: &[f32]) -> bool {
    let mut any = 0u8;
    for (to, v) in to.iter_mut().zip(row) {
        *to = (*v >= AT) as u8;
        any |= *to;
    }
    any != 0
}
wide!(fn hot_row(to: &mut [u8], row: &[f32]) -> bool = hot_row_all);

/// Adds the flags of a row to `to`, each there and one to either side.
fn spread(to: &mut [u8], row: &[u8]) {
    let w = to.len();
    to.iter_mut().zip(row).for_each(|(t, r)| *t |= r);
    to[1..].iter_mut().zip(row).for_each(|(t, r)| *t |= r);
    to[..w - 1].iter_mut().zip(&row[1..]).for_each(|(t, r)| *t |= r);
}

/// What [`clip_bits`] has to give, a byte (0 or 1) per pixel, worked out one by one.
#[cfg(test)]
fn clipped(data: &[f32], width: usize, height: usize) -> Vec<u8> {
    let hot: Vec<u8> = data.par_iter().map(|&v| (v >= AT) as u8).collect();
    let rows: Vec<Vec<u8>> = (0..height)
        .into_par_iter()
        .map(|y| {
            let mut any = vec![0u8; width];
            for yy in y.saturating_sub(1)..(y + 2).min(height) {
                for (a, h) in any.iter_mut().zip(&hot[yy * width..(yy + 1) * width]) {
                    *a |= h;
                }
            }
            (0..width).map(|x| any[x.saturating_sub(1)..(x + 2).min(width)].iter().fold(0, |a, b| a | b)).collect()
        })
        .collect();
    rows.concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn readout(samples: &[u16], stride: usize) -> Readout<'_> {
        Readout {
            samples,
            stride,
            left: 0,
            top: 0,
            width: stride,
            height: samples.len() / stride,
            black: vec![100.0],
            black_rows: 1,
            black_cols: 1,
            white: 1100.0,
        }
    }

    #[test]
    fn samples_are_cropped_black_subtracted_and_scaled_to_white() {
        let s: Vec<u16> = (0..6 * 5).map(|i| 100 + 10 * i as u16).collect();
        let r = Readout { left: 2, top: 1, width: 3, height: 2, black: vec![100.0, 110.0], black_cols: 2, ..readout(&s, 6) };
        // Row 1 starts at sample 6: 160 + 20 = 180 at x = 2.
        let got = r.normalize().unwrap();
        let want = [0.08, 0.08, 0.10, 0.14, 0.14, 0.16];
        assert!(got.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-6), "{got:?}");
    }

    /// The loops as they were written first, photosite by photosite: what `normalize` and
    /// `counts` must give to the bit, whatever the tile, the rectangle and the thread count.
    #[test]
    fn the_fast_loops_give_what_the_plain_ones_gave() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let (stride, rows) = (157usize, 203usize);
        let samples: Vec<u16> = (0..stride * rows).map(|_| if next() % 7 == 0 { 15000 } else { (next() % 16000) as u16 }).collect();
        for (black_rows, black_cols, left, top, width, height) in [(1, 1, 0, 0, 157, 203), (2, 2, 3, 5, 149, 190), (2, 2, 1, 0, 1, 1), (4, 6, 7, 2, 131, 201), (12, 12, 0, 1, 5, 130), (3, 1, 2, 2, 150, 67)] {
            let black: Vec<f32> = (0..black_rows * black_cols).map(|i| 500.0 + (i * 37 % 11) as f32 * 0.25).collect();
            let r = Readout { samples: &samples, stride, left, top, width, height, black, black_rows, black_cols, white: 16383.0 };
            let mut counts = vec![0u32; 65536];
            (0..height).flat_map(|y| r.row(y)).for_each(|&s| counts[s as usize] += 1);
            let scale = 1.0 / (r.clip_level() - r.common_black());
            let plain: Vec<u32> = (0..height)
                .flat_map(|y| (0..width).map(move |x| (x, y)))
                .map(|(x, y)| ((r.row(y)[x] as f32 - r.black[(y % black_rows) * black_cols + x % black_cols]) * scale).to_bits())
                .collect();
            for threads in [1, 3] {
                let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
                let (got, counted) = pool.install(|| (r.normalize().unwrap(), r.counts()));
                assert!(counted == counts, "{black_rows}x{black_cols} on {threads} threads: counts");
                assert!(got.iter().map(|v| v.to_bits()).eq(plain.iter().copied()), "{black_rows}x{black_cols} on {threads} threads: values");
            }
        }
    }

    #[test]
    fn values_below_black_stay_negative() {
        let got = readout(&[90, 100, 1100, 1200], 4).normalize().unwrap();
        assert!((got[0] + 0.01).abs() < 1e-6 && got[1] == 0.0 && got[2] == 1.0 && got[3] > 1.0);
    }

    #[test]
    fn a_wall_below_the_stated_white_is_where_the_sensor_clips() {
        let mut s: Vec<u16> = (0..100_000).map(|i| 100 + (i % 700) as u16).collect();
        s[..5000].fill(1000);
        assert_eq!(readout(&s, 1000).clip_level(), 1000.0);
        s[5000] = 1090; // one hot photosite above it
        assert_eq!(readout(&s, 1000).clip_level(), 1000.0);
    }

    #[test]
    fn a_picture_that_only_ends_below_white_keeps_the_stated_level() {
        let s: Vec<u16> = (0..100_000).map(|i| 100 + (i % 900) as u16).collect();
        assert_eq!(readout(&s, 1000).clip_level(), 1100.0);
        let mut clipped = s.clone();
        clipped[..5000].fill(1100);
        assert_eq!(readout(&clipped, 1000).clip_level(), 1100.0);
    }

    #[test]
    fn a_rectangle_outside_the_readout_is_refused() {
        let s = [0u16; 16];
        assert!(Readout { left: 1, ..readout(&s, 4) }.normalize().is_err());
        assert!(Readout { top: 1, ..readout(&s, 4) }.normalize().is_err());
        assert!(Readout { white: 50.0, ..readout(&s, 4) }.normalize().is_err());
        assert!(Readout { black: vec![], ..readout(&s, 4) }.normalize().is_err());
    }

    #[test]
    fn a_clipped_photosite_marks_its_neighbourhood() {
        let mut d = vec![0.5f32; 5 * 4];
        d[5 + 4] = 1.0; // x = 4, y = 1: at the right edge
        let flags = clipped(&d, 5, 4);
        let at = |x: usize, y: usize| flags[y * 5 + x];
        let marked: Vec<(usize, usize)> = (0..4).flat_map(|y| (0..5).map(move |x| (x, y))).filter(|&(x, y)| at(x, y) == 1).collect();
        assert_eq!(marked, [(3, 0), (4, 0), (3, 1), (4, 1), (3, 2), (4, 2)]);
    }

    /// The quick map against the plain one: sizes that are no whole bytes, one row or column,
    /// clipped photosites few and many, at every edge, and values that are no numbers.
    #[test]
    fn the_packed_clip_map_is_the_plain_ones() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed >> 16
        };
        for (w, h) in [(1, 1), (1, 40), (40, 1), (2, 9), (7, 8), (8, 7), (9, 17), (64, 16), (131, 90)] {
            for one_in in [1, 3, 50, 1000, u64::MAX] {
                let d: Vec<f32> = (0..w * h)
                    .map(|_| match next() {
                        n if n % one_in == 0 => 0.999,
                        n if n % 11 == 0 => f32::NAN,
                        n => (n % 998) as f32 / 1000.0,
                    })
                    .collect();
                assert_eq!(clip_bits(&d, w, h), pack_bits(&clipped(&d, w, h)), "{w}x{h}, one in {one_in}");
            }
        }
    }

    #[test]
    fn flags_survive_packing() {
        let flags = [1u8, 0, 0, 1, 1, 0, 1, 0, 0, 1, 1];
        let bits = pack_bits(&flags);
        assert_eq!(bits, [0b1001_1010, 0b0110_0000]);
        assert_eq!(unpack_bits(&bits, 11), flags);
        assert_eq!(unpack_bits(&bits, 20)[11..], [0; 9]);
    }

    #[test]
    fn a_reduced_flat_frame_has_the_developed_colour() {
        let x = [[1, 1, 0, 1, 1, 2], [1, 1, 2, 1, 1, 0], [2, 0, 1, 0, 2, 1], [1, 1, 2, 1, 1, 0], [1, 1, 0, 1, 1, 2], [0, 2, 1, 2, 0, 1]];
        for cfa in [crate::Cfa::Bayer([0, 1, 1, 2]), crate::Cfa::XTrans(x)] {
            let (width, height) = (64, 50);
            let wb = [2.0, 1.0, 1.6];
            // Grey 0.2 before white balance is undone, so grey after it is applied again.
            let data = (0..width * height).map(|i| 0.2 / wb[cfa.at(i % width, i / width)]).collect();
            let m = Mosaic { width, height, data, cfa, wb, cam_to_srgb: [[1.5, -0.4, -0.1], [-0.2, 1.4, -0.2], [0.0, -0.5, 1.5]], iso: None, camera: String::new() };
            let r = reduced(&m).unwrap();
            assert_eq!((r.width, r.height, r.rgb.len()), (10, 8, 240));
            assert!(r.rgb.iter().all(|v| (v - 0.2).abs() < 1e-5), "{:?}", &r.rgb[..3]);
        }
    }
}

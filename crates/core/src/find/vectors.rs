//! Every photo's picture vector in one block of memory, so a round of the search is one pass
//! over it.
//!
//! A vector is centred on the library's mean and scaled to length one, then kept as one byte
//! per number with a scale of its own: 512 numbers for 168,000 photos are 86 MB instead of 344.
//! Centring matters for the search, not for the size: a CLIP model puts all its pictures in
//! one narrow cone, and what tells two photos apart is where they lie around the middle of it.

use rayon::prelude::*;

/// Photos per unit of parallel work: long enough that handing it out costs nothing.
const CHUNK: usize = 2048;

/// The picture vectors of `len()` photos, addressed by row (0, 1, 2, …), not by photo id.
pub struct Vectors {
    mean: Vec<f32>,
    data: Vec<i8>,
    scale: Vec<f32>,
}

impl Vectors {
    /// An empty block. `mean` is the middle of the library's vectors (a sample's mean will do)
    /// and sets their length.
    pub fn new(mean: Vec<f32>, capacity: usize) -> Self {
        assert!(!mean.is_empty(), "a vector has at least one number");
        let data = Vec::with_capacity(capacity * mean.len());
        Vectors { mean, data, scale: Vec::with_capacity(capacity) }
    }

    /// The middle of `sample`, for [`Vectors::new`]: vectors of another length are left out.
    pub fn mean_of(length: usize, sample: impl Iterator<Item = Vec<f32>>) -> Vec<f32> {
        let mut sum = vec![0f64; length];
        let mut count = 0f64;
        for vector in sample.filter(|v| v.len() == length && v.iter().all(|x| x.is_finite())) {
            sum.iter_mut().zip(&vector).for_each(|(s, &x)| *s += x as f64);
            count += 1.0;
        }
        sum.into_iter().map(|s| (s / f64::max(count, 1.0)) as f32).collect()
    }

    /// Add the next row. `false`, adding nothing, when `vector` has another length, holds
    /// something that is no number or is all zero: such a photo is one without a vector.
    pub fn push(&mut self, vector: &[f32]) -> bool {
        if vector.len() != self.mean.len() || !vector.iter().all(|x| x.is_finite()) || vector.iter().all(|&x| x == 0.0) {
            return false;
        }
        let centred: Vec<f32> = vector.iter().zip(&self.mean).map(|(x, m)| x - m).collect();
        let length = centred.iter().map(|x| x * x).sum::<f32>().sqrt();
        let peak = centred.iter().fold(0f32, |a, x| a.max(x.abs()));
        if !(length > 1e-6 && peak > 0.0) {
            // Exactly the middle of the library, as its only photo is: like no other, but there.
            self.data.resize(self.data.len() + vector.len(), 0);
            self.scale.push(0.0);
            return true;
        }
        self.data.extend(centred.iter().map(|x| (x / peak * 127.0).round() as i8));
        self.scale.push(peak / 127.0 / length);
        true
    }

    pub fn len(&self) -> usize {
        self.scale.len()
    }

    pub fn is_empty(&self) -> bool {
        self.scale.is_empty()
    }

    fn row(&self, i: usize) -> &[i8] {
        let d = self.mean.len();
        &self.data[i * d..(i + 1) * d]
    }

    /// How alike two photos look: 1 for the same picture, 0 for two that have nothing to do
    /// with each other, below 0 for opposites.
    pub fn alike(&self, a: usize, b: usize) -> f32 {
        dot(self.row(a), self.row(b)) as f32 * self.scale[a] * self.scale[b]
    }

    /// For every photo, how alike it is to each of `to`, handed to `each` as
    /// `(row, likenesses)` with a value of its own to change: the one pass a round costs.
    pub fn for_each<T: Send>(&self, to: &[usize], values: &mut [T], each: impl Fn(usize, &[f32], &mut T) + Sync) {
        assert_eq!(values.len(), self.len());
        // The few photos compared against, in the width the products need, side by side.
        let wide: Vec<Vec<i16>> = to.iter().map(|&t| self.row(t).iter().map(|&x| x as i16).collect()).collect();
        values.par_chunks_mut(CHUNK).enumerate().for_each(|(c, values)| {
            #[cfg(target_arch = "x86_64")]
            if is_x86_feature_detected!("avx2") {
                // SAFETY: the line above checked that this processor has AVX2.
                return unsafe { self.chunk_avx2(c * CHUNK, to, &wide, values, &each) };
            }
            self.chunk(c * CHUNK, to, &wide, values, &each, dots)
        });
    }

    /// [`Vectors::chunk`] compiled for AVX2, `each` included.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn chunk_avx2<T>(&self, first: usize, to: &[usize], wide: &[Vec<i16>], values: &mut [T], each: &impl Fn(usize, &[f32], &mut T)) {
        self.chunk(first, to, wide, values, each, |row, with, sums| dots_avx2(row, with, sums))
    }

    #[inline(always)]
    fn chunk<T>(
        &self,
        first: usize,
        to: &[usize],
        wide: &[Vec<i16>],
        values: &mut [T],
        each: &impl Fn(usize, &[f32], &mut T),
        dots: impl Fn(&[i8], &[Vec<i16>], &mut [f32]),
    ) {
        let mut likeness = vec![0f32; to.len()];
        for (k, value) in values.iter_mut().enumerate() {
            let i = first + k;
            dots(self.row(i), wide, &mut likeness);
            for (l, &t) in likeness.iter_mut().zip(to) {
                *l *= self.scale[i] * self.scale[t];
            }
            each(i, &likeness, value);
        }
    }
}

/// The sums of the products of `row` with each of `with`.
fn dots(row: &[i8], with: &[Vec<i16>], sums: &mut [f32]) {
    for (sum, other) in sums.iter_mut().zip(with) {
        *sum = row.iter().zip(other).map(|(&x, &y)| x as i32 * y as i32).sum::<i32>() as f32;
    }
}

/// [`dots`] with AVX2, four photos to a pass so that `row` is read once for all of them.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn dots_avx2(row: &[i8], with: &[Vec<i16>], sums: &mut [f32]) {
    let mut fours = with.chunks_exact(4);
    let mut out = sums.chunks_exact_mut(4);
    for (w, sums) in (&mut fours).zip(&mut out) {
        sums.copy_from_slice(&dots_of(row, [&w[0], &w[1], &w[2], &w[3]]));
    }
    for (w, sum) in fours.remainder().iter().zip(out.into_remainder()) {
        *sum = dots_of(row, [w])[0];
    }
}

/// Exactly `N` at once, sixteen numbers at a time: with `N` fixed the running sums stay in
/// registers.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn dots_of<const N: usize>(row: &[i8], with: [&[i16]; N]) -> [f32; N] {
    use std::arch::x86_64::*;
    let blocks = row.len() / 16;
    // Bounds for every load below.
    assert!(with.iter().all(|w| w.len() == row.len()));
    let mut parts = [_mm256_setzero_si256(); N];
    for b in 0..blocks {
        // SAFETY: `16 * b + 16 <= row.len()`, which is every `with`'s length too.
        unsafe {
            let x = _mm256_cvtepi8_epi16(_mm_loadu_si128(row.as_ptr().add(16 * b).cast()));
            for n in 0..N {
                let y = _mm256_loadu_si256(with[n].as_ptr().add(16 * b).cast());
                parts[n] = _mm256_add_epi32(parts[n], _mm256_madd_epi16(x, y));
            }
        }
    }
    std::array::from_fn(|n| {
        let mut eight = [0i32; 8];
        // SAFETY: `eight` is 32 bytes.
        unsafe { _mm256_storeu_si256(eight.as_mut_ptr().cast(), parts[n]) };
        let rest: i32 = (16 * blocks..row.len()).map(|k| row[k] as i32 * with[n][k] as i32).sum();
        (eight.iter().sum::<i32>() + rest) as f32
    })
}

/// The sum of the products of two rows of bytes.
fn dot(a: &[i8], b: &[i8]) -> i32 {
    #[cfg(target_arch = "x86_64")]
    {
        #[target_feature(enable = "avx2")]
        fn wide(a: &[i8], b: &[i8]) -> i32 {
            plain_dot(a, b)
        }
        if is_x86_feature_detected!("avx2") {
            // SAFETY: the line above checked that this processor has AVX2.
            return unsafe { wide(a, b) };
        }
    }
    plain_dot(a, b)
}

#[inline(always)]
fn plain_dot(a: &[i8], b: &[i8]) -> i32 {
    a.iter().zip(b).map(|(&x, &y)| (x as i16 * y as i16) as i32).sum()
}

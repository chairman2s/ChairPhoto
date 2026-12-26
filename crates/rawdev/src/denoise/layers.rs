//! The few layers a small picture network needs, on the processor and without a library:
//! convolution, halving, doubling, and the activations between them.
//!
//! A map is stored pixel by pixel with its channels side by side, padded to a multiple of 16.
//! The inner loop holds 6 pixels × 16 channels in registers.

/// Channels computed together.
const LANE: usize = 16;
/// Pixels computed together.
const WIDE: usize = 6;

/// A picture of `c` channels, `stride` apart, row by row.
#[derive(Clone)]
pub(crate) struct Map {
    pub w: usize,
    pub h: usize,
    pub c: usize,
    pub stride: usize,
    pub d: Vec<f32>,
}

impl Map {
    pub(crate) fn new(w: usize, h: usize, c: usize) -> Map {
        let stride = c.next_multiple_of(LANE);
        Map { w, h, c, stride, d: vec![0.0; w * h * stride] }
    }

    #[inline]
    pub(crate) fn at(&mut self, x: usize, y: usize) -> &mut [f32] {
        let i = (y * self.w + x) * self.stride;
        &mut self.d[i..i + self.c]
    }

    /// Negative values times `slope`.
    pub(crate) fn leak(mut self, slope: f32) -> Map {
        self.d.iter_mut().for_each(|v| *v = if *v < 0.0 { *v * slope } else { *v });
        self
    }

    pub(crate) fn add(mut self, o: &Map) -> Map {
        self.d.iter_mut().zip(&o.d).for_each(|(a, b)| *a += b);
        self
    }

    /// The channels of `self`, then those of `o`.
    pub(crate) fn beside(&self, o: &Map) -> Map {
        let mut out = Map::new(self.w, self.h, self.c + o.c);
        let parts = self.d.chunks_exact(self.stride).zip(o.d.chunks_exact(o.stride));
        for (t, (a, b)) in out.d.chunks_exact_mut(out.stride).zip(parts) {
            t[..self.c].copy_from_slice(&a[..self.c]);
            t[self.c..self.c + o.c].copy_from_slice(&b[..o.c]);
        }
        out
    }

    /// The largest value of each 2×2 block, at half the size.
    /// Four channels become the four pixels of one: twice the size, a quarter of the channels.
    pub(crate) fn spread(&self) -> Map {
        let mut out = Map::new(2 * self.w, 2 * self.h, self.c / 4);
        for y in 0..out.h {
            for x in 0..out.w {
                let from = self.d[(y / 2 * self.w + x / 2) * self.stride..].iter().skip(y % 2 * 2 + x % 2).step_by(4);
                out.at(x, y).iter_mut().zip(from).for_each(|(o, v)| *o = *v);
            }
        }
        out
    }

    pub(crate) fn halve(&self) -> Map {
        let mut out = Map::new(self.w / 2, self.h / 2, self.c);
        let s = self.stride;
        for y in 0..out.h {
            let (a, b) = (&self.d[2 * y * self.w * s..], &self.d[(2 * y + 1) * self.w * s..]);
            for x in 0..out.w {
                let t = &mut out.d[(y * out.w + x) * s..][..s];
                let (a, b) = (&a[2 * x * s..][..2 * s], &b[2 * x * s..][..2 * s]);
                for i in 0..s {
                    t[i] = a[i].max(a[i + s]).max(b[i].max(b[i + s]));
                }
            }
        }
        out
    }
}

/// How a convolution steps over its input.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Step {
    /// `side`×`side`, same size out, zeros outside.
    Same,
    /// 2×2 blocks, half the size out.
    Halve,
    /// Each pixel becomes 2×2, by four sets of weights.
    Double,
}

pub(crate) struct Conv {
    side: usize,
    step: Step,
    c_in: usize,
    c_out: usize,
    /// Per 16 output channels: per tap and input channel, 16 weights.
    w: Vec<f32>,
    b: Vec<f32>,
}

impl Conv {
    /// Weights as PyTorch stores them: `Conv2d` is out·in·side·side, `ConvTranspose2d`
    /// ([`Step::Double`]) in·out·2·2.
    pub(crate) fn new(step: Step, side: usize, c_in: usize, c_out: usize, w: &[f32], b: &[f32]) -> Option<Conv> {
        let taps = side * side;
        if w.len() != taps * c_in * c_out || b.len() != c_out || w.iter().chain(b).any(|v| !v.is_finite()) {
            return None;
        }
        let blocks = c_out.div_ceil(LANE);
        let mut p = vec![0f32; blocks * taps * c_in * LANE];
        for o in 0..c_out {
            for i in 0..c_in {
                for t in 0..taps {
                    let from = if step == Step::Double { (i * c_out + o) * taps + t } else { (o * c_in + i) * taps + t };
                    // Doubling reads one set of weights per pass: its taps are outermost.
                    let block = if step == Step::Double { t * blocks + o / LANE } else { o / LANE };
                    let tap = if step == Step::Double { 0 } else { t };
                    let per = if step == Step::Double { 1 } else { taps };
                    p[(block * per * c_in + tap * c_in + i) * LANE + o % LANE] = w[from];
                }
            }
        }
        let mut b = b.to_vec();
        b.resize(blocks * LANE, 0.0);
        Some(Conv { side, step, c_in, c_out, w: p, b })
    }

    pub(crate) fn run(&self, x: &Map) -> Map {
        debug_assert_eq!(x.c, self.c_in);
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            // SAFETY: the processor was just asked for both.
            return unsafe { self.run_fma(x) };
        }
        self.body::<false>(x)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,fma")]
    unsafe fn run_fma(&self, x: &Map) -> Map {
        self.body::<true>(x)
    }

    #[inline(always)]
    fn body<const FMA: bool>(&self, x: &Map) -> Map {
        let s = x.stride;
        match self.step {
            Step::Same => {
                // A border of zeros, so that the inner loop has no edges to think of.
                let r = self.side / 2;
                let pw = x.w + 2 * r;
                let mut out = Map::new(x.w, x.h, self.c_out);
                let padded;
                let from: &[f32] = if r == 0 {
                    &x.d
                } else {
                    let mut p = vec![0f32; pw * (x.h + 2 * r) * s];
                    for (y, row) in x.d.chunks_exact(x.w * s).enumerate() {
                        let i = ((y + r) * pw + r) * s;
                        p[i..i + row.len()].copy_from_slice(row);
                    }
                    padded = p;
                    &padded
                };
                let taps: Vec<usize> =
                    (0..self.side).flat_map(|y| (0..self.side).map(move |x| (y * pw + x) * s)).collect();
                self.rows::<FMA>(&self.w, from, pw, s, 1, &taps, &mut out, 1, 0);
                out
            }
            Step::Halve => {
                let mut out = Map::new(x.w / 2, x.h / 2, self.c_out);
                let taps = [0, s, x.w * s, (x.w + 1) * s];
                self.rows::<FMA>(&self.w, &x.d, x.w * 2, s, 2, &taps, &mut out, 1, 0);
                out
            }
            Step::Double => {
                let mut out = Map::new(x.w * 2, x.h * 2, self.c_out);
                let per = self.w.len() / 4;
                for t in 0..4 {
                    self.rows::<FMA>(&self.w[t * per..(t + 1) * per], &x.d, x.w, s, 1, &[0], &mut out, 2, t);
                }
                out
            }
        }
    }

    /// Every output pixel (of one of `spread`² sub-grids): `taps` are offsets into `from`
    /// relative to the pixel's own place, `row` pixels per output row, `hop` pixels per column.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn rows<const FMA: bool>(
        &self,
        weights: &[f32],
        from: &[f32],
        row: usize,
        s: usize,
        hop: usize,
        taps: &[usize],
        out: &mut Map,
        spread: usize,
        sub: usize,
    ) {
        let (w, h) = (out.w / spread, out.h / spread);
        let blocks = self.c_out.div_ceil(LANE);
        let per = taps.len() * self.c_in * LANE;
        let (ow, os) = (out.w, out.stride);
        for y in 0..h {
            for block in 0..blocks {
                let wb = &weights[block * per..(block + 1) * per];
                let bias: &[f32; LANE] = self.b[block * LANE..][..LANE].try_into().expect("16 biases");
                let mut x = 0;
                while x < w {
                    let n = WIDE.min(w - x);
                    let base = (y * row + x * hop) * s;
                    let acc = if n == WIDE {
                        kernel::<FMA, WIDE>(wb, from, base, hop * s, taps, self.c_in, bias)
                    } else {
                        let mut acc = [[0f32; LANE]; WIDE];
                        for (i, a) in acc.iter_mut().enumerate().take(n) {
                            a.copy_from_slice(&kernel::<FMA, 1>(wb, from, base + i * hop * s, hop * s, taps, self.c_in, bias)[0]);
                        }
                        acc
                    };
                    for (i, a) in acc.iter().enumerate().take(n) {
                        let (px, py) = ((x + i) * spread + sub % 2, y * spread + sub / 2);
                        out.d[(py * ow + px) * os + block * LANE..][..LANE].copy_from_slice(a);
                    }
                    x += n;
                }
            }
        }
    }
}

/// `N` pixels, `gap` floats apart in the input, 16 channels each.
#[inline(always)]
fn kernel<const FMA: bool, const N: usize>(
    w: &[f32],
    from: &[f32],
    base: usize,
    gap: usize,
    taps: &[usize],
    c_in: usize,
    bias: &[f32; LANE],
) -> [[f32; LANE]; N] {
    #[cfg(target_arch = "x86_64")]
    if FMA {
        // SAFETY: only `Conv::run_fma` asks for FMA, after asking the processor.
        return unsafe { kernel_fma(w, from, base, gap, taps, c_in, bias) };
    }
    let mut acc = [*bias; N];
    for (t, tap) in taps.iter().enumerate() {
        let w = &w[t * c_in * LANE..(t + 1) * c_in * LANE];
        // One checked slice covers every read of this tap.
        let src = &from[base + tap..base + tap + (N - 1) * gap + c_in];
        for (i, w) in w.chunks_exact(LANE).enumerate() {
            let w: &[f32; LANE] = w.try_into().expect("16 weights");
            for (n, a) in acc.iter_mut().enumerate() {
                let v = src[n * gap + i];
                for l in 0..LANE {
                    a[l] = if FMA { v.mul_add(w[l], a[l]) } else { a[l] + v * w[l] };
                }
            }
        }
    }
    acc
}

/// [`kernel`] to the bit, but certain to keep its sums in registers: the compiler puts them
/// back into memory after every weight, which takes half as long again.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn kernel_fma<const N: usize>(
    w: &[f32],
    from: &[f32],
    base: usize,
    gap: usize,
    taps: &[usize],
    c_in: usize,
    bias: &[f32; LANE],
) -> [[f32; LANE]; N] {
    use std::arch::x86_64::{_mm256_broadcast_ss, _mm256_fmadd_ps, _mm256_loadu_ps, _mm256_storeu_ps};
    let mut acc = [[_mm256_loadu_ps(bias.as_ptr()), _mm256_loadu_ps(bias.as_ptr().add(8))]; N];
    for (t, tap) in taps.iter().enumerate() {
        // SAFETY: these two slices are checked here and cover every read below.
        let w = &w[t * c_in * LANE..(t + 1) * c_in * LANE];
        let src = &from[base + tap..base + tap + (N - 1) * gap + c_in];
        for i in 0..c_in {
            let (lo, hi) = (_mm256_loadu_ps(w.as_ptr().add(i * LANE)), _mm256_loadu_ps(w.as_ptr().add(i * LANE + 8)));
            for (n, a) in acc.iter_mut().enumerate() {
                let v = _mm256_broadcast_ss(src.get_unchecked(n * gap + i));
                *a = [_mm256_fmadd_ps(v, lo, a[0]), _mm256_fmadd_ps(v, hi, a[1])];
            }
        }
    }
    let mut out = [[0f32; LANE]; N];
    for (o, a) in out.iter_mut().zip(acc) {
        _mm256_storeu_ps(o.as_mut_ptr(), a[0]);
        _mm256_storeu_ps(o.as_mut_ptr().add(8), a[1]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same convolution written the slow, obvious way.
    fn plain(step: Step, side: usize, ci: usize, co: usize, w: &[f32], b: &[f32], x: &mut Map) -> Map {
        let mut out = match step {
            Step::Same => Map::new(x.w, x.h, co),
            Step::Halve => Map::new(x.w / 2, x.h / 2, co),
            Step::Double => Map::new(x.w * 2, x.h * 2, co),
        };
        for y in 0..out.h {
            for px in 0..out.w {
                for o in 0..co {
                    let mut sum = b[o];
                    for i in 0..ci {
                        for t in 0..side * side {
                            let (tx, ty) = (t % side, t / side);
                            let (sx, sy, k) = match step {
                                Step::Same => (
                                    (px + tx).wrapping_sub(side / 2),
                                    (y + ty).wrapping_sub(side / 2),
                                    w[((o * ci + i) * side + ty) * side + tx],
                                ),
                                Step::Halve => (px * 2 + tx, y * 2 + ty, w[(o * ci + i) * 4 + t]),
                                Step::Double if t == (y % 2) * 2 + px % 2 => (px / 2, y / 2, w[(i * co + o) * 4 + t]),
                                Step::Double => continue,
                            };
                            if sx < x.w && sy < x.h {
                                sum += k * x.at(sx, sy)[i];
                            }
                        }
                    }
                    out.at(px, y)[o] = sum;
                }
            }
        }
        out
    }

    #[test]
    fn fast_and_plain_convolutions_agree() {
        for (step, side) in [(Step::Same, 3), (Step::Same, 1), (Step::Halve, 2), (Step::Double, 2)] {
            for (ci, co) in [(5, 12), (16, 33), (33, 16)] {
                let r = crate::noise::tests::normals(side * side * ci * co + co + 14 * 10 * ci, 77);
                let (w, r) = r.split_at(side * side * ci * co);
                let (b, r) = r.split_at(co);
                let mut x = Map::new(14, 10, ci);
                (0..140).for_each(|i| x.at(i % 14, i / 14).copy_from_slice(&r[i * ci..(i + 1) * ci]));
                let conv = Conv::new(step, side, ci, co, w, b).unwrap();
                let (mut a, mut p) = (conv.run(&x), plain(step, side, ci, co, w, b, &mut x));
                assert_eq!((a.w, a.h, a.c), (p.w, p.h, p.c));
                for y in 0..a.h {
                    for px in 0..a.w {
                        for (u, v) in a.at(px, y).iter().zip(p.at(px, y).iter()) {
                            assert!((u - v).abs() < 1e-4, "{u} {v}");
                        }
                    }
                }
            }
        }
        assert!(Conv::new(Step::Same, 3, 4, 4, &[0.0; 3], &[0.0; 4]).is_none());
    }
}
#[cfg(test)]
mod speed {
    #[test]
    #[ignore]
    fn conv_speed() {
        use super::*;
        for c in [32, 64, 128] {
            let n = 4096 / c;
            let r = vec![0.01f32; 9 * c * c + c];
            let k = Conv::new(Step::Same, 3, c, c, &r[..9 * c * c], &r[9 * c * c..]).unwrap();
            let x = Map::new(n, n, c);
            let t = std::time::Instant::now();
            for _ in 0..20 {
                std::hint::black_box(k.run(&x));
            }
            println!("{c}: {:.1} GMAC/s", 20.0 * (n * n * 9 * c * c) as f64 / 1e9 / t.elapsed().as_secs_f64());
        }
    }
}

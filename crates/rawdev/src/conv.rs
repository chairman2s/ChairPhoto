//! The one inner loop the small demosaic nets need: many input rows, eight output rows at a
//! time, vectorised along the row. Every path does the same fused multiply-adds in the same
//! order, so the answer does not depend on the machine or on how the work was split.

use std::ops::Range;

/// Rows are read and written in whole blocks of this many samples; give every row this much
/// slack past its end.
pub(crate) const BLOCK: usize = 16;

/// Weights of one layer: `inputs` rows in, `outputs` rows out, grouped by eight outputs.
#[derive(Clone, Debug, Default)]
pub(crate) struct Weights {
    pub inputs: usize,
    pub outputs: usize,
    /// `[group][input][8]`, padded with zeros.
    w: Vec<[f32; 8]>,
    bias: Vec<[f32; 8]>,
}

impl Weights {
    /// From `[output][input]` order.
    pub fn new(inputs: usize, outputs: usize, w: &[f32], bias: Option<&[f32]>) -> Self {
        assert_eq!(w.len(), inputs * outputs);
        let groups = outputs.div_ceil(8);
        let mut out = vec![[0f32; 8]; groups * inputs];
        let mut b = vec![[0f32; 8]; groups];
        for o in 0..outputs {
            for i in 0..inputs {
                out[o / 8 * inputs + i][o % 8] = w[o * inputs + i];
            }
            if let Some(bias) = bias {
                b[o / 8][o % 8] = bias[o];
            }
        }
        Weights { inputs, outputs, w: out, bias: b }
    }

    #[cfg(feature = "gpu")]
    pub fn weight(&self, output: usize, input: usize) -> f32 {
        self.w[output / 8 * self.inputs + input][output % 8]
    }

    #[cfg(feature = "gpu")]
    pub fn bias(&self, output: usize) -> f32 {
        self.bias[output / 8][output % 8]
    }
}

/// One layer applied to one row, checked once and then run in as many pieces as suits the
/// cache: `out[o] = bias[o] + sum_i w[o][i] * rows[i]`. With `cut` the negative part goes;
/// with `keep`, `keep[o]` is then added (the nets' residual step).
pub(crate) struct Pass<'a> {
    weights: &'a Weights,
    rows: &'a [&'a [f32]],
    cut: bool,
    keep: Option<&'a [&'a [f32]]>,
    /// Samples to write per row, in whole blocks.
    full: usize,
}

impl<'a> Pass<'a> {
    pub fn new(weights: &'a Weights, rows: &'a [&'a [f32]], len: usize, cut: bool, keep: Option<&'a [&'a [f32]]>) -> Self {
        let full = len.div_ceil(BLOCK) * BLOCK;
        assert_eq!(rows.len(), weights.inputs);
        assert!(rows.iter().all(|r| r.len() >= full));
        assert!(keep.is_none_or(|k| k.len() >= weights.outputs && k.iter().all(|r| r.len() >= full)));
        Pass { weights, rows, cut, keep, full }
    }

    /// The whole row. `out` holds the outputs `stride` apart, their number rounded up to 8.
    pub fn run(&self, out: &mut [f32], stride: usize) {
        self.piece(0..self.full, out, stride);
    }

    /// Samples `x` of the row, both ends on a block or past the end of the row.
    pub fn piece(&self, x: Range<usize>, out: &mut [f32], stride: usize) {
        let k = self.weights;
        let x = x.start.min(self.full)..x.end.min(self.full);
        let groups = k.outputs.div_ceil(8);
        assert!(x.start % BLOCK == 0 && x.end % BLOCK == 0 && stride >= self.full);
        assert!(out.len() >= stride * (groups * 8 - 1) + self.full);
        let mut g = 0;
        #[cfg(target_arch = "x86_64")]
        if is_x86_feature_detected!("avx512f") {
            // Two groups at once: enough sums in flight to keep both multipliers busy.
            while g + 2 <= groups {
                let (w0, w1) = k.w[g * k.inputs..(g + 2) * k.inputs].split_at(k.inputs);
                let keep = self.keep.map(|r| &r[g * 8..]);
                // SAFETY: the feature is present; `new` and the lines above checked the lengths.
                unsafe {
                    let out = &mut out[g * 8 * stride..];
                    x86::pair512(w0, w1, [&k.bias[g], &k.bias[g + 1]], self.rows, x.clone(), self.cut, keep, out, stride)
                };
                g += 2;
            }
        }
        for g in g..groups {
            let w = &k.w[g * k.inputs..(g + 1) * k.inputs];
            let o = &mut out[g * 8 * stride..];
            let keep = self.keep.map(|r| &r[g * 8..]);
            #[cfg(target_arch = "x86_64")]
            {
                if is_x86_feature_detected!("avx512f") {
                    // SAFETY: as above.
                    unsafe { x86::group512(w, &k.bias[g], self.rows, x.clone(), self.cut, keep, o, stride) };
                    continue;
                }
                if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
                    // SAFETY: as above.
                    unsafe { x86::group256(w, &k.bias[g], self.rows, x.clone(), self.cut, keep, o, stride) };
                    continue;
                }
            }
            plain(w, &k.bias[g], self.rows, x.clone(), self.cut, keep, o, stride);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn plain(w: &[[f32; 8]], bias: &[f32; 8], rows: &[&[f32]], span: Range<usize>, cut: bool, keep: Option<&[&[f32]]>, out: &mut [f32], stride: usize) {
    const L: usize = 8;
    for x in span.step_by(L) {
        let mut acc = [[0f32; L]; 8];
        for (a, b) in acc.iter_mut().zip(bias) {
            *a = [*b; L];
        }
        for (k, r) in w.iter().zip(rows) {
            let v: &[f32; L] = r[x..x + L].try_into().unwrap();
            for (a, k) in acc.iter_mut().zip(k) {
                for l in 0..L {
                    a[l] = k.mul_add(v[l], a[l]);
                }
            }
        }
        for (o, a) in acc.iter_mut().enumerate() {
            if cut {
                a.iter_mut().for_each(|v| *v = if *v > 0.0 { *v } else { 0.0 });
            }
            if let Some(r) = keep.and_then(|k| k.get(o)) {
                (0..L).for_each(|l| a[l] += r[x + l]);
            }
            out[o * stride + x..o * stride + x + L].copy_from_slice(a);
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::*;
    use std::ops::Range;

    macro_rules! group {
        ($name:ident, $feature:literal, $l:literal, $set:ident, $zero:ident, $load:ident, $fma:ident, $max:ident, $add:ident, $store:ident) => {
            /// # Safety
            /// The CPU has the feature; every row holds `span.end` samples, `span` lies on
            /// whole blocks and `out` holds eight rows `stride >= span.end` apart.
            #[target_feature(enable = $feature)]
            #[allow(clippy::too_many_arguments)]
            pub(super) unsafe fn $name(
                w: &[[f32; 8]],
                bias: &[f32; 8],
                rows: &[&[f32]],
                span: Range<usize>,
                cut: bool,
                keep: Option<&[&[f32]]>,
                out: &mut [f32],
                stride: usize,
            ) {
                let mut x = span.start;
                while x < span.end {
                    let mut a: [_; 8] = [
                        $set(bias[0]), $set(bias[1]), $set(bias[2]), $set(bias[3]),
                        $set(bias[4]), $set(bias[5]), $set(bias[6]), $set(bias[7]),
                    ];
                    for (k, r) in w.iter().zip(rows) {
                        let v = unsafe { $load(r.as_ptr().add(x)) };
                        a[0] = $fma($set(k[0]), v, a[0]);
                        a[1] = $fma($set(k[1]), v, a[1]);
                        a[2] = $fma($set(k[2]), v, a[2]);
                        a[3] = $fma($set(k[3]), v, a[3]);
                        a[4] = $fma($set(k[4]), v, a[4]);
                        a[5] = $fma($set(k[5]), v, a[5]);
                        a[6] = $fma($set(k[6]), v, a[6]);
                        a[7] = $fma($set(k[7]), v, a[7]);
                    }
                    for (o, a) in a.into_iter().enumerate() {
                        let mut a = if cut { $max(a, $zero()) } else { a };
                        if let Some(r) = keep.and_then(|k| k.get(o)) {
                            a = $add(a, unsafe { $load(r.as_ptr().add(x)) });
                        }
                        unsafe { $store(out.as_mut_ptr().add(o * stride + x), a) };
                    }
                    x += $l;
                }
            }
        };
    }
    /// [`group512`] for sixteen outputs.
    ///
    /// # Safety
    /// As the others, with sixteen rows in `out`.
    #[target_feature(enable = "avx512f")]
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn pair512(
        w0: &[[f32; 8]],
        w1: &[[f32; 8]],
        bias: [&[f32; 8]; 2],
        rows: &[&[f32]],
        span: Range<usize>,
        cut: bool,
        keep: Option<&[&[f32]]>,
        out: &mut [f32],
        stride: usize,
    ) {
        let mut x = span.start;
        while x < span.end {
            let mut a = [_mm512_setzero_ps(); 16];
            for (i, a) in a.iter_mut().enumerate() {
                *a = _mm512_set1_ps(bias[i / 8][i % 8]);
            }
            macro_rules! step {
                ($k:ident, $v:ident, $at:literal, $($i:literal)*) => {
                    $(a[$at + $i] = _mm512_fmadd_ps(_mm512_set1_ps($k[$i]), $v, a[$at + $i]);)*
                };
            }
            for ((k0, k1), r) in w0.iter().zip(w1).zip(rows) {
                let v = unsafe { _mm512_loadu_ps(r.as_ptr().add(x)) };
                step!(k0, v, 0, 0 1 2 3 4 5 6 7);
                step!(k1, v, 8, 0 1 2 3 4 5 6 7);
            }
            for (o, mut a) in a.into_iter().enumerate() {
                if cut {
                    a = _mm512_max_ps(a, _mm512_setzero_ps());
                }
                if let Some(r) = keep.and_then(|k| k.get(o)) {
                    a = _mm512_add_ps(a, unsafe { _mm512_loadu_ps(r.as_ptr().add(x)) });
                }
                unsafe { _mm512_storeu_ps(out.as_mut_ptr().add(o * stride + x), a) };
            }
            x += 16;
        }
    }
    group!(group256, "avx2,fma", 8, _mm256_set1_ps, _mm256_setzero_ps, _mm256_loadu_ps, _mm256_fmadd_ps, _mm256_max_ps, _mm256_add_ps, _mm256_storeu_ps);
    group!(group512, "avx512f", 16, _mm512_set1_ps, _mm512_setzero_ps, _mm512_loadu_ps, _mm512_fmadd_ps, _mm512_max_ps, _mm512_add_ps, _mm512_storeu_ps);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_path_gives_the_same_bits() {
        let (inputs, len) = (7, 40);
        let mut s = 1u32;
        let mut rnd = || {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            (s >> 8) as f32 / 8388608.0 - 1.0
        };
        let w: Vec<f32> = (0..inputs * 10).map(|_| rnd()).collect();
        let b: Vec<f32> = (0..10).map(|_| rnd()).collect();
        let data: Vec<Vec<f32>> = (0..inputs + 10).map(|_| (0..64).map(|_| rnd()).collect()).collect();
        let rows: Vec<&[f32]> = data[..inputs].iter().map(|r| &r[..]).collect();
        let keep: Vec<&[f32]> = data[inputs..].iter().map(|r| &r[..]).collect();
        let k = Weights::new(inputs, 10, &w, Some(&b));
        let (mut got, mut want) = (vec![0f32; 16 * 48], vec![0f32; 16 * 48]);
        let pass = Pass::new(&k, &rows, len, true, Some(&keep));
        // In pieces, out of order: the same as in one go.
        pass.piece(32..64, &mut got, 48);
        pass.piece(0..32, &mut got, 48);
        let mut whole = vec![0f32; 16 * 48];
        pass.run(&mut whole, 48);
        assert_eq!(got, whole);
        for g in 0..2 {
            plain(&k.w[g * inputs..(g + 1) * inputs], &k.bias[g], &rows, 0..48, true, Some(&keep[g * 8..]), &mut want[g * 8 * 48..(g + 1) * 8 * 48], 48);
        }
        assert_eq!(got, want);
        #[cfg(target_arch = "x86_64")]
        if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
            let mut a = vec![0f32; 8 * 48];
            unsafe { x86::group256(&k.w[..inputs], &k.bias[0], &rows, 0..48, true, Some(&keep[..8]), &mut a, 48) };
            assert_eq!(a, want[..8 * 48]);
        }
        // And it is the sum it says it is.
        let direct: f32 = b[3] + (0..inputs).map(|i| w[3 * inputs + i] * data[i][5]).sum::<f32>();
        assert!((got[3 * 48 + 5] - (direct.max(0.0) + keep[3][5])).abs() < 1e-5);
    }
}

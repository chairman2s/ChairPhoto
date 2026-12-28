//! The groups of [`Band::body`] for processors with AVX2 and fused multiply-add, written out by
//! hand.
//!
//! It draws the same bits as the plain code does on such a processor: every sum that reaches the
//! picture is taken over the same numbers in the same order, with the product fused where the
//! plain code fuses it and not where it does not. What differs is only what cannot be seen in a
//! result: several independent sums run side by side (a sum is a chain in which each step waits
//! for the last, and a processor has room for eight to ten such chains at once), nothing is
//! worked out that is never read, and what is known to be the same number is worked out once.
//! `tests::the_same_bits_as_the_plain_code` holds the two together.

use super::{edge, take, Band, Task};
use std::arch::x86_64::*;

type M = __m256;

/// The most patches a row of the search window holds for the search by rows below.
const ACROSS: usize = 16;
/// Photosites of one phase of a window row, with room to read a register from any patch's start.
const LANES: usize = ACROSS + 8;

/// The order of `f32::total_cmp` as that of whole numbers.
#[inline(always)]
fn ordered(d: f32) -> i32 {
    let b = d.to_bits() as i32;
    b ^ (((b >> 31) as u32) >> 1) as i32
}

/// A distance and a place as one number: sorts by distance, then by place.
#[inline(always)]
fn key(d: f32, at: usize) -> i64 {
    (i64::from(ordered(d)) << 32) | at as i64
}

/// Sum of the eight lanes, paired as `dot` of the plain code pairs them.
#[inline]
#[target_feature(enable = "avx2,fma")]
unsafe fn sum8(t: M) -> f32 {
    let h = _mm256_hadd_ps(t, t);
    let h = _mm256_hadd_ps(h, h);
    _mm_cvtss_f32(_mm_add_ss(_mm256_castps256_ps128(h), _mm256_extractf128_ps(h, 1)))
}

/// [`sum8`] of four registers at once.
#[inline]
#[target_feature(enable = "avx2,fma")]
unsafe fn sum8x4(t: [M; 4]) -> __m128 {
    let h = _mm256_hadd_ps(_mm256_hadd_ps(t[0], t[1]), _mm256_hadd_ps(t[2], t[3]));
    _mm_add_ps(_mm256_castps256_ps128(h), _mm256_extractf128_ps(h, 1))
}

#[inline]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot16(a: &[f32; 16], b: &[f32; 16]) -> f32 {
    let t = _mm256_fmadd_ps(_mm256_loadu_ps(a.as_ptr()), _mm256_loadu_ps(b.as_ptr()), _mm256_setzero_ps());
    sum8(_mm256_fmadd_ps(_mm256_loadu_ps(a.as_ptr().add(8)), _mm256_loadu_ps(b.as_ptr().add(8)), t))
}

/// Mean of a group, each value summed in the group's order.
#[inline]
#[target_feature(enable = "avx2,fma")]
unsafe fn mean<const D: usize>(set: &[[f32; D]], n: f32) -> [f32; D] {
    let mut acc = [_mm256_setzero_ps(); 5];
    for p in set {
        for j in 0..D / 8 {
            acc[j] = _mm256_add_ps(acc[j], _mm256_loadu_ps(p.as_ptr().add(8 * j)));
        }
    }
    let mut m = [0f32; D];
    let n = _mm256_set1_ps(n);
    for j in 0..D / 8 {
        _mm256_storeu_ps(m.as_mut_ptr().add(8 * j), _mm256_div_ps(acc[j], n));
    }
    m
}

/// `to[i] = set[i] - centre`
#[inline]
#[target_feature(enable = "avx2,fma")]
unsafe fn apart<const D: usize>(set: &[[f32; D]], centre: &[f32; D], to: &mut [[f32; D]]) {
    for (p, d) in set.iter().zip(to) {
        for j in 0..D / 8 {
            let v = _mm256_sub_ps(_mm256_loadu_ps(p.as_ptr().add(8 * j)), _mm256_loadu_ps(centre.as_ptr().add(8 * j)));
            _mm256_storeu_ps(d.as_mut_ptr().add(8 * j), v);
        }
    }
}

/// `B` rows of `Σ d·dᵀ / n` from row `i0`, `A` registers of each from column `j0`: B·A sums at once.
#[inline]
#[target_feature(enable = "avx2,fma")]
unsafe fn square_part<const D: usize, const B: usize, const A: usize>(
    ds: &[[f32; D]],
    n: M,
    i0: usize,
    j0: usize,
    out: &mut [[f32; D]; D],
) {
    let mut acc = [[_mm256_setzero_ps(); A]; B];
    for d in ds {
        let d = d.as_ptr();
        for b in 0..B {
            let k = _mm256_broadcast_ss(&*d.add(i0 + b));
            for a in 0..A {
                acc[b][a] = _mm256_fmadd_ps(k, _mm256_loadu_ps(d.add(j0 + 8 * a)), acc[b][a]);
            }
        }
    }
    for b in 0..B {
        for a in 0..A {
            _mm256_storeu_ps(out[i0 + b].as_mut_ptr().add(j0 + 8 * a), _mm256_div_ps(acc[b][a], n));
        }
    }
}

/// `Σ d·dᵀ / n` over the differences of a group. The two halves of it are the same numbers
/// (`a·b` is `b·a`, and each sum takes them in the same order), so of every eight rows only the
/// registers from their own on are summed and the rest is copied over.
#[target_feature(enable = "avx2,fma")]
unsafe fn square<const N: usize, const D: usize>(ds: &[[f32; D]], out: &mut [[f32; D]; D]) {
    let n = _mm256_set1_ps(ds.len() as f32);
    for g in 0..D / 8 {
        let (from, to) = (8 * g, (8 * g + 8).min(N));
        match D / 8 - g {
            5 => (from..to).step_by(2).for_each(|i| square_part::<D, 2, 5>(ds, n, i, from, out)),
            4 => (from..to).step_by(2).for_each(|i| square_part::<D, 2, 4>(ds, n, i, from, out)),
            3 => (from..to).step_by(4).for_each(|i| square_part::<D, 4, 3>(ds, n, i, from, out)),
            2 => (from..to).step_by(4).for_each(|i| square_part::<D, 4, 2>(ds, n, i, from, out)),
            _ if to - from == 8 => square_part::<D, 8, 1>(ds, n, from, from, out),
            _ => (from..to).step_by(4).for_each(|i| square_part::<D, 4, 1>(ds, n, i, from, out)),
        }
    }
    for i in 8..N {
        for j in 0..i / 8 * 8 {
            out[i][j] = out[j][i];
        }
    }
}

/// `q = (p / its largest variance) · p`, four rows at a time.
#[target_feature(enable = "avx2,fma")]
unsafe fn twice(p: &[[f32; 16]; 16], q: &mut [[f32; 16]; 16]) {
    let size = (0..16).map(|i| p[i][i]).fold(1e-20f32, f32::max);
    let by = _mm256_set1_ps(size);
    let mut s = [[0f32; 16]; 16];
    for i in 0..16 {
        _mm256_storeu_ps(s[i].as_mut_ptr(), _mm256_div_ps(_mm256_loadu_ps(p[i].as_ptr()), by));
        _mm256_storeu_ps(s[i].as_mut_ptr().add(8), _mm256_div_ps(_mm256_loadu_ps(p[i].as_ptr().add(8)), by));
    }
    for i in (0..16).step_by(4) {
        let mut acc = [[_mm256_setzero_ps(); 2]; 4];
        for k in 0..16 {
            let (lo, hi) = (_mm256_loadu_ps(p[k].as_ptr()), _mm256_loadu_ps(p[k].as_ptr().add(8)));
            for b in 0..4 {
                let f = _mm256_broadcast_ss(&s[i + b][k]);
                acc[b][0] = _mm256_fmadd_ps(f, lo, acc[b][0]);
                acc[b][1] = _mm256_fmadd_ps(f, hi, acc[b][1]);
            }
        }
        for b in 0..4 {
            _mm256_storeu_ps(q[i + b].as_mut_ptr(), acc[b][0]);
            _mm256_storeu_ps(q[i + b].as_mut_ptr().add(8), acc[b][1]);
        }
    }
}

/// `Σ v[k]·m[k]`
#[inline]
#[target_feature(enable = "avx2,fma")]
unsafe fn through(m: &[[f32; 16]; 16], v: &[f32; 16]) -> [f32; 16] {
    let (mut lo, mut hi) = (_mm256_setzero_ps(), _mm256_setzero_ps());
    for k in 0..16 {
        let f = _mm256_broadcast_ss(&v[k]);
        lo = _mm256_fmadd_ps(f, _mm256_loadu_ps(m[k].as_ptr()), lo);
        hi = _mm256_fmadd_ps(f, _mm256_loadu_ps(m[k].as_ptr().add(8)), hi);
    }
    let mut to = [0f32; 16];
    _mm256_storeu_ps(to.as_mut_ptr(), lo);
    _mm256_storeu_ps(to.as_mut_ptr().add(8), hi);
    to
}

#[inline]
#[target_feature(enable = "avx2,fma")]
unsafe fn unit(v: &[f32; 16]) -> [f32; 16] {
    let size = _mm256_set1_ps(dot16(v, v).sqrt().max(1e-20));
    let mut to = [0f32; 16];
    _mm256_storeu_ps(to.as_mut_ptr(), _mm256_div_ps(_mm256_loadu_ps(v.as_ptr()), size));
    _mm256_storeu_ps(to.as_mut_ptr().add(8), _mm256_div_ps(_mm256_loadu_ps(v.as_ptr().add(8)), size));
    to
}

/// Is every variance in `c` below `edge`? As `below` of the plain code, but a column that has
/// had its turn is never read again, so a register of such columns is left alone.
#[target_feature(enable = "avx2,fma")]
unsafe fn below(c: &[[f32; 16]; 16], edge: f32) -> bool {
    let sign = _mm256_set1_ps(-0.0);
    let mut a = [[0f32; 16]; 16];
    for i in 0..16 {
        _mm256_storeu_ps(a[i].as_mut_ptr(), _mm256_xor_ps(_mm256_loadu_ps(c[i].as_ptr()), sign));
        _mm256_storeu_ps(a[i].as_mut_ptr().add(8), _mm256_xor_ps(_mm256_loadu_ps(c[i].as_ptr().add(8)), sign));
        a[i][i] += edge;
    }
    let mut f = [0f32; 16];
    for i in 0..16 {
        if !(a[i][i] > 0.0) {
            return false;
        }
        let by = _mm256_set1_ps(a[i][i]);
        let (lo, hi) = (_mm256_loadu_ps(a[i].as_ptr()), _mm256_loadu_ps(a[i].as_ptr().add(8)));
        // Lanes up to `i` are never read.
        _mm256_storeu_ps(f.as_mut_ptr(), _mm256_xor_ps(_mm256_div_ps(lo, by), sign));
        _mm256_storeu_ps(f.as_mut_ptr().add(8), _mm256_xor_ps(_mm256_div_ps(hi, by), sign));
        for r in i + 1..16 {
            let k = _mm256_broadcast_ss(&f[r]);
            let row = a[r].as_mut_ptr();
            if i < 7 {
                _mm256_storeu_ps(row, _mm256_fmadd_ps(k, lo, _mm256_loadu_ps(row)));
            }
            _mm256_storeu_ps(row.add(8), _mm256_fmadd_ps(k, hi, _mm256_loadu_ps(row.add(8))));
        }
    }
    true
}

/// The directions in which a group differs by more than noise, and how much of each to keep.
pub(super) struct Found {
    dirs: [[f32; 16]; 16],
    gain: [f32; 16],
    n: usize,
}

impl Found {
    pub(super) fn new() -> Self {
        Found { dirs: [[0.0; 16]; 16], gain: [0.0; 16], n: 0 }
    }

    fn kept(&self) -> f32 {
        self.gain[..self.n].iter().sum()
    }
}

/// `clip` of the plain code.
#[target_feature(enable = "avx2,fma")]
unsafe fn clip(c: &mut [[f32; 16]; 16], edge: f32, out: &mut Found) {
    out.n = 0;
    let mut q = [[0f32; 16]; 16];
    let mut p = [[0f32; 16]; 16];
    for _ in 0..16 {
        if below(c, edge) {
            break;
        }
        twice(c, &mut q);
        twice(&q, &mut p);
        let most = (0..16).fold(0, |a, i| if p[i][i] > p[a][a] { i } else { a });
        let mut dir = unit(&p[most]);
        for _ in 0..4 {
            dir = unit(&through(&p, &dir));
        }
        let l = dot16(&through(c, &dir), &dir);
        if !(l > edge) {
            break;
        }
        let (lo, hi) = (_mm256_loadu_ps(dir.as_ptr()), _mm256_loadu_ps(dir.as_ptr().add(8)));
        let mut f = [0f32; 16];
        _mm256_storeu_ps(f.as_mut_ptr(), _mm256_mul_ps(_mm256_set1_ps(-l), lo));
        _mm256_storeu_ps(f.as_mut_ptr().add(8), _mm256_mul_ps(_mm256_set1_ps(-l), hi));
        for i in 0..16 {
            let k = _mm256_broadcast_ss(&f[i]);
            let row = c[i].as_mut_ptr();
            _mm256_storeu_ps(row, _mm256_fmadd_ps(k, lo, _mm256_loadu_ps(row)));
            _mm256_storeu_ps(row.add(8), _mm256_fmadd_ps(k, hi, _mm256_loadu_ps(row.add(8))));
        }
        out.dirs[out.n] = dir;
        out.gain[out.n] = 1.0 - 1.0 / l;
        out.n += 1;
    }
}

/// Each patch becomes `to` plus what its difference `ds` has along the directions found.
#[target_feature(enable = "avx2,fma")]
unsafe fn keep(group: &mut [[f32; 16]], ds: &[[f32; 16]], to: &[f32; 16], found: &Found) {
    let (to_lo, to_hi) = (_mm256_loadu_ps(to.as_ptr()), _mm256_loadu_ps(to.as_ptr().add(8)));
    let mut part = [0f32; 16];
    for (p, d) in group.iter_mut().zip(ds) {
        let (lo, hi) = (_mm256_loadu_ps(d.as_ptr()), _mm256_loadu_ps(d.as_ptr().add(8)));
        // Four directions at a time; those past the last are old ones that nothing reads.
        for b in (0..found.n).step_by(4) {
            let mut t = [_mm256_setzero_ps(); 4];
            for k in 0..4 {
                let dir = found.dirs[b + k].as_ptr();
                t[k] = _mm256_fmadd_ps(lo, _mm256_loadu_ps(dir), t[k]);
                t[k] = _mm256_fmadd_ps(hi, _mm256_loadu_ps(dir.add(8)), t[k]);
            }
            _mm_storeu_ps(part.as_mut_ptr().add(b), _mm_mul_ps(_mm_loadu_ps(found.gain.as_ptr().add(b)), sum8x4(t)));
        }
        let (mut lo, mut hi) = (to_lo, to_hi);
        for k in 0..found.n {
            let (f, dir) = (_mm256_broadcast_ss(&part[k]), found.dirs[k].as_ptr());
            lo = _mm256_fmadd_ps(f, _mm256_loadu_ps(dir), lo);
            hi = _mm256_fmadd_ps(f, _mm256_loadu_ps(dir.add(8)), hi);
        }
        _mm256_storeu_ps(p.as_mut_ptr(), lo);
        _mm256_storeu_ps(p.as_mut_ptr().add(8), hi);
    }
}

/// All lanes set but one.
static BUT: [[u32; 8]; 8] = {
    let mut m = [[!0u32; 8]; 8];
    let mut i = 0;
    while i < 8 {
        m[i][i] = 0;
        i += 1;
    }
    m
};

/// Four turns of the Gauss–Jordan inversion in `wiener` of the plain code, those of the rows from
/// `8·J + L`. Every other row is read and written once for the four, not once for each: what a
/// row has in a turn's column is taken out of the register as soon as the turn before is in it.
#[inline]
#[target_feature(enable = "avx2,fma")]
unsafe fn four_turns<const N: usize, const D: usize, const J: usize, const L: usize>(c: &mut [[f32; D]; D]) {
    let first = 8 * J + L;
    // Each of the four rows as it was in its own turn.
    let mut rows = [[0f32; D]; 4];
    for t in 0..4 {
        let i = first + t;
        let k = _mm256_set1_ps(1.0 / c[i][i].max(1e-6));
        c[i][i] = 1.0;
        for j in 0..D / 8 {
            let v = _mm256_mul_ps(_mm256_loadu_ps(c[i].as_ptr().add(8 * j)), k);
            _mm256_storeu_ps(c[i].as_mut_ptr().add(8 * j), v);
            _mm256_storeu_ps(rows[t].as_mut_ptr().add(8 * j), v);
        }
        for r in (first..first + 4).filter(|r| *r != i) {
            let f = _mm256_set1_ps(-std::mem::replace(&mut c[r][i], 0.0));
            for j in 0..D / 8 {
                let line = c[r].as_mut_ptr().add(8 * j);
                _mm256_storeu_ps(line, _mm256_fmadd_ps(f, _mm256_loadu_ps(rows[t].as_ptr().add(8 * j)), _mm256_loadu_ps(line)));
            }
        }
    }
    let sign = _mm256_set1_ps(-0.0);
    for r in (0..N).filter(|r| !(first..first + 4).contains(r)) {
        let mut v = [_mm256_setzero_ps(); 5];
        for j in 0..D / 8 {
            v[j] = _mm256_loadu_ps(c[r].as_ptr().add(8 * j));
        }
        for t in 0..4 {
            let f = _mm256_xor_ps(_mm256_permutevar8x32_ps(v[J], _mm256_set1_epi32((L + t) as i32)), sign);
            v[J] = _mm256_and_ps(v[J], _mm256_loadu_ps(BUT[L + t].as_ptr().cast()));
            for j in 0..D / 8 {
                v[j] = _mm256_fmadd_ps(f, _mm256_loadu_ps(rows[t].as_ptr().add(8 * j)), v[j]);
            }
        }
        for j in 0..D / 8 {
            _mm256_storeu_ps(c[r].as_mut_ptr().add(8 * j), v[j]);
        }
    }
}

/// `C(C+1)⁻¹` in place of `c`, as `wiener` of the plain code; `N` is a multiple of four.
#[target_feature(enable = "avx2,fma")]
unsafe fn wiener<const N: usize, const D: usize>(c: &mut [[f32; D]; D]) {
    for i in 0..N {
        c[i][i] += 1.0;
    }
    macro_rules! turns {
        ($($j:literal $l:literal)*) => {$(
            if 8 * $j + $l < N {
                four_turns::<N, D, $j, $l>(c);
            }
        )*};
    }
    turns!(0 0 0 4 1 0 1 4 2 0 2 4 3 0 3 4 4 0 4 4);
    let sign = _mm256_set1_ps(-0.0);
    for i in 0..N {
        for j in 0..D / 8 {
            let row = c[i].as_mut_ptr().add(8 * j);
            _mm256_storeu_ps(row, _mm256_xor_ps(_mm256_loadu_ps(row), sign));
        }
        c[i][i] += 1.0;
    }
}

/// `centre` plus a filter's answer to the difference of one patch or of two.
#[inline]
#[target_feature(enable = "avx2,fma")]
unsafe fn filtered<const N: usize, const D: usize, const B: usize>(
    group: &mut [[f32; D]],
    ds: &[[f32; D]],
    centre: &[f32; D],
    filter: &[[f32; D]; D],
) {
    let mut acc = [[_mm256_setzero_ps(); 5]; B];
    for b in 0..B {
        for j in 0..D / 8 {
            acc[b][j] = _mm256_loadu_ps(centre.as_ptr().add(8 * j));
        }
    }
    for k in 0..N {
        let row = filter[k].as_ptr();
        let f: [M; B] = std::array::from_fn(|b| _mm256_broadcast_ss(&ds[b][k]));
        for j in 0..D / 8 {
            let v = _mm256_loadu_ps(row.add(8 * j));
            for b in 0..B {
                acc[b][j] = _mm256_fmadd_ps(f[b], v, acc[b][j]);
            }
        }
    }
    for b in 0..B {
        for j in 0..D / 8 {
            _mm256_storeu_ps(group[b].as_mut_ptr().add(8 * j), acc[b][j]);
        }
    }
}

/// A slice of patches of a size known only by its number.
#[inline(always)]
fn sized<const D: usize, const E: usize>(set: &mut [[f32; D]]) -> &mut [[f32; E]] {
    assert!(D == E);
    // SAFETY: the same type, as just checked.
    unsafe { std::slice::from_raw_parts_mut(set.as_mut_ptr().cast(), set.len()) }
}

/// What a band keeps between its groups.
struct Desk<const D: usize> {
    group: Vec<[f32; D]>,
    like: Vec<[f32; D]>,
    ds: Vec<[f32; D]>,
    matrix: Box<[[f32; D]; D]>,
    found: Found,
}

impl<const D: usize> Desk<D> {
    /// Clean the first `k` patches of the group; returns what the result is worth.
    #[target_feature(enable = "avx2,fma")]
    unsafe fn shrink<const N: usize>(&mut self, k: usize, task: Task, shared: f32) -> f32 {
        let n = k as f32;
        let (group, ds, c) = (&mut self.group[..k], &mut self.ds[..k], &mut *self.matrix);
        if task == Task::Again {
            let like = &self.like[..k];
            apart(like, &mean(like, n), ds);
            square::<N, D>(ds, c);
            wiener::<N, D>(c);
            let left = (0..N).map(|i| c[i][i]).sum::<f32>() + N as f32 / n;
            let centre = mean(group, n);
            apart(group, &centre, ds);
            let mut i = 0;
            while i + 2 <= k {
                filtered::<N, D, 2>(&mut group[i..], &ds[i..], &centre, c);
                i += 2;
            }
            if i < k {
                filtered::<N, D, 1>(&mut group[i..], &ds[i..], &centre, c);
            }
            return 1.0 / left.max(0.05);
        }
        let centre = if task == Task::First { mean(group, n) } else { [0.0; D] };
        apart(group, &centre, ds);
        square::<N, D>(ds, c);
        let wider = if task == Task::First { 1.0 } else { 1.6 * shared };
        let c16 = &mut sized::<D, 16>(std::slice::from_mut(c).as_flattened_mut())[..];
        let c16: &mut [[f32; 16]; 16] = c16.try_into().expect("16 rows");
        clip(c16, edge::<N>(n, wider), &mut self.found);
        let to = sized::<D, 16>(std::slice::from_mut(&mut { centre }))[0];
        keep(sized::<D, 16>(group), sized::<D, 16>(ds), &to, &self.found);
        if task == Task::First {
            1.0 / (self.found.kept() + N as f32 / n).max(0.05)
        } else {
            1.0
        }
    }
}

/// Squared distances of a reference patch to every patch of one row of the search window, which
/// `de` holds with every other photosite side by side: sixteen patches at once, each sum in the
/// order of the plain code.
#[inline]
#[target_feature(enable = "avx2,fma")]
unsafe fn distances<const P: usize, const D: usize>(here: &[f32; D], de: &[[[f32; LANES]; 2]]) -> [f32; ACROSS] {
    let (mut lo, mut hi) = (_mm256_setzero_ps(), _mm256_setzero_ps());
    for r in 0..P {
        for c in 0..P {
            let h = _mm256_broadcast_ss(&here[r * P + c]);
            let row = de[r][c % 2].as_ptr().add(c / 2);
            let (a, b) = (_mm256_sub_ps(_mm256_loadu_ps(row), h), _mm256_sub_ps(_mm256_loadu_ps(row.add(8)), h));
            lo = _mm256_add_ps(lo, _mm256_mul_ps(a, a));
            hi = _mm256_add_ps(hi, _mm256_mul_ps(b, b));
        }
    }
    let mut d = [0f32; ACROSS];
    _mm256_storeu_ps(d.as_mut_ptr(), lo);
    _mm256_storeu_ps(d.as_mut_ptr().add(8), hi);
    d
}

/// The photosites `from[0], from[2], …` and `from[1], from[3], …`, `lanes` of each (8 to 16).
#[inline]
#[target_feature(enable = "avx2,fma")]
unsafe fn every_other(from: *const f32, lanes: usize, to: &mut [[f32; LANES]; 2]) {
    for at in [0, lanes - 8] {
        let (a, b) = (_mm256_loadu_ps(from.add(2 * at)), _mm256_loadu_ps(from.add(2 * at + 8)));
        let even = _mm256_permute4x64_pd::<0b11011000>(_mm256_castps_pd(_mm256_shuffle_ps::<0b10001000>(a, b)));
        let odd = _mm256_permute4x64_pd::<0b11011000>(_mm256_castps_pd(_mm256_shuffle_ps::<0b11011101>(a, b)));
        _mm256_storeu_ps(to[0].as_mut_ptr().add(at), _mm256_castpd_ps(even));
        _mm256_storeu_ps(to[1].as_mut_ptr().add(at), _mm256_castpd_ps(odd));
    }
}

/// [`Band::body`] for the two sizes of patch in use.
#[target_feature(enable = "avx2,fma")]
pub(super) unsafe fn run<const P: usize, const N: usize, const D: usize>(band: &Band) -> (usize, Vec<f32>, Vec<f32>) {
    let Band { noisy, guide, task, g, by_row, keep: most, reach, rows, .. } = *band;
    let (w, h) = (g.width, g.height);
    let y0 = rows[0].saturating_sub(reach);
    let y1 = (rows[rows.len() - 1] + reach + P).min(h);
    let mut s = vec![0f32; (y1 - y0) * w];
    let mut n = vec![0f32; (y1 - y0) * w];
    let mut done = vec![0u8; (y1 - y0) * w];
    let mut desk = Desk::<D> {
        group: vec![[0.0; D]; most],
        like: vec![[0.0; D]; if task == Task::Again { most } else { 0 }],
        ds: vec![[0.0; D]; most],
        matrix: Box::new([[0.0; D]; D]),
        found: Found::new(),
    };
    // Every candidate of a group as distance and place, in the order of their places.
    let mut keys: Vec<i64> = Vec::with_capacity(by_row.len());
    let mut sorted: Vec<i64> = Vec::with_capacity(by_row.len());
    let mut found: Vec<u32> = Vec::with_capacity(most);
    // Where patches lie two photosites apart both ways: how far they reach, how many a row
    // holds, and how many photosites of each phase those take.
    let even = band.even.map(|m| (m, m + 1, m + 1 + (P - 1) / 2)).filter(|e| (8..=ACROSS).contains(&e.2));
    let mut de = vec![[[0f32; LANES]; 2]; even.map_or(0, |e| 2 * e.0 + P)];
    for (x, y) in band.order() {
        if !band.needs::<P>(&done, y0, x, y) {
            continue;
        }
        let here = take::<P, D>(guide, w, x, y);
        keys.clear();
        match even {
            Some((m, across, lanes)) if x >= m && x + m + 2 + 2 * ((P - 1) / 2) <= w => {
                // Rows of patches that lie inside the picture.
                let (from, to) = ((m.saturating_sub(y) + 1) / 2, across.min((h - P - y + m) / 2 + 1));
                let top = y + 2 * from - m;
                let measure = (to - from) * across > most;
                if measure {
                    for (i, row) in de[..2 * (to - from - 1) + P].iter_mut().enumerate() {
                        every_other(guide.as_ptr().add((top + i) * w + x - m), lanes, row);
                    }
                }
                for j in 0..to - from {
                    let d = if measure { distances::<P, D>(&here, &de[2 * j..]) } else { [0.0; ACROSS] };
                    let at = (top + 2 * j) * w + x - m;
                    keys.extend((0..across).map(|l| key(d[l], at + 2 * l)));
                }
            }
            _ => {
                for &(dx, dy) in by_row {
                    let (px, py) = (x as isize + dx, y as isize + dy);
                    if px >= 0 && py >= 0 && px as usize + P <= w && py as usize + P <= h {
                        keys.push(key(0.0, py as usize * w + px as usize));
                    }
                }
                if keys.len() > most {
                    for k in keys.iter_mut() {
                        let at = *k as u32 as usize;
                        let mut d = 0f32;
                        for r in 0..P {
                            let row = &guide[at + r * w..at + r * w + P];
                            for c in 0..P {
                                let e = row[c] - here[r * P + c];
                                d += e * e;
                            }
                        }
                        *k = key(d, at);
                    }
                }
            }
        }
        found.clear();
        if keys.len() > most {
            sorted.clear();
            sorted.extend_from_slice(&keys);
            let last = *sorted.select_nth_unstable(most - 1).1;
            found.extend(keys.iter().filter(|k| **k <= last).map(|k| *k as u32));
        } else {
            found.extend(keys.iter().map(|k| *k as u32));
        }
        let k = found.len();
        for (i, at) in found.iter().enumerate() {
            let (px, py) = (*at as usize % w, *at as usize / w);
            desk.group[i] = take::<P, D>(noisy, w, px, py);
            if task == Task::Again {
                desk.like[i] = take::<P, D>(guide, w, px, py);
            }
        }
        let trust = desk.shrink::<N>(k, task, g.shared);
        let by = _mm_set1_ps(trust);
        for (at, p) in found.iter().zip(&desk.group) {
            let at = *at as usize - y0 * w;
            for r in 0..P {
                let (to, p) = (at + r * w, &p[r * P..r * P + P]);
                let (s, n) = (&mut s[to..to + P], &mut n[to..to + P]);
                let mut c = 0;
                while c + 4 <= P {
                    let v = _mm_add_ps(_mm_loadu_ps(s.as_ptr().add(c)), _mm_mul_ps(by, _mm_loadu_ps(p.as_ptr().add(c))));
                    _mm_storeu_ps(s.as_mut_ptr().add(c), v);
                    _mm_storeu_ps(n.as_mut_ptr().add(c), _mm_add_ps(_mm_loadu_ps(n.as_ptr().add(c)), by));
                    c += 4;
                }
                while c < P {
                    s[c] += trust * p[c];
                    n[c] += trust;
                    c += 1;
                }
                done[to..to + P].iter_mut().for_each(|n| *n = n.saturating_add(1));
            }
        }
    }
    (y0, s, n)
}

#[cfg(test)]
mod tests {
    use super::super::{groups_by, Grid, Task};
    use crate::denoise::CELL;
    use crate::noise::tests::normals;

    /// Texture, flat areas, an area of one value (every distance in it is a tie) and an edge,
    /// under noise of deviation 1.
    fn picture(w: usize, h: usize, seed: u64, noise: f32) -> Vec<f32> {
        let n = normals(w * h, seed);
        let clean = |x: usize, y: usize| {
            let wave = 6.0 * (x as f32 * 0.9).sin() * (y as f32 * 0.7).sin();
            let edge = if x > w / 2 { 40.0 } else { 20.0 };
            edge + if y > h / 2 { wave } else { 0.0 } + [0.0, 3.0, 1.0, 5.0][y % 2 * 2 + x % 2]
        };
        let still = |x: usize, y: usize| x < w / 3 && y < h / 3;
        (0..w * h).map(|i| if still(i % w, i / w) { 7.0 } else { clean(i % w, i / w) + noise * n[i] }).collect()
    }

    #[test]
    fn the_same_bits_as_the_plain_code() {
        if !(std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")) {
            eprintln!("SKIPPED: the_same_bits_as_the_plain_code — no AVX2 with fused multiply-add");
            return;
        }
        let sizes = [(4, 4), (6, 6), (7, 5), (9, 31), (31, 9), (26, 26), (64, 47), (151, 97)];
        for steps in [[(2, 0), (0, 2)], [(3, 3), (3, -3)]] {
            for (i, (w, h)) in sizes.into_iter().enumerate() {
                let (noisy, guide) = (picture(w, h, 3 + i as u64, 1.0), picture(w, h, 3 + i as u64, 0.2));
                let cells = w.div_ceil(CELL) * h.div_ceil(CELL);
                // Every amount of noise seen, with and without a network to help.
                let grids = [
                    (Vec::new(), Vec::new()),
                    ((0..cells).map(|c| (c * 5 % 7) as f32 * 0.7).collect(), Vec::new()),
                    ((0..cells).map(|c| 1.0 + (c % 5) as f32).collect(), (0..cells).map(|c| (c % 3) as f32 / 2.0).collect()),
                ];
                for (seen, network) in grids {
                    let g = Grid { width: w, height: h, steps, shared: 1.3, seen, network, stop: &|| false };
                    let lost: Vec<f32> = noisy.iter().zip(&guide).map(|(n, e)| n - e).collect();
                    let run = |plain: bool| {
                        [
                            groups_by::<4, 16, 16>(&noisy, &noisy, Task::First, &g, 48, 11, 3, plain),
                            groups_by::<6, 36, 40>(&noisy, &guide, Task::Again, &g, 72, 13, 4, plain),
                            groups_by::<4, 16, 16>(&lost, &guide, Task::Residual, &g, 72, 11, 3, plain),
                        ]
                    };
                    let (plain, by_hand) = (run(true), run(false));
                    for (task, (a, b)) in plain.iter().zip(&by_hand).enumerate() {
                        let differ = a.iter().zip(b).filter(|(a, b)| a.to_bits() != b.to_bits()).count();
                        assert_eq!(differ, 0, "task {task}, {w}×{h}, steps {steps:?}: {differ} values differ");
                        assert!(a.iter().all(|v| v.is_finite()), "task {task}, {w}×{h}");
                    }
                }
            }
        }
    }
}

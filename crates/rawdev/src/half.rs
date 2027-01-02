//! Half floats (IEEE 754 binary16): how the finished picture is kept on disk. They hold what
//! 16-bit integers cannot — values below 0 and above 1 — in the same space, with eleven bits
//! of precision at every brightness.

use rayon::prelude::*;

/// The largest finite half.
const MAX: f32 = 65504.0;

/// The nearest half (ties to even). Beyond the range clamps to it; not-a-number becomes 0, so
/// one bad pixel cannot spread through a later average.
pub fn from_f32(v: f32) -> u16 {
    if v.is_nan() {
        return 0;
    }
    let bits = v.clamp(-MAX, MAX).to_bits();
    let sign = (bits >> 16 & 0x8000) as u16;
    let exp = (bits >> 23 & 0xff) as i32 - 127;
    let man = bits & 0x7f_ffff;
    let round = |m: u32, shift: u32| -> u32 {
        let (kept, rest, tie) = (m >> shift, m & ((1 << shift) - 1), 1 << (shift - 1));
        kept + (rest > tie || (rest == tie && kept & 1 == 1)) as u32
    };
    sign | match exp {
        // Normal: a carry out of the mantissa moves into the exponent, as it should.
        -14.. => (((exp + 15) as u32) << 10) + round(man, 13),
        // Subnormal halves: multiples of 2⁻²⁴.
        -25..=-15 => round(man | 0x80_0000, (-exp - 1) as u32),
        _ => 0,
    } as u16
}

pub fn to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let (exp, man) = ((h >> 10 & 0x1f) as u32, (h & 0x3ff) as u32);
    sign * match exp {
        0 => man as f32 * f32::from_bits(103 << 23), // 2⁻²⁴
        31 => MAX,                                   // never written; read as the range's end
        _ => f32::from_bits((exp + 112) << 23 | man << 13),
    }
}

/// Values taken by one thread at a time: what fits its own memory.
const PART: usize = 1 << 14;

/// The half of each value, by [`from_f32`].
pub fn pack(v: &[f32]) -> Vec<u16> {
    let mut out = vec![0u16; v.len()];
    out.par_chunks_mut(PART).zip(v.par_chunks(PART)).for_each(|(to, from)| to_halves(to, from));
    out
}

/// [`pack`], and each value made the one that its half stands for: `v` is then what
/// [`unpack`] makes of the answer, without a second pass through the memory.
pub fn pack_and_round(v: &mut [f32]) -> Vec<u16> {
    let mut out = vec![0u16; v.len()];
    out.par_chunks_mut(PART).zip(v.par_chunks_mut(PART)).for_each(|(half, v)| {
        to_halves(half, v);
        from_halves(v, half);
    });
    out
}

/// The value of each half, by [`to_f32`].
pub fn unpack(v: &[u16]) -> Vec<f32> {
    let mut out = vec![0f32; v.len()];
    out.par_chunks_mut(PART).zip(v.par_chunks(PART)).for_each(|(to, from)| from_halves(to, from));
    out
}

/// [`unpack`] into `to`, on this thread.
pub fn unpack_into(to: &mut [f32], from: &[u16]) {
    assert_eq!(to.len(), from.len());
    from_halves(to, from);
}

fn to_halves(to: &mut [u16], from: &[f32]) {
    #[cfg(target_arch = "x86_64")]
    if x86::there() {
        // SAFETY: the processor has what it needs.
        return unsafe { x86::to_halves(to, from) };
    }
    to.iter_mut().zip(from).for_each(|(t, f)| *t = from_f32(*f));
}

fn from_halves(to: &mut [f32], from: &[u16]) {
    #[cfg(target_arch = "x86_64")]
    if x86::there() {
        // SAFETY: as above.
        return unsafe { x86::from_halves(to, from) };
    }
    to.iter_mut().zip(from).for_each(|(t, f)| *t = to_f32(*f));
}

/// Eight at a time by the processor's own conversion, which rounds as [`from_f32`] does. It
/// differs at what is no number or beyond the range, so that is settled around it.
#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::*;

    #[inline]
    pub fn there() -> bool {
        is_x86_feature_detected!("avx2") && is_x86_feature_detected!("f16c")
    }

    #[target_feature(enable = "avx2,f16c")]
    pub fn to_halves(to: &mut [u16], from: &[f32]) {
        let (most, least) = (_mm256_set1_ps(super::MAX), _mm256_set1_ps(-super::MAX));
        let ((to, to_rest), (from, rest)) = (to.as_chunks_mut::<8>(), from.as_chunks::<8>());
        for (to, from) in to.iter_mut().zip(from) {
            // SAFETY: eight values are read and eight written.
            unsafe {
                let v = _mm256_loadu_ps(from.as_ptr());
                // All bits where it is a number: what is not becomes 0.
                let v = _mm256_and_ps(v, _mm256_cmp_ps::<_CMP_ORD_Q>(v, v));
                let v = _mm256_max_ps(_mm256_min_ps(v, most), least);
                _mm_storeu_si128(to.as_mut_ptr().cast(), _mm256_cvtps_ph::<_MM_FROUND_TO_NEAREST_INT>(v));
            }
        }
        to_rest.iter_mut().zip(rest).for_each(|(t, f)| *t = super::from_f32(*f));
    }

    #[target_feature(enable = "avx2,f16c")]
    pub fn from_halves(to: &mut [f32], from: &[u16]) {
        let (exponent, sign, most) = (_mm_set1_epi16(0x7c00), _mm_set1_epi16(-0x8000), _mm_set1_epi16(0x7bff));
        let ((to, to_rest), (from, rest)) = (to.as_chunks_mut::<8>(), from.as_chunks::<8>());
        for (to, from) in to.iter_mut().zip(from) {
            // SAFETY: eight values are read and eight written.
            unsafe {
                let h = _mm_loadu_si128(from.as_ptr().cast());
                // Infinite or no number: the range's end.
                let beyond = _mm_cmpeq_epi16(_mm_and_si128(h, exponent), exponent);
                let h = _mm_blendv_epi8(h, _mm_or_si128(_mm_and_si128(h, sign), most), beyond);
                _mm256_storeu_ps(to.as_mut_ptr(), _mm256_cvtph_ps(h));
            }
        }
        to_rest.iter_mut().zip(rest).for_each(|(t, h)| *t = super::to_f32(*h));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_finite_half_survives_the_round_trip() {
        for h in 0..=u16::MAX {
            if h >> 10 & 0x1f == 31 || h == 0x8000 {
                continue; // infinities, not-a-numbers, and −0 (checked below)
            }
            assert_eq!(from_f32(to_f32(h)), h, "{h:#06x} = {}", to_f32(h));
        }
        assert_eq!(to_f32(0x8000), 0.0);
    }

    #[test]
    fn known_values() {
        for (v, h) in [(1.0, 0x3c00), (-2.0, 0xc000), (65504.0, 0x7bff), (0.5, 0x3800), (2f32.powi(-24), 1), (2f32.powi(-14), 0x0400)] {
            assert_eq!(from_f32(v), h, "{v}");
            assert_eq!(to_f32(h), v);
        }
        assert_eq!(from_f32(1e9), 0x7bff);
        assert_eq!(from_f32(f32::NEG_INFINITY), 0xfbff);
        assert_eq!(from_f32(f32::NAN), 0);
        assert_eq!(from_f32(1e-10), 0);
    }

    #[test]
    fn rounding_is_to_the_nearest_with_ties_to_even() {
        let step = 2f32.powi(-10); // the spacing just above 1
        assert_eq!(from_f32(1.0 + 0.5 * step), 0x3c00);
        assert_eq!(from_f32(1.0 + 1.5 * step), 0x3c02);
        assert_eq!(from_f32(1.0 + 0.51 * step), 0x3c01);
        assert_eq!(from_f32(2.0 - 0.25 * step), 0x4000, "the carry reaches the exponent");
        assert_eq!(from_f32(1.5 * 2f32.powi(-24)), 2);
        assert_eq!(from_f32(2f32.powi(-25)), 0);
        assert_eq!(from_f32(1.1 * 2f32.powi(-25)), 1);
    }

    /// The fast ways give what one value after the other gives, to the bit: every half there is;
    /// and of the floats every exponent and sign with mantissas around each place where the
    /// rounding turns, and a sample of all (`CHAIRPHOTO_EVERY_FLOAT=1`: all 2³²).
    #[test]
    fn many_at_once_are_converted_as_one_by_one() {
        let halves: Vec<u16> = (0..=u16::MAX).chain(0..5).collect();
        let want: Vec<u32> = halves.iter().map(|h| to_f32(*h).to_bits()).collect();
        assert!(unpack(&halves).iter().map(|v| v.to_bits()).eq(want));

        let check = |bits: &mut dyn Iterator<Item = u32>| {
            let mut values: Vec<f32> = bits.map(f32::from_bits).collect();
            let want: Vec<u16> = values.iter().map(|v| from_f32(*v)).collect();
            assert!(pack(&values) == want);
            assert!(pack_and_round(&mut values) == want);
            assert!(values.iter().zip(&want).all(|(v, h)| v.to_bits() == to_f32(*h).to_bits()), "rounded to another value than its half's");
        };
        let turns = (0..=23).flat_map(|shift| (-2i64..=2).flat_map(move |d| [1i64, 3, 5].map(move |odd| ((odd << shift) + d) as u32 & 0x7f_ffff)));
        check(&mut (0..512u32).flat_map(|top| turns.clone().map(move |man| top << 23 | man)));
        check(&mut (0..u32::MAX).step_by(1021));
        if std::env::var_os("CHAIRPHOTO_EVERY_FLOAT").is_some() {
            for top in 0..256u32 {
                check(&mut (0..1 << 24).map(|low| top << 24 | low));
            }
        }
    }

    #[test]
    fn the_error_is_at_most_half_a_step() {
        let mut v = 1e-4f32;
        while v < 100.0 {
            assert!((to_f32(from_f32(v)) - v).abs() <= v * 2f32.powi(-11), "{v}");
            v *= 1.0007;
        }
    }
}

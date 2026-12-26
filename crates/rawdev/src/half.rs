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

pub fn pack(v: &[f32]) -> Vec<u16> {
    v.par_iter().map(|&x| from_f32(x)).collect()
}

pub fn unpack(v: &[u16]) -> Vec<f32> {
    v.par_iter().map(|&x| to_f32(x)).collect()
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

    #[test]
    fn the_error_is_at_most_half_a_step() {
        let mut v = 1e-4f32;
        while v < 100.0 {
            assert!((to_f32(from_f32(v)) - v).abs() <= v * 2f32.powi(-11), "{v}");
            v *= 1.0007;
        }
    }
}

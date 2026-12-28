//! Loops compiled once for each width of vector a processor may have, and the widest it has
//! chosen as the program runs.
//!
//! Only for loops whose every step is rounded the same way at any width: plain sums, products,
//! divisions, square roots and choices, each photosite on its own. Then all versions give the
//! same bits, and a picture does not depend on the machine. Nothing in here fuses a product
//! with a sum, and no loop adds up across photosites in an order of its own.

#[cfg(all(target_arch = "x86_64", test))]
static MOST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2);

/// The widest version to take: 0 = what every x86-64 has, 1 = AVX2, 2 = AVX-512.
#[cfg(target_arch = "x86_64")]
#[inline]
pub(crate) fn tier() -> u8 {
    let has = if is_x86_feature_detected!("avx512f")
        && is_x86_feature_detected!("avx512vl")
        && is_x86_feature_detected!("avx512dq")
        && is_x86_feature_detected!("avx512bw")
    {
        2
    } else if is_x86_feature_detected!("avx2") {
        1
    } else {
        0
    };
    #[cfg(test)]
    let has = has.min(MOST.load(std::sync::atomic::Ordering::Relaxed));
    has
}

/// For tests: take nothing wider than `tier` from now on. Every version draws the same, so
/// tests that run beside the one asking are not disturbed.
#[cfg(test)]
pub(crate) fn at_most(tier: u8) {
    #[cfg(target_arch = "x86_64")]
    MOST.store(tier, std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(target_arch = "x86_64"))]
    let _ = tier;
}

/// `wide!(fn name(a: A, b: B) -> R = body)`: a function that runs `body`, an
/// `#[inline(always)]` function of the same arguments, in the widest version the processor has.
macro_rules! wide {
    ($(#[$m:meta])* $vis:vis fn $name:ident $(<$($lt:lifetime),*>)? ($($arg:ident: $ty:ty),* $(,)?) $(-> $ret:ty)? = $body:path) => {
        $(#[$m])*
        #[allow(clippy::too_many_arguments)]
        $vis fn $name $(<$($lt),*>)? ($($arg: $ty),*) $(-> $ret)? {
            #[cfg(target_arch = "x86_64")]
            {
                #[target_feature(enable = "avx512f,avx512vl,avx512dq,avx512bw")]
                #[allow(clippy::too_many_arguments)]
                fn wide512 $(<$($lt),*>)? ($($arg: $ty),*) $(-> $ret)? {
                    $body($($arg),*)
                }
                #[target_feature(enable = "avx2")]
                #[allow(clippy::too_many_arguments)]
                fn wide256 $(<$($lt),*>)? ($($arg: $ty),*) $(-> $ret)? {
                    $body($($arg),*)
                }
                match $crate::wide::tier() {
                    // SAFETY: the features are present.
                    2 => return unsafe { wide512($($arg),*) },
                    // SAFETY: as above.
                    1 => return unsafe { wide256($($arg),*) },
                    _ => {}
                }
            }
            $body($($arg),*)
        }
    };
}
pub(crate) use wide;

#[cfg(test)]
mod tests {
    use crate::noise::{tests::scene, NoiseModel};
    use crate::testing::CFAS;
    use crate::{develop_measured, sharpen, Options};

    /// A noisy frame with a clipped corner, a dead photosite and one that is no number, of an
    /// odd size, comes out the same to the bit whichever version of every loop is taken.
    #[test]
    fn every_width_develops_the_same() {
        let model = NoiseModel { gain: [4e-4, 3e-4, 5e-4], read: [2e-5, 1e-5, 3e-5], ..NoiseModel::none() };
        for cfa in CFAS {
            let (mut m, _) = scene(cfa, 251, 218, &model, 3);
            for (i, v) in m.data.iter_mut().enumerate() {
                let (x, y) = (i % 251, i / 251);
                *v = if x < 60 && y < 50 { 1.0 } else { *v };
            }
            (m.data[150 * 251 + 90], m.data[70 * 251 + 200]) = (0.9, f32::NAN);
            let at = |tier| {
                super::at_most(tier);
                let (mut p, about) = develop_measured(&m, &Options::default(), None, &|| false).unwrap();
                sharpen::run(&mut p, &about, 1.0);
                (p.rgb.iter().map(|v| v.to_bits()).collect::<Vec<u32>>(), format!("{about:?}"))
            };
            let plain = at(0);
            assert!(at(1) == plain, "{cfa:?}: AVX2 differs");
            assert!(at(2) == plain, "{cfa:?}: AVX-512 differs");
        }
    }
}

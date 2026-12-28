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

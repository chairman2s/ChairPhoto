//! Eight numbers worked on together: a vector register where the processor has one that wide,
//! a plain array elsewhere. Both give the same bytes: no fused multiply-add.

pub type Lanes = [f32; 8];

pub trait Eight: Copy {
    fn load(v: &Lanes) -> Self;
    fn all(v: f32) -> Self;
    fn add(self, b: Self) -> Self;
    fn mul(self, b: Self) -> Self;
    fn div(self, b: Self) -> Self;
    fn lanes(self) -> Lanes;

    #[inline(always)]
    fn total(self) -> f32 {
        let v = self.lanes();
        (v[0] + v[4]) + (v[1] + v[5]) + (v[2] + v[6]) + (v[3] + v[7])
    }
}

#[derive(Clone, Copy)]
pub struct Plain(Lanes);

impl Eight for Plain {
    #[inline(always)]
    fn load(v: &Lanes) -> Self {
        Plain(*v)
    }
    #[inline(always)]
    fn all(v: f32) -> Self {
        Plain([v; 8])
    }
    #[inline(always)]
    fn add(self, b: Self) -> Self {
        Plain(std::array::from_fn(|i| self.0[i] + b.0[i]))
    }
    #[inline(always)]
    fn mul(self, b: Self) -> Self {
        Plain(std::array::from_fn(|i| self.0[i] * b.0[i]))
    }
    #[inline(always)]
    fn div(self, b: Self) -> Self {
        Plain(std::array::from_fn(|i| self.0[i] / b.0[i]))
    }
    #[inline(always)]
    fn lanes(self) -> Lanes {
        self.0
    }
}

/// Only ever used inside a function that has checked for AVX2.
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
pub struct Avx(std::arch::x86_64::__m256);

// SAFETY, for every block below: AVX is present, see `Avx`; loads and stores are unaligned ones
// on references to eight floats.
#[cfg(target_arch = "x86_64")]
impl Eight for Avx {
    #[inline(always)]
    fn load(v: &Lanes) -> Self {
        Avx(unsafe { std::arch::x86_64::_mm256_loadu_ps(v.as_ptr()) })
    }
    #[inline(always)]
    fn all(v: f32) -> Self {
        Avx(unsafe { std::arch::x86_64::_mm256_set1_ps(v) })
    }
    #[inline(always)]
    fn add(self, b: Self) -> Self {
        Avx(unsafe { std::arch::x86_64::_mm256_add_ps(self.0, b.0) })
    }
    #[inline(always)]
    fn mul(self, b: Self) -> Self {
        Avx(unsafe { std::arch::x86_64::_mm256_mul_ps(self.0, b.0) })
    }
    #[inline(always)]
    fn div(self, b: Self) -> Self {
        Avx(unsafe { std::arch::x86_64::_mm256_div_ps(self.0, b.0) })
    }
    #[inline(always)]
    fn lanes(self) -> Lanes {
        let mut v = [0.0; 8];
        unsafe { std::arch::x86_64::_mm256_storeu_ps(v.as_mut_ptr(), self.0) };
        v
    }
}

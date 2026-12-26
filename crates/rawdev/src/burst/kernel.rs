//! What the photosites round a point say about it.

use super::eight::{Eight, Lanes};
use crate::Cfa;

/// Photosites covered on each side of a point.
pub const REACH: usize = 2;
/// Kernel table entries per photosite: a position is rounded to 1/64 pixel.
const FINE: f32 = 64.0;

/// Rows `top..` of a frame's photosites.
#[derive(Clone, Copy)]
pub struct Rows<'a> {
    pub data: &'a [f32],
    pub width: usize,
    pub top: usize,
}

/// A round Gaussian over the photosites near a point, tabulated.
pub struct Kernel {
    bell: Vec<Lanes>,
    period: usize,
    /// Per filter phase, colour and row (padded to a register): 1 where the photosite has that colour.
    mask: Vec<Mask>,
}

type Mask = [[Lanes; 5]; 3];

/// Room for a window that hangs over the edge.
#[derive(Default)]
pub struct Spare([Lanes; 5], Mask);

/// The five by five photosites round a point, and where in them it lies.
struct Spot<'a> {
    v: [&'a Lanes; 5],
    mask: &'a Mask,
    f: [f32; 2],
    slot: [usize; 2],
}

impl Kernel {
    pub fn new(cfa: &Cfa, sigma: f32) -> Kernel {
        let bell = (0..=FINE as usize)
            .map(|i| {
                let f = i as f32 / FINE - 0.5 + REACH as f32;
                let at = |j: usize| (-(j as f32 - f).powi(2) / (2.0 * sigma * sigma)).exp();
                std::array::from_fn(|j| if j < 5 { at(j) } else { 0.0 })
            })
            .collect();
        let period = if matches!(cfa, Cfa::Bayer(_)) { 2 } else { 6 };
        let mask = (0..period * period)
            .map(|p| {
                let is = |c: usize, i: usize, j: usize| i < 5 && cfa.at(p % period + i, p / period + j) == c;
                std::array::from_fn(|c| std::array::from_fn(|j| std::array::from_fn(|i| is(c, i, j) as u8 as f32)))
            })
            .collect();
        Kernel { bell, period, mask }
    }

    #[inline(always)]
    fn spot<'a>(&'a self, m: &Rows<'a>, x: f32, y: f32, spare: &'a mut Spare) -> Spot<'a> {
        // The nearest photosite; the detour keeps the cast rounding down below zero too.
        let near = |v: f32| (v + 4096.5) as i32 - 4096;
        let (cx, cy) = (near(x), near(y));
        let f = [x - cx as f32, y - cy as f32];
        let slot = [
            (((f[0] + 0.5) * FINE + 0.5) as usize).min(FINE as usize),
            (((f[1] + 0.5) * FINE + 0.5) as usize).min(FINE as usize),
        ];
        let (ix, iy) = (cx - REACH as i32, cy - REACH as i32);
        let n = self.period as i32;
        let mask = &self.mask[(iy.rem_euclid(n) * n + ix.rem_euclid(n)) as usize];
        let (iy, height) = (iy - m.top as i32, (m.data.len() / m.width) as i32);
        if ix >= 0 && iy >= 0 && ix + 8 <= m.width as i32 && iy + 5 <= height {
            let p = iy as usize * m.width + ix as usize;
            let row = |j: usize| -> &'a Lanes { m.data[p + j * m.width..][..8].try_into().unwrap() };
            return Spot { v: [row(0), row(1), row(2), row(3), row(4)], mask, f, slot };
        }
        *spare = Spare([[0.0; 8]; 5], *mask);
        for j in 0..5 {
            for i in 0..5 {
                let (xx, yy) = (ix + i as i32, iy + j as i32);
                if xx >= 0 && yy >= 0 && xx < m.width as i32 && yy < height {
                    spare.0[j][i] = m.data[yy as usize * m.width + xx as usize];
                } else {
                    (0..3).for_each(|c| spare.1[c][j][i] = 0.0);
                }
            }
        }
        Spot { v: spare.0.each_ref(), mask: &spare.1, f, slot }
    }

    /// The photosites of colour `own` round `(x, y)`: Σ weight·value, Σ weight, Σ weight², and
    /// Σ weight had the detail not narrowed it. `shape` = (xx, xy, yy): a photosite at distance d
    /// counts 1/(1 + dᵀ·shape·d) of its Gaussian weight.
    #[inline(always)]
    pub fn own<V: Eight>(&self, m: &Rows, x: f32, y: f32, own: usize, shape: [f32; 3]) -> [f32; 4] {
        const STEPS: Lanes = [-2.0, -1.0, 0.0, 1.0, 2.0, 3.0, 4.0, 5.0];
        let mut spare = Spare::default();
        let s = self.spot(m, x, y, &mut spare);
        let (bx, by) = (V::load(&self.bell[s.slot[0]]), &self.bell[s.slot[1]]);
        let dx = V::load(&STEPS).add(V::all(-s.f[0]));
        let bend = V::all(shape[0]).mul(dx);
        let mut o = [V::all(0.0); 4];
        for j in 0..5 {
            let dy = j as f32 - REACH as f32 - s.f[1];
            let away = V::all(1.0 + shape[2] * dy * dy).add(dx.mul(V::all(shape[1] * dy).add(bend)));
            let k = bx.mul(V::all(by[j])).mul(V::load(&s.mask[own][j]));
            let g = k.div(away);
            o = [o[0].add(g.mul(V::load(s.v[j]))), o[1].add(g), o[2].add(g.mul(g)), o[3].add(k)];
        }
        // Spelled out: `map` with a function value does not get inlined into vector code.
        [o[0].total(), o[1].total(), o[2].total(), o[3].total()]
    }

    /// Per colour, the photosites round `(x, y)`: Σ weight·value, Σ weight, Σ weight².
    #[inline(always)]
    pub fn all<V: Eight>(&self, m: &Rows, x: f32, y: f32) -> [[f32; 3]; 3] {
        let mut spare = Spare::default();
        let s = self.spot(m, x, y, &mut spare);
        let (bx, by) = (V::load(&self.bell[s.slot[0]]), &self.bell[s.slot[1]]);
        let mut o = [[V::all(0.0); 3]; 3];
        for j in 0..5 {
            let (v, k) = (V::load(s.v[j]), bx.mul(V::all(by[j])));
            for (o, mask) in o.iter_mut().zip(s.mask) {
                let f = k.mul(V::load(&mask[j]));
                *o = [o[0].add(f.mul(v)), o[1].add(f), o[2].add(f.mul(f))];
            }
        }
        let three = |v: [V; 3]| [v[0].total(), v[1].total(), v[2].total()];
        [three(o[0]), three(o[1]), three(o[2])]
    }
}

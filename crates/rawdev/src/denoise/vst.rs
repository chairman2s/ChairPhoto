//! Variance stabilisation: a curve per filter colour after which noise has standard deviation 1
//! at every brightness, so one denoiser serves every camera and ISO.

use crate::noise::NoiseModel;
use crate::wide::wide;

/// Knots of each table. The curve is smooth between them.
const N: usize = 4096;
/// Signals above this continue the curve in a straight line.
const TOP: f32 = 1.5;

pub(crate) struct Curve {
    /// Stabilised value at `x = TOP·(i/N)²`: knots crowd where the curve bends, near black.
    up: Vec<f32>,
    /// Signal at stabilised value `max·i/N`.
    down: Vec<f32>,
    /// How far below the stabilised value of `x` (knots as in `up`) the mean of the stabilised
    /// noisy values of `x` lies: the curve bends, so averages on this scale come out low.
    sag: Vec<f32>,
    /// [`Curve::from_mean`] for noise of deviation 1, knots as in `down`.
    mean: Vec<f32>,
    /// Slopes past either end.
    first: f32,
    last: f32,
}

impl Curve {
    /// `None` when the model says there is no noise to stabilise.
    pub(crate) fn new(m: &NoiseModel, c: usize) -> Option<Curve> {
        let var = |x: f64| m.variance(c, x as f32) as f64;
        // With pure photon noise the slope at black is infinite; a little read noise is assumed.
        let least = (var(TOP as f64) * 1e-7).max(1e-16);
        // Near black the noise reaches over a stretch where its own size changes; a curve as steep
        // as the noise at zero would blow up the lower half of it, and noise would pass for
        // detail. So it steepens no further than at half the signal that equals its noise.
        let (read, gain) = (var(0.0), (var(1e-3) - var(0.0)).max(0.0) * 1e3);
        let foot = (gain + (gain * gain + 4.0 * read).sqrt()) / 4.0;
        let slope = |x: f64| 1.0 / var(x.max(foot)).max(least).sqrt();
        if !(var(TOP as f64) > 1e-13 && var(TOP as f64).is_finite()) {
            return None;
        }
        let x = |i: f64| TOP as f64 * (i / N as f64).powi(2);
        let mut up = Vec::with_capacity(N + 1);
        let mut total = 0f64;
        up.push(0.0);
        for i in 0..N {
            // Simpson over the knot, in the squared variable.
            let (a, b) = (i as f64, i as f64 + 1.0);
            let g = |t: f64| slope(x(t)) * 2.0 * TOP as f64 * t / (N as f64).powi(2);
            total += (g(a) + 4.0 * g((a + b) / 2.0) + g(b)) / 6.0;
            up.push(total as f32);
        }
        let mut down = Vec::with_capacity(N + 1);
        let mut k = 0;
        for i in 0..=N {
            let u = up[N] * i as f32 / N as f32;
            while k + 1 < N && up[k + 1] < u {
                k += 1;
            }
            let t = ((u - up[k]) / (up[k + 1] - up[k])).clamp(0.0, 1.0);
            down.push(x((k as f32 + t) as f64) as f32);
        }
        let mut c = Curve { first: slope(0.0) as f32, last: slope(TOP as f64) as f32, up, down, sag: Vec::new(), mean: Vec::new() };
        // Mean over normal noise, by the midpoint rule out to five deviations.
        let weights: Vec<(f32, f32)> = (0..40)
            .map(|i| (i as f32 + 0.5) / 4.0 - 5.0)
            .map(|z| (z, (-0.5 * z * z).exp()))
            .collect();
        let total: f32 = weights.iter().map(|w| w.1).sum();
        c.sag = (0..=N)
            .map(|i| {
                let x = x(i as f64) as f32;
                let sd = (var(x as f64) as f32).sqrt();
                c.to(x) - weights.iter().map(|(z, w)| w * c.to(x + z * sd)).sum::<f32>() / total
            })
            .collect();
        c.mean = (0..=N).map(|i| c.solve(c.up[N] * i as f32 / N as f32, 1.0)).collect();
        Some(c)
    }

    fn sag(&self, x: f32, size: f32) -> f32 {
        let t = (x / TOP).clamp(0.0, 1.0).sqrt() * N as f32;
        let i = (t as usize).min(N - 1);
        (self.sag[i] + (self.sag[i + 1] - self.sag[i]) * (t - i as f32)) * size * size
    }

    /// Where the noisy values of a signal average to; [`Curve::from_mean`] undoes it.
    pub(crate) fn to_mean(&self, x: f32, size: f32) -> f32 {
        self.to(x) - self.sag(x, size)
    }

    /// The signal whose noisy values average to `u`; `size` is the noise's deviation on this
    /// scale (1 for a single frame).
    #[cfg(test)]
    pub(crate) fn from_mean(&self, u: f32, size: f32) -> f32 {
        if size == 1.0 && u > 0.0 && u < self.up[N] {
            return self.look(&self.mean, u);
        }
        self.solve(u, size)
    }

    fn solve(&self, u: f32, size: f32) -> f32 {
        let mut x = self.from(u);
        for _ in 0..6 {
            x = self.from(u + self.sag(x, size));
        }
        x
    }

    pub(crate) fn to(&self, x: f32) -> f32 {
        if !(x > 0.0) {
            return if x.is_finite() { x * self.first } else { 0.0 };
        }
        if x >= TOP {
            return self.up[N] + (x.min(1e4) - TOP) * self.last;
        }
        let t = (x / TOP).sqrt() * N as f32;
        let i = (t as usize).min(N - 1);
        self.up[i] + (self.up[i + 1] - self.up[i]) * (t - i as f32)
    }

    pub(crate) fn from(&self, u: f32) -> f32 {
        let max = self.up[N];
        if !(u > 0.0) {
            return u / self.first;
        }
        if u >= max {
            return TOP + (u - max) / self.last;
        }
        self.look(&self.down, u)
    }

    /// Between two knots of a table over stabilised values.
    fn look(&self, table: &[f32], u: f32) -> f32 {
        let t = u / self.up[N] * N as f32;
        let i = (t as usize).min(N - 1);
        table[i] + (table[i + 1] - table[i]) * (t - i as f32)
    }
}


/// Photosites of a row taken together: whole vectors, and three such groups hold whole cells of
/// either filter pattern.
const GROUP: usize = 16;
/// After this many photosites a row's filters repeat.
pub(crate) const LANES: usize = 3 * GROUP;

/// The knots of three curves' tables in one row of numbers, so that a processor that can fetch
/// many at once has one place to fetch them from.
pub(crate) struct Tables {
    /// `[colour][up, down, sag, mean][N + 1]`.
    all: Vec<f32>,
    ends: [[f32; 3]; 3],
}

const UP: u32 = 0;
const DOWN: u32 = (N + 1) as u32;
const SAG: u32 = 2 * (N + 1) as u32;
const MEAN: u32 = 3 * (N + 1) as u32;

impl Tables {
    pub(crate) fn new(curves: &[Curve; 3]) -> Self {
        let mut all = Vec::with_capacity(12 * (N + 1));
        for c in curves {
            for table in [&c.up, &c.down, &c.sag, &c.mean] {
                assert_eq!(table.len(), N + 1);
                all.extend_from_slice(table);
            }
        }
        Tables { all, ends: [0, 1, 2].map(|c| [curves[c].first, curves[c].last, curves[c].up[N]]) }
    }

    /// All the knots, and of each colour the slopes past either end and the top.
    #[cfg(feature = "gpu")]
    pub(crate) fn numbers(&self) -> (&[f32], [[f32; 3]; 3]) {
        (&self.all, self.ends)
    }
}

/// The curves under the photosites of one mosaic row, as they repeat along it, for whole rows
/// at a time: the same answers as [`Curve`]'s own, bit for bit, several times as fast.
pub(crate) struct Lanes<'a> {
    /// Twelve tables of `N + 1` knots.
    all: &'a [f32],
    /// Where in `all` each lane's four tables begin.
    base: [u32; LANES],
    first: [f32; LANES],
    last: [f32; LANES],
    top: [f32; LANES],
    /// The first knot of each lane's `sag`.
    sag: [f32; LANES],
}

/// The knot below `t`, as `(t as usize).min(N - 1)` finds it.
#[inline(always)]
fn knot(t: f32) -> u32 {
    // Not a number and below nothing are knot 0, as that conversion has it.
    let t = if t > 0.0 { t } else { 0.0 };
    let t = if t < N as f32 { t } else { N as f32 };
    // SAFETY: a number from 0 to N. The checked conversion gives the same and is not done for
    // several numbers at once.
    (unsafe { t.to_int_unchecked::<i32>() }).min(N as i32 - 1) as u32
}

impl<'a> Lanes<'a> {
    /// `colours[i]` = the filter colour of the row's photosite `i`, and of every [`LANES`]-th
    /// after it.
    pub(crate) fn new(tables: &'a Tables, colours: [usize; LANES]) -> Self {
        assert!(tables.all.len() == 12 * (N + 1) && colours.iter().all(|c| *c < 3));
        Lanes {
            all: &tables.all,
            base: colours.map(|c| (c * 4 * (N + 1)) as u32),
            first: colours.map(|c| tables.ends[c][0]),
            last: colours.map(|c| tables.ends[c][1]),
            top: colours.map(|c| tables.ends[c][2]),
            sag: colours.map(|c| tables.all[c * 4 * (N + 1) + SAG as usize]),
        }
    }

    /// `table[i] + (table[i + 1] - table[i]) * (t - i)` for each of the group that starts at lane
    /// `o`, in the table `which` of each.
    #[inline(always)]
    fn between(&self, o: usize, which: u32, t: &[f32; GROUP]) -> [f32; GROUP] {
        let base: &[u32; GROUP] = self.base[o..o + GROUP].try_into().unwrap();
        let (mut i, mut a, mut b, mut out) = ([0u32; GROUP], [0f32; GROUP], [0f32; GROUP], [0f32; GROUP]);
        for k in 0..GROUP {
            i[k] = knot(t[k]);
        }
        for k in 0..GROUP {
            let at = (base[k] + which + i[k]) as usize;
            // SAFETY: a knot is below N, a base at most the start of the eleventh table, `which`
            // one of four tables of N + 1 within a colour's: this and the next are within the
            // twelve `new` saw.
            (a[k], b[k]) = unsafe { (*self.all.get_unchecked(at), *self.all.get_unchecked(at + 1)) };
        }
        for k in 0..GROUP {
            out[k] = a[k] + (b[k] - a[k]) * (t[k] - i[k] as f32);
        }
        out
    }

    /// The numbers of a curve's ends for the group that starts at lane `o`.
    #[inline(always)]
    fn ends(&self, o: usize) -> [&[f32; GROUP]; 3] {
        [&self.first, &self.last, &self.top].map(|v| v[o..o + GROUP].try_into().unwrap())
    }

    /// [`Curve::to`] of a group that starts at lane `o`.
    #[inline(always)]
    fn to(&self, o: usize, x: &[f32; GROUP]) -> [f32; GROUP] {
        let mut t = [0f32; GROUP];
        for k in 0..GROUP {
            t[k] = (x[k] / TOP).sqrt() * N as f32;
        }
        let mid = self.between(o, UP, &t);
        let [first, last, top] = self.ends(o);
        let mut out = [0f32; GROUP];
        for k in 0..GROUP {
            let x = x[k];
            let low = if x.abs() < f32::INFINITY { x * first[k] } else { 0.0 };
            let high = top[k] + ((if x < 1e4 { x } else { 1e4 }) - TOP) * last[k];
            out[k] = if !(x > 0.0) {
                low
            } else if x >= TOP {
                high
            } else {
                mid[k]
            };
        }
        out
    }

    /// [`Curve::from`].
    #[inline(always)]
    fn from(&self, o: usize, u: &[f32; GROUP]) -> [f32; GROUP] {
        let [first, last, top] = self.ends(o);
        let mut t = [0f32; GROUP];
        for k in 0..GROUP {
            t[k] = u[k] / top[k] * N as f32;
        }
        let mid = self.between(o, DOWN, &t);
        let mut out = [0f32; GROUP];
        for k in 0..GROUP {
            let u = u[k];
            out[k] = if !(u > 0.0) {
                u / first[k]
            } else if u >= top[k] {
                TOP + (u - top[k]) / last[k]
            } else {
                mid[k]
            };
        }
        out
    }

    /// [`Curve::sag`].
    #[inline(always)]
    fn sag(&self, o: usize, x: &[f32; GROUP], size: &[f32; GROUP]) -> [f32; GROUP] {
        let mut t = [0f32; GROUP];
        for k in 0..GROUP {
            let q = x[k] / TOP;
            let q = if q < 0.0 { 0.0 } else { q };
            t[k] = (if q > 1.0 { 1.0 } else { q }).sqrt() * N as f32;
        }
        let mut s = self.between(o, SAG, &t);
        for k in 0..GROUP {
            s[k] = s[k] * size[k] * size[k];
        }
        s
    }

    /// [`Curve::from_mean`]; `size` = `None` where it is 1 for all.
    #[inline(always)]
    fn from_mean(&self, o: usize, u: &[f32; GROUP], size: Option<&[f32; GROUP]>) -> [f32; GROUP] {
        let [_, _, top] = self.ends(o);
        let one = [1f32; GROUP];
        let size = size.unwrap_or(&one);
        let (mut plain, mut t) = ([false; GROUP], [0f32; GROUP]);
        let mut others = false;
        for k in 0..GROUP {
            plain[k] = size[k] == 1.0 && u[k] > 0.0 && u[k] < top[k];
            others |= !plain[k];
            t[k] = u[k] / top[k] * N as f32;
        }
        let mut out = self.between(o, MEAN, &t);
        if !others {
            return out;
        }
        // At and below black both curves are straight lines: the first step lands on
        // `(u + sag) / first` with the sag of black, and if that is still not above black, every
        // further step finds it again.
        let [first, _, _] = self.ends(o);
        let sag: &[f32; GROUP] = self.sag[o..o + GROUP].try_into().unwrap();
        let (mut dark, mut others) = ([0f32; GROUP], false);
        for k in 0..GROUP {
            let lifted = u[k] + sag[k] * size[k] * size[k];
            dark[k] = lifted / first[k];
            others |= !(plain[k] || (u[k] <= 0.0 && lifted <= 0.0));
        }
        if !others {
            for k in 0..GROUP {
                out[k] = if plain[k] { out[k] } else { dark[k] };
            }
            return out;
        }
        let mut x = self.from(o, u);
        for _ in 0..6 {
            let mut at = self.sag(o, &x, size);
            for k in 0..GROUP {
                at[k] += u[k];
            }
            let next = self.from(o, &at);
            // What has come to rest stays there: the steps left would find the same again.
            let mut moved = false;
            for k in 0..GROUP {
                moved |= next[k].to_bits() != x[k].to_bits();
            }
            x = next;
            if !moved {
                break;
            }
        }
        for k in 0..GROUP {
            out[k] = if plain[k] { out[k] } else { x[k] };
        }
        out
    }
}

/// Every group of a row through `f`, which is given the lane the group starts at.
#[inline(always)]
fn groups<const IN: usize>(rows: [&[f32]; IN], out: &mut [f32], f: impl Fn(usize, [&[f32; GROUP]; IN]) -> [f32; GROUP]) {
    let n = out.len();
    let whole = n / GROUP * GROUP;
    for (g, o) in out[..whole].chunks_exact_mut(GROUP).enumerate() {
        let x = rows.map(|r| <&[f32; GROUP]>::try_from(&r[g * GROUP..(g + 1) * GROUP]).unwrap());
        o.copy_from_slice(&f(g * GROUP % LANES, x));
    }
    if whole < n {
        // The last few, as a group of their own with nothing behind them.
        let mut last = [[0f32; GROUP]; IN];
        for (l, r) in last.iter_mut().zip(rows) {
            l[..n - whole].copy_from_slice(&r[whole..n]);
        }
        let got = f(whole % LANES, std::array::from_fn(|i| &last[i]));
        out[whole..].copy_from_slice(&got[..n - whole]);
    }
}

#[inline(always)]
fn to_all(l: &Lanes, x: &[f32], out: &mut [f32]) {
    groups(
        [x],
        out,
        #[inline(always)]
        |o, [x]| l.to(o, x),
    );
}
#[inline(always)]
fn from_all(l: &Lanes, u: &[f32], out: &mut [f32]) {
    groups([u], out, #[inline(always)]
    |o, [u]| l.from(o, u));
}
#[inline(always)]
fn from_mean_all(l: &Lanes, u: &[f32], out: &mut [f32]) {
    groups([u], out, #[inline(always)]
    |o, [u]| l.from_mean(o, u, None));
}
#[inline(always)]
fn from_mean_sized_all(l: &Lanes, u: &[f32], size: &[f32], out: &mut [f32]) {
    groups([u, size], out, #[inline(always)]
    |o, [u, size]| l.from_mean(o, u, Some(size)));
}
wide!(
    /// [`Curve::to`] of a row of photosites, the first under lane 0.
    pub(crate) fn to_row(l: &Lanes, x: &[f32], out: &mut [f32]) = to_all
);
wide!(
    /// [`Curve::from`] of a row.
    pub(crate) fn from_row(l: &Lanes, u: &[f32], out: &mut [f32]) = from_all
);
wide!(
    /// [`Curve::from_mean`] of a row, for noise of deviation 1.
    pub(crate) fn from_mean_row(l: &Lanes, u: &[f32], out: &mut [f32]) = from_mean_all
);
wide!(
    /// [`Curve::from_mean`] of a row, for noise of deviation `size` at each photosite.
    pub(crate) fn from_mean_sized_row(l: &Lanes, u: &[f32], size: &[f32], out: &mut [f32]) = from_mean_sized_all
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_come_back_and_noise_becomes_one() {
        for (gain, read, prnu) in [(1e-3, 1e-5, 0.0), (1e-5, 1e-8, 3e-5), (3e-2, 1e-3, 0.0), (1e-4, 0.0, 0.0)] {
            let m = NoiseModel { gain: [gain; 3], read: [read; 3], prnu, ..NoiseModel::none() };
            let c = Curve::new(&m, 1).unwrap();
            for i in -20..1400 {
                let x = i as f32 / 1000.0;
                let sd = m.variance(1, x).sqrt();
                assert!((c.from(c.to(x)) - x).abs() < 0.02 * sd + 1e-6, "{x} {} {gain}", c.from(c.to(x)));
                if x > 0.01 + 2.0 * sd {
                    let s = (c.to(x + sd * 0.5) - c.to(x - sd * 0.5)).abs();
                    assert!((0.9..1.1).contains(&s), "{x}: {s}");
                }
            }
        }
        assert!(Curve::new(&NoiseModel::none(), 0).is_none());
    }

    #[test]
    fn averages_come_back_unbiased() {
        let m = NoiseModel { gain: [1.2e-2; 3], read: [1.7e-4; 3], ..NoiseModel::none() };
        let c = Curve::new(&m, 1).unwrap();
        let z = crate::noise::tests::normals(40_000, 6);
        for (clean, size) in [(0.0, 1.0), (0.002, 1.0), (0.01, 1.0), (0.03, 1.0), (0.2, 1.0), (0.01, 0.5)] {
            let sd = m.variance(1, clean).sqrt() * size;
            // The mean of `z` itself is not quite 0: both signs of every draw.
            let of = |s: f32| z.iter().map(|z| c.to(clean + s * z * sd) as f64).sum::<f64>();
            let mean = ((of(1.0) + of(-1.0)) / (2 * z.len()) as f64) as f32;
            let back = c.from_mean(mean, size);
            assert!((back - clean).abs() < 0.01 * sd, "{clean}: {back}, plainly {}", c.from(mean));
        }
    }

    #[test]
    fn noise_near_black_is_never_blown_up() {
        // Little read noise is the hard case: without the foot this reaches 1.39.
        let m = NoiseModel { gain: [1e-3; 3], read: [2e-7; 3], ..NoiseModel::none() };
        let c = Curve::new(&m, 1).unwrap();
        let z = crate::noise::tests::normals(20_000, 2);
        for clean in [0.0, 0.0004, 0.0008, 0.0012, 0.002, 0.004, 0.01, 0.1] {
            let sd = m.variance(1, clean).sqrt();
            let u: Vec<f32> = z.iter().map(|z| c.to(clean + z * sd)).collect();
            let mean = u.iter().sum::<f32>() / u.len() as f32;
            let sd = (u.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / u.len() as f32).sqrt();
            assert!((0.45..1.2).contains(&sd), "{clean}: {sd}");
        }
    }

    /// Rows at a time, at every vector width, give the bits that one value at a time gives.
    #[test]
    fn whole_rows_give_the_same_bits() {
        let models = [(1e-3, 1e-5, 0.0), (1e-5, 1e-8, 3e-5), (3e-2, 1e-3, 0.0)];
        let curves = models.map(|(gain, read, prnu)| Curve::new(&NoiseModel { gain: [gain; 3], read: [read; 3], prnu, ..NoiseModel::none() }, 1).unwrap());
        let colours: [usize; LANES] = std::array::from_fn(|i| [0, 1, 1, 2, 1, 0][i % 6]);
        let tables = Tables::new(&curves);
        let lanes = Lanes::new(&tables, colours);
        let z = crate::noise::tests::normals(997, 3);
        let mut x: Vec<f32> = z.iter().enumerate().map(|(i, z)| [0.3 * z, 0.01 * z, 1e-4 * z, 1.4 + z][i % 4]).collect();
        x.extend([0.0, -0.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1.5, 2e4, -3.0, 1e-30]);
        let size: Vec<f32> = (0..x.len()).map(|i| [1.0, 0.5, 1.0, 0.31][i / 7 % 4]).collect();
        let same = |a: &[f32], b: &[f32], what: &str| {
            for (i, (a, b)) in a.iter().zip(b).enumerate() {
                assert!(a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan()), "{what} of {}: {a} for {b}", x[i]);
            }
        };
        for tier in [0, 1, 2] {
            crate::wide::at_most(tier);
            let mut got = vec![0f32; x.len()];
            to_row(&lanes, &x, &mut got);
            let u: Vec<f32> = x.iter().enumerate().map(|(i, x)| curves[colours[i % LANES]].to(*x)).collect();
            same(&got, &u, "to");
            // Stabilised values of every kind: the signals themselves will do, stretched.
            let u: Vec<f32> = x.iter().map(|x| x * 40.0).collect();
            from_row(&lanes, &u, &mut got);
            same(&got, &u.iter().enumerate().map(|(i, u)| curves[colours[i % LANES]].from(*u)).collect::<Vec<_>>(), "from");
            from_mean_row(&lanes, &u, &mut got);
            same(&got, &u.iter().enumerate().map(|(i, u)| curves[colours[i % LANES]].from_mean(*u, 1.0)).collect::<Vec<_>>(), "from_mean");
            from_mean_sized_row(&lanes, &u, &size, &mut got);
            let one = |(i, u): (usize, &f32)| curves[colours[i % LANES]].from_mean(*u, size[i]);
            same(&got, &u.iter().enumerate().map(one).collect::<Vec<_>>(), "from_mean with a size");
        }
        crate::wide::at_most(2);
    }
}

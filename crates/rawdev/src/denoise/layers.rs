//! The few layers a small picture network needs, on the processor and without a library:
//! convolution, halving, doubling, and the activations between them.
//!
//! A map is stored pixel by pixel with its channels side by side, padded to a multiple of 16.
//! Every output is one chain of sums in one order — its bias, then tap after tap, input channel
//! after input channel — so the answer has the same bits however the work is laid out: 6 pixels
//! × 16 channels in registers with AVX2, 12 × 16 with AVX-512, a few taps at a time so that
//! their weights stay in the nearest cache. (Without fused multiply-add the sums round
//! differently: that path is for other processors, and is held by tolerance.)
//!
//! What a ReLU has cut is mostly zero, and a zero adds nothing: the convolution after one reads
//! [`Lists`] of what is left, and skips the rest.

/// Channels computed together.
const LANE: usize = 16;
/// Floats of weights one pass over a row may use: 16 KiB, half of a small first-level cache.
const NEAR: usize = 4096;

/// What the processor offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
pub(crate) enum Level {
    Plain,
    /// AVX2 and FMA.
    Fma,
    /// AVX-512: the same sums as [`Level::Fma`], sixteen to a register.
    Wide,
}

impl Level {
    pub(crate) fn here() -> Level {
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx512f") {
                return Level::Wide;
            }
            if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
                return Level::Fma;
            }
        }
        Level::Plain
    }

    /// Every level this processor can run, slowest first.
    #[cfg(test)]
    pub(crate) fn all() -> Vec<Level> {
        let here = Level::here();
        [Level::Plain, Level::Fma, Level::Wide].into_iter().filter(|l| *l == Level::Plain || *l == here || here == Level::Wide).collect()
    }
}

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
        leak(&mut self.d, slope);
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

/// Negative values times `slope`.
pub(crate) fn leak(d: &mut [f32], slope: f32) {
    d.iter_mut().for_each(|v| *v = if *v < 0.0 { *v * slope } else { *v });
}

/// A map with one pixel of zeros around it, so that a 3×3 window never looks outside, and
/// made once for many pictures: a convolution writes its rows straight into the middle.
pub(crate) struct Field {
    pub w: usize,
    pub h: usize,
    /// Floats per pixel.
    pub s: usize,
    pub d: Vec<f32>,
}

impl Field {
    pub(crate) fn new(w: usize, h: usize, c: usize) -> Field {
        let s = c.next_multiple_of(LANE);
        Field { w, h, s, d: vec![0.0; (w + 2) * (h + 2) * s] }
    }

    /// Where pixel (x, y) starts in `d`.
    #[inline]
    pub(crate) fn at(&self, x: usize, y: usize) -> usize {
        ((y + 1) * (self.w + 2) + x + 1) * self.s
    }

    #[inline]
    pub(crate) fn row(&mut self, y: usize) -> &mut [f32] {
        let i = self.at(0, y);
        &mut self.d[i..i + self.w * self.s]
    }
}

/// What is above zero (or not a number) in a picture: for every pixel of a grid, row by row,
/// the values and where they are. A convolution that reads these does the sums of one that
/// reads the whole map, less those that add zero.
///
/// An entry says where it is by one number, `(column · channels + channel) · scale`. Entries
/// of neighbours in a row lie one after the other, so the three taps of a row of a 3×3 window
/// are one run of entries, and the number less the window's own column times `channels ·
/// scale` is the place of the entry's weights among those of the three taps.
#[derive(Default)]
pub(crate) struct Lists {
    /// Per pixel, where its entries start; one more at the end.
    start: Vec<u32>,
    at: Vec<u32>,
    vals: Vec<f32>,
    /// Pixels listed so far, and pixels per row of the grid.
    n: usize,
    pw: usize,
    c: usize,
    scale: usize,
}

impl Lists {
    /// Start over, for `rows` rows of `pw` pixels of `c` channels; `scale` is what a channel
    /// counts for in an entry (the reader's weights per input channel, [`Conv::listed`]).
    pub(crate) fn begin(&mut self, pw: usize, rows: usize, c: usize, scale: usize) {
        // Room for a whole register past the last entry.
        let room = pw * rows * c + LANE;
        assert!(room < u32::MAX as usize && pw * c * scale < u32::MAX as usize && pw > 0);
        if self.vals.len() < room {
            (self.vals, self.at) = (vec![0.0; room], vec![0; room]);
        }
        self.start.clear();
        self.start.resize(pw * rows + 1, 0);
        (self.n, self.pw, self.c, self.scale) = (0, pw, c, scale);
    }

    /// `count` pixels with nothing in them.
    pub(crate) fn empty(&mut self, count: usize) {
        let e = self.start[self.n];
        self.start[self.n + 1..self.n + 1 + count].fill(e);
        self.n += count;
    }

    /// The pixels of `row`, `stride` floats apart, which may not go past the end of a row of
    /// the grid.
    pub(crate) fn push(&mut self, level: Level, row: &[f32], stride: usize) {
        let pixels = row.len() / stride;
        assert!(stride >= self.c && row.len() == pixels * stride && self.n + pixels < self.start.len());
        assert!(self.n % self.pw + pixels <= self.pw);
        let mut e = self.start[self.n] as usize;
        // Never more than `c` a pixel: `begin` made room for all that are still to come.
        assert!(e + pixels * self.c + LANE <= self.vals.len());
        for px in row.chunks_exact(stride) {
            let first = self.n % self.pw * self.c * self.scale;
            e = match level {
                // SAFETY: the level says the processor has these; the room was checked above.
                #[cfg(target_arch = "x86_64")]
                Level::Wide => unsafe { x86::keep_wide(&px[..self.c], first, self.scale, &mut self.at, &mut self.vals, e) },
                #[cfg(target_arch = "x86_64")]
                Level::Fma => unsafe { x86::keep_fma(&px[..self.c], first, self.scale, &mut self.at, &mut self.vals, e) },
                _ => {
                    for (i, v) in px[..self.c].iter().enumerate() {
                        (self.vals[e], self.at[e]) = (*v, (first + i * self.scale) as u32);
                        e += usize::from(!(*v <= 0.0));
                    }
                    e
                }
            };
            self.n += 1;
            self.start[self.n] = e as u32;
        }
    }

    /// The share of all values that is listed.
    #[cfg(test)]
    pub(crate) fn filled(&self) -> f64 {
        self.start[self.n] as f64 / (self.n * self.c) as f64
    }
}

/// Floats that start on a cache line, so that no register of weights is read across two.
#[derive(Default)]
struct Lined {
    d: Vec<f32>,
    skip: usize,
}

impl Lined {
    fn new(len: usize) -> Lined {
        let d = vec![0f32; len + 15];
        let skip = d.as_ptr().align_offset(64).min(15);
        Lined { d, skip }
    }
}

impl std::ops::Deref for Lined {
    type Target = [f32];
    fn deref(&self) -> &[f32] {
        &self.d[self.skip..self.skip + self.d.len().saturating_sub(15)]
    }
}

impl std::ops::DerefMut for Lined {
    fn deref_mut(&mut self) -> &mut [f32] {
        let len = self.d.len().saturating_sub(15);
        &mut self.d[self.skip..self.skip + len]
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
    w: Lined,
    /// One per output channel, with zeros up to a multiple of 16.
    b: Vec<f32>,
    /// The same weights for [`Conv::listed_row`], with the outputs in groups of `group` floats
    /// (48 or fewer, which is 6 registers of AVX2): per row of taps and group, per tap and input
    /// channel, the group. So the weights one pass reads lie together.
    by_input: Lined,
    group: usize,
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
        let mut p = Lined::new(blocks * taps * c_in * LANE);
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
        Some(Conv { side, step, c_in, c_out, w: p, b, by_input: Lined::default(), group: 0 })
    }

    /// With the weights [`Conv::listed_row`] reads. For [`Step::Same`] only.
    pub(crate) fn listed(mut self) -> Conv {
        assert!(self.step == Step::Same);
        let (os, side) = (self.b.len(), self.side);
        let groups = os.div_ceil(48);
        self.group = (os / groups).next_multiple_of(LANE);
        let (group, per) = (self.group, self.c_in * self.group);
        self.by_input = Lined::new(side * groups * side * per);
        for o in 0..os {
            for k in 0..side * side * self.c_in {
                let (t, i) = (k / self.c_in, k % self.c_in);
                let to = ((t / side * groups + o / group) * side + t % side) * per + i * group + o % group;
                self.by_input[to] = self.w[(o / LANE * side * side * self.c_in + k) * LANE + o % LANE];
            }
        }
        self
    }

    /// What a channel counts for in the [`Lists`] it reads.
    pub(crate) fn scale(&self) -> usize {
        self.group
    }

    /// Floats per pixel of what it writes.
    pub(crate) fn stride(&self) -> usize {
        self.b.len()
    }

    /// Channels it writes: the first of those floats.
    pub(crate) fn outputs(&self) -> usize {
        self.c_out
    }

    /// Channels it reads.
    #[cfg(feature = "gpu")]
    pub(crate) fn inputs(&self) -> usize {
        self.c_in
    }

    /// Pixels of its window.
    #[cfg(feature = "gpu")]
    pub(crate) fn taps(&self) -> usize {
        self.side * self.side
    }

    /// What input `i` of the window's pixel `t` counts for in output `o`; not for [`Step::Double`].
    #[cfg(feature = "gpu")]
    pub(crate) fn weight(&self, o: usize, t: usize, i: usize) -> f32 {
        self.w[((o / LANE * self.side * self.side + t) * self.c_in + i) * LANE + o % LANE]
    }

    #[cfg(feature = "gpu")]
    pub(crate) fn bias(&self, o: usize) -> f32 {
        self.b[o]
    }

    pub(crate) fn run(&self, x: &Map) -> Map {
        self.run_at(Level::here(), x)
    }

    fn run_at(&self, level: Level, x: &Map) -> Map {
        debug_assert_eq!(x.c, self.c_in);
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
                for (y, row) in out.d.chunks_exact_mut((x.w * out.stride).max(1)).enumerate() {
                    self.row(level, &self.w, from, y * pw * s, s, &taps, row);
                }
                out
            }
            Step::Halve => {
                let mut out = Map::new(x.w / 2, x.h / 2, self.c_out);
                let taps = [0, s, x.w * s, (x.w + 1) * s];
                for (y, row) in out.d.chunks_exact_mut((out.w * out.stride).max(1)).enumerate() {
                    self.row(level, &self.w, &x.d, 2 * y * x.w * s, 2 * s, &taps, row);
                }
                out
            }
            Step::Double => {
                let mut out = Map::new(x.w * 2, x.h * 2, self.c_out);
                let (per, os) = (self.w.len() / 4, out.stride);
                let mut row = vec![0f32; x.w * os];
                for t in 0..4 {
                    for y in 0..x.h {
                        self.row(level, &self.w[t * per..(t + 1) * per], &x.d, y * x.w * s, s, &[0], &mut row);
                        let to = &mut out.d[((2 * y + t / 2) * out.w + t % 2) * os..];
                        for (px, v) in row.chunks_exact(os).enumerate() {
                            to[2 * px * os..][..os].copy_from_slice(v);
                        }
                    }
                }
                out
            }
        }
    }

    /// Row `y` of a 3×3 or 1×1 convolution over a whole field.
    pub(crate) fn same_row(&self, level: Level, from: &Field, y: usize, out: &mut [f32]) {
        let (s, pw) = (from.s, from.w + 2);
        assert!(self.step == Step::Same && y < from.h && self.c_in <= s);
        if self.side == 1 {
            return self.row(level, &self.w, &from.d, from.at(0, y), s, &[0], &mut out[..from.w * self.b.len()]);
        }
        assert!(self.side == 3);
        let taps: [usize; 9] = std::array::from_fn(|t| (t / 3 * pw + t % 3) * s);
        self.row(level, &self.w, &from.d, y * pw * s, s, &taps, &mut out[..from.w * self.b.len()]);
    }

    /// Row `y` of the half-size picture of a [`Step::Halve`].
    pub(crate) fn halve_row(&self, level: Level, from: &Field, y: usize, out: &mut [f32]) {
        let (s, pw) = (from.s, from.w + 2);
        assert!(self.step == Step::Halve && self.side == 2 && 2 * y + 1 < from.h && self.c_in <= s);
        let taps = [0, s, pw * s, (pw + 1) * s];
        self.row(level, &self.w, &from.d, from.at(0, 2 * y), 2 * s, &taps, &mut out[..from.w / 2 * self.b.len()]);
    }

    /// One row of outputs, [`Conv::stride`] apart and as many as `out` holds:
    /// `bias + Σ taps Σ channels weight · from[base + x · gap + tap + channel]`.
    #[allow(clippy::too_many_arguments)]
    fn row(&self, level: Level, weights: &[f32], from: &[f32], base: usize, gap: usize, taps: &[usize], out: &mut [f32]) {
        match level {
            // SAFETY: the level says the processor has these.
            #[cfg(target_arch = "x86_64")]
            Level::Wide => unsafe { self.row_wide(weights, from, base, gap, taps, out) },
            #[cfg(target_arch = "x86_64")]
            Level::Fma => unsafe { self.row_fma(weights, from, base, gap, taps, out) },
            _ => self.row_as::<0>(weights, from, base, gap, taps, out),
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx512f")]
    unsafe fn row_wide(&self, weights: &[f32], from: &[f32], base: usize, gap: usize, taps: &[usize], out: &mut [f32]) {
        self.row_as::<2>(weights, from, base, gap, taps, out)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,fma")]
    unsafe fn row_fma(&self, weights: &[f32], from: &[f32], base: usize, gap: usize, taps: &[usize], out: &mut [f32]) {
        self.row_as::<1>(weights, from, base, gap, taps, out)
    }

    /// `HOW`: 0 plain, 1 AVX2 and FMA, 2 AVX-512.
    #[inline(always)]
    fn row_as<const HOW: u8>(&self, weights: &[f32], from: &[f32], base: usize, gap: usize, taps: &[usize], out: &mut [f32]) {
        let os = self.b.len();
        let (n, per) = (out.len() / os, self.c_in * LANE);
        assert!(out.len() == n * os && weights.len() == os / LANE * taps.len() * per);
        let all = (taps.len() * per).max(1);
        let mut block = 0;
        while block * LANE < os {
            // AVX-512 has the registers for 32 outputs of 12 pixels, and needs them: a register
            // filled with one input is then used twice.
            let pair = HOW == 2 && (block + 2) * LANE <= os;
            let width = if pair { 2 } else { 1 };
            // As many taps at a time as keep their weights near; the sums wait in `out` between.
            let some = (NEAR / (per * width)).clamp(1, taps.len().max(1));
            let out = &mut out[block * LANE..];
            for (pass, taps) in taps.chunks(some).enumerate() {
                let of = |block: usize| &weights[block * all + pass * some * per..][..taps.len() * per];
                let bias = (pass == 0).then(|| &self.b[block * LANE..]);
                let job = Job { w: of(block), from, gap, taps, c_in: self.c_in, bias, os };
                if pair {
                    let w = of(block + 1);
                    let x = job.run::<HOW, 12, 32>(w, base, out, 0, n);
                    let x = job.run::<HOW, 4, 32>(w, base, out, x, n);
                    job.run::<HOW, 1, 32>(w, base, out, x, n);
                    continue;
                }
                let x = if HOW == 2 { job.run::<HOW, 12, LANE>(&[], base, out, 0, n) } else { 0 };
                let x = job.run::<HOW, 6, LANE>(&[], base, out, x, n);
                let x = job.run::<HOW, 2, LANE>(&[], base, out, x, n);
                job.run::<HOW, 1, LANE>(&[], base, out, x, n);
            }
            block += width;
        }
    }

    /// One row of a 3×3 convolution that reads `lists` in place of a map: `at` is the list of
    /// the pixel up and left of the first output, in the first column of the grid, and the
    /// outputs are [`Conv::stride`] apart, as many as `out` holds.
    pub(crate) fn listed_row(&self, level: Level, lists: &Lists, at: usize, out: &mut [f32]) {
        let (os, side, pw, group) = (self.b.len(), self.side, lists.pw, self.group);
        let (n, per) = (out.len() / os, self.c_in * group);
        assert!(out.len() == n * os && n > 0 && group > 0 && self.by_input.len() == side * os.div_ceil(group) * side * per);
        // Every entry points at the weights of one input channel in a column that is there,
        // and every pixel read is there.
        assert!(lists.scale == group && lists.c == self.c_in && at.is_multiple_of(pw) && n + side - 1 <= pw);
        assert!(at + (side - 1) * pw + n + side - 1 <= lists.n && lists.start[lists.n] as usize <= lists.vals.len());
        match level {
            // SAFETY: the level says the processor has these; the lines above checked the rest.
            #[cfg(target_arch = "x86_64")]
            Level::Wide => unsafe { x86::listed_row_wide(self, lists, at, out) },
            #[cfg(target_arch = "x86_64")]
            Level::Fma => unsafe { x86::listed_row_fma(self, lists, at, out) },
            _ => {
                for (x, px) in out.chunks_exact_mut(os).enumerate() {
                    px.copy_from_slice(&self.b);
                    for (ty, w) in self.by_input.chunks_exact(os.div_ceil(group) * side * per).enumerate() {
                        let src = at + ty * pw + x;
                        for e in lists.start[src] as usize..lists.start[src + side] as usize {
                            let (v, at) = (lists.vals[e], lists.at[e] as usize - x * per);
                            for (px, w) in px.chunks_mut(group).zip(w.chunks_exact(side * per)) {
                                px.iter_mut().zip(&w[at..]).for_each(|(a, w)| *a += v * w);
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Some taps of one block of 16 outputs, along a row.
struct Job<'a> {
    w: &'a [f32],
    from: &'a [f32],
    gap: usize,
    taps: &'a [usize],
    c_in: usize,
    /// What the sums start from; `None` when they are in the row already.
    bias: Option<&'a [f32]>,
    os: usize,
}

impl Job<'_> {
    /// Pixels `x..n`, `N` at a time while that many are left; returns the first not done.
    /// With `L` 32 the next block of 16 outputs as well, whose weights are `next`.
    #[inline(always)]
    #[cfg_attr(not(target_arch = "x86_64"), allow(unused_variables))]
    fn run<const HOW: u8, const N: usize, const L: usize>(&self, next: &[f32], base: usize, out: &mut [f32], mut x: usize, n: usize) -> usize {
        assert!(n == 0 || (n - 1) * self.os + L <= out.len());
        assert!(self.bias.is_none_or(|b| b.len() >= L));
        while x + N <= n {
            let at = base + x * self.gap;
            #[cfg(target_arch = "x86_64")]
            if HOW != 0 {
                let (bias, sums) = (self.bias.map(|b| b.as_ptr()), out[x * self.os..].as_mut_ptr());
                // SAFETY: only `Conv::row_wide` and `Conv::row_fma` ask for these, on a
                // processor that has them; `N` times `L` sums `os` apart are in `out`, and `L`
                // biases, by the lines above.
                unsafe {
                    match (HOW, L) {
                        (2, 32) => x86::kernel_pair::<N>(self.w, next, self.from, at, self.gap, self.taps, self.c_in, bias, sums, self.os),
                        (2, _) => x86::kernel_wide::<N>(self.w, self.from, at, self.gap, self.taps, self.c_in, bias, sums, self.os),
                        _ => x86::kernel_fma::<N>(self.w, self.from, at, self.gap, self.taps, self.c_in, bias, sums, self.os),
                    }
                }
                x += N;
                continue;
            }
            let mut acc = [[0f32; LANE]; N];
            for (i, a) in acc.iter_mut().enumerate() {
                a.copy_from_slice(match self.bias {
                    Some(b) => &b[..LANE],
                    None => &out[(x + i) * self.os..][..LANE],
                });
            }
            kernel(self.w, self.from, at, self.gap, self.taps, self.c_in, acc.as_flattened_mut());
            for (i, a) in acc.iter().enumerate() {
                out[(x + i) * self.os..][..LANE].copy_from_slice(a);
            }
            x += N;
        }
        x
    }
}

/// As many pixels as `acc` has sixteens, `gap` floats apart in the input: every tap's every
/// input channel times its 16 weights, added to `acc` in that order.
#[inline(always)]
fn kernel(w: &[f32], from: &[f32], base: usize, gap: usize, taps: &[usize], c_in: usize, acc: &mut [f32]) {
    let n = acc.len() / LANE;
    assert!(w.len() >= taps.len() * c_in * LANE && n > 0);
    for (t, tap) in taps.iter().enumerate() {
        let w = &w[t * c_in * LANE..(t + 1) * c_in * LANE];
        // One checked slice covers every read of this tap.
        let src = &from[base + tap..base + tap + (n - 1) * gap + c_in];
        for (i, w) in w.chunks_exact(LANE).enumerate() {
            for (n, a) in acc.chunks_exact_mut(LANE).enumerate() {
                let v = src[n * gap + i];
                a.iter_mut().zip(w).for_each(|(a, w)| *a += v * w);
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::{Conv, Lists, LANE};
    use std::arch::x86_64::*;
    use std::ops::Range;

    /// [`super::kernel`] for `N` pixels, with fused multiply-adds, and certain to keep its sums
    /// in registers: the compiler puts them back into memory after every weight, which takes
    /// half as long again.
    ///
    /// # Safety
    /// The processor has AVX2 and FMA; `sums` are 16 floats for each of `N` pixels, `os` apart,
    /// and `bias`, what they start from in place of what is there, 16 floats.
    #[target_feature(enable = "avx2,fma")]
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn kernel_fma<const N: usize>(
        w: &[f32],
        from: &[f32],
        base: usize,
        gap: usize,
        taps: &[usize],
        c_in: usize,
        bias: Option<*const f32>,
        sums: *mut f32,
        os: usize,
    ) {
        let mut acc = [[_mm256_setzero_ps(); 2]; N];
        for (n, a) in acc.iter_mut().enumerate() {
            let from = bias.unwrap_or(sums.add(n * os));
            *a = [_mm256_loadu_ps(from), _mm256_loadu_ps(from.add(8))];
        }
        for (t, tap) in taps.iter().enumerate() {
            // These two slices are checked here and cover every read below.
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
        for (n, a) in acc.iter().enumerate() {
            _mm256_storeu_ps(sums.add(n * os), a[0]);
            _mm256_storeu_ps(sums.add(n * os + 8), a[1]);
        }
    }

    /// [`kernel_fma`] with sixteen channels to a register.
    ///
    /// # Safety
    /// As [`kernel_fma`], with AVX-512.
    #[target_feature(enable = "avx512f")]
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn kernel_wide<const N: usize>(
        w: &[f32],
        from: &[f32],
        base: usize,
        gap: usize,
        taps: &[usize],
        c_in: usize,
        bias: Option<*const f32>,
        sums: *mut f32,
        os: usize,
    ) {
        let mut acc = [_mm512_setzero_ps(); N];
        for (n, a) in acc.iter_mut().enumerate() {
            *a = _mm512_loadu_ps(bias.unwrap_or(sums.add(n * os)));
        }
        for (t, tap) in taps.iter().enumerate() {
            let w = &w[t * c_in * LANE..(t + 1) * c_in * LANE];
            let src = &from[base + tap..base + tap + (N - 1) * gap + c_in];
            for i in 0..c_in {
                let k = _mm512_loadu_ps(w.as_ptr().add(i * LANE));
                for (n, a) in acc.iter_mut().enumerate() {
                    *a = _mm512_fmadd_ps(_mm512_set1_ps(*src.get_unchecked(n * gap + i)), k, *a);
                }
            }
        }
        for (n, a) in acc.iter().enumerate() {
            _mm512_storeu_ps(sums.add(n * os), *a);
        }
    }

    /// [`kernel_wide`] for two blocks of 16 outputs at once, the second with the weights `w1`.
    ///
    /// # Safety
    /// As [`kernel_fma`], with AVX-512 and 32 floats.
    #[target_feature(enable = "avx512f")]
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn kernel_pair<const N: usize>(
        w0: &[f32],
        w1: &[f32],
        from: &[f32],
        base: usize,
        gap: usize,
        taps: &[usize],
        c_in: usize,
        bias: Option<*const f32>,
        sums: *mut f32,
        os: usize,
    ) {
        let mut acc = [[_mm512_setzero_ps(); 2]; N];
        for (n, a) in acc.iter_mut().enumerate() {
            let from = bias.unwrap_or(sums.add(n * os));
            *a = [_mm512_loadu_ps(from), _mm512_loadu_ps(from.add(LANE))];
        }
        for (t, tap) in taps.iter().enumerate() {
            let (w0, w1) = (&w0[t * c_in * LANE..(t + 1) * c_in * LANE], &w1[t * c_in * LANE..(t + 1) * c_in * LANE]);
            let src = &from[base + tap..base + tap + (N - 1) * gap + c_in];
            for i in 0..c_in {
                let (k0, k1) = (_mm512_loadu_ps(w0.as_ptr().add(i * LANE)), _mm512_loadu_ps(w1.as_ptr().add(i * LANE)));
                for (n, a) in acc.iter_mut().enumerate() {
                    let v = _mm512_set1_ps(*src.get_unchecked(n * gap + i));
                    *a = [_mm512_fmadd_ps(v, k0, a[0]), _mm512_fmadd_ps(v, k1, a[1])];
                }
            }
        }
        for (n, a) in acc.iter().enumerate() {
            _mm512_storeu_ps(sums.add(n * os), a[0]);
            _mm512_storeu_ps(sums.add(n * os + LANE), a[1]);
        }
    }

    /// For each set of eight lanes, those lanes first: what `vpermps` needs to bring them to
    /// the front.
    static FRONT: [[u8; 8]; 256] = {
        let mut t = [[0u8; 8]; 256];
        let mut m = 0;
        while m < 256 {
            let (mut n, mut l) = (0, 0);
            while l < 8 {
                if m >> l & 1 == 1 {
                    t[m][n] = l as u8;
                    n += 1;
                }
                l += 1;
            }
            m += 1;
        }
        t
    };

    /// The values of one pixel that are not zero or below, and where they are (`first` and
    /// `scale` more for every channel), from entry `e` on; returns the entry after them.
    ///
    /// # Safety
    /// The processor has AVX2, and `at` and `vals` have room for `px.len() + 8` entries
    /// from `e`.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn keep_fma(px: &[f32], first: usize, scale: usize, at: &mut [u32], vals: &mut [f32], mut e: usize) -> usize {
        let step = _mm256_set1_epi32(scale as i32);
        let mut here = _mm256_add_epi32(_mm256_mullo_epi32(_mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7), step), _mm256_set1_epi32(first as i32));
        let step = _mm256_slli_epi32(step, 3);
        let mut i = 0;
        while i < px.len() {
            let v = if px.len() - i >= 8 {
                _mm256_loadu_ps(px.as_ptr().add(i))
            } else {
                let mut lanes = [0f32; 8];
                lanes[..px.len() - i].copy_from_slice(&px[i..]);
                _mm256_loadu_ps(lanes.as_ptr())
            };
            // Not below or equal: above zero, or not a number.
            let m = _mm256_movemask_ps(_mm256_cmp_ps(v, _mm256_setzero_ps(), _CMP_NLE_UQ)) as usize;
            let front = _mm256_cvtepu8_epi32(_mm_loadl_epi64(FRONT[m].as_ptr().cast()));
            _mm256_storeu_ps(vals.as_mut_ptr().add(e), _mm256_permutevar8x32_ps(v, front));
            _mm256_storeu_si256(at.as_mut_ptr().add(e).cast(), _mm256_permutevar8x32_epi32(here, front));
            e += m.count_ones() as usize;
            here = _mm256_add_epi32(here, step);
            i += 8;
        }
        e
    }

    /// [`keep_fma`], sixteen at a time.
    ///
    /// # Safety
    /// The processor has AVX-512, and `at` and `vals` have room for `px.len() + 16` entries
    /// from `e`.
    #[target_feature(enable = "avx512f")]
    pub(super) unsafe fn keep_wide(px: &[f32], first: usize, scale: usize, at: &mut [u32], vals: &mut [f32], mut e: usize) -> usize {
        let step = _mm512_set1_epi32(scale as i32);
        let lanes = _mm512_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
        let mut here = _mm512_add_epi32(_mm512_mullo_epi32(lanes, step), _mm512_set1_epi32(first as i32));
        let step = _mm512_slli_epi32(step, 4);
        let mut i = 0;
        while i < px.len() {
            let n = (px.len() - i).min(16);
            let v = _mm512_maskz_loadu_ps((1u32 << n).wrapping_sub(1) as u16, px.as_ptr().add(i));
            let m = _mm512_cmp_ps_mask(v, _mm512_setzero_ps(), _CMP_NLE_UQ);
            _mm512_storeu_ps(vals.as_mut_ptr().add(e), _mm512_maskz_compress_ps(m, v));
            _mm512_storeu_si512(at.as_mut_ptr().add(e).cast(), _mm512_maskz_compress_epi32(m, here));
            e += m.count_ones() as usize;
            here = _mm512_add_epi32(here, step);
            i += 16;
        }
        e
    }

    /// Pixels at a time in [`Conv::listed_row`] before going on to the next taps: few enough
    /// that their sums stay near.
    const SOME: usize = 24;
    /// Floats of weights one pass may use: 28 KiB, which is the three taps of a row for 48
    /// channels and one tap for more.
    const NEAR: usize = 7168;

    macro_rules! listed {
        ($name:ident, $row:ident, $feature:literal, $lanes:literal, $zero:ident, $load:ident, $set:ident, $fma:ident, $store:ident,
         [$(($r:literal, $p:literal))*]) => {
            /// Some taps of one row of the window, for `R` registers of the outputs of the
            /// pixels `xs`, `P` pixels side by side. Each pixel goes down its own run of
            /// entries; they take turns while all have entries left, which keeps `P · R` sums
            /// in flight.
            ///
            /// `row` is the list of the first column in the row the taps read, `taps` which of
            /// its taps, `w` the weights of the row's first tap, `bias` what the sums start
            /// from (or they are in `out` already), `out` the first of the outputs of pixel 0.
            ///
            /// # Safety
            /// The processor has the feature; `Conv::listed_row` checked the lists, and the
            /// caller that `w`, `bias` and `out` hold `R` registers per pixel and channel.
            #[target_feature(enable = $feature)]
            #[allow(clippy::too_many_arguments)]
            unsafe fn $name<const P: usize, const R: usize>(
                lists: &Lists,
                row: usize,
                taps: Range<usize>,
                w: *const f32,
                per: usize,
                bias: Option<*const f32>,
                out: *mut f32,
                os: usize,
                xs: Range<usize>,
            ) {
                let (start, at, vals) = (lists.start.as_ptr(), lists.at.as_ptr(), lists.vals.as_ptr());
                let mut x = xs.start;
                while x < xs.end {
                    let some = P.min(xs.end - x);
                    let mut acc = [[$zero(); R]; P];
                    let (mut first, mut len, mut from) = ([0usize; P], [0usize; P], [w; P]);
                    for p in 0..some {
                        for (r, a) in acc[p].iter_mut().enumerate() {
                            *a = match bias {
                                Some(b) => $load(b.add(r * $lanes)),
                                None => $load(out.add((x + p) * os + r * $lanes)),
                            };
                        }
                        first[p] = *start.add(row + x + p + taps.start) as usize;
                        len[p] = *start.add(row + x + p + taps.end) as usize - first[p];
                        // An entry of column x + p + tap is `tap · per` and its channel's
                        // place past this.
                        from[p] = w.wrapping_sub((x + p) * per);
                    }
                    let all = len.iter().fold(usize::MAX, |a, b| a.min(*b));
                    for i in 0..all {
                        for (p, a) in acc.iter_mut().enumerate() {
                            let e = first[p] + i;
                            let (v, w) = ($set(*vals.add(e)), from[p].wrapping_add(*at.add(e) as usize));
                            for (r, a) in a.iter_mut().enumerate() {
                                *a = $fma(v, $load(w.add(r * $lanes)), *a);
                            }
                        }
                    }
                    for (p, a) in acc.iter_mut().enumerate() {
                        for e in first[p] + all..first[p] + len[p] {
                            let (v, w) = ($set(*vals.add(e)), from[p].wrapping_add(*at.add(e) as usize));
                            for (r, a) in a.iter_mut().enumerate() {
                                *a = $fma(v, $load(w.add(r * $lanes)), *a);
                            }
                        }
                    }
                    for (p, a) in acc.iter().enumerate().take(some) {
                        for (r, a) in a.iter().enumerate() {
                            $store(out.add((x + p) * os + r * $lanes), *a);
                        }
                    }
                    x += some;
                }
            }

            /// [`Conv::listed_row`]: a few pixels, one group of outputs, and as many taps of
            /// one row at a time as keep their weights near.
            ///
            /// # Safety
            /// The processor has the feature, and `Conv::listed_row` checked the lists.
            #[target_feature(enable = $feature)]
            pub(super) unsafe fn $row(k: &Conv, lists: &Lists, at: usize, out: &mut [f32]) {
                let (os, side, group) = (k.b.len(), k.side, k.group);
                let (n, per, groups) = (out.len() / os, k.c_in * group, os.div_ceil(group));
                let taps = if side * per <= NEAR { side } else { 1 };
                for x in (0..n).step_by(SOME) {
                    let xs = x..(x + SOME).min(n);
                    for g in 0..groups {
                        let (bias, out) = (k.b.as_ptr().add(g * group), out.as_mut_ptr().add(g * group));
                        for ty in 0..side {
                            let w = k.by_input.as_ptr().add((ty * groups + g) * side * per);
                            for tx in (0..side).step_by(taps) {
                                let bias = (ty == 0 && tx == 0).then_some(bias);
                                let (row, taps) = (at + ty * lists.pw, tx..tx + taps);
                                match (os - g * group).min(group) / $lanes {
                                    $($r => $name::<$p, $r>(lists, row, taps, w, per, bias, out, os, xs.clone()),)*
                                    _ => unreachable!("groups are of 48 floats or fewer"),
                                }
                            }
                        }
                    }
                }
            }
        };
    }
    listed!(listed_fma, listed_row_fma, "avx2,fma", 8, _mm256_setzero_ps, _mm256_loadu_ps, _mm256_set1_ps, _mm256_fmadd_ps, _mm256_storeu_ps,
        [(6, 2) (4, 3) (2, 4)]);
    listed!(listed_wide, listed_row_wide, "avx512f", 16, _mm512_setzero_ps, _mm512_loadu_ps, _mm512_set1_ps, _mm512_fmadd_ps, _mm512_storeu_ps,
        [(3, 4) (2, 4) (1, 4)]);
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
                let mut p = plain(step, side, ci, co, w, b, &mut x);
                let mut fused: Option<Map> = None;
                for level in Level::all() {
                    let mut a = conv.run_at(level, &x);
                    assert_eq!((a.w, a.h, a.c), (p.w, p.h, p.c));
                    for y in 0..a.h {
                        for px in 0..a.w {
                            for (u, v) in a.at(px, y).iter().zip(p.at(px, y).iter()) {
                                assert!((u - v).abs() < 1e-4, "{level:?}: {u} {v}");
                            }
                        }
                    }
                    // With fused multiply-adds the bits are the same, eight or sixteen at a time.
                    if level != Level::Plain {
                        assert!(fused.replace(a.clone()).is_none_or(|f| f.d == a.d), "{level:?} {ci} {co}");
                    }
                }
            }
        }
        assert!(Conv::new(Step::Same, 3, 4, 4, &[0.0; 3], &[0.0; 4]).is_none());
    }

    #[test]
    fn a_convolution_reads_lists_as_it_reads_the_map() {
        let same = |a: &[f32], b: &[f32]| a.iter().zip(b).all(|(a, b)| a == b || (a.is_nan() && b.is_nan()));
        // Widths that leave pixels over for every count the rows take at once.
        for (ci, co, w, h) in [(48, 48, 49, 5), (5, 12, 7, 3), (56, 56, 26, 4), (33, 100, 13, 4), (96, 96, 9, 3), (128, 130, 5, 3), (20, 16, 1, 1)] {
            let r = crate::noise::tests::normals(9 * ci * co + co + w * h * ci, 31);
            let conv = Conv::new(Step::Same, 3, ci, co, &r[..9 * ci * co], &r[9 * ci * co..][..co]).unwrap().listed();
            // As a ReLU leaves it: most of it zero, of either sign; and something that is no number.
            let mut x = Field::new(w, h, ci);
            for y in 0..h {
                let from = &r[9 * ci * co + co + y * w * ci..][..w * ci];
                for (px, v) in x.row(y).chunks_exact_mut(ci.next_multiple_of(16)).zip(from.chunks_exact(ci)) {
                    px[..ci].iter_mut().zip(v).for_each(|(p, v)| *p = if *v > 0.8 { *v } else if *v > 0.0 { 0.0 } else { -0.0 });
                }
            }
            if w > 2 {
                let at = x.at(2, h / 2);
                x.d[at + ci / 2] = f32::NAN;
            }
            let (os, pw) = (conv.stride(), w + 2);
            let mut fused: Option<Vec<f32>> = None;
            for level in Level::all() {
                let mut lists = Lists::default();
                // Twice, the second time over what the first left behind.
                for _ in 0..2 {
                    lists.begin(pw, h + 2, ci, conv.scale());
                    lists.empty(pw + 1);
                    for y in 0..h {
                        let row = x.row(y).to_vec();
                        lists.push(level, &row, x.s);
                        lists.empty(2);
                    }
                    lists.empty(pw - 1);
                }
                // Of all the grid, its empty border included.
                assert!(lists.filled() > 0.01 && lists.filled() < 0.3, "{}", lists.filled());
                let (mut whole, mut listed) = (vec![0f32; w * h * os], vec![1f32; w * h * os]);
                for y in 0..h {
                    conv.same_row(level, &x, y, &mut whole[y * w * os..(y + 1) * w * os]);
                    conv.listed_row(level, &lists, y * pw, &mut listed[y * w * os..(y + 1) * w * os]);
                }
                assert!(same(&whole, &listed), "{level:?} {ci} {co}");
                assert!(whole.iter().any(|v| v.is_nan()) == (w > 2) && whole.iter().any(|v| *v != 0.0));
                if level != Level::Plain {
                    assert!(fused.replace(whole.clone()).is_none_or(|f| same(&f, &whole)), "{level:?} {ci} {co}");
                }
            }
        }
    }
}
#[cfg(test)]
mod speed {
    use super::*;

    /// `cargo test --release -p chairphoto-rawdev --lib conv_speed -- --ignored --nocapture`:
    /// multiply-adds per second of the two kinds of row, at the three sizes of the Bayer
    /// network, for every level this processor has.
    #[test]
    #[ignore]
    fn conv_speed() {
        for (c, n) in [(16, 12), (32, 12), (48, 12), (48, 48), (48, 192), (96, 96), (128, 48)] {
            let r = crate::noise::tests::normals(9 * c * c + c + n * n * c, 5);
            let k = Conv::new(Step::Same, 3, c, c, &r[..9 * c * c].iter().map(|v| v * 0.01).collect::<Vec<_>>(), &r[9 * c * c..][..c]).unwrap().listed();
            let mut x = Field::new(n, n, c);
            for y in 0..n {
                x.row(y).copy_from_slice(&r[9 * c * c + c + y * n * c..][..n * c]);
            }
            let mut row = vec![0f32; n * c];
            for level in Level::all() {
                let time = |f: &mut dyn FnMut()| {
                    // The best of seven: the machine is shared.
                    let best = (0..7).map(|_| {
                        let t = std::time::Instant::now();
                        f();
                        t.elapsed().as_secs_f64()
                    });
                    (n * n * 9 * c * c) as f64 / 1e9 / best.fold(f64::MAX, f64::min)
                };
                let whole = time(&mut || (0..n).for_each(|y| k.same_row(level, &x, y, std::hint::black_box(&mut row))));
                print!("{c} channels, {level:?}: whole {whole:.1} GMAC/s; listed");
                // What is above a threshold of the same picture, as a ReLU would leave it.
                for cut in [1.5f32, 0.5, -0.5] {
                    let mut lists = Lists::default();
                    let pw = n + 2;
                    lists.begin(pw, n + 2, c, k.scale());
                    lists.empty(pw + 1);
                    for y in 0..n {
                        let kept: Vec<f32> = x.row(y).iter().map(|v| (v - cut).max(0.0)).collect();
                        lists.push(level, &kept, c);
                        lists.empty(2);
                    }
                    lists.empty(pw - 1);
                    let filled = lists.filled();
                    let listed = time(&mut || (0..n).for_each(|y| k.listed_row(level, &lists, y * pw, std::hint::black_box(&mut row))));
                    print!(" {:.1} at {:.0} %", listed * filled, 100.0 * filled);
                }
                println!();
            }
        }
    }
}

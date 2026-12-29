//! What the search believes after each round, and which photos it shows next.
//!
//! **Belief.** Every photo carries the odds that it is the one the person has in mind. A tap
//! is read as a choice: "of these, this one is closest to mine". For every photo in the
//! library we ask how likely that tap would be *if that photo were the one*, and multiply its
//! odds by the answer ([`Belief::answer`]). The odds of a choice follow the likeness of the
//! pictures (a softmax with [`Tuning::sharp`]), with a floor for a tap that was a mistake
//! ([`Tuning::slip`]), so one wrong tap costs a round or two and never the photo.
//!
//! **The next photos** ([`Belief::next`]) are the ones whose answer teaches most: the search
//! imagines each likely photo as the target and adds, one tile at a time, the photo that makes
//! the expected answer most telling. A tile that is itself likely to be the target counts for
//! more ([`Tuning::found`]), which moves the choice from "different from each other" in the
//! first round to "the likeliest" in the last without a switch between the two.
//!
//! No I/O and no photo ids here: rows of [`Vectors`].

use super::rounds::Answer;
use super::vectors::Vectors;
use rayon::prelude::*;

/// How many photos a round shows.
pub const SHOWN: usize = 12;
/// The most a round can be asked to show ([`Tuning::tiles`]).
pub const MOST_SHOWN: usize = 32;

/// "Still possible" is the likeliest photos that together hold this share of the odds.
pub const POSSIBLE: f64 = 0.95;

/// The numbers of the model of a person tapping. The defaults were fitted on, and are measured
/// by, `crates/core/examples/find_rounds.rs`; see `docs/find-by-pointing.md`.
#[derive(Clone, Debug)]
pub struct Tuning {
    /// How many photos a round shows, at most [`MOST_SHOWN`].
    pub tiles: usize,
    /// How decisively the likeness of two pictures decides a tap.
    pub sharp: f32,
    /// The share of taps that say nothing.
    pub slip: f32,
    /// Marks of one round repeat each other: `n` of them count as much as `n` to the power of
    /// one minus this would, each on its own.
    pub echo: f32,
    /// A photo less like all of those shown than this is one where a person says "none is close".
    pub close: f32,
    /// How many times more than its own surprise a tile's chance of being the target counts.
    pub found: f32,
    /// How many photos stand for the whole belief while the next ones are chosen.
    pub sample: usize,
    /// How many photos compete for the next places.
    pub candidates: usize,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning { tiles: SHOWN, sharp: 10.0, slip: 0.03, echo: 0.3, close: 0.5, found: 3.0, sample: 400, candidates: 200 }
    }
}

/// A small, seeded source of chance (SplitMix64): the same search answered the same way shows
/// the same photos.
#[derive(Clone, Debug)]
pub struct Chance(u64);

impl Chance {
    pub fn new(seed: u64) -> Self {
        Chance(seed)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// In `[0, 1)`.
    pub fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// In `0..n`; `n` must not be 0.
    pub fn below(&mut self, n: usize) -> usize {
        ((self.unit() * n as f64) as usize).min(n - 1)
    }
}

/// The odds of every photo, as logarithms with no common scale; minus infinity is ruled out.
#[derive(Clone, Debug)]
pub struct Belief {
    log: Vec<f32>,
}

/// The odds of the photos a search still allows, on one scale: the largest is 1.
pub struct Odds {
    odds: Vec<f32>,
    total: f64,
}

impl Belief {
    /// Before the first round: any photo.
    pub fn even(photos: usize) -> Self {
        Belief { log: vec![0.0; photos] }
    }

    /// Starting from a photo that is like the one meant.
    pub fn like(vectors: &Vectors, row: usize, tuning: &Tuning) -> Self {
        let mut belief = Belief::even(vectors.len());
        vectors.for_each(&[row], &mut belief.log, |_, alike, log| *log = tuning.sharp * alike[0]);
        belief
    }

    pub fn len(&self) -> usize {
        self.log.len()
    }

    pub fn is_empty(&self) -> bool {
        self.log.is_empty()
    }

    /// It is not the photo at `row`.
    pub fn rule_out(&mut self, row: usize) {
        if let Some(log) = self.log.get_mut(row) {
            *log = f32::NEG_INFINITY;
        }
    }

    /// Learn from what was said about one round, `shown`. Nothing tapped and nothing crossed
    /// out is "none of these is close" too. The shown photos themselves are ruled out: the
    /// person looked at them and went on.
    pub fn answer(&mut self, vectors: &Vectors, shown: &[usize], answer: &Answer, tuning: &Tuning) {
        let places = |rows: &[usize]| -> Vec<usize> { rows.iter().filter_map(|r| shown.iter().position(|s| s == r)).collect() };
        let (closer, wrong) = (places(&answer.closer), places(&answer.wrong));
        let none = closer.is_empty() && (answer.none || wrong.is_empty());
        let weight = ((closer.len() + wrong.len()).max(1) as f32).powf(-tuning.echo);
        vectors.for_each(shown, &mut self.log, |_, alike, log| {
            if none {
                let near: f32 = alike.iter().map(|a| quick_exp(tuning.sharp * (a - tuning.close))).sum();
                *log += (tuning.slip + (1.0 - tuning.slip) / (1.0 + near)).ln();
            }
            *log += weight * (choices(alike, &closer, tuning.sharp, tuning.slip) + choices(alike, &wrong, -tuning.sharp, tuning.slip));
        });
        for &s in shown {
            self.rule_out(s);
        }
    }

    /// The odds among the photos `allowed` lets through.
    pub fn odds(&self, allowed: impl Fn(usize) -> bool + Sync) -> Odds {
        let log = |i: usize| if allowed(i) { self.log[i] } else { f32::NEG_INFINITY };
        let top = (0..self.log.len()).into_par_iter().map(log).reduce(|| f32::NEG_INFINITY, f32::max);
        if top == f32::NEG_INFINITY {
            return Odds { odds: vec![0.0; self.log.len()], total: 0.0 };
        }
        let odds: Vec<f32> = (0..self.log.len()).into_par_iter().map(|i| (log(i) - top).exp()).collect();
        let total = odds.iter().map(|&o| o as f64).sum();
        Odds { odds, total }
    }
}

/// The logarithm of how likely it is that `picked` (places in `alike`) were chosen, each
/// against the ones not chosen. A negative `sharp` is a choice of the least alike.
#[inline(always)]
fn choices(alike: &[f32], picked: &[usize], sharp: f32, slip: f32) -> f32 {
    if picked.is_empty() {
        return 0.0;
    }
    let mut weight = [0f32; MOST_SHOWN];
    let weight = &mut weight[..alike.len()];
    let top = alike.iter().map(|a| sharp * a).fold(f32::MIN, f32::max);
    for (w, a) in weight.iter_mut().zip(alike) {
        *w = quick_exp(sharp * a - top);
    }
    let rest: f32 = (0..alike.len()).filter(|i| !picked.contains(i)).map(|i| weight[i]).sum();
    let among = (alike.len() - picked.len() + 1) as f32;
    picked.iter().map(|&p| ((1.0 - slip) * weight[p] / (rest + weight[p]).max(1e-30) + slip / among).ln()).sum()
}

impl Odds {
    /// No photo is left.
    pub fn is_empty(&self) -> bool {
        self.total <= 0.0
    }

    /// Every photo that is not ruled out is as likely as the next.
    pub fn is_level(&self) -> bool {
        self.odds.par_iter().all(|&o| o == 0.0 || o == 1.0)
    }

    /// The photos still in the running: the likeliest first, as many as it takes to hold
    /// `share` of the odds.
    pub fn holding(&self, share: f64) -> Vec<u32> {
        if self.is_empty() {
            return Vec::new();
        }
        // The odds fall over many powers of two; a bucket per eighth of one finds the cut
        // without sorting the library.
        const BUCKETS: usize = 8 * 64;
        let bucket = |o: f32| ((-o.log2() * 8.0) as usize).min(BUCKETS - 1);
        let mut sums = vec![0f64; BUCKETS];
        for &o in self.odds.iter().filter(|&&o| o > 0.0) {
            sums[bucket(o)] += o as f64;
        }
        let want = share * self.total;
        let mut sum = 0.0;
        let cut = sums.iter().position(|s| {
            sum += s;
            sum >= want
        });
        let cut = cut.unwrap_or(BUCKETS - 1);
        let mut rows: Vec<u32> =
            (0..self.odds.len() as u32).filter(|&i| self.odds[i as usize] > 0.0 && bucket(self.odds[i as usize]) <= cut).collect();
        self.likeliest_first(&mut rows);
        let mut sum = 0.0;
        let enough = rows.iter().position(|&i| {
            sum += self.odds[i as usize] as f64;
            sum >= want
        });
        rows.truncate(enough.map_or(rows.len(), |n| n + 1));
        rows
    }

    fn likeliest_first(&self, rows: &mut [u32]) {
        rows.par_sort_unstable_by(|&a, &b| self.odds[b as usize].total_cmp(&self.odds[a as usize]).then(a.cmp(&b)));
    }

    /// The `n` likeliest, likeliest first.
    pub fn likeliest(&self, n: usize) -> Vec<usize> {
        let mut rows: Vec<u32> = (0..self.odds.len() as u32).filter(|&i| self.odds[i as usize] > 0.0).collect();
        if n < rows.len() {
            rows.select_nth_unstable_by(n, |&a, &b| self.odds[b as usize].total_cmp(&self.odds[a as usize]).then(a.cmp(&b)));
            rows.truncate(n);
        }
        self.likeliest_first(&mut rows);
        rows.into_iter().map(|r| r as usize).collect()
    }

    /// About `n` photos drawn by their odds, each with its share of the draw.
    fn draw(&self, n: usize, chance: &mut Chance) -> Vec<(usize, f32)> {
        let step = self.total / n as f64;
        let mut next = chance.unit() * step;
        let mut sum = 0.0;
        let mut drawn = Vec::with_capacity(n);
        for (i, &o) in self.odds.iter().enumerate() {
            sum += o as f64;
            let mut times = 0;
            while sum > next {
                times += 1;
                next += step;
            }
            if times > 0 {
                drawn.push((i, times as f32));
            }
        }
        let all: f32 = drawn.iter().map(|d| d.1).sum();
        drawn.iter_mut().for_each(|d| d.1 /= all);
        drawn
    }

    /// The next photos to show, at most [`Tuning::tiles`]: fewer only when fewer are left.
    pub fn next(&self, vectors: &Vectors, tuning: &Tuning, chance: &mut Chance) -> Vec<usize> {
        if self.is_empty() {
            return Vec::new();
        }
        // The belief, as a few hundred photos drawn by their odds …
        let minds = self.draw(tuning.sample, chance);
        // … and who competes for a place: some of the likeliest, the rest from that draw.
        let mut candidates = self.likeliest((tuning.candidates / 3).max(tuning.tiles));
        let mut pool: Vec<usize> = minds.iter().map(|m| m.0).filter(|i| !candidates.contains(i)).collect();
        while candidates.len() < tuning.candidates && !pool.is_empty() {
            candidates.push(pool.swap_remove(chance.below(pool.len())));
        }
        let pull: Vec<Vec<f32>> = candidates
            .par_iter()
            .map(|&c| minds.iter().map(|&(m, _)| (tuning.sharp * (vectors.alike(c, m) - 1.0)).exp()).collect())
            .collect();
        let mut chosen: Vec<usize> = Vec::with_capacity(tuning.tiles);
        let mut pulled = Pulled { sum: vec![1e-12; minds.len()], logs: vec![0.0; minds.len()] };
        while chosen.len() < tuning.tiles.min(MOST_SHOWN).min(candidates.len()) {
            let worth = |c: usize| {
                let odds = (self.odds[candidates[c]] as f64 / self.total) as f32;
                telling(&minds, &pull, &pulled, &chosen, c, tuning.slip) - tuning.found * odds * odds.max(1e-30).ln()
            };
            let best = (0..candidates.len())
                .into_par_iter()
                .filter(|c| !chosen.contains(c))
                .map(|c| (worth(c), c))
                .reduce(|| (f32::NEG_INFINITY, usize::MAX), |a, b| if b.0 > a.0 || (b.0 == a.0 && b.1 < a.1) { b } else { a });
            let Some(row) = pull.get(best.1) else { break };
            for (m, x) in row.iter().enumerate() {
                pulled.sum[m] += x;
                pulled.logs[m] += x * quick_ln(*x);
            }
            chosen.push(best.1);
        }
        chosen.into_iter().map(|c| candidates[c]).collect()
    }
}

/// What the tiles chosen so far draw from each mind.
struct Pulled {
    /// The sum of the pulls.
    sum: Vec<f32>,
    /// The sum of each pull times its logarithm.
    logs: Vec<f32>,
}

/// How much the answer to a round of `chosen` and `extra` says about which of `minds` is
/// meant, in nats: how varied the answers are over all minds, less how varied they are when
/// the mind is known. `pull[c][m]` is how strongly tile `c` draws a person with photo `m` in
/// mind.
fn telling(minds: &[(usize, f32)], pull: &[Vec<f32>], pulled: &Pulled, chosen: &[usize], extra: usize, slip: f32) -> f32 {
    let n = minds.len();
    let (new, sum, logs) = (&pull[extra][..n], &pulled.sum[..n], &pulled.logs[..n]);
    // Per mind: its share of the draw over the pull of all tiles, and the variety of its answers.
    let mut share = vec![0f32; n];
    let mut known = [0f32; 8];
    for m in 0..n {
        let all = sum[m] + new[m];
        share[m] = minds[m].1 / all;
        known[m % 8] += minds[m].1 * quick_ln(all) - share[m] * (logs[m] + new[m] * quick_ln(new[m]));
    }
    let floor = slip / (chosen.len() + 1) as f32;
    let mut varied = 0f32;
    for tile in chosen.iter().chain([&extra]).map(|&c| &pull[c][..n]) {
        let mut drawn = [0f32; 8];
        for m in 0..n {
            drawn[m % 8] += tile[m] * share[m];
        }
        let q = (1.0 - slip) * drawn.iter().sum::<f32>() + floor;
        varied -= q * q.max(1e-12).ln();
    }
    varied - (1.0 - slip) * known.iter().sum::<f32>()
}

/// The natural logarithm to about a thousandth, in a form the compiler can do eight at a time.
#[inline(always)]
fn quick_ln(x: f32) -> f32 {
    let bits = x.to_bits();
    let power = ((bits >> 23) as i32 - 127) as f32;
    let m = f32::from_bits((bits & 0x7f_ffff) | 0x3f80_0000);
    let of_m = -1.741_793_9 + (2.821_202_6 + (-1.469_956_8 + (0.447_179_55 - 0.056_570_851 * m) * m) * m) * m;
    power * std::f32::consts::LN_2 + of_m
}

/// `e` to the power of `x` to about a ten-thousandth of itself, in the same form.
#[inline(always)]
fn quick_exp(x: f32) -> f32 {
    let power = x.max(-87.0) * std::f32::consts::LOG2_E;
    // Rounded down, by way of a number that is never negative: cheaper than `floor`.
    let whole = (power + 256.0) as i32 - 256;
    let part = power - whole as f32;
    let m = 1.0 + part * (0.695_976 + part * (0.224_940 + part * 0.079_043));
    f32::from_bits((m.to_bits() as i32 + (whole << 23)) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_quick_ones_are_close_enough() {
        for i in -800..=200 {
            let x = i as f32 / 10.0;
            assert!((quick_exp(x) / x.exp() - 1.0).abs() < 5e-4, "e^{x}: {}", quick_exp(x) / x.exp());
            assert!((quick_ln(x.exp()) - x).abs() < 1e-3, "ln e^{x}");
        }
    }
}

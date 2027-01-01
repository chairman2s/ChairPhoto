//! The groups of look-alike patches ([`crate::denoise::patches`]) on the card. Which patches need
//! a group depends on what the ones before them cover, so the processor keeps that account
//! while the card searches and draws: the card finds the groups of the patches of the first
//! turn, the processor sees from them which others are still needed (few), the card finds
//! those, and makes the groups. The picture is done some rows at a time, one part's account
//! kept while the card works on another's.

use super::device::{Answer, Gpu, Program, Room, Work};
use crate::denoise::patches::{self, bands, steps_within, Grid, Turns, BAND};
use crate::denoise::CELL;
use rayon::prelude::*;
use std::collections::VecDeque;
use wgpu::Buffer;

/// Reference patches along a block, whose groups one group of threads makes.
const BLOCK: usize = 4;
/// Memory for the blocks' answers; they are added to the picture whenever it is full.
const ROOM: usize = 128 << 20;
/// Blocks in one run of the program.
const JOBS: usize = 256;
/// Reference patches one run of the search takes, in groups of 64 threads.
const SEARCHED: usize = 64 * 256;
/// Bands of the picture done together, and how many such parts are searched ahead.
const TOGETHER: usize = 32;
const PARTS: usize = 2;

/// The two sizes of [`patches::denoise`].
#[derive(Clone, Copy)]
struct Size {
    patch: usize,
    keep: usize,
    reach: isize,
    stride: usize,
}
const FIRST: Size = Size { patch: 4, keep: 48, reach: 11, stride: 3 };
const AGAIN: Size = Size { patch: 6, keep: 72, reach: 13, stride: 4 };

/// Ways to make the groups. The picture is the same; which is the soonest only a card can tell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Way {
    /// As few numbers shared by a group of threads as can be, and as few waits for each other.
    #[default]
    Lean,
    /// The sums of a block of patches in that shared memory, and not in the card's own.
    Gathers,
    /// Before each direction that stands out of the noise is looked for, asks whether one does.
    Asks,
}

pub const WAYS: [Way; 3] = [Way::Lean, Way::Gathers, Way::Asks];

impl Way {
    /// As the programs are called in a [`super::Look`].
    pub fn name(self) -> &'static str {
        ["groups", "groups-gathered", "groups-asked"][self as usize]
    }
}

impl Gpu {
    /// [`patches::denoise`] on the card; `None` once it fails or `g.stop` says so.
    pub(crate) fn patches(&self, noisy: &[f32], g: &Grid) -> Option<Vec<f32>> {
        let (w, h) = (g.width, g.height);
        if w < 64 || h < 64 {
            // Not worth the way.
            return Some(patches::denoise(noisy, g)).filter(|_| !(g.stop)());
        }
        let since = std::time::Instant::now();
        let mut work = self.work(g.stop);
        let own = self.give(noisy)?;
        let clean = self.patches_in(&mut work, &own, g)?;
        let out = work.take(&clean, w * h)?;
        self.lap("patches", since);
        Some(out)
    }

    /// [`Gpu::patches`] of a picture that is on the card, and stays there.
    pub(super) fn patches_in(&self, work: &mut Work, own: &Buffer, g: &Grid) -> Option<Room> {
        let (w, h) = (g.width, g.height);
        let clean = self.room(w * h)?;
        let whole = vec![f32::MAX; w.div_ceil(CELL) * h.div_ceil(CELL)];
        let shown = self.give(if g.seen.is_empty() { &whole } else { &g.seen })?;
        self.pass::<{ FIRST.patch }>(work, &FIRST, own, own, &shown, &clean, g)?;
        if g.twice() {
            self.pass::<{ AGAIN.patch }>(work, &AGAIN, own, &clean, &shown, &clean, g)?;
        }
        Some(clean)
    }

    /// One pass over the picture `own`, guided by `guide`, into `clean`.
    #[allow(clippy::too_many_arguments)]
    fn pass<const P: usize>(&self, work: &mut Work, size: &Size, own: &Buffer, guide: &Buffer, shown: &Buffer, clean: &Buffer, g: &Grid) -> Option<()> {
        let (w, h) = (g.width, g.height);
        let Size { patch, keep, reach, stride } = *size;
        let again = patch == AGAIN.patch;
        let near = steps_within(g.steps, reach);
        // The longest step, and what the places they lead to are apart.
        let r = near.iter().map(|s| s.0).max().unwrap_or(0) as usize;
        let step = if g.steps[0].1 == 0 { g.steps[0].0 as usize } else { g.steps[0].1 as usize };
        let words = near.len().div_ceil(32);
        let consts = [("P", patch), ("KEEP", keep), ("STRIDE", stride), ("R", r), ("COUNT", near.len()), ("WORDS", words), ("STEP", step)];
        let consts: String = consts.iter().map(|(k, v)| format!("const {k} = {v}u;\n")).collect();
        let source = |text: &str| format!("{consts}{text}");
        let search = || source(include_str!("match.wgsl"));
        let way = self.way();
        let solve = || {
            let filter = if again { include_str!("again.wgsl").into() } else { include_str!("first.wgsl").replace("BELOW", if way == Way::Asks { include_str!("below.wgsl") } else { "" }) };
            let sums = if way == Way::Gathers { include_str!("gathered.wgsl") } else { include_str!("direct.wgsl") };
            format!("const AGAIN = {again};\n{}", source(&include_str!("groups.wgsl").replace("FILTER", &filter).replace("SUMS", sums)))
        };
        let sums = || source(include_str!("sums.wgsl"));
        let key = |what: &str| format!("{what} {patch} {step}");
        let (search_key, solve_key, sums_key) = (key("match"), key(way.name()), key("sums"));

        let (xs, all) = bands::<P>(g, stride);
        let (across, down) = (xs.len(), all.iter().map(Vec::len).sum::<usize>());
        let flat: Vec<i32> = near.iter().flat_map(|(x, y)| [*x as i32, *y as i32]).collect();
        let steps = self.give(&flat)?;
        let members = self.room(across * down * words)?;
        let program = Program { key: &search_key, entry: "search", source: &search };
        // Let the card find the groups that the bands of a part ask for.
        let ask = |work: &mut Work, part: &[Turns<P>]| -> Option<Answer<u32>> {
            let list: Vec<u32> = part.iter().flat_map(|t| &t.asked).copied().collect();
            let told = self.room(list.len() * words)?;
            let asked = self.give(&list)?;
            for first in (0..list.len()).step_by(SEARCHED) {
                let some = SEARCHED.min(list.len() - first);
                let numbers = [w, h, across, first, some].map(|v| v as u32);
                // Each distance, and about a dozen times each candidate to choose among them.
                let cost = (some * near.len() * (patch * patch * 3 + 40)) as f64;
                work.run(program, &numbers, &[(1, guide), (2, &steps), (3, &members), (4, &asked), (5, &told)], [some.div_ceil(64) as u32, 1, 1], cost)?;
            }
            work.ask(&told, list.len() * words)
        };
        // Which of them get one, band by band.
        let choose = |part: &mut [Turns<P>], bits: Vec<u32>| -> Vec<Vec<u32>> {
            let since = std::time::Instant::now();
            let mut left = &bits[..];
            let own = |t: &Turns<P>| left.split_off(..t.asked.len() * words).unwrap_or_default();
            let each: Vec<_> = part.iter().map(own).collect();
            let chosen = part.par_iter_mut().zip(each).map(|(t, own)| t.go(own)).collect();
            self.step("patches chosen", since, since.elapsed());
            chosen
        };

        // The blocks that have groups, by the number of their job.
        let (wide, high) = (across.div_ceil(BLOCK), down.div_ceil(BLOCK));
        let of_block = self.room(wide * high)?;
        let mut which = vec![0u32; (2 * r + 1) * (2 * r + 1)];
        for (i, (x, y)) in near.iter().enumerate() {
            which[(y + r as isize) as usize * (2 * r + 1) + (x + r as isize) as usize] = i as u32 + 1;
        }
        let which = self.give(&which)?;
        let foot = 3 * stride + 2 * r + patch;
        let slots = ROOM / (8 * foot * foot);
        // As large in both passes, unless the picture is small.
        let blocks = self.room((wide * high * foot * foot * 2).min(ROOM / 4))?;
        let total = self.room(w * h * 2)?;
        // Counted from the program: the covariance, the filter, and what each photosite gathers.
        let n = patch * patch;
        let each = (keep * n * n + n * n * n * 2 + keep * n * n * 2) as f64;
        let solve = Program { key: &solve_key, entry: "groups", source: &solve };
        let sums = |entry| Program { key: &sums_key, entry, source: &sums };
        let part = |y: usize, slot: usize, slots: usize| [w, h, y, wide, high, slot, slots, usize::from(again), w.div_ceil(CELL)].map(|v| v as u32);
        // The picture in rows of whole programs' groups.
        let rows = |work: &mut Work, entry: &'static str, from: usize, to: usize, slot: [usize; 2], buffers: &[(u32, &Buffer)]| -> Option<()> {
            for y in (from / 8 * 8..to).step_by(256) {
                let n = 256.min(to - y);
                work.run(sums(entry), &part(y, slot[0], slot[1]), buffers, [w.div_ceil(8) as u32, n.div_ceil(8) as u32, 1], 40.0 * (w * n) as f64)?;
            }
            Some(())
        };
        // Jobs are counted through the whole picture, so that a block of another part is no one's.
        let mut before = 0;
        let mut parts = all.chunks(TOGETHER).enumerate();
        let mut ahead = VecDeque::new();
        loop {
            while ahead.len() < PARTS {
                let Some((i, part)) = parts.next() else { break };
                let part: Vec<Turns<P>> = part.par_iter().map(|rows| Turns::new(g, again, &near, stride, &xs, rows)).collect();
                let asked = ask(work, &part)?;
                ahead.push_back((i, part, asked));
            }
            let Some((i, mut part, asked)) = ahead.pop_front() else { break };
            let bits = work.answer(asked)?;
            let chosen = choose(&mut part, bits);
            let asked = ask(work, &part)?;
            let bits = work.answer(asked)?;
            let more = choose(&mut part, bits);
            drop(part);

            // A band's blocks one after the other, and a block's patches in the order of their turns.
            let block = |me: u32| me as usize / across / BLOCK * wide + me as usize % across / BLOCK;
            let sorted: Vec<Vec<u32>> = chosen
                .into_par_iter()
                .zip(more)
                .map(|(mut own, more)| {
                    own.extend(more);
                    own.sort_by_key(|me| block(*me));
                    own
                })
                .collect();
            let needed = sorted.concat();
            let (from_row, to_row) = (i * TOGETHER * BAND / BLOCK, ((i + 1) * TOGETHER * BAND / BLOCK).min(high));
            let mut job_of = vec![0u32; wide * (to_row - from_row)];
            let mut jobs = Vec::<u32>::new();
            let mut first = 0;
            for own in needed.chunk_by(|a, b| block(*a) == block(*b)) {
                let b = block(own[0]);
                jobs.extend([b % wide, b / wide, first, own.len()].map(|v| v as u32));
                first += own.len();
                job_of[b - from_row * wide] = (before + jobs.len() / 4) as u32;
            }
            let count = jobs.len() / 4;
            self.give_at(&of_block, from_row * wide, &job_of)?;
            let (list, order) = (self.give(&jobs)?, self.give(&needed)?);
            for slot in (0..count).step_by(slots) {
                let some = slots.min(count - slot);
                for job in (slot..slot + some).step_by(JOBS) {
                    let here = JOBS.min(slot + some - job);
                    let refs: u32 = jobs[job * 4..(job + here) * 4].chunks_exact(4).map(|j| j[3]).sum();
                    let numbers = [w as u32, h as u32, across as u32, job as u32, slot as u32, 1f32.to_bits()];
                    let buffers = [(1, guide), (2, own), (3, &steps), (4, &members), (5, &which), (6, &list), (7, &order), (8, &blocks)];
                    work.run(solve, &numbers, &buffers, [here as u32, 1, 1], refs as f64 * each)?;
                }
                // The rows these blocks reach.
                let row = |job: usize| jobs[job * 4 + 1] as usize * BLOCK * stride;
                let from = row(slot).min(h - patch).saturating_sub(r);
                let to = (row(slot + some - 1) + foot).min(h);
                rows(work, "add", from, to, [before + slot, some], &[(1, &blocks), (2, &of_block), (3, &total)])?;
            }
            before += count;
        }
        rows(work, "end", 0, h, [0, 0], &[(4, &total), (5, own), (6, shown), (7, clean)])?;
        // So that its memory can serve what comes next.
        work.send()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::tests::card;
    use crate::noise::lattice;
    use crate::noise::tests::{normals, XTRANS};
    use crate::Cfa;

    /// Edges, texture and flat ground under noise of deviation 1, where the noise shows, half
    /// shows and does not show.
    #[test]
    fn a_card_groups_as_the_processor_does() {
        let Some(gpu) = card("a_card_groups_as_the_processor_does") else { return };
        let (w, h) = (301, 170);
        let noise = normals(w * h, 9);
        let noisy: Vec<f32> = (0..w * h)
            .map(|i| {
                let (x, y) = ((i % w) as f32, (i / w) as f32);
                let edge = if x * 0.7 + y > 150.0 { 12.0 } else { 0.0 };
                let weave = if y > 90.0 { 4.0 * (x * 0.9).sin() * (y * 0.7).cos() } else { 0.0 };
                20.0 + edge + weave + noise[i]
            })
            .collect();
        let cells = w.div_ceil(12) * h.div_ceil(12);
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), XTRANS] {
            let slope: Vec<f32> = (0..cells).map(|i| (i % w.div_ceil(12)) as f32 / 8.0).collect();
            for seen in [Vec::new(), slope, vec![0.5; cells]] {
                let g = Grid { width: w, height: h, steps: lattice(&cfa), shared: 1.0, seen, network: Vec::new(), stop: &|| false };
                let here = patches::denoise(&noisy, &g);
                let there = gpu.patches(&noisy, &g);
                for way in WAYS {
                    gpu.go(way);
                    let (one, other) = (there.as_ref().unwrap(), gpu.patches(&noisy, &g).unwrap());
                    assert!(one.iter().zip(&other).all(|(a, b)| (a - b).abs() < 1e-3), "{way:?}");
                }
                gpu.go(Way::default());
                assert_eq!(gpu.fault(), None);
                let off: Vec<f32> = here.iter().zip(&there.unwrap()).map(|(a, b)| (a - b).abs()).collect();
                let worst = off.iter().copied().fold(0f32, f32::max);
                let mean = off.iter().sum::<f32>() / off.len() as f32;
                println!("{:?}: at most {worst:e}, mean {mean:e} of the noise", g.steps);
                // Two patches equally alike to the last bit may change places.
                assert!(worst < 0.3 && mean < 2e-5, "{worst} {mean}");
            }
        }
    }
}

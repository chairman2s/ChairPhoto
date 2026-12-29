//! The groups of look-alike patches ([`crate::denoise::patches`]) on the card. The search goes
//! first, for every reference patch; the processor replays from its answer which of them need a
//! group; the card then makes those.

use super::device::{Gpu, Program, Work};
use crate::denoise::patches::{self, steps_within, turns, Grid};
use crate::denoise::CELL;
use wgpu::Buffer;

/// Reference patches along a block, whose groups one group of threads makes.
const BLOCK: usize = 4;
/// Memory for the blocks' answers; they are added to the picture whenever it is full.
const ROOM: usize = 128 << 20;
/// Blocks in one run of the program.
const JOBS: usize = 256;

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
    pub(super) fn patches_in(&self, work: &mut Work, own: &Buffer, g: &Grid) -> Option<Buffer> {
        let (w, h) = (g.width, g.height);
        let clean = self.room(w * h)?;
        let whole = vec![f32::MAX; w.div_ceil(CELL) * h.div_ceil(CELL)];
        let shown = self.give(if g.seen.is_empty() { &whole } else { &g.seen })?;
        self.pass(work, &FIRST, own, own, &shown, &clean, g)?;
        if g.twice() {
            self.pass(work, &AGAIN, own, &clean, &shown, &clean, g)?;
        }
        Some(clean)
    }

    /// One pass over the picture `own`, guided by `guide`, into `clean`.
    #[allow(clippy::too_many_arguments)]
    fn pass(&self, work: &mut Work, size: &Size, own: &Buffer, guide: &Buffer, shown: &Buffer, clean: &Buffer, g: &Grid) -> Option<()> {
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
        let solve = || source(&include_str!("groups.wgsl").replace("FILTER", if again { include_str!("again.wgsl") } else { include_str!("first.wgsl") }));
        let sums = || source(include_str!("sums.wgsl"));
        let key = |what: &str| format!("{what} {patch} {step}");
        let (search_key, solve_key, sums_key) = (key("match"), key("groups"), key("sums"));

        let refs = |n: usize| (n - patch).div_ceil(stride) + 1;
        let (across, down) = (refs(w), refs(h));
        let flat: Vec<i32> = near.iter().flat_map(|(x, y)| [*x as i32, *y as i32]).collect();
        let steps = self.give(&flat)?;
        let members = self.room(across * down * words)?;
        let program = Program { key: &search_key, entry: "search", source: &search };
        for row in (0..down).step_by(8) {
            let numbers = [w, h, across, down, row].map(|v| v as u32);
            let cost = (across * 8 * near.len() * patch * patch * 3) as f64;
            work.run(program, &numbers, &[(1, guide), (2, &steps), (3, &members)], [across.div_ceil(8) as u32, 1, 1], cost)?;
        }
        let bits: Vec<u32> = work.take(&members, across * down * words)?;
        let lists = if again { turns::<6>(g, true, &near, stride, &bits) } else { turns::<4>(g, false, &near, stride, &bits) };
        drop(bits);

        // The blocks that have groups, and their references in a row.
        let (wide, high) = (across.div_ceil(BLOCK), down.div_ceil(BLOCK));
        let mut of_block = vec![Vec::new(); wide * high];
        for me in lists.into_iter().flatten() {
            let (x, y) = (me as usize % across, me as usize / across);
            of_block[y / BLOCK * wide + x / BLOCK].push(me);
        }
        let (mut jobs, mut needed) = (Vec::<u32>::new(), Vec::<u32>::new());
        let mut job_of = vec![0u32; wide * high];
        for (b, own) in of_block.iter().enumerate().filter(|(_, own)| !own.is_empty()) {
            jobs.extend([b % wide, b / wide, needed.len(), own.len()].map(|v| v as u32));
            needed.extend(own);
            job_of[b] = jobs.len() as u32 / 4;
        }
        let count = jobs.len() / 4;
        let mut which = vec![0u32; (2 * r + 1) * (2 * r + 1)];
        for (i, (x, y)) in near.iter().enumerate() {
            which[(y + r as isize) as usize * (2 * r + 1) + (x + r as isize) as usize] = i as u32 + 1;
        }
        let which = self.give(&which)?;
        let (list, order, of_block) = (self.give(&jobs)?, self.give(&needed)?, self.give(&job_of)?);
        let foot = 3 * stride + 2 * r + patch;
        let slots = (ROOM / (8 * foot * foot)).min(count).max(1);
        let blocks = self.room(slots * foot * foot * 2)?;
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
            rows(work, "add", from, to, [slot, some], &[(1, &blocks), (2, &of_block), (3, &total)])?;
        }
        rows(work, "end", 0, h, [0, 0], &[(4, &total), (5, own), (6, shown), (7, clean)])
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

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
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use wgpu::Buffer;

/// Reference patches along a block, whose groups one group of threads makes.
const BLOCK: usize = 4;
/// Memory for the blocks' answers; they are added to the picture whenever it is full.
const ROOM: usize = 128 << 20;
/// Blocks in one run of the program at most.
const JOBS: usize = 1 << 15;
/// Reference patches one run of the search takes, in groups of 64 threads.
const SEARCHED: usize = 64 * 256;
/// Bands of the picture done together, and how many such parts are on their way to their groups:
/// the card goes to them twice and the processor three times, and the groups of the part before
/// are to last as long.
const TOGETHER: usize = 32;
const PARTS: usize = 4;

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
            for y in (from / 8 * 8..to).step_by(1024) {
                let n = 1024.min(to - y);
                work.run(sums(entry), &part(y, slot[0], slot[1]), buffers, [w.div_ceil(8) as u32, n.div_ceil(8) as u32, 1], 40.0 * (w * n) as f64)?;
            }
            Some(())
        };
        // Jobs are counted through the whole picture, so that a block of another part is no one's.
        let mut before = 0;
        let parts: Vec<&[Vec<usize>]> = all.chunks(TOGETHER).collect();
        let keeper = Keeper { gpu: self, g, again, near: &near, stride, xs: &xs, parts: &parts, words, wide, high };
        std::thread::scope(|s| {
            let (tell, tasks) = channel::<Task<P>>();
            let (done, told) = channel::<Task<P>>();
            let keeper = &keeper;
            std::thread::Builder::new()
                .spawn_scoped(s, move || tasks.into_iter().try_for_each(|t| done.send(keeper.keep(t))))
                .map_err(|e| self.fail(format!("no thread for the patches: {e}")))
                .ok()?;
            let mut line = Line { ahead: VecDeque::new(), next: 0, count: parts.len(), tell: Some(tell), told };
            let mut ask = |work: &mut Work, list: &[u32]| -> Option<Answer<u32>> {
                let told = self.room(list.len() * words)?;
                let asked = self.give(list)?;
                for first in (0..list.len()).step_by(SEARCHED) {
                    let some = SEARCHED.min(list.len() - first);
                    let numbers = [w, h, across, first, some].map(|v| v as u32);
                    // Each distance, and about a dozen times each candidate to choose among them.
                    let cost = (some * near.len() * (patch * patch * 3 + 40)) as f64;
                    work.run(program, &numbers, &[(1, guide), (2, &steps), (3, &members), (4, &asked), (5, &told)], [some.div_ceil(64) as u32, 1, 1], cost)?;
                }
                work.ask(&told, list.len() * words)
            };
            while let Some(Groups { from_row, needed, jobs, mut job_of }) = line.first(work, &mut ask)? {
                let count = jobs.len() / 4;
                job_of.iter_mut().filter(|j| **j > 0).for_each(|j| *j += before as u32);
                self.give_at(&of_block, from_row * wide, &job_of)?;
                let (list, order) = (self.give(&jobs)?, self.give(&needed)?);
                for slot in (0..count).step_by(slots) {
                    let some = slots.min(count - slot);
                    let mut job = slot;
                    while job < slot + some {
                        // A few runs make a piece of work.
                        let most = (0.25 * self.pace() / each) as u32;
                        let (mut here, mut refs) = (0, 0);
                        while job + here < slot + some && here < JOBS && (here == 0 || refs < most) {
                            refs += jobs[(job + here) * 4 + 3];
                            here += 1;
                        }
                        let numbers = [w as u32, h as u32, across as u32, job as u32, slot as u32, 1f32.to_bits()];
                        let buffers = [(1, guide), (2, own), (3, &steps), (4, &members), (5, &which), (6, &list), (7, &order), (8, &blocks)];
                        work.run(solve, &numbers, &buffers, [here as u32, 1, 1], refs as f64 * each)?;
                        line.on(work, &mut ask)?;
                        job += here;
                    }
                    // The rows these blocks reach.
                    let row = |job: usize| jobs[job * 4 + 1] as usize * BLOCK * stride;
                    let from = row(slot).min(h - patch).saturating_sub(r);
                    let to = (row(slot + some - 1) + foot).min(h);
                    rows(work, "add", from, to, [before + slot, some], &[(1, &blocks), (2, &of_block), (3, &total)])?;
                }
                before += count;
            }
            Some(())
        })?;
        rows(work, "end", 0, h, [0, 0], &[(4, &total), (5, own), (6, shown), (7, clean)])?;
        // So that its memory can serve what comes next.
        work.send()
    }
}

/// What a part of the picture needs next, for the processor to find out.
enum Task<'a, const P: usize> {
    /// Which patches of part `.0` are searched first.
    Begin(usize),
    /// Given what is in the groups of those asked for, which get one, and which others are
    /// searched; and then those.
    Choose(usize, Vec<Turns<'a, P>>, Vec<Vec<u32>>, Vec<u32>),
    /// The same, done: the card is to search.
    Search(usize, Vec<Turns<'a, P>>, Vec<Vec<u32>>, Vec<u32>),
    Make(usize, Groups),
}

/// The groups of a part.
struct Groups {
    from_row: usize,
    /// The patches that get one, those of a block together.
    needed: Vec<u32>,
    /// For each block that has any: its place, the first of its patches, and how many.
    jobs: Vec<u32>,
    /// For each of the part's blocks 1 + its job, or 0.
    job_of: Vec<u32>,
}

/// The processor's share, done beside what the card does.
struct Keeper<'a> {
    gpu: &'a Gpu,
    g: &'a Grid<'a>,
    again: bool,
    near: &'a [(isize, isize)],
    stride: usize,
    xs: &'a [usize],
    parts: &'a [&'a [Vec<usize>]],
    words: usize,
    /// Blocks across and down.
    wide: usize,
    high: usize,
}

impl<'a> Keeper<'a> {
    fn keep<const P: usize>(&'a self, task: Task<'a, P>) -> Task<'a, P> {
        let since = std::time::Instant::now();
        let asked = |part: &[Turns<P>]| part.iter().flat_map(|t| &t.asked).copied().collect();
        let done = match task {
            Task::Begin(i) => {
                let part: Vec<Turns<P>> = self.parts[i].par_iter().map(|rows| Turns::new(self.g, self.again, self.near, self.stride, self.xs, rows)).collect();
                let list = asked(&part);
                Task::Search(i, part, Vec::new(), list)
            }
            Task::Choose(i, mut part, chosen, bits) => {
                let mut left = &bits[..];
                let own = |t: &Turns<P>| left.split_off(..t.asked.len() * self.words).unwrap_or_default();
                let each: Vec<_> = part.iter().map(own).collect();
                let more: Vec<Vec<u32>> = part.par_iter_mut().zip(each).map(|(t, own)| t.go(own)).collect();
                if chosen.is_empty() {
                    let list = asked(&part);
                    Task::Search(i, part, more, list)
                } else {
                    Task::Make(i, self.groups(i, chosen, more))
                }
            }
            done => done,
        };
        self.gpu.step("patches chosen", since, since.elapsed());
        done
    }

    /// The blocks of part `i`, whose bands' patches are `chosen` and `more`.
    fn groups(&self, i: usize, chosen: Vec<Vec<u32>>, more: Vec<Vec<u32>>) -> Groups {
        let (across, wide) = (self.xs.len(), self.wide);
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
        let (from_row, to_row) = (i * TOGETHER * BAND / BLOCK, ((i + 1) * TOGETHER * BAND / BLOCK).min(self.high));
        let mut job_of = vec![0u32; wide * (to_row - from_row)];
        let mut jobs = Vec::<u32>::new();
        let mut first = 0;
        for own in needed.chunk_by(|a, b| block(*a) == block(*b)) {
            let b = block(own[0]);
            jobs.extend([b % wide, b / wide, first, own.len()].map(|v| v as u32));
            first += own.len();
            job_of[b - from_row * wide] = (jobs.len() / 4) as u32;
        }
        Groups { from_row, needed, jobs, job_of }
    }
}

/// The parts on their way to their groups, in their order.
struct Line<'a, const P: usize> {
    ahead: VecDeque<State<'a, P>>,
    next: usize,
    count: usize,
    /// `None` once there is to be no more work.
    tell: Option<Sender<Task<'a, P>>>,
    told: Receiver<Task<'a, P>>,
}

enum State<'a, const P: usize> {
    /// The card searches.
    Searched(Vec<Turns<'a, P>>, Vec<Vec<u32>>, Answer<u32>),
    /// The processor is at it.
    Kept,
    Found(Groups),
}

impl<const P: usize> Drop for Line<'_, P> {
    /// However it ends, the processor's thread is waited for, and it may need this one: see
    /// [`waited`].
    fn drop(&mut self) {
        self.tell = None;
        while waited(&self.told).is_some() {}
    }
}

impl<'a, const P: usize> Line<'a, P> {
    /// Hand on whatever can be, without waiting for anything.
    fn on(&mut self, work: &mut Work, ask: &mut impl FnMut(&mut Work, &[u32]) -> Option<Answer<u32>>) -> Option<()> {
        while let Ok(task) = self.told.try_recv() {
            self.take(task, work, ask)?;
        }
        while self.ahead.len() < PARTS && self.next < self.count {
            self.tell.as_ref()?.send(Task::Begin(self.next)).ok()?;
            self.ahead.push_back(State::Kept);
            self.next += 1;
        }
        (0..self.ahead.len()).try_for_each(|k| self.choose(k, false, work))
    }

    /// The groups of the next part, once they are found; the inner `None` after the last.
    #[allow(clippy::option_option)]
    fn first(&mut self, work: &mut Work, ask: &mut impl FnMut(&mut Work, &[u32]) -> Option<Answer<u32>>) -> Option<Option<Groups>> {
        loop {
            self.on(work, ask)?;
            match self.ahead.pop_front() {
                None => return Some(None),
                Some(State::Found(groups)) => return Some(Some(groups)),
                Some(State::Kept) => {
                    self.ahead.push_front(State::Kept);
                    let task = waited(&self.told)?;
                    self.take(task, work, ask)?;
                }
                Some(searched) => {
                    self.ahead.push_front(searched);
                    self.choose(0, true, work)?;
                }
            }
        }
    }

    /// What the processor has done.
    fn take(&mut self, task: Task<'a, P>, work: &mut Work, ask: &mut impl FnMut(&mut Work, &[u32]) -> Option<Answer<u32>>) -> Option<()> {
        let (i, state) = match task {
            Task::Search(i, part, chosen, list) => (i, State::Searched(part, chosen, ask(work, &list)?)),
            Task::Make(i, groups) => (i, State::Found(groups)),
            Task::Begin(_) | Task::Choose(..) => return None,
        };
        let first = self.next - self.ahead.len();
        self.ahead[i - first] = state;
        Some(())
    }

    /// Let the processor choose among what the card found for part `k` of those ahead, if it has;
    /// `wait` until it has.
    fn choose(&mut self, k: usize, wait: bool, work: &mut Work) -> Option<()> {
        let found = match &mut self.ahead[k] {
            State::Searched(_, _, answer) => wait || work.ready(answer),
            _ => false,
        };
        if !found {
            return Some(());
        }
        let State::Searched(part, chosen, answer) = std::mem::replace(&mut self.ahead[k], State::Kept) else { return None };
        let bits = work.answer(answer)?;
        self.tell.as_ref()?.send(Task::Choose(self.next - self.ahead.len() + k, part, chosen, bits)).ok()
    }
}

/// The next thing told. Who waits on a thread of the pool does the pool's work meanwhile: it may
/// be the only one, and what is waited for is done there.
fn waited<T>(told: &Receiver<T>) -> Option<T> {
    loop {
        match rayon::yield_now() {
            None => return told.recv().ok(),
            Some(rayon::Yield::Executed) => {}
            Some(rayon::Yield::Idle) => std::thread::sleep(std::time::Duration::from_micros(100)),
        }
        match told.try_recv() {
            Ok(v) => return Some(v),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::tests::card;
    use crate::noise::lattice;
    use crate::noise::tests::{normals, XTRANS};
    use crate::Cfa;

    /// Where everybody shares one thread, which is then the one that waits and the one that is
    /// waited for, also when it is told to stop. That is for a whole program to say, so the test
    /// runs itself again.
    #[test]
    fn one_thread_is_enough_for_the_groups() {
        const ALONE: &str = "RAYON_NUM_THREADS";
        const NAME: &str = "gpu::patches::tests::one_thread_is_enough_for_the_groups";
        let Some(gpu) = card("one_thread_is_enough_for_the_groups") else { return };
        if std::env::var(ALONE).as_deref() != Ok("1") {
            let mut again = std::process::Command::new(std::env::current_exe().unwrap()).args([NAME, "--exact"]).env(ALONE, "1").spawn().unwrap();
            let since = std::time::Instant::now();
            loop {
                if let Some(end) = again.try_wait().unwrap() {
                    return assert!(end.success());
                }
                if since.elapsed().as_secs() > 60 {
                    again.kill().unwrap();
                    panic!("it waits for itself");
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        assert_eq!(rayon::current_num_threads(), 1);
        let (w, h) = (128, 1600);
        let noisy = normals(w * h, 3);
        let develop = |stop: &(dyn Fn() -> bool + Sync)| {
            let g = Grid { width: w, height: h, steps: lattice(&Cfa::Bayer([0, 1, 1, 2])), shared: 1.0, seen: Vec::new(), network: Vec::new(), stop };
            gpu.patches(&noisy, &g)
        };
        let beside = develop(&|| false);
        // On the pool's own thread.
        let within = |stop: &(dyn Fn() -> bool + Sync)| {
            let mut made = None;
            rayon::scope(|s| s.spawn(|_| made = develop(stop)));
            made
        };
        assert!(beside.is_some() && within(&|| false) == beside, "{:?}", gpu.fault());
        for after in 0..20 {
            let asked = std::sync::atomic::AtomicUsize::new(0);
            let some = within(&|| asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= after);
            assert!(some.is_none() || some == beside, "{after}: {:?}", gpu.fault());
        }
    }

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

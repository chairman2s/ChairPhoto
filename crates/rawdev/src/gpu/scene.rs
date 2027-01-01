//! All of the denoiser on the card: the steps around the patches and the network, so that the
//! picture goes there once and comes back once. The processor does what is a list and not a
//! picture: how strongly noise is seen, which patches need a group, which tiles the network.

use super::device::{Gpu, Program, Room, Work};
use super::network::{Clean, DONE, KEPT};
use super::Held;
use crate::denoise::patches::Grid;
use crate::denoise::small::{Input, Small};
use crate::denoise::vst::Tables;
use crate::denoise::{even, CELL};
use crate::noise::NoiseModel;
use crate::{Cfa, Mosaic};
use std::ops::Range;
use std::time::Instant;
use wgpu::Buffer;

/// Cells of the finer kind, whole periods of both filters.
const SIDE: usize = 6;
/// Rows of photosites and rows of cells in one run of a program.
const ROWS: usize = 1024;
const LINES: usize = 512;
/// Rows that are made beside a picture before they take their place in it, a multiple of every
/// program's group.
const STRIP: usize = 256;
/// How far the averages of `tint` reach, in cells, widest first.
const REACH: [usize; 6] = [16, 8, 4, 2, 1, 0];

/// `Numbers` of the programs, up to what each colour has.
#[derive(Clone, Copy, Default)]
struct Numbers {
    y: usize,
    cells: [usize; 2],
    averaged: bool,
    reach: usize,
    down: bool,
    widest: bool,
    /// Rows `clean` holds; 0: all.
    ring: usize,
}

/// A picture that becomes another which is made of it. Who makes some rows looks at those around
/// them as they were, so they are made beside it, and take their place once the next are made.
struct Behind<'a> {
    into: &'a Buffer,
    across: usize,
    beside: [Room; 2],
    /// The rows that are still beside, and how often there were any.
    last: Range<usize>,
    turn: usize,
}

impl<'a> Behind<'a> {
    /// At most `rows` at a time.
    fn new(gpu: &Gpu, into: &'a Buffer, across: usize, rows: usize) -> Option<Self> {
        Some(Behind { into, across, beside: [gpu.space(across * rows)?, gpu.space(across * rows)?], last: 0..0, turn: 0 })
    }

    /// The next `rows`: `make` writes the work down that puts them into the memory it is given.
    fn next(&mut self, work: &mut Work, rows: Range<usize>, make: impl FnOnce(&mut Work, &Buffer) -> Option<()>) -> Option<()> {
        make(work, &self.beside[self.turn % 2])?;
        self.take_place(work)?;
        self.last = rows;
        self.turn += 1;
        Some(())
    }

    /// The rows made last take their place.
    fn take_place(&mut self, work: &mut Work) -> Option<()> {
        let rows = std::mem::take(&mut self.last);
        if rows.is_empty() {
            return Some(());
        }
        work.copy((&self.beside[(self.turn + 1) % 2], 0), (self.into, rows.start * self.across), rows.len() * self.across)
    }
}

/// What stays the same for a whole picture.
struct Frame<'a> {
    gpu: &'a Gpu,
    size: [usize; 2],
    /// Whole cells of [`SIDE`] across and down.
    fine: [usize; 2],
    places: usize,
    /// How far `hold` and `lift` look.
    around: usize,
    most: f32,
    mix: f32,
    kin: f32,
    model: &'a NoiseModel,
    /// How far into the network's pattern the frame begins, and its cells of [`CELL`] across.
    shift: [usize; 2],
    asked: usize,
    ends: [[f32; 3]; 3],
    key: String,
    head: String,
    /// Not there while nothing looks at it and memory is scarce.
    data: Option<Room>,
    tables: Room,
    seen: Room,
}

impl Frame<'_> {
    fn numbers(&self, n: &Numbers) -> Vec<u32> {
        let whole = |v: usize| v as u32;
        let [cw, ch] = n.cells;
        let mut out = vec![whole(self.size[0]), whole(self.size[1]), whole(n.y), whole(cw), whole(ch), whole(self.fine[0]), whole(self.fine[1]), u32::from(n.averaged)];
        out.extend([self.most, self.mix, self.kin, self.model.prnu, self.model.spread()].map(f32::to_bits));
        out.extend([whole(n.reach), u32::from(n.down), u32::from(n.widest), whole(self.shift[0]), whole(self.shift[1]), whole(self.asked), whole(if n.ring == 0 { self.size[1] } else { n.ring })]);
        let [first, last, top] = [0, 1, 2].map(|k| [0, 1, 2].map(|c| self.ends[c][k]));
        for v in [self.model.read, self.model.gain, first, last, top] {
            out.extend(v.map(f32::to_bits));
            out.push(0);
        }
        out
    }

    /// Run `entry` once for every place of `[w, h]`, `lines` rows at a time by groups of `side`;
    /// `each` is about how many operations a place takes.
    #[allow(clippy::too_many_arguments)]
    fn over(&self, work: &mut Work, entry: &str, n: Numbers, [w, h]: [usize; 2], lines: usize, side: usize, each: usize, buffers: &[(u32, &Buffer)]) -> Option<()> {
        (0..h).step_by(lines).try_for_each(|y| self.rows(work, entry, Numbers { y, ..n }, [w, lines.min(h - y)], side, each, buffers))
    }

    /// [`Frame::over`] for `rows` rows from `n.y` on, in one run.
    #[allow(clippy::too_many_arguments)]
    fn rows(&self, work: &mut Work, entry: &str, n: Numbers, [w, rows]: [usize; 2], side: usize, each: usize, buffers: &[(u32, &Buffer)]) -> Option<()> {
        let source = || format!("{}{}", self.head, include_str!("scene.wgsl"));
        let groups = [w.div_ceil(side) as u32, rows.div_ceil(side) as u32, 1];
        work.run(Program { key: &self.key, entry, source: &source }, &self.numbers(&n), buffers, groups, (each * w * rows) as f64)
    }

    /// Run `entry` for every photosite; what it makes, its binding 5, takes the place of `picture`.
    #[allow(clippy::too_many_arguments)]
    fn in_place(&self, work: &mut Work, entry: &str, n: Numbers, side: usize, each: usize, buffers: &[(u32, &Buffer)], picture: &Buffer) -> Option<()> {
        let [w, h] = self.size;
        let mut behind = Behind::new(self.gpu, picture, w, STRIP)?;
        for y in (0..h).step_by(STRIP) {
            let rows = STRIP.min(h - y);
            behind.next(work, y..y + rows, |work, made| self.rows(work, entry, Numbers { y, ..n }, [w, rows], side, each, &[buffers, &[(5, made)]].concat()))?;
        }
        behind.take_place(work)
    }

    /// For every photosite.
    fn each(&self, work: &mut Work, entry: &str, each: usize, buffers: &[(u32, &Buffer)]) -> Option<()> {
        self.over(work, entry, Numbers { cells: self.coarse(), ..Default::default() }, self.size, ROWS, 8, each, buffers)
    }

    /// For every cell of [`SIDE`].
    fn cells(&self, work: &mut Work, entry: &str, each: usize, buffers: &[(u32, &Buffer)]) -> Option<()> {
        self.over(work, entry, Numbers { cells: self.coarse(), ..Default::default() }, self.fine, LINES, 8, each, buffers)
    }

    fn coarse(&self) -> [usize; 2] {
        self.size.map(|n| n.div_ceil(CELL))
    }

    /// The box mean of eight numbers a cell taken twice, from `from` to `to`.
    fn averages(&self, work: &mut Work, cells: [usize; 2], reach: usize, from: &Buffer, along: &Buffer, to: &Buffer) -> Option<()> {
        for from in [from, to] {
            for (down, from, to) in [(false, from, along), (true, along, to)] {
                let n = Numbers { cells, reach, down, ..Default::default() };
                self.over(work, "average", n, cells, LINES, 8, 16 * (reach + 1), &[(7, from), (8, to)])?;
            }
        }
        Some(())
    }

    fn data(&self) -> Option<&Buffer> {
        self.data.as_deref()
    }

    /// The frame on the scale where its noise is even.
    fn stable(&self, work: &mut Work) -> Option<Room> {
        let stable = self.gpu.space(self.size[0] * self.size[1])?;
        self.each(work, "steady", 15, &[(1, self.data()?), (2, &self.tables), (5, &stable)])?;
        self.in_place(work, "lift", Numbers::default(), 8, 20, &[(3, &stable)], &stable)?;
        Some(stable)
    }

    /// `even::even`: what `made` misses the sensor by in the mean, taken out.
    fn even(&self, work: &mut Work, made: &Buffer) -> Option<()> {
        let gpu = self.gpu;
        let coarse = self.coarse();
        let n = Numbers { cells: coarse, ..Default::default() };
        {
            let [sums, along, wide] = self.rooms(coarse[0] * coarse[1] * 8)?;
            self.over(work, "count", n, coarse, LINES, 8, 20 * CELL * CELL, &[(1, self.data()?), (5, made), (8, &sums)])?;
            self.averages(work, coarse, 2, &sums, &along, &wide)?;
            self.each(work, "settle", 30, &[(5, made), (7, &wide)])?;
        }
        let cells = self.fine[0] * self.fine[1];
        let (level, miss, fix) = (gpu.room(cells * 4)?, gpu.room(cells * self.places * 3)?, gpu.room(cells * self.places)?);
        self.cells(work, "weigh", 15 * SIDE * SIDE, &[(5, made), (10, &level)])?;
        self.cells(work, "compare", 50 * SIDE * SIDE, &[(1, self.data()?), (5, made), (9, &level), (12, &miss)])?;
        self.cells(work, "judge", 60 * self.places, &[(9, &level), (11, &miss), (14, &fix), (15, &self.seen)])?;
        self.each(work, "mend", 25, &[(5, made), (13, &fix)])
    }

    fn rooms<const K: usize>(&self, len: usize) -> Option<[Room; K]> {
        let made: Vec<Room> = (0..K).map(|_| self.gpu.room(len)).collect::<Option<_>>()?;
        made.try_into().ok()
    }

    /// `tint::quiet`: the wide colour noise of `made` taken out.
    fn quiet(&self, work: &mut Work, made: &Buffer) -> Option<()> {
        let cells = self.fine[0] * self.fine[1];
        let [tones, kept] = self.rooms(cells * 4)?;
        let [own, along, wide] = self.rooms(cells * 8)?;
        self.cells(work, "tones", 15 * SIDE * SIDE, &[(5, made), (8, &own), (10, &tones)])?;
        for reach in REACH {
            let mut around = &own;
            if reach > 0 {
                self.averages(work, self.fine, reach, &own, &along, &wide)?;
                around = &wide;
            }
            let n = Numbers { cells: self.fine, reach, widest: reach == REACH[0], ..Default::default() };
            self.over(work, "keep", n, self.fine, LINES, 8, 60, &[(7, around), (10, &kept)])?;
        }
        self.each(work, "tint", 40, &[(5, made), (9, &tones), (19, &kept)])?;
        let n = Numbers { cells: self.coarse(), ..Default::default() };
        self.in_place(work, "deepen", n, 8, 150, &[(7, &own), (9, &tones), (18, made), (19, &kept)], made)
    }
}

/// What the programs know of the filter pattern.
fn pattern(cfa: &Cfa, g: &Grid) -> (String, usize) {
    let bayer = matches!(cfa, Cfa::Bayer(_));
    let places = if bayer { 4 } else { 18 };
    let all: Vec<(usize, usize)> = (0..36).map(|i| (i % 6, i / 6)).collect();
    let colours: Vec<usize> = all.iter().map(|(x, y)| cfa.at(*x, *y)).collect();
    let place: Vec<usize> = all.iter().map(|(x, y)| even::place(cfa, *x, *y)).collect();
    let kind: Vec<usize> = (0..places).map(|p| colours[place.iter().position(|q| *q == p).expect("a photosite of each kind")]).collect();
    let of = |c: usize| all.iter().zip(&colours).filter(move |(_, k)| **k == c).map(|(at, _)| at);
    let centre: Vec<String> = (0..3)
        .map(|c| {
            let n = of(c).count() as f32;
            format!("vec2f({:?}, {:?})", of(c).map(|a| a.0).sum::<usize>() as f32 / n, of(c).map(|a| a.1).sum::<usize>() as f32 / n)
        })
        .collect();
    let kinds: Vec<String> = (0..3).map(|c| format!("{:?}", kind.iter().filter(|k| **k == c).count() as f32)).collect();
    let [a, b] = g.steps;
    let near = [(-1, -1), (-1, 0), (-1, 1), (0, -1), (0, 1), (1, -1), (1, 0), (1, 1)].map(|(i, j)| format!("vec2i({}, {})", i * a.0 + j * b.0, i * a.1 + j * b.1));
    let list = |v: &[usize]| v.iter().map(|v| format!("{v}u")).collect::<Vec<_>>().join(", ");
    let head = format!(
        "const PLACES = {places}u;\nconst AROUND = {};\nconst COLOURS = array<u32, 36>({});\nconst PLACE = array<u32, 36>({});\n\
         const KIND = array<u32, {places}>({});\nconst CENTRE = array<vec2f, 3>({});\nconst KINDS = array<f32, 3>({});\nconst NEAR = array<vec2i, 8>({});\n",
        if bayer { 1 } else { 2 },
        list(&colours),
        list(&place),
        list(&kind),
        centre.join(", "),
        kinds.join(", "),
        near.join(", ")
    );
    (head, places)
}

impl Gpu {
    /// Whether [`Gpu::denoise`] does this frame. Tiny ones are not worth the way, and a value
    /// that is no number is left to the processor, which says what becomes of its neighbours.
    pub(crate) fn denoises(&self, m: &Mosaic) -> bool {
        use rayon::prelude::*;
        m.width >= 64 && m.height >= 64 && m.data.par_iter().with_min_len(1 << 16).all(|v| v.is_finite())
    }

    /// What [`crate::denoise::run_over`] makes of a single frame, all of it on the card; `None`
    /// once it fails or `g.stop` says so. `range`: the stabilised value of white in green.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn denoise(&self, m: &Mosaic, model: &NoiseModel, tables: &Tables, range: f32, mix: f32, g: &Grid, net: Option<&Small>) -> Option<Held> {
        let mut work = self.work(g.stop);
        let (w, h) = (m.width, m.height);
        let (head, places) = pattern(&m.cfa, g);
        let (knots, ends) = tables.numbers();
        let origin = net.and_then(|n| n.origin(&m.cfa)).unwrap_or((0, 0));
        let mut frame = Frame {
            gpu: self,
            size: [w, h],
            fine: [w / SIDE, h / SIDE],
            places,
            around: g.steps.iter().map(|s| s.1.unsigned_abs()).sum::<usize>().max(3),
            most: 2.0 * g.shared,
            mix,
            kin: g.shared,
            model,
            shift: [origin.0, origin.1],
            asked: (w + origin.0).div_ceil(CELL),
            ends,
            key: format!("scene {:?}", m.cfa),
            head,
            data: Some(self.give(&m.data)?),
            tables: self.give(knots)?,
            seen: self.give(&[&g.seen[..], &g.network[..]].concat())?,
        };
        // At most three pictures of this size and a half are there at once, and little besides.
        let stable = frame.stable(&mut work)?;
        work.ends("brightness and colour")?;
        let tight = self.tight();
        if tight {
            frame.data = None;
            work.rest()?;
        }
        let clean = self.patches_in(&mut work, &stable, g)?;
        work.ends("patches")?;
        work.rest()?;
        if tight {
            frame.data = Some(self.give(&m.data)?);
        }
        let n = Numbers { cells: frame.coarse(), averaged: true, ..Default::default() };
        frame.in_place(&mut work, "hold", n, 16, 80, &[(1, frame.data()?), (2, &frame.tables), (3, &stable), (4, &clean)], &stable)?;
        let mut made = stable;
        let share = match net {
            Some(_) => {
                let share = self.space(w.div_ceil(2) * h)?;
                frame.over(&mut work, "shares", n, frame.size, ROWS, 16, 160, &[(2, &frame.tables), (4, &clean), (6, &share), (15, &frame.seen)])?;
                Some(share)
            }
            None => None,
        };
        drop(clean);
        work.rest()?;
        frame.even(&mut work, &made)?;
        frame.quiet(&mut work, &made)?;
        if let Some((net, share)) = net.zip(share) {
            let blocks = [frame.asked, (h + origin.1).div_ceil(CELL)];
            let asks = self.room(blocks[0] * blocks[1])?;
            frame.over(&mut work, "ask", Default::default(), blocks, LINES, 8, 4 * CELL * CELL, &[(16, &asks), (17, &share)])?;
            let asks = work.ask::<u32>(&asks, blocks[0] * blocks[1])?;
            work.rest()?;
            // While the processor looks for the tiles. Made once more: it was in the way meanwhile.
            let stable = frame.stable(&mut work)?;
            work.send()?;
            let begun = self.begun(net, &m.cfa)?;
            let asks = work.answer(asks)?;
            work.ends("brightness and colour")?;
            // A tile begins and ends with a cell of the network's pattern.
            let tiles = net.tiles_where(&m.cfa, [w, h], |xs, ys| {
                let within = |r: Range<usize>, o: usize| (r.start + o) / CELL..(r.end + o).div_ceil(CELL);
                let xs = within(xs, origin.0);
                within(ys, origin.1).any(|y| asks[y * blocks[0]..][xs.clone()].iter().any(|a| *a > 0))
            });
            if let Some(tiles) = tiles {
                let away = if tight { Some(work.take::<f32>(&made, w * h)?) } else { None };
                if away.is_some() {
                    // Next to nothing in its place.
                    made = self.space(1)?;
                    work.rest()?;
                }
                let input = Input { width: w, height: h, cfa: m.cfa, stable: &[], range, unit: None, share: &[], stop: g.stop };
                {
                    // Held to the sensor as they come, the clean rows take the place of the noisy.
                    let mut behind = Behind::new(self, &stable, w, DONE + KEPT)?;
                    let mut held = 0;
                    self.clean_in(net, &input, &stable, begun, &tiles, &mut work, |work, Clean { rows, of, ring }| {
                        // The ones below the last are not clean yet.
                        let end = if rows.end == h { h } else { rows.end.saturating_sub(frame.around).max(held) };
                        let some = std::mem::replace(&mut held, end)..end;
                        if some.is_empty() {
                            return Some(());
                        }
                        let n = Numbers { y: some.start, cells: frame.coarse(), ring, ..Default::default() };
                        let buffers = [(1, frame.data()?), (2, &frame.tables), (3, &stable), (4, of)];
                        behind.next(work, some.clone(), |work, made| frame.rows(work, "hold", n, [w, some.len()], 16, 80, &[&buffers[..], &[(5, made)]].concat()))
                    })?;
                    behind.take_place(&mut work)?;
                }
                work.ends("network")?;
                work.rest()?;
                let there = stable;
                frame.even(&mut work, &there)?;
                if let Some(away) = away {
                    work.rest()?;
                    made = self.give(&away)?;
                }
                frame.each(&mut work, "join", 4, &[(5, &made), (17, &share), (18, &there)])?;
            }
        }
        work.ends("brightness and colour")?;
        drop(frame);
        work.rest()?;
        Some(Held { picture: made })
    }

    /// Read a picture that is on the card into `out`.
    pub(crate) fn fetch(&self, held: &Held, out: &mut [f32], stop: crate::Stop) -> Option<()> {
        let since = Instant::now();
        self.work(stop).take_into(&held.picture, out)?;
        self.lap("brightness and colour", since);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use crate::denoise::{run_over, Guess, Noise};
    use crate::gpu::tests::card;
    use crate::noise::tests::{normals, XTRANS};
    use crate::noise::NoiseModel;
    use crate::{Cfa, Mosaic};

    /// A slope into the dark, edges, a weave, a clipped corner and a hot photosite, from hardly
    /// any noise to a picture drowned in it; sizes that are no whole number of cells.
    #[test]
    fn a_card_denoises_as_the_processor_does() {
        let Some(gpu) = card("a_card_denoises_as_the_processor_does") else { return };
        let (w, h) = (401, 175);
        let noise = normals(w * h, 7);
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), Cfa::Bayer([1, 2, 0, 1]), XTRANS] {
            for (gain, bright, strength) in [(2e-5, 0.9, 1.0), (4e-3, 0.3, 1.0), (2e-2, 0.12, 0.7), (6e-2, 0.05, 1.0)] {
                let model = NoiseModel { gain: [gain; 3], read: [gain * gain; 3], ..NoiseModel::none() };
                let data = (0..w * h)
                    .map(|i| {
                        let (x, y) = (i % w, i / w);
                        let edge = if x * 2 + y > 420 { 0.4 } else { 1.0 };
                        let weave = if y > 100 { 1.0 + 0.3 * (x as f32 * 0.9).sin() } else { 1.0 };
                        let v = bright * edge * weave * (y as f32 / h as f32) * [0.5, 1.0, 0.7][cfa.at(x, y)];
                        let v = v + model.variance(cfa.at(x, y), v).sqrt() * noise[i];
                        if (x, y) == (200, 60) || (x > 380 && y > 150) { 1.0 } else { v }
                    })
                    .collect();
                let m = Mosaic { width: w, height: h, data, cfa, wb: [2.0, 1.0, 1.5], cam_to_srgb: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]], iso: None, camera: String::new() };
                let run = |gpu| {
                    let mut m = m.clone();
                    run_over(&mut m, &Noise::frame(model), strength, Guess::BuiltIn, gpu, &|| false).map(|_| m)
                };
                let (here, there) = (run(None).unwrap(), run(Some(&gpu)));
                assert_eq!(gpu.fault(), None);
                let there = there.unwrap();
                // As parts of the noise at each photosite.
                let off = |i: usize| (here.data[i] - there.data[i]).abs() / model.variance(cfa.at(i % w, i / w), here.data[i]).sqrt();
                let worst = (0..w * h).map(|i| (off(i), i)).fold((0f32, 0), |a, b| if b.0 > a.0 { b } else { a });
                let mean = (0..w * h).map(off).sum::<f32>() / (w * h) as f32;
                println!("{cfa:?} gain {gain}: {:e} of the noise at {:?}, mean {mean:e}", worst.0, (worst.1 % w, worst.1 / w));
                // Without noise to speak of the scale is long and its numbers coarse, and two patches
                // equally alike but for their last bits may change places.
                let (most, typical) = if gain < 1e-4 { (0.5, 5e-4) } else { (1e-3, 1e-5) };
                assert!(worst.0 < most && mean < typical, "{worst:?} {mean}");
            }
        }
        let stages: Vec<&str> = gpu.laps().iter().map(|l| l.0).collect();
        assert!(stages.contains(&"network") && stages.contains(&"patches"));
    }
}

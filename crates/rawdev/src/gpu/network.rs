//! The denoising network ([`crate::denoise::small`]) on the card: the same tiles, weights and
//! seams, several tiles side by side. Of what lies between the frame and the answer only the
//! rows of one row of tiles are kept.

use super::device::{Gpu, Program, Room, Work};
use crate::denoise::layers::Conv;
use crate::denoise::small::{Input, Small, Tiles, SHARED, TILE, TRIM};
use crate::Cfa;
use std::ops::Range;
use wgpu::Buffer;

/// Tiles worked on together, so that the smallest maps still fill a large card: some 200 threads
/// for each thousand photosites across it. Their maps take 32 MB each.
const TOGETHER: usize = 4;
/// Rows of the frame one run of a program covers.
const ROWS: usize = 1024;
/// Clean rows that [`Gpu::clean_in`] hands on at once at most, and how many of those before are
/// still there then.
pub(super) const DONE: usize = 256;
pub(super) const KEPT: usize = 16;

/// Some clean rows: row `y` is row `y % ring` of `of`.
pub(super) struct Clean<'a> {
    pub rows: Range<usize>,
    pub of: &'a Buffer,
    pub ring: usize,
}

/// The stretches `rows` lie in among `ring` of them: the first of each, where it is, and how many.
fn stretches(rows: Range<usize>, ring: usize) -> impl Iterator<Item = [usize; 3]> {
    let mut at = rows.start;
    std::iter::from_fn(move || {
        let n = (rows.end.saturating_sub(at)).min(ring - at % ring);
        at += n;
        (n > 0).then(|| [at - n, (at - n) % ring, n])
    })
}

/// A convolution's weights as `network.wgsl` reads them.
struct Weights {
    /// Fours of channels read and written.
    fours: [usize; 2],
    inputs: usize,
    weights: Room,
    bias: Room,
    key: String,
}

impl Weights {
    /// `parts`: 4 for a layer that doubles, whose every fourth output belongs to the same one of
    /// four pixels; else 1.
    fn new(gpu: &Gpu, conv: &Conv, parts: usize) -> Option<Weights> {
        let taps = conv.taps();
        let (inputs, outputs) = (conv.inputs(), conv.outputs() / parts);
        let (ci, co) = (inputs.div_ceil(4), outputs.div_ceil(4));
        let mut w = vec![0f32; parts * co * ci * taps * 16];
        let mut b = vec![0f32; parts * co * 4];
        for part in 0..parts {
            for o in 0..outputs {
                let own = part * co + o / 4;
                b[own * 4 + o % 4] = conv.bias(o * parts + part);
                for i in 0..inputs {
                    for t in 0..taps {
                        w[(((own * ci + i / 4) * taps + t) * 4 + i % 4) * 4 + o % 4] = conv.weight(o * parts + part, t, i);
                    }
                }
            }
        }
        Some(Weights { fours: [ci, co], inputs, weights: gpu.give(&w)?, bias: gpu.give(&b)?, key: format!("network {ci} {co}") })
    }

    /// Run it over `tiles` maps of `side`² pixels.
    fn run(&self, work: &mut Work, entry: &str, side: usize, tiles: usize, from: &Buffer, to: &Buffer) -> Option<()> {
        let [ci, co] = self.fours;
        let source = || format!("const CI = {ci}u;\nconst CO = {co}u;\n{}", include_str!("network.wgsl"));
        // Pixels written, the window each is made from, and how many one thread does.
        let (across, down, taps, [wide, high]) = match entry {
            "halve" => (side / 2, side / 2, 4, [1, 1]),
            "double" => (2 * side, 2 * side, 1, [1, 1]),
            _ => (side, side, 9, [4, 2]),
        };
        let groups = [across.div_ceil(4 * wide) as u32, down.div_ceil(4 * high) as u32, (tiles * co).div_ceil(4) as u32];
        let cost = 2.0 * (across * down * tiles * taps * self.inputs * 4 * co) as f64;
        let program = Program { key: &self.key, entry, source: &source };
        work.run(program, &[side as u32, side as u32, tiles as u32], &[(1, from), (2, to), (3, &self.weights), (4, &self.bias)], groups, cost)
    }
}

/// See [`Gpu::begun`].
pub(super) struct Begun {
    head: Weights,
    tail: Weights,
    halve: [Weights; 2],
    double: [Weights; 2],
    blocks: Vec<Vec<[Weights; 2]>>,
    near: Room,
}

/// Fours of numbers the network reads of a cell.
fn inputs(net: &Small) -> usize {
    (2 * net.cell().pow(2) + 1).div_ceil(4)
}

/// The text of `tiles.wgsl` for a network.
fn source(net: &Small) -> String {
    let numbers = [("INPUTS", inputs(net)), ("CELL", net.cell())].map(|(k, v)| format!("const {k} = {v}u;\n")).concat();
    let more = [("TILE", TILE as isize), ("SHARED", SHARED as isize), ("TRIM", TRIM)].map(|(k, v)| format!("const {k} = {v};\n")).concat();
    format!("{numbers}{more}{}", include_str!("tiles.wgsl"))
}

/// A frame, its network, and how many rows of it are kept.
#[derive(Clone, Copy)]
struct Scan<'a> {
    net: &'a Small,
    f: &'a Input<'a>,
    period: usize,
    ring: usize,
}

impl Scan<'_> {
    /// For tile `tile` of the maps, which begins at `[x, y]`; or for the rows from `y` to `last`.
    fn numbers(&self, [x, y]: [isize; 2], tile: usize, last: usize) -> [u32; 11] {
        let Scan { net, f, period, ring } = *self;
        let unit = u32::from(f.unit.is_some());
        [f.width as u32, f.height as u32, x as i32 as u32, y as i32 as u32, tile as u32, (TILE / net.cell()) as u32, period as u32, f.range.to_bits(), unit, last as u32, ring as u32]
    }

    /// Run `entry` of `tiles.wgsl` for every photosite of `rows`; `each` is about how many
    /// operations one takes.
    fn over(&self, work: &mut Work, entry: &str, rows: Range<usize>, buffers: &[(u32, &Buffer)], each: f64) -> Option<()> {
        let w = self.f.width;
        for y in rows.clone().step_by(ROWS) {
            let n = ROWS.min(rows.end - y);
            let program = Program { key: &format!("tiles {}", self.net.cell()), entry, source: &|| source(self.net) };
            work.run(program, &self.numbers([0, y as isize], 0, y + n), buffers, [w.div_ceil(8) as u32, n.div_ceil(8) as u32, 1], each * (w * n) as f64)?;
        }
        Some(())
    }
}

impl Gpu {
    /// [`Small::clean`]. `None` also where the card failed or `stop` spoke: `fault` and `stop`
    /// tell which.
    pub(crate) fn clean(&self, net: &Small, f: &Input) -> Option<Vec<f32>> {
        let tiles = net.tiles(f)?;
        let t = std::time::Instant::now();
        let mut work = self.work(f.stop);
        let out = self.clean_from(net, f, &tiles, &mut work);
        self.lap("network", t);
        out
    }

    fn clean_from(&self, net: &Small, f: &Input, tiles: &Tiles, work: &mut Work) -> Option<Vec<f32>> {
        let stable = self.give(f.stable)?;
        let begun = self.begun(net, &f.cfa)?;
        let w = f.width;
        let made = self.space(w * f.height)?;
        self.clean_in(net, f, &stable, begun, tiles, work, |work, c| {
            stretches(c.rows, c.ring).try_for_each(|[row, at, n]| work.copy((c.of, at * w), (&made, row * w), n * w))
        })?;
        work.take(&made, w * f.height)
    }

    /// What [`Gpu::clean_in`] needs of the network whichever tiles it is to do: for the time in
    /// which those are still being looked for.
    pub(super) fn begun(&self, net: &Small, cfa: &Cfa) -> Option<Begun> {
        let layers = net.layers();
        let head = Weights::new(self, layers.head, 1)?;
        let tail = Weights::new(self, layers.tail, 1)?;
        let halve = [Weights::new(self, &layers.halve[0], 1)?, Weights::new(self, &layers.halve[1], 1)?];
        let double = [Weights::new(self, &layers.double[0], 4)?, Weights::new(self, &layers.double[1], 4)?];
        let mut blocks: Vec<Vec<[Weights; 2]>> = Vec::new();
        for pairs in layers.blocks {
            let two = |(a, b): (&Conv, &Conv)| Some([Weights::new(self, a, 1)?, Weights::new(self, b, 1)?]);
            blocks.push(pairs.into_iter().map(two).collect::<Option<_>>()?);
        }

        Some(Begun { head, tail, halve, double, blocks, near: self.give(&near(cfa))? })
    }

    /// [`Gpu::clean`] of a picture that is on the card, row after row: `done` gets every row once,
    /// in their order and at most [`DONE`] at a time, with [`KEPT`] before them. From then on
    /// `stable` is looked at below them only, so that what becomes of them may take its place.
    /// `f.stable` and `f.share` are not looked at.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn clean_in(&self, net: &Small, f: &Input, stable: &Buffer, begun: Begun, tiles: &Tiles, work: &mut Work, mut done: impl FnMut(&mut Work, Clean) -> Option<()>) -> Option<()> {
        let (w, h, cell) = (f.width, f.height, net.cell());
        let (n, inputs) = (TILE / cell, inputs(net));
        let Begun { head, tail, halve, double, blocks, near } = begun;
        let unit = self.give(f.unit.unwrap_or(&[1.0]))?;
        let source = || source(net);
        let key = format!("tiles {cell}");
        let program = |entry| Program { key: &key, entry, source: &source };
        let scan = Scan { net, f, period: tiles.period, ring: (TILE + KEPT).min(h) };
        let numbers = |x: isize, y: isize, tile: usize| scan.numbers([x, y], tile, h);

        let together = if self.tight() { 1 } else { TOGETHER.min(tiles.at.len()) };
        let map = |side: usize, fours: usize| self.room(together * (side + 2) * (side + 2) * fours * 4);
        let input = map(n, inputs)?;
        let answer = map(n, cell * cell / 4)?;
        let at = [map(n, head.fours[1])?, map(n / 2, halve[0].fours[1])?, map(n / 4, halve[1].fours[1])?];
        // Between the two halves of a block.
        let between = [map(n, head.fours[1])?, map(n / 2, halve[0].fours[1])?, map(n / 4, halve[1].fours[1])?];
        let [mean, sum, weight] = [self.room(w * scan.ring)?, self.room(w * scan.ring)?, self.room(w * scan.ring)?];
        // The first row that is not handed on yet.
        let mut next = 0;
        let mut finish = |work: &mut Work, to: usize| -> Option<()> {
            while next < to {
                let rows = next..(next + DONE).min(to);
                next = rows.end;
                scan.over(work, "end", rows.clone(), &[(1, stable), (8, &sum), (9, &weight)], 4.0)?;
                // Nobody looks at the ones further up again: the sums of others take their place.
                let over = rows.start.saturating_sub(KEPT)..rows.end.saturating_sub(KEPT);
                done(work, Clean { rows, of: &sum, ring: scan.ring })?;
                stretches(over, scan.ring).try_for_each(|[_, at, n]| work.clear(&sum, at * w, n * w))?;
            }
            Some(())
        };
        let whole = TILE.div_ceil(8) as u32;
        // How far down there is a mean.
        let mut known = 0;
        for row in tiles.at.chunk_by(|a, b| a.1 == b.1) {
            let (top, bottom) = (row[0].1.max(0) as usize, ((row[0].1 + TILE as isize) as usize).min(h));
            finish(work, top)?;
            scan.over(work, "local_mean", top.max(known)..bottom, &[(1, stable), (2, &mean), (3, &near)], 200.0)?;
            known = bottom;
            for some in row.chunks(together) {
                for (i, t) in some.iter().enumerate() {
                    let buffers = [(1, stable), (4, &mean), (5, &unit), (6, &input)];
                    work.run(program("fetch"), &numbers(t.0, t.1, i), &buffers, [n.div_ceil(8) as u32, n.div_ceil(8) as u32, 1], 20.0 * (TILE * TILE) as f64)?;
                }
                let k = some.len();
                let all = |work: &mut Work, blocks: &[[Weights; 2]], l: usize| -> Option<()> {
                    for [a, b] in blocks {
                        a.run(work, "cut", n >> l, k, &at[l], &between[l])?;
                        b.run(work, "add", n >> l, k, &between[l], &at[l])?;
                    }
                    Some(())
                };
                head.run(work, "cut", n, k, &input, &at[0])?;
                all(work, &blocks[0], 0)?;
                halve[0].run(work, "halve", n, k, &at[0], &at[1])?;
                all(work, &blocks[1], 1)?;
                halve[1].run(work, "halve", n / 2, k, &at[1], &at[2])?;
                all(work, &blocks[2], 2)?;
                double[0].run(work, "double", n / 4, k, &at[2], &at[1])?;
                all(work, &blocks[3], 1)?;
                double[1].run(work, "double", n / 2, k, &at[1], &at[0])?;
                all(work, &blocks[4], 0)?;
                tail.run(work, "same", n, k, &at[0], &answer)?;
                // One after the other: neighbours write to the same photosites.
                for (i, t) in some.iter().enumerate() {
                    work.run(program("join"), &numbers(t.0, t.1, i), &[(7, &answer), (8, &sum), (9, &weight)], [whole, whole, 1], 20.0 * (TILE * TILE) as f64)?;
                }
            }
        }
        finish(work, h)
    }
}

/// For each place of the 6×6 pattern: how many photosites of its colour the 9×9 around it hold,
/// then the steps to them.
fn near(cfa: &Cfa) -> Vec<i32> {
    let mut out = vec![0i32; 36 * 82 * 2];
    for (place, list) in out.chunks_exact_mut(82 * 2).enumerate() {
        let (x, y) = (place % 6 + 6, place / 6 + 6);
        let mut n = 0;
        for i in 0..81 {
            let (dx, dy) = (i % 9, i / 9);
            if cfa.at(x + dx - 4, y + dy - 4) == cfa.at(x, y) {
                n += 1;
                (list[2 * n], list[2 * n + 1]) = (dx as i32 - 4, dy as i32 - 4);
            }
        }
        list[0] = n as i32;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::denoise::small::built_in;
    use crate::gpu::tests::card;
    use crate::noise::tests::{normals, XTRANS};

    /// Texture, a slope and noise of deviation 1, over two tiles and past every edge.
    #[test]
    fn a_card_answers_as_the_processor_does() {
        let Some(gpu) = card("a_card_answers_as_the_processor_does") else { return };
        let (w, h) = (900, 130);
        let noise = normals(w * h, 5);
        let stable: Vec<f32> = (0..w * h)
            .map(|i| {
                let (x, y) = ((i % w) as f32, (i / w) as f32);
                30.0 + 0.05 * x + 9.0 * (x * 0.21).sin() * (y * 0.13).sin() + noise[i]
            })
            .collect();
        let unit: Vec<f32> = (0..w * h).map(|i| 0.6 + 0.3 * ((i % w) as f32 * 0.01).sin()).collect();
        let all = vec![1.0; w * h];
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), Cfa::Bayer([1, 2, 0, 1]), XTRANS] {
            let net = built_in(&cfa).unwrap();
            for unit in [None, Some(&unit[..])] {
                let f = Input { width: w, height: h, cfa, stable: &stable, range: 180.0, unit, share: &all, stop: &|| false };
                let (here, there) = (net.clean(&f).unwrap(), gpu.clean(net, &f));
                assert_eq!(gpu.fault(), None);
                let worst = here.iter().zip(&there.unwrap()).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
                println!("{cfa:?}: {worst:e} of the noise");
                assert!(worst < 2e-3, "{cfa:?}: {worst}");
                let moved = here.iter().zip(&stable).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
                assert!(moved > 1.0, "nothing was cleaned");
            }
        }
        // Told to stop, it has no answer, and nothing is wrong with the card.
        let net = built_in(&Cfa::Bayer([0, 1, 1, 2])).unwrap();
        let f = Input { width: w, height: h, cfa: Cfa::Bayer([0, 1, 1, 2]), stable: &stable, range: 180.0, unit: None, share: &all, stop: &|| true };
        assert!(gpu.clean(net, &f).is_none() && gpu.fault().is_none());
    }

    /// Of sums and means only one row of tiles is kept: over several, and where none is asked for
    /// between two of them, the clean picture is still the processor's.
    #[test]
    fn rows_of_tiles_follow_each_other() {
        let Some(gpu) = card("rows_of_tiles_follow_each_other") else { return };
        // Tiles begin every 672 rows: five rows of them, the middle one left out.
        let (w, h) = (60, 3000);
        let noise = normals(w * h, 6);
        let stable: Vec<f32> = (0..w * h).map(|i| 30.0 + 9.0 * ((i % w) as f32 * 0.21).sin() * ((i / w) as f32 * 0.13).sin() + noise[i]).collect();
        let share: Vec<f32> = (0..w * h).map(|i| f32::from(!(700..2700).contains(&(i / w)))).collect();
        let cfa = Cfa::Bayer([0, 1, 1, 2]);
        let net = built_in(&cfa).unwrap();
        let f = Input { width: w, height: h, cfa, stable: &stable, range: 180.0, unit: None, share: &share, stop: &|| false };
        let tiles = net.tiles(&f).unwrap();
        let rows: Vec<isize> = tiles.at.iter().map(|t| t.1).collect();
        assert!(rows.len() > 2 && rows.windows(2).any(|r| r[1] - r[0] > TILE as isize), "{rows:?}");
        let (here, there) = (net.clean(&f).unwrap(), gpu.clean(net, &f).unwrap());
        let off = |i: usize| if share[i] > 0.0 { (here[i] - there[i]).abs() } else { 0.0 };
        let worst = (0..w * h).map(off).fold(0f32, f32::max);
        println!("{worst:e} of the noise");
        assert!(worst < 2e-3, "{worst}");
    }
}

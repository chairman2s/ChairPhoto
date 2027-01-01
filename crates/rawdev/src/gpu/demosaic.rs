//! The demosaic net ([`crate::demosaic`]) on the card, strip by strip.

use super::device::{Gpu, Left, Program, Room, Work};
use super::Held;
use crate::conv::Weights;
use crate::demosaic::{mixed, Mirror, Net, Planes, E, MISSING, SOFT};
use crate::level::{Level, Shifts};
use crate::wide::wide;
use crate::{Cfa, Linear, Mosaic, Stop};
use rayon::prelude::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use wgpu::Buffer;

/// Rows of quads in a strip, a multiple of 3 for X-Trans.
const ROWS: usize = 192;
/// Channels in fours; both nets have 16.
const FOURS: usize = 4;

/// Weights of outputs in fours for one input after the other: `[set][input][four]`.
fn by_input(sets: &[Weights]) -> Vec<f32> {
    let of = |k: &Weights| -> Vec<f32> {
        let outputs = k.outputs.next_multiple_of(4);
        (0..k.inputs * outputs).map(|at| if at % outputs < k.outputs { k.weight(at % outputs, at / outputs) } else { 0.0 }).collect()
    };
    sets.iter().flat_map(of).collect()
}

/// The same for a 3×3 window over the channels: `[set][place][four in][four out]`, four by four.
fn dense(sets: &[Weights]) -> Vec<f32> {
    let of = |k: &Weights| -> Vec<f32> {
        let one = |at: usize| {
            let (o, i, g, input, t) = (at % 4, at / 4 % 4, at / 16 % FOURS, at / 16 / FOURS % FOURS, at / 16 / FOURS / FOURS);
            let (o, i) = (g * 4 + o, input * 4 + i);
            if o < k.outputs { k.weight(o, i * 9 + t) } else { 0.0 }
        };
        (0..9 * FOURS * FOURS * 16).map(one).collect()
    };
    sets.iter().flat_map(of).collect()
}

fn bias(sets: &[Weights]) -> Vec<f32> {
    sets.iter().flat_map(|k| (0..FOURS * 4).map(|o| if o < k.outputs { k.bias(o) } else { 0.0 })).collect()
}

impl Gpu {
    /// [`crate::demosaic::fill_in`] on the card; `None` once it fails or `stop` says so.
    pub(crate) fn fill_in(&self, m: &Mosaic, stop: Stop) -> Option<Planes> {
        let since = Instant::now();
        let mut work = self.work(stop);
        let Some(mut strips) = self.strips(m, Held { picture: self.give(&m.data)? })? else {
            return Some(crate::demosaic::fill_in(m));
        };
        strips.all(&mut work)?;
        let made: Vec<f32> = work.take(&strips.missing, 2 * m.width * m.height)?;
        self.lap("demosaic", since);
        // Nothing after this stage would mend a value that is no number.
        self.numbers(m, made.par_iter().all(|v| v.is_finite()))?;
        Some(woven(m, &made))
    }

    /// The picture of a frame: [`Gpu::fill_in`], held to the measured level and through the
    /// camera matrix `k`, written straight from what the card sends into `out` where that has the
    /// size. `there`: the same frame, where the card has it and may have begun.
    pub(crate) fn picture(&self, m: &Mosaic, there: Option<Strips>, k: &[[f32; 3]; 3], out: Vec<f32>, stop: Stop) -> Option<Linear> {
        let (w, h) = (m.width, m.height);
        let one = matches!(m.cfa, Cfa::Bayer(_)) && Net::of(m).is_some();
        if !one {
            let mut planes = self.fill_in(m, stop)?;
            crate::level::hold(m, &mut planes);
            return Some(planes.to_linear(k));
        }
        let since = Instant::now();
        let mut strips = match there {
            Some(strips) => strips,
            None => self.strips(m, Held { picture: self.give(&m.data)? })??,
        };
        let mut work = self.go_on(strips.left.take(), stop);
        // While the card is at work, see where the picture is to be held.
        let of = || crate::told(Some(self), "level measured", || Level::of(m));
        let (level, begun) = rayon::join(of, || strips.up_to(0, &mut work).and_then(|()| work.send()));
        begun?;
        let shifts = match level {
            Some(level) => {
                strips.all(&mut work)?;
                let areas = [w.div_ceil(24), h.div_ceil(24)];
                let sums = self.room(areas[0] * areas[1] * 8)?;
                let source = || self::source(strips.net);
                for y in (0..areas[1]).step_by(ROWS) {
                    let rows = ROWS.min(areas[1] - y);
                    let numbers = [w, h, 0, 0, 0, y, 0, 0].map(|v| v as u32);
                    let program = Program { key: "demosaic 2", entry: "gather", source: &source };
                    work.run(program, &numbers, &[(12, &strips.missing), (13, &sums)], [areas[0].div_ceil(8) as u32, rows.div_ceil(8) as u32, 1], (600 * rows * areas[0]) as f64)?;
                }
                let sums: Vec<f32> = work.take(&sums, areas[0] * areas[1] * 8)?;
                Some(level.shifts(&by_colour(m, &sums)))
            }
            None => None,
        };
        let mut rgb = out;
        if rgb.len() != 3 * w * h {
            rgb = vec![0f32; 3 * w * h];
        }
        let good = AtomicBool::new(true);
        let missing = Buffer::clone(&strips.missing);
        let make = |work: &mut Work, numbers: usize| strips.up_to(numbers / (2 * w), work);
        work.read_made(&missing, 2 * w * h, 2 * w, make, |first, made: &[f32]| {
            let y0 = first / (2 * w);
            rgb[3 * w * y0..].par_chunks_mut(3 * w).zip(made.par_chunks(2 * w)).enumerate().for_each_init(
                || vec![0f32; 3 * w],
                |line, (y, (row, made))| {
                    if !finite(made) {
                        good.store(false, Ordering::Relaxed);
                    }
                    pixels(m, y0 + y, made, shifts.as_ref(), k, line, row);
                },
            );
        })?;
        self.lap("demosaic", since);
        self.numbers(m, good.into_inner())?;
        Some(Linear { width: w, height: h, rgb })
    }

    /// Nothing after this stage would mend a value that is no number.
    fn numbers(&self, m: &Mosaic, good: bool) -> Option<()> {
        if !good && m.data.par_iter().all(|v| v.is_finite()) {
            self.fail("the graphics card's answer holds values that are no numbers");
        }
        self.fault().is_none().then_some(())
    }

    /// Ready to fill in frame `m`, strip by strip, of which only the size, the pattern and the
    /// white balance are looked at: its numbers are `there`. The inner `None`: a frame no net does.
    #[allow(clippy::option_option)]
    pub(crate) fn strips(&self, m: &Mosaic, there: Held) -> Option<Option<Strips>> {
        let Some((net, sx, sy)) = Net::of(m) else { return Some(None) };
        let (w, h) = (m.width, m.height);
        let side = 2 * net.phases;
        let (reach, margin) = around(net);
        let across = (w + sx).div_ceil(side) * net.phases;
        let down = (h + sy).div_ceil(side) * net.phases;
        if net.channels != FOURS * 4 {
            self.fail("the demosaic net has another shape");
            return None;
        }
        let fold = |mirror: Mirror, quads: usize| (0..2 * (quads + margin)).map(move |i| mirror.at(i as isize - margin as isize) as u32);
        let folds: Vec<u32> = fold(Mirror::new(w, sx, side), across).chain(fold(Mirror::new(h, sy, side), down)).collect();
        let gains: Vec<f32> = (0..36).map(|i| m.wb[m.cfa.at(i % 6, i / 6)]).collect();
        let map = || self.room((across + 2 * reach) * (ROWS + 2 * reach) * FOURS * 4);
        let both = |k: &Weights| Some((self.give(&dense(std::slice::from_ref(k)))?, self.give(&bias(std::slice::from_ref(k)))?));
        Some(Some(Strips {
            net,
            size: [w, h],
            begin: [sx, sy],
            quads: [across, down],
            made: 0,
            left: None,
            frame: there.picture,
            folds: self.give(&folds)?,
            gains: self.give(&gains)?,
            input: self.room(4 * (across + margin) * (ROWS + margin))?,
            maps: [map()?, map()?],
            first: (self.give(&by_input(&net.first))?, self.give(&bias(&net.first))?),
            body: net.body.iter().map(both).collect::<Option<_>>()?,
            last: (self.give(&dense(&net.last))?, self.give(&bias(&net.last))?),
            windows: self.give(&by_input(&net.windows))?,
            missing: self.room(2 * w * h)?,
        }))
    }

    /// Do `beside` while the card goes on with the strips, and then let it be.
    pub(crate) fn meanwhile<T>(&self, strips: &mut Strips, stop: Stop, beside: impl FnOnce() -> T) -> Option<T> {
        let over = AtomicBool::new(false);
        std::thread::scope(|s| {
            let on = s.spawn(|| {
                let mut work = self.go_on(strips.left.take(), stop);
                while !over.load(Ordering::Relaxed) && !strips.done() {
                    strips.next(&mut work)?;
                    work.send()?;
                }
                strips.left = Some(work.leave()?);
                Some(())
            });
            let made = beside();
            over.store(true, Ordering::Relaxed);
            let on = on.join().unwrap_or_else(|e| std::panic::resume_unwind(e));
            on.map(|()| made)
        })
    }

    /// Begin again with the numbers of `m`, which are others now.
    pub(crate) fn anew(&self, strips: &mut Strips, m: &Mosaic) -> Option<()> {
        strips.made = 0;
        self.give_at(&strips.frame, 0, &m.data)
    }
}

/// A frame on the card that is being filled in: for each photosite the two colours its filter
/// does not have.
pub(crate) struct Strips {
    net: &'static Net,
    size: [usize; 2],
    /// Where the frame lies on the net's pattern.
    begin: [usize; 2],
    /// Across and down.
    quads: [usize; 2],
    /// Rows of quads whose work is written down.
    made: usize,
    left: Option<Left>,
    frame: Room,
    folds: Room,
    gains: Room,
    input: Room,
    maps: [Room; 2],
    first: (Room, Room),
    body: Vec<(Room, Room)>,
    last: (Room, Room),
    windows: Room,
    missing: Room,
}

impl Strips {
    fn done(&self) -> bool {
        self.made >= self.quads[1]
    }

    /// Write down the work for the strips that the first `rows` rows of photosites need, and for
    /// the next two: the card is to have something to do while those are looked at.
    fn up_to(&mut self, rows: usize, work: &mut Work) -> Option<()> {
        while !self.done() && 2 * self.made < rows + self.begin[1] + 4 * ROWS {
            self.next(work)?;
        }
        Some(())
    }

    fn all(&mut self, work: &mut Work) -> Option<()> {
        self.up_to(self.size[1], work)
    }

    /// Write down the work for the next strip.
    fn next(&mut self, work: &mut Work) -> Option<()> {
        let Strips { net, size: [w, h], begin: [sx, sy], quads: [across, down], made: y, .. } = *self;
        let (reach, margin) = around(net);
        let source = || self::source(net);
        let key = format!("demosaic {}", 2 * net.phases);
        let program = |entry| Program { key: &key, entry, source: &source };
        let groups = |x: usize, y: usize| [x.div_ceil(8) as u32, y.div_ceil(8) as u32, 1];
        let rows = ROWS.min(down - y);
        let numbers = [w, h, sx, sy, across, y, rows].map(|v| v as u32);
        let whole = groups(across + 2 * reach, rows + 2 * reach);
        let eights = groups((across + 2 * reach).div_ceil(4), (rows + 2 * reach).div_ceil(2));
        let quads = (across * rows) as f64;
        let Strips { frame, folds, gains, input, maps, first, body, last, windows, missing, .. } = &*self;
        work.run(program("open"), &numbers, &[(1, frame), (2, folds), (3, gains), (4, input)], groups(2 * (across + margin), 2 * (rows + margin)), 40.0 * quads)?;
        let cost = (net.first_side.pow(2) * net.channels * 2) as f64 * quads;
        work.run(program("first"), &numbers, &[(5, input), (6, &first.0), (7, &first.1), (8, &maps[0])], whole, cost)?;
        let dense = (9 * net.channels * net.channels * 2) as f64 * quads;
        for (d, (weights, bias)) in body.iter().enumerate() {
            work.run(program("body"), &numbers, &[(7, bias), (8, &maps[(d + 1) % 2]), (9, &maps[d % 2]), (10, weights)], eights, dense)?;
        }
        let cost = dense + (net.skip_side.pow(2) * 8 * (net.extra + 1) * 2) as f64 * quads;
        let buffers: [(u32, &Buffer); 6] = [(5, input), (6, windows), (7, &last.1), (9, &maps[body.len() % 2]), (10, &last.0), (11, missing)];
        work.run(program("last"), &numbers, &buffers, groups(across, rows), cost)?;
        self.made += rows;
        Some(())
    }
}

/// How far a net looks past a strip: in quads, and in photosites.
fn around(net: &Net) -> (usize, usize) {
    let reach = net.body.len() + 1;
    (reach, (2 * reach + (net.first_side - 2) / 2).max((net.skip_side - 2) / 2))
}

fn source(net: &Net) -> String {
    let (reach, margin) = around(net);
    let consts = [("PHASES", net.phases), ("FIRST", net.first_side), ("WINDOW", net.skip_side), ("EXTRA", net.extra), ("REACH", reach), ("MARGIN", margin)];
    let whole: String = consts.iter().map(|(k, v)| format!("const {k} = {v}u;\n")).collect();
    format!("{whole}const E = {E:?};\nconst SOFT = {SOFT:?};\n{}", include_str!("demosaic.wgsl"))
}

/// The card's sums, two colours for each place of a filter's cell, in the order of
/// [`Level::filled`].
fn by_colour(m: &Mosaic, sums: &[f32]) -> Vec<f32> {
    let mut out = vec![0f32; sums.len() / 8 * 12];
    out.par_chunks_mut(12).zip(sums.par_chunks_exact(8)).for_each(|(out, sums)| {
        for (i, v) in sums.iter().enumerate() {
            let place = i / 2;
            out[MISSING[m.cfa.at(place % 2, place / 2)][i % 2] * 4 + place] = *v;
        }
    });
    out
}

#[inline(always)]
fn finite_all(v: &[f32]) -> bool {
    v.iter().fold(true, |all, v| all & (v.abs() < f32::INFINITY))
}
wide!(fn finite(v: &[f32]) -> bool = finite_all);

/// Row `y` of a Bayer frame as pixels: what was measured and what was `made` for it in `line`,
/// one colour after the other, shifted, and through the matrix `k` into `row`.
fn pixels(m: &Mosaic, y: usize, made: &[f32], shifts: Option<&Shifts>, k: &[[f32; 3]; 3], line: &mut [f32], row: &mut [f32]) {
    let w = m.width;
    let own = [0, 1].map(|x| m.cfa.at(x, y));
    let data = &m.data[y * w..][..w];
    for (first, own) in own.into_iter().enumerate() {
        let gain = m.wb[own];
        for (to, v) in line[own * w..][..w].iter_mut().zip(data).skip(first).step_by(2) {
            *to = v * gain;
        }
        for (i, c) in MISSING[own].into_iter().enumerate() {
            for (to, two) in line[c * w..][..w].iter_mut().zip(made.chunks_exact(2)).skip(first).step_by(2) {
                *to = two[i];
            }
        }
    }
    if let Some(shifts) = shifts {
        line.chunks_exact_mut(w).enumerate().for_each(|(c, plane)| shifts.shift(c, y, plane));
    }
    mixed([0, 1, 2].map(|c| &line[c * w..][..w]), k, row);
}

/// The picture of what was measured and of the two colours made for each photosite.
fn woven(m: &Mosaic, made: &[f32]) -> Planes {
    let w = m.width;
    let mut rgb = [0; 3].map(|_| vec![0f32; m.data.len()]);
    let [r, g, b] = &mut rgb;
    r.par_chunks_mut(w).zip(g.par_chunks_mut(w)).zip(b.par_chunks_mut(w)).enumerate().for_each(|(y, ((r, g), b))| {
        let to = [r, g, b];
        for (x, (v, made)) in m.data[y * w..].iter().zip(made[2 * y * w..].chunks_exact(2)).enumerate().take(w) {
            let own = m.cfa.at(x, y);
            to[own][x] = v * m.wb[own];
            to[MISSING[own][0]][x] = made[0];
            to[MISSING[own][1]][x] = made[1];
        }
    });
    Planes { width: w, height: m.height, rgb }
}

#[cfg(test)]
mod tests {
    use crate::gpu::tests::card;
    use crate::gpu::Held;
    use crate::testing::{frame, CFAS};
    use crate::Cfa;

    /// Every way a frame can lie on the pattern, odd sizes, more than one strip, and a sliver
    /// that is averaged.
    #[test]
    fn a_card_fills_in_as_the_processor_does() {
        let Some(gpu) = card("a_card_fills_in_as_the_processor_does") else { return };
        let scene = |x: f32, y: f32| {
            let v = 0.3 + 0.28 * (x * 0.6 + y * 0.35).sin();
            [v, if x > 40.0 { 0.9 * v } else { 0.2 }, 1.3 * v - 0.12]
        };
        let shifted = |x: usize, y: usize| Cfa::XTrans(std::array::from_fn(|r| std::array::from_fn(|c| CFAS[1].at(c + x, r + y) as u8)));
        let cfas = [CFAS[0], Cfa::Bayer([1, 0, 2, 1]), Cfa::Bayer([1, 2, 0, 1]), Cfa::Bayer([2, 1, 1, 0]), CFAS[1], shifted(1, 4), shifted(5, 2)];
        for (cfa, (w, h)) in cfas.into_iter().zip([(97, 403), (64, 51), (33, 16), (120, 90), (101, 400), (77, 60), (12, 90)]) {
            let m = frame(w, h, cfa, scene);
            let here = crate::demosaic::fill_in(&m);
            let there = gpu.fill_in(&m, &|| false);
            assert_eq!(gpu.fault(), None);
            let worst = here.rgb.iter().flatten().zip(there.unwrap().rgb.iter().flatten()).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
            println!("{cfa:?} {w}x{h}: {worst:e}");
            assert!(worst < 2e-5, "{cfa:?}: {worst}");
        }
    }

    /// Begun while something else is done beside, and begun again with other numbers, a picture
    /// is what it is when it is made at once.
    #[test]
    fn a_picture_begun_early_is_the_same() {
        let Some(gpu) = card("a_picture_begun_early_is_the_same") else { return };
        let of = |k: f32| frame(120, 1300, CFAS[0], move |x, y| [0.3 + 0.28 * (x * k + y * 0.35).sin(), 0.4, 0.5 - 0.2 * (y * k).cos()]);
        let (first, second) = (of(0.6), of(0.9));
        let k = [[1.0, 0.1, 0.0], [0.0, 1.0, 0.0], [0.2, 0.0, 1.0]];
        let go = || false;
        let at_once = [&first, &second].map(|m| gpu.picture(m, None, &k, Vec::new(), &go).unwrap());
        for millis in [0, 30, 2000] {
            let held = Held { picture: gpu.give(&first.data).unwrap() };
            let mut strips = gpu.strips(&first, held).unwrap().unwrap();
            let wait = || std::thread::sleep(std::time::Duration::from_millis(millis));
            gpu.meanwhile(&mut strips, &go, wait).unwrap();
            if millis == 30 {
                gpu.anew(&mut strips, &second).unwrap();
            }
            let m = [&first, &second][usize::from(millis == 30)];
            let made = gpu.picture(m, Some(strips), &k, vec![f32::NAN; 3 * m.data.len()], &go).unwrap();
            assert!(made.rgb == at_once[usize::from(millis == 30)].rgb, "{millis} ms: {:?}", gpu.fault());
        }
    }
}

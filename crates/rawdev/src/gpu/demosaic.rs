//! The demosaic net ([`crate::demosaic`]) on the card, strip by strip.

use super::device::{Gpu, Program};
use crate::conv::Weights;
use crate::demosaic::{Mirror, Net, Planes, E, MISSING, SOFT};
use crate::{Mosaic, Stop};
use rayon::prelude::*;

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
        let Some((net, sx, sy)) = Net::of(m) else {
            return Some(crate::demosaic::fill_in(m));
        };
        let since = std::time::Instant::now();
        let (w, h) = (m.width, m.height);
        let side = 2 * net.phases;
        let reach = net.body.len() + 1;
        let margin = (2 * reach + (net.first_side - 2) / 2).max((net.skip_side - 2) / 2);
        let across = (w + sx).div_ceil(side) * net.phases;
        let down = (h + sy).div_ceil(side) * net.phases;
        if net.channels != FOURS * 4 {
            self.fail("the demosaic net has another shape");
            return None;
        }

        let consts = [("PHASES", net.phases), ("FIRST", net.first_side), ("WINDOW", net.skip_side), ("EXTRA", net.extra), ("REACH", reach), ("MARGIN", margin)];
        let source = || {
            let whole: String = consts.iter().map(|(k, v)| format!("const {k} = {v}u;\n")).collect();
            format!("{whole}const E = {E:?};\nconst SOFT = {SOFT:?};\n{}", include_str!("demosaic.wgsl"))
        };
        let key = format!("demosaic {side}");
        let program = |entry| Program { key: &key, entry, source: &source };

        let fold = |mirror: Mirror, quads: usize| (0..2 * (quads + margin)).map(move |i| mirror.at(i as isize - margin as isize) as u32);
        let folds: Vec<u32> = fold(Mirror::new(w, sx, side), across).chain(fold(Mirror::new(h, sy, side), down)).collect();
        let gains: Vec<f32> = (0..36).map(|i| m.wb[m.cfa.at(i % 6, i / 6)]).collect();
        let (frame, folds, gains) = (self.give(&m.data)?, self.give(&folds)?, self.give(&gains)?);
        let input = self.room(4 * (across + margin) * (ROWS + margin))?;
        let map = || self.room((across + 2 * reach) * (ROWS + 2 * reach) * FOURS * 4);
        let maps = [map()?, map()?];
        let (first, first_bias) = (self.give(&by_input(&net.first))?, self.give(&bias(&net.first))?);
        let (last, last_bias) = (self.give(&dense(&net.last))?, self.give(&bias(&net.last))?);
        let windows = self.give(&by_input(&net.windows))?;
        let body: Vec<_> = net.body.iter().map(|k| Some((self.give(&dense(std::slice::from_ref(k)))?, self.give(&bias(std::slice::from_ref(k)))?))).collect::<Option<_>>()?;
        let missing = self.room(2 * w * h)?;

        let mut work = self.work(stop);
        let groups = |x: usize, y: usize| [x.div_ceil(8) as u32, y.div_ceil(8) as u32, 1];
        for y in (0..down).step_by(ROWS) {
            let rows = ROWS.min(down - y);
            let numbers = [w, h, sx, sy, across, y, rows].map(|v| v as u32);
            let whole = groups(across + 2 * reach, rows + 2 * reach);
            let quads = (across * rows) as f64;
            work.run(program("open"), &numbers, &[(1, &frame), (2, &folds), (3, &gains), (4, &input)], groups(2 * (across + margin), 2 * (rows + margin)), 40.0 * quads)?;
            let cost = (net.first_side.pow(2) * net.channels * 2) as f64 * quads;
            work.run(program("first"), &numbers, &[(5, &input), (6, &first), (7, &first_bias), (8, &maps[0])], whole, cost)?;
            let dense = (9 * net.channels * net.channels * 2) as f64 * quads;
            for (d, (weights, bias)) in body.iter().enumerate() {
                work.run(program("body"), &numbers, &[(7, bias), (8, &maps[(d + 1) % 2]), (9, &maps[d % 2]), (10, weights)], whole, dense)?;
            }
            let cost = dense + (net.skip_side.pow(2) * 8 * (net.extra + 1) * 2) as f64 * quads;
            let buffers = [(5, &input), (6, &windows), (7, &last_bias), (9, &maps[body.len() % 2]), (10, &last), (11, &missing)];
            work.run(program("last"), &numbers, &buffers, groups(across, rows), cost)?;
        }
        let made: Vec<f32> = work.take(&missing, 2 * w * h)?;
        // Nothing after this stage would mend a value that is no number.
        if made.par_iter().any(|v| !v.is_finite()) && m.data.par_iter().all(|v| v.is_finite()) {
            self.fail("the graphics card's answer holds values that are no numbers");
            return None;
        }
        let planes = woven(m, &made);
        self.lap("demosaic", since);
        Some(planes)
    }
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
}

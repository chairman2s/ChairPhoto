//! Frames for the stage tests.
use crate::{Cfa, Mosaic};

pub const CFAS: [Cfa; 2] = [
    Cfa::Bayer([0, 1, 1, 2]),
    Cfa::XTrans([
        [1, 1, 0, 1, 1, 2],
        [1, 1, 2, 1, 1, 0],
        [2, 0, 1, 0, 2, 1],
        [1, 1, 2, 1, 1, 0],
        [1, 1, 0, 1, 1, 2],
        [0, 2, 1, 2, 0, 1],
    ]),
];

/// A clean frame of `scene(x, y)`, given as balanced RGB, white balance (2, 1, 1.5).
pub fn frame(width: usize, height: usize, cfa: Cfa, scene: impl Fn(f32, f32) -> [f32; 3]) -> Mosaic {
    let wb = [2.0, 1.0, 1.5];
    let data = (0..width * height)
        .map(|i| {
            let c = cfa.at(i % width, i / width);
            scene((i % width) as f32, (i / width) as f32)[c] / wb[c]
        })
        .collect();
    Mosaic {
        width,
        height,
        data,
        cfa,
        wb,
        cam_to_srgb: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        iso: None,
        camera: "test".into(),
    }
}

/// How strongly a plane repeats the filter pattern: in every `window`² area, the spread of the
/// means taken at each place of a `side`×`side` cell, over the area's level. `(median, worst)`.
/// A picture of a flat scene has none; a grid of dots with the pattern's period shows here even
/// where its sign changes from place to place and a mean over the frame would hide it.
pub fn mesh(plane: &[f32], width: usize, side: usize, window: usize) -> (f32, f32) {
    let height = plane.len() / width;
    let window = window / side * side;
    let mut all = Vec::new();
    for y0 in (0..=height - window).step_by(window) {
        for x0 in (0..=width - window).step_by(window) {
            let mut sums = vec![0f64; side * side];
            for y in 0..window {
                for x in 0..window {
                    sums[y % side * side + x % side] += plane[(y0 + y) * width + x0 + x] as f64;
                }
            }
            let level = sums.iter().sum::<f64>() / sums.len() as f64;
            let spread = sums.iter().map(|s| (s - level).powi(2)).sum::<f64>() / sums.len() as f64;
            all.push((spread.sqrt() / level.abs().max(1e-12)) as f32);
        }
    }
    all.sort_by(f32::total_cmp);
    (all[all.len() / 2], all[all.len() - 1])
}

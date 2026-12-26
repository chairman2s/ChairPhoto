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

//! How far two developed pictures lie apart where a person sees them: in steps of 8 bits, after
//! the rendering an ordinary photo gets.

use crate::colour::{light, paint, CameraLook};
use crate::Linear;
use rayon::prelude::*;

/// The difference of two pictures of one size.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Apart {
    /// The largest difference of any channel of any pixel.
    pub most: u8,
    /// The mean over all channels and pixels.
    pub mean: f64,
    /// The share of values that are one step apart, and of those more than one.
    pub one: f64,
    pub more: f64,
    /// The largest difference in linear light, sensor white = 1.
    pub linear: f32,
}

/// Compare two pictures of a frame with the white balance `wb`, painted with the general look
/// `ev` stops from its baseline. Two that differ in size, or in which values are numbers, are as
/// far apart as can be.
pub fn apart(a: &Linear, b: &Linear, wb: [f32; 3], ev: f32) -> Apart {
    let far = Apart { most: 255, mean: 255.0, one: 0.0, more: 1.0, linear: f32::INFINITY };
    if (a.width, a.height, a.rgb.len()) != (b.width, b.height, b.rgb.len()) || a.rgb.is_empty() {
        return far;
    }
    if a.rgb.par_iter().zip(&b.rgb).any(|(a, b)| a.is_finite() != b.is_finite()) {
        return far;
    }
    let look = CameraLook::general();
    let [x, y] = [a, b].map(|p| paint(&look, &p.rgb, ev, light(wb)));
    let steps = x.par_iter().zip(&y).fold(|| [0u64; 256], |mut n, (x, y)| {
        n[x.abs_diff(*y) as usize] += 1;
        n
    });
    let steps = steps.reduce(|| [0u64; 256], |mut a, b| {
        a.iter_mut().zip(b).for_each(|(a, b)| *a += b);
        a
    });
    let all = x.len() as f64;
    Apart {
        most: steps.iter().rposition(|n| *n > 0).unwrap_or(0) as u8,
        mean: steps.iter().enumerate().map(|(d, n)| d as f64 * *n as f64).sum::<f64>() / all,
        one: steps[1] as f64 / all,
        more: steps[2..].iter().sum::<u64>() as f64 / all,
        linear: a.rgb.par_iter().zip(&b.rgb).map(|(a, b)| (a - b).abs()).filter(|d| d.is_finite()).reduce(|| 0.0, f32::max),
    }
}

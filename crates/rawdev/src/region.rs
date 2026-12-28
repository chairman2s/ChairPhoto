//! The develop for the part of the frame that is on screen: a 100 % view shows some 2 MP of 24.
//!
//! Three things in a develop look at the whole frame and are made once, in [`Whole::new`]:
//! bad photosites and the black level, the noise model, and the rebuilt highlights (their
//! ceilings are read from a histogram of the frame, and what fills a clipped area comes up a
//! pyramid over all of it). Everything after that looks only so far around a pixel, so
//! [`Whole::develop`] runs the denoiser and the demosaic on the rectangle and a margin around it.
//!
//! **It is nearly, not exactly, the crop of [`crate::develop`]**, because two more numbers are
//! read from the whole frame inside stages this module can only call:
//! - `denoise::seen` takes the 99th percentile of the frame's cell means for how far a dark
//!   photo will be brightened; a part has another one, and patches then weigh a little
//!   differently. On a clean 24 MP frame: 1 value in 1000 off by more than 2e-4, 3e-3 at most.
//! - `level::hold` (in the demosaic) measures noise on sixteen tiles spread over the *denoised*
//!   frame. A part measures its own tiles; and nobody knows the frame's before all of it is
//!   denoised.
//!
//! With both handed in (tried with a patch that is not part of this crate) a 1920×1200 part
//! with [`MARGIN`] on [`GRID`] equals the crop within 3e-6 at ISO 50, 1600, 5000 and 65535.

use crate::noise::NoiseModel;
use crate::{demosaic, denoise, highlights, sharpen, Linear, Mosaic, Options, Stop, STOPPED};
use rayon::prelude::*;

/// A part of the frame, in its pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

/// The stages keep grids that start at the frame's corner: cells of 6, 12 and 24 photosites,
/// patches every 3 and 4 in bands of 8 (24 and 32 rows), the network's tiles every 672. The part
/// that is developed starts on a multiple of all of them, so every grid falls where it does in
/// the whole frame.
pub const GRID: usize = 672;

/// How far around the rectangle the frame is developed unless the caller says otherwise. The
/// widest stage, the colour clouds' averages (over 16, 8, 4, 2 and 1 cells of 6 photosites,
/// each taken twice), reaches 372; the other stages add to that only where their own result
/// is passed on. Found by trying: on four 24 and 18 MP frames this margin left nothing above
/// 3e-6 once the two frame-wide numbers were handed in (module docs).
pub const MARGIN: usize = 384;

/// A frame with all that a develop reads from the whole of it.
pub struct Whole {
    /// Repaired, black settled, highlights rebuilt.
    frame: Mosaic,
    model: NoiseModel,
    ceilings: [f32; 3],
}

impl Whole {
    /// The frame-wide part of [`crate::develop_measured`].
    pub fn new(frame: &Mosaic) -> Result<Whole, String> {
        frame.check()?;
        let mut frame = frame.clone();
        crate::prepare(&mut frame);
        let model = NoiseModel::measure(&frame);
        let ceilings = highlights::ceilings(&frame);
        highlights::rebuild(&mut frame);
        Ok(Whole { frame, model, ceilings })
    }

    pub fn size(&self) -> (usize, usize) {
        (self.frame.width, self.frame.height)
    }

    /// What [`sharpen::run`] needs, given the blur's radius: that is read from the edges of the
    /// whole developed picture, which a region does not have.
    pub fn capture(&self, options: &Options, radius: f32) -> sharpen::Capture {
        let none = Linear { width: 0, height: 0, rgb: Vec::new() };
        let mut c = sharpen::Capture::with(&self.frame, &self.model, self.ceilings, sharpen::left(options.denoise), &none, None);
        if c != sharpen::Capture::NONE {
            c.radius = radius;
        }
        c
    }

    /// The developed picture of `rect`, unsharpened, with [`MARGIN`] around it.
    pub fn develop(&self, rect: Rect, options: &Options, stop: Stop) -> Result<Linear, String> {
        self.develop_within(rect, MARGIN, GRID, options, stop)
    }

    /// [`Whole::develop`] from the part of the frame that reaches `margin` photosites beyond
    /// `rect` and from there to the next multiple of `grid` (or the frame's edge).
    pub fn develop_within(&self, rect: Rect, margin: usize, grid: usize, options: &Options, stop: Stop) -> Result<Linear, String> {
        let (w, h) = self.size();
        if rect.width == 0 || rect.height == 0 || rect.x + rect.width > w || rect.y + rect.height > h {
            return Err(format!("{rect:?} is not inside the {w}x{h} frame"));
        }
        let grid = grid.max(1);
        let low = |a: usize| a.saturating_sub(margin) / grid * grid;
        let high = |a: usize, n: usize| ((a + margin).div_ceil(grid) * grid).min(n);
        let (x0, y0, x1, y1) = (low(rect.x), low(rect.y), high(rect.x + rect.width, w), high(rect.y + rect.height, h));
        let mut part = self.cut(x0, y0, x1 - x0, y1 - y0);
        part.check()?;
        if options.denoise > 0.0 {
            part = denoise::run_unless(&part, &denoise::Noise::frame(self.model), options.denoise, Default::default(), stop).ok_or(STOPPED)?;
        }
        if stop() {
            return Err(STOPPED.into());
        }
        let picture = demosaic::interpolate(&part).to_linear(&part.cam_to_srgb);
        let mut rgb = vec![0f32; rect.width * rect.height * 3];
        rgb.par_chunks_mut(rect.width * 3).enumerate().for_each(|(y, row)| {
            let from = ((rect.y - y0 + y) * picture.width + rect.x - x0) * 3;
            row.copy_from_slice(&picture.rgb[from..from + rect.width * 3]);
        });
        Ok(Linear { width: rect.width, height: rect.height, rgb })
    }

    fn cut(&self, x: usize, y: usize, width: usize, height: usize) -> Mosaic {
        let f = &self.frame;
        let mut data = vec![0f32; width * height];
        data.par_chunks_mut(width).enumerate().for_each(|(i, row)| row.copy_from_slice(&f.data[(y + i) * f.width + x..][..width]));
        Mosaic { width, height, data, cfa: f.cfa, wb: f.wb, cam_to_srgb: f.cam_to_srgb, iso: f.iso, camera: f.camera.clone() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::noise::tests::scene;
    use crate::testing::CFAS;

    fn noisy(cfa: crate::Cfa, w: usize, h: usize) -> Mosaic {
        let model = NoiseModel { gain: [1e-3; 3], read: [1e-5; 3], ..NoiseModel::none() };
        scene(cfa, w, h, &model, 11).0
    }

    #[test]
    fn the_whole_frame_as_a_part_is_the_develop() {
        for cfa in CFAS {
            let m = noisy(cfa, 240, 192);
            let o = Options::default();
            let whole = Whole::new(&m).unwrap();
            let all = Rect { x: 0, y: 0, width: 240, height: 192 };
            assert_eq!(whole.develop(all, &o, &|| false), crate::develop(&m, &o), "{cfa:?}");
            // And a part of it is cut where it was asked for.
            let part = Rect { x: 13, y: 40, width: 100, height: 31 };
            let (got, want) = (whole.develop(part, &o, &|| false).unwrap(), crate::develop(&m, &o).unwrap());
            assert_eq!((got.width, got.height), (100, 31));
            assert_eq!(got.rgb[..300], want.rgb[(40 * 240 + 13) * 3..][..300], "{cfa:?}");
        }
    }

    #[test]
    fn a_part_is_close_to_the_crop_of_the_whole() {
        for cfa in CFAS {
            let (w, h) = (960, 768);
            let m = noisy(cfa, w, h);
            let o = Options::default();
            let want = crate::develop(&m, &o).unwrap();
            let rect = Rect { x: 301, y: 250, width: 320, height: 240 };
            let got = Whole::new(&m).unwrap().develop_within(rect, 192, 96, &o, &|| false).unwrap();
            let (mut sum, mut most) = (0f64, 0f32);
            for y in 0..rect.height {
                let row = &want.rgb[((rect.y + y) * w + rect.x) * 3..][..rect.width * 3];
                for (a, b) in got.rgb[y * rect.width * 3..][..rect.width * 3].iter().zip(row) {
                    sum += f64::from((a - b).abs());
                    most = most.max((a - b).abs());
                }
            }
            let mean = sum / got.rgb.len() as f64;
            // The scene's values are around 0.2 and its noise around 0.015.
            assert!(mean < 2e-4 && most < 0.02, "{cfa:?}: mean {mean} most {most}");
        }
    }

    #[test]
    fn a_part_stops_and_one_outside_the_frame_is_refused() {
        let m = noisy(CFAS[0], 240, 192);
        let (o, whole) = (Options::default(), Whole::new(&m).unwrap());
        let rect = Rect { x: 20, y: 20, width: 64, height: 64 };
        assert_eq!(whole.develop(rect, &o, &|| true).err().as_deref(), Some(STOPPED));
        assert!(whole.develop(Rect { x: 200, ..rect }, &o, &|| false).is_err());
        assert!(whole.develop(Rect { width: 0, ..rect }, &o, &|| false).is_err());
        assert!(Whole::new(&Mosaic { width: 8, height: 8, data: vec![0.1; 64], ..m.clone() }).is_err());
        // With the radius a whole develop measured, a part can be sharpened like it.
        let (_, about) = crate::develop_measured(&m, &o, None, &|| false).unwrap();
        assert_eq!(whole.capture(&o, about.radius), about);
        // Without noise removal it is the demosaic of the prepared frame, in a moment.
        assert_eq!(whole.develop(rect, &Options { denoise: 0.0 }, &|| false).unwrap().rgb.len(), 64 * 64 * 3);
    }
}

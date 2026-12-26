//! The RAW engine (engine 3): one or more frames of sensor data in, one scene-linear picture
//! out. Pure code: the caller unpacks the file and owns threads, cancellation and caching.
//!
//! Stages, in order (`develop`): bad pixels → noise model → burst merge → highlight rebuild →
//! denoise and demosaic → colour. Each stage lives in its own module and works on the types
//! in [`types`].

pub mod badpix;
pub mod burst;
pub mod colour;
mod conv;
pub mod demosaic;
pub mod denoise;
pub mod dump;
pub mod half;
pub mod highlights;
pub mod ingest;
pub mod noise;
#[cfg(test)]
mod testing;
pub mod types;

pub use types::{Cfa, Linear, Mosaic};

/// Which pictures this engine draws. A saved version carries the revision it was made with
/// and is never drawn by another, so **any change to the pixels of an unchanged frame needs a
/// new number** once engine 3 has shipped (and, from then on, the old revision's code kept).
/// The core's decode cache is keyed by it too.
pub const REVISION: u32 = 1;

/// What the caller may choose. `Default` is what a new photo gets.
#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    /// Denoise strength: 0 = off, 1 = the calibrated amount.
    pub denoise: f32,
}

impl Default for Options {
    fn default() -> Self {
        Options { denoise: 1.0 }
    }
}

/// Develop one frame to a scene-linear picture.
pub fn develop(frame: &Mosaic, options: &Options) -> Result<Linear, String> {
    frame.check()?;
    let mut frame = frame.clone();
    badpix::repair(&mut frame);
    if options.denoise > 0.0 {
        // The noise is measured on what the sensor recorded; what is rebuilt has none of it.
        let noise = denoise::Noise::frame(noise::NoiseModel::measure(&frame));
        highlights::rebuild(&mut frame);
        frame = denoise::run(&frame, &noise, options.denoise);
    } else {
        highlights::rebuild(&mut frame);
    }
    Ok(demosaic::interpolate(&frame).to_linear(&frame.cam_to_srgb))
}

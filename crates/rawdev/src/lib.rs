//! The RAW engine (engine 3): one or more frames of sensor data in, one scene-linear picture
//! out. Pure code: the caller unpacks the file and owns threads, cancellation and caching.
//!
//! Stages, in order: bad pixels → noise model → burst merge → highlight rebuild → denoise →
//! demosaic → colour. `develop` runs them for one frame, up to the demosaic. Each stage lives
//! in its own module and works on the types in [`types`].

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
mod level;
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
    let noise = (options.denoise > 0.0).then(|| noise::NoiseModel::measure(&frame));
    // Before the denoiser: it finds each filter's ceiling by the pile of values at it, which
    // smoothing would spread.
    highlights::rebuild(&mut frame);
    if let Some(n) = noise {
        frame = denoise::run(&frame, &denoise::Noise::frame(n), options.denoise);
    }
    Ok(demosaic::interpolate(&frame).to_linear(&frame.cam_to_srgb))
}

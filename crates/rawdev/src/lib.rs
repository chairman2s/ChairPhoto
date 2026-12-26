//! The RAW engine (engine 3): one or more frames of sensor data in, one scene-linear picture
//! out. Pure code: the caller unpacks the file and owns threads, cancellation and caching.
//!
//! Stages, in order (`develop`): bad pixels → noise model → burst merge → highlight rebuild →
//! denoise and demosaic → colour. Each stage lives in its own module and works on the types
//! in [`types`].

pub mod badpix;
mod conv;
pub mod demosaic;
pub mod dump;
pub mod highlights;
#[cfg(test)]
mod testing;
pub mod types;

pub use types::{Cfa, Linear, Mosaic};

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
pub fn develop(frame: &Mosaic, _options: &Options) -> Result<Linear, String> {
    frame.check()?;
    let mut frame = frame.clone();
    badpix::repair(&mut frame);
    highlights::rebuild(&mut frame);
    Ok(demosaic::interpolate(&frame).to_linear(&frame.cam_to_srgb))
}

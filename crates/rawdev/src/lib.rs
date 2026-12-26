//! The RAW engine (engine 3): one or more frames of sensor data in, one scene-linear picture
//! out. Pure code: the caller unpacks the file and owns threads, cancellation and caching.
//!
//! Stages, in order: bad pixels → noise model → burst merge → highlight rebuild → denoise →
//! demosaic → colour. `develop` runs them for one frame, up to the demosaic. Each stage lives
//! in its own module and works on the types in [`types`].

use rayon::prelude::*;

pub mod badpix;
pub mod black;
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
/// and is never drawn by another, and the core's decode cache is keyed by it. So **every push
/// that changes the pixels of an unchanged frame needs a new number**. While engine 3 is a
/// test version the old revision's code goes; afterwards it must stay drawable.
/// 2: calibrated denoising, the trained networks. 3: the faster denoiser. 4: texture is no
/// longer taken for noise. 5: a small network helps in the dark.
pub const REVISION: u32 = 5;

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

/// Asked between blocks of work, from any thread: `true` once the picture is no longer wanted.
pub type Stop<'a> = &'a (dyn Fn() -> bool + Sync);

/// What [`develop_unless`] answers when it was stopped.
pub const STOPPED: &str = "stopped";

/// Develop one frame to a scene-linear picture.
pub fn develop(frame: &Mosaic, options: &Options) -> Result<Linear, String> {
    develop_unless(frame, options, &|| false)
}

/// [`develop`], given up with [`STOPPED`] soon after `stop` says so.
pub fn develop_unless(frame: &Mosaic, options: &Options, stop: Stop) -> Result<Linear, String> {
    frame.check()?;
    let mut frame = frame.clone();
    badpix::repair(&mut frame);
    black::settle(std::slice::from_mut(&mut frame));
    let noise = (options.denoise > 0.0).then(|| denoise::Noise::frame(noise::NoiseModel::measure(&frame)));
    Ok(finish(&mut frame, noise, options, stop)?.to_linear(&frame.cam_to_srgb))
}

/// Develop a burst to one scene-linear picture, framed as `reference` (the sharpest frame when
/// `None`). A frame that does not belong is left out, and what moved is taken from the
/// reference alone: the report says what was used.
pub fn develop_burst(
    frames: &[Mosaic],
    reference: Option<usize>,
    options: &Options,
) -> Result<(Linear, burst::Report), String> {
    let mut frames = frames.to_vec();
    frames.iter().try_for_each(Mosaic::check)?;
    frames.par_iter_mut().for_each(|f| {
        badpix::repair(f);
    });
    black::settle(&mut frames);
    let b = burst::Burst::new(&frames, reference)?;
    let mut merged = b.merged.mosaic.clone();
    let noise = (options.denoise > 0.0).then(|| denoise::Noise {
        model: noise::NoiseModel::measure(&frames[b.merged.report.reference]),
        map: Some(&b.merged.variance),
    });
    let planes = b.full_colour(&finish(&mut merged, noise, options, &|| false)?)?.planes;
    Ok((planes.to_linear(&merged.cam_to_srgb), b.merged.report.clone()))
}

/// The stages a single frame and a merged burst share: highlights, denoise, demosaic.
fn finish(frame: &mut Mosaic, noise: Option<denoise::Noise>, options: &Options, stop: Stop) -> Result<demosaic::Planes, String> {
    // Before the denoiser: it finds each filter's ceiling by the pile of values at it, which
    // smoothing would spread.
    highlights::rebuild(frame);
    if let Some(n) = noise {
        *frame = denoise::run_unless(frame, &n, options.denoise, Default::default(), stop).ok_or(STOPPED)?;
    }
    if stop() {
        return Err(STOPPED.into());
    }
    Ok(demosaic::interpolate(frame))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Given up at any of its checks, a develop answers [`STOPPED`] and asks only a few more
    /// times; left alone it is [`develop`].
    #[test]
    fn a_develop_stops_soon_after_it_is_told_to() {
        let (w, h) = (240, 216);
        let data = (0..w * h).map(|i| 0.1 + 0.05 * ((i * 7919) % 101) as f32 / 101.0).collect();
        let m = Mosaic {
            width: w,
            height: h,
            data,
            cfa: Cfa::Bayer([0, 1, 1, 2]),
            wb: [2.0, 1.0, 1.5],
            cam_to_srgb: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            iso: None,
            camera: String::new(),
        };
        let asked = AtomicUsize::new(0);
        let whole = develop_unless(&m, &Options::default(), &|| {
            asked.fetch_add(1, Ordering::Relaxed);
            false
        });
        assert_eq!(whole, develop(&m, &Options::default()));
        let checks = asked.load(Ordering::Relaxed);
        assert!(checks > 20, "{checks} checks");
        for at in [0, 1, checks / 2, checks - 1] {
            let asked = AtomicUsize::new(0);
            let got = develop_unless(&m, &Options::default(), &|| asked.fetch_add(1, Ordering::Relaxed) >= at);
            assert_eq!(got.unwrap_err(), STOPPED);
            let more = asked.load(Ordering::Relaxed) - at;
            assert!(more < 25, "{more} checks after it was told");
        }
    }
}

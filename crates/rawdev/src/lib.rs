//! The RAW engine (engine 3): one or more frames of sensor data in, one scene-linear picture
//! out. Pure code: the caller unpacks the file and owns threads, cancellation and caching.
//! ([`unpack`] is two decoders for that caller; the engine does not use them.)
//!
//! Stages, in order: bad pixels → noise model → burst merge → highlight rebuild → denoise →
//! demosaic → sharpen → colour. `develop` runs them for one frame, up to the demosaic; [`sharpen`]
//! is a call of its own, for a picture that was kept unsharpened. Each stage lives in its own
//! module and works on the types in [`types`].

use rayon::prelude::*;

pub mod badpix;
pub mod black;
pub mod burst;
pub mod colour;
mod conv;
pub mod demosaic;
pub mod denoise;
pub mod draft;
pub mod dump;
pub mod fringe;
pub mod gpu;
pub mod green;
pub mod half;
pub mod highlights;
pub mod ingest;
mod level;
pub mod noise;
pub mod sharpen;
#[cfg(test)]
mod testing;
pub mod types;
pub mod unpack;
mod wide;

pub use types::{Cfa, Linear, Mosaic};

/// Which pictures this engine draws. A saved version carries the revision it was made with
/// and is never drawn by another, and the core's decode cache is keyed by it. So **every push
/// that changes the pixels of an unchanged frame needs a new number**, and from 10 on, the first
/// revision new edits used by default, the code of the old one must stay: `tests/revision.rs`
/// holds what 10 draws. Earlier ones were test versions and are refused.
/// 2: calibrated denoising, the trained networks. 3: the faster denoiser. 4: texture is no
/// longer taken for noise. 5: a small network helps in the dark. 6: bursts weigh
/// unequal sharpness and give up when nothing is gained; very dark photos get their full noise
/// removal. 7: a burst counts every steady frame in full and leaves fewer dots. 8: texture in
/// the lights no longer bends the noise read in the shadows. 9: a larger network in the dark.
/// 10: a network for X-Trans sensors as well. 11, Bayer frames only: the two greens are made to
/// read alike ([`green`]), and red, with blue by half, is moved onto green where the lens
/// spread the colours towards the corners ([`fringe`]; single frames, not bursts).
///
/// This is the newest; [`Options::revision`] says which one a develop draws.
pub const REVISION: u32 = 11;

/// The oldest revision this build still draws, pixel for pixel.
pub const OLDEST: u32 = 10;

/// Whether this build draws `revision`'s pictures.
pub fn draws(revision: u32) -> bool {
    (OLDEST..=REVISION).contains(&revision)
}

/// What the caller may choose. `Default` is what a new photo gets.
#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    /// Denoise strength: 0 = off, 1 = the calibrated amount.
    pub denoise: f32,
    /// Whose pictures to draw: [`REVISION`] for a new photo, the number a saved version
    /// carries for that version. One this build does not [`draws`] is an error.
    pub revision: u32,
}

impl Default for Options {
    fn default() -> Self {
        Options { denoise: 1.0, revision: REVISION }
    }
}

impl Options {
    /// The calibrated develop as `revision` drew it.
    pub fn of(revision: u32) -> Self {
        Options { revision, ..Default::default() }
    }

    fn check(&self) -> Result<(), String> {
        if draws(self.revision) {
            Ok(())
        } else {
            Err(format!("RAW engine revision {} is not one this build draws ({OLDEST} to {REVISION})", self.revision))
        }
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
    options.check()?;
    let mut frame = copy(frame);
    prepare(&mut frame, options, None);
    let model = (options.denoise > 0.0).then(|| noise::NoiseModel::measure(&frame));
    Ok(finish(&mut frame, model.map(denoise::Noise::frame), options, ALONE, stop)?.to_linear(&frame.cam_to_srgb))
}

/// [`develop_unless`], and what [`sharpen::run`] needs to sharpen that picture now or later.
/// `optics` = the photo's f-number and pixel pitch, `None` when either is unknown.
pub fn develop_measured(
    frame: &Mosaic,
    options: &Options,
    optics: Option<sharpen::Optics>,
    stop: Stop,
) -> Result<(Linear, sharpen::Capture), String> {
    develop_told(frame, options, optics, stop).map(|t| (t.picture, t.capture))
}

/// What [`develop_told`] gives.
pub struct Told {
    pub picture: Linear,
    pub capture: sharpen::Capture,
    /// The colours the develop moved onto green ([`fringe`]). Whoever corrects the lens's
    /// colour fringes afterwards (the camera's own table) must leave these colours out, or
    /// they are corrected twice.
    pub moved: fringe::Moved,
    /// Whether the slow stages ran on a graphics card ([`develop_told_on`]).
    pub on_card: bool,
}

/// [`develop_measured`], and which colours the develop itself moved onto green.
pub fn develop_told(frame: &Mosaic, options: &Options, optics: Option<sharpen::Optics>, stop: Stop) -> Result<Told, String> {
    told_on(frame, options, optics, None, stop)
}

/// [`develop_told`] with the slow stages on a graphics card. Once anything goes wrong with the
/// card the whole picture is made on the processor instead, so none is ever half the one and
/// half the other, and what is told is of the picture that is given. Close to the
/// processor's, not the same bits: see [`gpu`]. Where the card has too little free memory it is
/// the processor's picture too, and the card is none the worse ([`gpu::Gpu::lacked`]).
pub fn develop_told_on(gpu: &gpu::Gpu, frame: &Mosaic, options: &Options, optics: Option<sharpen::Optics>, stop: Stop) -> Result<Told, String> {
    options.check()?;
    let attempt = || {
        // The times are kept for one picture only.
        gpu.laps();
        gpu.begin();
        let drawn = gpu.guarded(|| draw(frame, options, Some(gpu), stop));
        gpu.rest();
        gpu.sound()?;
        let drawn = match drawn? {
            Ok(drawn) => drawn,
            Err(why) => return Some(Err(why)),
        };
        // Asked each time, right after the work: a card can go wrong at any moment. The
        // processor finishes meanwhile.
        let prove = || gpu.prove(&frame.cfa, options.revision).is_some();
        let since = std::time::Instant::now();
        let (made, took, proved) = std::thread::scope(|s| {
            let proof = std::thread::Builder::new().spawn_scoped(s, prove);
            let made = gpu.guarded(|| drawn.told(options, optics, true));
            (made, since.elapsed(), proof.map_or_else(|_| prove(), |p| p.join().unwrap_or(false)))
        });
        gpu.step("blur measured", since, took);
        gpu.sound()?;
        made.filter(|_| proved).map(Ok)
    };
    let made = if gpu.fault().is_none() { gpu.within([frame.width, frame.height], stop, attempt) } else { None };
    made.unwrap_or_else(|| develop_told(frame, options, optics, stop))
}

fn told_on(frame: &Mosaic, options: &Options, optics: Option<sharpen::Optics>, gpu: Option<&gpu::Gpu>, stop: Stop) -> Result<Told, String> {
    Ok(draw(frame, options, gpu, stop)?.told(options, optics, gpu.is_some()))
}

/// A picture, and what is still to be told of it.
struct Drawn {
    picture: Linear,
    moved: fringe::Moved,
    frame: Mosaic,
    model: noise::NoiseModel,
    ceilings: [f32; 3],
}

impl Drawn {
    fn told(self, options: &Options, optics: Option<sharpen::Optics>, on_card: bool) -> Told {
        let Drawn { picture, moved, frame, model, ceilings } = self;
        let capture = sharpen::Capture::with(&frame, &model, ceilings, sharpen::left(options.denoise), &picture, optics);
        Told { picture, capture, moved, on_card }
    }
}

fn draw(frame: &Mosaic, options: &Options, gpu: Option<&gpu::Gpu>, stop: Stop) -> Result<Drawn, String> {
    frame.check()?;
    options.check()?;
    let mut frame = told(gpu, "copy of the frame", || copy(frame));
    prepare(&mut frame, options, gpu);
    let ceilings = told(gpu, "ceilings found", || highlights::ceilings(&frame));
    let (model, new) = rayon::join(
        || told(gpu, "noise measured", || noise::NoiseModel::measure(&frame)),
        || told(gpu, "highlights rebuilt", || highlights::rebuilt(&frame, ceilings, options.revision)),
    );
    // Before the denoiser: it finds each filter's ceiling by the pile of values at it, which
    // smoothing would spread.
    highlights::put(&mut frame, &new);
    drop(new);
    let noise = (options.denoise > 0.0).then(|| denoise::Noise::frame(model));
    // The picture's memory is new, and the computer clears it as it is first written to: with
    // a card at work the processor has time for that before it is needed.
    let size = 3 * frame.data.len();
    let mut room = Memory { there: Vec::new(), made: gpu.and_then(|_| std::thread::Builder::new().spawn(move || cleared(size)).ok()) };
    let (moved, there) = ready(&mut frame, noise, options, ALONE, gpu, &mut room, stop)?;
    let k = &frame.cam_to_srgb;
    let picture = match gpu {
        Some(gpu) => gpu.picture(&frame, there, k, std::mem::take(room.get()), stop).ok_or(STOPPED)?,
        None => {
            drop(room);
            demosaic::interpolate(&frame).to_linear(k)
        }
    };
    Ok(Drawn { picture, moved, frame, model, ceilings })
}

/// Memory to work in, which a thread may still be making ready.
#[derive(Default)]
struct Memory {
    there: Vec<f32>,
    made: Option<std::thread::JoinHandle<Vec<f32>>>,
}

impl Memory {
    fn get(&mut self) -> &mut Vec<f32> {
        if let Some(made) = self.made.take() {
            self.there = made.join().unwrap_or_default();
        }
        &mut self.there
    }
}

/// `n` zeros in memory that is truly there: untouched, it would be handed out piece by piece.
fn cleared(n: usize) -> Vec<f32> {
    let mut room = vec![0f32; n];
    // One number of each page.
    room.iter_mut().step_by(1024).for_each(|v| *std::hint::black_box(v) = 0.0);
    room
}

/// The frame to work on: a copy, made by all threads together.
fn copy(frame: &Mosaic) -> Mosaic {
    use rayon::prelude::*;
    let data = frame.data.par_iter().with_min_len(1 << 14).copied().collect();
    Mosaic { data, camera: frame.camera.clone(), ..*frame }
}

fn prepare(frame: &mut Mosaic, options: &Options, gpu: Option<&gpu::Gpu>) {
    told(gpu, "bad photosites repaired", || badpix::repair(frame));
    if options.revision >= 11 {
        told(gpu, "greens evened", || green::even(frame));
    }
    told(gpu, "black settled", || black::settle(std::slice::from_mut(frame)));
}

/// Run a step of the processor's; whoever tries out a card is told how long it took.
fn told<T>(gpu: Option<&gpu::Gpu>, what: &str, step: impl FnOnce() -> T) -> T {
    let since = std::time::Instant::now();
    let made = step();
    if let Some(gpu) = gpu {
        gpu.step(what, since, since.elapsed());
    }
    made
}

/// Develop a burst to one scene-linear picture, framed as `reference` (the sharpest frame when
/// `None`). A frame that does not belong is left out, and what moved is taken from the
/// reference alone: the report says what was used.
pub fn develop_burst(
    frames: &[Mosaic],
    reference: Option<usize>,
    options: &Options,
) -> Result<(Linear, burst::Report), String> {
    develop_burst_unless(frames.to_vec(), reference, options, &|| false).map(|b| (b.picture, b.report))
}

/// A burst's picture, and how to get it again.
pub struct Developed {
    pub picture: Linear,
    /// What [`sharpen::run`] needs to sharpen `picture`.
    pub capture: sharpen::Capture,
    pub report: burst::Report,
    /// The frames that give these same bytes once more, given alone, in this order and with the
    /// first as reference. The ones left out are not among them, unless one of those helped to
    /// judge the others' black level.
    pub needed: Vec<usize>,
}

/// [`develop_burst`] without a copy of the frames, given up with [`STOPPED`] once `stop` says so.
pub fn develop_burst_unless(
    frames: Vec<Mosaic>,
    reference: Option<usize>,
    options: &Options,
    stop: Stop,
) -> Result<Developed, String> {
    develop_burst_measured(frames, reference, options, &[], stop)
}

/// [`develop_burst_unless`] for a caller who knows the `optics` of each frame, for
/// [`Developed::capture`]. The picture is the same. The reference's count, whatever the others
/// have, so that [`Developed::needed`] alone gives the same `capture`.
pub fn develop_burst_measured(
    mut frames: Vec<Mosaic>,
    reference: Option<usize>,
    options: &Options,
    optics: &[Option<sharpen::Optics>],
    stop: Stop,
) -> Result<Developed, String> {
    let go_on = || if stop() { Err(STOPPED.to_string()) } else { Ok(()) };
    frames.iter().try_for_each(Mosaic::check)?;
    options.check()?;
    frames.par_iter_mut().for_each(|f| {
        badpix::repair(f);
        if options.revision >= 11 {
            green::even(f);
        }
    });
    let (seen, taken) = black::settle_seen(&mut frames);
    go_on()?;
    let b = burst::Burst::new_unless(&frames, reference, stop)?.if_it_gains(options, stop)?;
    go_on()?;
    let mut merged = b.merged.mosaic.clone();
    let model = noise::NoiseModel::measure(&frames[b.merged.report.reference]);
    let ceilings = highlights::ceilings(&merged);
    let noise = (options.denoise > 0.0).then_some(denoise::Noise { model, map: Some(&b.merged.grain) });
    let planes = b.full_colour(&finish(&mut merged, noise, options, MERGED, stop)?)?.planes;
    go_on()?;
    let picture = planes.to_linear(&merged.cam_to_srgb);
    let left = sharpen::left(options.denoise) * sharpen::merged(&b.merged.mosaic, &model, &b.merged.grain);
    let capture = sharpen::Capture::with(&merged, &model, ceilings, left, &picture, optics.get(b.merged.report.reference).copied().flatten());
    let report = b.merged.report.clone();
    let first = std::iter::once(report.reference);
    let needed = |used: &dyn Fn(usize) -> bool| first.clone().chain((0..frames.len()).filter(|i| *i != report.reference && used(*i))).collect::<Vec<_>>();
    let merged_ones = needed(&|i| matches!(report.frames[i], burst::Used::Merged(_)));
    let alone = black::offsets(&merged_ones.iter().map(|i| seen[*i]).collect::<Vec<_>>());
    let same = merged_ones.iter().zip(&alone).all(|(i, a)| taken[*i] == *a);
    let needed = if same { merged_ones } else { needed(&|_| true) };
    Ok(Developed { picture, capture, report, needed })
}

/// For [`finish`]: the frame is one exposure, whose colours the lens may have spread.
const ALONE: bool = true;
/// For [`finish`]: the frame is a merged burst. The frames it was made of are read again for
/// its colours, as they are, so the merged one is not moved either.
pub(crate) const MERGED: bool = false;

/// The stages a single frame and a merged burst share: highlights, denoise, demosaic.
pub(crate) fn finish(frame: &mut Mosaic, noise: Option<denoise::Noise>, options: &Options, alone: bool, stop: Stop) -> Result<demosaic::Planes, String> {
    // Before the denoiser, as in [`draw`].
    highlights::rebuild_as(frame, options.revision);
    ready(frame, noise, options, alone, None, &mut Memory::default(), stop)?;
    Ok(demosaic::interpolate(frame))
}

/// [`finish`] from the denoiser up to the demosaic, and which colours were moved onto green on the
/// way; with the slow stages on a graphics card, where there is one. The frame as it then is may
/// be there still.
fn ready(
    frame: &mut Mosaic,
    noise: Option<denoise::Noise>,
    options: &Options,
    alone: bool,
    gpu: Option<&gpu::Gpu>,
    room: &mut Memory,
    stop: Stop,
) -> Result<(fringe::Moved, Option<gpu::Strips>), String> {
    // The denoiser is what a noisy frame's colours cannot be trusted after; without it they
    // are as the lens drew them.
    let calm = noise.as_ref().map_or(1.0, |n| fringe::calm(&n.model));
    let mut there = None;
    if let Some(n) = noise {
        let held = denoise::run_over(frame, &n, options.denoise, Default::default(), gpu, stop).ok_or(STOPPED)?;
        there = match (gpu, held) {
            (Some(gpu), Some(held)) => gpu.strips(frame, held).ok_or(STOPPED)?,
            _ => None,
        };
    }
    if stop() {
        return Err(STOPPED.into());
    }
    let mut moved = fringe::Moved::default();
    if alone && options.revision >= 11 {
        // After the denoiser, which takes each photosite's noise as the sensor made it, and
        // before the demosaic, which expects the three colours to show an edge in one place.
        let plan = || told(gpu, "fringes measured", || fringe::plan(frame, calm));
        // Most frames stay as they are, so the card goes on with this one meanwhile.
        let plan = match (gpu, &mut there) {
            (Some(gpu), Some(strips)) => gpu.meanwhile(strips, stop, plan).ok_or(STOPPED)?,
            _ => plan(),
        };
        if let Some(plan) = plan {
            moved = told(gpu, "colours moved onto green", || plan.carry_out(frame, room.get()));
            if let (Some(gpu), Some(strips)) = (gpu, &mut there) {
                gpu.anew(strips, frame).ok_or(STOPPED)?;
            }
        }
    }
    Ok((moved, there))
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
            assert_eq!(got.err().as_deref(), Some(STOPPED));
            let more = asked.load(Ordering::Relaxed) - at;
            assert!(more < 25, "{more} checks after it was told");
        }
    }

    fn frame(seed: usize) -> Mosaic {
        let (w, h) = (240, 216);
        Mosaic {
            width: w,
            height: h,
            data: (0..w * h).map(|i| 0.1 + 0.1 * (i / w / 8 % 2) as f32 + 0.02 * ((i * 7919 + seed * 31) % 101) as f32 / 101.0).collect(),
            cfa: Cfa::Bayer([0, 1, 1, 2]),
            wb: [2.0, 1.0, 1.5],
            cam_to_srgb: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            iso: None,
            camera: String::new(),
        }
    }

    /// So does a burst; stopped or not it equals the one that takes the frames by reference.
    #[test]
    fn a_burst_stops_too() {
        let frames: Vec<Mosaic> = (0..3).map(frame).collect();
        let o = Options::default();
        let whole = develop_burst_unless(frames.clone(), Some(0), &o, &|| false).unwrap();
        assert_eq!(whole.picture, develop_burst(&frames, Some(0), &o).unwrap().0);
        for at in [0, 1, 5] {
            let asked = AtomicUsize::new(0);
            let got = develop_burst_unless(frames.clone(), Some(0), &o, &|| asked.fetch_add(1, Ordering::Relaxed) >= at);
            assert_eq!(got.err().as_deref(), Some(STOPPED));
        }
    }

    /// The frames a burst says it needed give the same picture alone; one of another camera is
    /// not among them.
    #[test]
    fn a_burst_is_made_again_from_the_frames_it_needed() {
        let mut frames: Vec<Mosaic> = (0..4).map(frame).collect();
        frames[1].camera = "Another".into();
        let o = Options::default();
        let first = develop_burst_unless(frames.clone(), Some(2), &o, &|| false).unwrap();
        assert_eq!(first.needed, [2, 0, 3], "{:?}", first.report);
        let again: Vec<Mosaic> = first.needed.iter().map(|i| frames[*i].clone()).collect();
        let again = develop_burst_unless(again, Some(0), &o, &|| false).unwrap();
        assert_eq!((again.picture == first.picture, again.needed), (true, vec![0, 1, 2]));
    }
}

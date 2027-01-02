//! Engine 3's working image (docs/editing.md "Engine 3"): the sensor data
//! (`raw::decode_mosaic`) through ChairPhoto's own engine (`chairphoto-rawdev`), kept in the
//! decode cache.
//!
//! The picture always passes through half floats, on a fresh develop as on a cache hit, so
//! the two give the same pixels. After a fresh one that is a rounding in place, in the same pass
//! that makes the cache's half floats.
//!
//! Capture sharpening ([`RawSettings::sharpen`]) comes after the cache, every time the picture is
//! read from it ([`image_from`]). The cache keeps the picture without it and what it needs to
//! know, so another amount costs a read and a second of work, never the noise reduction again.
//!
//! # Room for what comes next
//!
//! A later stage has its place here. It is part of what the pixels are, so it adds a field to
//! [`RawSettings`] — absent on every record saved before it, as `burst` is ([`super::burst`]) —
//! and is thereby stamped on the version, part of the cache key, and refused by a build that
//! lacks it.
//!
//! - **A neural stage.** `chairphoto-rawdev` has no model runtime and stays without one: the
//!   core would run it through `plugins/onnx.rs`, between unpacking and [`develop`]'s call,
//!   on the [`Mosaic`](chairphoto_rawdev::Mosaic); the settings name the model by its hash.
//!
//! The camera's look (`develop::look`) is not one of them: it is painted after this image, so
//! it is on the record beside the settings and not in the cache key.

use super::cache::{self, CacheKey, FloatDecode};
use super::{card, kept, turn, For};
use crate::develop_source::{FrameAt, RawSettings, Sharpen};
use crate::framing::Frames;
use crate::plugins::edit::{ClipMap, MadeBy, WorkingImage};
use crate::raw::MosaicError;
use chairphoto_rawdev::{half, ingest, sharpen, Linear};
use image::metadata::Orientation;
use image::Rgb32FImage;
use rayon::prelude::*;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::Duration;

/// The engine revision a new edit is developed with: the newest. A saved version keeps the one
/// it was made with, and [`check`] takes every revision the engine still draws.
pub const NEW_REVISION: u32 = chairphoto_rawdev::REVISION;

/// What a new edit is developed with.
pub fn new_settings() -> RawSettings {
    RawSettings { rev: NEW_REVISION, denoise: 1.0, burst: Vec::new(), sharpen: Some(Sharpen::AUTOMATIC) }
}

/// What the engine is asked for `settings`: their noise reduction, drawn as their revision drew.
pub(super) fn options(settings: &RawSettings) -> chairphoto_rawdev::Options {
    chairphoto_rawdev::Options { denoise: settings.denoise, revision: settings.rev }
}

/// Refuse settings this build would not draw as they were saved.
pub fn check(settings: &RawSettings) -> Result<(), String> {
    if !chairphoto_rawdev::draws(settings.rev) {
        return Err(format!(
            "version made by RAW engine revision {}; this build draws revisions {} to {}",
            settings.rev,
            chairphoto_rawdev::OLDEST,
            chairphoto_rawdev::REVISION
        ));
    }
    if !(0.0..=1.0).contains(&settings.denoise) {
        return Err("this version's noise reduction setting is out of range".into());
    }
    if settings.burst.len() == 1 {
        return Err("this version was merged from a burst, but names only one frame".into());
    }
    if let Some(s) = &settings.sharpen {
        if s.method != Sharpen::METHOD {
            return Err(format!("this version was sharpened by method {}, which this build does not have (it has method {})", s.method, Sharpen::METHOD));
        }
        if s.amount > Sharpen::AUTOMATIC.amount {
            return Err("this version's sharpening setting is out of range".into());
        }
    }
    Ok(())
}

/// One develop at a time: it holds the sensor data and the picture at once and uses every
/// core, so two side by side (the session and a Library render) would only cost memory.
static TURN: Mutex<()> = Mutex::new(());

/// One picture at a time on its way from the cache's half floats to the finished image: a load
/// that was superseded while sharpening does not hold a second one in memory. Taken after `TURN`.
static FINISHING: Mutex<()> = Mutex::new(());

/// The picture asked for last.
static ASKED: Mutex<Option<(CacheKey, RawSettings)>> = Mutex::new(None);

/// Whether to stop finishing a picture that its caller no longer waits for: once another is
/// asked for. Until then it is finished, and kept ([`kept`]): whoever asks for it again, as the
/// Darkroom does that steps to the neighbour being made ahead, has it sooner than from the start.
fn overtaken(key: Option<&CacheKey>, settings: &RawSettings, abort: &AtomicBool) -> bool {
    abort.load(Ordering::Relaxed) && {
        !is_asked(&ASKED.lock().unwrap_or_else(|e| e.into_inner()), key, settings)
    }
}

fn is_asked(asked: &Option<(CacheKey, RawSettings)>, key: Option<&CacheKey>, settings: &RawSettings) -> bool {
    asked.as_ref().is_some_and(|(k, s)| Some(k) == key && s == settings)
}

fn aborted() -> MosaicError {
    MosaicError::Failed("decode aborted".into())
}

/// `lock`, unless `abort` comes first.
fn wait_for<'a>(lock: &'a Mutex<()>, abort: &AtomicBool) -> Result<MutexGuard<'a, ()>, MosaicError> {
    loop {
        match lock.try_lock() {
            Ok(g) => return Ok(g),
            Err(TryLockError::Poisoned(e)) => return Ok(e.into_inner()),
            Err(TryLockError::WouldBlock) if abort.load(Ordering::Relaxed) => return Err(aborted()),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

/// What the last develop took, in milliseconds, and whether a graphics card did the heavy part
/// ([`ON_CARD`]); 0 before the first.
static LAST_TOOK: AtomicU64 = AtomicU64::new(0);
const ON_CARD: u64 = 1 << 63;

/// Beyond this a neighbour is not developed ahead: every core would work through photos the
/// user may never open.
const AHEAD: Duration = Duration::from_secs(4);
/// The same with a graphics card, which leaves most cores free most of the time. (67 megapixels
/// took 5.3 s with an RTX 3080, unpacking included.)
const AHEAD_ON_CARD: Duration = Duration::from_secs(10);

/// Whether to prepare the file at `path` before it is asked for: when that is a read from the
/// cache, or the last develop was quick. Before the first one nobody knows, so no. A burst takes
/// longer than any single frame said.
pub(super) fn worth_ahead(root: &Path, path: &Path, settings: &RawSettings) -> bool {
    (settings.burst.is_empty() && quick(LAST_TOOK.load(Ordering::Relaxed))) || cached(root, path, settings, For::Screen)
}

/// Whether [`load`] finds the file at `path` in the cache.
pub(super) fn cached(root: &Path, path: &Path, settings: &RawSettings, what: For) -> bool {
    CacheKey::for_file(path).is_some_and(|k| drawn_by(what).iter().any(|on_card| cache::has_float_in(root, &k, settings, *on_card)))
}

/// Which pictures will do, the first choice first: the processor's, for the screen a graphics
/// card's as well.
fn drawn_by(what: For) -> &'static [bool] {
    match what {
        For::Screen if card::in_use() => &[false, true],
        For::Screen | For::File => &[false],
    }
}

/// What [`LAST_TOOK`] keeps of a develop.
fn told_time(took: Duration, on_card: bool) -> u64 {
    took.as_millis().max(1) as u64 | if on_card { ON_CARD } else { 0 }
}

fn quick(last: u64) -> bool {
    let (took, on_card) = (Duration::from_millis(last & !ON_CARD), last & ON_CARD != 0);
    !took.is_zero() && took <= if on_card { AHEAD_ON_CARD } else { AHEAD }
}

/// The working image of the file at `path` with `settings`, from the cache or developed now — a
/// merged burst from `frames`. `read` unpacks a file (`raw::decode_mosaic`, or a caller that
/// already has this file's sensor data: the session, which made its draft from it).
#[allow(clippy::too_many_arguments)]
pub(super) fn load(
    what: For,
    root: &Path,
    path: &Path,
    settings: &RawSettings,
    frames: &[FrameAt],
    abort: &AtomicBool,
    cache_budget_bytes: u64,
    read: &super::burst::Read,
) -> Result<(WorkingImage, &'static str), MosaicError> {
    check(settings).map_err(MosaicError::Unsupported)?;
    let key = CacheKey::for_file(path);
    *ASKED.lock().unwrap_or_else(|e| e.into_inner()) = key.clone().map(|k| (k, settings.clone()));
    let overtaken = || overtaken(key.as_ref(), settings, abort);
    let in_memory = || key.as_ref().and_then(|key| drawn_by(what).iter().find_map(|on_card| kept::find(key, settings, *on_card)));
    let from_cache = || -> Result<Option<(WorkingImage, &'static str)>, MosaicError> {
        let Some(key) = &key else { return Ok(None) };
        if let Some(image) = in_memory() {
            return Ok(Some((image, "memory")));
        }
        for on_card in drawn_by(what) {
            if !cache::has_float_in(root, key, settings, *on_card) {
                continue;
            }
            let t = std::time::Instant::now();
            let _one = wait_for(&FINISHING, abort)?;
            if abort.load(Ordering::Relaxed) {
                return Err(aborted());
            }
            // Whoever finished one just now may have finished this one.
            if let Some(image) = in_memory() {
                return Ok(Some((image, "memory")));
            }
            let t_waited = t.elapsed();
            if let Some((d, rgb)) = cache::read_unpacked_in(root, key, settings, *on_card, &overtaken) {
                let t_read = t.elapsed();
                let image = finished(&d, rgb, settings, &overtaken).ok_or_else(aborted)?;
                eprintln!("develop: from the cache: waited {t_waited:.0?}, read {:.0?}, sharpened and turned {:.0?}", t_read - t_waited, t.elapsed() - t_read);
                if what == For::Screen {
                    kept::keep(key, settings, *on_card, &image);
                }
                return Ok(Some((image, "cache")));
            }
            if overtaken() {
                return Err(aborted());
            }
        }
        Ok(None)
    };
    if let Some(found) = from_cache()? {
        return Ok(found);
    }
    let _turn = wait_for(&TURN, abort)?;
    // Whoever had the turn may have developed this very file.
    if let Some(found) = from_cache()? {
        return Ok(found);
    }
    let t = std::time::Instant::now();
    let (d, rgb) = if settings.burst.is_empty() {
        let (d, rgb) = develop(what, path, settings, abort, read)?;
        LAST_TOOK.store(told_time(t.elapsed(), d.on_card), Ordering::Relaxed);
        (d, Some(rgb))
    } else {
        (super::burst::again(path, settings, frames, abort, read)?, None)
    };
    let from = if d.on_card { "engine 3 on the graphics card" } else { "engine 3" };
    std::thread::scope(|s| {
        // The file is written while the picture is finished, so that nobody waits for the disk
        // unless it is the slower of the two. Also when nobody waits for the picture any more:
        // the work is done, and whoever asked instead may want it with another amount of
        // sharpening. `TURN` is held until it is written, or that one would develop it again.
        if let Some(key) = &key {
            s.spawn(|| remember(root, key, settings, &d, cache_budget_bytes));
        }
        let (_one, rgb) = match FINISHING.try_lock() {
            Ok(one) => (one, rgb),
            // Another picture is being finished: this one waits as half floats only.
            Err(_) => {
                drop(rgb);
                (wait_for(&FINISHING, abort)?, None)
            }
        };
        if abort.load(Ordering::Relaxed) {
            return Err(aborted());
        }
        let image = finished(&d, rgb.unwrap_or_else(|| half::unpack(&d.half)), settings, &overtaken).ok_or_else(aborted)?;
        if let (Some(key), For::Screen) = (&key, what) {
            kept::keep(key, settings, d.on_card, &image);
        }
        Ok((image, from))
    })
}

/// Whether a pick is developed ahead, and not only its draft made: as [`worth_ahead`], and also
/// before the first develop when a graphics card is ready.
pub(super) fn worth_picking() -> bool {
    match LAST_TOOK.load(Ordering::Relaxed) {
        0 => card::is_ready(),
        last => quick(last),
    }
}

/// How much the picture of the file at `path` takes in the cache, when it is there.
pub(super) fn cached_bytes(root: &Path, path: &Path, settings: &RawSettings) -> Option<u64> {
    let key = CacheKey::for_file(path)?;
    drawn_by(For::Screen).iter().find_map(|on_card| cache::float_bytes_in(root, &key, settings, *on_card).filter(|_| cache::has_float_in(root, &key, settings, *on_card)))
}

/// Load the picture of the file at `path` from the cache into memory, where there is room for it
/// without another having to go. It has `pixels`.
pub(super) fn bring(root: &Path, path: &Path, settings: &RawSettings, pixels: u64, abort: &AtomicBool, cache_budget_bytes: u64) {
    // Three floats a pixel; the clip map adds a hundredth.
    if kept::has_room(pixels * 13) && cached(root, path, settings, For::Screen) {
        let _ = load(For::Screen, root, path, settings, &[], abort, cache_budget_bytes, &|_, _, _| Err(aborted()));
    }
}

/// Develop the file at `path` into the cache for the screen, and no further: nobody waits for
/// the picture. One frame, not a burst.
pub(super) fn fill(root: &Path, path: &Path, settings: &RawSettings, abort: &AtomicBool, cache_budget_bytes: u64, read: &super::burst::Read) -> Result<(), MosaicError> {
    check(settings).map_err(MosaicError::Unsupported)?;
    let key = CacheKey::for_file(path).ok_or_else(|| MosaicError::Failed(format!("cannot read {}", path.display())))?;
    let _turn = wait_for(&TURN, abort)?;
    if cached(root, path, settings, For::Screen) {
        return Ok(());
    }
    let t = std::time::Instant::now();
    let (d, rgb) = develop(For::Screen, path, settings, abort, read)?;
    drop(rgb);
    LAST_TOOK.store(told_time(t.elapsed(), d.on_card), Ordering::Relaxed);
    remember(root, &key, settings, &d, cache_budget_bytes);
    Ok(())
}

/// Put a develop into the cache.
pub(crate) fn remember(root: &Path, key: &CacheKey, settings: &RawSettings, d: &FloatDecode, cache_budget_bytes: u64) {
    if cache_budget_bytes == 0 {
        return;
    }
    if let Err(e) = cache::write_float_in(root, key, settings, d) {
        eprintln!("develop: {e}");
    }
    cache::trim_in(root, crate::raw::decoder_version(), cache_budget_bytes);
}

/// The file at `path` developed, as the cache keeps it and with its values as [`half::unpack`]
/// would give them.
fn develop(what: For, path: &Path, settings: &RawSettings, abort: &AtomicBool, read: &super::burst::Read) -> Result<(FloatDecode, Vec<f32>), MosaicError> {
    let crate::raw::RawMosaic { mosaic, mut info, optics } = read(path, abort, settings.rev)?;
    if abort.load(Ordering::Relaxed) {
        return Err(MosaicError::Failed("decode aborted before develop".into()));
    }
    let clipped = ingest::clip_bits(&mosaic.data, mosaic.width, mosaic.height);
    let options = options(settings);
    let stop = || abort.load(Ordering::Relaxed);
    let chairphoto_rawdev::Told { mut picture, capture, moved, on_card } = card::develop(what, &mosaic, &options, optics, &stop)
        .map_err(|e| if stop() { aborted() } else { MosaicError::Unsupported(e) })?;
    drop(mosaic);
    told(&mut info, &moved);
    let d = FloatDecode { on_card, ..decode_of(info, clipped, &mut picture, capture)? };
    Ok((d, picture.rgb))
}

/// What the develop did to the colours, written into the lens tables that travel with its
/// picture (the decode cache keeps them, the stage and an export read them): what the engine
/// moved a colour towards green is no longer the camera's table's to move. A draft keeps the
/// camera's tables as they are: nothing is moved in it. Nor in a merged burst.
fn told(info: &mut crate::raw::PictureInfo, moved: &chairphoto_rawdev::fringe::Moved) {
    if let Some(lens) = &mut info.lens {
        let done = |part: &Option<chairphoto_rawdev::fringe::Part>| part.map_or(0.0, |p| p.share as f32);
        lens.already_on_green(done(&moved.red), done(&moved.blue));
    }
}

/// The engine's picture as the cache keeps it, made on the processor. `picture` is left with
/// the values that come back from there.
pub(super) fn decode_of(
    info: crate::raw::PictureInfo,
    clipped: Vec<u8>,
    picture: &mut Linear,
    capture: sharpen::Capture,
) -> Result<FloatDecode, MosaicError> {
    if (picture.width, picture.height) != (info.width as usize, info.height as usize)
        || picture.rgb.len() != picture.width * picture.height * 3
    {
        return Err(MosaicError::Failed("the RAW engine returned a picture of another size".into()));
    }
    Ok(FloatDecode { info, half: half::pack_and_round(&mut picture.rgb), clipped, capture: Some(capture), on_card: false })
}

/// The picture as the pipeline takes it, sharpened as `settings` say and turned for display.
///
/// Settings that sharpen come with a decode that was measured for it: a fresh develop is, and the
/// cache gives no other ([`cache::read_unpacked_in`]).
pub(crate) fn image_from(mut d: FloatDecode, settings: &RawSettings) -> WorkingImage {
    let rgb = half::unpack(&std::mem::take(&mut d.half));
    finished(&d, rgb, settings, &|| false).expect("nobody stops it")
}

/// [`image_from`] of a decode somebody else still needs, whose `half` is unpacked already:
/// `rgb`. `None` once `stop` says so.
fn finished(d: &FloatDecode, rgb: Vec<f32>, settings: &RawSettings, stop: &(dyn Fn() -> bool + Sync)) -> Option<WorkingImage> {
    let FloatDecode { info, clipped, capture, on_card, .. } = d;
    let (w, h) = (info.width, info.height);
    let mut picture = Linear { width: w as usize, height: h as usize, rgb };
    if let Some(s) = settings.sharpen {
        let amount = s.amount as f32 / Sharpen::AUTOMATIC.amount as f32;
        if !sharpen::run_until(&mut picture, capture.as_ref().expect("measured"), amount, stop) {
            return None;
        }
    }
    assert_eq!(picture.rgb.len(), w as usize * h as usize * 3, "checked by develop and the cache");
    let ((area, clipped), (w, h)) = (
        rayon::join(|| turn::turned::<_, 3>(picture.rgb, (w, h), info.orientation), || turned_bits(clipped, (w, h), info.orientation)),
        turn::size_of((w, h), info.orientation),
    );
    let area = Rgb32FImage::from_raw(w, h, area).expect("as many values as before");
    Some(WorkingImage {
        // `raw::decode_mosaic` reads the camera's rectangle and nothing else.
        frames: Frames::whole(area.width(), area.height()),
        area: Arc::new(area),
        made_by: MadeBy::Engine3 {
            settings: settings.clone(),
            clipped: Arc::new(ClipMap { bits: clipped }),
            // `Capture::NONE`, or as good as. Unknown (an old cache file) is not "no".
            no_sharpening: capture.is_some_and(|c| !(c.radius > 0.0)),
            on_card: *on_card,
        },
        cam_mul: info.cam_mul,
        pre_mul: info.pre_mul,
        rgb_cam: info.rgb_cam,
        wbct: info.wbct.clone(),
        decoder: crate::raw::decoder_version(),
        camera_ev: None,
        camera_look: None,
        lens: info.lens.clone(),
    })
}

/// The clip map `bits` of a picture of `(w, h)`, turned with it.
fn turned_bits(bits: &[u8], (w, h): (u32, u32), orientation: Orientation) -> Vec<u8> {
    let n = w as usize * h as usize;
    if bits.par_iter().all(|b| *b == 0) {
        return vec![0; n.div_ceil(8)];
    }
    ingest::pack_bits(&turn::turned::<_, 1>(ingest::unpack_bits(bits, n), (w, h), orientation))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::develop::Want;
    use crate::raw::PictureInfo;

    fn info(width: u32, height: u32, orientation: Orientation) -> PictureInfo {
        PictureInfo {
            width,
            height,
            orientation,
            cam_mul: [2.0, 1.0, 1.5, 1.0],
            pre_mul: [2.0, 1.0, 1.5, 0.0],
            rgb_cam: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            wbct: Vec::new(),
            lens: None,
        }
    }

    /// The develop as the cache keeps it.
    fn develop(what: For, path: &Path, settings: &RawSettings, abort: &AtomicBool, read: &crate::develop::burst::Read) -> Result<FloatDecode, MosaicError> {
        super::develop(what, path, settings, abort, read).map(|(d, _)| d)
    }

    /// A fresh picture is made from the engine's own values, rounded; it is the one that its half
    /// floats give, also when it had to wait for another and was unpacked again.
    #[test]
    fn a_fresh_picture_is_what_its_half_floats_give() {
        let idle = AtomicBool::new(false);
        let settings = new_settings();
        let (d, rgb) = super::develop(For::File, Path::new("x"), &settings, &idle, &frame).unwrap_or_else(|e| panic!("{e}"));
        assert!(rgb.iter().map(|v| v.to_bits()).eq(half::unpack(&d.half).iter().map(|v| v.to_bits())));
        let want = image_from(d, &settings);
        for busy in [false, true] {
            let (image, from) = std::thread::scope(|s| {
                let (held, is_held) = std::sync::mpsc::channel();
                if busy {
                    s.spawn(move || {
                        let _one = wait_for(&FINISHING, &AtomicBool::new(false)).ok().unwrap();
                        held.send(()).unwrap();
                        std::thread::sleep(Duration::from_millis(1500));
                    });
                    is_held.recv().unwrap();
                }
                // Not a file: nothing is kept, so each is developed.
                load(For::File, Path::new("x"), Path::new("x"), &settings, &[], &idle, 0, &frame).unwrap_or_else(|e| panic!("{e}"))
            });
            assert_eq!(from, "engine 3");
            assert!(image.area == want.area, "another picture, busy: {busy}");
        }
    }

    /// The clip map turned with as little work as it takes, against unpacking, turning and
    /// packing it whatever it holds.
    #[test]
    fn the_clip_map_turns_as_the_plain_way_turns_it() {
        use Orientation::*;
        for (w, h) in [(13u32, 7u32), (16, 8), (1, 9)] {
            for every in [3, 50, 1000] {
                let n = (w * h) as usize;
                let bits = ingest::pack_bits(&(0..n).map(|i| (i % every == 2) as u8).collect::<Vec<_>>());
                for o in [NoTransforms, Rotate90, Rotate180, Rotate270, FlipHorizontal, FlipVertical, Rotate90FlipH, Rotate270FlipH] {
                    let plain = ingest::pack_bits(&turn::turned::<_, 1>(ingest::unpack_bits(&bits, n), (w, h), o));
                    assert_eq!(turned_bits(&bits, (w, h), o), plain, "{w}x{h}, {o:?}");
                }
            }
        }
    }

    #[test]
    fn the_picture_and_its_clip_map_turn_together() {
        let (w, h) = (5u32, 3u32);
        let flags: Vec<u8> = (0..w * h).map(|i| (i == 4) as u8).collect(); // top right
        let rgb: Vec<f32> = (0..w * h).flat_map(|i| if i == 4 { [3.0, -0.5, 1.0] } else { [0.25; 3] }).collect();
        let d = FloatDecode { info: info(w, h, Orientation::Rotate90), half: half::pack(&rgb), clipped: ingest::pack_bits(&flags), capture: Some(sharpen::Capture::NONE), on_card: false };
        let img = image_from(d, &new_settings());
        assert_eq!((img.area.dimensions(), img.engine()), ((3, 5), 3));
        // A quarter turn clockwise takes the top right to the bottom right.
        assert_eq!(img.area.get_pixel(2, 4).0, [3.0, -0.5, 1.0], "unclamped");
        let MadeBy::Engine3 { clipped, .. } = &img.made_by else { panic!() };
        let map = clipped.as_picture(3, 5);
        let marked: Vec<_> = map.enumerate_pixels().filter(|(_, _, p)| p.0 == [1.0; 3]).map(|(x, y, _)| (x, y)).collect();
        assert_eq!(marked, [(2, 4)]);
    }

    /// What the engine moved a colour is taken out of the camera's table, and the table goes
    /// where the picture goes: into the image, and through the decode cache.
    #[test]
    fn what_the_engine_moved_is_not_left_to_the_cameras_table() {
        use chairphoto_rawdev::fringe::{Law, Moved, Part};
        let table = |v: f32| crate::lens::Radial { knots: vec![0.0, 1.0], values: vec![1.0, v] };
        let camera = crate::lens::LensCorrection { source: "test".into(), distortion: Some(table(1.02)), chromatic: Some([table(1.0004), table(0.9996)]), ..Default::default() };
        let part = |share: f64| Some(Part { law: Law { a: 1.0, b: 0.0 }, share });
        let after = |moved: Moved| {
            let mut i = PictureInfo { lens: Some(camera.clone()), ..info(4, 4, Orientation::NoTransforms) };
            told(&mut i, &moved);
            i
        };
        assert_eq!(after(Moved::default()).lens, Some(camera.clone()), "nothing moved: the camera's tables as they are");
        let red = after(Moved { red: part(1.0), blue: None });
        assert_eq!(red.lens.as_ref().unwrap().chromatic, Some([table(1.0), table(0.9996)]));
        assert_eq!(red.lens.as_ref().unwrap().distortion, camera.distortion);
        let both = after(Moved { red: part(0.5), blue: part(0.5) }).lens.unwrap().chromatic.unwrap();
        assert!((both[0].values[1] - 1.0002).abs() < 1e-6 && (both[1].values[1] - 0.9998).abs() < 1e-6, "{both:?}");

        let d = FloatDecode { info: red.clone(), half: half::pack(&[0.5; 48]), clipped: ingest::pack_bits(&[0; 16]), capture: Some(sharpen::Capture::NONE), on_card: false };
        let dir = crate::test_support::TestTmpDir::new("engine3-moved-lens");
        let file = dir.join("a.raw");
        std::fs::write(&file, b"raw").unwrap();
        let key = cache::CacheKey::for_file(&file).unwrap();
        cache::write_float_in(&dir, &key, &new_settings(), &d).unwrap();
        let back = cache::read_float_in(&dir, &key, &new_settings(), false).expect("a hit");
        assert_eq!(back.info.lens, red.lens);
        assert_eq!(image_from(back, &new_settings()).lens, red.lens);
    }

    #[test]
    fn a_neighbour_is_developed_ahead_only_when_that_is_quick() {
        assert!(!quick(0), "not known yet");
        let after = |ms, on_card| quick(told_time(Duration::from_millis(ms), on_card));
        assert!(after(0, false) && after(900, false) && after(4000, false) && !after(4001, false) && !after(5000, false));
        // With a card most cores are free meanwhile.
        assert!(after(5300, true) && !after(10_001, true));
    }

    #[test]
    fn another_revisions_version_is_refused_not_redrawn() {
        assert!(check(&new_settings()).is_ok());
        let next = RawSettings { rev: chairphoto_rawdev::REVISION + 1, ..new_settings() };
        assert!(check(&next).unwrap_err().contains("revision"));
        // Every revision new edits ever used stays drawable, as itself; the test versions
        // before them do not.
        let first = RawSettings { rev: 10, ..new_settings() };
        assert!(check(&first).is_ok());
        assert_eq!(options(&first).revision, 10, "drawn by its own revision, not by the newest");
        assert_eq!(options(&new_settings()).revision, NEW_REVISION);
        assert!(check(&RawSettings { rev: 9, ..new_settings() }).unwrap_err().contains("revision 9"));
        assert!(check(&RawSettings { denoise: f32::NAN, ..new_settings() }).is_err());
        let sharpened = |amount, method| RawSettings { sharpen: Some(Sharpen { amount, method }), ..new_settings() };
        assert!(check(&sharpened(1, Sharpen::METHOD)).is_ok());
        assert!(check(&sharpened(101, Sharpen::METHOD)).unwrap_err().contains("out of range"));
        assert!(check(&sharpened(50, Sharpen::METHOD + 1)).unwrap_err().contains("method 2"));
        let json = r#"{"engine":3,"raw":{"rev":10,"sharpen":{"amount":50,"method":2}}}"#;
        assert!(crate::develop::Want::for_record(json).unwrap_err().contains("method 2"), "refused, not drawn with method 1");
        let json = format!(r#"{{"engine":3,"raw":{{"rev":{}}}}}"#, next.rev);
        assert!(crate::develop::Want::for_record(&json).is_err());
    }

    /// A Bayer frame with edges, noise and a corner beyond the sensor's ceiling, on its side.
    fn frame(_: &Path, _: &AtomicBool, _: u32) -> Result<crate::raw::RawMosaic, MosaicError> {
        const W: usize = 160;
        const H: usize = 128;
        let cfa = chairphoto_rawdev::Cfa::Bayer([0, 1, 1, 2]);
        let value = |p: usize| {
            let (x, y) = (p % W, p / W);
            let bars = if (x + y / 5) / 12 % 2 == 0 { 0.08 } else { 0.4 };
            let noise = ((p as u32).wrapping_mul(0x9e37_79b9) >> 8) as f32 / (1 << 24) as f32 - 0.5;
            if x < 30 && y < 30 { 1.0 } else { bars * [0.6, 1.0, 0.7][cfa.at(x, y)] + 0.01 * noise }
        };
        let mosaic = chairphoto_rawdev::Mosaic {
            width: W,
            height: H,
            data: (0..W * H).map(value).collect(),
            cfa,
            wb: [2.0, 1.0, 1.5],
            cam_to_srgb: [[1.6, -0.5, -0.1], [-0.2, 1.5, -0.3], [0.0, -0.4, 1.4]],
            iso: Some(400.0),
            camera: "Sony A".into(),
        };
        Ok(crate::raw::RawMosaic { mosaic, info: info(W as u32, H as u32, Orientation::Rotate90), optics: Some(sharpen::Optics { f_number: 16.0, pitch_um: 3.3 }) })
    }

    fn with(percent: u8) -> RawSettings {
        RawSettings { sharpen: Sharpen::of(percent), ..plain() }
    }

    /// What is made ahead of a pick is the very picture an open reads; one that is there is not
    /// made again, and a stop leaves nothing.
    #[test]
    fn a_pick_made_ahead_is_what_the_open_reads() {
        let idle = AtomicBool::new(false);
        let dir = crate::test_support::TestTmpDir::new("engine3-pick");
        let file = dir.join("a.ARW");
        std::fs::write(&file, b"stands for a RAW").unwrap();
        let settings = new_settings();
        let stopped = AtomicBool::new(true);
        assert!(fill(&dir, &file, &settings, &stopped, 1 << 30, &frame).is_err());
        assert_eq!(cached_bytes(&dir, &file, &settings), None);
        fill(&dir, &file, &settings, &idle, 1 << 30, &frame).unwrap_or_else(|e| panic!("{e}"));
        assert!(cached_bytes(&dir, &file, &settings).unwrap() > 160 * 128 * 6);
        let unread = |_: &Path, _: &AtomicBool, _: u32| panic!("it is in the cache");
        fill(&dir, &file, &settings, &idle, 1 << 30, &unread).unwrap_or_else(|e| panic!("{e}"));
        let (image, from) = load(For::Screen, &dir, &file, &settings, &[], &idle, 1 << 30, &unread).unwrap_or_else(|e| panic!("{e}"));
        // Brought into memory as well, the open does not even read it.
        kept::tests::allow(&dir);
        let in_memory = || kept::find(&CacheKey::for_file(&file).unwrap(), &settings, false);
        bring(&dir, &file, &settings, u64::MAX / 13, &idle, 1 << 30);
        assert!(in_memory().is_none(), "no room for so large a one");
        bring(&dir, &file, &settings, 160 * 128, &idle, 1 << 30);
        assert!(in_memory().is_some_and(|i| i.area == image.area));
        let other = crate::test_support::TestTmpDir::new("engine3-pick-open");
        let (opened, _) = load(For::Screen, &other, &file, &settings, &[], &idle, 1 << 30, &frame).unwrap_or_else(|e| panic!("{e}"));
        assert!(from == "cache" && image.area == opened.area);
    }

    /// The second time it is the same picture, and its pixels are not made again. What a graphics
    /// card drew never answers for a file.
    #[test]
    fn a_loaded_picture_comes_from_memory_the_next_time() {
        let dir = crate::test_support::TestTmpDir::new("engine3-kept");
        kept::tests::allow(&dir);
        let file = dir.join("a.ARW");
        std::fs::write(&file, b"stands for a RAW").unwrap();
        let (idle, settings) = (AtomicBool::new(false), new_settings());
        let get = |what| load(what, &dir, &file, &settings, &[], &idle, 1 << 30, &frame).unwrap_or_else(|e| panic!("{e}"));
        let (made, from) = get(For::File);
        assert_eq!(from, "engine 3");
        let (read, from) = get(For::Screen);
        assert!(from == "cache" && read.area == made.area, "a file's is not kept: exports come by the hundred");
        for what in [For::Screen, For::File] {
            let (kept, from) = get(what);
            assert!(from == "memory" && Arc::ptr_eq(&kept.area, &read.area));
        }
        let key = CacheKey::for_file(&file).unwrap();
        let other = RawSettings { denoise: 0.5, ..settings.clone() };
        kept::keep(&key, &other, true, &read);
        let refuse = |_: &Path, _: &AtomicBool, _: u32| Err(aborted());
        assert!(load(For::File, &dir, &file, &other, &[], &idle, 1 << 30, &refuse).is_err(), "only a graphics card's is there");
    }

    /// Nobody waits for it: it is finished as long as nothing else was asked for, and dropped
    /// halfway once something is.
    #[test]
    fn a_picture_nobody_waits_for_is_finished_until_another_is_asked_for() {
        let dir = crate::test_support::TestTmpDir::new("engine3-overtaken");
        let keys = ["a.ARW", "b.ARW"].map(|name| {
            std::fs::write(dir.join(name), name).unwrap();
            CacheKey::for_file(&dir.join(name)).unwrap()
        });
        let settings = new_settings();
        let idle = AtomicBool::new(false);
        let d = develop(For::File, Path::new("x"), &settings, &idle, &frame).unwrap_or_else(|e| panic!("{e}"));
        cache::write_float_in(&dir, &keys[0], &settings, &d).unwrap();
        let asked = Some((keys[0].clone(), settings.clone()));
        assert!(is_asked(&asked, Some(&keys[0]), &settings));
        assert!(!is_asked(&asked, Some(&keys[1]), &settings) && !is_asked(&asked, None, &settings));
        assert!(!is_asked(&asked, Some(&keys[0]), &settings.unsharpened()));
        assert!(!overtaken(Some(&keys[0]), &settings, &idle), "somebody waits for it");
        let (read, rgb) = cache::read_unpacked_in(&dir, &keys[0], &settings, false, &|| false).expect("a hit");
        assert!(finished(&read, rgb.clone(), &settings, &|| false).is_some());
        assert!(finished(&read, rgb, &settings, &|| true).is_none());
        assert!(cache::read_unpacked_in(&dir, &keys[0], &settings, false, &|| true).is_none());
    }

    /// What opening a picture that is in the cache takes, at 67 megapixels and on its side.
    /// `cargo test --release -p chairphoto-core --lib cached_open_speed -- --ignored --nocapture`
    #[test]
    #[ignore = "prints times"]
    fn cached_open_speed() {
        const W: usize = 9984;
        const H: usize = 6656;
        let dir = crate::test_support::TestTmpDir::new("engine3-open-speed");
        kept::tests::allow(&dir);
        let file = dir.join("a.ARW");
        std::fs::write(&file, b"stands for a RAW").unwrap();
        let (key, settings, idle) = (CacheKey::for_file(&file).unwrap(), new_settings(), AtomicBool::new(false));
        let rgb: Vec<f32> = (0..W * H * 3).into_par_iter().map(|i| 0.2 + 0.1 * ((i / 3 % W / 9 + i / 3 / W / 11) % 2) as f32 + (i % 7) as f32 * 1e-3).collect();
        let small = develop(For::File, &file, &settings, &idle, &frame).unwrap_or_else(|e| panic!("{e}"));
        let d = FloatDecode { info: info(W as u32, H as u32, Orientation::Rotate270), half: half::pack(&rgb), clipped: vec![0; (W * H).div_ceil(8)], capture: small.capture, on_card: false };
        drop(rgb);
        cache::write_float_in(&dir, &key, &settings, &d).unwrap();
        drop(d);
        for _ in 0..4 {
            let mut took = [Duration::ZERO; 3];
            let t = std::time::Instant::now();
            drop(image_from(cache::read_float_in(&dir, &key, &settings, false).unwrap(), &settings));
            took[0] = t.elapsed();
            kept::clear();
            for took in &mut took[1..] {
                let t = std::time::Instant::now();
                drop(load(For::Screen, &dir, &file, &settings, &[], &idle, 1 << 30, &frame).unwrap_or_else(|e| panic!("{e}")));
                *took = t.elapsed();
            }
            println!("OPEN one step after the other {:.0?}, as it is {:.0?}, from memory {:.1?}", took[0], took[1], took[2]);
        }
        kept::clear();
    }

    /// One develop serves every amount: from the cache as from the develop itself, bit for bit.
    /// Without sharpening it is the picture the engine gave before there was any.
    #[test]
    fn a_fresh_develop_and_the_cache_give_the_same_bytes_at_every_amount() {
        let idle = AtomicBool::new(false);
        let dir = crate::test_support::TestTmpDir::new("engine3-sharpened");
        let file = dir.join("a.ARW");
        std::fs::write(&file, b"stands for a RAW").unwrap();
        let key = CacheKey::for_file(&file).unwrap();
        let fresh = develop(For::File, &file, &with(100), &idle, &frame).unwrap_or_else(|e| panic!("{e}"));
        remember(&dir, &key, &with(100), &fresh, 1 << 30);
        // Made again when the cache has lost it, at whatever amount; and the aperture counts.
        let again = develop(For::File, &file, &with(40), &idle, &frame).unwrap_or_else(|e| panic!("{e}"));
        assert!(again.half == fresh.half && again.capture == fresh.capture);
        let no_lens = |p: &Path, a: &AtomicBool, rev: u32| frame(p, a, rev).map(|f| crate::raw::RawMosaic { optics: None, ..f });
        let blind = develop(For::File, &file, &with(100), &idle, &no_lens).unwrap_or_else(|e| panic!("{e}"));
        assert!(blind.half == fresh.half && blind.capture.unwrap().radius < fresh.capture.unwrap().radius);
        let mut seen = Vec::new();
        for percent in [0, 40, 100] {
            let settings = with(percent);
            let made = image_from(fresh.clone(), &settings);
            // The file is no RAW: a develop would fail.
            let (kept, from) = load(For::File, &dir, &file, &settings, &[], &idle, 1 << 30, &crate::raw::decode_mosaic).unwrap_or_else(|e| panic!("{percent}: {e}"));
            assert_eq!(from, "cache");
            assert!(kept.area == made.area, "{percent}: the cache gives other pixels");
            for image in [&kept, &made] {
                assert!(Want::Engine3(settings.clone()).fits(image) && !Want::Engine3(with(41)).fits(image));
                assert!(matches!(image.made_by, MadeBy::Engine3 { no_sharpening: false, .. }));
            }
            assert!(!seen.contains(&made.area), "{percent} looks like another amount");
            seen.push(made.area);
        }
        let crate::raw::RawMosaic { mosaic, info, .. } = frame(&file, &idle, NEW_REVISION).unwrap_or_else(|e| panic!("{e}"));
        let before = chairphoto_rawdev::develop(&mosaic, &chairphoto_rawdev::Options { denoise: 0.0, ..Default::default() }).unwrap();
        let before = FloatDecode { info, half: half::pack(&before.rgb), clipped: fresh.clipped.clone(), capture: None, on_card: false };
        assert!(image_from(before.clone(), &with(0)).area == seen[0], "off is not off");

        // As that build cached it: still served to a version without sharpening, while one with
        // it is developed again (which fails here).
        remember(&dir, &key, &with(0), &before, 1 << 30);
        let (kept, from) = load(For::File, &dir, &file, &with(0), &[], &idle, 1 << 30, &crate::raw::decode_mosaic).unwrap_or_else(|e| panic!("{e}"));
        assert!(from == "cache" && kept.area == seen[0]);
        assert!(!cached(&dir, &file, &with(40), For::File));
        assert!(load(For::File, &dir, &file, &with(40), &[], &idle, 1 << 30, &crate::raw::decode_mosaic).is_err());
    }

    #[test]
    fn a_picture_that_is_not_sharpened_says_so_and_stays_as_it_is() {
        let idle = AtomicBool::new(false);
        let mut d = develop(For::File, Path::new("x"), &with(100), &idle, &frame).unwrap_or_else(|e| panic!("{e}"));
        d.capture = Some(sharpen::Capture::NONE); // an X-Trans frame's
        let images = [0, 100].map(|percent| image_from(d.clone(), &with(percent)));
        assert!(images[0].area == images[1].area);
        assert!(images.iter().all(|i| matches!(i.made_by, MadeBy::Engine3 { no_sharpening: true, .. })));
    }

    /// A frame large enough for the engine to see that its red was drawn larger than green and
    /// its blue smaller, from a camera whose own table says so too.
    #[cfg(feature = "raw-gpu")]
    fn spread_frame(_: &Path, _: &AtomicBool, _: u32) -> Result<crate::raw::RawMosaic, MosaicError> {
        const W: usize = 1800;
        const H: usize = 1600;
        let cfa = chairphoto_rawdev::Cfa::Bayer([0, 1, 1, 2]);
        let (cx, cy) = ((W as f32 - 1.0) / 2.0, (H as f32 - 1.0) / 2.0);
        // Soft blobs some 30 pixels across.
        let light = |x: f32, y: f32| {
            let (u, v) = (0.019 * x + 0.007 * y, 0.0163 * y - 0.0057 * x);
            let cell = (u.floor() as i32 * 31 + v.floor() as i32 * 17).rem_euclid(7) as f32 / 7.0;
            let (fu, fv) = (u - u.floor() - 0.5, v - v.floor() - 0.5);
            0.08 + 0.5 * (1.0 - (fu * fu + fv * fv) * 5.0).clamp(0.0, 1.0) * (0.4 + 0.6 * cell)
        };
        let value = |p: usize| {
            let (x, y) = (p % W, p / W);
            let c = cfa.at(x, y);
            let size = [1.0 / 1.0015, 1.0, 1.0 / 0.999][c];
            light(cx + (x as f32 - cx) * size, cy + (y as f32 - cy) * size) / [2.0, 1.0, 1.5][c]
        };
        let small = frame(Path::new(""), &AtomicBool::new(false), 0)?;
        let mosaic = chairphoto_rawdev::Mosaic { width: W, height: H, data: (0..W * H).map(value).collect(), ..small.mosaic };
        let table = |v: f32| crate::lens::Radial { knots: vec![0.0, 1.0], values: vec![1.0, v] };
        let lens = crate::lens::LensCorrection { source: "test".into(), chromatic: Some([table(1.0015), table(0.999)]), ..Default::default() };
        Ok(crate::raw::RawMosaic { mosaic, info: PictureInfo { lens: Some(lens), ..info(W as u32, H as u32, Orientation::NoTransforms) }, ..small })
    }

    /// What the engine moved leaves the camera's table alike whichever made the picture, so a
    /// fringe is not corrected twice on a graphics card's picture either, nor on one that comes
    /// from the cache; revision 10 moves nothing and leaves the table whole.
    #[cfg(feature = "raw-gpu")]
    #[test]
    fn a_graphics_cards_picture_carries_the_same_lens_tables() {
        let test = "a_graphics_cards_picture_carries_the_same_lens_tables";
        let idle = AtomicBool::new(false);
        let dir = crate::test_support::TestTmpDir::new("engine3-card-lens");
        let file = dir.join("a.ARW");
        std::fs::write(&file, b"stands for a RAW").unwrap();
        let camera = spread_frame(&file, &idle, 0).unwrap_or_else(|e| panic!("{e}")).info.lens.unwrap().chromatic.unwrap();
        let left = |image: &WorkingImage| image.lens.as_ref().unwrap().chromatic.clone().unwrap().map(|t| t.values[1]);
        card::with_a_card(test, || {
            for rev in [10, 11] {
                let settings = RawSettings { rev, ..new_settings() };
                let load = |what: For| load(what, &dir, &file, &settings, &[], &idle, 1 << 30, &spread_frame).unwrap_or_else(|e| panic!("{e}"));
                let (drawn, from) = load(For::Screen);
                assert_eq!(from, "engine 3 on the graphics card");
                let (again, from) = load(For::Screen);
                assert_eq!((from, left(&again)), ("cache", left(&drawn)));
                let (alone, from) = load(For::File);
                assert_eq!(from, "engine 3");
                let (card, alone, whole) = (left(&drawn), left(&alone), [camera[0].values[1], camera[1].values[1]]);
                println!("{rev}: {card:?} on the card, {alone:?} on the processor");
                for ((card, alone), whole) in card.into_iter().zip(alone).zip(whole) {
                    assert!((card - alone).abs() < 1e-6, "{card} {alone}");
                    if rev == 10 {
                        assert_eq!(card, whole);
                    } else {
                        assert!((card - 1.0).abs() < 0.6 * (whole - 1.0).abs(), "{card}: the engine moved part of it already");
                    }
                }
            }
        });
    }

    /// The screen may show what a graphics card drew, again from the cache too; a file is written
    /// from the processor's picture, to the bit, whatever lies in the cache; and once that is
    /// there the screen shows it as well. After two faults nobody asks the card.
    #[cfg(feature = "raw-gpu")]
    #[test]
    fn a_file_never_holds_what_a_graphics_card_drew() {
        let test = "a_file_never_holds_what_a_graphics_card_drew";
        let idle = AtomicBool::new(false);
        let dir = crate::test_support::TestTmpDir::new("engine3-card");
        let file = dir.join("a.ARW");
        std::fs::write(&file, b"stands for a RAW").unwrap();
        let settings = new_settings();
        let load = |what: For| {
            let (image, from) = load(what, &dir, &file, &settings, &[], &idle, 1 << 30, &frame).unwrap_or_else(|e| panic!("{e}"));
            let MadeBy::Engine3 { on_card, .. } = image.made_by else { panic!() };
            assert!(what.takes(&image));
            (image.area, on_card, from)
        };
        let alone = image_from(develop(For::File, &file, &settings, &idle, &frame).unwrap_or_else(|e| panic!("{e}")), &settings).area;
        card::with_a_card(test, || {
            let (drawn, on_card, from) = load(For::Screen);
            assert_eq!((on_card, from), (true, "engine 3 on the graphics card"));
            let worst = drawn.as_raw().iter().zip(alone.as_raw()).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
            assert!(worst < 1e-3, "{worst}");
            let (again, on_card, from) = load(For::Screen);
            assert!(again == drawn && on_card && from == "cache");
            assert!(cached(&dir, &file, &settings, For::Screen) && !cached(&dir, &file, &settings, For::File));

            let (exported, on_card, from) = load(For::File);
            assert!(exported == alone && !on_card && from == "engine 3");
            for what in [For::File, For::Screen] {
                let (shown, on_card, from) = load(what);
                assert!(shown == alone && !on_card && from == "cache", "{what:?}");
            }
        });
        card::with_a_card(test, || {
            for (fault, off) in [(1, false), (2, true)] {
                card::break_it();
                let d = develop(For::Screen, &file, &settings, &idle, &frame).unwrap_or_else(|e| panic!("{e}"));
                assert!(!d.on_card && image_from(d, &settings).area == alone, "the processor's");
                assert_eq!(card::faults(), (off, fault));
            }
            assert!(!card::in_use());
            let d = develop(For::Screen, &file, &settings, &idle, &frame).unwrap_or_else(|e| panic!("{e}"));
            assert!(!d.on_card);
        });
        let d = develop(For::Screen, &file, &settings, &idle, &frame).unwrap_or_else(|e| panic!("{e}"));
        assert!(!d.on_card, "without a card");
    }

    /// Real RAWs, one after another, with a decode cache of the test's own.
    pub(in crate::develop) fn corpus(test: &str, mut f: impl FnMut(&Path, &str)) {
        let Ok(dir) = std::env::var("CHAIRPHOTO_RAW_CORPUS") else {
            println!("SKIPPED: {test} — set CHAIRPHOTO_RAW_CORPUS");
            return;
        };
        let _cache = crate::thumbnails::tests::test_lock();
        let tmp = crate::test_support::TestTmpDir::new(test);
        std::env::set_var("XDG_CACHE_HOME", tmp.join("cache"));
        let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).collect();
        files.sort();
        for path in &files {
            f(path, &path.file_name().unwrap().to_string_lossy());
        }
    }

    /// Without noise reduction: what these tests check does not depend on it.
    pub(in crate::develop) fn plain() -> RawSettings {
        RawSettings { denoise: 0.0, ..new_settings() }
    }

    /// A fresh develop and the cache hit after it give the same pixels; a file engine 3
    /// refuses falls back for a new edit, saying why, and is an error for a saved engine-3
    /// version.
    #[test]
    fn corpus_develops_or_falls_back_clearly() {
        let idle = AtomicBool::new(false);
        let load = |path: &Path, want: &Want| crate::develop::session::load_image(path, want, &idle, 1 << 30);
        corpus("corpus_develops_or_falls_back_clearly", |path, name| {
            let t = std::time::Instant::now();
            let (img, from) = match load(path, &Want::Engine3(plain())) {
                Ok(done) => done,
                Err(why) => {
                    match load(path, &Want::New { engine3: true }) {
                        Err(e) => println!("{name}: neither engine — {e}"),
                        Ok((img, _)) => {
                            let MadeBy::Engine2 { instead } = &img.made_by else { panic!("{name}: refused, then taken") };
                            assert_eq!(instead.as_deref(), Some(&*why), "{name}");
                            println!("{name}: engine 2 instead — {why}");
                        }
                    }
                    return;
                }
            };
            let fresh = t.elapsed();
            assert_eq!(from, "engine 3");
            let t = std::time::Instant::now();
            let (again, from) = load(path, &Want::Engine3(plain())).unwrap();
            assert_eq!(from, "cache", "{name}");
            assert!(again.area == img.area, "{name}: the cache gives other pixels");
            let (MadeBy::Engine3 { clipped, .. }, MadeBy::Engine3 { clipped: b, .. }) = (&img.made_by, &again.made_by) else { panic!() };
            assert_eq!(clipped, b);
            let n = clipped.bits.iter().map(|b| b.count_ones()).sum::<u32>();
            let (lo, hi) = img.area.iter().fold((0f32, 0f32), |(l, h), v| (l.min(*v), h.max(*v)));
            println!("{name}: {}x{} in {fresh:.2?}, cached {:.2?}; values {lo:.3}..{hi:.3}, {n} px clipped", img.area.width(), img.area.height(), t.elapsed());
            // Sharpened: from the cache, and developed once more from the file.
            let t = std::time::Instant::now();
            let (sharp, from) = load(path, &Want::Engine3(with(100))).unwrap();
            let took = t.elapsed();
            assert_eq!(from, "cache", "{name}");
            let d = develop(For::File, path, &with(100), &idle, &crate::raw::decode_mosaic).unwrap_or_else(|e| panic!("{e}"));
            println!("{name}: sharpened from the cache in {took:.2?}, radius {:.3}", d.capture.unwrap().radius);
            assert!(image_from(d, &with(100)).area == sharp.area, "{name}: sharpened, a new develop gives other pixels");
        });
    }

    /// What the display makes of rebuilt highlights: how the sensor-clipped area of each file
    /// comes out as shot and two stops down. `CHAIRPHOTO_HIGHLIGHT_OUT=<folder>` keeps the
    /// pictures, engine 2's beside them.
    #[test]
    fn corpus_highlights_come_back_two_stops_down() {
        use crate::plugins::edit::{render_proxy, RenderOpts, RenderSource, SourceToken};
        let idle = AtomicBool::new(false);
        static RENDERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 62);
        let next = || RENDERS.fetch_add(1, Ordering::Relaxed);
        corpus("corpus_highlights_come_back_two_stops_down", |path, name| {
            let load = |want: &Want| crate::develop::session::load_image(path, want, &idle, 0).map(|(i, _)| Arc::new(i));
            let Ok(three) = load(&Want::Engine3(plain())) else { return };
            let MadeBy::Engine3 { clipped, .. } = &three.made_by else { panic!() };
            let (w, h) = three.area.dimensions();
            let map = crate::plugins::edit::linear::downscale_linear(&clipped.as_picture(w, h), 1600);
            let area = map.pixels().filter(|p| p.0[0] >= 0.999).count();
            if area < 2000 {
                return println!("{name}: {area} px clipped at 1600 px, too few");
            }
            let two = std::env::var("CHAIRPHOTO_HIGHLIGHT_OUT").ok().map(|out| (out, load(&Want::Engine2).unwrap()));
            for ev in [0.0, -2.0] {
                let render = |image: &Arc<WorkingImage>, engine: &str| {
                    let json = format!(r#"{{{engine}, "display": "camera.2", "tone": {{"ev": {ev}}}}}"#);
                    let token = SourceToken::Working { photo_id: 1, generation: next() }; // never a cached base
                    render_proxy(RenderSource::Working { token, image: image.clone() }, &json, 1600, RenderOpts::default()).unwrap().to_rgb8()
                };
                let out = render(&three, &format!(r#""engine": 3, "raw": {{"rev": {}, "denoise": 0}}"#, chairphoto_rawdev::REVISION));
                let mut levels: Vec<u8> = map.pixels().zip(out.pixels()).filter(|(m, _)| m.0[0] >= 0.999).map(|(_, p)| p.0[1]).collect();
                levels.sort_unstable();
                let at = |q: f32| levels[((levels.len() - 1) as f32 * q) as usize];
                let white = levels.iter().filter(|v| **v == 255).count() as f32 / levels.len() as f32;
                println!("{name}: {ev:+} EV, {area} px clipped: green {} / {} / {} (5, 50, 95 %), {:.1} % at 255", at(0.05), at(0.5), at(0.95), white * 100.0);
                if let Some((dir, two)) = &two {
                    out.save(format!("{dir}/{name}.e3{ev:+}.png")).unwrap();
                        render(two, r#""engine": 2, "frame": 2"#).save(format!("{dir}/{name}.e2{ev:+}.png")).unwrap();
                }
            }
        });
    }
}

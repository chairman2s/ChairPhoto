//! Engine 3's working image (docs/editing.md "Engine 3"): the sensor data
//! (`raw::decode_mosaic`) through ChairPhoto's own engine (`chairphoto-rawdev`), kept in the
//! decode cache.
//!
//! The picture always passes through half floats, on a fresh develop as on a cache hit, so
//! the two give the same pixels.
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
use crate::develop_source::{FrameAt, RawSettings};
use crate::framing::Frames;
use crate::plugins::edit::{ClipMap, MadeBy, WorkingImage};
use crate::raw::MosaicError;
use chairphoto_rawdev::{half, ingest};
use image::{DynamicImage, GrayImage, Rgb32FImage};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::Duration;

/// What a new edit is developed with.
pub fn new_settings() -> RawSettings {
    RawSettings { rev: chairphoto_rawdev::REVISION, denoise: 1.0, burst: Vec::new() }
}

/// Refuse settings this build would not draw as they were saved.
pub fn check(settings: &RawSettings) -> Result<(), String> {
    if settings.rev != chairphoto_rawdev::REVISION {
        return Err(format!(
            "version made by RAW engine revision {}; this build has revision {}",
            settings.rev,
            chairphoto_rawdev::REVISION
        ));
    }
    if !(0.0..=1.0).contains(&settings.denoise) {
        return Err("this version's noise reduction setting is out of range".into());
    }
    if settings.burst.len() == 1 {
        return Err("this version was merged from a burst, but names only one frame".into());
    }
    Ok(())
}

/// One develop at a time: it holds the sensor data and the picture at once and uses every
/// core, so two side by side (the session and a Library render) would only cost memory.
static TURN: Mutex<()> = Mutex::new(());

/// What the last develop took, in milliseconds; 0 before the first.
static LAST_TOOK: AtomicU64 = AtomicU64::new(0);

/// Beyond this a neighbour is not developed ahead: every core would work through photos the
/// user may never open.
const AHEAD: Duration = Duration::from_secs(4);

/// Whether to prepare the file at `path` before it is asked for: when that is a read from the
/// cache, or the last develop was quick. Before the first one nobody knows, so no. A burst takes
/// longer than any single frame said.
pub(super) fn worth_ahead(root: &Path, path: &Path, settings: &RawSettings) -> bool {
    let took = Duration::from_millis(LAST_TOOK.load(Ordering::Relaxed));
    (settings.burst.is_empty() && quick(took)) || cached(root, path, settings)
}

/// Whether [`load`] finds the file at `path` in the cache.
pub(super) fn cached(root: &Path, path: &Path, settings: &RawSettings) -> bool {
    CacheKey::for_file(path).is_some_and(|k| cache::has_float_in(root, &k, settings))
}

fn quick(took: Duration) -> bool {
    !took.is_zero() && took <= AHEAD
}

/// The working image of the file at `path` with `settings`, from the cache or developed now — a
/// merged burst from `frames`.
pub(super) fn load(
    root: &Path,
    path: &Path,
    settings: &RawSettings,
    frames: &[FrameAt],
    abort: &AtomicBool,
    cache_budget_bytes: u64,
) -> Result<(WorkingImage, &'static str), MosaicError> {
    check(settings).map_err(MosaicError::Unsupported)?;
    let key = CacheKey::for_file(path);
    let from_cache = || key.as_ref().and_then(|k| cache::read_float_in(root, k, settings));
    if let Some(d) = from_cache() {
        return Ok((image_from(d, settings), "cache"));
    }
    let aborted = || MosaicError::Failed("decode aborted".into());
    let _turn = loop {
        match TURN.try_lock() {
            Ok(g) => break g,
            Err(TryLockError::Poisoned(e)) => break e.into_inner(),
            Err(TryLockError::WouldBlock) if abort.load(Ordering::Relaxed) => return Err(aborted()),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(15)),
        }
    };
    // Whoever had the turn may have developed this very file.
    if let Some(d) = from_cache() {
        return Ok((image_from(d, settings), "cache"));
    }
    let t = std::time::Instant::now();
    let d = if settings.burst.is_empty() {
        let d = develop(path, settings, abort)?;
        LAST_TOOK.store(t.elapsed().as_millis().max(1) as u64, Ordering::Relaxed);
        d
    } else {
        super::burst::again(path, settings, frames, abort, &crate::raw::decode_mosaic)?
    };
    if abort.load(Ordering::Relaxed) {
        return Err(aborted());
    }
    if let Some(key) = key {
        remember(root, &key, settings, &d, cache_budget_bytes);
    }
    Ok((image_from(d, settings), "engine 3"))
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

fn develop(path: &Path, settings: &RawSettings, abort: &AtomicBool) -> Result<FloatDecode, MosaicError> {
    let crate::raw::RawMosaic { mosaic, info } = crate::raw::decode_mosaic(path, abort)?;
    if abort.load(Ordering::Relaxed) {
        return Err(MosaicError::Failed("decode aborted before develop".into()));
    }
    let clipped = ingest::pack_bits(&ingest::clipped(&mosaic.data, mosaic.width, mosaic.height));
    let options = chairphoto_rawdev::Options { denoise: settings.denoise };
    let stop = || abort.load(Ordering::Relaxed);
    let picture = chairphoto_rawdev::develop_unless(&mosaic, &options, &stop).map_err(|e| {
        if stop() { MosaicError::Failed("decode aborted".into()) } else { MosaicError::Unsupported(e) }
    })?;
    drop(mosaic);
    decode_of(info, clipped, picture)
}

/// The engine's picture as the cache keeps it.
pub(super) fn decode_of(info: crate::raw::PictureInfo, clipped: Vec<u8>, picture: chairphoto_rawdev::Linear) -> Result<FloatDecode, MosaicError> {
    if (picture.width, picture.height) != (info.width as usize, info.height as usize)
        || picture.rgb.len() != picture.width * picture.height * 3
    {
        return Err(MosaicError::Failed("the RAW engine returned a picture of another size".into()));
    }
    Ok(FloatDecode { info, half: half::pack(&picture.rgb), clipped })
}

/// The picture as the pipeline takes it, turned for display.
pub(crate) fn image_from(d: FloatDecode, settings: &RawSettings) -> WorkingImage {
    let FloatDecode { info, half, clipped } = d;
    let (w, h) = (info.width, info.height);
    let linear = Rgb32FImage::from_raw(w, h, half::unpack(&half)).expect("length checked by develop and the cache");
    drop(half);
    let flags = GrayImage::from_raw(w, h, ingest::unpack_bits(&clipped, w as usize * h as usize)).expect("one flag per pixel");
    let (mut linear, mut flags) = (DynamicImage::ImageRgb32F(linear), DynamicImage::ImageLuma8(flags));
    linear.apply_orientation(info.orientation);
    flags.apply_orientation(info.orientation);
    let area = linear.into_rgb32f();
    WorkingImage {
        // `raw::decode_mosaic` reads the camera's rectangle and nothing else.
        frames: Frames::whole(area.width(), area.height()),
        area,
        made_by: MadeBy::Engine3 {
            settings: settings.clone(),
            clipped: Arc::new(ClipMap { bits: ingest::pack_bits(flags.into_luma8().as_raw()) }),
        },
        cam_mul: info.cam_mul,
        pre_mul: info.pre_mul,
        rgb_cam: info.rgb_cam,
        wbct: info.wbct,
        decoder: crate::raw::decoder_version(),
        camera_ev: None,
        camera_look: None,
        lens: info.lens,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::develop::Want;
    use crate::raw::PictureInfo;
    use image::metadata::Orientation;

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

    #[test]
    fn the_picture_and_its_clip_map_turn_together() {
        let (w, h) = (5u32, 3u32);
        let flags: Vec<u8> = (0..w * h).map(|i| (i == 4) as u8).collect(); // top right
        let rgb: Vec<f32> = (0..w * h).flat_map(|i| if i == 4 { [3.0, -0.5, 1.0] } else { [0.25; 3] }).collect();
        let d = FloatDecode { info: info(w, h, Orientation::Rotate90), half: half::pack(&rgb), clipped: ingest::pack_bits(&flags) };
        let img = image_from(d, &new_settings());
        assert_eq!((img.area.dimensions(), img.engine()), ((3, 5), 3));
        // A quarter turn clockwise takes the top right to the bottom right.
        assert_eq!(img.area.get_pixel(2, 4).0, [3.0, -0.5, 1.0], "unclamped");
        let MadeBy::Engine3 { clipped, .. } = &img.made_by else { panic!() };
        let map = clipped.as_picture(3, 5);
        let marked: Vec<_> = map.enumerate_pixels().filter(|(_, _, p)| p.0 == [1.0; 3]).map(|(x, y, _)| (x, y)).collect();
        assert_eq!(marked, [(2, 4)]);
    }

    #[test]
    fn a_neighbour_is_developed_ahead_only_when_that_is_quick() {
        assert!(!quick(Duration::ZERO), "not known yet");
        assert!(quick(Duration::from_millis(900)));
        assert!(!quick(Duration::from_secs(5)));
    }

    #[test]
    fn another_revisions_version_is_refused_not_redrawn() {
        assert!(check(&new_settings()).is_ok());
        let next = RawSettings { rev: chairphoto_rawdev::REVISION + 1, ..new_settings() };
        assert!(check(&next).unwrap_err().contains("revision"));
        assert!(check(&RawSettings { denoise: f32::NAN, ..new_settings() }).is_err());
        let json = format!(r#"{{"engine":3,"raw":{{"rev":{}}}}}"#, next.rev);
        assert!(crate::develop::Want::for_record(&json).is_err());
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

//! Engine 3's working image (docs/editing.md "Engine 3"): the sensor data
//! (`raw::decode_mosaic`) through ChairPhoto's own engine (`chairphoto-rawdev`), kept in the
//! decode cache.
//!
//! The picture always passes through half floats, on a fresh develop as on a cache hit, so
//! the two give the same pixels.
//!
//! # Room for what comes next
//!
//! Three later stages have their place here. Each is part of what the pixels are, so each
//! adds a field to [`RawSettings`] — absent on every record saved before it — and is thereby
//! stamped on the version, part of the cache key, and refused by a build that lacks it.
//!
//! - **A learned look per camera.** Computed in the background from the user's own files
//!   (each RAW against the JPEG its camera made), stored as immutable rows of a prefixed
//!   table (`rawlook__looks`). It is a display-side
//!   colour change, applied after this image by the engine-2/3 pipeline
//!   (`plugins::edit::finish_linear`, where `display` is applied), so it does not belong in
//!   the cache key: the record names the row, and re-learning writes a new row.
//! - **Merging a burst.** The app action that merges a stack hands the other frames' photo
//!   UUIDs to the settings; [`develop`] unpacks each with `decode_mosaic` and gives the
//!   engine the list. The cache key then needs each frame's file identity too.
//! - **A neural stage.** `chairphoto-rawdev` has no model runtime and stays without one: the
//!   core would run it through `plugins/onnx.rs`, between unpacking and [`develop`]'s call,
//!   on the [`Mosaic`](chairphoto_rawdev::Mosaic); the settings name the model by its hash.

use super::cache::{self, CacheKey, FloatDecode};
use crate::develop_source::RawSettings;
use crate::plugins::edit::{ClipMap, MadeBy, WorkingImage};
use crate::raw::MosaicError;
use chairphoto_rawdev::{half, ingest};
use image::{DynamicImage, GrayImage, Rgb32FImage};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::Duration;

/// What a new edit is developed with.
pub fn new_settings() -> RawSettings {
    RawSettings { rev: chairphoto_rawdev::REVISION, denoise: 1.0 }
}

/// Refuse settings this build would not draw as they were saved.
pub fn check(settings: &RawSettings) -> Result<(), String> {
    if settings.rev != chairphoto_rawdev::REVISION {
        return Err(format!(
            "this version was made with revision {} of the RAW engine; this build has revision {}",
            settings.rev,
            chairphoto_rawdev::REVISION
        ));
    }
    if !(0.0..=1.0).contains(&settings.denoise) {
        return Err("this version's noise reduction setting is out of range".into());
    }
    Ok(())
}

/// One develop at a time: it holds the sensor data and the picture at once and uses every
/// core, so two side by side (the session and a Library render) would only cost memory.
static TURN: Mutex<()> = Mutex::new(());

/// The working image of the file at `path` with `settings`, from the cache or developed now.
pub(super) fn load(
    root: &Path,
    path: &Path,
    settings: &RawSettings,
    abort: &AtomicBool,
    cache_budget_bytes: u64,
) -> Result<(WorkingImage, &'static str), MosaicError> {
    check(settings).map_err(MosaicError::Unsupported)?;
    let key = CacheKey::for_file(path);
    let cached = || key.as_ref().and_then(|k| cache::read_float_in(root, k, settings));
    if let Some(d) = cached() {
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
    if let Some(d) = cached() {
        return Ok((image_from(d, settings), "cache"));
    }
    let d = develop(path, settings, abort)?;
    if abort.load(Ordering::Relaxed) {
        return Err(aborted());
    }
    if let Some(key) = key.filter(|_| cache_budget_bytes > 0) {
        if let Err(e) = cache::write_float_in(root, &key, settings, &d) {
            eprintln!("develop: {e}");
        }
        cache::trim_in(root, crate::raw::decoder_version(), cache_budget_bytes);
    }
    Ok((image_from(d, settings), "engine 3"))
}

fn develop(path: &Path, settings: &RawSettings, abort: &AtomicBool) -> Result<FloatDecode, MosaicError> {
    let crate::raw::RawMosaic { mosaic, info } = crate::raw::decode_mosaic(path, abort)?;
    if abort.load(Ordering::Relaxed) {
        return Err(MosaicError::Failed("decode aborted before develop".into()));
    }
    let clipped = ingest::pack_bits(&ingest::clipped(&mosaic.data, mosaic.width, mosaic.height));
    let options = chairphoto_rawdev::Options { denoise: settings.denoise };
    let picture = chairphoto_rawdev::develop(&mosaic, &options).map_err(MosaicError::Unsupported)?;
    drop(mosaic);
    if (picture.width, picture.height) != (info.width as usize, info.height as usize)
        || picture.rgb.len() != picture.width * picture.height * 3
    {
        return Err(MosaicError::Failed("the RAW engine returned a picture of another size".into()));
    }
    Ok(FloatDecode { info, half: half::pack(&picture.rgb), clipped })
}

/// The picture as the pipeline takes it, turned for display.
fn image_from(d: FloatDecode, settings: &RawSettings) -> WorkingImage {
    let FloatDecode { info, half, clipped } = d;
    let (w, h) = (info.width, info.height);
    let linear = Rgb32FImage::from_raw(w, h, half::unpack(&half)).expect("length checked by develop and the cache");
    drop(half);
    let flags = GrayImage::from_raw(w, h, ingest::unpack_bits(&clipped, w as usize * h as usize)).expect("one flag per pixel");
    let (mut linear, mut flags) = (DynamicImage::ImageRgb32F(linear), DynamicImage::ImageLuma8(flags));
    linear.apply_orientation(info.orientation);
    flags.apply_orientation(info.orientation);
    let linear = linear.into_rgb32f();
    WorkingImage {
        width: linear.width(),
        height: linear.height(),
        linear,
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
        lens: info.lens,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!((img.width, img.height, img.engine()), (3, 5, 3));
        // A quarter turn clockwise takes the top right to the bottom right.
        assert_eq!(img.linear.get_pixel(2, 4).0, [3.0, -0.5, 1.0], "unclamped");
        let MadeBy::Engine3 { clipped, .. } = &img.made_by else { panic!() };
        let map = clipped.as_picture(3, 5);
        let marked: Vec<_> = map.enumerate_pixels().filter(|(_, _, p)| p.0 == [1.0; 3]).map(|(x, y, _)| (x, y)).collect();
        assert_eq!(marked, [(2, 4)]);
    }

    #[test]
    fn another_revisions_version_is_refused_not_redrawn() {
        assert!(check(&new_settings()).is_ok());
        let next = RawSettings { rev: chairphoto_rawdev::REVISION + 1, denoise: 1.0 };
        assert!(check(&next).unwrap_err().contains("revision"));
        assert!(check(&RawSettings { denoise: f32::NAN, ..new_settings() }).is_err());
        let json = format!(r#"{{"engine":3,"raw":{{"rev":{}}}}}"#, next.rev);
        assert!(crate::develop::Want::for_record(&json).is_err());
    }

    /// With real RAWs (`CHAIRPHOTO_RAW_CORPUS`): a fresh develop and the cache hit after it
    /// give the same pixels; a file engine 3 refuses falls back for a new edit, saying why,
    /// and is an error for a saved engine-3 version.
    #[test]
    fn corpus_develops_or_falls_back_clearly() {
        let Ok(dir) = std::env::var("CHAIRPHOTO_RAW_CORPUS") else {
            println!("SKIPPED: corpus_develops_or_falls_back_clearly — set CHAIRPHOTO_RAW_CORPUS");
            return;
        };
        let _cache = crate::thumbnails::tests::test_lock();
        let tmp = crate::test_support::TestTmpDir::new("engine3-corpus");
        std::env::set_var("XDG_CACHE_HOME", tmp.join("cache"));
        let idle = AtomicBool::new(false);
        let budget = 1 << 30; // about two photos at a time
        let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).collect();
        files.sort();
        for path in &files {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let load = |want: &crate::develop::Want| crate::develop::session::load_image(path, want, &idle, budget);
            let t = std::time::Instant::now();
            match load(&crate::develop::Want::New { engine3: true }) {
                Err(e) => println!("{name}: neither engine — {e}"),
                Ok((img, from)) => match &img.made_by {
                    MadeBy::Engine2 { instead } => {
                        println!("{name}: engine 2 ({from}) instead — {}", instead.as_deref().expect("a reason"));
                        assert!(load(&crate::develop::Want::Engine3(new_settings())).is_err(), "{name}: a saved version falls back");
                    }
                    MadeBy::Engine3 { clipped, .. } => {
                        let (fresh, n) = (t.elapsed(), clipped.bits.iter().map(|b| b.count_ones()).sum::<u32>());
                        assert_eq!(from, "engine 3");
                        let t = std::time::Instant::now();
                        let (again, from) = load(&crate::develop::Want::Engine3(new_settings())).unwrap();
                        assert_eq!(from, "cache", "{name}");
                        assert!(again.linear == img.linear, "{name}: the cache gives other pixels");
                        let MadeBy::Engine3 { clipped: again, .. } = &again.made_by else { panic!() };
                        assert_eq!(clipped, again);
                        let (lo, hi) = img.linear.iter().fold((0f32, 0f32), |(l, h), v| (l.min(*v), h.max(*v)));
                        println!("{name}: {}x{} in {fresh:.2?}, cached {:.2?}; values {lo:.3}..{hi:.3}, {n} px clipped", img.width, img.height, t.elapsed());
                    }
                },
            }
        }
    }
}

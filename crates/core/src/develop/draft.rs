//! The first picture of an open (docs/editing.md "The first picture"): engine 3's **draft**, the
//! sensor data binned to screen size by `chairphoto_rawdev::draft` in a few hundredths of a
//! second, shown on the Darkroom's stage while the working image is developed behind it.
//!
//! A draft is a stand-in and never a record's image:
//!
//! - it is made as [`MadeBy::Draft`], which no [`Want`](super::Want) is met by, so no open
//!   adopts it, no render outside the session finds it (`ResidentSet::find_photo`), and every
//!   render but the stage's own refuses it (`plugins::edit::check_made_for`);
//! - it is resident under a token kind of its own (`SourceToken::Draft`), beside the working
//!   image of the same claim and never in its place, and follows the same ownership: the
//!   claim's flag is checked under the resident set's lock before it is inserted
//!   (`session::publish_draft`), a newer claim keeps only the drafts of the photo it opens and
//!   of that photo's neighbours, and a close or a catalog switch releases them all.
//!
//! The camera's look is measured on the draft (`session::match_camera`) and the working image
//! made behind it takes that same look, so nothing changes colour when the image replaces the
//! draft, and the measurement is not part of the wait for either.
//!
//! The draft passes through half floats on its way to the screen, from the sensor data as from
//! the cache (`cache::read_draft_in`), so both give the same pixels and the same look.
//!
//! Measuring the look takes several times as long as the draft itself, so the cache keeps it
//! with the draft ([`KeptLook`]), under what it was refined from: the next open of the photo,
//! or the step to it after it was prepared as a neighbour, shows the first picture without
//! measuring anything. It is the same look to the last digit, not another measurement.

use super::cache::{self, CacheKey};
use crate::develop_source::RawSettings;
use crate::framing::Frames;
use crate::plugins::edit::{MadeBy, WorkingImage};
use crate::raw::{PictureInfo, RawMosaic};
use chairphoto_rawdev::half;
use image::{DynamicImage, Rgb32FImage};
use std::path::Path;

/// The longer side a draft has at least, where the frame is that large: the longest edge of
/// the stage's frames (the app's `FULL_EDGE`). The stage draws nothing larger and enlarges its
/// frame when zoomed, so until the image is there a zoomed stage shows the draft enlarged.
pub const LONG_SIDE: usize = 1400;

/// A draft as it is kept: its header, with the draft's own size, half floats in sensor
/// orientation, and the look measured on it, if one was.
#[derive(Debug)]
pub(crate) struct Kept {
    pub info: PictureInfo,
    pub half: Vec<u16>,
    pub look: Option<KeptLook>,
}

/// The look measured on a draft (`develop::look::of_photo`), and what it was refined from.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct KeptLook {
    /// [`look_base`] of the camera's look at the time.
    pub base: u64,
    pub text: String,
}

/// Before a kept look in the cache file.
const LOOK_MARK: &[u8; 4] = b"LOOK";

/// What a look measured on a draft depends on besides the draft and the camera's own JPEG: the
/// camera's learned look it was refined from (`None`: the general one). Counted up in the seed
/// when the measurement itself changes.
pub(crate) fn look_base(camera: Option<&str>) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in b"measured.2|".iter().chain(camera.unwrap_or("general").as_bytes()) {
        hash = (hash ^ *byte as u64).wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

impl KeptLook {
    fn bytes(&self) -> Vec<u8> {
        let text = self.text.as_bytes();
        [LOOK_MARK.as_slice(), &self.base.to_le_bytes(), &(text.len() as u32).to_le_bytes(), text].concat()
    }

    /// What [`bytes`](Self::bytes) wrote, whole; anything else is no look.
    fn from(tail: &[u8]) -> Option<KeptLook> {
        let (mark, rest) = tail.split_at_checked(4)?;
        let (base, rest) = rest.split_at_checked(8)?;
        let (len, text) = rest.split_at_checked(4)?;
        if mark != LOOK_MARK || u32::from_le_bytes(len.try_into().ok()?) as usize != text.len() {
            return None;
        }
        Some(KeptLook { base: u64::from_le_bytes(base.try_into().ok()?), text: String::from_utf8(text.to_vec()).ok()? })
    }
}

impl Kept {
    /// The look kept with this draft, if it was refined from the camera's look `base` and is one
    /// this build would measure now (`develop::look`'s format).
    pub fn look_from(&self, base: u64) -> Option<String> {
        self.look.as_ref().filter(|l| l.base == base && crate::develop::look::unpack(&l.text).is_ok()).map(|l| l.text.clone())
    }
}

/// The draft of an unpacked frame, for a develop with `settings`. An error when the frame is
/// too small to gain from one, or the engine cannot take it.
pub(crate) fn make(raw: &RawMosaic, settings: &RawSettings) -> Result<Kept, String> {
    use chairphoto_rawdev::draft;
    let (w, h) = (raw.mosaic.width, raw.mosaic.height);
    let scale = draft::scale_for(w, h, LONG_SIDE);
    if scale < draft::LEAST {
        return Err(format!("a {w}x{h} frame is developed as quickly as a draft of it is made"));
    }
    let picture = draft::develop(&raw.mosaic, scale, settings.denoise)?;
    if picture.rgb.len() != picture.width * picture.height * 3 || picture.width == 0 {
        return Err("the RAW engine returned a draft of another size".into());
    }
    let info = PictureInfo { width: picture.width as u32, height: picture.height as u32, ..raw.info.clone() };
    Ok(Kept { info, half: half::pack(&picture.rgb), look: None })
}

/// The draft as the pipeline takes it, turned for display. `None` for one that is not what
/// [`make`] returns (a damaged file).
pub(crate) fn image_from(kept: &Kept, settings: &RawSettings) -> Option<WorkingImage> {
    let Kept { info, half, .. } = kept;
    let info = info.clone();
    let (w, h) = (info.width, info.height);
    if half.len() as u64 != w as u64 * h as u64 * 3 || w == 0 || h == 0 {
        return None;
    }
    let linear = Rgb32FImage::from_raw(w, h, half::unpack(half))?;
    let mut linear = DynamicImage::ImageRgb32F(linear);
    linear.apply_orientation(info.orientation);
    let area = linear.into_rgb32f();
    Some(WorkingImage {
        frames: Frames::whole(area.width(), area.height()),
        area: std::sync::Arc::new(area),
        made_by: MadeBy::Draft { settings: settings.clone() },
        cam_mul: info.cam_mul,
        pre_mul: info.pre_mul,
        rgb_cam: info.rgb_cam,
        wbct: info.wbct,
        decoder: crate::raw::decoder_version(),
        camera_ev: None,
        camera_look: None,
        lens: info.lens,
    })
}

/// The kept draft of the file at `path`, if the cache has it.
pub(crate) fn kept(root: &Path, path: &Path, settings: &RawSettings) -> Option<Kept> {
    let key = CacheKey::for_file(path)?;
    cache::read_draft_in(root, &key, settings, LONG_SIDE).map(|(info, half, tail)| Kept { info, half, look: KeptLook::from(&tail) })
}

/// Keep a draft for the next open, and say whether the cache has it now. Best effort, like
/// every write to the cache; the caller sees to the budget (`cache::trim_in`) once it is done
/// writing.
pub(crate) fn remember(root: &Path, path: &Path, settings: &RawSettings, kept: &Kept, cache_budget_bytes: u64) -> bool {
    if cache_budget_bytes == 0 {
        return false;
    }
    let Some(key) = CacheKey::for_file(path) else { return false };
    let tail = kept.look.as_ref().map(KeptLook::bytes).unwrap_or_default();
    match cache::write_draft_in(root, &key, settings, LONG_SIDE, &kept.info, &kept.half, &tail) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("develop: {e}");
            false
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::develop::Want;
    use chairphoto_rawdev::{Cfa, Mosaic};
    use image::metadata::Orientation;

    /// Fujifilm's 6x6 pattern, as `chairphoto_rawdev` writes it in its own tests.
    pub(crate) const XTRANS: [[u8; 6]; 6] =
        [[1, 1, 0, 1, 1, 2], [1, 1, 2, 1, 1, 0], [2, 0, 1, 0, 2, 1], [1, 1, 2, 1, 1, 0], [1, 1, 0, 1, 1, 2], [0, 2, 1, 2, 0, 1]];

    /// A frame of `w`x`h` photosites showing a warm grey that brightens to the right, taken
    /// upright (the sensor's rows run down the picture's right side).
    pub(crate) fn frame(cfa: Cfa, w: usize, h: usize) -> RawMosaic {
        let wb = [2.0, 1.0, 1.5];
        let value = |p: usize| {
            let (x, y) = (p % w, p / w);
            let grey = 0.05 + 0.4 * x as f32 / w as f32;
            let noise = ((p as u32).wrapping_mul(0x9e37_79b9) >> 8) as f32 / (1 << 24) as f32 - 0.5;
            grey * [1.2, 1.0, 0.8][cfa.at(x, y)] / wb[cfa.at(x, y)] + 0.002 * noise
        };
        let mosaic = Mosaic {
            width: w,
            height: h,
            data: (0..w * h).map(value).collect(),
            cfa,
            wb,
            cam_to_srgb: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            iso: Some(200.0),
            camera: "Test".into(),
        };
        let info = PictureInfo {
            width: w as u32,
            height: h as u32,
            orientation: Orientation::Rotate90,
            cam_mul: [2.0, 1.0, 1.5, 1.0],
            pre_mul: [2.0, 1.0, 1.5, 0.0],
            rgb_cam: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            wbct: Vec::new(),
            lens: None,
        };
        RawMosaic { mosaic, info, optics: None }
    }

    /// A draft image of a frame of that kind, for the session's tests.
    pub(crate) fn image(settings: &RawSettings) -> std::sync::Arc<WorkingImage> {
        let raw = frame(Cfa::Bayer([0, 1, 1, 2]), 2 * LONG_SIDE + 40, 240);
        std::sync::Arc::new(image_from(&make(&raw, settings).unwrap(), settings).unwrap())
    }

    fn mean(image: &WorkingImage, x0: u32, x1: u32, y0: u32, y1: u32) -> [f32; 3] {
        let mut sum = [0f64; 3];
        for y in y0..y1 {
            for x in x0..x1 {
                for (s, v) in sum.iter_mut().zip(image.area.get_pixel(x, y).0) {
                    *s += v as f64;
                }
            }
        }
        sum.map(|s| (s / ((x1 - x0) * (y1 - y0)) as f64) as f32)
    }

    /// Bayer and X-Trans alike: a screen-size picture of the scene in the scene's colours,
    /// turned for display, that says it is a draft and that no record's image is asked for by.
    #[test]
    fn a_draft_is_a_screen_size_picture_of_either_mosaic_and_nobodys_image() {
        let settings = crate::develop::engine3::new_settings();
        for cfa in [Cfa::Bayer([0, 1, 1, 2]), Cfa::XTrans(XTRANS)] {
            let raw = frame(cfa, 2 * LONG_SIDE + 40, 480);
            let kept = make(&raw, &settings).unwrap_or_else(|e| panic!("{cfa:?}: {e}"));
            assert_eq!((kept.info.width, kept.info.height), (LONG_SIDE as u32 + 20, 240), "{cfa:?}: half the frame");
            let image = image_from(&kept, &settings).unwrap();
            assert_eq!(image.area.dimensions(), (240, LONG_SIDE as u32 + 20), "{cfa:?}: turned upright");
            assert!(image.is_draft() && image.engine() == 3);
            // The frame's left is the picture's top after the quarter turn: dark there, bright at
            // the bottom, and warm (more red than blue) everywhere.
            let (top, bottom) = (mean(&image, 40, 200, 100, 200), mean(&image, 40, 200, 1200, 1300));
            assert!(top[1] > 0.05 && top[1] < 0.12 && bottom[1] > 0.35 && bottom[1] < 0.45, "{cfa:?}: {top:?} {bottom:?}");
            for px in [top, bottom] {
                assert!((px[0] / px[1] - 1.2).abs() < 0.03 && (px[2] / px[1] - 0.8).abs() < 0.03, "{cfa:?}: {px:?}");
            }
            for want in [Want::New { engine3: true }, Want::Engine3(settings.clone()), Want::Engine2, Want::New { engine3: false }] {
                assert!(!want.fits(&image), "{cfa:?}: {want:?} is met by a draft");
            }
            assert!(Want::New { engine3: true }.drafted_as(&image) && Want::Engine3(settings.clone()).drafted_as(&image));
            let other = RawSettings { denoise: 0.5, ..settings.clone() };
            assert!(!Want::Engine3(other).drafted_as(&image) && !Want::Engine2.drafted_as(&image));
        }
    }

    /// From the cache it is the same picture, bit for bit; a frame at screen size already, or
    /// one the engine refuses, has no draft.
    #[test]
    fn a_kept_draft_is_the_same_picture_and_a_small_frame_has_none() {
        let settings = crate::develop::engine3::new_settings();
        let dir = crate::test_support::TestTmpDir::new("draft-kept");
        let file = dir.join("a.ARW");
        std::fs::write(&file, b"stands for a RAW").unwrap();
        let raw = frame(Cfa::Bayer([0, 1, 1, 2]), 2 * LONG_SIDE + 40, 240);
        let mut made = make(&raw, &settings).unwrap();
        assert!(kept(&dir, &file, &settings).is_none());
        remember(&dir, &file, &settings, &made, 0);
        assert!(kept(&dir, &file, &settings).is_none(), "no budget, no cache");
        remember(&dir, &file, &settings, &made, 1 << 30);
        let back = kept(&dir, &file, &settings).expect("a hit");
        assert!(image_from(&back, &settings).unwrap().area == image_from(&made, &settings).unwrap().area);
        assert_eq!(back.look, None);
        // The look measured on it comes back with it, for the camera's look it was refined from
        // and no other; one this build does not read is none.
        let general = crate::develop::look::pack(&chairphoto_rawdev::colour::CameraLook::general()).unwrap();
        made.look = Some(KeptLook { base: look_base(None), text: general.clone() });
        remember(&dir, &file, &settings, &made, 1 << 30);
        let back = kept(&dir, &file, &settings).expect("a hit");
        assert_eq!(back.look_from(look_base(None)), Some(general.clone()));
        assert_eq!(back.look_from(look_base(Some(&general))), None, "refined from another look of the camera");
        assert_ne!(look_base(Some("a")), look_base(Some("b")));
        made.look = Some(KeptLook { base: look_base(None), text: general.replacen("1.", "9.", 1) });
        remember(&dir, &file, &settings, &made, 1 << 30);
        assert_eq!(kept(&dir, &file, &settings).unwrap().look_from(look_base(None)), None);
        for cut in [1, 5, 4000] {
            let bytes = made.look.as_ref().unwrap().bytes();
            assert_eq!(KeptLook::from(&bytes[..bytes.len() - cut]), None, "cut by {cut}");
        }
        assert!(kept(&dir, &file, &RawSettings { denoise: 0.5, ..settings.clone() }).is_none());
        // A damaged one is no picture.
        let short = Kept { info: raw.info.clone(), half: vec![0; 5], look: None };
        assert!(image_from(&short, &settings).is_none());

        let small = frame(Cfa::Bayer([0, 1, 1, 2]), 2 * LONG_SIDE - 2, 240);
        assert!(make(&small, &settings).unwrap_err().contains("as quickly"));
        let mut bad = frame(Cfa::Bayer([0, 1, 1, 2]), 2 * LONG_SIDE + 40, 240);
        bad.mosaic.wb = [0.0, 1.0, 1.0];
        assert!(make(&bad, &settings).is_err());
    }

    /// With a real RAW at `CHAIRPHOTO_RAW_FIXTURE`: what the first picture of an open costs, step
    /// by step, beside the steps of a cache hit; and how far the look measured on the draft is
    /// from the one measured on the developed picture.
    #[test]
    fn fixture_first_picture_costs() {
        let Ok(fixture) = std::env::var("CHAIRPHOTO_RAW_FIXTURE") else {
            println!("SKIPPED: fixture_first_picture_costs — set CHAIRPHOTO_RAW_FIXTURE");
            return;
        };
        use std::time::Instant;
        let path = Path::new(&fixture);
        let idle = std::sync::atomic::AtomicBool::new(false);
        let settings = crate::develop::engine3::new_settings();
        let _ = crate::thumbnails::preview_bytes(path);
        for round in 0..2 {
            let t = Instant::now();
            let raw = crate::raw::decode_mosaic(path, &idle, settings.rev).unwrap();
            let unpack = t.elapsed();
            let t = Instant::now();
            let made = make(&raw, &settings).unwrap();
            let draft = t.elapsed();
            let t = Instant::now();
            let mut image = image_from(&made, &settings).unwrap();
            let turn = t.elapsed();
            let t = Instant::now();
            crate::develop::session::match_camera(path, &mut image, None);
            println!("DRAFT {round}: {}x{} unpack {unpack:.2?}, draft {draft:.2?}, turn {turn:.2?}, look {:.2?}", image.area.width(), image.area.height(), t.elapsed());
            {
                // The look's parts, as `look::of_photo` does them on a draft.
                use chairphoto_rawdev::colour;
                let t = Instant::now();
                let bytes = crate::thumbnails::preview_bytes(path).unwrap();
                let t1 = t.elapsed();
                let jpeg = image::load_from_memory(&bytes).unwrap().to_rgb8();
                let t2 = t.elapsed();
                let whole = image.picture(crate::framing::Framing::Camera).into_owned();
                let linear = chairphoto_rawdev::Linear { width: whole.width() as usize, height: whole.height() as usize, rgb: whole.into_raw() };
                let t3 = t.elapsed();
                let matched = colour::match_photo_rgb8(&linear, jpeg.width() as usize, jpeg.height() as usize, jpeg.as_raw()).unwrap();
                let t4 = t.elapsed();
                let look = colour::photo_look(&colour::CameraLook::general(), &matched);
                let t5 = t.elapsed();
                println!(
                    "DRAFT look parts: preview {t1:.2?} ({}x{}), its decode {:.2?}, the draft's frame {:.2?}, match {:.2?}, fit {:.2?} ({})",
                    jpeg.width(),
                    jpeg.height(),
                    t2 - t1,
                    t3 - t2,
                    t4 - t3,
                    t5 - t4,
                    look.is_some()
                );
                // What `rawdev`'s `look_speed` example reads: the draft whole and at 1024 px, the
                // JPEG and the photo's light.
                if let Ok(stem) = std::env::var("CHAIRPHOTO_LOOK_DUMP") {
                    let put = |name: &str, w: usize, h: usize, bytes: &[u8]| {
                        let mut out = Vec::from((w as u32).to_le_bytes());
                        out.extend((h as u32).to_le_bytes());
                        out.extend(bytes);
                        std::fs::write(format!("{stem}.{name}"), out).unwrap();
                    };
                    let floats = |v: &[f32]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
                    let whole = image.picture(crate::framing::Framing::Camera);
                    let small = crate::plugins::edit::linear::downscale_linear(&whole, 1024);
                    put("full", whole.width() as usize, whole.height() as usize, &floats(whole.as_raw()));
                    put("lin", small.width() as usize, small.height() as usize, &floats(small.as_raw()));
                    put("jpg", jpeg.width() as usize, jpeg.height() as usize, jpeg.as_raw());
                    // The camera's picture as a first open has it, with no preview cached.
                    let _cache = crate::thumbnails::tests::test_lock();
                    let kept = std::env::var_os("XDG_CACHE_HOME");
                    std::env::set_var("XDG_CACHE_HOME", format!("{stem}.nocache"));
                    let t = Instant::now();
                    let fresh = crate::thumbnails::camera_picture(path).unwrap();
                    println!("DRAFT camera picture without a preview: {:.2?} ({}x{})", t.elapsed(), fresh.width(), fresh.height());
                    kept.map(|k| std::env::set_var("XDG_CACHE_HOME", k));
                    put("jpf", fresh.width() as usize, fresh.height() as usize, fresh.as_raw());
                    std::fs::write(format!("{stem}.light"), colour::light([image.cam_mul[0], image.cam_mul[1], image.cam_mul[2]]).to_string()).unwrap();
                }
            }
            if round == 1 && std::env::var("CHAIRPHOTO_DRAFT_WHOLE").is_ok() {
                let dir = crate::test_support::TestTmpDir::new("draft-fixture");
                let t = Instant::now();
                let (mut whole, _) = crate::develop::engine3::load(crate::develop::For::File, &dir, path, &settings, &[], &idle, 1 << 40, &crate::raw::decode_mosaic).unwrap();
                println!("DRAFT develop {:.2?}", t.elapsed());
                let t = Instant::now();
                let (mut hit, from) = crate::develop::engine3::load(crate::develop::For::File, &dir, path, &settings, &[], &idle, 1 << 40, &crate::raw::decode_mosaic).unwrap();
                println!("DRAFT cache hit ({from}) {:.2?}", t.elapsed());
                let t = Instant::now();
                crate::develop::session::match_camera(path, &mut hit, None);
                println!("DRAFT look on the whole picture {:.2?}", t.elapsed());
                whole.camera_look = hit.camera_look.clone();
                let (a, b) = (image.camera_look.as_deref().unwrap(), whole.camera_look.as_deref().unwrap());
                let (a, b) = (crate::develop::look::unpack(a).unwrap(), crate::develop::look::unpack(b).unwrap());
                let small = crate::plugins::edit::linear::downscale_linear(&image.area, 720);
                let (pa, pb) = (crate::develop::look::paint(&small, &a, 0.0, &image.cam_mul), crate::develop::look::paint(&small, &b, 0.0, &image.cam_mul));
                let mut d: Vec<u8> = pa.as_raw().iter().zip(pb.as_raw()).map(|(a, b)| a.abs_diff(*b)).collect();
                d.sort_unstable();
                let mean = d.iter().map(|v| *v as f64).sum::<f64>() / d.len() as f64;
                println!("DRAFT look of the draft against the picture's, painted on the draft: mean {mean:.2}, 99 % {}, worst {} of 255; exposure {:+.3} against {:+.3} EV", d[d.len() * 99 / 100], d[d.len() - 1], a.baseline_ev, b.baseline_ev);
            }
        }
    }
}

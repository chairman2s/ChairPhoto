//! The camera look of an engine-3 edit (docs/editing.md "The camera's look"): how the camera
//! that took a photo renders its own JPEGs, as `chairphoto_rawdev::colour` learned it.
//!
//! A record carries the look itself (`cameraLook`, [`pack`]), not a reference to one: learning
//! again, another catalog, a merge or a bundle cannot change what a saved version looks like.
//! Preview and export both decode it from the record, so they paint with the same numbers.

use crate::plugins::edit::WorkingImage;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use chairphoto_rawdev::colour::{self, CameraLook, Display, CURVE, LATTICE};
use chairphoto_rawdev::Linear;
use image::{Rgb32FImage, RgbImage};

/// First in every packed look. It names this layout **and** how `colour::paint` draws from
/// it: a change to either needs a new one, and the old one's code kept.
const FORMAT: &str = "1.";
/// Steps per unit: 1/8192 is a thirtieth of an 8-bit level in the curve and the colour shift,
/// and leaves ±4 for the matrix.
const SCALE: f32 = 8192.0;
/// Exposure and light are in stops and need more room: ±32.
const SCALE_EV: f32 = 1024.0;
const NODES: usize = LATTICE[0] * LATTICE[1] * LATTICE[2];
const VALUES: usize = 3 + 9 + 9 + CURVE + NODES * 3;

/// `look` as a record carries it, about 4 KB of text. `None` when a value is out of range,
/// which no plausible look is.
pub fn pack(look: &CameraLook) -> Option<String> {
    let step = |v: f32, scale: f32| {
        let s = (v * scale).round();
        (s.abs() <= i16::MAX as f32).then_some(s as i16)
    };
    let mut values = vec![step(look.baseline_ev, SCALE_EV)?, step(look.light, SCALE_EV)?, look.photos.min(i16::MAX as u32) as i16];
    let rest = look.matrix.as_flattened().iter().chain(look.matrix_light.as_flattened()).chain(&look.curve).chain(look.shift.as_flattened());
    for v in rest {
        values.push(step(*v, SCALE)?);
    }
    if values.len() != VALUES {
        return None;
    }
    let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
    Some(format!("{FORMAT}{}", STANDARD.encode(bytes)))
}

/// What [`pack`] wrote. Anything else is an error, never a similar look.
pub fn unpack(text: &str) -> Result<CameraLook, String> {
    let unknown = || "this version's camera look is damaged or from a newer build".to_string();
    let bytes = text.strip_prefix(FORMAT).and_then(|t| STANDARD.decode(t).ok()).filter(|b| b.len() == VALUES * 2).ok_or_else(unknown)?;
    let v: Vec<i16> = bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
    let plain: Vec<f32> = v[3..].iter().map(|v| *v as f32 / SCALE).collect();
    let square = |at: usize| [0, 1, 2].map(|r| [0, 1, 2].map(|c| plain[at + r * 3 + c]));
    Ok(CameraLook {
        baseline_ev: v[0] as f32 / SCALE_EV,
        light: v[1] as f32 / SCALE_EV,
        photos: v[2].max(0) as u32,
        matrix: square(0),
        matrix_light: square(9),
        curve: plain[18..18 + CURVE].to_vec(),
        shift: plain[18 + CURVE..].chunks_exact(3).map(|c| [c[0], c[1], c[2]]).collect(),
    })
}

/// Paint a scene-linear picture through `look`, `ev` stops from its baseline. `cam_mul`: the
/// file's as-shot multipliers, which say what light it was taken in. Highlights above display
/// white roll off along the look's own curve.
pub fn paint(img: &Rgb32FImage, look: &CameraLook, ev: f32, cam_mul: &[f32; 4]) -> RgbImage {
    let out = colour::paint(look, img.as_raw(), ev, light_of(cam_mul));
    RgbImage::from_raw(img.width(), img.height(), out).expect("as many values as the picture has")
}

fn light_of(cam_mul: &[f32; 4]) -> f32 {
    colour::light([cam_mul[0], cam_mul[1], cam_mul[2]])
}

/// The camera's own JPEG as the look's teacher.
pub fn teacher(jpeg: &RgbImage) -> Display {
    Display {
        width: jpeg.width() as usize,
        height: jpeg.height() as usize,
        rgb: jpeg.as_raw().iter().map(|v| *v as f32 / 255.0).collect(),
    }
}

/// The look a new edit of this photo starts with: `camera`'s, or the general one for a body
/// not learned yet, refined by the photo's own JPEG — which also settles its exposure. Without
/// a usable JPEG, the camera's look as it is.
///
/// The fit compares the two at 256 px. A draft goes to it as it is; a whole picture is made
/// small here first, as it always was.
pub fn of_photo(image: &WorkingImage, camera: Option<&CameraLook>, jpeg: Option<&RgbImage>) -> Option<String> {
    let base = camera.cloned().unwrap_or_else(CameraLook::general);
    let refined = jpeg.and_then(|jpeg| {
        let whole = image.picture(crate::framing::Framing::Camera);
        let small = if image.is_draft() { whole.into_owned() } else { crate::plugins::edit::linear::downscale_linear(&whole, 1024) };
        let linear = Linear { width: small.width() as usize, height: small.height() as usize, rgb: small.into_raw() };
        let mut matched = colour::match_photo_rgb8(&linear, jpeg.width() as usize, jpeg.height() as usize, jpeg.as_raw()).ok()?;
        matched.light = light_of(&image.cam_mul);
        colour::photo_look(&base, &matched)
    });
    refined.as_ref().and_then(pack).or_else(|| pack(&base))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packed_look_reads_back_and_paints_the_same() {
        let look = CameraLook::general();
        let text = pack(&look).unwrap();
        assert!(text.len() < 5000, "{} bytes on every record", text.len());
        let back = unpack(&text).unwrap();
        assert_eq!(pack(&back).as_ref(), Some(&text), "packing again changes nothing");
        let img = Rgb32FImage::from_fn(64, 64, |x, y| {
            let v = (x as f32 / 8.0 - 7.0).exp2();
            image::Rgb([v * (0.3 + y as f32 / 64.0), v, v * (1.4 - y as f32 / 64.0) - 0.01])
        });
        let wb = [2.0, 1.0, 1.7, 1.0];
        let (a, b) = (paint(&img, &look, 0.0, &wb), paint(&img, &back, 0.0, &wb));
        let worst = a.as_raw().iter().zip(b.as_raw()).map(|(a, b)| a.abs_diff(*b)).max();
        assert!(worst <= Some(1), "{worst:?}");
    }

    #[test]
    fn a_damaged_or_unknown_look_is_an_error() {
        let text = pack(&CameraLook::general()).unwrap();
        for bad in ["", "1.", "1.####", &text[..text.len() - 8], &text.replacen("1.", "2.", 1)] {
            assert!(unpack(bad).is_err(), "{:?}", &bad[..bad.len().min(12)]);
        }
        let mut wild = CameraLook::general();
        wild.matrix[0][0] = 9.0;
        assert_eq!(pack(&wild), None);
        wild.matrix[0][0] = f32::NAN;
        assert_eq!(pack(&wild), None);
    }

    #[test]
    fn highlights_above_white_roll_off_and_come_back() {
        let look = CameraLook::general();
        let img = Rgb32FImage::from_fn(5, 1, |x, _| image::Rgb([(x as f32 / 2.0).exp2(); 3])); // 1 to 4
        let wb = [2.0, 1.0, 1.7, 1.0];
        let row = |ev: f32| paint(&img, &look, ev, &wb).pixels().map(|p| p.0[1]).collect::<Vec<_>>();
        let down = row(-3.0);
        assert!(down.windows(2).all(|w| w[0] < w[1]), "told apart three stops down: {down:?}");
        assert!(row(0.0).windows(2).all(|w| w[0] <= w[1]));
    }

    /// What `1.` looks paint, pinned: a saved version must not change with the maths. A
    /// mismatch means a new [`FORMAT`] (see there), not a new hash.
    #[test]
    fn the_painting_of_format_1_is_pinned() {
        use sha2::{Digest as _, Sha256};
        let look = CameraLook {
            baseline_ev: 1.25,
            light: 0.5,
            photos: 9,
            matrix: [[1.1, -0.06, -0.04], [-0.05, 1.12, -0.07], [0.02, -0.2, 1.18]],
            matrix_light: [[0.02, -0.01, -0.01], [0.0, 0.0, 0.0], [-0.01, -0.02, 0.03]],
            curve: (0..CURVE).map(|i| if i == 0 { -0.02 } else { (i as f32 - 0.5).min(21.0) / 21.0 }).collect(),
            shift: (0..NODES).map(|i| [0, 1, 2].map(|c| ((i * 7 + c * 5) % 13) as f32 / 400.0 - 0.015)).collect(),
        };
        let look = unpack(&pack(&look).unwrap()).unwrap();
        let img = Rgb32FImage::from_fn(96, 96, |x, y| {
            let v = (x as f32 / 8.0 - 8.0).exp2();
            image::Rgb([v * (y as f32 / 48.0) - 0.01, v, v * (2.0 - y as f32 / 48.0)])
        });
        let hash = |ev: f32| format!("{:x}", Sha256::digest(paint(&img, &look, ev, &[2.0, 1.0, 1.7, 1.0]).as_raw()))[..16].to_string();
        assert_eq!([hash(0.0), hash(-1.5)], ["8848b223c2d19730", "4375e812fbbb6d4a"]);
    }

    /// Real RAWs, on engine 3's picture: how far three renderings are from the camera's JPEG, in
    /// 8-bit levels. A new edit's look, scored only on blocks its fit never saw; the general look
    /// with nothing but its exposure matched; and engine 2's transform with its camera match.
    /// `CHAIRPHOTO_LOOK_FILE=<file>` takes a body's look, written by `corpus_teaches_a_look`, in
    /// place of the general one.
    /// `CHAIRPHOTO_LOOK_OUT=<folder>` keeps the pictures, as shot and two stops down.
    #[test]
    fn corpus_looks_come_closer_to_the_jpeg() {
        use crate::develop::engine3::tests::{corpus, plain};
        use crate::plugins::edit::linear;
        use chairphoto_rawdev::colour::Matched;
        const BLOCK: usize = 24;
        let idle = std::sync::atomic::AtomicBool::new(false);
        let general = match std::env::var("CHAIRPHOTO_LOOK_FILE") {
            Ok(file) => unpack(&std::fs::read_to_string(file).unwrap()).unwrap(),
            Err(_) => CameraLook::general(),
        };
        corpus("corpus_looks_come_closer_to_the_jpeg", |path, name| {
            let Ok((image, _)) = crate::develop::session::load_image(path, &crate::develop::Want::Engine3(plain()), &idle, 0) else { return };
            let jpeg = image::load_from_memory(&crate::thumbnails::preview_bytes(path).unwrap()).unwrap().to_rgb8();
            let small = linear::downscale_linear(&image.picture(crate::framing::Framing::Camera), 1024);
            let l = Linear { width: small.width() as usize, height: small.height() as usize, rgb: small.as_raw().clone() };
            let light = light_of(&image.cam_mul);
            let mut m = colour::match_photo(&l, &teacher(&jpeg)).unwrap();
            m.light = light;
            let ev = linear::camera_match_ev(&linear::downscale_linear(&image.picture(crate::framing::Framing::Camera), 256), &jpeg).unwrap_or(0.0);
            let half = |i: usize| (i % m.width / BLOCK + i / m.width / BLOCK) % 2;
            let grid = Rgb32FImage::from_raw(m.width as u32, m.height as u32, m.linear.clone()).unwrap();
            // Summed difference and count over the pixels of one half, or of both.
            let off = |out: &RgbImage, only: Option<usize>| {
                let each = out.as_raw().iter().zip(&m.jpeg).enumerate().filter(|(i, (_, j))| j.is_finite() && only.is_none_or(|h| half(i / 3) == h));
                each.fold((0f64, 0f64), |(d, n), (_, (o, j))| (d + (*o as f64 - *j as f64 * 255.0).abs(), n + 1.0))
            };
            let mean = |(d, n): (f64, f64)| d / n;
            let two = mean(off(&linear::to_display(&grid, linear::DisplayTransform::CameraColour, linear::BASELINE_EV + ev), None));
            let plain_look = mean(off(&paint(&grid, &general, colour::exposure(&general, &m).unwrap_or(0.0), &image.cam_mul), None));
            let mut kept = (0.0, 0.0);
            for hidden in 0..2 {
                let shown = m.jpeg.iter().enumerate().map(|(i, v)| if half(i / 3) == hidden { f32::NAN } else { *v }).collect();
                let taught = Matched { width: m.width, height: m.height, linear: m.linear.clone(), jpeg: shown, warp: m.warp, light, agreement: m.agreement };
                let look = colour::photo_look(&general, &taught).unwrap_or_else(|| general.clone());
                let (d, n) = off(&paint(&grid, &unpack(&pack(&look).unwrap()).unwrap(), 0.0, &image.cam_mul), Some(hidden));
                kept = (kept.0 + d, kept.1 + n);
            }
            println!("{name}: camera.2 {two:.2}, look {plain_look:.2}, refined (unseen blocks) {:.2}", mean(kept));
            if let Ok(dir) = std::env::var("CHAIRPHOTO_LOOK_OUT") {
                let look = unpack(&of_photo(&image, None, Some(&jpeg)).unwrap()).unwrap();
                image::imageops::thumbnail(&jpeg, small.width(), small.height()).save(format!("{dir}/{name}.jpeg.png")).unwrap();
                for stops in [0.0f32, -2.0] {
                    paint(&small, &look, stops, &image.cam_mul).save(format!("{dir}/{name}.look{stops:+}.png")).unwrap();
                    linear::to_display(&small, linear::DisplayTransform::CameraColour, linear::BASELINE_EV + ev + stops).save(format!("{dir}/{name}.cam2{stops:+}.png")).unwrap();
                }
            }
        });
    }
}

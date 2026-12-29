//! One real RAW through the export's own path with the Lens switch off and on, in the
//! revision that leaves red and blue to the camera's table and in the one that moves them
//! itself: whichever way, a colour is put onto green once.
//!
//! Needs a RAW whose chromatic table `lens::embedded` reads (a Sony ARW or a Fujifilm RAF),
//! named in `CHAIRPHOTO_LENS_RAW`; `CHAIRPHOTO_LENS_OUT`, a folder, keeps the four pictures
//! as PNG. Run it with `XDG_CACHE_HOME` somewhere disposable: it develops the file
//! twice and the decode cache keeps both.

use super::decode_export_source;
use crate::app::CatalogIdentity;
use chairphoto_rawdev::{fringe, Cfa, Mosaic};

const NAME: &str = "the_lens_switch_puts_a_colour_onto_green_once";

/// How far red lies outside green in `picture` at 0.5 and 0.9 of the way to the corner, as
/// the engine's own measure reads it off the picture's red and green. Not the sensor's
/// pixels (on the a6300 frame it was tried on, the finished picture read twice what the
/// sensor data did): good for comparing one picture of a file with another.
fn red_off_green(picture: &image::DynamicImage) -> [f64; 2] {
    let rgb = picture.to_rgb32f();
    let (w, h) = (rgb.width() as usize, rgb.height() as usize);
    let pattern = [0u8, 1, 1, 2];
    let data = (0..w * h).map(|i| rgb.as_raw()[3 * i + pattern[(i / w % 2) * 2 + i % w % 2] as usize]).collect();
    let mosaic = Mosaic {
        width: w,
        height: h,
        data,
        cfa: Cfa::Bayer(pattern),
        wb: [1.0; 3],
        cam_to_srgb: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        iso: None,
        camera: String::new(),
    };
    let (law, ..) = fringe::study(&mosaic)[0].expect("the picture has detail enough to read red against green");
    [law.at(0.5), law.at(0.9)]
}

#[test]
fn the_lens_switch_puts_a_colour_onto_green_once() {
    let Some(raw) = std::env::var_os("CHAIRPHOTO_LENS_RAW").map(std::path::PathBuf::from) else {
        println!("SKIPPED: {NAME} — set CHAIRPHOTO_LENS_RAW to a RAW file that carries the camera's lens tables");
        return;
    };
    assert!(crate::lens::embedded::read(&raw).is_some_and(|l| l.chromatic.is_some()), "no chromatic table is read from this file: take another");
    let keep = std::env::var_os("CHAIRPHOTO_LENS_OUT").map(std::path::PathBuf::from);
    let mut read = Vec::new();
    for rev in [chairphoto_rawdev::OLDEST, chairphoto_rawdev::REVISION] {
        for lens in [false, true] {
            // The second export of a revision takes its working image from the decode cache:
            // what the engine moved has to come back from there too.
            crate::develop::offline::clear();
            let record = format!(r#"{{"engine":3,"raw":{{"rev":{rev}}},"lens":{{"builtin":{lens}}}}}"#);
            let picture = decode_export_source(&raw, CatalogIdentity::unopened(7), 1, &record, true, &[]).unwrap();
            if let Some(dir) = &keep {
                picture.to_rgb8().save(dir.join(format!("rev{rev}-lens-{}.png", if lens { "on" } else { "off" }))).unwrap();
            }
            let off = red_off_green(&picture);
            println!("{NAME}: revision {rev}, Lens {}: red reads {:+.2} at half way, {:+.2} near the corner", if lens { "on" } else { "off" }, off[0], off[1]);
            read.push(off[1]);
        }
    }
    let [left, camera, engine, both] = read[..] else { unreachable!() };
    assert!(left.abs() > 0.5, "this file shows no red fringe to correct ({left:+.2} px): take another");
    assert!(camera.abs() < 0.5 * left.abs(), "the camera's table alone: {camera:+.2} px of {left:+.2}");
    assert!(engine.abs() < 0.5 * left.abs(), "the engine alone: {engine:+.2} px of {left:+.2}");
    // Corrected twice, red would lie as far off green as at first, on the other side.
    assert!(both.abs() < 0.5 * left.abs(), "engine and Lens switch together: {both:+.2} px of {left:+.2}");
}

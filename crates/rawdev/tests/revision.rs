//! **Saved versions never change.** What revision 10, the first one new edits use without being
//! asked, makes of a few small frames: pictures of `revision_10.txt`, written by its own code.
//! A mismatch means a version somebody saved now looks different. Do not write the file again:
//! give the new pixels a new `REVISION` and keep the old one drawable.
//!
//! Numbers and not a hash, because the last digits depend on the processor: with fused
//! multiply-add or without, and by how many values it adds at once. [`TOLERANCE`] is far above
//! that and far below what an eye or an 8-bit file can tell apart.
//!
//! `CHAIRPHOTO_REVISION_WRITE=1` writes the file, for a new revision's own.

use chairphoto_rawdev::ingest::Readout;
use chairphoto_rawdev::{develop, develop_burst, Cfa, Linear, Mosaic, Options, REVISION};
use std::fmt::Write;

const PINNED: u32 = 10;
/// Of the white level, or of the value itself where that is above white.
const TOLERANCE: f32 = 2e-4;
const SIDE: usize = 288;

const BAYER: Cfa = Cfa::Bayer([0, 1, 1, 2]);
const XTRANS: Cfa = Cfa::XTrans([
    [1, 1, 0, 1, 1, 2],
    [1, 1, 2, 1, 1, 0],
    [2, 0, 1, 0, 2, 1],
    [1, 1, 2, 1, 1, 0],
    [1, 1, 0, 1, 1, 2],
    [0, 2, 1, 2, 0, 1],
]);

/// A frame of ramps, edges and thin lines under `light`, from a sensor that counts `electrons`
/// at full scale: shot noise, read noise, whole steps of a 14-bit converter, clipped at 1.
fn shot(cfa: Cfa, light: f32, electrons: f32, seed: u64) -> Mosaic {
    let mut state = seed;
    let mut uniform = || {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (state >> 40) as f32 / (1u64 << 24) as f32
    };
    let wb = [2.0, 1.0, 1.5];
    let data = (0..SIDE * SIDE)
        .map(|i| {
            let (x, y) = (i % SIDE, i / SIDE);
            let c = cfa.at(x, y);
            let ramp = [x as f32, (x + y) as f32 / 2.0, (SIDE - y) as f32][c] / SIDE as f32;
            let blocks = if (x / 36 + y / 36) % 2 == 0 { 0.5 } else { 0.15 };
            let line = if (x + 2 * y) % 23 < 2 && y > SIDE / 2 { 0.3 } else { 0.0 };
            let clean = light * (0.4 * ramp + blocks + line) / wb[c];
            // Twelve uniform numbers add up to a good enough bell curve without a logarithm.
            let bell = (0..12).map(|_| uniform()).sum::<f32>() - 6.0;
            let noisy = clean + bell * (clean / electrons + (3.0 / electrons).powi(2)).sqrt();
            ((noisy * 16383.0).round() / 16383.0).min(1.0)
        })
        .collect();
    Mosaic {
        width: SIDE,
        height: SIDE,
        data,
        cfa,
        wb,
        cam_to_srgb: [[1.6, -0.5, -0.1], [-0.2, 1.5, -0.3], [0.0, -0.4, 1.4]],
        iso: None,
        camera: "test".into(),
    }
}

/// The same as whole readout values with a border, a black level per filter, and a sensor that
/// clips below the white level its file states.
fn read_out(mut frame: Mosaic) -> Mosaic {
    let (border, stride) = (6, SIDE + 10);
    let black = [512u16, 515, 510, 512];
    let mut samples = vec![0u16; stride * (SIDE + border)];
    for (i, v) in frame.data.iter().enumerate() {
        let (x, y) = (i % SIDE, i / SIDE);
        samples[(y + border) * stride + x + border] = ((v * 15_000.0) as i32 + black[y % 2 * 2 + x % 2] as i32).clamp(0, 15_400) as u16;
    }
    let (left, top, width, height) = (border, border, SIDE, SIDE);
    let black = black.map(f32::from).to_vec();
    frame.data = Readout { samples: &samples, stride, left, top, width, height, black, black_rows: 2, black_cols: 2, white: 16_383.0 }.normalize().unwrap();
    frame
}

/// Every kind of picture the engine makes: a bright and a clipped one, two that are so dark that
/// the networks judge them, less and no noise reduction, and a merged burst.
fn pictures() -> Vec<(&'static str, Linear)> {
    let one = |m: Mosaic, denoise| develop(&m, &Options { denoise }).unwrap();
    let burst: Vec<Mosaic> = (0..3).map(|i| shot(BAYER, 0.2, 2000.0, 50 + i)).collect();
    vec![
        ("bayer", one(shot(BAYER, 0.7, 20_000.0, 1), 1.0)),
        ("bayer.clipped", one(shot(BAYER, 1.9, 20_000.0, 2), 1.0)),
        ("bayer.readout", one(read_out(shot(BAYER, 1.9, 20_000.0, 9)), 1.0)),
        ("bayer.dark", one(shot(BAYER, 0.02, 2000.0, 3), 1.0)),
        ("bayer.half", one(shot(BAYER, 0.2, 2000.0, 4), 0.5)),
        ("bayer.off", one(shot(BAYER, 0.2, 2000.0, 5), 0.0)),
        ("xtrans", one(shot(XTRANS, 0.7, 20_000.0, 6), 1.0)),
        ("xtrans.clipped", one(shot(XTRANS, 1.9, 20_000.0, 7), 1.0)),
        ("xtrans.dark", one(shot(XTRANS, 0.02, 2000.0, 8), 1.0)),
        ("bayer.burst", develop_burst(&burst, Some(0), &Options::default()).unwrap().0),
    ]
}

/// `picture`'s values at 144 places spread over it, corners and borders included. Dark pictures
/// are written as bright as they will be looked at.
fn samples(name: &str, picture: &Linear) -> Vec<f32> {
    assert_eq!((picture.width, picture.height), (SIDE, SIDE), "{name}");
    let gain = if name.ends_with("dark") { 30.0 } else { 1.0 };
    (0..144)
        .flat_map(|i| {
            let (x, y) = ((i % 12) * (SIDE - 1) / 11, (i / 12) * (SIDE - 1) / 11);
            (0..3).map(move |c| picture.rgb[(y * SIDE + x) * 3 + c] * gain)
        })
        .collect()
}

#[test]
fn revision_10_draws_what_it_drew() {
    assert_eq!(REVISION, PINNED, "a new revision: pin it in a file of its own, and keep testing this one through the code that still draws it");
    let file = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/revision_10.txt");
    let now: Vec<_> = pictures().into_iter().map(|(name, p)| (name, samples(name, &p))).collect();
    if std::env::var("CHAIRPHOTO_REVISION_WRITE").is_ok_and(|v| v == "1") {
        let mut out = String::new();
        for (name, values) in &now {
            write!(out, "{name}").unwrap();
            values.iter().for_each(|v| write!(out, " {v:.5}").unwrap());
            out.push('\n');
        }
        std::fs::write(file, out).unwrap();
    }
    let kept = std::fs::read_to_string(file).unwrap();
    assert_eq!(kept.lines().count(), now.len());
    let mut changed = Vec::new();
    for (line, (name, values)) in kept.lines().zip(&now) {
        let mut words = line.split(' ');
        assert_eq!(words.next(), Some(*name));
        let kept: Vec<f32> = words.map(|w| w.parse().unwrap()).collect();
        assert_eq!(kept.len(), values.len(), "{name}");
        let off = kept.iter().zip(values).map(|(a, b)| (a - b).abs() / a.abs().max(1.0)).fold(0.0, f32::max);
        println!("{name}: {off:.6}");
        // Not `off > TOLERANCE`: a NaN must not pass.
        if !values.iter().all(|v| v.is_finite()) || off > TOLERANCE {
            changed.push(format!("{name} by {off}"));
        }
    }
    assert!(changed.is_empty(), "saved versions would look different: {changed:?}");
}

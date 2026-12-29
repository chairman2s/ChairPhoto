//! **Saved versions never change.** What each revision that new edits ever used without being
//! asked makes of a few small frames: revision 10 in `revision_10.txt`, 11 in `revision_11.txt`,
//! each written by its own code. A mismatch means a version somebody saved now looks different.
//! Do not write a file again: give the new pixels a new `REVISION`, with a file and a test of
//! its own, and keep the old ones drawable through `Options::revision`.
//!
//! Numbers and not a hash, because the last digits depend on the processor: with fused
//! multiply-add or without, and by how many values it adds at once. [`TOLERANCE`] is far above
//! that and far below what an eye or an 8-bit file can tell apart.
//!
//! `CHAIRPHOTO_REVISION_WRITE=11` writes that revision's file, for a new revision's own.

use chairphoto_rawdev::ingest::Readout;
use chairphoto_rawdev::{develop, develop_burst, Cfa, Linear, Mosaic, Options, OLDEST, REVISION};
use std::fmt::Write;

/// The newest revision with a file here.
const PINNED: u32 = 11;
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

/// A frame whose greens differ as a Canon 7D's do, and whose red and blue the lens drew larger
/// and smaller than green: what revision 11 puts right. Large enough for the engine to tell.
fn lens_shot() -> Mosaic {
    let (w, h) = (2400usize, 2000usize);
    let (cx, cy) = ((w as f32 - 1.0) / 2.0, (h as f32 - 1.0) / 2.0);
    let wb = [2.0, 1.0, 1.5];
    // Soft blobs on a grid that is not the sensor's, each of its own colour.
    let scene = |x: f32, y: f32, c: usize| -> f32 {
        let (u, v) = (0.019 * x + 0.007 * y, 0.0163 * y - 0.0057 * x);
        let cell = (u.floor() as i32 * 31 + v.floor() as i32 * 17).rem_euclid(7) as f32 / 7.0;
        let (fu, fv) = (u - u.floor() - 0.5, v - v.floor() - 0.5);
        let blob = (1.0 - (fu * fu + fv * fv) * 5.0).clamp(0.0, 1.0);
        let tint = [0.9, 1.0, 0.8][c] + 0.2 * (cell - 0.5) * [1.0, 0.0, -1.0][c];
        (0.08 + 0.5 * blob * (0.4 + 0.6 * cell)) * tint
    };
    let data = (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            let c = BAYER.at(x, y);
            // Red 0.15 % larger, blue 0.1 % smaller: 2.3 and 1.6 px in the corners.
            let size = [1.0 / 1.0015, 1.0, 1.0 / 0.999][c];
            let v = scene(cx + (x as f32 - cx) * size, cy + (y as f32 - cy) * size, c) / wb[c];
            let v = if c == 1 && y % 2 == 0 { v * 1.023 } else { v };
            (v * 16383.0).round() / 16383.0
        })
        .collect();
    Mosaic { width: w, height: h, data, cfa: BAYER, wb, cam_to_srgb: [[1.6, -0.5, -0.1], [-0.2, 1.5, -0.3], [0.0, -0.4, 1.4]], iso: None, camera: "test".into() }
}

/// Every kind of picture the engine makes: a bright and a clipped one, two that are so dark that
/// the networks judge them, less and no noise reduction, and a merged burst. From 11 on, one
/// with the faults of a sensor and a lens as well.
fn pictures(revision: u32) -> Vec<(&'static str, Linear)> {
    let one = |m: Mosaic, denoise| develop(&m, &Options { denoise, revision }).unwrap();
    let burst: Vec<Mosaic> = (0..3).map(|i| shot(BAYER, 0.2, 2000.0, 50 + i)).collect();
    let mut all = vec![
        ("bayer", one(shot(BAYER, 0.7, 20_000.0, 1), 1.0)),
        ("bayer.clipped", one(shot(BAYER, 1.9, 20_000.0, 2), 1.0)),
        ("bayer.readout", one(read_out(shot(BAYER, 1.9, 20_000.0, 9)), 1.0)),
        ("bayer.dark", one(shot(BAYER, 0.02, 2000.0, 3), 1.0)),
        ("bayer.half", one(shot(BAYER, 0.2, 2000.0, 4), 0.5)),
        ("bayer.off", one(shot(BAYER, 0.2, 2000.0, 5), 0.0)),
        ("xtrans", one(shot(XTRANS, 0.7, 20_000.0, 6), 1.0)),
        ("xtrans.clipped", one(shot(XTRANS, 1.9, 20_000.0, 7), 1.0)),
        ("xtrans.dark", one(shot(XTRANS, 0.02, 2000.0, 8), 1.0)),
        ("bayer.burst", develop_burst(&burst, Some(0), &Options::of(revision)).unwrap().0),
    ];
    if revision >= 11 {
        all.push(("bayer.lens", one(lens_shot(), 0.0)));
    }
    all
}

/// `picture`'s values at 144 places spread over it, corners and borders included. Dark pictures
/// are written as bright as they will be looked at.
fn samples(name: &str, picture: &Linear) -> Vec<f32> {
    let (w, h) = (picture.width, picture.height);
    assert_eq!(picture.rgb.len(), w * h * 3, "{name}");
    let gain = if name.ends_with("dark") { 30.0 } else { 1.0 };
    (0..144)
        .flat_map(|i| {
            let (x, y) = ((i % 12) * (w - 1) / 11, (i / 12) * (h - 1) / 11);
            (0..3).map(move |c| picture.rgb[(y * w + x) * 3 + c] * gain)
        })
        .collect()
}

/// `revision`'s pictures against its file.
fn check(revision: u32) {
    let file = format!("{}/tests/revision_{revision}.txt", env!("CARGO_MANIFEST_DIR"));
    let now: Vec<_> = pictures(revision).into_iter().map(|(name, p)| (name, samples(name, &p))).collect();
    if std::env::var("CHAIRPHOTO_REVISION_WRITE").is_ok_and(|v| v == revision.to_string()) {
        let mut out = String::new();
        for (name, values) in &now {
            write!(out, "{name}").unwrap();
            values.iter().for_each(|v| write!(out, " {v:.5}").unwrap());
            out.push('\n');
        }
        std::fs::write(&file, out).unwrap();
    }
    let kept = std::fs::read_to_string(&file).unwrap();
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
    assert!(changed.is_empty(), "versions saved with revision {revision} would look different: {changed:?}");
}

#[test]
fn revision_10_draws_what_it_drew() {
    assert_eq!(OLDEST, 10, "revision 10 was the first that new edits used: it stays drawable");
    check(10);
}

#[test]
fn revision_11_draws_what_it_drew() {
    assert_eq!(REVISION, PINNED, "a new revision: pin it in a file of its own, and keep testing the older ones through the code that still draws them");
    check(11);
}

/// What 11 puts right is there to be seen in its own picture and not in revision 10's: the
/// frame with a sensor's and a lens's faults differs between them, and the Bayer frames with
/// blown highlights; the others do not.
#[test]
fn revision_11_differs_only_where_it_has_something_to_do() {
    let (old, new) = (pictures(10), pictures(11));
    for ((name, a), (_, b)) in old.iter().zip(&new) {
        // The edges of what is blown, on Bayer frames (`highlights::rebuild`).
        if ["bayer.clipped", "bayer.readout"].contains(name) {
            assert!(a != b, "{name} has blown edges");
            continue;
        }
        assert!(a == b, "{name} has neither fault and should be drawn as before");
    }
    let lens = lens_shot();
    let before = develop(&lens, &Options { denoise: 0.0, revision: 10 }).unwrap();
    assert!(before != new.last().unwrap().1);
}

/// A revision this build does not draw is refused, not drawn by another.
#[test]
fn an_unknown_revision_is_refused() {
    let m = shot(BAYER, 0.7, 20_000.0, 1);
    for revision in [0, 9, REVISION + 1] {
        assert!(develop(&m, &Options { denoise: 1.0, revision }).unwrap_err().contains("revision"));
        assert!(develop_burst(&[m.clone(), m.clone()], Some(0), &Options { denoise: 1.0, revision }).is_err());
    }
}

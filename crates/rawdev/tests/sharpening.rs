//! **Saved versions never change**, their sharpening included: what method 1
//! (`chairphoto_core::develop_source::Sharpen::METHOD`) measures in a few small frames and makes
//! of them, kept in `sharpening_1.txt` as its own code wrote it. A mismatch means a version somebody
//! saved now looks different. Do not write the file again: give the new sharpening a new method
//! number and keep this one drawable.
//!
//! The rest is as in `revision.rs`, which holds the pictures before sharpening:
//! `CHAIRPHOTO_REVISION_WRITE=1` writes the file, for a new method's own.

use chairphoto_rawdev::sharpen::{run, Capture, Optics};
use chairphoto_rawdev::{develop_burst_measured, develop_measured, Cfa, Linear, Mosaic, Options};
use std::fmt::Write;

/// The engine revision whose pictures the file was written from. Sharpening is told apart by its
/// method, not by this: frames as small as these have nothing a later revision changes.
const PICTURES: u32 = 10;
/// Of the white level, or of the value itself where that is above white.
const TOLERANCE: f32 = 2e-4;
/// Two of the squares that sharpening works in, and a bit.
const SIDE: usize = 224;
const BAYER: Cfa = Cfa::Bayer([0, 1, 1, 2]);
const AMOUNTS: [f32; 2] = [1.0, 0.4];

/// A chequerboard behind a lens that blurs by about `soft` pixels, with thin lines at the bottom
/// and a corner beyond the sensor's ceiling. The sensor counts `electrons` at full scale: shot
/// noise, read noise, whole steps of a 14-bit converter, clipped at 1.
fn shot(soft: f32, electrons: f32, seed: u64) -> Mosaic {
    let mut state = seed;
    let mut uniform = || {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (state >> 40) as f32 / (1u64 << 24) as f32
    };
    let wb = [2.0, 1.0, 1.5];
    // -1 to 1 and back every 64 pixels, crossing 0 at every 32nd.
    let wave = |at: usize| {
        let near = ((at + 16) / 32) as f32 * 32.0;
        let side = if (at + 16) / 32 % 2 == 0 { 1.0 } else { -1.0 };
        side * ((at as f32 + 0.5 - near) / soft).clamp(-20.0, 20.0).tanh()
    };
    let data = (0..SIDE * SIDE)
        .map(|i| {
            let (x, y) = (i % SIDE, i / SIDE);
            let c = BAYER.at(x, y);
            let board = 0.3 + 0.2 * wave(x) * wave(y);
            let line = if (x + 2 * y) % 23 < 2 && y > 160 { 0.25 } else { 0.0 };
            let burnt = if x > 180 && y < 60 { 1.5 } else { 0.0 };
            let clean = (board * [0.9, 1.0, 0.8][c] + line + burnt) / wb[c];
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
        cfa: BAYER,
        wb,
        cam_to_srgb: [[1.6, -0.5, -0.1], [-0.2, 1.5, -0.3], [0.0, -0.4, 1.4]],
        iso: None,
        camera: "test".into(),
    }
}

/// Clean and noisy, sharp and soft, with the aperture known and not, noise the user kept, and a
/// merged burst of frames at different apertures.
fn pictures() -> Vec<(&'static str, Linear, Capture)> {
    let optics = |f_number| Some(Optics { f_number, pitch_um: 4.0 });
    let one = |name, m: Mosaic, denoise, optics| {
        let (picture, about) = develop_measured(&m, &Options { denoise, revision: PICTURES }, optics, &|| false).unwrap();
        (name, picture, about)
    };
    let frames: Vec<Mosaic> = (0..3).map(|i| shot(0.8, 2000.0, 50 + i)).collect();
    let burst = develop_burst_measured(frames, Some(0), &Options::of(PICTURES), &[optics(5.6), None, optics(16.0)], &|| false).unwrap();
    vec![
        one("clean", shot(0.8, 40_000.0, 1), 1.0, None),
        one("clean.soft", shot(1.3, 40_000.0, 2), 1.0, None),
        one("clean.f11", shot(0.8, 40_000.0, 1), 1.0, optics(11.0)),
        one("noisy", shot(0.8, 1500.0, 3), 1.0, None),
        one("noisy.f16.half", shot(0.8, 1500.0, 4), 0.5, optics(16.0)),
        ("burst", burst.picture, burst.capture),
    ]
}

/// The 13 numbers of a [`Capture`].
fn numbers(c: &Capture) -> Vec<f32> {
    std::iter::once(c.radius).chain(c.noise).chain(c.full.into_iter().flatten()).collect()
}

/// `picture` along four short runs: across an edge where two squares meet, down through the
/// picture's border, over thin lines, and into the burnt corner.
fn samples(picture: &Linear) -> Vec<f32> {
    let runs = [((186, 80), (1, 0)), ((40, 0), (1, 1)), ((97, 170), (1, 1)), ((174, 50), (1, 1))];
    let places = runs.into_iter().flat_map(|((x, y), (dx, dy))| (0..12).map(move |i| (x + i * dx, y + i * dy)));
    places.flat_map(|(x, y)| (0..3).map(move |c| picture.rgb[(y * SIDE + x) * 3 + c])).collect()
}

#[test]
fn method_1_sharpens_as_it_did() {
    let file = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/sharpening_1.txt");
    let mut now = Vec::new();
    for (name, picture, about) in pictures() {
        now.push((format!("{name}.capture"), numbers(&about)));
        for amount in AMOUNTS {
            let mut sharp = picture.clone();
            run(&mut sharp, &about, amount);
            now.push((format!("{name}.{amount}"), samples(&sharp)));
        }
    }
    if std::env::var("CHAIRPHOTO_REVISION_WRITE").is_ok_and(|v| v == "1") {
        let mut out = String::new();
        for (name, values) in &now {
            write!(out, "{name}").unwrap();
            let digits = if name.ends_with("capture") { |v: &f32| format!(" {v:.6e}") } else { |v: &f32| format!(" {v:.5}") };
            values.iter().for_each(|v| out.push_str(&digits(v)));
            out.push('\n');
        }
        std::fs::write(file, out).unwrap();
    }
    let kept = std::fs::read_to_string(file).unwrap();
    assert_eq!(kept.lines().count(), now.len());
    let mut changed = Vec::new();
    for (line, (name, values)) in kept.lines().zip(&now) {
        let mut words = line.split(' ');
        assert_eq!(words.next(), Some(name.as_str()));
        let kept: Vec<f32> = words.map(|w| w.parse().unwrap()).collect();
        assert_eq!(kept.len(), values.len(), "{name}");
        // The 13 numbers are far below 1: the noise counts by what it is at white, the sum of its
        // three, and the others by their own size.
        let noise: f32 = kept[1..4].iter().map(|v| v.abs()).sum();
        let least = |i: usize| match (name.ends_with("capture"), i) {
            (true, 1..=3) => noise,
            (true, _) => 0.01,
            (false, _) => 1.0,
        };
        let off = kept.iter().zip(values).enumerate().map(|(i, (a, b))| (a - b).abs() / a.abs().max(least(i))).fold(0.0, f32::max);
        println!("{name}: {off:.6}");
        // `off` alone would let a NaN pass: `max` skips it.
        if !values.iter().all(|v| v.is_finite()) || !(off <= TOLERANCE) {
            changed.push(format!("{name} by {off}"));
        }
    }
    assert!(changed.is_empty(), "saved versions would look different: {changed:?}");
}

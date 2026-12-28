//! **Saved versions never change.** What every kind of engine-1 and engine-2 record renders
//! to, pinned to the byte: the hashes below were made by running this very file on commit
//! 9e5d5fb's render code (32c3327, which only added an unused crate), before engine 3 existed.
//! A mismatch means a version somebody saved now looks different — fix the engine, do not
//! update the hash.
//!
//! The synthetic half always runs. The other half renders real RAW files
//! (`CHAIRPHOTO_RAW_CORPUS`, a folder) against a manifest made the same way on the parent
//! (`CHAIRPHOTO_GOLDEN_MANIFEST`); with `CHAIRPHOTO_GOLDEN_WRITE=1` it writes that manifest.
//! Make and check it with `OMP_NUM_THREADS=1`: LibRaw's own X-Trans demosaic, run on several
//! threads, reads rows a neighbouring tile is writing, and no two decodes are quite the same.
#![cfg(all(feature = "raw", feature = "edit"))]

use chairphoto_core::develop::working_image_from;
use chairphoto_core::plugins::edit::{
    clip_overlay_png, encode_jpeg, render_image, render_image_opts, render_proxy, RenderOpts, RenderSource, SourceToken,
    WorkingImage,
};
use chairphoto_core::raw::LinearDecode;
use image::{DynamicImage, RgbImage};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// Looks both engines share, without an engine field: one record per stage of the pipeline.
const LOOKS: &[&str] = &[
    r#""tone":{}"#,
    r#""tone":{"ev":0.7,"contrast":0.3,"highlights":-0.6,"shadows":0.4,"whites":0.2,"blacks":-0.3,"vibrance":0.3,"saturation":0.2,"wb":{"temp":0.3,"tint":-0.2}}"#,
    r#""tone":{"ev":-1.5,"saturation":-1}"#,
    r#""zones":[0.5,-0.4,0.3,0,0.2,-0.3,0.4,-1],"fade":0.2,"vignette":-0.5"#,
    r#""bw":{"enabled":true,"r":0.5,"g":0.3,"b":0.2},"grain":{"amount":0.4,"size":1.5,"seed":7}"#,
    r#""crop":{"x":0.1,"y":0.05,"w":0.8,"h":0.7,"aspect":"4:5"},"straighten":2.5,"tone":{"ev":0.2}"#,
    r#""perspective":{"tl":[0.1,0.12],"tr":[0.9,0.05],"br":[0.95,0.9],"bl":[0.05,0.97]},"tone":{"contrast":-0.2}"#,
];

/// What only engine-2 records say.
const LINEAR: &[&str] = &[
    r#""engine":2"#,
    r#""engine":2,"display":"soft""#,
    r#""engine":2,"display":"camera","cameraEv":-0.4"#,
    r#""engine":2,"display":"camera.2","cameraEv":0.35,"lens":{"builtin":true}"#,
];

/// Engine 2's own white balance, which the shared looks do not reach.
const KELVIN: &str = r#"{"engine":2,"display":"camera.2","tone":{"ev":0.3,"wb":{"mode":"kelvin","kelvin":3900,"tint":12}}}"#;

/// A cheap repeatable texture: smooth ramps, hard edges and noise from a small LCG, so every
/// curve is walked over its whole range and geometry has edges to resample.
fn sample(x: u32, y: u32, c: u32, seed: &mut u32) -> f32 {
    *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    let noise = (*seed >> 16) as f32 / 65535.0;
    let ramp = (x * (c + 1) + y * (3 - c)) as f32 / (223.0 * 3.0 + 149.0 * 3.0);
    let edge = if (x / 16 + y / 16) % 2 == 0 { 0.12 } else { 0.0 };
    (ramp + edge + noise * 0.05).min(1.0)
}

fn preview() -> DynamicImage {
    let mut seed = 1;
    DynamicImage::ImageRgb8(RgbImage::from_fn(224, 150, |x, y| {
        image::Rgb([0, 1, 2].map(|c| (sample(x, y, c, &mut seed) * 255.0) as u8))
    }))
}

fn working() -> Arc<WorkingImage> {
    let mut seed = 9;
    let (width, height) = (224u32, 150u32);
    let mut rgb16 = Vec::with_capacity((width * height * 3) as usize);
    for y in 0..height {
        for x in 0..width {
            for c in 0..3 {
                rgb16.push((sample(x, y, c, &mut seed).powi(2) * 65535.0) as u16);
            }
        }
    }
    let radial = |values: [f32; 3]| chairphoto_core::lens::Radial { knots: vec![0.0, 0.5, 1.0], values: values.to_vec() };
    Arc::new(working_image_from(LinearDecode {
        width,
        height,
        frames: chairphoto_core::framing::Frames::whole(width, height),
        rgb16,
        orientation: image::metadata::Orientation::Rotate90,
        cam_mul: [2.1, 1.0, 1.6, 1.0],
        pre_mul: [2.3, 1.0, 1.4, 1.0],
        rgb_cam: [[1.6, -0.5, -0.1], [-0.2, 1.5, -0.3], [0.0, -0.4, 1.4]],
        wbct: vec![[2800.0, 1.5, 1.0, 2.6], [5200.0, 2.2, 1.0, 1.6], [7500.0, 2.6, 1.0, 1.3]],
        lens: Some(chairphoto_core::lens::LensCorrection {
            source: "test".into(),
            vignetting: Some(radial([1.0, 1.1, 1.5])),
            distortion: Some(radial([1.0, 0.99, 0.96])),
            chromatic: Some([radial([1.0, 1.0005, 1.001]), radial([1.0, 0.9995, 0.999])]),
        }),
    }))
}

fn hash(parts: &[&[u8]]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p);
    }
    h.finalize()[..8].iter().map(|b| format!("{b:02x}")).collect()
}

fn hash_image(img: &DynamicImage) -> String {
    let rgb = img.to_rgb8();
    hash(&[&rgb.width().to_le_bytes(), &rgb.height().to_le_bytes(), rgb.as_raw()])
}

/// Every engine-2 render of `image`: name → hash. `edge` is the screen-sized tier.
fn engine2_hashes(image: &Arc<WorkingImage>, generation: u64, edge: u32, full: bool) -> Vec<(String, String)> {
    let token = SourceToken::Working { photo_id: 1, generation };
    let src = || RenderSource::Working { token: token.clone(), image: image.clone() };
    let mut out = Vec::new();
    let mut records: Vec<(String, String)> = Vec::new();
    for (i, l) in LINEAR.iter().enumerate() {
        for (j, look) in LOOKS.iter().enumerate() {
            records.push((format!("e2.{i}.{j}"), format!("{{{l},{look}}}")));
        }
    }
    records.push(("e2.kelvin".into(), KELVIN.into()));
    for (name, json) in &records {
        out.push((format!("{name}.fit"), hash_image(&render_proxy(src(), json, edge, RenderOpts::default()).unwrap())));
        if full {
            out.push((format!("{name}.full"), hash_image(&render_image_opts(src(), json, 0, RenderOpts::default()).unwrap())));
        }
    }
    let (_, json) = &records[records.len() - 2];
    out.push(("e2.base".into(), hash_image(&render_proxy(src(), json, edge, RenderOpts { skip_look: true }).unwrap())));
    out.push(("e2.clip".into(), hash(&[&clip_overlay_png(token.clone(), image.clone(), json, edge).unwrap()])));
    out
}

/// Every engine-1 render of an 8-bit source, at `edge` and at full size.
fn engine1_hashes(source: &DynamicImage, edge: u32) -> Vec<(String, String)> {
    let jpeg = encode_jpeg(source, 92).unwrap();
    let mut out = Vec::new();
    for (j, look) in LOOKS.iter().enumerate() {
        let json = format!("{{{look}}}");
        out.push((format!("e1.{j}.fit"), hash_image(&render_proxy(RenderSource::PreviewJpeg(&jpeg), &json, edge, RenderOpts::default()).unwrap())));
        out.push((format!("e1.{j}.full"), hash_image(&render_image(source.clone(), &json, 0).unwrap())));
    }
    out
}

fn compare(label: &str, got: &[(String, String)], want: &[(String, String)]) {
    let bad: Vec<String> = got
        .iter()
        .filter(|(n, h)| want.iter().find(|(m, _)| m == n).map(|(_, w)| w) != Some(h))
        .map(|(n, h)| format!("{n} {h}"))
        .collect();
    assert_eq!(got.len(), want.len(), "{label}: a different number of renders");
    assert!(bad.is_empty(), "{label}: saved versions render differently:\n{}", bad.join("\n"));
}

#[test]
fn engine_1_and_2_records_render_as_they_always_did() {
    let mut got = engine1_hashes(&preview(), 96);
    got.extend(engine2_hashes(&working(), 1, 96, true));
    if std::env::var_os("CHAIRPHOTO_GOLDEN_WRITE").is_some() {
        for (n, h) in &got {
            println!("GOLDEN {n} {h}");
        }
        return;
    }
    let want: Vec<(String, String)> = include_str!("fixtures/engine_golden.txt")
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(n, h)| (n.to_string(), h.to_string()))
        .collect();
    compare("synthetic", &got, &want);
}

/// Real files: LibRaw's decode, the working image, its renders, and engine 1's export source.
/// Against a manifest written before engine 1's export was cut to the camera's own rectangle
/// (`chairphoto_core::framing`), `e1.export` alone differs, on cameras with a masked border.
/// LibRaw's threaded X-Trans decode varies from run to run: compare those under `OMP_NUM_THREADS=1`.
#[test]
fn real_raw_files_render_as_they_always_did() {
    let (Ok(dir), Ok(manifest)) = (std::env::var("CHAIRPHOTO_RAW_CORPUS"), std::env::var("CHAIRPHOTO_GOLDEN_MANIFEST")) else {
        println!("SKIPPED: real_raw_files_render_as_they_always_did — set CHAIRPHOTO_RAW_CORPUS and CHAIRPHOTO_GOLDEN_MANIFEST");
        return;
    };
    let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).collect();
    files.sort();
    let mut got: Vec<(String, String)> = Vec::new();
    for (i, path) in files.iter().enumerate() {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let abort = std::sync::atomic::AtomicBool::new(false);
        let decoded = match chairphoto_core::raw::decode_linear(path, &abort) {
            Ok(d) => d,
            Err(e) => {
                got.push((name, hash(&[e.as_bytes()])));
                continue;
            }
        };
        // The frame these records are drawn on; the decode keeps more where the camera's lies elsewhere.
        let v1 = decoded.frames.v1.copy_rgb(&decoded.rgb16, decoded.width);
        let bytes: Vec<u8> = v1.iter().flat_map(|v| v.to_le_bytes()).collect();
        got.push((format!("{name}/decode"), hash(&[&bytes])));
        drop((v1, bytes));
        let image = Arc::new(working_image_from(decoded));
        got.extend(engine2_hashes(&image, 100 + i as u64, 900, false).into_iter().map(|(n, h)| (format!("{name}/{n}"), h)));
        drop(image);
        let export = chairphoto_core::raw::decode_to_image(path).unwrap();
        got.push((format!("{name}/e1.export"), hash_image(&render_image(export, &format!("{{{}}}", LOOKS[1]), 0).unwrap())));
        println!("{name}: done");
    }
    if std::env::var_os("CHAIRPHOTO_GOLDEN_WRITE").is_some() {
        let text: String = got.iter().map(|(n, h)| format!("{n} {h}\n")).collect();
        std::fs::write(manifest, text).unwrap();
        return;
    }
    let want: Vec<(String, String)> = std::fs::read_to_string(manifest)
        .unwrap()
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(n, h)| (n.to_string(), h.to_string()))
        .collect();
    compare("corpus", &got, &want);
}

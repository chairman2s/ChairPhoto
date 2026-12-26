//! `burst_score OUTDIR REF FRAME.cpm...`: the reference developed alone and the burst developed,
//! as OUTDIR/single.cpl, merged.cpl (without the correction in full colour) and full.cpl.

use chairphoto_rawdev::{badpix, black, burst::{merge_with, Lab, Tuning}, demosaic, denoise, develop, develop_burst, dump, highlights, noise::NoiseModel, Linear, Options};
use std::fs::File;
use std::io::{BufReader, BufWriter};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [dir, reference, inputs @ ..] = a.as_slice() else {
        return Err("usage: burst_score OUTDIR REF FRAME.cpm...".into());
    };
    let reference: usize = reference.parse()?;
    let mut frames = Vec::new();
    for f in inputs {
        frames.push(dump::read_mosaic(&mut BufReader::new(File::open(f)?))?);
    }
    let save = |name: &str, l: &Linear| dump::write_linear(&mut BufWriter::new(File::create(format!("{dir}/{name}.cpl"))?), l);
    let o = Options::default();
    save("single", &develop(&frames[reference], &o)?)?;
    // TUNE=key=value,...: other settings of the merge; then all is done here, step by step.
    let tune = std::env::var("TUNE");
    if tune.is_err() {
        let (full, report) = develop_burst(&frames, Some(reference), &o)?;
        save("full", &full)?;
        println!("light: {}\n{:?}", report.light, report.frames);
    }
    frames.iter_mut().for_each(|f| {
        badpix::repair(f);
    });
    black::settle(&mut frames);
    let mut t = Tuning::default();
    for (k, v) in tune.clone().unwrap_or_default().split(',').filter_map(|s| s.split_once('=')) {
        t.set(k, v.parse()?);
    }
    let b = merge_with(&frames, Some(reference), &t, &mut Lab::default())?;
    if tune.is_ok() {
        println!("light: {}\n{:?}", b.merged.report.light, b.merged.report.frames);
    }
    let model = NoiseModel::measure(&frames[reference]);
    let mut m = b.merged.mosaic.clone();
    highlights::rebuild(&mut m);
    // MIX: the way from the variance (0) to the grain (1) for this one, to compare them.
    let by: f32 = std::env::var("MIX").ok().and_then(|v| v.parse().ok()).unwrap_or(1.0);
    let map: Vec<f32> = b.merged.variance.iter().zip(&b.merged.grain).map(|(v, g)| v + by * (g - v)).collect();
    // MAP=FILE: the merged mosaic, its noise and the reference, as float32 one after the other.
    if let Ok(f) = std::env::var("MAP") {
        let all = [&m.data, &map, &frames[reference].data].map(|v| v.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>());
        std::fs::write(f, all.concat())?;
        println!("{model:?}");
    }
    let m = denoise::run(&m, &denoise::Noise { model, map: Some(&map) }, o.denoise);
    let p = demosaic::interpolate(&m);
    save("merged", &p.to_linear(&m.cam_to_srgb))?;
    if tune.is_ok() {
        save("full", &b.full_colour_with(&p, &t)?.planes.to_linear(&m.cam_to_srgb))?;
    }
    Ok(())
}

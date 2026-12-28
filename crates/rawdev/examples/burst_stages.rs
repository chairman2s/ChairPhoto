//! `burst_stages PREFIX IN.cpm...`: the burst engine stopped after each stage, to find where a
//! fault comes from. Writes PREFIX-single, -merged, -clean, -full and -both .cpl.

use chairphoto_rawdev::{badpix, burst::{self, Burst, Tuning}, demosaic, denoise, dump, highlights, noise::NoiseModel, Linear, Mosaic};
use std::fs::File;
use std::io::{BufReader, BufWriter};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [prefix, inputs @ ..] = a.as_slice() else {
        return Err("usage: burst_stages PREFIX IN.cpm...".into());
    };
    let mut frames = Vec::new();
    for f in inputs {
        let mut m = dump::read_mosaic(&mut BufReader::new(File::open(f)?))?;
        badpix::repair(&mut m);
        // Counts to take off as black, one for all or one per frame: a crop is too small to read
        // them from.
        let black: Vec<f32> = std::env::var("BLACK").unwrap_or_default().split(',').filter_map(|v| v.parse().ok()).collect();
        let black = black.get(frames.len()).or(black.first()).copied().unwrap_or(0.0) / 15360.0;
        m.data.iter_mut().for_each(|v| *v -= black);
        frames.push(m);
    }
    let save = |name: &str, l: Linear| -> Result<(), Box<dyn std::error::Error>> {
        Ok(dump::write_linear(&mut BufWriter::new(File::create(format!("{prefix}-{name}.cpl"))?), &l)?)
    };
    let reference = std::env::var("REF").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let k = frames[reference].cam_to_srgb;
    let model = NoiseModel::measure(&frames[reference]);
    println!("{model:?}");
    let clean = |m: &Mosaic, map: Option<&[f32]>| {
        let mut m = m.clone();
        highlights::rebuild(&mut m);
        demosaic::interpolate(&denoise::run(&m, &denoise::Noise { model, map }, 1.0))
    };
    save("single", clean(&frames[reference], None).to_linear(&k))?;
    let b = Burst::new(&frames, Some(reference))?;
    println!("{:?}", b.merged.report);
    let plain = demosaic::interpolate(&b.merged.mosaic);
    save("merged", plain.to_linear(&k))?;
    save("full", b.full_colour(&plain)?.planes.to_linear(&k))?;
    let c = clean(&b.merged.mosaic, Some(&b.merged.grain));
    save("clean", c.to_linear(&k))?;
    save("both", b.full_colour(&c)?.planes.to_linear(&k))?;
    // MAP=k,...: the variance map times k, to see whether the denoiser is told the right amount.
    // It is then the way from the variance (0) to the grain (1).
    for k_map in std::env::var("MAP").unwrap_or_default().split(',').filter(|s| !s.is_empty()) {
        let by: f32 = k_map.parse()?;
        let map: Vec<f32> = b.merged.variance.iter().zip(&b.merged.grain).map(|(v, g)| v + by * (g - v)).collect();
        save(&format!("m{k_map}"), b.full_colour(&clean(&b.merged.mosaic, Some(&map)))?.planes.to_linear(&k))?;
    }
    let mut lab = burst::Lab::default();
    // Variants: LAB="name:key=value,...;...", as in burst_lab.
    for e in std::env::var("LAB").unwrap_or_default().split(';').filter(|s| !s.is_empty()) {
        let (name, settings) = e.split_once(':').ok_or("LAB: name:key=value,...")?;
        let mut t = Tuning::default();
        for (k, v) in settings.split(',').filter_map(|s| s.split_once('=')) {
            t.set(k, v.parse()?);
        }
        // STEP=full: only the last step changes, on the merge above.
        if std::env::var("STEP").is_ok() {
            save(&format!("y{name}"), b.full_colour_with(&c, &t)?.planes.to_linear(&k))?;
            continue;
        }
        // A setting of the merge itself needs a merge of its own.
        let b = burst::merge_with(&frames, Some(reference), &t, &mut lab)?;
        println!("{name}: {:?}", b.merged.report);
        let c = clean(&b.merged.mosaic, Some(&b.merged.grain));
        save(&format!("x{name}"), c.to_linear(&k))?;
        save(&format!("y{name}"), b.full_colour_with(&c, &t)?.planes.to_linear(&k))?;
        lab.gains.clear();
    }
    let v = Mosaic { data: b.merged.grain.clone(), ..b.merged.mosaic.clone() };
    dump::write_mosaic(&mut BufWriter::new(File::create(format!("{prefix}-variance.cpm"))?), &v)?;
    dump::write_mosaic(&mut BufWriter::new(File::create(format!("{prefix}-mosaic.cpm"))?), &b.merged.mosaic)?;
    Ok(())
}

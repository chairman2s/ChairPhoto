//! `denoise IN.cpm OUT.cpm [strength [ESTIMATE.cpm]]`: the noise model and the denoised mosaic of one dump.
use chairphoto_rawdev::{denoise, dump, noise::NoiseModel};
use std::{fs::File, io::BufReader, io::BufWriter, time::Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().collect();
    let [_, from, to, rest @ ..] = &a[..] else { return Err("denoise IN.cpm OUT.cpm [strength]".into()) };
    let m = dump::read_mosaic(&mut BufReader::new(File::open(from)?))?;
    let t = Instant::now();
    let model = NoiseModel::measure(&m);
    let measured = t.elapsed();
    let strength = rest.first().map_or(Ok(1.0), |s| s.parse())?;
    let first = match rest.get(1) {
        Some(f) => Some(dump::read_mosaic(&mut BufReader::new(File::open(f)?))?.data),
        None => None,
    };
    let out = denoise::run_with(&m, &denoise::Noise::frame(model), strength, first.as_deref());
    println!("{model:?} measured in {measured:.2?}, denoised in {:.2?}", t.elapsed() - measured);
    dump::write_mosaic(&mut BufWriter::new(File::create(to)?), &out)?;
    Ok(())
}

//! `denoise IN.cpm OUT.cpm [STRENGTH [ESTIMATE.cpm | WEIGHTS.bin]]`: the noise model and the
//! denoised mosaic of one dump. With `PATCHES` set, without the built-in network.
use chairphoto_rawdev::{denoise, dump, noise::NoiseModel};
use std::{fs::File, io::BufReader, io::BufWriter, time::Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().collect();
    let [_, from, to, rest @ ..] = &a[..] else {
        return Err("denoise IN.cpm OUT.cpm [STRENGTH [ESTIMATE.cpm | WEIGHTS.bin]]".into());
    };
    let m = dump::read_mosaic(&mut BufReader::new(File::open(from)?))?;
    let strength = rest.first().map_or(Ok(1.0), |s| s.parse())?;
    let help = rest.get(1).map(std::fs::read).transpose()?;
    let small = help.as_deref().filter(|b| b.starts_with(b"CPN1")).map(denoise::small::Small::read).transpose()?;
    let given = match (&help, &small) {
        (Some(b), None) => Some(dump::read_mosaic(&mut b.as_slice())?.data),
        _ => None,
    };
    let guess = match (&small, &given) {
        (Some(n), _) => denoise::Guess::Small(n),
        (_, Some(e)) => denoise::Guess::Given(e),
        _ if rest.get(1).is_some() => return Err("neither a mosaic nor weights".into()),
        _ if std::env::var_os("PATCHES").is_some() => denoise::Guess::Patches,
        _ => denoise::Guess::BuiltIn,
    };
    let t = Instant::now();
    let model = NoiseModel::measure(&m);
    let measured = t.elapsed();
    let out = denoise::run_with(&m, &denoise::Noise::frame(model), strength, guess);
    println!("{model:?} measured in {measured:.2?}, denoised in {:.2?}", t.elapsed() - measured);
    dump::write_mosaic(&mut BufWriter::new(File::create(to)?), &out)?;
    Ok(())
}

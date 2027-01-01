//! `rawdev IN.cpm OUT.cpl [denoise] [sharpen] [f-number pitch]`: run the engine on one dumped frame, for scoring.
//! Prints the engine's own seconds (reading and writing excluded); with a `sharpen` amount above
//! 0 also the sharpening's share of them and the radius it measured, with the help of the
//! f-number and the pixel pitch in micrometres where given.
//! `RAWDEV_REVISION=10` in the environment draws that revision in place of the newest.

use chairphoto_rawdev::{develop, develop_measured, dump, sharpen, Options};
use std::fs::File;
use std::io::{BufReader, BufWriter};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [input, output, rest @ ..] = a.as_slice() else {
        return Err("usage: rawdev IN.cpm OUT.cpl [denoise] [sharpen] [f-number pitch]".into());
    };
    let mut options = Options::default();
    if let Ok(r) = std::env::var("RAWDEV_REVISION") {
        options.revision = r.parse()?;
    }
    if let Some(d) = rest.first() {
        options.denoise = d.parse()?;
    }
    let frame = dump::read_mosaic(&mut BufReader::new(File::open(input)?))?;
    let t = std::time::Instant::now();
    let amount: f32 = rest.get(1).map_or(Ok(0.0), |v| v.parse())?;
    let out = if amount > 0.0 {
        let optics = match rest.get(2..4) {
            Some([f, pitch]) => Some(sharpen::Optics { f_number: f.parse()?, pitch_um: pitch.parse()? }),
            _ => None,
        };
        let (mut out, about) = develop_measured(&frame, &options, optics, &|| false)?;
        let s = std::time::Instant::now();
        sharpen::run(&mut out, &about, amount);
        println!("{:.3} {:.3} {:.3}", t.elapsed().as_secs_f64(), s.elapsed().as_secs_f64(), about.radius);
        out
    } else {
        let out = develop(&frame, &options)?;
        println!("{:.3}", t.elapsed().as_secs_f64());
        out
    };
    dump::write_linear(&mut BufWriter::new(File::create(output)?), &out)?;
    Ok(())
}

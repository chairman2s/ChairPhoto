//! `develop_burst OUT.cpl DENOISE IN.cpm...`: run the whole engine on dumped frames of one
//! burst, for scoring. The first frame sets the framing. Prints the engine's own seconds and
//! what it did with each frame.

use chairphoto_rawdev::{develop_burst, dump, Options};
use std::fs::File;
use std::io::{BufReader, BufWriter};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [output, denoise, inputs @ ..] = a.as_slice() else {
        return Err("usage: develop_burst OUT.cpl DENOISE IN.cpm...".into());
    };
    let mut frames = Vec::new();
    for f in inputs {
        frames.push(dump::read_mosaic(&mut BufReader::new(File::open(f)?))?);
    }
    let t = std::time::Instant::now();
    let (picture, report) = develop_burst(&frames, Some(0), &Options { denoise: denoise.parse()?, ..Default::default() })?;
    println!("{:.3}\n{report:?}", t.elapsed().as_secs_f64());
    dump::write_linear(&mut BufWriter::new(File::create(output)?), &picture)?;
    Ok(())
}

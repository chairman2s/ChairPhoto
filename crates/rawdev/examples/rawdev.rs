//! `rawdev IN.cpm OUT.cpl [denoise]`: run the engine on one dumped frame, for scoring.
//! Prints the engine's own seconds (reading and writing excluded).

use chairphoto_rawdev::{develop, dump, Options};
use std::fs::File;
use std::io::{BufReader, BufWriter};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [input, output, rest @ ..] = a.as_slice() else {
        return Err("usage: rawdev IN.cpm OUT.cpl [denoise]".into());
    };
    let mut options = Options::default();
    if let Some(d) = rest.first() {
        options.denoise = d.parse()?;
    }
    let frame = dump::read_mosaic(&mut BufReader::new(File::open(input)?))?;
    let t = std::time::Instant::now();
    let out = develop(&frame, &options)?;
    println!("{:.3}", t.elapsed().as_secs_f64());
    dump::write_linear(&mut BufWriter::new(File::create(output)?), &out)?;
    Ok(())
}

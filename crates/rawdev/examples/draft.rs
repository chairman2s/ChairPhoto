//! `draft IN.cpm OUT.cpl [scale] [denoise] [runs]`: the first-look picture of one dumped frame.
//! Prints the engine's seconds for each run (reading and writing excluded).

use chairphoto_rawdev::{draft, dump};
use std::fs::File;
use std::io::{BufReader, BufWriter};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [input, output, rest @ ..] = a.as_slice() else {
        return Err("usage: draft IN.cpm OUT.cpl [scale] [denoise] [runs]".into());
    };
    let frame = dump::read_mosaic(&mut BufReader::new(File::open(input)?))?;
    let scale = match rest.first() {
        Some(s) => s.parse()?,
        None => draft::scale_for(frame.width, frame.height, 1600),
    };
    let denoise: f32 = rest.get(1).map_or(Ok(1.0), |v| v.parse())?;
    let runs: usize = rest.get(2).map_or(Ok(1), |v| v.parse())?;
    let mut out = None;
    for _ in 0..runs.max(1) {
        let t = std::time::Instant::now();
        out = Some(draft::develop(&frame, scale, denoise)?);
        print!("{:.3} ", t.elapsed().as_secs_f64());
    }
    println!();
    dump::write_linear(&mut BufWriter::new(File::create(output)?), &out.unwrap())?;
    Ok(())
}

//! `gpu [--any] [--ev STOPS] [--save OUT.cpl] [IN.cpm]...`: develop dumped frames on the processor and on the
//! graphics card; print the times and how far apart the pictures are. `--any` also takes a
//! program that plays a card, which shows whether the picture is right and nothing about speed.

use chairphoto_rawdev::gpu::{apart, Gpu, Pick};
use chairphoto_rawdev::{develop_measured, develop_measured_on, dump, sharpen, Options};
use std::fs::File;
use std::io::BufReader;
use std::time::Instant;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (mut pick, mut files, mut ev) = (Pick::Card, Vec::new(), 0.0);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--any" => pick = Pick::Any,
            "--ev" => ev = args.next().ok_or("--ev STOPS")?.parse()?,
            _ => files.push(a),
        }
    }
    let gpu = Gpu::open(pick)?;
    println!("{}", gpu.name());
    for file in files {
        let frame = dump::read_mosaic(&mut BufReader::new(File::open(&file)?))?;
        let options = Options::default();
        let t = Instant::now();
        let (mut there, about, on_card) = develop_measured_on(&gpu, &frame, &options, None, &|| false)?;
        let card = t.elapsed();
        sharpen::run(&mut there, &about, 1.0);
        println!("{file}: {}x{}, on the card: {on_card} {:?}", frame.width, frame.height, gpu.fault());
        for (stage, took) in gpu.laps() {
            println!("  {stage:12} {:8.1} ms", took.as_secs_f64() * 1e3);
        }
        let t = Instant::now();
        let (mut here, about) = develop_measured(&frame, &options, None, &|| false)?;
        println!("  whole: card {:.3} s, processor {:.3} s", card.as_secs_f64(), t.elapsed().as_secs_f64());
        sharpen::run(&mut here, &about, 1.0);
        println!("  {:?}", apart(&here, &there, frame.wb, ev));
    }
    Ok(())
}

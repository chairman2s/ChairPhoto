//! `lens IN.cpm`: what revision 11 reads off one dumped frame at the place in the develop
//! where it reads it: the difference between the two greens, and, after the noise reduction,
//! where red and blue lie against green (pixels at half the way and at 0.9 of the way to the
//! corner; negative = drawn larger than green).

use chairphoto_rawdev::{badpix, black, denoise, dump, fringe, green, highlights, noise};
use std::fs::File;
use std::io::BufReader;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let input = std::env::args().nth(1).ok_or("usage: lens IN.cpm")?;
    let mut frame = dump::read_mosaic(&mut BufReader::new(File::open(input)?))?;
    badpix::repair(&mut frame);
    print!("greens {:+.2} %", 100.0 * green::even(&mut frame));
    black::settle(std::slice::from_mut(&mut frame));
    let model = noise::NoiseModel::measure(&frame);
    highlights::rebuild(&mut frame);
    let frame = denoise::run_unless(&frame, &denoise::Noise::frame(model), 1.0, Default::default(), &|| false).ok_or("stopped")?;
    let t = std::time::Instant::now();
    let laws = fringe::measure(&frame);
    let took = t.elapsed().as_secs_f64();
    for (name, law) in ["red", "blue"].iter().zip(laws) {
        match law {
            Some(l) => print!("; {name} {:+.2} {:+.2} px", l.at(0.5), l.at(0.9)),
            None => print!("; {name} not clear"),
        }
    }
    print!("; noise at a tenth of white {:.4}; measured in {took:.3} s; before thresholds:", (model.gain[1] * 0.1 + model.read[1]).max(0.0).sqrt());
    for found in fringe::study(&frame) {
        match found {
            Some((l, spread, n)) => print!(" {:+.2} {:+.2} spread {spread:.2} n {n}", l.at(0.5), l.at(0.9)),
            None => print!(" too few tiles"),
        }
    }
    println!();
    Ok(())
}

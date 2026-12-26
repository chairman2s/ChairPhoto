//! `black IN.cpm...`: what is left of the black level in each frame, in 14-bit counts.

use chairphoto_rawdev::{badpix, black, dump};
use std::{fs::File, io::BufReader};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    for f in std::env::args().skip(1) {
        let mut m = dump::read_mosaic(&mut BufReader::new(File::open(&f)?))?;
        badpix::repair(&mut m);
        let t = std::time::Instant::now();
        println!("{f}: {:+.2} counts, {:.3} s", black::offset(&m) * 15360.0, t.elapsed().as_secs_f32());
    }
    Ok(())
}

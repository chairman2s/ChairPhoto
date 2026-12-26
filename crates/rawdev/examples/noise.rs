//! `noise IN.cpm...`: the noise measured in each dump, and one model for all of them together.
use chairphoto_rawdev::{dump, noise};
use std::{fs::File, io::BufReader};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut all = Vec::new();
    for f in std::env::args().skip(1) {
        let s = noise::Samples::of(&dump::read_mosaic(&mut BufReader::new(File::open(&f)?))?);
        println!("{f} {:?}", noise::fit(std::slice::from_ref(&s)));
        all.push(s);
    }
    if all.len() > 1 {
        println!("together {:?}", noise::fit(&all));
    }
    Ok(())
}

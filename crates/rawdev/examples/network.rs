//! `network WEIGHTS.bin IN.cpm OUT.cpm`: a network's own estimate of the clean mosaic.
use chairphoto_rawdev::{denoise::{network, utnet::UtNet}, dump};
use std::{fs::File, io::BufReader, io::BufWriter, time::Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().collect();
    let [_, weights, from, to] = &a[..] else { return Err("network WEIGHTS.bin IN.cpm OUT.cpm".into()) };
    let net = UtNet::read(&std::fs::read(weights)?)?;
    let mut m = dump::read_mosaic(&mut BufReader::new(File::open(from)?))?;
    let t = Instant::now();
    m.data = network::estimate(&m, &net, &|| false)?;
    println!("{:.2?}", t.elapsed());
    Ok(dump::write_mosaic(&mut BufWriter::new(File::create(to)?), &m)?)
}

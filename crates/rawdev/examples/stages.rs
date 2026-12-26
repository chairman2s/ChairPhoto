//! One stage on its own, for the scoring tools: `stages bad IN.cpm` prints the photosites
//! it calls defective; `stages hi IN.cpm OUT.cpm` rebuilds the highlights;
//! `stages rgb IN.cpm OUT.cpl` interpolates and writes balanced camera RGB;
//! `stages time IN.cpm` only times that.
use chairphoto_rawdev::{badpix, demosaic, dump, highlights};

/// Processor seconds this process has used (Linux; 0 elsewhere).
fn cpu() -> f64 {
    let s = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let f: Vec<&str> = s.rsplit(')').next().unwrap_or("").split_whitespace().collect();
    let tick = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
    (tick(11) + tick(12)) / 100.0
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let open = |p: &str| -> std::io::Result<_> { dump::read_mosaic(&mut std::io::BufReader::new(std::fs::File::open(p)?)) };
    match a.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["bad", p] => {
            let m = open(p)?;
            let t = std::time::Instant::now();
            let bad = badpix::find(&m);
            eprintln!("{} found in {:.3} s", bad.len(), t.elapsed().as_secs_f64());
            for i in bad {
                println!("{i}");
            }
        }
        ["hi", p, o] => {
            let mut m = open(p)?;
            let t = std::time::Instant::now();
            let n = highlights::rebuild(&mut m);
            eprintln!("{n} clipped, {:.3} s", t.elapsed().as_secs_f64());
            dump::write_mosaic(&mut std::io::BufWriter::new(std::fs::File::create(o)?), &m)?;
        }
        ["rgb", p, o] => {
            let m = open(p)?;
            let t = std::time::Instant::now();
            let rgb = demosaic::interpolate(&m);
            eprintln!("{:.3} s", t.elapsed().as_secs_f64());
            let same = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
            dump::write_linear(&mut std::io::BufWriter::new(std::fs::File::create(o)?), &rgb.to_linear(&same))?;
        }
        ["time", p] => {
            let m = open(p)?;
            for _ in 0..3 {
                let (t, c) = (std::time::Instant::now(), cpu());
                let rgb = demosaic::interpolate(&m);
                eprint!("wall {:.3} cpu {:.3}  ", t.elapsed().as_secs_f64(), cpu() - c);
                std::hint::black_box(rgb);
            }
            eprintln!();
        }
        _ => return Err("usage: stages bad IN.cpm | stages hi IN.cpm OUT.cpm | stages rgb IN.cpm OUT.cpl | stages time IN.cpm".into()),
    }
    Ok(())
}

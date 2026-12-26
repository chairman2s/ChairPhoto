//! `burst OUT.cpm [--rgb OUT.cpl] [--variance OUT.cpm] [--ref N] IN.cpm...`: merge dumped frames, for scoring.
//! The variance of OUT.cpl goes to OUT.cpl.variance.
//! Prints seconds and peak memory of the merge (reading and writing excluded).

use chairphoto_rawdev::{burst, demosaic::Planes, dump, Mosaic};
use std::fs::File;
use std::io::{BufReader, BufWriter};

fn status(key: &str) -> String {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    s.lines().find_map(|l| l.strip_prefix(key)).unwrap_or("?").trim().to_string()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut a: Vec<String> = std::env::args().skip(1).collect();
    let mut option = |name: &str| {
        a.iter().position(|s| s == name).map(|i| {
            a.remove(i);
            a.remove(i)
        })
    };
    let (rgb, variance, reference) = (option("--rgb"), option("--variance"), option("--ref"));
    let reference = reference.map(|r| r.parse()).transpose()?;
    let [output, inputs @ ..] = a.as_slice() else {
        return Err("usage: burst OUT.cpm [--rgb OUT.cpl] [--variance OUT.cpm] [--ref N] IN.cpm...".into());
    };
    let mut frames = Vec::new();
    for f in inputs {
        frames.push(dump::read_mosaic(&mut BufReader::new(File::open(f)?))?);
    }
    let before = status("VmRSS:");
    let alone_before = std::fs::read_to_string("/proc/thread-self/schedstat").unwrap_or_default();
    let alone_before = alone_before.split(' ').next().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) / 1e9;
    let t = std::time::Instant::now();
    let (m, full) = burst::merge_rgb(&frames, reference)?;
    // This thread only works while the others wait: what it spent could not run in parallel.
    let alone = std::fs::read_to_string("/proc/thread-self/schedstat").unwrap_or_default();
    let alone = alone.split(' ').next().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) / 1e9 - alone_before;
    println!("{:.2} s, {alone:.2} CPU s on one thread, frames {before}, peak {}, {:?}", t.elapsed().as_secs_f64(), status("VmHWM:"), m.report);
    dump::write_mosaic(&mut BufWriter::new(File::create(output)?), &m.mosaic)?;
    let one = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    if let Some(p) = rgb {
        dump::write_linear(&mut BufWriter::new(File::create(&p)?), &full.planes.to_linear(&one))?;
        let v = Planes { rgb: full.variance, ..full.planes };
        dump::write_linear(&mut BufWriter::new(File::create(p + ".variance")?), &v.to_linear(&one))?;
    }
    if let Some(p) = variance {
        let v = Mosaic { data: m.variance, ..m.mosaic };
        dump::write_mosaic(&mut BufWriter::new(File::create(p)?), &v)?;
    }
    Ok(())
}

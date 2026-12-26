//! One stage on its own, for the scoring tools: `stages bad IN.cpm` prints the photosites
//! it calls defective; `stages hi IN.cpm OUT.cpm` rebuilds the highlights;
//! `stages rgb IN.cpm OUT.cpl` interpolates and writes balanced camera RGB;
//! `stages time IN.cpm` only times that; `stages means IN.cpm` prints how far each stage moves
//! the mean of each colour, over the frame and in its darkest and brightest blocks;
//! `stages develop IN.cpm` times every stage of `develop`.
use chairphoto_rawdev::{badpix, demosaic, denoise, dump, highlights, noise, Mosaic};

/// Processor seconds this process has used (Linux; 0 elsewhere).
fn cpu() -> f64 {
    let s = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let f: Vec<&str> = s.rsplit(')').next().unwrap_or("").split_whitespace().collect();
    let tick = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
    (tick(11) + tick(12)) / 100.0
}

/// Mean of each colour in every whole 72×72 block, from the values `get(colour, index, own)`
/// gives, `own` being the photosite's colour.
fn means(m: &Mosaic, get: impl Fn(usize, usize, usize) -> Option<f32>) -> Vec<[f64; 3]> {
    let side = 72;
    let mut out = Vec::new();
    for by in 0..m.height / side {
        for bx in 0..m.width / side {
            let (mut sum, mut n) = ([0f64; 3], [0f64; 3]);
            for y in by * side..(by + 1) * side {
                for x in bx * side..(bx + 1) * side {
                    let own = m.cfa.at(x, y);
                    for c in 0..3 {
                        if let Some(v) = get(c, y * m.width + x, own) {
                            sum[c] += v as f64;
                            n[c] += 1.0;
                        }
                    }
                }
            }
            out.push([0, 1, 2].map(|c| sum[c] / n[c].max(1.0)));
        }
    }
    out
}

/// The same from the balanced photosites that measured the colour.
fn mosaic_means(m: &Mosaic) -> Vec<[f64; 3]> {
    means(m, |c, i, own| (c == own).then(|| m.data[i] * m.wb[c]))
}

/// Change from `a` to `b` in percent, red green blue: whole frame, then the blocks from
/// darkest to brightest in five equal parts.
fn report(what: &str, a: &[[f64; 3]], b: &[[f64; 3]]) {
    let mut order: Vec<usize> = (0..a.len()).collect();
    order.sort_by(|&i, &j| a[i][1].total_cmp(&a[j][1]));
    let part = |ids: &[usize]| {
        let of = |v: &[[f64; 3]], c: usize| ids.iter().map(|&i| v[i][c]).sum::<f64>() / ids.len().max(1) as f64;
        [0, 1, 2].map(|c| format!("{:+.2}", 100.0 * (of(b, c) / of(a, c) - 1.0))).join(" ") + &format!(" @{:.5}", of(a, 1))
    };
    let fifths: Vec<String> = order.chunks(order.len().div_ceil(5).max(1)).map(part).collect();
    println!("{what:18} all {} | {}", part(&order), fifths.join(" | "));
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
        ["develop", p] => {
            // The same calls as `develop` and `finish`, in their order.
            let m = open(p)?;
            {
                let (mut t, mut c, start) = (std::time::Instant::now(), cpu(), (std::time::Instant::now(), cpu()));
                let mut lap = |what: &str| {
                    println!("{what:14} wall {:6.3} cpu {:6.2}", t.elapsed().as_secs_f64(), cpu() - c);
                    (t, c) = (std::time::Instant::now(), cpu());
                };
                m.check()?;
                let mut f = m.clone();
                lap("copy");
                badpix::repair(&mut f);
                lap("bad pixels");
                let n = noise::NoiseModel::measure(&f);
                lap("noise model");
                highlights::rebuild(&mut f);
                lap("highlights");
                f = denoise::run(&f, &denoise::Noise::frame(n), 1.0);
                lap("denoise");
                let planes = demosaic::interpolate(&f);
                lap("interpolation");
                std::hint::black_box(planes.to_linear(&f.cam_to_srgb));
                lap("to linear");
                println!("{:14} wall {:6.3} cpu {:6.2}", "whole", start.0.elapsed().as_secs_f64(), cpu() - start.1);
            }
        }
        ["noise", p] => {
            let m = open(p)?;
            for _ in 0..3 {
                let (t, c) = (std::time::Instant::now(), cpu());
                let n = noise::NoiseModel::measure(&m);
                println!("wall {:.3} cpu {:.3} {n:?}", t.elapsed().as_secs_f64(), cpu() - c);
            }
        }
        ["means", p] => {
            let mut m = open(p)?;
            let before = mosaic_means(&m);
            let bad = badpix::repair(&mut m);
            report(&format!("repair ({bad})"), &before, &mosaic_means(&m));
            let repaired = mosaic_means(&m);
            let n = highlights::rebuild(&mut m);
            report(&format!("highlights ({n})"), &repaired, &mosaic_means(&m));
            let rebuilt = mosaic_means(&m);
            let rgb = demosaic::interpolate(&m).rgb;
            let whole = means(&m, |c, i, _| Some(rgb[c][i]));
            report("interpolation", &rebuilt, &whole);
            report("all three", &before, &whole);
        }
        _ => return Err("usage: stages means IN.cpm | stages bad IN.cpm | stages hi IN.cpm OUT.cpm | stages rgb IN.cpm OUT.cpl | stages time IN.cpm | stages develop IN.cpm".into()),
    }
    Ok(())
}

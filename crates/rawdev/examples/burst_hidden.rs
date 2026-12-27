//! `burst_hidden OUT HELD MAX FRAME.cpm...`: hide a frame, develop the rest (the first MAX files)
//! as a burst and its reference alone, and hold both against what the hidden frame recorded. OUT
//! gets one line per tile of 60 photosites; `burst_pairs.py` beside this file adds them up.
//! HELD is a frame's number, or `pair`: the frames before and after the reference are hidden
//! (OUT.lo, OUT.hi), and in the mean of the two a steady change through the burst cancels. `end`
//! is the same with the merge given the frames of one side only.
//! CAND=name:key=value,..;name:.. tries other `Tuning`s, REF=N sets the reference, PIC=DIR writes
//! the pictures.
use chairphoto_rawdev::{badpix, black, burst, demosaic, denoise, develop, dump, highlights, noise::NoiseModel, Linear, Mosaic, Options};
use rayon::prelude::*;
use std::io::Write;

const TILE: usize = 60;

fn cubic(t: f32) -> [f32; 4] {
    let near = |x: f32| (1.5 * x - 2.5) * x * x + 1.0;
    let far = |x: f32| ((-0.5 * x + 2.5) * x - 4.0) * x + 2.0;
    [far(1.0 + t), near(t), near(1.0 - t), far(2.0 - t)]
}

fn invert(m: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
    let minor = |r: usize, c: usize| {
        let (a, b, i, j) = ((r + 1) % 3, (r + 2) % 3, (c + 1) % 3, (c + 2) % 3);
        m[a][i] * m[b][j] - m[a][j] * m[b][i]
    };
    let det: f32 = (0..3).map(|c| m[0][c] * minor(0, c)).sum();
    std::array::from_fn(|r| std::array::from_fn(|c| minor(c, r) / det))
}

/// Linear picture to the camera's own colours, white balance out.
fn camera(l: &Linear, m: &Mosaic) -> Vec<[f32; 3]> {
    let k = invert(m.cam_to_srgb);
    l.rgb.chunks_exact(3).map(|v| std::array::from_fn(|c| (k[c][0] * v[0] + k[c][1] * v[1] + k[c][2] * v[2]) / m.wb[c])).collect()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let max: usize = a[2].parse()?;
    let mut raw = Vec::new();
    for f in a[3..].iter().take(max) {
        raw.push(dump::read_mosaic(&mut std::io::BufReader::new(std::fs::File::open(f)?))?);
    }
    // At most 1200 x 960, from the middle.
    let raw: Vec<Mosaic> = raw.into_iter().map(|m| {
        let (w, h) = (m.width.min(1200), m.height.min(960));
        let (x, y) = ((m.width - w) / 2 / 12 * 12, (m.height - h) / 2 / 12 * 12);
        let data = (y..y + h).flat_map(|r| m.data[r * m.width + x..][..w].iter().copied()).collect();
        Mosaic { width: w, height: h, data, ..m }
    }).collect();
    let mut raw = raw;
    let mut reference = std::env::var("REF").ok().map(|v| v.parse::<usize>().unwrap());
    let mut held: Vec<(String, Mosaic)> = Vec::new();
    let mut first = String::new();
    if a[1] == "pair" || a[1] == "end" {
        let mut all = raw.clone();
        all.iter_mut().for_each(|f| { badpix::repair(f); });
        black::settle(&mut all);
        let own = burst::merge(&all, None)?.report.reference;
        let r = own.clamp(1, raw.len() - 2);
        first = format!("own {own} used {r} of {}", raw.len());
        held.push((format!("{}.hi", a[0]), raw.remove(r + 1)));
        held.push((format!("{}.lo", a[0]), raw.remove(r - 1)));
        reference = Some(r - 1);
        // end: the merge gets only the frames of the longer side, as if the reference were the first or last.
        if a[1] == "end" {
            if r - 1 >= raw.len() - r { raw.truncate(r); } else { raw.drain(..r - 1); reference = Some(0); }
            first += &format!(" left {}", raw.len());
        }
    } else {
        held.push((a[0].clone(), raw.remove(a[1].parse::<usize>()?.min(raw.len() - 1))));
    }
    for (_, y) in &mut held {
        badpix::repair(y);
        black::settle(std::slice::from_mut(y));
    }
    let mut frames = raw.clone();
    frames.iter_mut().for_each(|f| { badpix::repair(f); });
    black::settle(&mut frames);
    let o = Options::default();
    let mut lab = burst::Lab::default();
    let mut cands: Vec<(String, Vec<[f32; 3]>)> = Vec::new();
    let c = format!("now:;{}", std::env::var("CAND").unwrap_or_default());
    let mut say = String::new();
    for e in c.split(';').filter(|s| !s.is_empty()) {
        let (n, kv) = e.split_once(':').unwrap();
        let mut t = burst::Tuning::default();
        let mut give_up = true;
        for p in kv.split(',').filter(|p| !p.is_empty()) {
            let (k, v) = p.split_once('=').unwrap();
            if k == "never" { give_up = false } else { t.set(k, v.parse()?) }
        }
        let mut b = burst::merge_with(&frames, reference, &t, &mut lab)?;
        lab.gains.clear();
        let r = b.merged.report.reference;
        if cands.is_empty() {
            reference = Some(r);
            cands.push(("single".into(), camera(&develop(&raw[r], &o)?, &raw[r])));
        }
        if give_up { b = b.if_it_gains(&o, &|| false)?; }
        say += &format!("{n}: ref {r} {}\n", b.merged.report.frames.iter().map(|u| match u { burst::Used::Reference => "ref ".into(), burst::Used::Merged(s) => format!("{s:.2} "), burst::Used::Rejected(w) => format!("[{w}] ") }).collect::<String>());
        let mut m = b.merged.mosaic.clone();
        highlights::rebuild(&mut m);
        let model = NoiseModel::measure(&frames[r]);
        let m = denoise::run(&m, &denoise::Noise { model, map: Some(&b.merged.grain) }, o.denoise);
        let p = demosaic::interpolate(&m);
        let l = b.full_colour(&p)?.planes.to_linear(&m.cam_to_srgb);
        cands.push((n.into(), camera(&l, &raw[r])));
        if let Ok(d) = std::env::var("PIC") {
            dump::write_linear(&mut std::io::BufWriter::new(std::fs::File::create(format!("{d}/{n}.cpl"))?), &l)?;
        }
    }
    let r = reference.unwrap();
    if let Ok(d) = std::env::var("PIC") {
        dump::write_linear(&mut std::io::BufWriter::new(std::fs::File::create(format!("{d}/single.cpl"))?), &develop(&raw[r], &o)?)?;
        dump::write_linear(&mut std::io::BufWriter::new(std::fs::File::create(format!("{d}/hidden.cpl"))?), &develop(&held[0].1, &o)?)?;
    }
    let rf = &frames[r];
    for (path, mut y) in held {
    let fine = |m: &Mosaic| { let mut s = 0f64; let mut n = 0f64; for r in 2..m.height - 2 { for x in (2 + (0..2).find(|k| m.cfa.at(2 + k, r) == 1).unwrap_or(0)..m.width - 2).step_by(2) { let d = m.data[r * m.width + x]; let v = d - 0.25 * (m.data[r * m.width + x - 2] + m.data[r * m.width + x + 2] + m.data[(r - 2) * m.width + x] + m.data[(r + 2) * m.width + x]); if v.abs() < 0.2 { s += (v * v) as f64; n += 1.0; } } } s / n };
    let nn = NoiseModel::measure(&frames[r]); let mv0 = frames[r].data.iter().map(|v| nn.variance(1, *v) as f64).sum::<f64>() / frames[r].data.len() as f64 * 1.25;
    let first = format!("{first} detail {:.3} {:.3}", fine(&y) / mv0, fine(&frames[r]) / mv0);
    let two = [rf.clone(), y.clone()];
    let mut l2 = burst::Lab::default();
    burst::merge_with(&two, Some(0), &burst::Tuning::default(), &mut l2)?;
    let gain = l2.gains.first().copied().unwrap_or(1.0);
    y.data.iter_mut().for_each(|v| *v *= gain);
    let full = 0.9 * gain.min(1.0);
    let noise = NoiseModel::measure(&y);
    let mv = burst::movement(&y, rf);
    let (w, h) = (y.width, y.height);
    // Per photosite and candidate the error, and the prediction of the last candidate for the noise.
    let err = |rgb: &Vec<[f32; 3]>| -> Vec<[f32; 2]> {
        let mut out = vec![[f32::NAN; 2]; w * h];
        out.par_chunks_mut(w).enumerate().for_each(|(yy, row)| {
            for (x, o) in row.iter_mut().enumerate() {
                let [u, v] = mv(x, yy);
                let (px, py) = (x as f32 + u, yy as f32 + v);
                if !(px >= 26.0 && py >= 26.0 && px < (w - 27) as f32 && py < (h - 27) as f32) || y.data[yy * w + x] >= full { continue; }
                let (i, j) = (px as usize, py as usize);
                let (kx, ky) = (cubic(px - i as f32), cubic(py - j as f32));
                let c = y.cfa.at(x, yy);
                let mut s = 0.0;
                for (b, fy) in ky.iter().enumerate() { for (a, fx) in kx.iter().enumerate() { s += fx * fy * rgb[(j + b - 1) * w + i + a - 1][c]; } }
                if s < 0.95 { *o = [s - y.data[yy * w + x], s]; }
            }
        });
        out
    };
    let e: Vec<Vec<[f32; 2]>> = cands.iter().map(|c| err(&c.1)).collect();
    // The noise by a prediction that is the same for all: the mean of single and burst.
    let var: Vec<f32> = (0..w * h).map(|p| noise.variance(y.cfa.at(p % w, p / w), 0.5 * (e[0][p][1] + e[1][p][1])).max(1e-12)).collect();
    let mut out = std::io::BufWriter::new(std::fs::File::create(&path)?);
    writeln!(out, "# gain {gain:.4} ref {r} {first}\n# {}", say.replace('\n', "\n# "))?;
    for ty in 0..h / TILE { for tx in 0..w / TILE {
        let ps: Vec<usize> = (ty * TILE..(ty + 1) * TILE).flat_map(|y| (tx * TILE..(tx + 1) * TILE).map(move |x| y * w + x)).filter(|p| e.iter().all(|e| e[*p][0].is_finite())).collect();
        if ps.len() < TILE * TILE / 2 { continue; }
        let n = ps.len() as f64;
        let q = |k: usize, p: usize| (e[k][p][0] as f64).powi(2) / var[p] as f64;
        let level = ps.iter().map(|p| e[1][*p][1] as f64).sum::<f64>() / n;
        write!(out, "{tx} {ty} {level:.5} {:.4}", ps.iter().map(|p| q(0, *p)).sum::<f64>() / n)?;
        for k in 1..e.len() {
            let d: Vec<f64> = ps.iter().map(|p| q(k, *p) - q(0, *p)).collect();
            let m = d.iter().sum::<f64>() / n;
            let s = (d.iter().map(|v| (v - m).powi(2)).sum::<f64>() / n / n).sqrt();
            // The mean difference of the two predictions, in the noise of one photosite: brightness off as a whole.
            let off = |k: usize| ps.iter().map(|p| (e[k][*p][0] / var[*p].sqrt()) as f64).sum::<f64>() / n;
            write!(out, " {m:.5} {s:.5} {:.4} {:.4}", off(0), off(k))?;
        }
        // Does the hidden frame show the same thing here? The single frame's miss over cells of 10 photosites, where noise and a small shift average out.
        let mut cells = [[0f64; 2]; 36];
        for p in &ps { let c = &mut cells[(p / w % TILE) / 10 * 6 + (p % w % TILE) / 10]; c[0] += (e[0][*p][0] / var[*p].sqrt()) as f64; c[1] += 1.0; }
        let some: Vec<f64> = cells.iter().filter(|c| c[1] > 20.0).map(|c| (c[0] / c[1]).powi(2)).collect();
        writeln!(out, " {:.4}", (some.iter().sum::<f64>() / some.len().max(1) as f64).sqrt())?;
    } }
    }
    println!("{say}");
    Ok(())
}

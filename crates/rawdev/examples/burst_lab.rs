//! `burst_lab HELD REF FRAME.cpm... [--ext NAME=FILE.cpm]... [--dump DIR]`: hide frame HELD, merge the others onto REF,
//! and score how well each candidate predicts the hidden frame's photosites. Error minus the
//! hidden frame's calibrated noise = true error.

use chairphoto_rawdev::{burst, denoise, demosaic::{self, Planes}, dump, noise::NoiseModel, Mosaic};
use rayon::prelude::*;
use std::{fs::File, io::BufReader};

/// Every candidate is judged through the engine's own demosaic.
fn colours(m: &Mosaic) -> Vec<[f32; 3]> {
    camera(&demosaic::interpolate(m), m.wb)
}

/// White balance taken out again.
fn camera(p: &Planes, wb: [f32; 3]) -> Vec<[f32; 3]> {
    (0..p.rgb[0].len()).map(|i| std::array::from_fn(|c| p.rgb[c][i] / wb[c])).collect()
}

fn cubic(t: f32) -> [f32; 4] {
    let near = |x: f32| (1.5 * x - 2.5) * x * x + 1.0;
    let far = |x: f32| ((-0.5 * x + 2.5) * x - 4.0) * x + 2.0;
    [far(1.0 + t), near(t), near(1.0 - t), far(2.0 - t)]
}

/// `X,Y,W,H`, rounded to the filter pattern.
fn cut(m: Mosaic, crop: &Option<String>) -> Mosaic {
    let Some(c) = crop else { return m };
    let v: Vec<usize> = c.split(',').map(|v| v.parse::<usize>().unwrap() / 12 * 12).collect();
    let (x, y, w, h) = (v[0], v[1], v[2].min(m.width - v[0]), v[3].min(m.height - v[1]));
    let data = (y..y + h).flat_map(|r| m.data[r * m.width + x..][..w].iter().copied()).collect();
    Mosaic { width: w, height: h, data, ..m }
}

const TILE: usize = 60;

struct Tile { e: f64, d: f64, dd: f64, n: f64, flat: f64 }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut a: Vec<String> = std::env::args().skip(1).collect();
    let only_noise = a.iter().position(|s| s == "--noise").map(|i| a.remove(i)).is_some();
    let mut ext = Vec::new();
    let mut dir = None;
    let mut crop: Option<String> = None;
    while let Some(i) = a.iter().position(|s| s == "--ext" || s == "--dump" || s == "--crop") {
        let k = a.remove(i);
        let v = a.remove(i);
        if k == "--dump" { dir = Some(v) } else if k == "--crop" { crop = Some(v) } else { ext.push(v) }
    }
    let (held, r): (usize, usize) = (a[0].parse()?, a[1].parse()?);
    let mut frames = Vec::new();
    for f in &a[2..] {
        let m = dump::read_mosaic(&mut BufReader::new(File::open(f)?))?;
        frames.push(cut(m, &crop));
    }
    let mut y = frames.remove(held);
    let r = if r > held { r - 1 } else { r };
    let rf = &frames[r];
    // A hidden frame of another exposure is brought to the reference's brightness.
    let mut lab = burst::Lab::default();
    let two = [rf.clone(), y.clone()];
    burst::merge_with(&two, Some(0), &burst::Tuning::default(), &mut lab)?;
    let gain = lab.gains.first().copied().unwrap_or(1.0);
    println!("hidden frame's gain {gain:.3}");
    y.data.iter_mut().for_each(|v| *v *= gain);
    let full = 0.9 * gain.min(1.0);
    let noise = NoiseModel::measure(&y);
    if only_noise {
        println!("{:e} {:e}", noise.gain[1], noise.read[1]);
        return Ok(());
    }
    println!("noise {:?}", noise);
    let mv = burst::movement(&y, rf);
    // OFF=x,y: the hidden frame looked up that many photosites beside its place, as by a judge
    // whose own alignment is a little off.
    let off: Vec<f32> = std::env::var("OFF").map_or(vec![0.0; 2], |s| s.split(',').map(|v| v.parse().unwrap()).collect());
    let mv = |x: usize, y: usize| { let [u, v] = mv(x, y); [u + off[0], v + off[1]] };
    let (w, h) = (y.width, y.height);
    let t = burst::Tuning::default;
    let mut eff = 1.0;
    let mut pics = Vec::new();
    let mut lab = burst::Lab::default();
    if let Some(d) = &dir {
        dump::write_mosaic(&mut File::create(format!("{d}/single.cpm"))?, rf)?;
        dump::write_mosaic(&mut File::create(format!("{d}/held.cpm"))?, &y)?;
    }
    if std::env::var("DENOISE").is_ok() {
        // What the single frame makes, developed the same way: what the burst has to beat.
        let p = demosaic::interpolate(&denoise::run(rf, &denoise::Noise::frame(NoiseModel::measure(rf)), 1.0));
        pics.push(("single clean".into(), camera(&p, rf.wb)));
    }
    if std::env::var("WHOLE").is_ok() {
        // The two public functions from end to end, back in the camera's colours.
        let o = chairphoto_rawdev::Options::default();
        let k = invert(rf.cam_to_srgb);
        let back = |l: chairphoto_rawdev::Linear| -> Vec<[f32; 3]> {
            l.rgb.chunks_exact(3).map(|v| std::array::from_fn(|c| (k[c][0] * v[0] + k[c][1] * v[1] + k[c][2] * v[2]) / rf.wb[c])).collect()
        };
        pics.push(("develop clean".into(), back(chairphoto_rawdev::develop(rf, &o)?)));
        let (l, report) = chairphoto_rawdev::develop_burst(&frames, Some(r), &o)?;
        println!("{report:?}");
        pics.push(("develop_burst clean".into(), back(l)));
    }
    let mut cands: Vec<(String, Mosaic)> = vec![("single".into(), rf.clone())];
    for (n, t) in [
        ("average", burst::Tuning { across: 0.0, around: 0.0, fine: 0.0, robust: false, ..t() }),
        ("engine", t()),
    ].into_iter().chain(extra()) {
        let s = std::time::Instant::now();
        let b = burst::merge_with(&frames, Some(r), &t, &mut lab)?;
        let full = b.full_colour_with(&demosaic::interpolate(&b.merged.mosaic), &t)?;
        if std::env::var("DENOISE").is_ok() {
            // The denoiser between the merge and the demosaic, without and with the correction.
            // MIX: how far from the variance (0) to the grain (1).
            let by: f32 = std::env::var("MIX").map_or(1.0, |v| v.parse().unwrap());
            let map: Vec<f32> = b.merged.variance.iter().zip(&b.merged.grain).map(|(v, g)| v + by * (g - v)).collect();
            let map = denoise::Noise { model: NoiseModel::measure(rf), map: Some(&map) };
            let p = demosaic::interpolate(&denoise::run(&b.merged.mosaic, &map, 1.0));
            pics.push((format!("{n} clean"), camera(&p, rf.wb)));
            pics.push((format!("{n} cleanfull"), camera(&b.full_colour_with(&p, &t)?.planes, rf.wb)));
        }
        let (m, rgb) = (b.merged, camera(&full.planes, rf.wb));
        println!("{n}: {:.2}s light {:.2} gains {:.3?} {}", s.elapsed().as_secs_f32(), m.report.light, lab.gains, m.report.frames.iter().map(|u| match u { burst::Used::Reference => "ref ".into(), burst::Used::Merged(s) => format!("{s:.2} "), burst::Used::Rejected(w) => format!("[{w}] ") }).collect::<String>());
        lab.gains.clear();
        if n == "engine" {
            // How far the noise fell, by the merge's own account.
            let fell = |(p, v): (usize, &f32)| noise.variance(rf.cfa.at(p % w, p / w), m.mosaic.data[p]) / v.max(1e-20);
            eff = m.variance.iter().enumerate().map(fell).map(f64::from).sum::<f64>() / m.variance.len() as f64;
        }
        if let Some(d) = &dir {
            dump::write_mosaic(&mut File::create(format!("{d}/{n}.cpm"))?, &m.mosaic)?;
        }
        if let Some(d) = &dir {
            let l = chairphoto_rawdev::Linear { width: w, height: h, rgb: rgb.as_flattened().to_vec() };
            dump::write_linear(&mut File::create(format!("{d}/{n}.cpl"))?, &l)?;
        }
        pics.push((format!("{n} rgb"), rgb));
        cands.push((n.into(), m.mosaic));
    }
    for e in &ext {
        let (n, f) = e.split_once('=').unwrap();
        cands.push((n.into(), cut(dump::read_mosaic(&mut BufReader::new(File::open(f)?))?, &crop)));
    }
    let edge = if w.min(h) < 400 { 12 } else { 32 };
    // Per photosite: noise-normalised squared error, NaN where not scored.
    let err = |rgb: Vec<[f32; 3]>| -> (Vec<f32>, Vec<f32>) {
        let mut out = vec![(f32::NAN, 0f32); w * h];
        out.par_chunks_mut(w).enumerate().for_each(|(yy, row)| {
            if yy < edge || yy + edge >= h { return; }
            for x in edge..w - edge {
                let [u, v] = mv(x, yy);
                let (px, py) = (x as f32 + u, yy as f32 + v);
                let near = |v: f32, n: usize| !(v >= (edge + 2) as f32 && v < (n - edge - 3) as f32);
                if near(px, w) || near(py, h) { continue; }
                let (i, j) = (px as usize, py as usize);
                let (kx, ky) = (cubic(px - i as f32), cubic(py - j as f32));
                let c = y.cfa.at(x, yy);
                let mut s = 0.0;
                for (b, fy) in ky.iter().enumerate() {
                    for (a, fx) in kx.iter().enumerate() {
                        s += fx * fy * rgb[(j + b - 1) * w + i + a - 1][c];
                    }
                }
                let o = y.data[yy * w + x];
                if o < full && s < 0.95 {
                    row[x] = ((s - o), s);
                }
            }
        });
        out.into_iter().unzip()
    };
    let mut res = Vec::new();
    for (n, m) in &cands { res.push((n.clone(), err(colours(m)))); }
    for (n, p) in pics { res.push((n, err(p))); }
    // One noise level per photosite for every candidate: from the engine's prediction, smoothed.
    let eng = &res[2].1 .1;
    let (tw, th) = (w / TILE, h / TILE);
    let mut single = Vec::new();
    let mut scale = 1.0;
    // What went through the denoiser is held against the single frame that did too.
    let developed = res.iter().position(|(n, _)| n == "single clean");
    let mut single_developed = Vec::new();
    for (n, (e, _)) in &res {
        let alike = developed.filter(|_| n.contains("clean"));
        let mut tiles: Vec<Tile> = Vec::new();
        for ty in 0..th { for tx in 0..tw {
            let mut t = Tile { e: 0.0, d: 0.0, dd: 0.0, n: 0.0, flat: 0.0 };
            for yy in ty * TILE..(ty + 1) * TILE { for x in tx * TILE..(tx + 1) * TILE {
                let p = yy * w + x;
                let e0 = res[alike.unwrap_or(0)].1 .0[p];
                if !(e[p].is_finite() && e0.is_finite() && eng[p].is_finite()) { continue; }
                let v = noise.variance(y.cfa.at(x, yy), eng[p]).max(1e-12) as f64;
                let (q, q0) = ((e[p] as f64).powi(2) / v, (e0 as f64).powi(2) / v);
                t.e += q; t.d += q - q0; t.dd += (q - q0).powi(2); t.n += 1.0;
                // Same-colour neighbours six apart: texture or slope of the prediction.
                if x >= 6 { t.flat += ((eng[p] - eng[p - 6]) as f64).powi(2) / v; }
            } }
            tiles.push(t);
        } }
        // Flat tiles hold noise only: the single frame has 1 + r of it and the merged values
        // 1 + r/eff, which gives the hidden frame's own noise to a per cent or so.
        if n == "single" {
            let mut b = Vec::new();
            for ty in 0..th { for tx in 0..tw {
                let (mut s, mut q, mut f, mut k) = (0.0, 0.0, 0.0, 0.0);
                for yy in ty * TILE..(ty + 1) * TILE { for x in tx * TILE..(tx + 1) * TILE {
                    let p = yy * w + x;
                    let (e0, e1) = (e[p], res[2].1 .0[p]);
                    if !(e0.is_finite() && e1.is_finite() && eng[p].is_finite()) || x < 6 { continue; }
                    let v = noise.variance(y.cfa.at(x, yy), eng[p]).max(1e-12) as f64;
                    s += (e0 as f64).powi(2) / v; q += (e1 as f64).powi(2) / v; f += ((eng[p] - eng[p - 6]) as f64).powi(2) / v; k += 1.0;
                } }
                if k > 0.5 * (TILE * TILE) as f64 { b.push((f / k, s / k, q / k)); }
            } }
            b.sort_by(|a, b| a.0.total_cmp(&b.0));
            b.truncate((b.len() / 10).max(1));
            let (s, q) = (b.iter().map(|b| b.1).sum::<f64>() / b.len() as f64, b.iter().map(|b| b.2).sum::<f64>() / b.len() as f64);
            let g = 1.0 / eff;
            // Nothing merged: the two frames share the error equally.
            scale = if g < 0.9 { q - g * (s - q) / (1.0 - g) } else { s / 2.0 };
            println!("noise scale {scale:.3}");
        }
        tiles.iter_mut().for_each(|t| { t.e /= scale; t.d /= scale; t.dd /= scale * scale; });
        if n == "single" { single = tiles.iter().map(|t| t.e / t.n).collect(); }
        if n == "single clean" { single_developed = tiles.iter().map(|t| t.e / t.n).collect(); }
        let single = if alike.is_some() { &single_developed } else { &single };
        let ok: Vec<usize> = (0..tiles.len()).filter(|i| tiles[*i].n > 0.5 * (TILE * TILE) as f64).collect();
        let mean = |s: &[usize], f: &dyn Fn(usize) -> f64| s.iter().map(|i| f(*i)).sum::<f64>() / s.len() as f64;
        let z = mean(&ok, &|i| tiles[i].e / tiles[i].n) - 1.0;
        let z0 = mean(&ok, &|i| single[i]) - 1.0;
        let mut f = ok.clone();
        f.sort_by(|a, b| (tiles[*a].flat / tiles[*a].n).total_cmp(&(tiles[*b].flat / tiles[*b].n)));
        f.truncate(ok.len() / 10);
        let (fz, fz0) = (mean(&f, &|i| tiles[i].e / tiles[i].n) - 1.0, mean(&f, &|i| single[i]) - 1.0);
        // Median tile: not swamped by things that moved between the frames.
        let med = |v: Vec<f64>| { let mut v = v; v.sort_by(f64::total_cmp); v[v.len() / 2] - 1.0 };
        let (m, m0) = (med(ok.iter().map(|i| tiles[*i].e / tiles[*i].n).collect()), med(ok.iter().map(|i| single[*i]).collect()));
        let sure = |k: f64| ok.iter().filter(|i| { let t = &tiles[**i]; let d = t.d / t.n; d > k * ((t.dd / t.n - d * d) / t.n).sqrt() && d > 0.0 }).count();
        let fine = ok.iter().filter(|i| tiles[**i].e / tiles[**i].n < 0.98 * single[**i]).count();
        let two = ok.iter().filter(|i| tiles[**i].e / tiles[**i].n > 1.02 * single[**i]).count();
        if n.starts_with("engine") {
            let mut b: Vec<(f64, usize)> = ok.iter().map(|&i| (tiles[i].e / tiles[i].n - single[i], i)).filter(|b| b.0 > 0.02).collect();
            b.sort_by(|a, b| b.0.total_cmp(&a.0));
            let s: String = b.iter().take(6).map(|(d, i)| format!("({},{}) {:.2}+{d:.2}  ", i % tw * TILE, i / tw * TILE, single[*i])).collect();
            println!("  worst tiles: {s}");
        }
        println!("{n:>12} excess {z:.3} gain {:.2} dB | median tile {m:.3} gain {:.2} dB | flat excess {fz:.3} noise /{:.2} | tiles {} worse 4sigma {} >2% {} (better {fine})",
            10.0 * (z0 / z.max(1e-4)).log10(), 10.0 * (m0 / m.max(1e-4)).log10(), (fz0 / fz.max(1e-4)).sqrt(), ok.len(), sure(4.0), two);
    }
    Ok(())
}

fn invert(m: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
    let minor = |r: usize, c: usize| {
        let (a, b, i, j) = ((r + 1) % 3, (r + 2) % 3, (c + 1) % 3, (c + 2) % 3);
        m[a][i] * m[b][j] - m[a][j] * m[b][i]
    };
    let det: f32 = (0..3).map(|c| m[0][c] * minor(0, c)).sum();
    std::array::from_fn(|r| std::array::from_fn(|c| minor(c, r) / det))
}

/// Experiments named in `LAB`: `name:key=value,key=value;name:...`.
fn extra() -> Vec<(&'static str, burst::Tuning)> {
    let s: &'static str = Box::leak(std::env::var("LAB").unwrap_or_default().into_boxed_str());
    s.split(';').filter(|s| !s.is_empty()).map(|e| {
        let (n, kv) = e.split_once(':').unwrap();
        let mut t = burst::Tuning::default();
        for p in kv.split(',').filter(|p| !p.is_empty()) {
            let (k, v) = p.split_once('=').unwrap();
            let f: f32 = v.parse().unwrap();
            t.set(k, f);
        }
        (n, t)
    }).collect()
}

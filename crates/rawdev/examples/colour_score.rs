//! Score the colour stage on pictures prepared by `colour_prep`.
//!
//! `colour_score DIR MODE [key=value …]` reads `DIR/index.tsv` (id, maker, body, shoot, style,
//! tone, ISO, 1 = may teach the general look,
//! light) and `DIR/m/`. Every score is on the centre 80 %, 8-bit, against the camera's
//! JPEG: mean |Δ| of the channels in levels, and mean / median / 90th percentile CIEDE2000.
//!
//! - `base`   what was rendered elsewhere: `ext=c2` or `ext=srgb`
//! - `scenes` per body: teach on all scenes but `1/folds`, score the ones left out
//! - `shoots` per body: teach on all shoots but one, score the one left out
//!   With `own=1` each picture then refines that look by one of its halves, scored on the other.
//! - `report` teach on everything but the pictures in `report_ids.txt`, score those
//! - `unseen` the general look only, taught by the other bodies in `folds` groups
//! - `alone`  the photo's own JPEG: taught by its left half, scored on its right, and back
//! - `general OUT` write the general look taught by every photo in an ordinary style
//!
//! In every mode the photo's exposure is matched to its own JPEG, as the app does.
//! `out=DIR` writes the pictures, `prior=plain|FILE` replaces the general look, `body=A,B`
//! limits the bodies, `source=PREFIX` the pictures, `push=EV` renders with that much extra
//! exposure (to look at), `v=1` lists every picture.

use chairphoto_rawdev::colour::{apply, exposure, fit, CameraLook, Display, FitOptions, Matched, Warp};
use chairphoto_rawdev::dump::{read_linear, write_linear};
use chairphoto_rawdev::Linear;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

struct Pic {
    id: String,
    body: String,
    shoot: String,
    /// In an ordinary style and free to publish: may teach the general look.
    common: bool,
    m: Matched,
}

fn load(p: &str) -> Option<Linear> {
    read_linear(&mut std::io::BufReader::new(std::fs::File::open(p).ok()?)).ok()
}

fn part(m: &Matched, x0: usize, x1: usize) -> Matched {
    let cut = |v: &[f32]| (0..m.height).flat_map(|y| v[(y * m.width + x0) * 3..(y * m.width + x1) * 3].to_vec()).collect();
    Matched { width: x1 - x0, height: m.height, linear: cut(&m.linear), jpeg: cut(&m.jpeg), warp: m.warp, light: m.light, agreement: m.agreement }
}

fn lab(p: [f64; 3]) -> [f64; 3] {
    let l = p.map(|e| if e <= 0.04045 { e / 12.92 } else { ((e + 0.055) / 1.055).powf(2.4) });
    let x = (0.4124564 * l[0] + 0.3575761 * l[1] + 0.1804375 * l[2]) / 0.95047;
    let y = 0.2126729 * l[0] + 0.7151522 * l[1] + 0.0721750 * l[2];
    let z = (0.0193339 * l[0] + 0.1191920 * l[1] + 0.9503041 * l[2]) / 1.08883;
    let f = |t: f64| if t > 216.0 / 24389.0 { t.cbrt() } else { (24389.0 / 27.0 * t + 16.0) / 116.0 };
    let (x, y, z) = (f(x), f(y), f(z));
    [116.0 * y - 16.0, 500.0 * (x - y), 200.0 * (y - z)]
}

/// CIEDE2000 (Sharma, Wu, Dalal 2005).
fn de2000(a: [f64; 3], b: [f64; 3]) -> f64 {
    use std::f64::consts::PI;
    let (c1, c2) = (a[1].hypot(a[2]), b[1].hypot(b[2]));
    let c7 = ((c1 + c2) / 2.0).powi(7);
    let g = 0.5 * (1.0 - (c7 / (c7 + 25f64.powi(7))).sqrt());
    let (a1, a2) = ((1.0 + g) * a[1], (1.0 + g) * b[1]);
    let (c1, c2) = (a1.hypot(a[2]), a2.hypot(b[2]));
    let hue = |a: f64, b: f64| if a == 0.0 && b == 0.0 { 0.0 } else { b.atan2(a).rem_euclid(2.0 * PI) };
    let (h1, h2) = (hue(a1, a[2]), hue(a2, b[2]));
    let grey = c1 * c2 == 0.0;
    let mut dh = if grey { 0.0 } else { h2 - h1 };
    if dh > PI {
        dh -= 2.0 * PI
    } else if dh < -PI {
        dh += 2.0 * PI
    }
    let (dl, dc) = (b[0] - a[0], c2 - c1);
    let dhh = 2.0 * (c1 * c2).sqrt() * (dh / 2.0).sin();
    let (l, c) = ((a[0] + b[0]) / 2.0, (c1 + c2) / 2.0);
    let h = if grey {
        h1 + h2
    } else if (h1 - h2).abs() <= PI {
        (h1 + h2) / 2.0
    } else if h1 + h2 < 2.0 * PI {
        (h1 + h2) / 2.0 + PI
    } else {
        (h1 + h2) / 2.0 - PI
    };
    let d = |x: f64| x.to_radians();
    let t = 1.0 - 0.17 * (h - d(30.0)).cos() + 0.24 * (2.0 * h).cos() + 0.32 * (3.0 * h + d(6.0)).cos() - 0.20 * (4.0 * h - d(63.0)).cos();
    let turn = 30.0 * (-((h.to_degrees() - 275.0) / 25.0).powi(2)).exp();
    let c7 = c.powi(7);
    let rc = 2.0 * (c7 / (c7 + 25f64.powi(7))).sqrt();
    let l50 = (l - 50.0).powi(2);
    let (sl, sc, sh) = (1.0 + 0.015 * l50 / (20.0 + l50).sqrt(), 1.0 + 0.045 * c, 1.0 + 0.015 * c * t);
    let rt = -(2.0 * d(turn)).sin() * rc;
    ((dl / sl).powi(2) + (dc / sc).powi(2) + (dhh / sh).powi(2) + rt * (dc / sc) * (dhh / sh)).max(0.0).sqrt()
}

/// Mean level error, mean, median and p90 dE2000, and the mean level error where the JPEG is
/// flat: away from edges, where sharpening, noise reduction and lens correction play no part.
fn score(got: &[f32], want: &[f32], w: usize, h: usize) -> [f64; 5] {
    let (mut lv, mut n) = (0.0, 0.0);
    let (mut fl, mut nf) = (0.0, 0.0);
    let mut de = Vec::new();
    for y in h / 10..h - h / 10 {
        for x in w / 10..w - w / 10 {
            let i = (y * w + x) * 3;
            if want[i].is_nan() {
                continue;
            }
            let q = |v: &[f32]| [0, 1, 2].map(|c| (v[i + c] as f64 * 255.0).round().clamp(0.0, 255.0) / 255.0);
            let (a, b) = (q(got), q(want));
            let e = (0..3).map(|c| (a[c] - b[c]).abs()).sum::<f64>() * 255.0;
            lv += e;
            n += 3.0;
            let g = |j: usize| want[j] + want[j + 1] + want[j + 2];
            if [i - 3, i + 3, i - w * 3, i + w * 3].iter().all(|j| (g(*j) - g(i)).abs() < 3.0 * 0.012) {
                fl += e;
                nf += 3.0;
            }
            de.push(de2000(lab(a), lab(b)));
        }
    }
    de.sort_by(f64::total_cmp);
    [lv / n, de.iter().sum::<f64>() / de.len() as f64, de[de.len() / 2], de[de.len() * 9 / 10], fl / f64::max(nf, 1.0)]
}

fn save(dir: &str, id: &str, ext: &str, w: usize, h: usize, rgb: Vec<f32>) {
    std::fs::create_dir_all(dir).unwrap();
    let f = std::fs::File::create(Path::new(dir).join(format!("{id}.{ext}"))).unwrap();
    write_linear(&mut std::io::BufWriter::new(f), &Linear { width: w, height: h, rgb }).unwrap();
}

fn render(look: &CameraLook, m: &Matched, push: f32) -> (Display, f32) {
    let ev = exposure(look, m).unwrap_or(0.0);
    (apply(look, &Linear { width: m.width, height: m.height, rgb: m.linear.clone() }, ev + push, m.light), ev)
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (dir, mode) = (a[1].clone(), a[2].clone());
    let key: HashMap<&str, &str> = a[3..].iter().filter_map(|s| s.split_once('=')).collect();
    let num = |k: &str, d: f64| key.get(k).map_or(d, |v| v.parse().unwrap());
    let d = FitOptions::default();
    let o = FitOptions {
        matrix: num("matrix", d.matrix),
        matrix_light: num("matrix_light", d.matrix_light),
        curve: num("curve", d.curve),
        curve_smooth: num("curve_smooth", d.curve_smooth),
        shift: num("shift", d.shift),
        shift_smooth: num("shift_smooth", d.shift_smooth),
    };
    let only: Option<Vec<&str>> = key.get("body").map(|b| b.split(',').collect());
    let mut pics = Vec::new();
    for line in std::fs::read_to_string(format!("{dir}/{}", key.get("index").unwrap_or(&"index.tsv"))).unwrap().lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if key.get("source").is_some_and(|s| !f[0].starts_with(s)) {
            continue;
        }
        let (Some(l), Some(j)) = (load(&format!("{dir}/m/{}.lin", f[0])), load(&format!("{dir}/m/{}.jpg", f[0]))) else { continue };
        let agreement = std::fs::read_to_string(format!("{dir}/m/{}.agree", f[0])).unwrap().parse().unwrap();
        let warp = Warp { zoom: 1.0, dx: 0.0, dy: 0.0, barrel: 0.0 };
        let m = Matched { width: l.width, height: l.height, linear: l.rgb, jpeg: j.rgb, warp, light: f[8].parse().unwrap(), agreement };
        pics.push(Pic { id: f[0].into(), body: f[2].into(), shoot: f[3].into(), common: f[7] == "1", m });
    }
    let wanted = |p: &Pic| only.as_ref().is_none_or(|o| o.contains(&p.body.as_str()));
    let push = num("push", 0.0) as f32;
    // Everything a mode renders lands here: (picture, rendering, note).
    let mut done: Vec<(usize, Vec<f32>, String)> = Vec::new();
    let teach = |set: Vec<&Pic>, prior: &CameraLook| -> CameraLook {
        let mut m: Vec<Matched> = set.iter().map(|p| part(&p.m, 0, p.m.width)).collect();
        // Gains of different sensors do not compare: a look for many bodies ignores the light.
        if set.iter().any(|p| p.body != set[0].body) {
            m.iter_mut().for_each(|m| m.light = f32::NAN);
        }
        fit(&m, prior, &o).0
    };
    // Each half of a picture through a look taught by its other half, exposure included:
    // nothing of a scored pixel's half is used.
    let halves = |m: &Matched, prior: &CameraLook| -> Vec<f32> {
        let (w, h) = (m.width, m.height);
        let looks = [part(m, 0, w / 2), part(m, w / 2, w)].map(|m| fit(&[m], prior, &o).0);
        let l = Linear { width: w, height: h, rgb: m.linear.clone() };
        let (a, b) = (apply(&looks[1], &l, 0.0, m.light), apply(&looks[0], &l, 0.0, m.light));
        (0..w * h * 3).map(|i| if (i / 3) % w < w / 2 { a.rgb[i] } else { b.rgb[i] }).collect()
    };
    let own = key.contains_key("own");
    let prior = match key.get("prior") {
        Some(&"plain") => CameraLook::plain(),
        Some(p) => CameraLook::from_text(&std::fs::read_to_string(p).unwrap()).expect("a look"),
        None => CameraLook::general(),
    };
    match mode.as_str() {
        "base" => {
            let ext = key.get("ext").copied().unwrap_or("c2");
            for (i, p) in pics.iter().enumerate().filter(|(_, p)| wanted(p)) {
                if let Some(l) = load(&format!("{dir}/m/{}.{ext}", p.id)) {
                    done.push((i, l.rgb, String::new()));
                }
            }
        }
        "report" => {
            let ids = std::fs::read_to_string(format!("{dir}/report_ids.txt")).unwrap();
            let kept: Vec<&str> = ids.lines().collect();
            let mut looks: HashMap<&str, CameraLook> = HashMap::new();
            for (i, p) in pics.iter().enumerate().filter(|(_, p)| wanted(p) && kept.contains(&p.id.as_str())) {
                let look = looks.entry(&p.body).or_insert_with(|| {
                    let set: Vec<&Pic> = pics.iter().filter(|q| q.body == p.body && !kept.contains(&q.id.as_str())).collect();
                    if set.is_empty() { prior.clone() } else { teach(set, &prior) }
                });
                if own {
                    done.push((i, halves(&p.m, look), String::new()));
                } else {
                    let (r, ev) = render(look, &p.m, push);
                    done.push((i, r.rgb, format!("ev {ev:+.2} taught by {}", look.photos)));
                }
            }
        }
        "scenes" | "shoots" => {
            let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
            pics.iter().enumerate().filter(|(_, p)| wanted(p)).for_each(|(i, p)| groups.entry(p.body.clone()).or_default().push(i));
            for g in groups.values().filter(|g| g.len() > 1) {
                let folds: Vec<Vec<usize>> = if mode == "scenes" {
                    let n = (num("folds", 6.0) as usize).min(g.len());
                    (0..n).map(|k| g.iter().copied().skip(k).step_by(n).collect()).collect()
                } else {
                    let mut s: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
                    g.iter().for_each(|i| s.entry(&pics[*i].shoot).or_default().push(*i));
                    if s.len() < 2 {
                        continue;
                    }
                    s.into_values().collect()
                };
                for out in folds {
                    let take = num("take", 1e9) as usize;
                    let set: Vec<&Pic> = g.iter().filter(|i| !out.contains(i)).take(take).map(|i| &pics[*i]).collect();
                    let look = teach(set, &prior);
                    for i in out {
                        if own {
                            done.push((i, halves(&pics[i].m, &look), String::new()));
                            continue;
                        }
                        let (r, ev) = render(&look, &pics[i].m, push);
                        done.push((i, r.rgb, format!("ev {ev:+.2} taught by {}", look.photos)));
                    }
                }
            }
        }
        "unseen" => {
            let mut bodies: Vec<String> = pics.iter().filter(|p| wanted(p)).map(|p| p.body.clone()).collect();
            bodies.sort();
            bodies.dedup();
            let n = (num("folds", 6.0) as usize).min(bodies.len());
            for k in 0..n {
                let out: Vec<&String> = bodies.iter().skip(k).step_by(n).collect();
                let look = teach(pics.iter().filter(|p| p.common && !out.contains(&&p.body)).collect(), &CameraLook::plain());
                for (i, p) in pics.iter().enumerate().filter(|(_, p)| out.contains(&&p.body)) {
                    let (r, ev) = render(&look, &p.m, push);
                    done.push((i, r.rgb, format!("ev {ev:+.2}")));
                }
            }
        }
        "alone" => {
            for (i, p) in pics.iter().enumerate().filter(|(_, p)| wanted(p)) {
                done.push((i, halves(&p.m, &prior), String::new()));
            }
        }
        "general" => {
            let look = teach(pics.iter().filter(|p| p.common).collect(), &CameraLook::plain());
            println!("{} photos", look.photos);
            std::fs::write(&a[3], look.to_text()).unwrap();
            return;
        }
        _ => panic!("unknown mode"),
    }
    let mut per: BTreeMap<&str, Vec<[f64; 5]>> = BTreeMap::new();
    for (i, rgb, note) in &done {
        let p = &pics[*i];
        // A black-and-white JPEG says nothing about colour; `mono=1` scores it all the same.
        let coloured = p.m.jpeg.chunks_exact(3).filter(|c| !c[0].is_nan() && (c[0] - c[1]).abs().max((c[2] - c[1]).abs()) > 0.03).count();
        if coloured * 200 < p.m.jpeg.len() / 3 && !key.contains_key("mono") {
            println!("  left out, black-and-white JPEG: {}", p.id);
            continue;
        }
        let s = score(rgb, &p.m.jpeg, p.m.width, p.m.height);
        if key.contains_key("v") {
            println!("  {:<44} {:<14} {:<10} level {:5.2}  dE mean {:5.2} median {:5.2} p90 {:5.2}  flat {:5.2}  {note}", p.id, p.body, p.shoot, s[0], s[1], s[2], s[3], s[4]);
        }
        per.entry(&p.body).or_default().push(s);
        if let Some(d) = key.get("out") {
            save(d, &p.id, "got", p.m.width, p.m.height, rgb.clone());
        }
    }
    let mean = |v: &[[f64; 5]]| [0, 1, 2, 3, 4].map(|k| v.iter().map(|s| s[k]).sum::<f64>() / v.len() as f64);
    let show = |name: &str, v: &[[f64; 5]]| {
        let m = mean(v);
        println!("{name:<16} n {:3}  level {:5.2}  dE mean {:5.2} median {:5.2} p90 {:5.2}  flat level {:5.2}", v.len(), m[0], m[1], m[2], m[3], m[4]);
    };
    if !key.contains_key("quiet") {
        per.iter().for_each(|(b, v)| show(b, v));
    }
    show("ALL", &per.values().flatten().copied().collect::<Vec<_>>());
}

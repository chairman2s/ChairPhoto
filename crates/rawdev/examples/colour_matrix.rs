//! Find a camera's matrix from its own JPEGs, for a body no table knows: `colour_matrix DIR
//! [shoot=NAME] [pull=0.05]` reads pictures prepared by `colour_prep` (`DIR/index.tsv`, `DIR/m/`), whose
//! `.lin` were made with some matrix, and prints the 3×3 to put after that one so that the
//! general look comes closest to the JPEGs; with `shoot=` it learns from that shoot alone and is
//! scored on the others. Rows sum to 1: a grey stays grey.
//! `pull` holds the matrix to the one it starts from: with few photos, start from the row of a
//! sister sensor and pull hard, and believe a fit only if it also helps the shoots it did not see.
//!
//! The general look was taught by many bodies through their own matrices, so what it needs of
//! a new one is a matrix that makes it a camera like them.

use chairphoto_rawdev::colour::{exposure, paint, CameraLook, Matched, Warp};
use chairphoto_rawdev::dump::read_linear;

type M = [[f64; 3]; 3];

fn full(p: &[f64; 6]) -> M {
    [[1.0 - p[0] - p[1], p[0], p[1]], [p[2], 1.0 - p[2] - p[3], p[3]], [p[4], p[5], 1.0 - p[4] - p[5]]]
}

fn moved(m: &Matched, k: &M) -> Matched {
    let linear = m.linear.chunks_exact(3).flat_map(|c| k.map(|r| (r[0] * c[0] as f64 + r[1] * c[1] as f64 + r[2] * c[2] as f64) as f32)).collect();
    Matched { linear, jpeg: m.jpeg.clone(), warp: m.warp, ..*m }
}

/// Mean distance from the JPEG in levels, over the centre; robust: a colour that is far off
/// (a tone the camera changed on its own) counts at most 24 levels.
fn miss(m: &Matched, k: &M) -> f64 {
    let m = moved(m, k);
    let look = CameraLook::general();
    let Some(ev) = exposure(&look, &m) else { return 1e3 };
    let got = paint(&look, &m.linear, ev, m.light);
    let (mut sum, mut n) = (0.0, 0.0);
    for y in m.height / 10..m.height * 9 / 10 {
        for x in m.width / 10..m.width * 9 / 10 {
            let i = (y * m.width + x) * 3;
            if m.jpeg[i].is_nan() {
                continue;
            }
            for c in 0..3 {
                sum += ((got[i + c] as f64) - 255.0 * m.jpeg[i + c] as f64).abs().min(24.0);
                n += 1.0;
            }
        }
    }
    sum / n
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let dir = &a[0];
    let only = a.iter().find_map(|s| s.strip_prefix("shoot="));
    let pull: f64 = a.iter().find_map(|s| s.strip_prefix("pull=")).map_or(0.05, |v| v.parse().unwrap());
    let open = |p: String| read_linear(&mut std::io::BufReader::new(std::fs::File::open(p).unwrap())).unwrap();
    let mut pics: Vec<(String, Matched)> = Vec::new();
    for line in std::fs::read_to_string(format!("{dir}/index.tsv")).unwrap().lines() {
        let f: Vec<&str> = line.split('\t').collect();
        let (l, j) = (open(format!("{dir}/m/{}.lin", f[0])), open(format!("{dir}/m/{}.jpg", f[0])));
        let warp = Warp { zoom: 1.0, dx: 0.0, dy: 0.0, barrel: 0.0 };
        pics.push((f[3].into(), Matched { width: l.width, height: l.height, linear: l.rgb, jpeg: j.rgb, warp, light: f[8].parse().unwrap(), agreement: 0.9 }));
    }
    let shoots: std::collections::BTreeSet<String> = pics.iter().map(|p| p.0.clone()).collect();
    // Every shoot weighs the same, however many pictures it has.
    let cost = |k: &M, of: &dyn Fn(&str) -> bool| -> f64 {
        let per: Vec<f64> = shoots.iter().filter(|s| of(s)).map(|s| {
            let v: Vec<f64> = pics.iter().filter(|p| p.0 == **s).map(|p| miss(&p.1, k)).collect();
            v.iter().sum::<f64>() / v.len() as f64
        }).collect();
        per.iter().sum::<f64>() / per.len() as f64
    };
    let taught = |s: &str| only.is_none_or(|o| o == s);
    let mut p = [0f64; 6];
    let mut best = cost(&full(&p), &taught);
    let start = best;
    let mut step = 0.16;
    while step > 0.004 {
        let mut any = false;
        for i in 0..6 {
            for d in [step, -step] {
                let mut q = p;
                q[i] += d;
                // Without a pull to where it began, colours the photos lack run free.
                let c = cost(&full(&q), &taught) + pull * q.iter().map(|v| v * v).sum::<f64>();
                if c < best - 1e-6 {
                    (p, best, any) = (q, c, true);
                    break;
                }
            }
        }
        if !any {
            step /= 2.0;
        }
    }
    println!("taught by {:?}: {start:.3} -> {:.3} levels", only.unwrap_or("all"), cost(&full(&p), &taught));
    for s in &shoots {
        println!("  {s}: {:.3} -> {:.3}", cost(&full(&[0.0; 6]), &|x| x == s), cost(&full(&p), &|x| x == s));
    }
    println!("{:.4?}", full(&p));
}

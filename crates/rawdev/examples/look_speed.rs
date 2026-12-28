//! How long a photo's look takes to measure, and what it comes to:
//! `cargo run --example look_speed -- STEM OUT [full]`, with `STEM.lin` (or `.full`), `STEM.jpg`
//! and `STEM.light` as core's `fixture_first_picture_costs` writes them under
//! `CHAIRPHOTO_LOOK_DUMP`. Writes the look's text and the picture painted with it to `OUT.*`.

use chairphoto_rawdev::colour::{match_photo, match_photo_rgb8, paint, photo_look, CameraLook, Display};
use chairphoto_rawdev::Linear;
use std::time::Instant;

fn read(path: &str) -> (usize, usize, Vec<u8>) {
    let b = std::fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let n = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as usize;
    (n(0), n(4), b[8..].to_vec())
}

fn floats(b: &[u8]) -> Vec<f32> {
    b.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (stem, out) = (&args[1], &args[2]);
    let which = if args.get(3).is_some_and(|a| a == "full") { "full" } else { "lin" };
    let (w, h, lin) = read(&format!("{stem}.{which}"));
    let linear = Linear { width: w, height: h, rgb: floats(&lin) };
    let (jw, jh, jpg) = read(&format!("{stem}.jpg"));
    let light: f32 = std::fs::read_to_string(format!("{stem}.light")).unwrap().trim().parse().unwrap_or(f32::NAN);
    let rgb8 = std::env::var("LOOK_FLOAT").is_err();
    let mut best = [f64::MAX; 3];
    let mut look = None;
    for _ in 0..5 {
        let t = Instant::now();
        let t1 = t.elapsed().as_secs_f64();
        let mut matched = if rgb8 { match_photo_rgb8(&linear, jw, jh, &jpg).unwrap() } else { match_photo(&linear, &Display { width: jw, height: jh, rgb: jpg.iter().map(|v| *v as f32 / 255.0).collect() }).unwrap() };
        matched.light = light;
        let t2 = t.elapsed().as_secs_f64();
        look = photo_look(&CameraLook::general(), &matched);
        let t3 = t.elapsed().as_secs_f64();
        for (b, v) in best.iter_mut().zip([t1, t2 - t1, t3 - t2]) {
            *b = b.min(v);
        }
    }
    let look = look.expect("a look");
    println!("{which} {w}x{h}: teacher {:.1} ms, match {:.1} ms, look {:.1} ms; baseline {:+.4} EV", best[0] * 1e3, best[1] * 1e3, best[2] * 1e3, look.baseline_ev);
    std::fs::write(format!("{out}.txt"), look.to_text()).unwrap();
    let (_, _, full) = read(&format!("{stem}.full"));
    std::fs::write(format!("{out}.u8"), paint(&look, &floats(&full), 0.0, light)).unwrap();
}

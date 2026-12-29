//! `ingest_speed [MEGAPIXELS]`: what `Readout::normalize` takes on a made-up readout (best of
//! seven), and a sum of what it gave, to compare two builds.
use chairphoto_rawdev::ingest::Readout;

fn main() {
    let mp: usize = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(24);
    let (width, height) = (6000 * mp / 24, 4000);
    let stride = width + 32;
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let samples: Vec<u16> = (0..stride * (height + 16))
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            ((seed >> 40) % 16000) as u16 + if seed % 50 == 0 { 300 } else { 0 }
        })
        .collect();
    let readout = Readout { samples: &samples, stride, left: 12, top: 8, width, height, black: vec![512.0, 513.0, 511.5, 512.25], black_rows: 2, black_cols: 2, white: 16383.0 };
    let mut best = f64::MAX;
    let mut sum = 0f64;
    for _ in 0..7 {
        let t = std::time::Instant::now();
        let out = readout.normalize().unwrap();
        best = best.min(t.elapsed().as_secs_f64());
        sum = out.iter().step_by(101).map(|v| *v as f64).sum();
    }
    println!("normalize {width}x{height}: {:.1} ms, sum {sum:.9}", best * 1e3);
}

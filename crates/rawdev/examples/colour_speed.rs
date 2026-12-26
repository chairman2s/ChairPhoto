//! How long the colour stage takes on a 24-megapixel picture:
//! `cargo run --release --example colour_speed`.

use chairphoto_rawdev::colour::{apply, CameraLook};
use chairphoto_rawdev::Linear;

fn main() {
    let (w, h) = (6000usize, 4000usize);
    let rgb = (0..w * h * 3).map(|i| ((i as u32).wrapping_mul(2_654_435_761) >> 12) as f32 / 1_048_576.0).collect();
    let l = Linear { width: w, height: h, rgb };
    let look = CameraLook::general();
    for _ in 0..3 {
        let t = std::time::Instant::now();
        let d = apply(&look, &l, 0.0, f32::NAN);
        println!("{:.0} ms on {} threads ({:.3})", t.elapsed().as_secs_f64() * 1e3, rayon::current_num_threads(), d.rgb[12345]);
    }
}

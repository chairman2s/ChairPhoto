//! `unpack_speed FILE...`: what unpacking each RAW takes by LibRaw alone and as the app does it,
//! three rounds of each in turn, and whether both give the same.
use chairphoto_core::raw::{decode_mosaic, decode_mosaic_by_libraw};
use std::{path::Path, sync::atomic::AtomicBool, time::Instant};

fn main() {
    let idle = AtomicBool::new(false);
    for file in std::env::args().skip(1) {
        let path = Path::new(&file);
        let mut times = [Vec::new(), Vec::new()];
        for _ in 0..3 {
            let t = Instant::now();
            let a = decode_mosaic_by_libraw(path, &idle, 11).unwrap_or_else(|e| panic!("{file}: {e}"));
            times[0].push(t.elapsed().as_millis());
            let t = Instant::now();
            let b = decode_mosaic(path, &idle, 11).unwrap_or_else(|e| panic!("{file}: {e}"));
            times[1].push(t.elapsed().as_millis());
            let same = a.mosaic.data.iter().map(|v| v.to_bits()).eq(b.mosaic.data.iter().map(|v| v.to_bits()));
            assert!(same && a.info == b.info && a.optics == b.optics, "{file}: not the same");
        }
        println!("{}: LibRaw {:?} ms, now {:?} ms, the same", path.file_name().unwrap_or_default().to_string_lossy(), times[0], times[1]);
    }
}

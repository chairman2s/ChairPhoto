//! `region IN.cpm WHOLE.cpl X Y W H DENOISE [margin grid]...`: the develop of a rectangle against the same
//! rectangle of the whole developed picture (`rawdev IN.cpm WHOLE.cpl 1 0`). Prints the seconds of
//! the frame-wide part, then, with noise removal of strength DENOISE (1 as the whole picture has it, 0 for none: a
//! stand-in made in a moment), per margin and grid the seconds and the largest and mean difference
//! and how many values differ by more than 2e-4.

use chairphoto_rawdev::{dump, region, Options};
use std::fs::File;
use std::io::BufReader;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [input, whole, x, y, w, h, denoise, rest @ ..] = a.as_slice() else {
        return Err("usage: region IN.cpm WHOLE.cpl X Y W H DENOISE [margin grid]...".into());
    };
    let frame = dump::read_mosaic(&mut BufReader::new(File::open(input)?))?;
    let full = dump::read_linear(&mut BufReader::new(File::open(whole)?))?;
    let rect = region::Rect { x: x.parse()?, y: y.parse()?, width: w.parse()?, height: h.parse()? };
    let options = Options { denoise: denoise.parse()? };
    let t = std::time::Instant::now();
    let prepared = region::Whole::new(&frame)?;
    println!("frame-wide {:.3}", t.elapsed().as_secs_f64());
    let pairs: Vec<usize> = rest.iter().map(|v| v.parse()).collect::<Result<_, _>>()?;
    let pairs = if pairs.is_empty() { vec![region::MARGIN, region::GRID] } else { pairs };
    for p in pairs.chunks(2) {
        let t = std::time::Instant::now();
        let got = prepared.develop_within(rect, p[0], p[1], &options, &|| false)?;
        let s = t.elapsed().as_secs_f64();
        let (mut most, mut sum, mut over) = (0f64, 0f64, 0usize);
        for yy in 0..rect.height {
            let want = &full.rgb[((rect.y + yy) * full.width + rect.x) * 3..][..rect.width * 3];
            for (a, b) in got.rgb[yy * rect.width * 3..][..rect.width * 3].iter().zip(want) {
                let d = (f64::from(*a) - f64::from(*b)).abs();
                most = most.max(d);
                sum += d;
                over += usize::from(d > 2e-4);
            }
        }
        println!("margin {:4} grid {:4}: {s:.3} s  max {most:.2e} mean {:.2e} over 2e-4: {over} of {}", p[0], p[1], sum / got.rgb.len() as f64, got.rgb.len());
    }
    Ok(())
}

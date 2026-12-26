//! Prepare pictures for `colour_score`: `colour_prep DIR` aligns every `DIR/small/<id>.lin`
//! (scene-linear) with its `<id>.jpg_` (camera JPEG), trims to what both show, and writes the
//! pair, and `<id>.base` when present, to `DIR/m/`. All files are `CPL1` dumps.

use chairphoto_rawdev::colour::{match_photo, Display};
use chairphoto_rawdev::dump::{read_linear, write_linear};
use chairphoto_rawdev::Linear;
use std::path::Path;

fn load(p: &Path) -> std::io::Result<Linear> {
    read_linear(&mut std::io::BufReader::new(std::fs::File::open(p)?))
}

fn main() {
    let dir = std::env::args().nth(1).expect("usage: colour_prep DIR");
    let (from, to) = (Path::new(&dir).join("small"), Path::new(&dir).join("m"));
    std::fs::create_dir_all(&to).unwrap();
    let mut ids: Vec<String> = std::fs::read_dir(&from)
        .unwrap()
        .filter_map(|e| e.unwrap().file_name().to_str().and_then(|n| n.strip_suffix(".json")).map(String::from))
        .collect();
    ids.sort();
    for id in ids {
        if to.join(format!("{id}.lin")).exists() {
            continue;
        }
        let lin = load(&from.join(format!("{id}.lin"))).unwrap();
        let j = load(&from.join(format!("{id}.jpg_"))).unwrap();
        let m = match match_photo(&lin, &Display { width: j.width, height: j.height, rgb: j.rgb }) {
            Ok(m) => m,
            Err(e) => {
                println!("{id} {e}");
                continue;
            }
        };
        // The largest centred frame, by the shape of the overlap, where the JPEG reaches.
        let ok = |x: usize, y: usize| !m.jpeg[(y * m.width + x) * 3].is_nan();
        let (cx, cy) = (m.width / 2, m.height / 2);
        let x0 = (0..cx).find(|x| ok(*x, cy)).unwrap_or(cx);
        let x1 = (cx..m.width).rev().find(|x| ok(*x, cy)).unwrap_or(cx) + 1;
        let y0 = (0..cy).find(|y| ok(cx, *y)).unwrap_or(cy);
        let y1 = (cy..m.height).rev().find(|y| ok(cx, *y)).unwrap_or(cy) + 1;
        let crop = |v: &[f32]| Linear {
            width: x1 - x0,
            height: y1 - y0,
            rgb: (y0..y1).flat_map(|y| v[(y * m.width + x0) * 3..(y * m.width + x1) * 3].to_vec()).collect(),
        };
        let save = |name: &str, l: &Linear| write_linear(&mut std::io::BufWriter::new(std::fs::File::create(to.join(format!("{id}.{name}"))).unwrap()), l).unwrap();
        if let Ok(b) = load(&from.join(format!("{id}.base"))) {
            // Through the same shrinking; the JPEG argument is not used for it.
            if let Ok(s) = match_photo(&b, &Display { width: b.width, height: b.height, rgb: b.rgb.clone() }) {
                save("base", &crop(&s.linear));
            }
        }
        save("lin", &crop(&m.linear));
        save("jpg", &crop(&m.jpeg));
        println!("{id} agreement {:.3} {:.4?} {}x{}", m.agreement, m.warp, x1 - x0, y1 - y0);
        std::fs::write(to.join(format!("{id}.agree")), format!("{}", m.agreement)).unwrap();
    }
}

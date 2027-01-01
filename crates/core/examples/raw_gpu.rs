//! Try engine 3 on this computer's graphics card: the times of its stages, how far its picture
//! lies from the processor's, and a plain word on whether it works (docs/editing.md "On the
//! graphics card").
//!
//! ```bash
//! cargo run --release -p chairphoto-core --features raw-gpu --example raw_gpu -- PHOTO...
//! ```
//!
//! Without a photo it develops two made-up ones, of 24 and of 67 megapixels, as noisy as at a high
//! ISO. It reads the photos and writes nothing. `--any` also takes a program that plays a graphics
//! card, which shows whether the picture is right and nothing about speed; it then does the
//! middle of each photo, with `--wide` a strip from edge to edge, as high as
//! such a program can hold. `--revision 10` draws as that revision of the engine did; without it the newest
//! draws, as it does for a new edit.
//!
//! After the times it shows where they go, from one more develop with the card's own clock read
//! around every program: that one is slower than the others. And for each photo it tries the ways
//! there are to run the program that takes the longest (`gpu::WAYS`): which is the soonest only a
//! real card can tell.

use chairphoto_core::raw::decode_mosaic;
use chairphoto_rawdev::gpu::{apart, name_of, Apart, Gpu, Look, Pick, Way, KINDS, WAYS};
use chairphoto_rawdev::{develop_told, develop_told_on, fringe, sharpen, Cfa, Linear, Mosaic, Options, OLDEST, REVISION};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// Times each photo is developed on the card; the best is told, as for the processor.
const ROUNDS: usize = 3;

fn main() -> std::process::ExitCode {
    let mut files: Vec<String> = std::env::args().skip(1).collect();
    let any = files.iter().any(|a| a == "--any");
    let wide = files.iter().any(|a| a == "--wide");
    files.retain(|a| a != "--any" && a != "--wide");
    let mut revision = Some(REVISION);
    if let Some(i) = files.iter().position(|a| a == "--revision") {
        revision = files.get(i + 1).and_then(|r| r.parse().ok()).filter(|r| chairphoto_rawdev::draws(*r));
        files.drain(i..files.len().min(i + 2));
    }
    let Some(revision) = revision else {
        eprintln!("--revision takes a number from {OLDEST} to {REVISION}");
        return std::process::ExitCode::from(2);
    };
    match run(&files, revision, if any { Pick::Any } else { Pick::Card }, wide) {
        Ok(()) => {
            println!("\nIT WORKS: every picture was drawn by the graphics card and matches the processor's.");
            std::process::ExitCode::SUCCESS
        }
        Err(why) => {
            println!("\nIT DOES NOT WORK: {why}\nChairPhoto would develop on the processor instead; no picture is lost or wrong by it.");
            std::process::ExitCode::FAILURE
        }
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// Why the processor made a picture.
fn why(gpu: &Gpu) -> String {
    gpu.fault().or_else(|| gpu.lacked()).unwrap_or_else(|| "the processor made the picture".into())
}

fn run(files: &[String], revision: u32, pick: Pick, wide: bool) -> Result<(), String> {
    println!("Graphics card: {}", name_of(pick).ok_or("Vulkan names no graphics card. On NVIDIA the driver's Vulkan part must be installed (try `vulkaninfo --summary`).")?);
    let t = Instant::now();
    let gpu = Gpu::open(pick)?;
    gpu.prove(&Cfa::Bayer([0, 1, 1, 2]), revision).ok_or_else(|| format!("the small test photo failed: {}", why(&gpu)))?;
    println!("Ready after {:.0} ms, a test photo included (the first time ever takes longest).", ms(t.elapsed()));
    println!("RAW engine revision {revision}.");
    println!("Processor: {} threads.", std::thread::available_parallelism().map_or(1, |n| n.get()));
    if files.is_empty() {
        for (w, h) in [(6000, 4000), (9984, 6656)] {
            let frame = made_up(w, h);
            try_one(&gpu, "made-up photo", &if gpu.is_software() { middle(&frame, wide) } else { frame }, None, revision)?;
        }
    }
    for file in files {
        let raw = decode_mosaic(Path::new(file), &AtomicBool::new(false), revision).map_err(|e| format!("{file} cannot be read: {e}"))?;
        if matches!(raw.mosaic.cfa, Cfa::XTrans(_)) {
            println!("\n{file}: Fuji X-Trans photos are always developed on the processor; left out.");
            continue;
        }
        // A program that plays a card would take minutes for all of it.
        let frame = if gpu.is_software() { middle(&raw.mosaic, wide) } else { raw.mosaic };
        try_one(&gpu, file, &frame, raw.optics, revision)?;
    }
    Ok(())
}

/// The middle of a frame, 2400 x 1584 where it is larger, or a strip from edge to edge.
fn middle(m: &Mosaic, wide: bool) -> Mosaic {
    // Mesa's gives 128 MB in one piece, and a picture takes 8 bytes per pixel.
    let (across, down) = if wide { (m.width, 16_600_000 / m.width / 12 * 12) } else { (2400, 1584) };
    // Whole periods of both filter patterns.
    let part = |n: usize, most: usize| if n > most { ((n - most) / 12 * 6, most) } else { (0, n) };
    let ((x, w), (y, h)) = (part(m.width, across), part(m.height, down));
    let data = (y..y + h).flat_map(|r| &m.data[r * m.width + x..][..w]).copied().collect();
    Mosaic { width: w, height: h, data, camera: format!("{}, its middle", m.camera), ..*m }
}

fn try_one(gpu: &Gpu, name: &str, frame: &Mosaic, optics: Option<sharpen::Optics>, revision: u32) -> Result<(), String> {
    let options = Options::of(revision);
    println!("\n{name}: {} x {}, {:.1} megapixels, {}", frame.width, frame.height, (frame.width * frame.height) as f64 / 1e6, frame.camera);
    let mut best: Option<(Duration, Vec<(&'static str, Duration)>)> = None;
    let (mut picture, mut lacked) = (None, None);
    let (mut work, mut taken) = (gpu.moved(), gpu.taken());
    for _ in 0..if gpu.is_software() { 1 } else { ROUNDS } {
        let t = Instant::now();
        let there = develop_told_on(gpu, frame, &options, optics, &|| false)?;
        let took = t.elapsed();
        if !there.on_card {
            return Err(why(gpu));
        }
        // A stage that comes back between others is one stage.
        let mut laps: Vec<(&str, Duration)> = Vec::new();
        for (stage, took) in gpu.laps() {
            match laps.iter_mut().find(|l| l.0 == stage) {
                Some(l) => l.1 += took,
                None => laps.push((stage, took)),
            }
        }
        (work, taken) = (gpu.moved(), gpu.taken());
        if best.as_ref().is_none_or(|b| took < b.0) {
            best = Some((took, laps));
        }
        picture = Some(there);
        lacked = gpu.lacked();
    }
    let (card, laps) = best.ok_or("nothing was developed")?;
    gpu.watch(true);
    let t = Instant::now();
    let watched = develop_told_on(gpu, frame, &options, optics, &|| false);
    let slow = t.elapsed();
    gpu.watch(false);
    let look = gpu.look();
    (gpu.laps(), gpu.moved(), gpu.taken());
    if !watched?.on_card {
        return Err(why(gpu));
    }
    let mut alone = Duration::MAX;
    let mut plain = None;
    for _ in 0..if gpu.is_software() { 1 } else { 2 } {
        let t = Instant::now();
        plain = Some(develop_told(frame, &options, optics, &|| false)?);
        alone = alone.min(t.elapsed());
    }
    for (stage, took) in &laps {
        println!("  {:<34}{:8.1} ms", if *stage == "test photo" { "test photo, beside the last step".into() } else { format!("{stage}, on the card") }, ms(*took));
    }
    println!("  {:<34}{:8.1} ms", "the other steps, on the processor", ms(card.saturating_sub(laps.iter().map(|l| l.1).sum())));
    println!("  {:<34}{:8.1} ms", "whole develop with the card", ms(card));
    println!("  (counted: {:.0} thousand million operations on the card, {:.0} MB to it, {:.0} MB back)", work.operations / 1e9, work.there as f64 / 1e6, work.back as f64 / 1e6);
    if let Some(less) = lacked {
        println!("  The memory was scarce, so the photo was drawn with less of it, which takes longer: {less}");
    }
    println!("  The most of the card's memory at once, as we count it and as the allocator had it from the system (the driver takes more for itself, which neither sees):");
    for t in &taken {
        println!("  {:>43.0} MB, {:.0} MB  {}", t.counted as f64 / 1e6, t.reserved as f64 / 1e6, t.stage);
    }
    println!("  {:>43.0} MB, {:.0} MB  in all", taken.iter().map(|t| t.counted).max().unwrap_or(0) as f64 / 1e6, taken.iter().map(|t| t.reserved).max().unwrap_or(0) as f64 / 1e6);
    println!("  {:<34}{:8.1} ms, {:.1} times as long", "whole develop on the processor", ms(alone), alone.as_secs_f64() / card.as_secs_f64());
    show(&look, slow);
    let first = picture.as_ref().ok_or("nothing was developed")?;
    let ways = ways(gpu, frame, &options, optics, &first.picture);
    gpu.go(Way::default());
    ways?;
    let (mut a, mut b) = plain.zip(picture).ok_or("nothing was developed")?;
    let t = Instant::now();
    sharpen::run(&mut a.picture, &a.capture, 1.0);
    println!("  {:<34}{:8.1} ms, after either", "sharpening, on the processor", ms(t.elapsed()));
    sharpen::run(&mut b.picture, &b.capture, 1.0);
    let Apart { most, mean, one, more, .. } = apart(&a.picture, &b.picture, frame.wb, 0.0);
    println!("  Difference in levels of 0 to 255: {most} at most, {mean:.6} in the mean; {:.4} % of values are 1 off, {:.4} % more.", one * 100.0, more * 100.0);
    if revision >= 11 {
        let half = 0.5 * (frame.width as f64).hypot(frame.height as f64);
        let pixels = |part: Option<fringe::Part>| part.map_or("left alone".into(), |p| format!("{:+.4} pixels in the corners, {:.4} of its way", p.law.at(1.0), p.share));
        println!("  Red moved onto green: {} with the card, {} without; blue: {} with it, {} without (corners {half:.0} pixels from the middle).", pixels(b.moved.red), pixels(a.moved.red), pixels(b.moved.blue), pixels(a.moved.blue));
    }
    // One value in a hundred thousand may sit on a tie: between two patches as good as equal, or
    // (from revision 11 on) between the two directions the shift may read green along. It is as
    // right either way, and a few levels apart.
    if most > 24 || more > 1e-5 || mean > 0.01 {
        return Err(format!("the picture of {name} lies too far from the processor's"));
    }
    Ok(())
}

/// Develop the same in every way the groups can be made, in turns and in another order each
/// round, so that no way has a warmer card; `usual` is the picture of the way that is taken.
fn ways(gpu: &Gpu, frame: &Mosaic, options: &Options, optics: Option<sharpen::Optics>, usual: &Linear) -> Result<(), String> {
    println!("  The ways to make the groups (whole develop, best of {ROUNDS}; the program by the card's clock, best of 2):");
    let mut best = WAYS.map(|_| (Duration::MAX, Duration::MAX));
    let software = gpu.is_software();
    for round in 0..if software { 1 } else { ROUNDS + 2 } {
        // With the clock in the first two rounds: they also have the programs translated.
        let watch = round < 2;
        for turn in 0..WAYS.len() {
            // Each is once first, once in the middle and once last of every three rounds: the
            // last one of a round was ahead wherever it always was the same.
            let at = (round + (WAYS.len() - 1) * turn) % WAYS.len();
            let (way, (whole, program)) = (WAYS[at], &mut best[at]);
            gpu.go(way);
            gpu.watch(watch);
            let t = Instant::now();
            let there = develop_told_on(gpu, frame, options, optics, &|| false);
            let took = t.elapsed();
            gpu.watch(false);
            let there = there?;
            let look = gpu.look();
            (gpu.laps(), gpu.moved(), gpu.taken());
            if !there.on_card {
                return Err(why(gpu));
            }
            if watch {
                let own = format!("{}: ", way.name());
                *program = look.programs().iter().filter(|p| p.0.starts_with(&own)).map(|p| p.1).sum::<Duration>().min(*program);
                let Apart { most, mean, more, .. } = apart(usual, &there.picture, frame.wb, 0.0);
                if most > 24 || more > 1e-5 || mean > 0.01 {
                    return Err(format!("{way:?} gives another picture: {most} levels at most, {mean:.6} in the mean"));
                }
            }
            if !watch || software {
                *whole = took.min(*whole);
            }
        }
    }
    for (way, (whole, program)) in WAYS.into_iter().zip(best) {
        println!("    {:>18.1} ms whole, {:.1} ms the program  {way:?}{}", ms(whole), ms(program), if way == Way::default() { ", the one taken" } else { "" });
    }
    Ok(())
}

/// Where the time of a picture went.
fn show(look: &Look, whole: Duration) {
    println!("  Where the time goes, with the card's clock read around every program ({:.0} ms this time):", ms(whole));
    // The same step comes once for each part of a picture.
    let mut steps: Vec<(&str, Duration, Duration, usize)> = Vec::new();
    for s in &look.steps {
        match steps.iter_mut().find(|t| t.0 == s.what) {
            Some(t) => (t.2, t.3) = (t.2 + (s.to - s.from), t.3 + 1),
            None => steps.push((&s.what, s.from, s.to - s.from, 1)),
        }
    }
    steps.sort_by_key(|s| s.1);
    println!("    The processor's steps, some side by side (when the first began, how long in all):");
    for (what, from, took, times) in steps {
        println!("    {:>9.1}{:9.1} ms  {what}{}", ms(from), ms(took), if times > 1 { format!(", {times} times") } else { String::new() });
    }
    println!("    The processor on the card's behalf ({} pieces of work, {} runs of programs):", look.pieces, look.runs);
    for ((_, what), (took, times)) in KINDS.iter().zip(look.spent) {
        println!("    {:18.1} ms  {what}, {times} times", ms(took));
    }
    if look.card.is_empty() {
        println!("    This card has no clock to read.");
        return;
    }
    println!("    The card's programs:");
    for (what, took, times) in look.programs() {
        println!("    {:18.1} ms  {what}, {times} times", ms(took));
    }
    let (all, idle, gaps) = look.gaps();
    println!("    From its first program to its last {:.1} ms, of which it ran none for {:.1} ms (copies count as none). The longest gaps:", ms(all), ms(idle));
    for g in gaps {
        println!("    {:>9.1}{:9.1} ms  {}", ms(g.from), ms(g.to - g.from), g.what);
    }
}

/// A frame of `w` x `h` with slopes, edges and fine texture, and noise as at a high ISO.
fn made_up(w: usize, h: usize) -> Mosaic {
    let cfa = Cfa::Bayer([0, 1, 1, 2]);
    let wb = [2.0, 1.0, 1.5];
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut dice = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 40) as f32 / (1u64 << 24) as f32
    };
    let mut data = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            let (fx, fy, c) = (x as f32, y as f32, cfa.at(x, y));
            let slope = 0.004 + 0.2 * (fx / w as f32).powi(2);
            let edge = if (x / 251 + y / 173) % 2 == 0 { 0.4 } else { 1.0 };
            let weave = 1.0 + 0.4 * (fx * 0.7).sin() * (fy * 0.5).cos() * (fy / h as f32);
            let v = slope * edge * weave * [0.8, 1.0, 0.6][c] / wb[c];
            let bell = (0..4).map(|_| dice()).sum::<f32>() * 1.732 - 3.464;
            data.push((v + bell * (0.002 * v + 4e-6).sqrt()).min(1.0));
        }
    }
    let cam_to_srgb = [[1.6, -0.5, -0.1], [-0.2, 1.5, -0.3], [0.0, -0.5, 1.5]];
    Mosaic { width: w, height: h, data, cfa, wb, cam_to_srgb, iso: Some(12800.0), camera: "no camera".into() }
}

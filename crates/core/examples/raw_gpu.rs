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
//! middle of each photo, with `--wide` a strip of it from edge to edge.

use chairphoto_core::raw::decode_mosaic;
use chairphoto_rawdev::gpu::{apart, name_of, Apart, Gpu, Pick};
use chairphoto_rawdev::{develop_measured, develop_measured_on, sharpen, Cfa, Mosaic, Options};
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
    match run(&files, if any { Pick::Any } else { Pick::Card }, if wide { usize::MAX } else { 2400 }) {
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

fn run(files: &[String], pick: Pick, across: usize) -> Result<(), String> {
    println!("Graphics card: {}", name_of(pick).ok_or("Vulkan names no graphics card. On NVIDIA the driver's Vulkan part must be installed (try `vulkaninfo --summary`).")?);
    let t = Instant::now();
    let gpu = Gpu::open(pick)?;
    let xtrans = Cfa::XTrans([[1, 1, 0, 1, 1, 2], [1, 1, 2, 1, 1, 0], [2, 0, 1, 0, 2, 1], [1, 1, 2, 1, 1, 0], [1, 1, 0, 1, 1, 2], [0, 2, 1, 2, 0, 1]]);
    for (name, cfa) in [("Bayer", Cfa::Bayer([0, 1, 1, 2])), ("X-Trans", xtrans)] {
        gpu.prove(&cfa).ok_or_else(|| format!("the small test photo ({name}) failed: {}", gpu.fault().unwrap_or_default()))?;
    }
    println!("Ready after {:.0} ms, two test photos included (the first time ever takes longest).", ms(t.elapsed()));
    println!("Processor: {} threads.", std::thread::available_parallelism().map_or(1, |n| n.get()));
    if files.is_empty() {
        for (w, h) in [(6000, 4000), (9984, 6656)] {
            let frame = made_up(w, h);
            try_one(&gpu, "made-up photo", &if gpu.is_software() { middle(&frame, across) } else { frame }, None)?;
        }
    }
    for file in files {
        let raw = decode_mosaic(Path::new(file), &AtomicBool::new(false)).map_err(|e| format!("{file} cannot be read: {e}"))?;
        // A program that plays a card would take minutes for all of it.
        let frame = if gpu.is_software() { middle(&raw.mosaic, across) } else { raw.mosaic };
        try_one(&gpu, file, &frame, raw.optics)?;
    }
    Ok(())
}

/// The middle of a frame, `across` x 1584 where it is larger.
fn middle(m: &Mosaic, across: usize) -> Mosaic {
    // Whole periods of both filter patterns.
    let part = |n: usize, most: usize| if n > most { ((n - most) / 12 * 6, most) } else { (0, n) };
    let ((x, w), (y, h)) = (part(m.width, across), part(m.height, 1584));
    let data = (y..y + h).flat_map(|r| &m.data[r * m.width + x..][..w]).copied().collect();
    Mosaic { width: w, height: h, data, camera: format!("{}, its middle", m.camera), ..*m }
}

fn try_one(gpu: &Gpu, name: &str, frame: &Mosaic, optics: Option<sharpen::Optics>) -> Result<(), String> {
    let options = Options::default();
    println!("\n{name}: {} x {}, {:.1} megapixels, {}", frame.width, frame.height, (frame.width * frame.height) as f64 / 1e6, frame.camera);
    let mut best: Option<(Duration, Vec<(&'static str, Duration)>)> = None;
    let mut picture = None;
    let mut moved = gpu.moved();
    for _ in 0..if gpu.is_software() { 1 } else { ROUNDS } {
        let t = Instant::now();
        let (there, about, on_card) = develop_measured_on(gpu, frame, &options, optics, &|| false)?;
        let took = t.elapsed();
        if !on_card {
            return Err(gpu.fault().unwrap_or_else(|| "the processor made the picture".into()));
        }
        // A stage that comes back between others is one stage.
        let mut laps: Vec<(&str, Duration)> = Vec::new();
        for (stage, took) in gpu.laps() {
            match laps.iter_mut().find(|l| l.0 == stage) {
                Some(l) => l.1 += took,
                None => laps.push((stage, took)),
            }
        }
        moved = gpu.moved();
        if best.as_ref().is_none_or(|b| took < b.0) {
            best = Some((took, laps));
        }
        picture = Some((there, about));
    }
    let (card, laps) = best.ok_or("nothing was developed")?;
    let mut alone = Duration::MAX;
    let mut plain = None;
    for _ in 0..if gpu.is_software() { 1 } else { 2 } {
        let t = Instant::now();
        plain = Some(develop_measured(frame, &options, optics, &|| false)?);
        alone = alone.min(t.elapsed());
    }
    for (stage, took) in &laps {
        println!("  {:<34}{:8.1} ms", if *stage == "test photo" { "the test photo after it".into() } else { format!("{stage}, on the card") }, ms(*took));
    }
    println!("  {:<34}{:8.1} ms", "the other steps, on the processor", ms(card.saturating_sub(laps.iter().map(|l| l.1).sum())));
    println!("  {:<34}{:8.1} ms", "whole develop with the card", ms(card));
    println!("  (counted: {:.0} thousand million operations on the card, {:.0} MB to it, {:.0} MB back; at most {:.0} MB of its memory at once)", moved.operations / 1e9, moved.there as f64 / 1e6, moved.back as f64 / 1e6, moved.memory as f64 / 1e6);
    println!("  {:<34}{:8.1} ms, {:.1} times as long", "whole develop on the processor", ms(alone), alone.as_secs_f64() / card.as_secs_f64());
    let ((mut a, about_a), (mut b, about_b)) = plain.zip(picture).ok_or("nothing was developed")?;
    let t = Instant::now();
    sharpen::run(&mut a, &about_a, 1.0);
    println!("  {:<34}{:8.1} ms, after either", "sharpening, on the processor", ms(t.elapsed()));
    sharpen::run(&mut b, &about_b, 1.0);
    let Apart { most, mean, one, more, .. } = apart(&a, &b, frame.wb, 0.0);
    println!("  Difference in levels of 0 to 255: {most} at most, {mean:.6} in the mean; {:.4} % of values are 1 off, {:.4} % more.", one * 100.0, more * 100.0);
    // One value in a hundred thousand may sit where two patches are as good as equal.
    if most > 4 || more > 1e-5 || mean > 0.01 {
        return Err(format!("the picture of {name} lies too far from the processor's"));
    }
    Ok(())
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

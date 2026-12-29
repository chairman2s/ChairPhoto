//! A merged burst's working image (docs/editing.md "Merging a burst"): several RAWs of one
//! moment through `chairphoto_rawdev::develop_burst_measured`, kept in the decode cache like any
//! engine-3 develop.
//!
//! The record names every frame by its photo's UUID and its file's SHA-256
//! ([`RawSettings::burst`]). So the version is either the picture that was saved — from the
//! cache, or merged again from the very same files — or an error that says which frame is missing
//! or changed. It never becomes the picture of one frame.

use super::cache::FloatDecode;
use super::engine3;
use crate::app::{with_catalog_as, AppState, CatalogIdentity};
use crate::develop_source::{burst_frames, BurstFrame, FrameAt, RawSettings};
use crate::raw::{MosaicError, RawMosaic};
use chairphoto_rawdev::burst::Report;
use chairphoto_rawdev::ingest;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// The frames of the burst `edit_json` was merged from, where the open catalog has them — on
/// storage known to be away, nowhere. None when another catalog is open by now.
pub(crate) fn frames_as(state: &AppState, catalog: CatalogIdentity, edit_json: &str) -> Vec<FrameAt> {
    let mut frames = with_catalog_as(state, catalog, |c| Ok(burst_frames(c, edit_json))).unwrap_or_default();
    for f in &mut frames {
        f.places.retain(|p| p.volume_id.is_none_or(|v| state.volume_health.reachable(v) != Some(false)));
    }
    frames
}

/// How a frame's sensor data is read for an engine revision: [`crate::raw::decode_mosaic`], but
/// for tests.
pub(crate) type Read<'a> = dyn Fn(&Path, &AtomicBool, u32) -> Result<RawMosaic, MosaicError> + 'a;

/// A burst merged just now.
pub(crate) struct Made {
    pub decode: FloatDecode,
    pub report: Report,
    /// `chairphoto_rawdev::Developed::needed`.
    pub needed: Vec<usize>,
}

/// Merge the files at `paths`. `step` is told each frame as it is about to be read, then
/// `paths.len()` when the merge itself begins.
pub(crate) fn develop(
    paths: &[PathBuf],
    reference: Option<usize>,
    settings: &RawSettings,
    abort: &AtomicBool,
    read: &Read,
    step: &dyn Fn(usize),
) -> Result<Made, MosaicError> {
    let stopped = || MosaicError::Failed("decode aborted".into());
    let (mut frames, mut about) = (Vec::with_capacity(paths.len()), Vec::with_capacity(paths.len()));
    let mut lenses = Vec::with_capacity(paths.len());
    for (i, path) in paths.iter().enumerate() {
        if abort.load(Ordering::Relaxed) {
            return Err(stopped());
        }
        step(i);
        let RawMosaic { mosaic, info, optics } = read(path, abort, settings.rev)?;
        let clipped = ingest::pack_bits(&ingest::clipped(&mosaic.data, mosaic.width, mosaic.height));
        if i == 0 {
            // Now the size is known, and only one frame is in memory.
            room_for(paths.len(), mosaic.width * mosaic.height, available()).map_err(MosaicError::Failed)?;
        }
        frames.push(mosaic);
        about.push((info, clipped));
        lenses.push(optics);
    }
    step(paths.len());
    let stop = || abort.load(Ordering::Relaxed);
    let options = engine3::options(settings);
    let made = chairphoto_rawdev::develop_burst_measured(frames, reference, &options, &lenses, &stop)
        .map_err(|e| if stop() { stopped() } else { MosaicError::Unsupported(e) })?;
    let (info, clipped) = about.swap_remove(made.report.reference);
    Ok(Made { decode: engine3::decode_of(info, clipped, made.picture, made.capture)?, report: made.report, needed: made.needed })
}

/// Merge a saved burst again: the photo at `path`, whose version it is, and the other frames
/// wherever they are, each only if its file is still the one that was merged.
pub(crate) fn again(path: &Path, settings: &RawSettings, frames: &[FrameAt], abort: &AtomicBool, read: &Read) -> Result<FloatDecode, MosaicError> {
    let files = settings.burst.iter().enumerate().map(|(i, frame)| {
        let mut places: Vec<&Path> = if i == 0 { vec![path] } else { Vec::new() };
        places.extend(frames.get(i).iter().flat_map(|f| &f.places).map(|p| p.path.as_path()));
        the_same(frame, &places, abort)
    });
    let files = files.collect::<Result<Vec<_>, _>>().map_err(MosaicError::Failed)?;
    Ok(develop(&files, Some(0), settings, abort, read, &|_| {})?.decode)
}

/// The first of `places` that holds `frame`'s file as it was.
fn the_same(frame: &BurstFrame, places: &[&Path], abort: &AtomicBool) -> Result<PathBuf, String> {
    let mut found = false;
    for place in places.iter().filter(|p| p.is_file()) {
        if abort.load(Ordering::Relaxed) {
            return Err("decode aborted".into());
        }
        found = true;
        if crate::catalog::sha256_file(place).is_ok_and(|h| h == frame.sha256) {
            return Ok(place.to_path_buf());
        }
    }
    let name = &frame.name;
    Err(match found {
        true => format!("{name} has changed since this version was merged from it, so the version cannot be shown as it was made"),
        false => format!("{name} cannot be found, and this version was merged from it, so the version cannot be shown as it was made"),
    })
}

/// Memory a merge needs at its highest, in bytes per photosite: for the picture, and for every
/// frame. From the peaks of whole merges (`a_real_burst_merges_and_comes_back_the_same`): 74 and
/// 84 for 2 and 4 frames of 42 MP Bayer, 131 for 8 of 24 MP, 140 for 10 of 12 MP, and 84, 100 and
/// 123 for 2, 4 and 8 of 16 MP X-Trans. The engine's own example took 148 for 8.
const PER_PICTURE: usize = 72;
const PER_FRAME: usize = 10;
/// Left for everything else on the computer, this app included.
const SPARE: u64 = 1 << 30;

/// Refuse a merge that would not fit into `available` bytes. Unknown is not a reason to.
pub(crate) fn room_for(frames: usize, photosites: usize, available: Option<u64>) -> Result<(), String> {
    let need = (photosites * (PER_PICTURE + PER_FRAME * frames)) as u64;
    match available {
        Some(free) if free < need + SPARE => {
            let gb = |b: u64| b as f64 / (1u64 << 30) as f64;
            Err(format!(
                "Merging {frames} frames of {:.0} megapixels needs about {:.1} GB of free memory, and {:.1} GB is free. Close other programs or merge fewer frames.",
                photosites as f64 / 1e6,
                gb(need + SPARE),
                gb(free)
            ))
        }
        _ => Ok(()),
    }
}

/// Memory that programs can still get, where the system says so (Linux).
pub(crate) fn available() -> Option<u64> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = info.lines().find_map(|l| l.strip_prefix("MemAvailable:"))?;
    line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok().map(|kb| kb * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_merge_that_does_not_fit_is_refused_with_the_numbers() {
        let mp40 = 40_000_000;
        assert_eq!(room_for(5, mp40, None), Ok(()), "unknown is no reason to refuse");
        assert_eq!(room_for(5, mp40, Some(64 << 30)), Ok(()));
        let e = room_for(5, mp40, Some(4 << 30)).unwrap_err();
        assert!(e.contains("5 frames of 40 megapixels") && e.contains("4.0 GB is free"), "{e}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_system_says_what_is_free() {
        assert!(available().is_some_and(|b| b > 1 << 20));
    }

    /// A real burst, `CHAIRPHOTO_BURST=<folder of its RAWs>`: what was used, how long it took and
    /// how much memory, against what [`room_for`] asks; merged again from the frames it needed it
    /// is the same picture.
    #[test]
    fn a_real_burst_merges_and_comes_back_the_same() {
        let Ok(dir) = std::env::var("CHAIRPHOTO_BURST") else {
            println!("SKIPPED: a_real_burst_merges_and_comes_back_the_same — set CHAIRPHOTO_BURST");
            return;
        };
        let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).filter(|p| crate::scanner::is_raw(p)).collect();
        files.sort();
        let idle = AtomicBool::new(false);
        let t = std::time::Instant::now();
        let made = develop(&files, None, &engine3::new_settings(), &idle, &crate::raw::decode_mosaic, &|_| {}).unwrap_or_else(|e| panic!("{e}"));
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let peak = status.lines().find_map(|l| l.strip_prefix("VmHWM:")).unwrap_or("unknown").trim();
        let pixels = made.decode.info.width as usize * made.decode.info.height as usize;
        let asked = pixels * (PER_PICTURE + PER_FRAME * files.len()) / 1024;
        println!("{} frames of {:.1} MP in {:.1?}, peak {peak}, asked {asked} kB; {:?}", files.len(), pixels as f64 / 1e6, t.elapsed(), made.report);
        let again: Vec<_> = made.needed.iter().map(|&i| files[i].clone()).collect();
        if again.len() > 1 {
            let again = develop(&again, Some(0), &engine3::new_settings(), &idle, &crate::raw::decode_mosaic, &|_| {}).unwrap_or_else(|e| panic!("{e}"));
            assert!(again.decode.half == made.decode.half && again.decode.clipped == made.decode.clipped, "another picture");
            assert_eq!(again.decode.capture, made.decode.capture);
        }
    }
}

//! Sony's compressed files, unpacked by `chairphoto_rawdev::unpack` on every core where LibRaw
//! takes one: lossless compressed (A7R V, A7 IV and others, and the A7R VI), and the lossy ARW 6
//! of the A7R VI.
//!
//! LibRaw opens the file as ever and says what it is, which decoder it would take for it and
//! how large the readout is. Where the file itself then says the same, and every part of its
//! data is what the decoder knows, the values come from here. **Anything else is LibRaw's**: the
//! answer is `None`, and the file goes the way it always went, damaged ones included.

use super::ffi;
use crate::lens::tiff::Tiff;
use chairphoto_rawdev::unpack::{arw6, lossless};
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::ffi::CStr;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// What one `read` of the file asks for. Several run side by side.
const PIECE: usize = 4 << 20;
/// More than any such file has; a length beyond it is damage.
const MOST_BYTES: u64 = 1 << 30;

/// The sensor's values, raw_width × raw_height, or `None` when LibRaw has to unpack the file (also
/// when `abort` came first). On success the handle states the black level as after
/// `libraw_unpack`; nothing else in it changes.
///
/// # Safety
/// `lr` is a live handle on which `libraw_open_file` opened `path`.
pub(super) unsafe fn unpack(lr: *mut ffi::libraw_data_t, path: &Path, abort: &AtomicBool) -> Option<Vec<u16>> {
    let coding = coding(lr)?;
    let sizes = &(*lr).sizes;
    let size = (sizes.raw_width as usize, sizes.raw_height as usize);
    let samples = read(path, coding, size, &|| abort.load(Ordering::Relaxed))?;
    debug_assert_eq!(samples.len(), size.0 * size.1);
    settle_black(&mut (*lr).color);
    Some(samples)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Coding {
    Lossless,
    Arw6,
}

/// Which of the two LibRaw would read the opened file with, when nothing but the values
/// themselves would come out of that.
unsafe fn coding(lr: *mut ffi::libraw_data_t) -> Option<Coding> {
    let mut info: ffi::libraw_decoder_info_t = std::mem::zeroed();
    if ffi::libraw_get_decoder_info(lr, &mut info) != 0 || info.decoder_name.is_null() {
        return None;
    }
    let coding = match CStr::from_ptr(info.decoder_name).to_bytes() {
        b"sony_ljpeg_load_raw()" => Coding::Lossless,
        b"sony_arw6_load_raw()" => Coding::Arw6,
        _ => return None,
    };
    let (idata, sizes) = (&(*lr).idata, &(*lr).sizes);
    // Masked photosites, where a file has any, tell LibRaw the black level.
    let masked = sizes.mask.iter().any(|m| m[2] > m[0].max(0) && m[3] > m[1].max(0));
    let plain = idata.dng_version == 0 && idata.raw_count == 1 && idata.filters > 1000 && !masked;
    let pitch = sizes.raw_pitch as usize;
    (plain && (pitch == 0 || pitch == 2 * sizes.raw_width as usize)).then_some(coding)
}

/// What `libraw_unpack` does to the black levels: what the four filters share moves into the
/// common one.
fn settle_black(color: &mut ffi::libraw_colordata_t) {
    let least = color.cblack[..4].iter().copied().min().unwrap_or(0);
    color.cblack[..4].iter_mut().for_each(|c| *c -= least);
    color.black += least;
}

// TIFF's tags.
const WIDTH: u16 = 256;
const HEIGHT: u16 = 257;
const COMPRESSION: u16 = 259;
const KIND: u16 = 262;
const STRIP_OFFSETS: u16 = 273;
const PER_PIXEL: u16 = 277;
const STRIP_LENGTHS: u16 = 279;
const TILE_WIDTH: u16 = 322;
const TILE_HEIGHT: u16 = 323;
const TILE_OFFSETS: u16 = 324;
const TILE_LENGTHS: u16 = 325;
const SUB_IFDS: u16 = 330;
/// [`KIND`] of sensor data.
const SENSOR: u32 = 32803;

/// The values of the file at `path`, if it is what `coding` says, with a readout of `size`.
fn read(path: &Path, coding: Coding, size: (usize, usize), stop: &(dyn Fn() -> bool + Sync)) -> Option<Vec<u16>> {
    let file = File::open(path).ok()?;
    let mut tiff = Tiff::open(file.try_clone().ok()?, 0)?;
    let main = tiff.ifd(tiff.first)?;
    let [sub] = tiff.whole_numbers(main.get(&SUB_IFDS)?)?[..] else { return None };
    let raw = tiff.ifd(sub as u64)?;
    let mut numbers = BTreeMap::new();
    for tag in [WIDTH, HEIGHT, COMPRESSION, KIND, PER_PIXEL, STRIP_OFFSETS, STRIP_LENGTHS, TILE_WIDTH, TILE_HEIGHT, TILE_OFFSETS, TILE_LENGTHS] {
        if let Some(entry) = raw.get(&tag) {
            numbers.insert(tag, tiff.whole_numbers(entry)?);
        }
    }
    let all = |tag: u16| numbers.get(&tag).map(Vec::as_slice);
    let one = |tag: u16| all(tag).and_then(|v| if let [v] = v { Some(*v) } else { None });
    let (width, height) = size;
    if (one(WIDTH)? as usize, one(HEIGHT)? as usize, one(KIND)?, one(PER_PIXEL)?) != (width, height, SENSOR, 1) {
        return None;
    }
    let values = match (coding, one(COMPRESSION)?) {
        (Coding::Arw6, 32766) => {
            let strip = bytes(&file, one(STRIP_OFFSETS)? as u64, one(STRIP_LENGTHS)? as u64)?;
            arw6::unpack(&strip, width, height, stop)
        }
        (Coding::Lossless, 7) => {
            let (offsets, lengths) = (all(TILE_OFFSETS)?, all(TILE_LENGTHS)?);
            let from = *offsets.iter().min()? as u64;
            let to = offsets.iter().zip(lengths).map(|(at, n)| *at as u64 + *n as u64).max()?;
            let tiles = lossless::ranges(offsets, lengths, from)?;
            let grid = lossless::Grid { width, height, tile_width: one(TILE_WIDTH)? as usize, tile_height: one(TILE_HEIGHT)? as usize };
            lossless::unpack(&bytes(&file, from, to - from)?, &tiles, grid, stop)
        }
        _ => return None,
    };
    values.ok()
}

/// A part of the file, read in pieces side by side; `None` when it is not all there.
fn bytes(file: &File, from: u64, len: u64) -> Option<Vec<u8>> {
    if len > MOST_BYTES || from.checked_add(len)? > file.metadata().ok()?.len() {
        return None;
    }
    let mut all = vec![0u8; len as usize];
    let read = |(i, piece): (usize, &mut [u8])| file.read_exact_at(piece, from + (i * PIECE) as u64);
    all.par_chunks_mut(PIECE).enumerate().try_for_each(read).ok()?;
    Some(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raw::{decode_mosaic, decode_mosaic_by_libraw};
    use std::path::PathBuf;

    /// The table is LibRaw's, number by number.
    #[test]
    fn the_curve_is_libraws() {
        let source = include_str!("../../vendor/LibRaw/src/decoders/sony_arw6.cpp");
        let table = source.split_once("sony_arw6_llvc3_curve[4096] = {").unwrap().1.split_once('}').unwrap().0;
        let table: Vec<u16> = table.split(',').map(str::trim).filter(|n| !n.is_empty()).map(|n| n.parse().unwrap()).collect();
        assert_eq!(table, chairphoto_rawdev::unpack::ARW6_CURVE);
    }

    #[test]
    fn what_the_filters_share_of_black_is_common() {
        // SAFETY: a fresh handle, closed once.
        unsafe {
            let lr = ffi::libraw_init(0);
            let color = &mut (*lr).color;
            color.black = 500;
            color.cblack[..5].copy_from_slice(&[12, 14, 12, 13, 2]);
            settle_black(color);
            assert_eq!((color.black, &color.cblack[..5]), (512, &[0, 2, 0, 1, 2][..]));
            ffi::libraw_close(lr);
        }
    }

    /// What [`unpack`] makes of the file at `path`, LibRaw having opened it. `None` also when
    /// LibRaw cannot open it.
    fn own(path: &Path, abort: bool) -> Option<Vec<u16>> {
        let c = std::ffi::CString::new(path.to_string_lossy().as_bytes()).ok()?;
        // SAFETY: a fresh handle, closed once; the path outlives the call.
        unsafe {
            let lr = ffi::libraw_init(0);
            let values = if ffi::libraw_open_file(lr, c.as_ptr()) == 0 { unpack(lr, path, &AtomicBool::new(abort)) } else { None };
            ffi::libraw_close(lr);
            values
        }
    }

    /// The Sony files of `CHAIRPHOTO_RAW_CORPUS`, or `None` and a word that `test` was skipped.
    fn corpus(test: &str) -> Option<Vec<PathBuf>> {
        let Ok(dir) = std::env::var("CHAIRPHOTO_RAW_CORPUS") else {
            println!("SKIPPED: {test} — set CHAIRPHOTO_RAW_CORPUS");
            return None;
        };
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
        files.retain(|f| f.extension().is_some_and(|e| e.eq_ignore_ascii_case("arw")));
        files.sort();
        assert!(!files.is_empty(), "no ARW there");
        Some(files)
    }

    /// What comes of a file, in a form that can be compared to the bit.
    fn outcome(made: Result<crate::raw::RawMosaic, crate::raw::MosaicError>) -> Result<(Vec<u32>, String), String> {
        made.map(|m| (m.mosaic.data.iter().map(|v| v.to_bits()).collect(), format!("{:?} {:?} {:?}", (m.mosaic.width, m.mosaic.height), m.info, m.optics)))
            .map_err(|e| format!("{e:?}"))
    }

    /// Real files (`CHAIRPHOTO_RAW_CORPUS`): unpacked here or by LibRaw, a file comes out the
    /// same to the bit, with the same black level, white and colours.
    #[test]
    fn corpus_files_come_out_as_libraw_unpacks_them() {
        let Some(files) = corpus("corpus_files_come_out_as_libraw_unpacks_them") else { return };
        let idle = AtomicBool::new(false);
        for f in files {
            let name = f.file_name().unwrap().to_string_lossy().into_owned();
            let here = own(&f, false).is_some();
            println!("{name}: {}", if here { "unpacked here" } else { "LibRaw's" });
            assert!(here || !name.contains("ILCE-7RM6"), "{name}: both of this camera's kinds are known");
            assert!(own(&f, true).is_none(), "{name}: not stopped");
            assert!(outcome(decode_mosaic(&f, &idle, 11)) == outcome(decode_mosaic_by_libraw(&f, &idle, 11)), "{name} comes out differently");
        }
    }

    /// Real files again, each damaged in some places, or cut short: whatever LibRaw makes of
    /// that is what comes out.
    #[test]
    fn corpus_files_that_are_damaged_come_out_as_before() {
        let Some(files) = corpus("corpus_files_that_are_damaged_come_out_as_before") else { return };
        let dir = crate::test_support::TestTmpDir::new("own-damage");
        let idle = AtomicBool::new(false);
        let mut seed = 0x1234_5678_9abc_def1u64;
        let mut next = move |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 8) as usize % below
        };
        let (mut here, mut errors) = (0, 0);
        for f in files {
            let good = std::fs::read(&f).unwrap();
            for round in 0..4 {
                let mut bad = good.clone();
                match round {
                    0 => bad.truncate(good.len() - 1 - next(good.len() / 4)),
                    1 => (0..1).for_each(|_| bad[good.len() / 2 + next(good.len() / 2)] ^= 1),
                    2 => (0..40).for_each(|_| bad[good.len() / 3 + next(good.len() * 2 / 3)] ^= 1 << next(8)),
                    _ => {
                        let from = good.len() / 2 + next(good.len() / 4);
                        bad[from..from + 4096].fill([0, 0xff][next(2)]);
                    }
                }
                let to = dir.join("bad.ARW");
                std::fs::write(&to, bad).unwrap();
                here += own(&to, false).is_some() as usize;
                let (now, before) = (outcome(decode_mosaic(&to, &idle, 11)), outcome(decode_mosaic_by_libraw(&to, &idle, 11)));
                errors += before.is_err() as usize;
                assert!(now == before, "{f:?}, damage {round}: {:?}, by LibRaw {:?}", now.map(|m| m.1), before.map(|m| m.1));
            }
        }
        println!("{here} of the damaged files unpacked here, {errors} that nobody can read");
    }
}

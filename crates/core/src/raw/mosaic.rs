//! The sensor data itself, for engine 3 (`chairphoto-rawdev`, docs/editing.md "Engine 3"):
//! LibRaw opens and unpacks the file and does nothing else — no demosaic, no white balance,
//! no colour. A file whose readout is not one value per photosite behind a Bayer or X-Trans
//! filter is refused with the reason, and the caller develops it with engine 2.

use super::known::{Levels, Reading};
use super::optics::Said;
use super::{c_field, camera_rect, crash_block_reason, crash_subject, ffi, KIND_DECODE, KIND_UNPACK};
use chairphoto_rawdev::ingest::Readout;
use chairphoto_rawdev::{sharpen, Cfa, Mosaic};
use std::ffi::{CStr, CString};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// What a decode knows about a picture besides its pixels — the same facts, read from the
/// same places, as engine 2's [`LinearDecode`](super::LinearDecode).
#[derive(Clone, Debug, PartialEq)]
pub struct PictureInfo {
    /// Sensor-oriented size.
    pub width: u32,
    pub height: u32,
    pub orientation: image::metadata::Orientation,
    pub cam_mul: [f32; 4],
    pub pre_mul: [f32; 4],
    pub rgb_cam: [[f32; 3]; 3],
    pub wbct: Vec<[f32; 4]>,
    pub lens: Option<crate::lens::LensCorrection>,
}

/// One frame of sensor data and what goes with it. The mosaic is in sensor orientation; the
/// caller turns the finished picture by `info.orientation`.
pub struct RawMosaic {
    pub mosaic: Mosaic,
    pub info: PictureInfo,
    /// For `chairphoto_rawdev::sharpen`; None when the file does not say enough ([`super::optics`]).
    pub optics: Option<sharpen::Optics>,
}

/// Why there is no mosaic.
#[derive(Clone, Debug, PartialEq)]
pub enum MosaicError {
    /// The file is readable but its data is not a mosaic engine 3 takes: engine 2 may still
    /// develop it.
    Unsupported(String),
    /// Aborted, unreadable, or damaged.
    Failed(String),
}

impl std::fmt::Display for MosaicError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (MosaicError::Unsupported(e) | MosaicError::Failed(e)) = self;
        f.write_str(e)
    }
}

fn unsupported<T>(why: impl Into<String>) -> Result<T, MosaicError> {
    Err(MosaicError::Unsupported(why.into()))
}

/// Unpack `path`'s sensor data, read as engine `revision` reads it ([`super::known`]). `abort` is
/// polled between the steps.
///
/// The kinds of file that [`super::own`] knows are unpacked there, on every core; LibRaw then only
/// opens them. The values are the same.
pub fn decode_mosaic(path: &Path, abort: &AtomicBool, revision: u32) -> Result<RawMosaic, MosaicError> {
    decode(path, abort, revision, true)
}

/// [`decode_mosaic`] with everything unpacked by LibRaw: what the other is measured against.
#[doc(hidden)]
pub fn decode_mosaic_by_libraw(path: &Path, abort: &AtomicBool, revision: u32) -> Result<RawMosaic, MosaicError> {
    decode(path, abort, revision, false)
}

fn decode(path: &Path, abort: &AtomicBool, revision: u32, may_be_own: bool) -> Result<RawMosaic, MosaicError> {
    let failed = |e: String| MosaicError::Failed(e);
    let c_path = CString::new(path.to_string_lossy().as_bytes()).map_err(|_| failed("path contains a NUL byte".into()))?;
    let subject = crash_subject(path);
    if let Some(reason) = crash_block_reason(KIND_UNPACK, &subject).or_else(|| crash_block_reason(KIND_DECODE, &subject)) {
        return Err(failed(reason));
    }
    let raw = {
        let _crash_guard = crate::crash_marker::enter(KIND_UNPACK, &subject, &path.to_string_lossy());
        // SAFETY: the handle is checked before use and recycled and closed on every path;
        // `read_unpacked` copies everything it returns out of it first.
        unsafe {
            let lr = ffi::libraw_init(0);
            if lr.is_null() {
                return Err(failed("libraw_init returned null".into()));
            }
            let result = (|| {
                let check = |stage: &str| match abort.load(Ordering::Relaxed) {
                    true => Err(failed(format!("decode aborted before {stage}"))),
                    false => Ok(()),
                };
                let ok = |what: &str, rc: i32| match rc {
                    0 => Ok(()),
                    _ => Err(failed(format!("{what} failed ({})", CStr::from_ptr(ffi::libraw_strerror(rc)).to_string_lossy()))),
                };
                check("open")?;
                ok("libraw_open_file", ffi::libraw_open_file(lr, c_path.as_ptr()))?;
                check_header(&*lr)?;
                check("unpack")?;
                let own = if may_be_own { super::own::unpack(lr, path, abort) } else { None };
                if own.is_none() {
                    // Also when the file was given up because of `abort`.
                    check("unpack")?;
                    ok("libraw_unpack", ffi::libraw_unpack(lr))?;
                }
                check("copy")?;
                read_unpacked(lr, own.as_deref(), path, Reading::of(revision))
            })();
            ffi::libraw_recycle(lr);
            ffi::libraw_close(lr);
            result?
        }
    };
    raw.mosaic.check().map_err(MosaicError::Unsupported)?;
    Ok(RawMosaic {
        info: PictureInfo {
            orientation: crate::thumbnails::exif_orientation(path),
            lens: crate::lens::embedded::read(path),
            ..raw.info
        },
        ..raw
    })
}

const NOT_SENSOR_DATA: &str = "the file holds an already demosaiced picture (sRAW or linear), not the sensor's own data";

/// What the header alone rules out, before the time an unpack takes.
fn check_header(lr: &ffi::libraw_data_t) -> Result<(), MosaicError> {
    let (idata, color) = (&lr.idata, &lr.color);
    if idata.is_foveon != 0 {
        return unsupported("a Foveon sensor has no colour filter mosaic");
    }
    if idata.filters == 0 {
        return unsupported(NOT_SENSOR_DATA);
    }
    if idata.colors != 3 || !c_field(&idata.cdesc).starts_with("RGB") {
        return unsupported("the sensor's filters are not red, green and blue");
    }
    if color.phase_one_data.format != 0 {
        return unsupported("Phase One's own sensor calibration is not read yet");
    }
    if color.as_shot_wb_applied != 0 {
        return unsupported("white balance is already applied to this file's data (a multiple exposure made in the camera)");
    }
    if (lr.sizes.pixel_aspect - 1.0).abs() > 0.001 {
        return unsupported("the sensor's pixels are not square");
    }
    Ok(())
}

/// The unpacked handle as a mosaic, or why it is not one. `own`: the readout, raw_width ×
/// raw_height, when [`super::own`] unpacked it and not LibRaw.
///
/// # Safety
/// `lr` is a live handle on which `libraw_unpack` or [`super::own::unpack`] succeeded.
unsafe fn read_unpacked(lr: *mut ffi::libraw_data_t, own: Option<&[u16]>, path: &Path, reading: Reading) -> Result<RawMosaic, MosaicError> {
    // Again: unpacking may have changed what the header said.
    check_header(&*lr)?;
    let (idata, sizes, color, rawdata) = (&(*lr).idata, &(*lr).sizes, &(*lr).color, &(*lr).rawdata);
    if own.is_none() && rawdata.raw_image.is_null() {
        return unsupported(if rawdata.float_image.is_null() { NOT_SENSOR_DATA } else { "the sensor data is stored as floating point" });
    }
    let (left, top) = (sizes.left_margin as usize, sizes.top_margin as usize);
    let (raw_w, raw_h) = (sizes.raw_width as usize, sizes.raw_height as usize);
    if left + sizes.width as usize > raw_w || top + sizes.height as usize > raw_h {
        // Fujifilm's older sensors, turned by 45°: the picture is larger than the readout.
        return unsupported("the sensor's pixels are laid out diagonally");
    }

    // The camera's own picture rectangle — the frame of its JPEG, and engine 2's frame 2
    // (`crate::framing`) — or LibRaw's active area without one, as it lies in the readout.
    let picture = camera_rect(sizes, sizes.width as u32, sizes.height as u32);
    let (x0, y0) = (left + picture.x as usize, top + picture.y as usize);
    let (width, height) = (picture.w as usize, picture.h as usize);

    let period = match idata.filters {
        9 => 6,
        f if f > 1000 && f == (f & 0xff) * 0x0101_0101 => 2,
        _ => return unsupported("the colour filter pattern is neither Bayer nor X-Trans"),
    };
    // LibRaw counts filter and black patterns from the active area's corner. A whole number
    // of every period is added so the coordinate stays positive.
    let (black_h, black_w) = (color.cblack[4] as usize, color.cblack[5] as usize);
    let tiled = black_h > 0 && black_w > 0 && 6 + black_h * black_w <= color.cblack.len();
    let (tile_h, tile_w) = if tiled { (lcm(period, black_h), lcm(period, black_w)) } else { (period, period) };
    let row = |y: usize| y0 + y + tile_h * top.div_ceil(tile_h) - top;
    let col = |x: usize| x0 + x + tile_w * left.div_ceil(tile_w) - left;
    // 0–3, where 3 is the second green of a Bayer tile: its black level may differ.
    let filter = |y: usize, x: usize| -> usize {
        let (r, c) = (row(y) % period, col(x) % period);
        ffi::libraw_COLOR(lr, r as i32, c as i32) as usize
    };
    let mut black = Vec::with_capacity(tile_h * tile_w);
    for y in 0..tile_h {
        for x in 0..tile_w {
            let f = filter(y, x);
            if f > 3 {
                return unsupported("the colour filter pattern is unreadable");
            }
            let mut b = color.black as f32 + color.cblack[f] as f32;
            if tiled {
                b += color.cblack[6 + (row(y) % black_h) * black_w + col(x) % black_w] as f32;
            }
            black.push(b);
        }
    }
    let rgb = |y: usize, x: usize| if filter(y, x) == 3 { 1u8 } else { filter(y, x) as u8 };
    let cfa = if period == 2 {
        let p = [rgb(0, 0), rgb(0, 1), rgb(1, 0), rgb(1, 1)];
        let mut sorted = p;
        sorted.sort_unstable();
        if sorted != [0, 1, 1, 2] {
            return unsupported("the colour filter pattern is not a Bayer pattern");
        }
        Cfa::Bayer(p)
    } else {
        Cfa::XTrans(std::array::from_fn(|y| std::array::from_fn(|x| rgb(y, x))))
    };

    // The as-shot balance; a file without one is balanced for daylight, as LibRaw's
    // multipliers put it, and says so to whatever computes Kelvin from it.
    let usable = |m: &[f32; 4]| m[..3].iter().all(|v| v.is_finite() && *v > 1e-5);
    let balance = if usable(&color.cam_mul) { color.cam_mul } else { color.pre_mul };
    if !usable(&balance) {
        return unsupported("the file gives no white balance");
    }
    let m = &color.rgb_cam;
    let rgb_cam: [[f32; 3]; 3] = std::array::from_fn(|r| std::array::from_fn(|c| m[r][c]));
    let (make, model) = (c_field(&idata.make), c_field(&idata.model));
    let rgb_cam = reading.matrix(&make, &model, rgb_cam);
    if rgb_cam.iter().any(|r| !r.iter().all(|v| v.is_finite()) || (r.iter().sum::<f32>() - 1.0).abs() > 0.01) {
        return unsupported("the camera's colour matrix is unknown");
    }

    let (samples, stride) = match own {
        Some(samples) => (samples, raw_w),
        None => {
            let stride = sizes.raw_pitch as usize / 2;
            // SAFETY: LibRaw allocates raw_pitch × raw_height bytes for the flat readout.
            (std::slice::from_raw_parts(rawdata.raw_image, stride * raw_h), stride)
        }
    };
    let readout = Readout {
        samples,
        stride,
        left: x0,
        top: y0,
        width,
        height,
        black,
        black_rows: tile_h,
        black_cols: tile_w,
        white: reading.white(&make, Levels { black: color.black, maximum: color.maximum, linear_max: color.linear_max[1] as u32 }) as f32,
    };
    let data = readout.normalize().map_err(MosaicError::Unsupported)?;
    let wbct = super::white_balance_table(color);
    let iso = (*lr).other.iso_speed;
    let optics = Said::of(&*lr, path).optics((width as u32, height as u32));
    Ok(RawMosaic {
        mosaic: Mosaic {
            width,
            height,
            data,
            cfa,
            wb: [balance[0] / balance[1], 1.0, balance[2] / balance[1]],
            cam_to_srgb: rgb_cam,
            iso: (iso.is_finite() && iso > 0.0).then_some(iso),
            camera: format!("{make} {model}").trim().to_string(),
        },
        info: PictureInfo {
            width: width as u32,
            height: height as u32,
            orientation: image::metadata::Orientation::NoTransforms,
            cam_mul: balance,
            pre_mul: color.pre_mul,
            rgb_cam,
            wbct,
            lens: None,
        },
        optics,
    })
}

fn lcm(a: usize, b: usize) -> usize {
    let (mut x, mut y) = (a, b);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    a / x * b
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn a_file_that_is_no_raw_fails_and_an_abort_stops_before_it() {
        let dir = crate::test_support::TestTmpDir::new("mosaic");
        let f = dir.join("x.ARW");
        std::fs::write(&f, b"not a raw").unwrap();
        assert!(matches!(decode_mosaic(&f, &idle(), 11), Err(MosaicError::Failed(e)) if e.contains("libraw_open_file")));
        assert!(matches!(decode_mosaic(&f, &AtomicBool::new(true), 11), Err(MosaicError::Failed(e)) if e.contains("aborted")));
    }

    #[test]
    fn lcm_of_pattern_periods() {
        assert_eq!((lcm(2, 2), lcm(6, 4), lcm(2, 1), lcm(6, 6)), (2, 12, 2, 6));
    }

    /// `read_unpacked` on a readout made here: 40×30, active area from (`left`, `top`),
    /// picture rectangle `inset` (left, top, width, height). Every sample is its filter's
    /// number × 1000 + 100 + a black level that repeats 2×2 from the active area's corner;
    /// `filter` is LibRaw's own, asked for at active-area coordinates.
    fn synthetic(filters: u32, margins: (u16, u16), inset: (u16, u16, u16, u16)) -> Mosaic {
        synthetic_as(filters, margins, inset, chairphoto_rawdev::REVISION, |_| {})
    }

    /// [`synthetic`] as engine `revision` reads it, with what `state` changes in the handle.
    fn synthetic_as(filters: u32, (left, top): (u16, u16), inset: (u16, u16, u16, u16), revision: u32, state: impl Fn(&mut ffi::libraw_data_t)) -> Mosaic {
        const XTRANS: [[i8; 6]; 6] =
            [[1, 1, 0, 1, 1, 2], [1, 1, 2, 1, 1, 0], [2, 0, 1, 0, 2, 1], [1, 1, 2, 1, 1, 0], [1, 1, 0, 1, 1, 2], [0, 2, 1, 2, 0, 1]];
        const TILE: [u32; 4] = [0, 10, 20, 30];
        let (w, h) = (40usize, 30usize);
        let mut samples = vec![0u16; w * h];
        // SAFETY: a fresh handle, whose fields `read_unpacked` reads are set here; the buffer
        // outlives the call, and LibRaw's own pointer is put back before it is closed.
        unsafe {
            let lr = ffi::libraw_init(0);
            assert!(!lr.is_null());
            let d = &mut *lr;
            d.idata.colors = 3;
            d.idata.filters = filters;
            for (to, c) in d.idata.cdesc.iter_mut().zip(b"RGBG\0") {
                *to = *c as _;
            }
            for (to, from) in d.idata.xtrans.iter_mut().flatten().zip(XTRANS.iter().flatten()) {
                *to = *from as _;
            }
            d.sizes.pixel_aspect = 1.0;
            (d.sizes.raw_width, d.sizes.raw_height, d.sizes.raw_pitch) = (w as _, h as _, (w * 2) as _);
            (d.sizes.left_margin, d.sizes.top_margin) = (left, top);
            (d.sizes.width, d.sizes.height) = (w as u16 - left, h as u16 - top);
            let crop = &mut d.sizes.raw_inset_crops[0];
            (crop.cleft, crop.ctop, crop.cwidth, crop.cheight) = inset;
            d.color.black = 100;
            d.color.maximum = 10100;
            (d.color.cblack[4], d.color.cblack[5]) = (2, 2);
            d.color.cblack[6..10].copy_from_slice(&TILE);
            d.color.cam_mul = [2.0, 1.0, 1.5, 1.0];
            for i in 0..3 {
                d.color.rgb_cam[i] = std::array::from_fn(|c| (c == i) as u8 as f32);
            }
            for y in top as usize..h {
                for x in left as usize..w {
                    let (r, c) = (y - top as usize, x - left as usize);
                    let f = ffi::libraw_COLOR(lr, r as i32, c as i32) as u32;
                    samples[y * w + x] = ((if f == 3 { 1 } else { f }) * 1000 + 100 + TILE[r % 2 * 2 + c % 2]) as u16;
                }
            }
            state(d);
            let own = std::mem::replace(&mut (*lr).rawdata.raw_image, samples.as_mut_ptr());
            let got = read_unpacked(lr, None, Path::new(""), Reading::of(revision));
            (*lr).rawdata.raw_image = own;
            ffi::libraw_close(lr);
            got.map(|r| r.mosaic).unwrap_or_else(|e| panic!("{e}"))
        }
    }

    /// A body whose readout has margins (Canon, Fujifilm): the picture rectangle counts from
    /// the readout's corner, so it is applied once, never on top of the margins, and the
    /// filter pattern and the repeating black level are those of its own first pixel — also
    /// when it starts an odd number of pixels in. What it states beyond the active area is
    /// left out.
    #[test]
    fn the_picture_rectangle_counts_from_the_readouts_corner() {
        const RGGB: u32 = 0x9494_9494;
        for filters in [RGGB, 9] {
            for (margins, inset) in [
                ((12, 6), (18, 10, 20, 16)),
                ((12, 6), (13, 9, 20, 16)), // odd: another phase
                ((7, 5), (16, 8, 24, 22)),  // up to the readout's far corner
                ((8, 4), (8, 4, 32, 26)),   // the active area itself
                ((0, 0), (3, 5, 30, 20)),   // no margins
            ] {
                let m = synthetic(filters, margins, inset);
                let at = format!("filters {filters:#x}, margins {margins:?}, rectangle {inset:?}");
                assert_eq!((m.width, m.height), (inset.2 as usize, inset.3 as usize), "{at}");
                for y in 0..m.height {
                    for x in 0..m.width {
                        // Black gone, the sample says which filter it was behind.
                        let was = m.data[y * m.width + x] * 10.0;
                        assert!((was - m.cfa.at(x, y) as f32).abs() < 0.05, "{at}: ({x}, {y}) reads {was}");
                    }
                }
            }
        }
        let m = synthetic(RGGB, (12, 6), (9, 10, 40, 15));
        assert_eq!((m.width, m.height, m.cfa.at(0, 0)), (28, 15, 0), "from the active area's edge to its other");
        // No rectangle: the active area.
        let m = synthetic(RGGB, (12, 6), (0, 0, 0, 0));
        assert_eq!((m.width, m.height, m.cfa.at(0, 0)), (28, 24, 0));
        assert_eq!(synthetic(RGGB, (12, 6), (13, 6, 20, 16)).cfa.at(0, 0), 1, "one pixel in: green");
    }

    /// A lossy ARW 6 file of the A7R VI, as LibRaw hands it over: read by the revision that asks.
    #[test]
    fn a_readout_is_scaled_and_coloured_as_its_revision_reads_it() {
        const RGGB: u32 = 0x9494_9494;
        let read = |revision| {
            synthetic_as(RGGB, (0, 0), (0, 0, 40, 30), revision, |d| {
                (d.color.black, d.color.maximum, d.color.linear_max) = (1024, 39002, [32800; 4]);
                (d.color.cblack[4], d.color.cblack[5]) = (0, 0);
                for (to, c) in d.idata.make.iter_mut().zip(b"Sony\0") {
                    *to = *c as _;
                }
                for (to, c) in d.idata.model.iter_mut().zip(b"ILCE-7RM6\0") {
                    *to = *c as _;
                }
            })
        };
        let (was, now) = (read(10), read(11));
        assert_eq!(was.camera, "Sony ILCE-7RM6");
        assert_eq!(was.cam_to_srgb, [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]], "as the decoder states it");
        assert_ne!(now.cam_to_srgb, was.cam_to_srgb);
        // A photosite that holds the value of white reads 1.0: 39002 before, 32766 now.
        let ratio = now.data[0] / was.data[0];
        assert!((ratio - (39002.0 - 1024.0) / (32766.0 - 1024.0)).abs() < 1e-4, "{ratio}");
        assert_eq!((was.wb, was.cfa), (now.wb, now.cfa));
    }

    /// Real files (`CHAIRPHOTO_RAW_CORPUS`): on flat patches, the mosaic's own averages taken
    /// through its white balance and matrix are LibRaw's linear picture, up to one factor per
    /// file — LibRaw scales by the brightest value it saw when that is below the stated white.
    /// Averages need no demosaic, so this checks black, white, filter phase, crop, balance and
    /// matrix and nothing else. `CHAIRPHOTO_MOSAIC_DUMP=<folder>` also writes each mosaic for
    /// the scoring tools (`chairphoto_rawdev::dump`).
    #[test]
    fn corpus_mosaics_agree_with_libraws_linear_picture_on_flat_patches() {
        let Ok(dir) = std::env::var("CHAIRPHOTO_RAW_CORPUS") else {
            println!("SKIPPED: corpus_mosaics_agree_with_libraws_linear_picture_on_flat_patches — set CHAIRPHOTO_RAW_CORPUS");
            return;
        };
        // Revision 10 reads what the decoder states, as engine 2 does; a later one is only dumped
        // (`super::super::known` puts right what is wrong there).
        let revision = std::env::var("CHAIRPHOTO_MOSAIC_REVISION").map_or(10, |v| v.parse().unwrap());
        const N: usize = 48; // a whole number of both filter patterns
        let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).collect();
        files.sort();
        let mut bad = Vec::new();
        for path in &files {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let t = std::time::Instant::now();
            let raw = match decode_mosaic(path, &idle(), revision) {
                Ok(r) => r,
                Err(e) => {
                    println!("{name}: no mosaic — {e:?}");
                    continue;
                }
            };
            let took = t.elapsed();
            let m = &raw.mosaic;
            if let Ok(out) = std::env::var("CHAIRPHOTO_MOSAIC_DUMP") {
                let mut f = std::io::BufWriter::new(std::fs::File::create(Path::new(&out).join(format!("{name}.cpm"))).unwrap());
                chairphoto_rawdev::dump::write_mosaic(&mut f, m).unwrap();
            }
            let e2 = super::super::decode_linear(path, &idle()).unwrap();
            assert_eq!((e2.cam_mul, e2.pre_mul, &e2.wbct), (raw.info.cam_mul, raw.info.pre_mul, &raw.info.wbct), "{name}");
            assert!(revision > 10 || e2.rgb_cam == raw.info.rgb_cam, "{name}");
            // Engine 2's frame 2 is engine 3's picture; its pixels may reach further, for frame 1.
            let camera = e2.frames.camera;
            assert_eq!((camera.w as usize, camera.h as usize), (m.width, m.height), "{name}: one frame");
            let (dx, dy) = (camera.x as usize, camera.y as usize);
            // (predicted, LibRaw's) per flat patch.
            let mut pairs: Vec<([f32; 3], [f32; 3])> = Vec::new();
            for by in (0..m.height.saturating_sub(N)).step_by(N) {
                for bx in (0..m.width.saturating_sub(N)).step_by(N) {
                    let (mut sum, mut sq, mut n) = ([0f64; 3], [0f64; 3], [0f64; 3]);
                    for y in by..by + N {
                        for x in bx..bx + N {
                            let (c, v) = (m.cfa.at(x, y), m.data[y * m.width + x] as f64);
                            sum[c] += v;
                            sq[c] += v * v;
                            n[c] += 1.0;
                        }
                    }
                    let mean: [f64; 3] = std::array::from_fn(|c| sum[c] / n[c]);
                    let flat = (0..3).all(|c| {
                        let sd = (sq[c] / n[c] - mean[c] * mean[c]).max(0.0).sqrt();
                        mean[c] > 0.004 && sd < 0.06 * mean[c] && (mean[c] + 4.0 * sd) * (m.wb[c] as f64) < 0.7
                    });
                    if !flat {
                        continue;
                    }
                    let bal: [f32; 3] = std::array::from_fn(|c| mean[c] as f32 * m.wb[c]);
                    let want: [f32; 3] = std::array::from_fn(|r| (0..3).map(|c| m.cam_to_srgb[r][c] * bal[c]).sum());
                    let mut got = [0f64; 3];
                    for y in by + dy..by + dy + N {
                        for x in bx + dx..bx + dx + N {
                            for (c, g) in got.iter_mut().enumerate() {
                                *g += e2.rgb16[(y * e2.width as usize + x) * 3 + c] as f64;
                            }
                        }
                    }
                    if want.iter().all(|v| *v > 0.002) {
                        pairs.push((want, got.map(|g| (g / (N * N) as f64 / 65535.0) as f32)));
                    }
                }
            }
            let median = |mut v: Vec<f32>| {
                v.sort_by(f32::total_cmp);
                v[v.len() / 2]
            };
            if pairs.len() < 8 {
                println!("{name}: {}x{} {:?} — only {} flat patches", m.width, m.height, m.cfa, pairs.len());
                continue;
            }
            let k = median(pairs.iter().map(|(a, b)| b[1] / a[1]).collect());
            let err: Vec<f32> = pairs.iter().map(|(a, b)| (0..3).map(|c| (b[c] / (a[c] * k) - 1.0).abs()).fold(0.0, f32::max)).collect();
            let (mid, share) = (median(err.clone()), err.iter().filter(|e| **e < 0.02).count() as f32 / err.len() as f32);
            println!(
                "{name}: {}x{} iso {:?} {:?} in {took:.2?}; {} patches, factor {k:.4}, median error {:.3} %, within 2 %: {:.1} %",
                m.width, m.height, m.iso, m.cfa, pairs.len(), mid * 100.0, share * 100.0
            );
            if revision == 10 && !(mid < 0.004 && share > 0.95 && (0.99..1.34).contains(&k)) {
                bad.push(name);
            }
        }
        assert!(bad.is_empty(), "disagree with LibRaw: {bad:?}");
    }
}

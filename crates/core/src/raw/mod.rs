//! Full RAW decode via the system **LibRaw** (FFI), behind the `raw` Cargo feature.
//!
//! Used for full-resolution edited export (docs/editing.md, Phase 3): the editor's
//! live preview and loupe render the embedded JPEG proxy, but a "Show off" export of an
//! edited version needs the original at native resolution so the crop is exact. This
//! decodes a RAW to an 8-bit sRGB [`DynamicImage`]; the edit record (crop + tone) is
//! then applied by `plugins::edit::render_image`.
//!
//! **Read-only / non-destructive:** LibRaw only ever opens the original for reading
//! (the binding invariant). The bindings are generated at build time from the installed
//! `libraw.h` (see `build.rs`) so the struct ABI matches the linked library exactly.

#[allow(non_upper_case_globals, non_camel_case_types, non_snake_case, dead_code)]
mod ffi {
    include!(concat!(env!("OUT_DIR"), "/libraw_bindings.rs"));
}

mod mosaic;
mod optics;
mod known;
mod own;
pub use known::look_fits;
pub use mosaic::{decode_mosaic, decode_mosaic_by_libraw, MosaicError, PictureInfo, RawMosaic};

use crate::framing::{Frames, Rect};
use image::{DynamicImage, RgbImage};
use std::ffi::{CStr, CString};
use std::path::Path;

// ── Crash protection ──────────────────────────────────────────────────────────────────
// LibRaw is C: a malformed or unusual file can segfault inside it, which kills the whole
// process and cannot be caught. Every call into it runs under a crash marker
// (`crate::crash_marker`); a file that has taken the process down twice is skipped, and
// the caller falls back to the embedded preview. The subject key carries the decoder
// version and the file's size and mtime, so a decoder upgrade or a replaced file gets a
// fresh chance without any user action. Probe and decode are separate kinds: a file whose
// unpack crashes still opens, and a probe surviving it must not reset the decode's count.

/// Crash-marker kind for the identify step (`libraw_open_file` only).
pub const KIND_PROBE: &str = "libraw-probe";
/// Crash-marker kind for a full decode (unpack + process), either bit depth.
pub const KIND_DECODE: &str = "libraw-decode";
/// Crash-marker kind for an unpack alone ([`decode_mosaic`]). Its own kind, because
/// surviving it says nothing about LibRaw's processing; but a file it crashes on would crash
/// a full decode in the same place, so that is skipped too.
pub const KIND_UNPACK: &str = "libraw-unpack";

/// The crash-marker subject for `path`: decoder version, path, size and mtime.
pub fn crash_subject(path: &Path) -> String {
    let (len, mtime) = std::fs::metadata(path)
        .map(|m| {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            (m.len(), mtime)
        })
        .unwrap_or((0, 0));
    format!("{}|{}|{len}|{mtime}", decoder_version(), path.display())
}

/// [`crash_block_reason`] for a full decode, which unpacks first.
fn decode_block_reason(subject: &str) -> Option<String> {
    crash_block_reason(KIND_DECODE, subject).or_else(|| crash_block_reason(KIND_UNPACK, subject))
}

/// Why `path` is skipped, if it crashed the decoder too often under `kind`.
fn crash_block_reason(kind: &str, subject: &str) -> Option<String> {
    crate::crash_marker::blocked(kind, subject).map(|s| crash_reason_text(s.strikes))
}

fn crash_reason_text(strikes: u32) -> String {
    format!(
        "the RAW decoder crashed the app on this file {strikes} times, so it is skipped and \
         the camera preview is used instead; replacing the file or updating the app retries it"
    )
}

/// What the decoder makes of a file, from `libraw_open_file` alone — the identify step,
/// tens of milliseconds, no unpack. `Unsupported` is the honest state the Develop badge
/// shows for a camera newer than the pinned snapshot (docs/plans/raw-foundation).
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[serde(tag = "support", rename_all = "lowercase")]
pub enum RawSupport {
    Supported(RawIdentity),
    Unsupported {
        /// The camera as far as the file's own metadata names it, when LibRaw got that far.
        camera: Option<String>,
        reason: String,
    },
}

/// The identity LibRaw reports for a supported file.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct RawIdentity {
    pub make: String,
    pub model: String,
    /// Sensor-oriented dimensions of the *picture* — the camera's visible rectangle
    /// ([`camera_rect`], the same trim the decodes apply), not the sensor's full
    /// readout with its masked borders. For a Sony ILCE-7RM6 that is 10016×6672 (67 MP)
    /// inside a ~73 MP readout.
    pub width: u32,
    pub height: u32,
}

/// Open and identify `path` without unpacking pixels. Never panics on a bad file: LibRaw's
/// error text becomes the `reason`.
pub fn probe(path: &Path) -> RawSupport {
    let Ok(c_path) = CString::new(path.to_string_lossy().as_bytes()) else {
        return RawSupport::Unsupported { camera: None, reason: "path contains a NUL byte".into() };
    };
    let subject = crash_subject(path);
    // A file the full decode crashes on is reported here too, so Develop never starts a
    // session it knows will end the process.
    if let Some(reason) =
        crash_block_reason(KIND_PROBE, &subject).or_else(|| decode_block_reason(&subject))
    {
        return RawSupport::Unsupported { camera: None, reason };
    }
    let _crash_guard = crate::crash_marker::enter(KIND_PROBE, &subject, &path.to_string_lossy());
    // SAFETY: the handle is created, used and closed in this block; every pointer read is
    // on the live handle; strings are NUL-terminated fixed arrays on the LibRaw struct.
    unsafe {
        let lr = ffi::libraw_init(0);
        if lr.is_null() {
            return RawSupport::Unsupported { camera: None, reason: "libraw_init returned null".into() };
        }
        let rc = ffi::libraw_open_file(lr, c_path.as_ptr());
        let result = if rc == 0 {
            let (width, height) = visible_size(&(*lr).sizes);
            RawSupport::Supported(RawIdentity {
                make: c_field(&(*lr).idata.make),
                model: c_field(&(*lr).idata.model),
                width,
                height,
            })
        } else {
            let reason = CStr::from_ptr(ffi::libraw_strerror(rc)).to_string_lossy().into_owned();
            let model = c_field(&(*lr).idata.model);
            RawSupport::Unsupported {
                camera: (!model.is_empty()).then_some(model),
                reason,
            }
        };
        ffi::libraw_recycle(lr);
        ffi::libraw_close(lr);
        result
    }
}

/// The compiled-in LibRaw's version string (e.g. `0.22.0-Devel202609`) — part of every
/// decode-cache key, so a decoder bump can never serve an older snapshot's pixels.
pub fn decoder_version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        // SAFETY: libraw_version returns a pointer to a static NUL-terminated string.
        unsafe { CStr::from_ptr(ffi::libraw_version()).to_string_lossy().into_owned() }
    })
}

/// The picture's size in sensor orientation: the size [`camera_rect`] gives the decode, the
/// camera's rectangle when the file declares one, else LibRaw's own image size. Available
/// from `libraw_open_file` alone.
fn visible_size(sizes: &ffi::libraw_image_sizes_t) -> (u32, u32) {
    let r = camera_rect(sizes, sizes.width as u32, sizes.height as u32);
    (r.w, r.h)
}

/// The camera's default visible rectangle (`raw_inset_crops[0]`, what its own JPEG shows)
/// within LibRaw's processed `w`×`h` picture.
///
/// LibRaw states the inset in raw-readout coordinates (`LibRaw::adjust_to_raw_inset_crop`
/// assigns it to the margins as is), while the processed picture already starts at the
/// margins, so the margins come off. On a Canon 5D Mark III the margins are 122,80 and the
/// inset is at 140,96: the camera's JPEG is found at 18,16 of the picture
/// (`the_camera_jpeg_lies_at_the_camera_frame`). Clamped to the picture, which can be a
/// pixel smaller (a Canon R6's 1.6× crop). No inset (`cwidth` 0, a `0xffff` sentinel), or
/// one outside the picture, is the whole picture.
fn camera_rect(sizes: &ffi::libraw_image_sizes_t, w: u32, h: u32) -> Rect {
    let inset = sizes.raw_inset_crops[0];
    let declared = |v: u16| v != u16::MAX;
    if inset.cwidth == 0 || inset.cheight == 0 || ![inset.cwidth, inset.cheight, inset.cleft, inset.ctop].into_iter().all(declared) {
        return Rect::whole(w, h);
    }
    // The part of `at..at + len` inside `0..limit`, once `margin` is off it.
    let span = |at: u16, margin: u16, len: u16, limit: u32| {
        let start = at as i64 - margin as i64;
        let (a, b) = (start.clamp(0, limit as i64), (start + len as i64).clamp(0, limit as i64));
        (a as u32, (b - a) as u32)
    };
    let (x, cw) = span(inset.cleft, sizes.left_margin, inset.cwidth, w);
    let (y, ch) = span(inset.ctop, sizes.top_margin, inset.cheight, h);
    if cw == 0 || ch == 0 {
        return Rect::whole(w, h);
    }
    Rect { x, y, w: cw, h: ch }
}

/// The rectangle every version was framed on before [`camera_rect`]: the inset taken at its
/// raw-readout position, so off by the margins and cut short at the picture's edge. Versions
/// saved then still render on it (`framing::Framing::V1`), so this must never change.
fn v1_rect(sizes: &ffi::libraw_image_sizes_t, w: u32, h: u32) -> Rect {
    let inset = sizes.raw_inset_crops[0];
    let (cl, ct, cw, ch) = (inset.cleft as u32, inset.ctop as u32, inset.cwidth as u32, inset.cheight as u32);
    if cw == 0 || ch == 0 || inset.cwidth == u16::MAX || cl >= w || ct >= h {
        return Rect::whole(w, h);
    }
    Rect { x: cl, y: ct, w: cw.min(w - cl), h: ch.min(h - ct) }
}

/// Both frames of a processed `w`×`h` picture.
fn frames_of(sizes: &ffi::libraw_image_sizes_t, w: u32, h: u32) -> Frames {
    Frames { camera: camera_rect(sizes, w, h), v1: v1_rect(sizes, w, h) }
}

/// The engine's working-image decode: 16-bit **linear** (gamma 1.0), sRGB/Rec.709
/// primaries, as-shot white balance, no auto-brightening, highlights clipped at sensor
/// white (docs/plans/raw-foundation, decision 3), in sensor orientation with the display
/// orientation alongside. The pixels cover the smallest area holding both frames a version
/// can be on (`crate::framing`); on most cameras that is exactly the camera's rectangle.
#[derive(Debug)]
pub struct LinearDecode {
    /// The size of `rgb16`, not of a frame: see `frames`.
    pub width: u32,
    pub height: u32,
    /// Where the camera's rectangle, and the one older versions are framed on, lie in `rgb16`.
    pub frames: Frames,
    /// Interleaved RGB, row-major, 0..=65535 with 65535 = sensor white.
    pub rgb16: Vec<u16>,
    pub orientation: image::metadata::Orientation,
    pub cam_mul: [f32; 4],
    /// LibRaw's daylight (D65) multipliers — the white `rgb_cam` is normalized to. With
    /// `cam_mul` they place the as-shot light, which Kelvin white balance renders around.
    pub pre_mul: [f32; 4],
    pub rgb_cam: [[f32; 3]; 3],
    /// The camera's own white-balance table where the file has one (LibRaw's
    /// `WBCT_Coeffs`): (colour temperature K, R, G, B multipliers) per row. Kelvin white
    /// balance calibrates to it, which is independent of how good the decoder's matrix is.
    pub wbct: Vec<[f32; 4]>,
    /// The camera's own lens-correction tables (`lens::embedded`), read from the original
    /// alongside the decode. Their radius runs over the record's frame — on `frames.camera`
    /// the picture the camera measured them on (docs/plans/lens-corrections).
    pub lens: Option<crate::lens::LensCorrection>,
}

/// Decode `path` for the working image. `abort` is polled between the expensive steps —
/// open, unpack, process, copy-out — so a superseded Develop session stops within one step.
pub fn decode_linear(path: &Path, abort: &std::sync::atomic::AtomicBool) -> Result<LinearDecode, String> {
    use std::sync::atomic::Ordering;
    let c_path = CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| "path contains a NUL byte".to_string())?;
    let subject = crash_subject(path);
    if let Some(reason) = decode_block_reason(&subject) {
        return Err(reason);
    }
    let _crash_guard = crate::crash_marker::enter(KIND_DECODE, &subject, &path.to_string_lossy());
    let check = |stage: &str| -> Result<(), String> {
        if abort.load(Ordering::Relaxed) {
            Err(format!("decode aborted before {stage}"))
        } else {
            Ok(())
        }
    };
    // SAFETY: as in `decode_to_image` — pointers checked before use, the handle recycled
    // and closed on every exit path.
    let decoded = unsafe {
        let lr = ffi::libraw_init(0);
        if lr.is_null() {
            return Err("libraw_init returned null".into());
        }
        let result = (|| {
            check("open")?;
            let rc = ffi::libraw_open_file(lr, c_path.as_ptr());
            if rc != 0 {
                return Err(format!("libraw_open_file failed ({})", CStr::from_ptr(ffi::libraw_strerror(rc)).to_string_lossy()));
            }
            check("unpack")?;
            let rc = ffi::libraw_unpack(lr);
            if rc != 0 {
                return Err(format!("libraw_unpack failed ({rc})"));
            }
            // The daylight multipliers, read before processing: dcraw's scale step writes
            // the multipliers it used (here the camera's) back into `pre_mul`.
            let pre_mul = (*lr).color.pre_mul;
            let wbct = white_balance_table(&(*lr).color);
            (*lr).params.use_camera_wb = 1;
            (*lr).params.output_bps = 16;
            (*lr).params.output_color = 1; // sRGB / Rec.709 primaries
            (*lr).params.gamm[0] = 1.0; // linear: no transfer curve
            (*lr).params.gamm[1] = 1.0;
            (*lr).params.no_auto_bright = 1;
            (*lr).params.highlight = 0; // clip at sensor white — decision 3
            (*lr).params.user_flip = 0; // sensor orientation; oriented by the caller
            check("process")?;
            let rc = ffi::libraw_dcraw_process(lr);
            if rc != 0 {
                return Err(format!("libraw_dcraw_process failed ({rc})"));
            }
            check("copy")?;
            let sizes = (*lr).sizes;
            let cam_mul = (*lr).color.cam_mul;
            let rc = &(*lr).color.rgb_cam;
            let rgb_cam = [
                [rc[0][0], rc[0][1], rc[0][2]],
                [rc[1][0], rc[1][1], rc[1][2]],
                [rc[2][0], rc[2][1], rc[2][2]],
            ];
            let mut errc: i32 = 0;
            let img = ffi::libraw_dcraw_make_mem_image(lr, &mut errc);
            if img.is_null() || errc != 0 {
                return Err(format!("libraw_dcraw_make_mem_image failed ({errc})"));
            }
            let copied = copy_processed_image16(img);
            ffi::libraw_dcraw_clear_mem(img);
            let (w, h, rgb16) = copied?;
            let (width, height, frames, rgb16) = keep_frames(&sizes, w, h, rgb16);
            Ok(LinearDecode {
                width,
                height,
                frames,
                rgb16,
                orientation: image::metadata::Orientation::NoTransforms,
                cam_mul,
                pre_mul,
                rgb_cam,
                wbct,
                lens: None,
            })
        })();
        ffi::libraw_recycle(lr);
        ffi::libraw_close(lr);
        result
    }?;
    Ok(LinearDecode {
        orientation: crate::thumbnails::exif_orientation(path),
        lens: crate::lens::embedded::read(path),
        ..decoded
    })
}

/// The camera's own white-balance table, as [`LinearDecode::wbct`] documents it.
fn white_balance_table(color: &ffi::libraw_colordata_t) -> Vec<[f32; 4]> {
    let filled = color.WBCT_Coeffs.iter().filter(|r| r[..4].iter().all(|v| *v > 0.0));
    filled.map(|r| [r[0], r[1], r[2], r[3]]).collect()
}

/// Copy LibRaw's 16-bit, 3-channel processed buffer out as native-endian `u16`s.
unsafe fn copy_processed_image16(
    img: *mut ffi::libraw_processed_image_t,
) -> Result<(u32, u32, Vec<u16>), String> {
    let i = &*img;
    if i.colors != 3 || i.bits != 16 {
        return Err(format!("unexpected LibRaw output (colors={}, bits={})", i.colors, i.bits));
    }
    let (w, h) = (i.width as u32, i.height as u32);
    let len = i.data_size as usize;
    let n = w as usize * h as usize * 3;
    if len != n * 2 {
        return Err(format!("RGB16 buffer size mismatch ({len} bytes for {w}x{h})"));
    }
    // `data` is a flexible array member; LibRaw writes 16-bit samples in host order.
    let bytes = std::slice::from_raw_parts(i.data.as_ptr(), len);
    let mut out = Vec::with_capacity(n);
    for px in bytes.chunks_exact(2) {
        out.push(u16::from_ne_bytes([px[0], px[1]]));
    }
    Ok((w, h, out))
}

/// Trim the processed `w`×`h` picture to the area its frames need: (width, height, the
/// frames within it, pixels).
fn keep_frames(sizes: &ffi::libraw_image_sizes_t, w: u32, h: u32, rgb16: Vec<u16>) -> (u32, u32, Frames, Vec<u16>) {
    let (area, frames) = frames_of(sizes, w, h).area();
    if area == Rect::whole(w, h) {
        return (w, h, frames, rgb16);
    }
    (area.w, area.h, frames, area.copy_rgb(&rgb16, w))
}

/// A LibRaw fixed-size char field as a String (trimmed at the first NUL).
fn c_field(field: &[std::os::raw::c_char]) -> String {
    let bytes: Vec<u8> = field.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).trim().to_string()
}

/// Decode a RAW file to a full-resolution 8-bit sRGB image of the camera's own rectangle
/// ([`camera_rect`]), with the camera (as-shot) white balance. This is an engine-1 version's
/// export source: its geometry was drawn on the camera's JPEG, which is that rectangle.
/// Errors (unsupported camera, corrupt file, …) are returned so the caller can fall back to
/// the embedded preview rather than aborting an export.
pub fn decode_to_image(path: &Path) -> Result<DynamicImage, String> {
    let c_path = CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| "path contains a NUL byte".to_string())?;
    let subject = crash_subject(path);
    if let Some(reason) = decode_block_reason(&subject) {
        return Err(reason);
    }
    let _crash_guard = crate::crash_marker::enter(KIND_DECODE, &subject, &path.to_string_lossy());

    // SAFETY: every pointer is checked before use, and the LibRaw handle is always
    // recycled + closed on every exit path (the inner closure isolates the fallible
    // work so cleanup runs even on early error).
    let mut img = unsafe {
        let lr = ffi::libraw_init(0);
        if lr.is_null() {
            return Err("libraw_init returned null".into());
        }
        let result = decode_with_handle(lr, &c_path);
        ffi::libraw_recycle(lr);
        ffi::libraw_close(lr);
        result
    }?;

    // Orient to display using the SAME EXIF orientation the thumbnail/editor preview use,
    // so the export matches what was on screen. (We can't trust LibRaw's `sizes.flip`:
    // forcing `user_flip = 0` for the sensor-space camera crop also zeroes it.)
    img.apply_orientation(crate::thumbnails::exif_orientation(path));
    Ok(img)
}

unsafe fn decode_with_handle(
    lr: *mut ffi::libraw_data_t,
    c_path: &CString,
) -> Result<DynamicImage, String> {
    let rc = ffi::libraw_open_file(lr, c_path.as_ptr());
    if rc != 0 {
        return Err(format!("libraw_open_file failed ({rc})"));
    }
    let rc = ffi::libraw_unpack(lr);
    if rc != 0 {
        return Err(format!("libraw_unpack failed ({rc})"));
    }

    // Output params: 8-bit, sRGB, camera white balance. `user_flip = 0` keeps the output
    // in sensor orientation, the one the camera's rectangle below is stated in; the display
    // orientation is applied afterwards from EXIF.
    (*lr).params.use_camera_wb = 1;
    (*lr).params.output_bps = 8;
    (*lr).params.output_color = 1; // sRGB primaries
    (*lr).params.user_flip = 0;
    // True sRGB transfer curve (power 2.4, linear-toe slope 12.92). LibRaw's default is
    // BT.709 (2.222 / 4.5), which every consumer then mis-displays as sRGB — ~0.3 EV
    // darker in the midtones. Everything downstream (encode, upload targets) assumes
    // untagged 8-bit output is sRGB, so encode it as actual sRGB.
    (*lr).params.gamm[0] = 1.0 / 2.4;
    (*lr).params.gamm[1] = 12.92;
    // Disable LibRaw's per-image auto-brightness (a histogram stretch). The camera's
    // embedded preview — the proxy the editor and its crop/tone sliders render on — is
    // NOT auto-stretched, so leaving auto-bright on would decode the export a stop or so
    // off the tone the user judged the edit against (K1: editor↔export tone match). With
    // it off, the export's tonal baseline tracks the as-shot exposure the preview shows.
    // The remaining gap — the camera's picture-style tone curve baked into the preview
    // but absent from a plain decode — is closed by the caller via
    // `export::tone_match_to_preview` (histogram matching against the embedded preview),
    // and the shared look pipeline (`plugins::edit::render_image`) then applies the same
    // EV/tone on top of a matching base.
    (*lr).params.no_auto_bright = 1;

    let rc = ffi::libraw_dcraw_process(lr);
    if rc != 0 {
        return Err(format!("libraw_dcraw_process failed ({rc})"));
    }

    // The camera's "default crop": the visible image area the camera JPEG / embedded
    // preview use. LibRaw's full output includes an extra (non-centered) border that we
    // must trim, or the export would be larger than — and mis-framed against — what the
    // editor showed.
    let sizes = (*lr).sizes;

    let mut errc: i32 = 0;
    let img = ffi::libraw_dcraw_make_mem_image(lr, &mut errc);
    if img.is_null() || errc != 0 {
        return Err(format!("libraw_dcraw_make_mem_image failed ({errc})"));
    }
    let decoded = copy_processed_image(img);
    ffi::libraw_dcraw_clear_mem(img);

    // Trim to the camera's visible area (still sensor-oriented; the caller applies EXIF
    // orientation last).
    Ok(crop_to_camera(decoded?, &sizes))
}

/// Crop LibRaw's processed picture to the camera's rectangle.
fn crop_to_camera(img: DynamicImage, sizes: &ffi::libraw_image_sizes_t) -> DynamicImage {
    let (w, h) = (img.width(), img.height());
    let r = camera_rect(sizes, w, h);
    if r == Rect::whole(w, h) {
        return img;
    }
    img.crop_imm(r.x, r.y, r.w, r.h)
}

/// Copy LibRaw's processed-image buffer into an owned [`DynamicImage`]. Only the
/// 8-bit, 3-channel bitmap form is expected (the params above force it).
unsafe fn copy_processed_image(
    img: *mut ffi::libraw_processed_image_t,
) -> Result<DynamicImage, String> {
    let i = &*img;
    if i.colors != 3 || i.bits != 8 {
        return Err(format!(
            "unexpected LibRaw output (colors={}, bits={})",
            i.colors, i.bits
        ));
    }
    let (w, h) = (i.width as u32, i.height as u32);
    let len = i.data_size as usize;
    // `data` is a C flexible array member (`unsigned char data[1]`); the real length is
    // `data_size`. Copy it out before LibRaw frees the buffer.
    let bytes = std::slice::from_raw_parts(i.data.as_ptr(), len).to_vec();
    let rgb = RgbImage::from_raw(w, h, bytes)
        .ok_or_else(|| format!("RGB buffer size mismatch ({len} bytes for {w}x{h})"))?;
    Ok(DynamicImage::ImageRgb8(rgb))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_version_names_the_vendored_snapshot() {
        let v = decoder_version();
        assert!(v.starts_with("0."), "unexpected LibRaw version string {v:?}");
    }

    #[test]
    fn probe_reports_unsupported_without_panicking() {
        let dir = std::env::temp_dir().join(format!("chairphoto-raw-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let not_raw = dir.join("plain.txt");
        std::fs::write(&not_raw, b"this is not a raw file at all").unwrap();
        match probe(&not_raw) {
            RawSupport::Unsupported { reason, .. } => assert!(!reason.is_empty()),
            other => panic!("a text file must not probe as supported: {other:?}"),
        }
        let missing = dir.join("missing.ARW");
        assert!(matches!(probe(&missing), RawSupport::Unsupported { .. }));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_crash_subject_changes_with_the_file_and_names_the_decoder() {
        let dir = std::env::temp_dir().join(format!("chairphoto-raw-subject-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.ARW");
        std::fs::write(&f, b"one").unwrap();
        let first = crash_subject(&f);
        assert!(first.starts_with(decoder_version()), "{first}");
        assert!(first.contains("a.ARW"));
        assert_eq!(first, crash_subject(&f), "stable while the file is unchanged");
        std::fs::write(&f, b"replaced, longer").unwrap();
        assert_ne!(first, crash_subject(&f), "a replaced file gets a fresh chance");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_crash_reason_says_what_happens_instead() {
        let r = crash_reason_text(2);
        assert!(r.contains("2 times") && r.contains("camera preview"), "{r}");
    }

    // --- the camera's rectangle ------------------------------------------------------------

    /// LibRaw's sizes: margins, the picture, the inset (left, top, width, height).
    fn sizes(margins: (u16, u16), picture: (u16, u16), inset: (u16, u16, u16, u16)) -> ffi::libraw_image_sizes_t {
        // SAFETY: a plain C struct of numbers; all zeroes is a valid value.
        let mut s: ffi::libraw_image_sizes_t = unsafe { std::mem::zeroed() };
        (s.left_margin, s.top_margin) = margins;
        (s.width, s.height) = picture;
        let i = &mut s.raw_inset_crops[0];
        (i.cleft, i.ctop, i.cwidth, i.cheight) = inset;
        s
    }

    const fn rect(x: u32, y: u32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }

    /// The sizes LibRaw reports for real files (raw.pixls.us), where the camera's rectangle
    /// lies in its picture — for the Canons, where the embedded JPEG was found in it, to the
    /// pixel — and the rectangle versions had before, as those builds cropped it.
    #[test]
    fn the_cameras_rectangle_comes_off_the_margins_and_the_old_one_stays_as_it_was() {
        type Sizes = ((u16, u16), (u16, u16), (u16, u16, u16, u16));
        let files: [(&str, Sizes, Rect, Rect); 10] = [
            ("Canon 5D Mark II", ((158, 52), (5634, 3752), (168, 56, 5616, 3744)), rect(10, 4, 5616, 3744), rect(168, 56, 5466, 3696)),
            ("Canon 5D Mark III", ((122, 80), (5796, 3870), (140, 96, 5760, 3840)), rect(18, 16, 5760, 3840), rect(140, 96, 5656, 3774)),
            ("Canon R6", ((72, 38), (5496, 3670), (84, 50, 5472, 3648)), rect(12, 12, 5472, 3648), rect(84, 50, 5412, 3620)),
            // Its picture is a pixel short of the inset each way.
            ("Canon R6, 1.6x crop", ((156, 108), (3407, 2271), (156, 108, 3408, 2272)), rect(0, 0, 3407, 2271), rect(156, 108, 3251, 2163)),
            ("Canon M50, 1:1", ((264, 36), (6024, 4020), (1276, 48, 4000, 4000)), rect(1012, 12, 4000, 4000), rect(1276, 48, 4000, 3972)),
            ("Fuji X-T5", ((0, 6), (7752, 5178), (12, 24, 7728, 5149)), rect(12, 18, 7728, 5149), rect(12, 24, 7728, 5149)),
            ("Olympus E-M1 II", ((0, 0), (5240, 3912), (12, 12, 5184, 3888)), rect(12, 12, 5184, 3888), rect(12, 12, 5184, 3888)),
            ("Sony A7 IV", ((0, 0), (7028, 4688), (12, 8, 7008, 4672)), rect(12, 8, 7008, 4672), rect(12, 8, 7008, 4672)),
            ("Pentax K-1, no inset", ((6, 18), (7376, 4932), (0xffff, 0xffff, 0, 0)), rect(0, 0, 7376, 4932), rect(0, 0, 7376, 4932)),
            ("an inset starting inside the masked border", ((20, 10), (100, 80), (12, 4, 90, 70)), rect(0, 0, 82, 64), rect(12, 4, 88, 70)),
        ];
        for (name, (margins, picture, inset), camera, v1) in files {
            let s = sizes(margins, picture, inset);
            let (w, h) = (picture.0 as u32, picture.1 as u32);
            assert_eq!(camera_rect(&s, w, h), camera, "{name}");
            assert_eq!(v1_rect(&s, w, h), v1, "{name}: the frame of versions already saved");
            assert_eq!(visible_size(&s), (camera.w, camera.h), "{name}: the size the badge reports is the decode's");
            assert!(frames_of(&s, w, h).fit(w, h), "{name}");
        }
    }

    /// Without margins — every camera the old crop was right for — the two are one
    /// rectangle, so nothing about those photos changes. Nonsense never panics.
    #[test]
    fn without_margins_the_frames_are_the_same_and_nonsense_is_the_whole_picture() {
        for inset in [(0, 0, 100, 80), (12, 8, 80, 60), (30, 30, 100, 100), (99, 79, 5, 5), (100, 0, 5, 5), (0, 0, 0, 80), (5, 5, 0xffff, 0xffff), (0xffff, 0xffff, 60, 40)] {
            let s = sizes((0, 0), (100, 80), inset);
            assert_eq!(camera_rect(&s, 100, 80), v1_rect(&s, 100, 80), "{inset:?}");
        }
        for inset in [(0, 0, 10, 10), (0xfffe, 0xfffe, 0xfffe, 0xfffe)] {
            let s = sizes((40, 40), (100, 80), inset);
            assert_eq!(camera_rect(&s, 100, 80), Rect::whole(100, 80), "{inset:?}: outside the picture");
        }
    }

    /// Both decodes on a file with margins: the 16-bit one keeps both frames' pixels, the
    /// 8-bit one (engine 1's export) the camera's. Each pixel holds its own position.
    #[test]
    fn the_decodes_keep_the_right_pixels() {
        let s = sizes((12, 8), (60, 40), (15, 10, 54, 36));
        let picture: Vec<u16> = (0..40u16).flat_map(|y| (0..60u16).flat_map(move |x| [x, y, 7])).collect();
        let (w, h, frames, rgb16) = keep_frames(&s, 60, 40, picture.clone());
        assert_eq!(rgb16.len(), (w * h * 3) as usize);
        let first = |r: Rect| r.copy_rgb(&rgb16, w)[..2].to_vec();
        assert_eq!((first(frames.camera), frames.camera.w, frames.camera.h), (vec![3, 2], 54, 36));
        assert_eq!((first(frames.v1), frames.v1.w, frames.v1.h), (vec![15, 10], 45, 30));

        let eight = RgbImage::from_raw(60, 40, picture.iter().map(|&v| v as u8).collect()).unwrap();
        let out = crop_to_camera(DynamicImage::ImageRgb8(eight), &s).to_rgb8();
        assert_eq!((out.dimensions(), out.get_pixel(0, 0).0), ((54, 36), [3, 2, 7]));
    }

    #[test]
    fn decode_linear_honours_abort() {
        let dir = std::env::temp_dir().join(format!("chairphoto-raw-abort-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("x.ARW");
        std::fs::write(&f, b"not a raw").unwrap();
        let tripped = std::sync::atomic::AtomicBool::new(true);
        let err = decode_linear(&f, &tripped).unwrap_err();
        assert!(err.contains("aborted"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Runs only with a real RAW at `CHAIRPHOTO_RAW_FIXTURE`: the linear decode is 16-bit,
    /// the picture size, never brighter than sensor white, and orientation-tagged.
    #[test]
    fn decode_linear_is_16bit_linear_and_never_brightens() {
        let Ok(fixture) = std::env::var("CHAIRPHOTO_RAW_FIXTURE") else {
            println!("SKIPPED: decode_linear_is_16bit_linear_and_never_brightens — set CHAIRPHOTO_RAW_FIXTURE");
            return;
        };
        let t = std::time::Instant::now();
        let d = decode_linear(Path::new(&fixture), &std::sync::atomic::AtomicBool::new(false)).unwrap();
        let camera = d.frames.camera;
        println!("decode_linear: {}x{} in {:.2?}, cam_mul {:?}", camera.w, camera.h, t.elapsed(), d.cam_mul);
        assert_eq!(d.rgb16.len(), d.width as usize * d.height as usize * 3);
        // Linear + no auto-bright: a mid-grey scene sits well below the top — the mean of
        // the whole frame must not be pushed up toward white by a histogram stretch.
        let mean = d.rgb16.iter().map(|&v| v as u64).sum::<u64>() / d.rgb16.len() as u64;
        println!("mean sample {mean} / 65535");
        assert!(mean < 40000, "a linear decode without auto-bright is not this bright");
        if let Ok(expect) = std::env::var("CHAIRPHOTO_RAW_FIXTURE_SIZE") {
            assert_eq!(format!("{}x{}", camera.w, camera.h), expect);
        }
    }

    /// Runs only with a real RAW at `CHAIRPHOTO_RAW_FIXTURE`; announces itself otherwise.
    #[test]
    fn probe_identifies_a_real_raw_fixture() {
        let Ok(fixture) = std::env::var("CHAIRPHOTO_RAW_FIXTURE") else {
            println!("SKIPPED: probe_identifies_a_real_raw_fixture — set CHAIRPHOTO_RAW_FIXTURE to a RAW file");
            return;
        };
        match probe(Path::new(&fixture)) {
            RawSupport::Supported(id) => {
                println!("probe: {} {} {}x{} ({:.2} MP)", id.make, id.model, id.width, id.height,
                    id.width as f64 * id.height as f64 / 1e6);
                assert!(!id.model.is_empty());
                assert!(id.width > 0 && id.height > 0);
                // The picture, not the readout: for a known fixture, pin the exact size.
                if let Ok(expect) = std::env::var("CHAIRPHOTO_RAW_FIXTURE_SIZE") {
                    assert_eq!(format!("{}x{}", id.width, id.height), expect, "visible size");
                }
            }
            RawSupport::Unsupported { reason, .. } => panic!("fixture not supported: {reason}"),
        }
    }
}

/// The camera's frame against the camera's own JPEG, on real files.
#[cfg(test)]
mod camera_frame_tests {
    use super::*;
    use crate::framing::Framing;

    /// Luma, `w` wide.
    struct Grey {
        w: usize,
        h: usize,
        px: Vec<f32>,
    }

    impl Grey {
        fn of(img: &DynamicImage) -> Grey {
            let l = img.to_luma8();
            Grey { w: l.width() as usize, h: l.height() as usize, px: l.into_raw().into_iter().map(f32::from).collect() }
        }

        fn half(&self) -> Grey {
            let (w, h) = (self.w / 2, self.h / 2);
            let at = |x: usize, y: usize| self.px[y * self.w + x];
            let px = (0..w * h).map(|i| (2 * (i % w), 2 * (i / w))).map(|(x, y)| (at(x, y) + at(x + 1, y) + at(x, y + 1) + at(x + 1, y + 1)) / 4.0).collect();
            Grey { w, h, px }
        }
    }

    /// Correlation of `b`'s central `n`×`n` patch with `a`, `b`'s origin at `at` in `a`.
    fn correlation(a: &Grey, b: &Grey, n: usize, at: (i64, i64)) -> f64 {
        let (bx, by) = ((b.w - n) / 2, (b.h - n) / 2);
        let (ax, ay) = (bx as i64 + at.0, by as i64 + at.1);
        if ax < 0 || ay < 0 || ax as usize + n > a.w || ay as usize + n > a.h {
            return f64::MIN;
        }
        let (ax, ay) = (ax as usize, ay as usize);
        let [mut sa, mut sb, mut saa, mut sbb, mut sab] = [0f64; 5];
        for y in 0..n {
            let ra = &a.px[(ay + y) * a.w + ax..][..n];
            let rb = &b.px[(by + y) * b.w + bx..][..n];
            for (p, q) in ra.iter().zip(rb) {
                let (p, q) = (*p as f64, *q as f64);
                sa += p;
                sb += q;
                saa += p * p;
                sbb += q * q;
                sab += p * q;
            }
        }
        let m = (n * n) as f64;
        (sab - sa * sb / m) / ((saa - sa * sa / m) * (sbb - sb * sb / m)).sqrt().max(1e-9)
    }

    /// Where `b`'s origin lies in `a` (within ±280 px), coarse to fine, and how well it matches.
    fn locate(a: Grey, b: Grey) -> ((i64, i64), f64) {
        let mut levels = vec![(a, b)];
        while levels.len() < 5 {
            let (a, b) = levels.last().unwrap();
            levels.push((a.half(), b.half()));
        }
        let (mut at, mut best) = ((0, 0), f64::MIN);
        for (i, (a, b)) in levels.iter().rev().enumerate() {
            let reach: i64 = if i == 0 { 17 } else { 2 };
            at = (at.0 * 2, at.1 * 2);
            let n = b.w.min(b.h).min(2048) / 2;
            let from = at;
            best = f64::MIN;
            for y in from.1 - reach..=from.1 + reach {
                for x in from.0 - reach..=from.0 + reach {
                    let c = correlation(a, b, n, (x, y));
                    if c > best {
                        (at, best) = ((x, y), c);
                    }
                }
            }
        }
        (at, best)
    }

    /// The file's largest embedded JPEG, in sensor orientation as the camera wrote it.
    fn camera_jpeg(path: &Path) -> Option<DynamicImage> {
        let c_path = CString::new(path.to_string_lossy().as_bytes()).ok()?;
        // SAFETY: as in `probe`; a thumbnail's bytes are copied (decoded) before the next one.
        unsafe {
            let lr = ffi::libraw_init(0);
            let mut best: Option<DynamicImage> = None;
            if ffi::libraw_open_file(lr, c_path.as_ptr()) == 0 {
                for i in 0..(*lr).thumbs_list.thumbcount {
                    if ffi::libraw_unpack_thumb_ex(lr, i) != 0 || (*lr).thumbnail.thumb.is_null() {
                        continue;
                    }
                    let t = &(*lr).thumbnail;
                    let bytes = std::slice::from_raw_parts(t.thumb as *const u8, t.tlength as usize);
                    if let Ok(img) = image::load_from_memory(bytes) {
                        if best.as_ref().is_none_or(|b| b.width() < img.width()) {
                            best = Some(img);
                        }
                    }
                }
            }
            ffi::libraw_recycle(lr);
            ffi::libraw_close(lr);
            best
        }
    }

    /// With a folder of RAWs (`CHAIRPHOTO_RAW_CORPUS`): the camera's own JPEG lies at the
    /// origin of an engine-2 render on the camera's frame, and of an engine-1 export's source,
    /// at the same size. Prints the old frame's offset beside it. Judged on full-size JPEGs
    /// that correlate; a smaller one (scaled up to place it), or one the camera warped, is
    /// reported only.
    #[test]
    fn the_camera_jpeg_lies_at_the_camera_frame() {
        let Ok(dir) = std::env::var("CHAIRPHOTO_RAW_CORPUS") else {
            println!("SKIPPED: the_camera_jpeg_lies_at_the_camera_frame — set CHAIRPHOTO_RAW_CORPUS");
            return;
        };
        let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
        files.sort();
        let judged = std::sync::atomic::AtomicUsize::new(0);
        let queue = std::sync::Mutex::new(files);
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| loop {
                    let Some(path) = queue.lock().unwrap().pop() else { break };
                    if check(&path) {
                        judged.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                });
            }
        });
        assert!(judged.into_inner() > 0, "no file in the corpus could be judged");
    }

    /// One file; whether it could be judged.
    fn check(path: &Path) -> bool {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let Some(jpeg) = camera_jpeg(path) else {
            println!("{name}: no embedded JPEG");
            return false;
        };
        let decode = match decode_linear(path, &std::sync::atomic::AtomicBool::new(false)) {
            Ok(d) => d,
            Err(e) => {
                println!("{name}: {e}");
                return false;
            }
        };
        let (w, h) = (decode.frames.camera.w, decode.frames.camera.h);
        let RawSupport::Supported(id) = probe(path) else { panic!("{name}: decoded but not identified") };
        if (id.width, id.height) != (w, h) {
            // LibRaw's processing changes the size of a rotated (Fuji SuperCCD) or non-square
            // pixel (Nikon D1X) picture, which the badge does not follow; no frame is involved.
            assert_eq!(decode.frames.camera, decode.frames.v1, "{name}: the badge's size is the decode's");
            println!("{name}: the badge says {}x{}, the decode is {w}x{h}", id.width, id.height);
        }
        // A pixel short of the JPEG is the decoder's picture, not a scale.
        let full = jpeg.width().abs_diff(w) <= 1 && jpeg.height().abs_diff(h) <= 1;
        if !full && (jpeg.width() as f64 / jpeg.height() as f64 / (w as f64 / h as f64) - 1.0).abs() > 0.01 {
            println!("{name}: the JPEG ({}x{}) is not the frame's shape ({w}x{h})", jpeg.width(), jpeg.height());
            return false;
        }
        let scaled = if full { jpeg.clone() } else { jpeg.resize_exact(w, h, image::imageops::FilterType::Triangle) };
        // Gamma 2 is near enough the camera's curve to correlate.
        let frame = |f: Framing| {
            let r = decode.frames.of(f);
            let px = r.copy_rgb(&decode.rgb16, decode.width).into_iter().map(|v| ((v as f32 / 65535.0).sqrt() * 255.0) as u8).collect();
            DynamicImage::ImageRgb8(RgbImage::from_raw(r.w, r.h, px).unwrap())
        };
        let (at, match_) = locate(Grey::of(&frame(Framing::Camera)), Grey::of(&scaled));
        let (old, _) = locate(Grey::of(&frame(Framing::V1)), Grey::of(&scaled));
        // Engine 1's export source, before the caller's display orientation: the same decode
        // `decode_to_image` returns.
        let c_path = CString::new(path.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: as in `decode_to_image`.
        let export = unsafe {
            let lr = ffi::libraw_init(0);
            let img = decode_with_handle(lr, &c_path);
            ffi::libraw_recycle(lr);
            ffi::libraw_close(lr);
            img.unwrap()
        };
        assert_eq!((export.width(), export.height()), (w, h), "{name}: engine 1's export is the same frame");
        let (one, _) = locate(Grey::of(&export), Grey::of(&scaled));
        println!("{name}: {w}x{h}, camera JPEG {}x{} at {at:?} (engine 1 export {one:?}, old frame {old:?}), match {match_:.3}", jpeg.width(), jpeg.height());
        if !full || match_ < 0.9 {
            println!("{name}: not judged, {}", if full { "the JPEG does not correlate" } else { "the JPEG is not full size" });
            return false;
        }
        for (what, at) in [("engine 2", at), ("engine 1's export", one)] {
            assert!(at.0.abs() <= 1 && at.1.abs() <= 1, "{name}: {what} is off the camera's JPEG by {at:?}");
        }
        true
    }
}

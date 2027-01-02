//! The `.rawf` decode cache (docs/plans/raw-foundation, slice 4): the decoder's 16-bit
//! linear output written to disk once, so a photo opened again — or stepped to as a
//! neighbour — skips the multi-second LibRaw decode and loads in a fraction of a second.
//!
//! # Layout
//!
//! `<cache>/chairphoto/rawf<FORMAT>-<decoder>/<fnv64(key)>.rawf`, where the key is the
//! original's path, mtime (ns) and size — the rule the preview tiers already use — and the
//! directory carries the LibRaw version string, so a decoder upgrade can never serve an old
//! decode. Directories for other decoders or formats are unreachable and [`trim_to`]
//! deletes them outright.
//!
//! # File format (little-endian)
//!
//! ```text
//! magic    8  b"CPRAWF04"
//! width    u32 · height u32 · orientation u8 (EXIF 1–8)
//! frames   8×u32 (the camera's rectangle, then the V1 one: x, y, w, h; `crate::framing`)
//! cam_mul  4×f32 · pre_mul 4×f32 · rgb_cam 9×f32
//! wbct     u8 rows + rows×4 f32 (K, R, G, B)
//! lens     u32 len + JSON of `lens::LensCorrection` (len 0 = none)
//! decoder  u16 len + UTF-8 · key u32 len + UTF-8 (the full key, so an fnv collision reads
//!          as a miss, never as another photo's pixels)
//! pixels   width×height×3 u16, interleaved RGB, row-major
//! ```
//!
//! Uncompressed on purpose: ~400 MB for a 67 MP Sony file, read back in well under a second
//! from NVMe, which is the whole point. Writes go to a temp file renamed into place, so a
//! crash mid-write leaves no half file under the real name. A hit touches the file's mtime,
//! so trimming by mtime is least-recently-used.
//!
//! # Engine 3's decodes
//!
//! Engine 3's picture is not clipped to 0..=1, so it cannot be 16-bit integers; it is kept as
//! half floats (`chairphoto_rawdev::half`), the same size. Its files live in a directory of
//! their own (`rawfe1-<decoder>`), so engine 2's stay valid as they are, and differ in: the
//! magic; the key, which ends in the RAW settings (`RawSettings` as JSON, the engine's
//! revision included), so a decode made another way is a miss; the pixels, half floats; and
//! after them the clip map, one bit per pixel ([`ClipMap`](crate::plugins::edit::ClipMap)).
//! Both kinds count toward the one budget.
//!
//! The picture in them is **not sharpened**, and the key leaves the sharpening out: another
//! amount is the same file. What sharpening it needs ([`Capture`], 13 f32) follows the clip map,
//! after the number of the method that measured it (u32). Files written before there was any
//! sharpening have the magic `CPRAWFE1` and end with the clip map. They still serve every
//! version without sharpening; for one with it they are a miss, and the develop that follows
//! replaces them.
//!
//! # Engine 3's drafts
//!
//! The draft of a file (`develop::draft`, the first picture of an open) lies beside engine 3's
//! decodes with the magic `CPRAWFD1`: the same header with the draft's own size, half floats in
//! sensor orientation, and after them whatever its writer keeps with it (the look measured on
//! it, at most [`MAX_DRAFT_TAIL`] bytes). Its key ends in what a draft depends on
//! ([`CacheKey::drafted_with`]). At screen size it is a tenth of a decode's bytes or less, and
//! it is trimmed with them, least recently used first.
//!
//! Everything here is best-effort: a cache that cannot be read or written just means a
//! decode. It never fails an open.

use crate::develop_source::{RawSettings, Sharpen};
use crate::framing::{Frames, Rect};
use crate::raw::{LinearDecode, PictureInfo};
use chairphoto_rawdev::sharpen::Capture;
use rayon::prelude::*;
use std::io::{BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};

/// Bumped when the file format or the decode contract changes (the decode contract lives in
/// `raw::decode_linear`: bit depth, white balance, clipping, the area and its frames).
/// 2: `pre_mul` and the camera's white-balance table joined the header (Kelvin white
/// balance); format-1 directories are unreachable and trimmed.
/// 3: the camera's lens-correction tables joined the header, so a cache hit with the
/// original unmounted still corrects (docs/plans/lens-corrections).
/// 4: both frames of the picture joined the header and the pixels cover both: a format-3
/// decode of a camera with a masked border was cut to the wrong rectangle.
const FORMAT: u32 = 4;
const MAGIC: &[u8; 8] = b"CPRAWF04";
/// Engine 3's format, counted on its own: `e` keeps it apart from every number of engine 2's.
const FLOAT_FORMAT: &str = "e1";
/// Without a [`Capture`]: what was written before there was sharpening.
const FLOAT_MAGIC_1: &[u8; 8] = b"CPRAWFE1";
const FLOAT_MAGIC: &[u8; 8] = b"CPRAWFE2";
/// A draft: what follows the half floats is its writer's (`develop::draft`).
const DRAFT_MAGIC: &[u8; 8] = b"CPRAWFD1";
/// Far above a packed look (about 4 KB); a longer tail is a damaged file.
const MAX_DRAFT_TAIL: u64 = 64 * 1024;
/// Counted up when a draft of the same file, settings and size would have other pixels for a
/// reason the key does not name (a change to `chairphoto_rawdev::draft`).
const DRAFT_FORMAT: u32 = 1;
/// The sharpening method and the [`Capture`].
const CAPTURE_BYTES: usize = 4 + 13 * 4;
/// Far above any real table set (a few KB of JSON); a larger length is a damaged file.
const MAX_LENS_JSON: usize = 256 * 1024;
const EXT: &str = "rawf";

/// Settings key: the cache's size limit in GB. Default [`DEFAULT_BUDGET_GB`].
pub const BUDGET_KEY: &str = "develop.decodeCacheGb";
/// 20 GB ≈ 50 photos from a 67 MP Sony, ~250 from a 20 MP camera.
pub const DEFAULT_BUDGET_GB: u64 = 20;

/// Engine 3's picture before sharpening as it is kept, in memory for a moment and on disk.
#[derive(Clone, Debug)]
pub struct FloatDecode {
    pub info: PictureInfo,
    /// Interleaved RGB half floats, row-major, in sensor orientation.
    pub half: Vec<u16>,
    /// The clip map's bits, in sensor orientation.
    pub clipped: Vec<u8>,
    /// What sharpening it needs to know. None from a file that does not say: one written before
    /// there was any, or measured by a method this build does not have.
    pub capture: Option<Capture>,
    /// A graphics card drew it. Kept beside the processor's picture, never in its place.
    pub on_card: bool,
}

/// What a cached decode is keyed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheKey {
    key: String,
    decoder: String,
}

impl CacheKey {
    /// The key for `path` as it is on disk right now, for the linked decoder. `None` when the
    /// file cannot be statted.
    pub fn for_file(path: &Path) -> Option<CacheKey> {
        Self::for_file_with(path, crate::raw::decoder_version())
    }

    fn for_file_with(path: &Path, decoder: &str) -> Option<CacheKey> {
        let meta = std::fs::metadata(path).ok()?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Some(CacheKey {
            key: format!("{}|{mtime}|{}", path.display(), meta.len()),
            decoder: decoder.to_string(),
        })
    }

    #[cfg(test)]
    pub(super) fn is_under(&self, dir: &Path) -> bool {
        Path::new(&self.key).starts_with(dir)
    }

    /// The same file developed by engine 3 with `settings`, however sharpened, on the processor
    /// or on a graphics card.
    fn developed_with(&self, settings: &RawSettings, on_card: bool) -> CacheKey {
        let settings = serde_json::to_string(&settings.unsharpened()).unwrap_or_default();
        let card = if on_card { format!("|card{}", chairphoto_rawdev::gpu::REVISION) } else { String::new() };
        CacheKey { key: format!("{}|{settings}{card}", self.key), decoder: self.decoder.clone() }
    }

    /// The same file's draft for a develop with `settings`, at `long_side` pixels or a little
    /// more. Of the settings only the noise reduction reaches a draft; the engine's revision is
    /// named because a draft has to look like that revision's picture.
    fn drafted_with(&self, settings: &RawSettings, long_side: usize) -> CacheKey {
        let key = format!("{}|draft{DRAFT_FORMAT}|rev{}|denoise{}|{long_side}", self.key, settings.rev, settings.denoise);
        CacheKey { key, decoder: self.decoder.clone() }
    }
}

fn fnv1a(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in s.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// The cache's root: `<XDG cache>/chairphoto`.
pub(crate) fn root() -> PathBuf {
    crate::thumbnails::cache_dir().join("chairphoto")
}

/// The directory for this format and decoder. The decoder string is sanitized to a safe
/// file-name component.
fn dir_for(root: &Path, decoder: &str) -> PathBuf {
    format_dir(root, &FORMAT.to_string(), decoder)
}

/// [`dir_for`] for engine 3's decodes.
fn float_dir_for(root: &Path, decoder: &str) -> PathBuf {
    format_dir(root, FLOAT_FORMAT, decoder)
}

fn format_dir(root: &Path, format: &str, decoder: &str) -> PathBuf {
    let safe: String = decoder
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' })
        .collect();
    root.join(format!("rawf{format}-{safe}"))
}

fn path_in(root: &Path, key: &CacheKey) -> PathBuf {
    file_in(&dir_for(root, &key.decoder), key)
}

fn file_in(dir: &Path, key: &CacheKey) -> PathBuf {
    dir.join(format!("{:016x}.{EXT}", fnv1a(&key.key)))
}

/// Where `key`'s decode lives (whether or not it exists yet).
pub fn cache_path(key: &CacheKey) -> PathBuf {
    path_in(&root(), key)
}

/// The cached decode for `key`, or `None` on a miss, a mismatch, or any read error.
pub fn read(key: &CacheKey) -> Option<LinearDecode> {
    read_in(&root(), key)
}

pub(crate) fn read_in(root: &Path, key: &CacheKey) -> Option<LinearDecode> {
    let Body { info, frames, samples: rgb16, .. } = read_file(&path_in(root, key), &[MAGIC], key)?;
    let PictureInfo { width, height, orientation, cam_mul, pre_mul, rgb_cam, wbct, lens } = info;
    Some(LinearDecode { width, height, frames: frames?, rgb16, orientation, cam_mul, pre_mul, rgb_cam, wbct, lens })
}

/// [`read_unpacked_in`] the plain way, and nothing unpacked.
#[cfg(test)]
pub(crate) fn read_float_in(root: &Path, file: &CacheKey, settings: &RawSettings, on_card: bool) -> Option<FloatDecode> {
    let key = file.developed_with(settings, on_card);
    let path = file_in(&float_dir_for(root, &key.decoder), &key);
    let Body { info, samples, tail, .. } = read_file(&path, float_magics(settings), &key)?;
    float_decode(info, samples, tail, settings, on_card)
}

/// Engine 3's cached picture of `file` with `settings` — not sharpened yet — or `None` as for
/// [`read`]. A file that cannot be sharpened as `settings` ask is a miss. `on_card`: the one a
/// graphics card drew, which is another file.
///
/// Its values are unpacked as they are read, a part on every core at a time; `half` is empty.
/// `None` as well once `stop` says so.
pub(crate) fn read_unpacked_in(root: &Path, file: &CacheKey, settings: &RawSettings, on_card: bool, stop: &(dyn Fn() -> bool + Sync)) -> Option<(FloatDecode, Vec<f32>)> {
    let key = file.developed_with(settings, on_card);
    let path = file_in(&float_dir_for(root, &key.decoder), &key);
    let f = std::fs::File::open(&path).ok()?;
    let len = f.metadata().ok()?.len();
    let Head { info, samples, samples_at, tail, .. } = read_head(&mut std::io::BufReader::new(&f), float_magics(settings), &key, len)?;
    let mut rgb = vec![0f32; samples];
    rgb.par_chunks_mut(PART)
        .enumerate()
        .map_init(Vec::new, |half, (i, rgb)| {
            if stop() {
                return None;
            }
            if half.len() != rgb.len() {
                *half = vec![0u16; rgb.len()]; // not `resize`: a loop in an unoptimized build
            }
            read_at(&f, half, samples_at + (i * PART * 2) as u64)?;
            chairphoto_rawdev::half::unpack_into(rgb, half);
            Some(())
        })
        .while_some()
        .count()
        .eq(&samples.div_ceil(PART))
        .then_some(())?;
    let mut rest = vec![0u8; tail];
    let mut f = f;
    f.seek(std::io::SeekFrom::Start(samples_at + samples as u64 * 2)).ok()?;
    f.read_exact(&mut rest).ok()?;
    used_now(&path);
    Some((float_decode(info, Vec::new(), rest, settings, on_card)?, rgb))
}

/// Values read at a time by one core.
const PART: usize = 1 << 19;

/// `to.len()` little-endian `u16`s of `f` from byte `at` on, by any number of threads at once.
fn read_at(f: &std::fs::File, to: &mut [u16], at: u64) -> Option<()> {
    // SAFETY: as in [`read_u16s`].
    let bytes = unsafe { std::slice::from_raw_parts_mut(to.as_mut_ptr().cast::<u8>(), to.len() * 2) };
    #[cfg(unix)]
    std::os::unix::fs::FileExt::read_exact_at(f, bytes, at).ok()?;
    #[cfg(windows)]
    {
        let mut done = 0;
        while done < bytes.len() {
            match std::os::windows::fs::FileExt::seek_read(f, &mut bytes[done..], at + done as u64).ok()? {
                0 => return None,
                n => done += n,
            }
        }
    }
    if cfg!(target_endian = "big") {
        to.iter_mut().for_each(|v| *v = u16::from_le(*v));
    }
    Some(())
}

fn float_magics(settings: &RawSettings) -> &'static [&'static [u8; 8]] {
    if settings.sharpen.is_some() { &[FLOAT_MAGIC] } else { &[FLOAT_MAGIC, FLOAT_MAGIC_1] }
}

/// What follows the samples, taken apart; `None` when it cannot be sharpened as `settings` ask.
fn float_decode(info: PictureInfo, half: Vec<u16>, mut clipped: Vec<u8>, settings: &RawSettings, on_card: bool) -> Option<FloatDecode> {
    let measured = clipped.split_off(clip_bytes(info.width as u64 * info.height as u64) as usize);
    let capture = capture_from(&measured);
    if settings.sharpen.is_some() && capture.is_none() {
        return None;
    }
    Some(FloatDecode { info, half, clipped, capture, on_card })
}

/// Whether [`read_unpacked_in`] has a file to read; it may still turn out damaged.
pub(crate) fn has_float_in(root: &Path, file: &CacheKey, settings: &RawSettings, on_card: bool) -> bool {
    let key = file.developed_with(settings, on_card);
    let Ok(mut f) = std::fs::File::open(file_in(&float_dir_for(root, &key.decoder), &key)) else { return false };
    let mut magic = [0u8; 8];
    settings.sharpen.is_none() || f.read_exact(&mut magic).is_ok() && &magic == FLOAT_MAGIC
}

/// How many bytes [`read_unpacked_in`]'s file takes; `None` when there is none.
pub(crate) fn float_bytes_in(root: &Path, file: &CacheKey, settings: &RawSettings, on_card: bool) -> Option<u64> {
    let key = file.developed_with(settings, on_card);
    std::fs::metadata(file_in(&float_dir_for(root, &key.decoder), &key)).ok().map(|m| m.len())
}

/// The cached draft of `file` for a develop with `settings`: its header (the draft's own width
/// and height), half floats, and what its writer kept after them. `None` as for [`read`].
pub(crate) fn read_draft_in(root: &Path, file: &CacheKey, settings: &RawSettings, long_side: usize) -> Option<(PictureInfo, Vec<u16>, Vec<u8>)> {
    let key = file.drafted_with(settings, long_side);
    let Body { info, samples, tail, .. } = read_file(&file_in(&float_dir_for(root, &key.decoder), &key), &[DRAFT_MAGIC], &key)?;
    Some((info, samples, tail))
}

/// Keep a draft: `info` with the draft's width and height, `half` its half floats, `tail`
/// whatever the writer wants back with them.
pub(crate) fn write_draft_in(
    root: &Path,
    file: &CacheKey,
    settings: &RawSettings,
    long_side: usize,
    info: &PictureInfo,
    half: &[u16],
    tail: &[u8],
) -> Result<(), String> {
    if tail.len() as u64 > MAX_DRAFT_TAIL {
        return Err("too much to keep with a draft".into());
    }
    let key = file.drafted_with(settings, long_side);
    write_file(&file_in(&float_dir_for(root, &key.decoder), &key), DRAFT_MAGIC, &key, info, None, half, tail)
}

fn capture_bytes(c: &Capture) -> Vec<u8> {
    let values = [c.radius].into_iter().chain(c.noise).chain(c.full.into_iter().flatten());
    Sharpen::METHOD.to_le_bytes().into_iter().chain(values.flat_map(|v| v.to_bits().to_le_bytes())).collect()
}

/// `None` when there is nothing, or another method measured it.
fn capture_from(mut b: &[u8]) -> Option<Capture> {
    if read_u32(&mut b)? != Sharpen::METHOD {
        return None;
    }
    let mut v = [0f32; 13];
    for v in &mut v {
        *v = read_f32(&mut b)?;
    }
    let row = |i: usize| [v[i], v[i + 1], v[i + 2]];
    Some(Capture { radius: v[0], noise: row(1), full: [row(4), row(7), row(10)] })
}

/// The clip map's length for a picture of `n` pixels.
fn clip_bytes(n: u64) -> u64 {
    n.div_ceil(8)
}

/// What a cache file holds.
struct Body {
    info: PictureInfo,
    /// Engine 2's files only: engine 3 develops the camera's rectangle and nothing else.
    frames: Option<Frames>,
    samples: Vec<u16>,
    /// What follows the samples.
    tail: Vec<u8>,
}

/// How many bytes follow the samples of a picture of `n` pixels.
fn tail_bytes(magic: &[u8; 8], n: u64) -> u64 {
    match magic {
        FLOAT_MAGIC => clip_bytes(n) + CAPTURE_BYTES as u64,
        FLOAT_MAGIC_1 => clip_bytes(n),
        _ => 0,
    }
}

/// A cache file with one of `magics`.
fn read_file(path: &Path, magics: &[&[u8; 8]], key: &CacheKey) -> Option<Body> {
    let file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut r = std::io::BufReader::with_capacity(1 << 20, file);
    let decoded = read_body(&mut r, magics, key, len)?;
    used_now(path);
    Some(decoded)
}

/// Least-recently-used: a hit counts as a use.
fn used_now(path: &Path) {
    if let Ok(f) = std::fs::File::options().write(true).open(path) {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
}

/// What comes before the samples, and how much they and the rest take.
struct Head {
    info: PictureInfo,
    frames: Option<Frames>,
    /// Values, not bytes.
    samples: usize,
    samples_at: u64,
    tail: usize,
}

fn read_body(r: &mut impl Read, magics: &[&[u8; 8]], key: &CacheKey, file_len: u64) -> Option<Body> {
    let Head { info, frames, samples, tail, .. } = read_head(r, magics, key, file_len)?;
    let samples = read_u16s(r, samples)?;
    let mut rest = vec![0u8; tail];
    r.read_exact(&mut rest).ok()?;
    Some(Body { info, frames, samples, tail: rest })
}

/// `None` too when the file is not as long as it has to be.
fn read_head(r: &mut impl Read, magics: &[&[u8; 8]], key: &CacheKey, file_len: u64) -> Option<Head> {
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic).ok()?;
    if !magics.contains(&&magic) {
        return None;
    }
    let width = read_u32(r)?;
    let height = read_u32(r)?;
    let mut o = [0u8; 1];
    r.read_exact(&mut o).ok()?;
    let orientation = image::metadata::Orientation::from_exif(o[0])?;
    let frames = if &magic == MAGIC { Some(Frames { camera: read_rect(r)?, v1: read_rect(r)? }) } else { None };
    if frames.is_some_and(|f| !f.fit(width, height)) {
        return None; // damaged: a miss, never pixels from outside the decode
    }
    let mut cam_mul = [0f32; 4];
    for v in &mut cam_mul {
        *v = read_f32(r)?;
    }
    let mut pre_mul = [0f32; 4];
    for v in &mut pre_mul {
        *v = read_f32(r)?;
    }
    let mut rgb_cam = [[0f32; 3]; 3];
    for row in &mut rgb_cam {
        for v in row.iter_mut() {
            *v = read_f32(r)?;
        }
    }
    let mut n_wbct = [0u8; 1];
    r.read_exact(&mut n_wbct).ok()?;
    let mut wbct = Vec::with_capacity(n_wbct[0] as usize);
    for _ in 0..n_wbct[0] {
        wbct.push([read_f32(r)?, read_f32(r)?, read_f32(r)?, read_f32(r)?]);
    }
    let lens_len = read_u32(r)? as usize;
    if lens_len > MAX_LENS_JSON {
        return None;
    }
    let lens = if lens_len == 0 {
        None
    } else {
        let mut b = vec![0u8; lens_len];
        r.read_exact(&mut b).ok()?;
        let lens: crate::lens::LensCorrection = serde_json::from_slice(&b).ok()?;
        // Damaged tables are a miss (a fresh decode reads them again), never a hit that
        // silently renders uncorrected.
        if !lens.validate() {
            return None;
        }
        Some(lens)
    };
    let decoder_len = read_u16(r)? as usize;
    let decoder = read_string(r, decoder_len)?;
    let key_len = read_u32(r)? as usize;
    let stored_key = read_string(r, key_len)?;
    if decoder != key.decoder || stored_key != key.key {
        return None; // another decoder, or an fnv collision: a miss, never other pixels
    }
    let pixels = (width as u64).checked_mul(height as u64)?;
    let (n, tail) = (pixels.checked_mul(3)?, tail_bytes(&magic, pixels));
    let placed = if frames.is_some() { 32 } else { 0 };
    let header = 8 + 4 + 4 + 1 + placed + 16 + 16 + 36 + 1 + 16 * wbct.len() as u64 + 4 + lens_len as u64 + 2 + decoder.len() as u64 + 4 + stored_key.len() as u64;
    let tail = match &magic {
        // As long as its writer made it, within reason.
        DRAFT_MAGIC => file_len.checked_sub(header + n * 2).filter(|t| *t <= MAX_DRAFT_TAIL)?,
        _ => tail,
    };
    if header + n * 2 + tail != file_len {
        return None; // truncated or padded: not a file this writer produced
    }
    let info = PictureInfo { width, height, orientation, cam_mul, pre_mul, rgb_cam, wbct, lens };
    Some(Head { info, frames, samples: n as usize, samples_at: header, tail: tail as usize })
}

/// Read `n` little-endian `u16`s. On a little-endian machine the file's bytes already are
/// the values, so they are read straight into the buffer with no per-value loop — which
/// matters beyond release builds: a 67 MP decode is 200 million values, and a loop over
/// them takes ~11 s at opt-level 0 (a debug `cargo run`), longer than the LibRaw decode it saves.
fn read_u16s(r: &mut impl Read, n: usize) -> Option<Vec<u16>> {
    let mut v = vec![0u16; n];
    // SAFETY: `v` owns `n` initialised u16s = `2n` bytes; u8 has alignment 1, so viewing
    // that memory as a byte slice is valid for its whole length, and the view ends before
    // `v` is used again.
    let bytes = unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr().cast::<u8>(), n * 2) };
    r.read_exact(bytes).ok()?;
    if cfg!(target_endian = "big") {
        for x in v.iter_mut() {
            *x = u16::from_le(*x);
        }
    }
    Some(v)
}

/// Write `v` as little-endian `u16`s: the buffer's own bytes on a little-endian machine (no
/// per-value loop, see [`read_u16s`]), a chunked conversion otherwise.
fn write_u16s(w: &mut impl Write, v: &[u16]) -> std::io::Result<()> {
    if cfg!(target_endian = "little") {
        // SAFETY: a `&[u16]` of len n is 2n initialised bytes; u8 has alignment 1.
        let bytes = unsafe { std::slice::from_raw_parts(v.as_ptr().cast::<u8>(), v.len() * 2) };
        return w.write_all(bytes);
    }
    let mut buf = Vec::with_capacity(1 << 20);
    for chunk in v.chunks(1 << 19) {
        buf.clear();
        for x in chunk {
            buf.extend_from_slice(&x.to_le_bytes());
        }
        w.write_all(&buf)?;
    }
    Ok(())
}

fn read_u16(r: &mut impl Read) -> Option<u16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b).ok()?;
    Some(u16::from_le_bytes(b))
}
fn read_u32(r: &mut impl Read) -> Option<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).ok()?;
    Some(u32::from_le_bytes(b))
}
fn read_rect(r: &mut impl Read) -> Option<Rect> {
    Some(Rect { x: read_u32(r)?, y: read_u32(r)?, w: read_u32(r)?, h: read_u32(r)? })
}
fn read_f32(r: &mut impl Read) -> Option<f32> {
    read_u32(r).map(f32::from_bits)
}
fn read_string(r: &mut impl Read, len: usize) -> Option<String> {
    if len > 64 * 1024 {
        return None;
    }
    let mut b = vec![0u8; len];
    r.read_exact(&mut b).ok()?;
    String::from_utf8(b).ok()
}

/// Write `d` as `key`'s cached decode: temp file, then rename into place.
pub fn write(key: &CacheKey, d: &LinearDecode) -> Result<(), String> {
    write_in(&root(), key, d)
}

pub(crate) fn write_in(root: &Path, key: &CacheKey, d: &LinearDecode) -> Result<(), String> {
    let info = PictureInfo {
        width: d.width,
        height: d.height,
        orientation: d.orientation,
        cam_mul: d.cam_mul,
        pre_mul: d.pre_mul,
        rgb_cam: d.rgb_cam,
        wbct: d.wbct.clone(),
        lens: d.lens.clone(),
    };
    write_file(&path_in(root, key), MAGIC, key, &info, Some(&d.frames), &d.rgb16, &[])
}

/// Write engine 3's picture of `file` with `settings`, as it is before sharpening.
pub(crate) fn write_float_in(root: &Path, file: &CacheKey, settings: &RawSettings, d: &FloatDecode) -> Result<(), String> {
    let key = file.developed_with(settings, d.on_card);
    let path = file_in(&float_dir_for(root, &key.decoder), &key);
    let Some(capture) = &d.capture else {
        return write_file(&path, FLOAT_MAGIC_1, &key, &d.info, None, &d.half, &d.clipped);
    };
    let tail = [d.clipped.as_slice(), &capture_bytes(capture)].concat();
    write_file(&path, FLOAT_MAGIC, &key, &d.info, None, &d.half, &tail)
}

/// `frames` for engine 2's files, none for engine 3's ([`Body`]).
fn write_file(
    path: &Path,
    magic: &[u8; 8],
    key: &CacheKey,
    d: &PictureInfo,
    frames: Option<&Frames>,
    samples: &[u16],
    tail: &[u8],
) -> Result<(), String> {
    let lens_json = match &d.lens {
        Some(l) => serde_json::to_vec(l).map_err(|e| format!("could not encode the lens tables: {e}"))?,
        None => Vec::new(),
    };
    if lens_json.len() > MAX_LENS_JSON {
        return Err("lens tables too large for the decode cache".into());
    }
    let dir = path.parent().ok_or("cache path has no directory")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    // Unique per process and call, so two writers of one key never share a temp file.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".{:016x}.{}-{n}.tmp", fnv1a(&key.key), std::process::id()));
    let result = (|| -> std::io::Result<()> {
        let mut w = BufWriter::with_capacity(1 << 20, std::fs::File::create(&tmp)?);
        w.write_all(magic)?;
        w.write_all(&d.width.to_le_bytes())?;
        w.write_all(&d.height.to_le_bytes())?;
        w.write_all(&[d.orientation.to_exif()])?;
        for f in frames.iter().flat_map(|f| [f.camera, f.v1]) {
            for v in [f.x, f.y, f.w, f.h] {
                w.write_all(&v.to_le_bytes())?;
            }
        }
        for v in d.cam_mul {
            w.write_all(&v.to_bits().to_le_bytes())?;
        }
        for v in d.pre_mul {
            w.write_all(&v.to_bits().to_le_bytes())?;
        }
        for row in d.rgb_cam {
            for v in row {
                w.write_all(&v.to_bits().to_le_bytes())?;
            }
        }
        let rows = &d.wbct[..d.wbct.len().min(u8::MAX as usize)];
        w.write_all(&[rows.len() as u8])?;
        for row in rows {
            for v in row {
                w.write_all(&v.to_bits().to_le_bytes())?;
            }
        }
        w.write_all(&(lens_json.len() as u32).to_le_bytes())?;
        w.write_all(&lens_json)?;
        w.write_all(&(key.decoder.len() as u16).to_le_bytes())?;
        w.write_all(key.decoder.as_bytes())?;
        w.write_all(&(key.key.len() as u32).to_le_bytes())?;
        w.write_all(key.key.as_bytes())?;
        write_u16s(&mut w, samples)?;
        w.write_all(tail)?;
        w.flush()?;
        Ok(())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("could not write the decode cache: {e}"));
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("could not install the decode cache file: {e}")
    })
}

/// Bytes the cache holds right now, across every format and decoder directory.
pub fn usage_bytes() -> u64 {
    usage_in(&root())
}

fn cache_dirs(root: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(root)
        .map(|d| {
            d.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("rawf"))
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect()
        })
        .unwrap_or_default()
}

/// [`usage_in`] for the tests of what fills the cache.
#[cfg(test)]
pub(crate) fn usage_bytes_in(root: &Path) -> u64 {
    usage_in(root)
}

fn usage_in(root: &Path) -> u64 {
    cache_dirs(root)
        .iter()
        .flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten())
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

/// Bring the cache within `budget_bytes`: delete directories for other decoders or formats
/// (unreachable), leftover temp files, then the least recently used decodes until it fits.
/// Best-effort; returns the bytes freed.
pub fn trim_to(budget_bytes: u64) -> u64 {
    trim_in(&root(), crate::raw::decoder_version(), budget_bytes)
}

pub(crate) fn trim_in(root: &Path, decoder: &str, budget_bytes: u64) -> u64 {
    let current = [dir_for(root, decoder), float_dir_for(root, decoder)];
    let mut freed = 0u64;
    for dir in cache_dirs(root) {
        if !current.contains(&dir) {
            freed += usage_in_dir(&dir);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    let now = std::time::SystemTime::now();
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
    for e in current.iter().flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten()) {
        let p = e.path();
        let Ok(m) = e.metadata() else { continue };
        let name = e.file_name().to_string_lossy().into_owned();
        let mtime = m.modified().unwrap_or(now);
        if name.ends_with(".tmp") {
            // A writer that died mid-write. A live one is at most seconds old.
            if now.duration_since(mtime).map(|d| d.as_secs() > 600).unwrap_or(false) {
                freed += m.len();
                let _ = std::fs::remove_file(&p);
            }
            continue;
        }
        if p.extension().is_some_and(|x| x == EXT) {
            files.push((mtime, m.len(), p));
        }
    }
    let mut total: u64 = files.iter().map(|(_, len, _)| len).sum();
    files.sort_by_key(|(mtime, _, _)| *mtime); // oldest first
    for (_, len, path) in files {
        if total <= budget_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= len;
            freed += len;
        }
    }
    freed
}

fn usage_in_dir(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::metadata::Orientation;

    fn root(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("chairphoto-rawf-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn decode(w: u32, h: u32, seed: u16) -> LinearDecode {
        LinearDecode {
            width: w,
            height: h,
            frames: Frames::whole(w, h),
            rgb16: (0..w * h * 3).map(|i| (i as u16).wrapping_mul(31).wrapping_add(seed)).collect(),
            orientation: Orientation::Rotate90,
            cam_mul: [2.1, 1.0, 1.6, 1.0],
            pre_mul: [2.4, 1.0, 1.3, 0.0],
            rgb_cam: [[1.7, -0.6, -0.1], [-0.2, 1.5, -0.3], [0.0, -0.4, 1.4]],
            wbct: vec![[2500.0, 1395.0, 1024.0, 3366.0], [6000.0, 2561.0, 1024.0, 1518.0]],
            lens: None,
        }
    }

    /// Tables shaped like an A7 IV + FE 85mm F1.8 frame's (vignetting and CA, no distortion).
    fn lens() -> crate::lens::LensCorrection {
        let knots: Vec<f32> = (0..16).map(|i| i as f32 / 15.0).collect();
        let radial = |values: Vec<f32>| crate::lens::Radial { knots: knots.clone(), values };
        crate::lens::LensCorrection {
            source: "Sony built-in".into(),
            vignetting: Some(radial((0..16).map(|i| 1.0 + i as f32 * 0.05).collect())),
            distortion: None,
            chromatic: Some([radial(vec![0.9998; 16]), radial(vec![1.0003; 16])]),
        }
    }

    fn key(k: &str, decoder: &str) -> CacheKey {
        CacheKey { key: k.into(), decoder: decoder.into() }
    }

    /// Ignored bench: a cache hit's cost on a 67 MP-sized decode, split into the file read
    /// and the conversion to the engine's working image. Run in both profiles:
    /// `cargo test [--release] develop::cache::tests::bench_cache_hit -- --ignored --nocapture`.
    #[test]
    #[ignore = "decode-cache bench; prints timings"]
    fn bench_cache_hit() {
        let r = root("bench");
        let (w, h) = (6656u32, 9984u32); // the A7R VI picture, portrait
        let d = decode(w, h, 3);
        let k = key("/bench.ARW|1|1", "dec");
        let t = std::time::Instant::now();
        write_in(&r, &k, &d).unwrap();
        let write = t.elapsed();
        drop(d);
        let t = std::time::Instant::now();
        let back = read_in(&r, &k).unwrap();
        let read = t.elapsed();
        let t = std::time::Instant::now();
        let img = crate::develop::working_image_from(back);
        let convert = t.elapsed();
        println!(
            "{{\"bench\":\"cache_hit\",\"profile\":\"{}\",\"px\":\"{w}x{h}\",\"write_ms\":{},\"read_ms\":{},\"to_working_ms\":{},\"working_mb\":{}}}",
            crate::plugins::edit::timing::PROFILE,
            write.as_millis(),
            read.as_millis(),
            convert.as_millis(),
            img.bytes() / (1024 * 1024)
        );
        std::fs::remove_dir_all(&r).ok();
    }

    #[test]
    fn cache_roundtrip_is_lossless() {
        let r = root("roundtrip");
        let d = decode(37, 21, 7);
        let k = key("/photos/a.ARW|123|456", "0.22.0-test");
        write_in(&r, &k, &d).unwrap();
        let back = read_in(&r, &k).expect("a hit");
        assert_eq!((back.width, back.height), (37, 21));
        assert_eq!(back.rgb16, d.rgb16);
        assert_eq!(back.orientation, d.orientation);
        assert_eq!(back.cam_mul, d.cam_mul);
        assert_eq!(back.pre_mul, d.pre_mul);
        assert_eq!(back.wbct, d.wbct);
        assert_eq!(back.rgb_cam, d.rgb_cam);
        assert_eq!(back.lens, None);
        // No temp file is left behind.
        let dir = dir_for(&r, "0.22.0-test");
        assert!(std::fs::read_dir(&dir).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().ends_with(".tmp")));
        std::fs::remove_dir_all(&r).ok();
    }

    /// Both frames ride in the header; ones that do not lie in the pixels are a miss.
    #[test]
    fn cache_roundtrip_keeps_the_frames_and_refuses_impossible_ones() {
        let r = root("frames");
        let frames = Frames { camera: Rect::whole(8, 5), v1: Rect { x: 3, y: 2, w: 6, h: 4 } };
        let d = LinearDecode { frames, ..decode(9, 6, 2) };
        let k = key("/photos/c.CR2|1|2", "dec");
        write_in(&r, &k, &d).unwrap();
        assert_eq!(read_in(&r, &k).expect("a hit").frames, frames);
        let outside = Frames { v1: Rect { x: 4, y: 2, w: 6, h: 4 }, ..frames };
        write_in(&r, &k, &LinearDecode { frames: outside, ..decode(9, 6, 2) }).unwrap();
        assert!(read_in(&r, &k).is_none());
        std::fs::remove_dir_all(&r).ok();
    }

    /// The lens tables ride in the header: a hit with the original unmounted still has them.
    #[test]
    fn cache_roundtrip_keeps_the_lens_tables() {
        let r = root("lens");
        let d = LinearDecode { lens: Some(lens()), ..decode(9, 5, 2) };
        let k = key("/photos/b.ARW|1|2", "dec");
        write_in(&r, &k, &d).unwrap();
        let back = read_in(&r, &k).expect("a hit");
        assert_eq!(back.lens, d.lens);
        assert_eq!(back.rgb16, d.rgb16);
        std::fs::remove_dir_all(&r).ok();
    }

    /// The file is little-endian whatever the host: the first pixel value 0x0102 is stored
    /// as the bytes 02 01 right after the header.
    #[test]
    fn pixels_are_stored_little_endian() {
        let r = root("endian");
        let mut d = decode(1, 1, 0);
        d.rgb16 = vec![0x0102, 0x0304, 0x0506];
        let k = key("/e|1|1", "dec");
        write_in(&r, &k, &d).unwrap();
        let bytes = std::fs::read(path_in(&r, &k)).unwrap();
        assert_eq!(&bytes[bytes.len() - 6..], &[0x02, 0x01, 0x04, 0x03, 0x06, 0x05]);
        assert_eq!(read_in(&r, &k).unwrap().rgb16, d.rgb16);
        std::fs::remove_dir_all(&r).ok();
    }

    fn floats(w: u32, h: u32) -> FloatDecode {
        let d = decode(w, h, 0);
        FloatDecode {
            info: PictureInfo {
                width: w,
                height: h,
                orientation: d.orientation,
                cam_mul: d.cam_mul,
                pre_mul: d.pre_mul,
                rgb_cam: d.rgb_cam,
                wbct: d.wbct,
                lens: Some(lens()),
            },
            half: chairphoto_rawdev::half::pack(&(0..w * h * 3).map(|i| i as f32 * 0.03 - 0.5).collect::<Vec<_>>()),
            clipped: (0..(w * h).div_ceil(8)).map(|i| i as u8).collect(),
            capture: Some(measured()),
            on_card: false,
        }
    }

    /// Read on every core and unpacked on the way, it is what reading and then unpacking gives: a
    /// picture of several parts, the last one short. A file cut short is a miss for both.
    #[test]
    fn a_float_decode_read_in_parts_is_the_same() {
        let r = root("float-parts");
        let k = key("/photos/a.ARW|1|2", "dec");
        let settings = crate::develop::engine3::new_settings();
        let mut d = floats(701, 603);
        assert!(d.half.len() > 2 * PART && !d.half.len().is_multiple_of(PART));
        d.half.iter_mut().enumerate().for_each(|(i, v)| *v = (i * 7919 % 0x7bff) as u16);
        write_float_in(&r, &k, &settings, &d).unwrap();
        let whole = read_float_in(&r, &k, &settings, false).expect("a hit");
        let (parts, rgb) = read_unpacked_in(&r, &k, &settings, false, &|| false).expect("a hit");
        assert!(rgb == chairphoto_rawdev::half::unpack(&d.half));
        assert!(parts.half.is_empty() && whole.half == d.half);
        assert_eq!((&parts.info, &parts.clipped, parts.capture), (&whole.info, &whole.clipped, whole.capture));
        assert!(read_unpacked_in(&r, &k, &settings, false, &|| true).is_none(), "stopped");
        let key = k.developed_with(&settings, false);
        let path = file_in(&float_dir_for(&r, &key.decoder), &key);
        std::fs::File::options().write(true).open(&path).unwrap().set_len(std::fs::metadata(&path).unwrap().len() - 1).unwrap();
        assert!(read_unpacked_in(&r, &k, &settings, false, &|| false).is_none() && read_float_in(&r, &k, &settings, false).is_none());
        std::fs::remove_dir_all(&r).ok();
    }

    /// Thirteen different numbers.
    fn measured() -> Capture {
        let v: [f32; 13] = std::array::from_fn(|i| 0.8 + i as f32 / 7.0);
        Capture { radius: v[0], noise: [v[1], v[2], v[3]], full: [[v[4], v[5], v[6]], [v[7], v[8], v[9]], [v[10], v[11], v[12]]] }
    }

    /// Each revision's picture has its own file, and so has a graphics card's of either; one is
    /// never read for another.
    #[test]
    fn revisions_and_a_graphics_cards_pictures_lie_side_by_side() {
        let r = root("float-card");
        let k = key("/photos/a.ARW|1|2", "dec");
        let new = crate::develop::engine3::new_settings();
        let all: Vec<_> = (chairphoto_rawdev::OLDEST..=chairphoto_rawdev::REVISION)
            .flat_map(|rev| [false, true].map(|on_card| (RawSettings { rev, ..new.clone() }, on_card)))
            .collect();
        for (i, (settings, on_card)) in all.iter().enumerate() {
            assert!(!has_float_in(&r, &k, settings, *on_card), "{i}");
            let d = FloatDecode { on_card: *on_card, half: vec![i as u16; 3 * 13 * 7], ..floats(13, 7) };
            write_float_in(&r, &k, settings, &d).unwrap();
        }
        for (i, (settings, on_card)) in all.iter().enumerate() {
            let back = read_float_in(&r, &k, settings, *on_card).expect("a hit");
            assert_eq!((back.half[0], back.on_card), (i as u16, *on_card));
        }
    }

    /// Engine 3's entry: lossless, its own file beside engine 2's of the same photo, and only
    /// for the settings it was made with.
    #[test]
    fn a_float_decode_round_trips_beside_the_integer_one() {
        let r = root("float");
        let (k, d) = (key("/photos/a.ARW|1|2", "dec"), floats(13, 7));
        let made = crate::develop::engine3::new_settings();
        write_float_in(&r, &k, &made, &d).unwrap();
        assert!(read_in(&r, &k).is_none(), "never read as engine 2's");
        assert!(!has_float_in(&r, &k, &made, true) && read_float_in(&r, &k, &made, true).is_none(), "a graphics card's is another file");
        assert!(has_float_in(&r, &k, &made, false) && !has_float_in(&r, &k, &RawSettings { denoise: 0.5, ..made.clone() }, false));
        write_in(&r, &k, &decode(13, 7, 1)).unwrap();
        let back = read_float_in(&r, &k, &made, false).expect("a hit");
        assert_eq!((back.info, back.half, back.clipped), (d.info.clone(), d.half.clone(), d.clipped.clone()));
        assert_eq!(back.capture, d.capture);
        assert_eq!(read_in(&r, &k).unwrap().rgb16, decode(13, 7, 1).rgb16);
        for other in [RawSettings { rev: made.rev + 1, ..made.clone() }, RawSettings { denoise: 0.5, ..made.clone() }] {
            assert!(read_float_in(&r, &k, &other, false).is_none(), "{other:?} is another picture");
        }
        // A file cut short by a byte is a miss.
        let path = file_in(&float_dir_for(&r, "dec"), &k.developed_with(&made, false));
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
        assert!(read_float_in(&r, &k, &made, false).is_none());
        std::fs::remove_dir_all(&r).ok();
    }

    /// Every amount is the same file, so changing it develops nothing.
    #[test]
    fn a_float_decode_serves_every_amount_of_sharpening() {
        let r = root("float-amounts");
        let (k, d) = (key("/photos/a.ARW|1|2", "dec"), floats(13, 7));
        let with = |percent| RawSettings { sharpen: Sharpen::of(percent), ..crate::develop::engine3::new_settings() };
        write_float_in(&r, &k, &with(100), &d).unwrap();
        for percent in [0, 1, 40, 100] {
            assert!(has_float_in(&r, &k, &with(percent), false), "{percent}");
            let back = read_float_in(&r, &k, &with(percent), false).expect("a hit");
            assert_eq!((back.half, back.capture), (d.half.clone(), d.capture), "{percent}");
        }
        assert_eq!(std::fs::read_dir(float_dir_for(&r, "dec")).unwrap().count(), 1);
        std::fs::remove_dir_all(&r).ok();
    }

    /// A file from before there was sharpening: found under the same name, by versions without
    /// it only, and replaced by the develop another one needs. So is one another method measured.
    #[test]
    fn a_float_decode_that_was_never_measured_serves_only_versions_without_sharpening() {
        let r = root("float-old");
        let k = key("/photos/a.ARW|1|2", "dec");
        let old = RawSettings::from_record(Some(&serde_json::json!({ "rev": 1 }))).unwrap();
        let new = RawSettings { sharpen: Some(Sharpen::AUTOMATIC), ..old.clone() };
        let (d, unmeasured) = (floats(13, 7), FloatDecode { capture: None, ..floats(13, 7) });
        write_float_in(&r, &k, &old, &unmeasured).unwrap();
        // The name and the bytes the versions before this one wrote.
        let name = format!("{:016x}.rawf", fnv1a(r#"/photos/a.ARW|1|2|{"rev":1}"#));
        let path = r.join("rawfe1-dec").join(name);
        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.starts_with(b"CPRAWFE1") && bytes.ends_with(&d.clipped));
        let back = read_float_in(&r, &k, &old, false).expect("a hit");
        assert_eq!((back.half, back.clipped, back.capture), (d.half.clone(), d.clipped.clone(), None));
        assert!(has_float_in(&r, &k, &old, false) && !has_float_in(&r, &k, &new, false));
        assert!(read_float_in(&r, &k, &new, false).is_none());

        write_float_in(&r, &k, &new, &d).unwrap();
        assert!(path.is_file() && read_float_in(&r, &k, &new, false).is_some());
        assert_eq!(read_float_in(&r, &k, &old, false).unwrap().half, d.half);

        let mut bytes = std::fs::read(&path).unwrap();
        let at = bytes.len() - CAPTURE_BYTES;
        bytes[at..at + 4].copy_from_slice(&(Sharpen::METHOD + 1).to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        assert!(read_float_in(&r, &k, &new, false).is_none(), "another method's measurement");
        assert!(read_float_in(&r, &k, &old, false).is_some());
        std::fs::remove_dir_all(&r).ok();
    }

    // --- drafts ---------------------------------------------------------------------------------

    /// A draft lies beside the decode of the same file and is neither read as it nor in its
    /// place; it is the draft of one noise reduction, revision and size, whatever the sharpening.
    #[test]
    fn a_draft_round_trips_beside_the_decode_and_is_never_read_as_one() {
        let r = root("draft");
        let (k, d) = (key("/photos/a.ARW|1|2", "dec"), floats(13, 7));
        let made = crate::develop::engine3::new_settings();
        let info = PictureInfo { width: 4, height: 2, ..d.info.clone() };
        let half: Vec<u16> = (0..4 * 2 * 3).map(|i| 0x3c00 + i).collect();
        assert!(read_draft_in(&r, &k, &made, 1400).is_none());
        write_draft_in(&r, &k, &made, 1400, &info, &half, b"with it").unwrap();
        assert!(write_draft_in(&r, &k, &made, 2000, &info, &half, &vec![0; MAX_DRAFT_TAIL as usize + 1]).is_err());
        assert!(!has_float_in(&r, &k, &made, false) && read_float_in(&r, &k, &made, false).is_none(), "a draft is no decode");
        write_float_in(&r, &k, &made, &d).unwrap();
        assert_eq!(read_float_in(&r, &k, &made, false).unwrap().half, d.half);
        assert_eq!(read_draft_in(&r, &k, &made, 1400), Some((info.clone(), half.clone(), b"with it".to_vec())));
        // Cut short within the half floats, it is a miss.
        let path = file_in(&float_dir_for(&r, "dec"), &k.drafted_with(&made, 1400));
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() - 9]).unwrap();
        assert!(read_draft_in(&r, &k, &made, 1400).is_none());
        std::fs::write(&path, &bytes).unwrap();
        let other_amount = RawSettings { sharpen: Sharpen::of(40), ..made.clone() };
        assert!(read_draft_in(&r, &k, &other_amount, 1400).is_some(), "no draft is sharpened");
        for other in [RawSettings { rev: made.rev + 1, ..made.clone() }, RawSettings { denoise: 0.5, ..made.clone() }] {
            assert!(read_draft_in(&r, &k, &other, 1400).is_none(), "{other:?} is another picture");
        }
        assert!(read_draft_in(&r, &k, &made, 2000).is_none(), "another size");
        assert!(read_draft_in(&r, &key("/photos/a.ARW|2|2", "dec"), &made, 1400).is_none(), "a changed file");
        // Trimmed with the decodes.
        assert!(trim_in(&r, "dec", 0) > 0);
        assert!(read_draft_in(&r, &k, &made, 1400).is_none());
        std::fs::remove_dir_all(&r).ok();
    }

    /// One budget for both kinds: the least recently used goes first, whichever it is.
    #[test]
    fn trimming_counts_both_engines_decodes() {
        let r = root("trim-both");
        let made = crate::develop::engine3::new_settings();
        let keys: Vec<CacheKey> = (0..2).map(|i| key(&format!("/p{i}.ARW|1|1"), "dec")).collect();
        let mut files = Vec::new();
        for k in &keys {
            write_float_in(&r, k, &made, &floats(10, 10)).unwrap();
            files.push(file_in(&float_dir_for(&r, "dec"), &k.developed_with(&made, false)));
            write_in(&r, k, &decode(10, 10, 0)).unwrap();
            files.push(path_in(&r, k));
        }
        for (i, p) in files.iter().enumerate() {
            let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000 + i as u64 * 60);
            std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
        }
        let size = |p: &PathBuf| std::fs::metadata(p).unwrap().len();
        let budget = size(&files[2]) + size(&files[3]);
        trim_in(&r, "dec", budget);
        assert_eq!(files.iter().map(|p| p.exists()).collect::<Vec<_>>(), [false, false, true, true]);
        assert_eq!(usage_in(&r), budget);
        std::fs::remove_dir_all(&r).ok();
    }

    #[test]
    fn cache_rejects_other_decoder_version() {
        let r = root("decoder");
        let d = decode(8, 8, 1);
        write_in(&r, &key("/p.ARW|1|2", "0.22.0"), &d).unwrap();
        assert!(read_in(&r, &key("/p.ARW|1|2", "0.23.0")).is_none());
        assert!(read_in(&r, &key("/p.ARW|1|2", "0.22.0")).is_some());
        std::fs::remove_dir_all(&r).ok();
    }

    #[test]
    fn a_changed_file_is_a_miss() {
        let r = root("changed");
        let f = r.join("a.ARW");
        std::fs::write(&f, b"one").unwrap();
        let k1 = CacheKey::for_file_with(&f, "dec").unwrap();
        write_in(&r, &k1, &decode(4, 4, 0)).unwrap();
        std::fs::write(&f, b"replaced, and longer").unwrap();
        let k2 = CacheKey::for_file_with(&f, "dec").unwrap();
        assert_ne!(k1, k2);
        assert!(read_in(&r, &k2).is_none());
        std::fs::remove_dir_all(&r).ok();
    }

    #[test]
    fn a_hash_collision_or_a_damaged_file_is_a_miss() {
        let r = root("collide");
        let k = key("/a.ARW|1|1", "dec");
        write_in(&r, &k, &decode(6, 6, 3)).unwrap();
        // Same file name (same hash) but a different stored key: pretend a collision by
        // asking for another key whose path we force to the same file.
        let other = key("/b.ARW|9|9", "dec");
        std::fs::copy(path_in(&r, &k), path_in(&r, &other)).unwrap();
        assert!(read_in(&r, &other).is_none(), "a stored key that differs is never served");
        // Truncated: a miss, not garbage pixels.
        let p = path_in(&r, &k);
        let bytes = std::fs::read(&p).unwrap();
        std::fs::write(&p, &bytes[..bytes.len() - 10]).unwrap();
        assert!(read_in(&r, &k).is_none());
        std::fs::write(&p, b"not a rawf file at all").unwrap();
        assert!(read_in(&r, &k).is_none());
        std::fs::remove_dir_all(&r).ok();
    }

    #[test]
    fn cache_trim_keeps_newest_within_budget() {
        let r = root("trim");
        let mut sizes = Vec::new();
        for i in 0..5 {
            let k = key(&format!("/p{i}.ARW|1|1"), "dec");
            write_in(&r, &k, &decode(10, 10, i)).unwrap();
            let p = path_in(&r, &k);
            // Distinct, increasing mtimes: p0 is the least recently used.
            let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000 + i as u64 * 60);
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(t).unwrap();
            sizes.push(std::fs::metadata(&p).unwrap().len());
        }
        let budget = sizes[2] + sizes[3] + sizes[4];
        let freed = trim_in(&r, "dec", budget);
        assert_eq!(freed, sizes[0] + sizes[1]);
        for i in 0..5 {
            let present = path_in(&r, &key(&format!("/p{i}.ARW|1|1"), "dec")).exists();
            assert_eq!(present, i >= 2, "p{i}");
        }
        assert_eq!(usage_in(&r), budget);
        std::fs::remove_dir_all(&r).ok();
    }

    #[test]
    fn a_read_counts_as_a_use_for_trimming() {
        let r = root("lru");
        let (ka, kb) = (key("/a|1|1", "dec"), key("/b|1|1", "dec"));
        for (i, k) in [&ka, &kb].into_iter().enumerate() {
            write_in(&r, k, &decode(10, 10, i as u16)).unwrap();
            let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000 + i as u64 * 60);
            std::fs::File::options().write(true).open(path_in(&r, k)).unwrap().set_modified(t).unwrap();
        }
        assert!(read_in(&r, &ka).is_some()); // a was older; reading it makes b the oldest
        let one = std::fs::metadata(path_in(&r, &ka)).unwrap().len();
        trim_in(&r, "dec", one);
        assert!(path_in(&r, &ka).exists());
        assert!(!path_in(&r, &kb).exists());
        std::fs::remove_dir_all(&r).ok();
    }

    #[test]
    fn trimming_removes_other_decoders_and_stale_temp_files() {
        let r = root("olddec");
        write_in(&r, &key("/a|1|1", "old"), &decode(4, 4, 0)).unwrap();
        write_in(&r, &key("/a|1|1", "new"), &decode(4, 4, 0)).unwrap();
        let stale = dir_for(&r, "new").join(".dead.tmp");
        std::fs::write(&stale, b"half a file").unwrap();
        let t = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&stale).unwrap().set_modified(t).unwrap();
        let fresh = dir_for(&r, "new").join(".live.tmp");
        std::fs::write(&fresh, b"being written").unwrap();
        trim_in(&r, "new", u64::MAX);
        assert!(!dir_for(&r, "old").exists(), "an old decoder's directory is unreachable");
        assert!(read_in(&r, &key("/a|1|1", "new")).is_some());
        assert!(!stale.exists());
        assert!(fresh.exists(), "a temp file that may still be being written stays");
        std::fs::remove_dir_all(&r).ok();
    }
}

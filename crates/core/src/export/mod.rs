//! One-way export (see docs/storage-and-import.md, "Export"). Resolves each photo's
//! best available original via the catalog resolver and writes it to a destination
//! folder according to a preset. Never touches the catalog or the source files.
//!
//! Presets implemented here (G1):
//! - **Hand-off**: the RAW/original + its existing XMP sidecar (interchange for
//!   darktable/Lightroom — metadata rides in the sidecar).
//! - **Show off**: a JPEG of the version [`Versions`] picks — the photo's Library face, unless
//!   the caller says otherwise — rendered from the full-resolution source. An unedited photo is
//!   the camera's embedded picture when that is big enough for the size asked for; a RAW whose
//!   embedded picture is smaller is developed as a new edit of it would be. Keywords + rating/label + any filled IPTC fields are then
//!   embedded into the JPEG (XMP + legacy IPTC, via exiftool) and mirrored into a paired
//!   `.xmp` sidecar. (Note: rendering runs sequentially; a large Show-off selection is
//!   slow but stays off the UI thread — see the command.)
//!
//! The *Full bundle* preset (RAW + previews + catalog metadata as a `.chairphoto`
//! bundle) is the catalog-merge format and lands with F1.
//!
//! Work is split so file I/O never holds the catalog lock or blocks the UI thread:
//! [`resolve_originals`] runs under the lock (DB + path resolution); [`write_exports`]
//! is pure filesystem work and is called from `spawn_blocking`.

use crate::app::CatalogIdentity;
use crate::catalog::{Catalog, ExportKeywords, IptcFields, PhotoVersion};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExportPreset {
    /// RAW/original + its XMP sidecar.
    HandOff,
    /// A JPEG, sized and encoded as [`JpegOptions`] says.
    ShowOff,
    /// Like Show-off, but resized to Instagram's feed width (1080px) — the platform
    /// downscales anything larger, so this matches what Instagram actually displays
    /// (1080×1080 square, 1080×1350 portrait, …) and avoids a double recompression.
    Instagram,
}

/// Which version of each photo goes out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Versions {
    /// Every photo as the Library shows it: its face (`Catalog::cover_of`), which is the pinned
    /// cover or else the latest edit, and the original only for a photo without one.
    Shown,
    /// The same, but this photo in this version (`None` = the original).
    ShownBut(i64, Option<i64>),
    /// Every photo as it was taken.
    Originals,
}

impl Versions {
    /// The version photo `id` goes out in, `None` for the original. An error when the one asked
    /// for is gone or another photo's: sending the original in its place would be a lie.
    pub fn of(self, catalog: &Catalog, id: i64) -> Result<Option<PhotoVersion>, String> {
        let version = match self {
            Versions::Originals => None,
            Versions::ShownBut(photo, version) if photo == id => version,
            Versions::Shown | Versions::ShownBut(..) => catalog.cover_of(id).map_err(|e| e.to_string())?.map(|(v, ..)| v),
        };
        let Some(vid) = version else { return Ok(None) };
        let found = catalog.get_version(vid).map_err(|e| e.to_string())?.filter(|v| v.photo_id == id);
        found.map(Some).ok_or_else(|| format!("version {vid} of photo {id} no longer exists"))
    }

    /// How many of `photo_ids` go out with an edit.
    pub fn count_edited(self, catalog: &Catalog, photo_ids: &[i64]) -> usize {
        let edited = |id: &&i64| matches!(self.of(catalog, **id), Ok(Some(v)) if edits_anything(&v.edit_json));
        photo_ids.iter().filter(edited).count()
    }
}

/// Whether a version's record changes the picture: an empty or `{}` one has no crop or tone.
fn edits_anything(edit_json: &str) -> bool {
    let t = edit_json.trim();
    !t.is_empty() && t != "{}"
}

/// What the user chooses about a Show-off JPEG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JpegOptions {
    /// Scaled down so that the long edge is at most this, never up; `None` = full size.
    pub long_edge: Option<u32>,
    /// 1 to 100.
    pub quality: u8,
    /// Whether the file says where the photo was taken: its GPS position and the place names
    /// (city, state, country) of its IPTC fields.
    pub location: bool,
}

/// The JPEG quality of an export nobody chose another for.
pub const JPEG_QUALITY: u8 = 92;

impl Default for JpegOptions {
    fn default() -> Self {
        JpegOptions { long_edge: None, quality: JPEG_QUALITY, location: false }
    }
}

/// Instagram's maximum feed image width in pixels. Every supported aspect (square,
/// 4:5 portrait, 1.91:1 landscape, 9:16 story) is 1080 wide, so resizing to this width
/// (preserving aspect, never upscaling) yields the platform-correct pixel size.
const INSTAGRAM_WIDTH: u32 = 1080;

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    pub exported: usize,
    /// Photos whose original couldn't be resolved (offline NAS / missing).
    pub skipped_offline: usize,
    pub errors: usize,
    /// Of the exported: RAWs that could not be developed, so what was written is the picture
    /// the camera put in the file, smaller than was asked for or of unknown standing.
    pub from_preview: usize,
}

/// One resolved photo: its best available original plus the keywords to emit (G2). For
/// a Show-off export it also carries the selected version's edit (crop + tone) and name,
/// so the JPEG is rendered from the full-resolution source and filed per-version.
pub struct ResolvedItem {
    /// The catalog photo (the develop session and the offline loader key on it).
    pub photo_id: i64,
    /// The catalog `photo_id` was read from (#259): an engine-2 export reuses a resident
    /// decode only if it is that catalog's photo.
    pub catalog: CatalogIdentity,
    pub original: PathBuf,
    pub keywords: ExportKeywords,
    /// The version going out, `None` for the original.
    pub version_id: Option<i64>,
    /// Its edit record.
    pub edit_json: Option<String>,
    /// Where the frames of a merged burst are, when `edit_json` is one's.
    pub burst: Vec<crate::develop_source::FrameAt>,
    /// The selected version's name, used to disambiguate the output filename.
    pub version_name: Option<String>,
    /// Star rating (0–5); embedded into a Show-off JPEG when > 0.
    pub rating: i64,
    /// Color label (e.g. "Green"); embedded when non-empty.
    pub label: String,
    /// Authored IPTC fields (title/caption/creator/…); only filled fields are embedded.
    pub iptc: IptcFields,
    /// The photo's non-destructive user rotation (`photos.user_rotation`, degrees
    /// clockwise). A JPEG export turns its pixels by it after the edit, as the loupe and grid
    /// draw the photo (`media::decode_tier` → `thumbnails::rotate_image`), so it goes out the
    /// way the user sees it.
    pub rotation: i64,
    /// What a new edit of this photo would be made with, for an unedited RAW that has to be
    /// developed.
    pub new_edit: NewEdit,
}

/// What the catalog knows that a new edit starts from.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NewEdit {
    /// `develop_source::new_edit_engine`.
    pub engine: u32,
    /// The learned look of the photo's camera (`app::camera_looks::of_photo`).
    pub camera_look: Option<String>,
}

impl ResolvedItem {
    /// The version's record, and whether it edits anything; one that does not exports as the
    /// unedited original.
    fn edit(&self) -> (&str, bool) {
        let edit_json = self.edit_json.as_deref().unwrap_or("");
        (edit_json, edits_anything(edit_json))
    }
}

/// How a JPEG export is sized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fit {
    /// The render's own size.
    Full,
    /// Downscaled to this width (the Instagram preset), never upscaled.
    Width(u32),
    /// Downscaled so the long edge is at most this (Flickr/SmugMug); 0 is full size.
    LongEdge(u32),
}

/// What `resolve_originals` produced: the reachable originals to write, plus counts of
/// the ones we couldn't (so the caller reports rather than silently truncating).
pub struct ResolvedExport {
    pub items: Vec<ResolvedItem>,
    pub skipped_offline: usize,
    pub resolve_errors: usize,
}

/// Resolve each photo's best available original and assemble its export keywords (in
/// `languages`; empty = canonical + neutral synonyms). Unreachable originals are
/// counted as `skipped_offline`; resolver errors are counted (not fatal) so one bad
/// row doesn't abort the export. Run this under the catalog lock, then release it.
/// `versions` says which version of each photo is rendered; a photo whose version is gone counts
/// as an error.
pub fn resolve_originals(
    catalog: &Catalog,
    photo_ids: &[i64],
    languages: &[String],
    versions: Versions,
) -> ResolvedExport {
    let mut out = ResolvedExport {
        items: Vec::new(),
        skipped_offline: 0,
        resolve_errors: 0,
    };
    let engine = catalog.get_setting(crate::develop_source::NEW_EDIT_ENGINE_KEY).ok().flatten();
    let engine = crate::develop_source::new_edit_engine(engine.as_deref());
    for &id in photo_ids {
        match catalog.resolve_photo_path(id) {
            Ok(Some(original)) => {
                let keywords = catalog
                    .assemble_export_keywords(id, languages)
                    .unwrap_or_default();
                let version = match versions.of(catalog, id) {
                    Ok(version) => version,
                    Err(e) => {
                        eprintln!("export: {e}");
                        out.resolve_errors += 1;
                        continue;
                    }
                };
                let version_id = version.as_ref().map(|v| v.id);
                let (edit_json, version_name) = version.map(|v| (v.edit_json, v.name)).unzip();
                // Rating/label/IPTC for the metadata stamp (Show-off). Best-effort — a
                // missing photo row or empty IPTC just means fewer fields embedded.
                let (rating, label) = catalog
                    .get_photo(id)
                    .map(|p| (p.rating, p.label))
                    .unwrap_or((0, String::new()));
                let iptc = catalog.get_iptc(id).unwrap_or_default();
                // Read like the loupe's render reads it (`media::resolve`).
                let rotation = catalog.photo_rotation(id).unwrap_or(0);
                out.items.push(ResolvedItem {
                    photo_id: id,
                    catalog: crate::app::identity_of(catalog),
                    original,
                    keywords,
                    burst: edit_json.as_deref().map(|j| crate::develop_source::burst_frames(catalog, j)).unwrap_or_default(),
                    version_id,
                    edit_json,
                    version_name,
                    rating,
                    label,
                    iptc,
                    rotation,
                    new_edit: NewEdit { engine, camera_look: camera_look(catalog, id) },
                });
            }
            Ok(None) => out.skipped_offline += 1,
            Err(_) => out.resolve_errors += 1,
        }
    }
    out
}

#[cfg(all(feature = "edit", feature = "raw"))]
fn camera_look(catalog: &Catalog, id: i64) -> Option<String> {
    crate::app::camera_looks::of_photo(catalog, id)
}

#[cfg(not(all(feature = "edit", feature = "raw")))]
fn camera_look(_: &Catalog, _: i64) -> Option<String> {
    None
}

/// Write the resolved originals to `dest_dir` using `preset`, plus an optional reach
/// `hashtags` bundle as `hashtags.txt` (G3 — distribution labels, kept separate from
/// the per-photo content keywords). Pure filesystem work — safe to call from
/// `spawn_blocking`. Creates `dest_dir` if needed.
pub fn write_exports(
    resolved: &ResolvedExport,
    preset: ExportPreset,
    dest_dir: &Path,
    hashtags: &[String],
) -> Result<ExportResult, String> {
    let never = std::sync::atomic::AtomicBool::new(false);
    write_exports_with(resolved, preset, JpegOptions::default(), dest_dir, hashtags, &never, &|_, _| {}).map(|run| run.result)
}

/// What [`write_exports_with`] did: its counts, and whether `abort` stopped it early.
#[derive(Debug, Clone)]
pub struct ExportRun {
    pub result: ExportResult,
    /// The abort flag tripped: the photos after `result.exported + errors` were not
    /// written, and neither was `hashtags.txt`.
    pub stopped: bool,
}

/// [`write_exports`], checking `abort` before each photo — a tripped flag stops it there
/// (what was written stays; it is a destination copy, never an original) — and reporting
/// `on_progress(done, total)` once before the first photo and after each one.
pub fn write_exports_with(
    resolved: &ResolvedExport,
    preset: ExportPreset,
    jpeg: JpegOptions,
    dest_dir: &Path,
    hashtags: &[String],
    abort: &std::sync::atomic::AtomicBool,
    on_progress: &dyn Fn(usize, usize),
) -> Result<ExportRun, String> {
    write_exports_hooked(resolved, preset, jpeg, dest_dir, hashtags, abort, on_progress, &|_| {})
}

/// [`write_exports_with`], calling `before_write(target)` once each photo's destination name
/// is reserved and before its bytes are written — where a test lets an overlapping export of
/// the same folder run.
#[allow(clippy::too_many_arguments)]
fn write_exports_hooked(
    resolved: &ResolvedExport,
    preset: ExportPreset,
    jpeg: JpegOptions,
    dest_dir: &Path,
    hashtags: &[String],
    abort: &std::sync::atomic::AtomicBool,
    on_progress: &dyn Fn(usize, usize),
    before_write: &dyn Fn(&Path),
) -> Result<ExportRun, String> {
    use std::sync::atomic::Ordering;
    if abort.load(Ordering::Relaxed) {
        return Ok(ExportRun {
            result: ExportResult { skipped_offline: resolved.skipped_offline, errors: resolved.resolve_errors, ..ExportResult::default() },
            stopped: true,
        });
    }
    std::fs::create_dir_all(dest_dir).map_err(|e| e.to_string())?;
    let mut result = ExportResult {
        skipped_offline: resolved.skipped_offline,
        errors: resolved.resolve_errors,
        ..ExportResult::default()
    };
    let total = resolved.items.len();
    on_progress(0, total);
    for (i, item) in resolved.items.iter().enumerate() {
        if abort.load(Ordering::Relaxed) {
            return Ok(ExportRun { result, stopped: true });
        }
        let outcome = match preset {
            ExportPreset::HandOff => export_handoff(item, dest_dir, before_write).map(|()| Made::AsAsked),
            ExportPreset::ShowOff => export_jpeg(item, dest_dir, Fit::LongEdge(jpeg.long_edge.unwrap_or(0)), jpeg, before_write),
            ExportPreset::Instagram => export_jpeg(item, dest_dir, Fit::Width(INSTAGRAM_WIDTH), jpeg, before_write),
        };
        match outcome {
            Ok(made) => {
                result.exported += 1;
                result.from_preview += usize::from(made == Made::FromPreview);
            }
            Err(e) => {
                eprintln!("export: {} failed: {e}", item.original.display());
                result.errors += 1;
            }
        }
        on_progress(i + 1, total);
    }
    if !hashtags.is_empty() {
        // Best-effort, like the keyword write: photos are already exported, so a failed
        // hashtags.txt write must not discard the whole ExportResult.
        if let Err(e) = replace_file(&dest_dir.join("hashtags.txt"), hashtags.join(" ").as_bytes()) {
            eprintln!("export: hashtags.txt write failed: {e}");
            result.errors += 1;
        }
    }
    Ok(ExportRun { result, stopped: false })
}

/// Removes both of [`reserve_destination`]'s reserved files — the primary and its empty
/// sidecar — unless [`disarm`](Self::disarm) is called first. Guards the window between
/// reserving a hand-off export's names and finishing the copy: an I/O error anywhere in
/// that window (the RAW copy, or the sidecar copy that follows it), or a panic in
/// `before_write`, leaves neither an empty nor a half-written placeholder (#212) — only a
/// panic that aborts the process instead of unwinding skips this, same as any other `Drop`.
struct ReservedPair<'a> {
    target: &'a Path,
    sidecar: &'a Path,
    armed: bool,
}

impl<'a> ReservedPair<'a> {
    fn new(target: &'a Path, sidecar: &'a Path) -> Self {
        ReservedPair { target, sidecar, armed: true }
    }

    /// The export landed: leave both reserved files as they are.
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for ReservedPair<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(self.target);
            let _ = std::fs::remove_file(self.sidecar);
        }
    }
}

/// Copy the original next to its XMP sidecar (if one exists), never overwriting an
/// existing file in the destination (duplicate names — possible across volumes — get a
/// " (n)" suffix; the sidecar is renamed to stay paired with its original). Then emit
/// the assembled keywords into the destination sidecar (merge-safe, G2). The names are
/// reserved before anything is written ([`reserve_destination`]), so an overlapping export
/// of the same folder never writes into this one's files.
fn export_handoff(item: &ResolvedItem, dest_dir: &Path, before_write: &dyn Fn(&Path)) -> Result<(), String> {
    let original = &item.original;
    let name = original
        .file_name()
        .ok_or_else(|| "original has no file name".to_string())?;
    let (target, mut out) = reserve_destination(&dest_dir.join(name))?;
    let target_sidecar = crate::xmp::sidecar_path(&target);
    // Both names are this export's own until `disarm()`: a half-copied original, or one
    // copied but missing its sidecar, must not look exported.
    let guard = ReservedPair::new(&target, &target_sidecar);
    before_write(&target);
    let mut src = std::fs::File::open(original).map_err(|e| e.to_string())?;
    std::io::copy(&mut src, &mut out).map_err(|e| e.to_string())?;
    // Carry over the original's permission bits: `fs::copy` does this, but the destination
    // here must stay `reserve_destination`'s exclusive-create reservation (never a fresh
    // file `fs::copy` would create), so the copy itself is `io::copy` into the open handle,
    // which does not. Read the mode from the still-open source handle and apply it through
    // the still-open destination handle (`fchmod`, not a path lookup): a path-based
    // `metadata`/`set_permissions` after dropping both handles would follow whatever
    // `target` resolves to *then* — a TOCTOU if something swapped it for a symlink in the
    // gap. Mode bits only (`& 0o777`); never setuid/setgid.
    #[cfg(unix)]
    if let Ok(meta) = src.metadata() {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        let _ = out.set_permissions(std::fs::Permissions::from_mode(mode));
    }
    drop(out);
    drop(src);

    let sidecar = crate::xmp::sidecar_path(original);
    if sidecar.is_file() {
        // Pair the sidecar with the (possibly disambiguated) target via the same
        // convention the keyword writer uses. The destination is this export's own
        // reserved (empty) file.
        std::fs::copy(&sidecar, &target_sidecar).map_err(|e| e.to_string())?;
    } else {
        // No sidecar to copy: release the empty reservation so the keyword writer creates
        // a fresh one. Nothing else writes `<target>.xmp` — that would need `target`, which
        // this export holds.
        let _ = std::fs::remove_file(&target_sidecar);
    }
    guard.disarm();
    // Emit keywords into the destination sidecar (merges into the copied one, or
    // creates it). Best-effort: the RAW + sidecar are already exported, so a malformed
    // foreign sidecar that can't be parsed must not fail the whole item — log and move on.
    if let Err(e) = crate::xmp::write_keywords(&target, &item.keywords.flat, &item.keywords.hierarchical)
    {
        eprintln!("export: keyword write failed for {}: {e}", target.display());
    }
    // Rating/label + any filled IPTC into the same destination sidecar (keywords above
    // handled them). Best-effort — the RAW is already exported.
    if let Err(e) = embed_sidecar_metadata(&crate::xmp::sidecar_path(&target), item) {
        eprintln!("export: hand-off metadata write failed for {}: {e}", target.display());
    }
    Ok(())
}

/// Write rating/label + filled IPTC fields into a hand-off destination sidecar (the `.xmp`
/// next to the copied RAW) via exiftool — merge-safe (only the named XMP tags change;
/// keywords and foreign develop data are preserved). No-op when nothing is set.
fn embed_sidecar_metadata(sidecar: &Path, item: &ResolvedItem) -> Result<(), String> {
    if !sidecar.is_file() {
        return Ok(());
    }
    let mut args: Vec<String> = Vec::new();
    if item.rating > 0 {
        args.push(format!("-XMP:Rating={}", item.rating));
    }
    push_if(&mut args, "XMP:Label", &item.label);
    let f = &item.iptc;
    push_if(&mut args, "XMP-dc:Description", &f.description);
    push_if(&mut args, "XMP-photoshop:Headline", &f.headline);
    push_if(&mut args, "XMP-dc:Title", &f.title);
    push_if(&mut args, "XMP-dc:Creator", &f.creator);
    push_if(&mut args, "XMP-dc:Rights", &f.copyright);
    push_if(&mut args, "XMP-photoshop:Credit", &f.credit);
    push_if(&mut args, "XMP-photoshop:Source", &f.source);
    push_if(&mut args, "XMP-photoshop:City", &f.city);
    push_if(&mut args, "XMP-photoshop:State", &f.state);
    push_if(&mut args, "XMP-photoshop:Country", &f.country);
    push_if(&mut args, "XMP-iptcCore:CountryCode", &f.country_code);
    if args.is_empty() {
        return Ok(());
    }
    let mut cmd = Command::new("exiftool");
    cmd.arg("-q").arg("-overwrite_original").args(&args).arg(sidecar);
    run_exiftool(cmd)
}

/// Write a `<stem>[ - <version>].jpg` (no overwrite) of [`render_export_jpeg`]'s picture.
fn export_jpeg(
    item: &ResolvedItem,
    dest_dir: &Path,
    fit: Fit,
    options: JpegOptions,
    before_write: &dyn Fn(&Path),
) -> Result<Made, String> {
    let original = &item.original;
    let (jpeg, made) = render_export_jpeg(item, fit, options.quality)?;

    let stem = original
        .file_stem()
        .ok_or_else(|| "original has no file stem".to_string())?;
    let mut name = stem.to_string_lossy().into_owned();
    if let Some(version) = &item.version_name {
        name.push_str(" - ");
        name.push_str(version);
    }
    let mut base = PathBuf::from(dest_dir).join(name);
    base.set_extension("jpg");
    let (target, mut out) = reserve_destination(&base)?;
    // The paired sidecar is written (with `exiftool -o`, which refuses an existing file)
    // only once there is authored metadata: release the empty reservation now. Nothing
    // else writes `<target>.xmp` — that would need `target`, which this export holds.
    let _ = std::fs::remove_file(crate::xmp::sidecar_path(&target));
    before_write(&target);
    let written = std::io::Write::write_all(&mut out, &jpeg);
    drop(out);
    if let Err(e) = written {
        let _ = std::fs::remove_file(&target);
        return Err(e.to_string());
    }

    // Stamp the keywords + rating/label + IPTC into the JPEG and a paired sidecar.
    // Best-effort: the pixels are already written, so a metadata failure (e.g. exiftool
    // missing) must not fail the export — log and move on, like the hand-off keyword write.
    if let Err(e) = embed_export_metadata(&target, item, options.location) {
        eprintln!("export: metadata embed failed for {}: {e}", target.display());
    }
    Ok(made)
}

/// Render a single resolved item to a JPEG at `out_path` (used by the Instagram poster to
/// produce the file it uploads). `max_width` resizes like the export presets; metadata is
/// embedded into the written JPEG. Pure filesystem/CPU work — call from `spawn_blocking`.
pub fn write_item_jpeg(
    item: &ResolvedItem,
    max_width: Option<u32>,
    out_path: &Path,
) -> Result<(), String> {
    write_item(item, max_width.map_or(Fit::Full, Fit::Width), out_path)
}

fn write_item(item: &ResolvedItem, fit: Fit, out_path: &Path) -> Result<(), String> {
    let (jpeg, _) = render_export_jpeg(item, fit, JPEG_QUALITY)?;
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(out_path, jpeg).map_err(|e| e.to_string())?;
    // With the location: docs/localsend.md, docs/flickr.md and docs/smugmug.md promise it.
    if let Err(e) = embed_export_metadata(out_path, item, true) {
        eprintln!("export: metadata embed failed for {}: {e}", out_path.display());
    }
    Ok(())
}

/// Like [`write_item_jpeg`] but applies a per-platform **long-edge** limit instead of a
/// fixed width: the image is downscaled so the longer of its two dimensions does not
/// exceed `max_long_edge`. `None` or `Some(0)` = full resolution (no downscale). Used by
/// the Flickr/SmugMug publish path where the user configures a per-module limit. EXIF/GPS
/// copying and JPEG quality follow the same conventions as `write_item_jpeg`.
pub fn write_item_jpeg_with_long_edge(
    item: &ResolvedItem,
    max_long_edge: Option<u32>,
    out_path: &Path,
) -> Result<(), String> {
    write_item(item, Fit::LongEdge(max_long_edge.unwrap_or(0)), out_path)
}

/// Carry the original's camera EXIF + GPS into the rendered JPEG, then embed the item's
/// keywords, rating/label, and any filled IPTC fields (XMP + legacy IPTC) via exiftool, and
/// mirror the authored metadata into a `<name>.jpg.xmp` sidecar.
///
/// The re-encode (decode → resize → encode) strips all metadata, so without the EXIF copy
/// the export loses make/model/lens/exposure/ISO/date/GPS. Every JPEG export's pixels are
/// already in display orientation — the embedded-preview tier applies the original's EXIF
/// Orientation (`thumbnails::extract_and_decode`), the edited sources are oriented, and the
/// user rotation is baked in ([`render_export_jpeg`]) — so the copied Orientation is reset
/// to 1, or a viewer would turn the picture a second time.
///
/// Without `location` neither the GPS position nor the IPTC place names go in, and so none
/// reach the sidecar either, which is made from the JPEG.
fn embed_export_metadata(jpeg: &Path, item: &ResolvedItem, location: bool) -> Result<(), String> {
    let mut args: Vec<String> = Vec::new();

    // Copy camera EXIF + GPS from the original (first, so our authored tags below win).
    args.push("-tagsfromfile".into());
    args.push(item.original.to_string_lossy().into_owned());
    args.push("-EXIF:all".into());
    args.push(if location { "-GPS:all" } else { "--GPS:all" }.into());
    // The pixels are already upright; don't let a copied Orientation re-rotate them.
    args.push("-Orientation#=1".into());
    // Nor carry what describes the original's stored frame: its IFD1 thumbnail (stored
    // orientation, so a thumbnail-reading viewer would show it sideways) and its pixel size.
    // The size is this file's own, when it can be read.
    args.push("--IFD1:all".into());
    match image::image_dimensions(jpeg) {
        Ok((w, h)) => {
            args.push(format!("-ExifIFD:ExifImageWidth={w}"));
            args.push(format!("-ExifIFD:ExifImageHeight={h}"));
        }
        Err(_) => {
            args.push("--ExifIFD:ExifImageWidth".into());
            args.push("--ExifIFD:ExifImageHeight".into());
        }
    }

    // Keywords: XMP dc:subject + legacy IPTC Keywords (broadest reader support), plus the
    // Lightroom-style hierarchical paths.
    let mut authored = false;
    for kw in &item.keywords.flat {
        args.push(format!("-XMP-dc:Subject={kw}"));
        args.push(format!("-IPTC:Keywords={kw}"));
        authored = true;
    }
    for path in &item.keywords.hierarchical {
        args.push(format!("-XMP-lr:HierarchicalSubject={path}"));
        authored = true;
    }

    if item.rating > 0 {
        args.push(format!("-XMP:Rating={}", item.rating));
        authored = true;
    }
    if push_if(&mut args, "XMP:Label", &item.label) {
        authored = true;
    }

    let f = &item.iptc;
    let iptc_pairs = [
        ("XMP-dc:Description", &f.description),
        ("IPTC:Caption-Abstract", &f.description),
        ("XMP-photoshop:Headline", &f.headline),
        ("XMP-dc:Title", &f.title),
        ("XMP-dc:Creator", &f.creator),
        ("XMP-dc:Rights", &f.copyright),
        ("XMP-photoshop:Credit", &f.credit),
        ("XMP-photoshop:Source", &f.source),
    ];
    let places = [
        ("XMP-photoshop:City", &f.city),
        ("XMP-photoshop:State", &f.state),
        ("XMP-photoshop:Country", &f.country),
        ("XMP-iptcCore:CountryCode", &f.country_code),
    ];
    for (tag, val) in iptc_pairs.into_iter().chain(places.into_iter().filter(|_| location)) {
        if push_if(&mut args, tag, val) {
            authored = true;
        }
    }

    // 1) Embed into the JPEG (always — the EXIF copy applies even to an untagged photo).
    let mut embed = Command::new("exiftool");
    embed.arg("-q").arg("-overwrite_original").args(&args).arg(jpeg);
    run_exiftool(embed)?;

    // 2) Mirror authored metadata into a paired sidecar (skip for an untagged photo). The
    // `-o` form refuses to overwrite, so clear any existing sidecar first — only ever this
    // export's own: `export_jpeg` reserved the name together with the JPEG's.
    if authored {
        let sidecar = crate::xmp::sidecar_path(jpeg);
        let _ = std::fs::remove_file(&sidecar);
        let mut side = Command::new("exiftool");
        side.arg("-q")
            .arg("-tagsfromfile")
            .arg(jpeg)
            .arg("-o")
            .arg(&sidecar);
        run_exiftool(side)?;
    }
    Ok(())
}

/// Append `-<tag>=<val>` when `val` is non-empty (trimmed). Returns whether it appended.
fn push_if(args: &mut Vec<String>, tag: &str, val: &str) -> bool {
    let v = val.trim();
    if v.is_empty() {
        return false;
    }
    args.push(format!("-{tag}={v}"));
    true
}

/// Run an exiftool command, surfacing a non-zero exit (with stderr) as an error.
fn run_exiftool(mut cmd: Command) -> Result<(), String> {
    let out = cmd
        .output()
        .map_err(|e| format!("exiftool not runnable: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(())
}

/// JPEG bytes for every JPEG export (Show-off, Instagram, and `write_item_jpeg*` for
/// LocalSend, slideshow frames and the platform uploads), and what they were made from.
/// An unedited photo is its embedded picture when that is as big as `fit` needs
/// ([`preview_is_enough`]); unturned, at full size and at that picture's own quality or better,
/// its cached bytes as they are. Otherwise the full-resolution source is decoded, the crop +
/// tone applied, the user rotation too, and the result sized to `fit` and encoded.
///
/// The order is the grid's: the edit renders on the photo's own (EXIF-oriented) frame, the
/// frame its crop was drawn on, and the user rotation turns the result
/// (`media::decode_tier` turns a cover thumbnail the same way).
fn render_export_jpeg(item: &ResolvedItem, fit: Fit, quality: u8) -> Result<(Vec<u8>, Made), String> {
    let (_, has_edit) = item.edit();
    let resized = !matches!(fit, Fit::Full | Fit::LongEdge(0));
    let upright = item.rotation.rem_euclid(360) == 0;
    let mut made = Made::AsAsked;
    let mut developed = None;
    if !has_edit && crate::scanner::is_raw(&item.original) && !preview_is_enough(item, fit) {
        match develop_unedited(item) {
            Ok(img) => developed = Some(crate::thumbnails::rotate_image(img, item.rotation)),
            Err(e) => {
                eprintln!("export: {} is the camera's preview, not developed: {e}", item.original.display());
                made = Made::FromPreview;
            }
        }
    }
    // Fast path: ship the embedded full-size preview (already cached for the loupe), which
    // is already in the photo's EXIF orientation. Avoids a needless decode/re-encode.
    if developed.is_none() && !has_edit && !resized && upright && quality >= JPEG_QUALITY {
        return Ok((crate::thumbnails::zoom_bytes(&item.original)?, made));
    }

    // Otherwise we need pixels in hand (to crop, turn and/or resize).
    let img = match developed {
        Some(img) => img,
        None => render_export_image(item)?,
    };
    let img = match fit {
        Fit::Full => img,
        Fit::Width(w) => downscale_to_width(img, w),
        Fit::LongEdge(limit) => downscale_to_long_edge(img, limit),
    };
    Ok((encode_jpeg(&img, quality.clamp(1, 100))?, made))
}

/// What an exported picture was made from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Made {
    /// The source and size asked for.
    AsAsked,
    /// The camera's embedded preview, because the RAW could not be developed.
    FromPreview,
}

/// Cameras write their JPEG a few pixels smaller than the RAW's picture (a Z8's is 8256 wide of
/// 8280). From this share of the RAW's long edge the embedded picture counts as full size.
const FULL_SIZE_SHARE: f64 = 0.98;

/// Whether an unedited RAW's embedded picture has the pixels `fit` asks for: as many as the size
/// wanted, or as the RAW itself. False when nobody can tell how big the RAW is.
fn preview_is_enough(item: &ResolvedItem, fit: Fit) -> bool {
    let Ok(preview) = crate::thumbnails::zoom_bytes(&item.original) else { return false };
    let size = image::ImageReader::new(std::io::Cursor::new(preview)).with_guessed_format().ok().and_then(|r| r.into_dimensions().ok());
    size.is_some_and(|size| is_enough(size, item.rotation.rem_euclid(180) != 0, fit, || raw_long_edge(&item.original)))
}

/// Whether an embedded picture of `size`, which goes out on its side when `turned`, is enough for
/// `fit`. `raw`: the RAW's long edge, asked for only when it matters.
fn is_enough((w, h): (u32, u32), turned: bool, fit: Fit, raw: impl FnOnce() -> Option<u32>) -> bool {
    let wanted = match fit {
        Fit::Width(want) => want <= if turned { h } else { w },
        Fit::LongEdge(want) if want > 0 => want <= w.max(h),
        Fit::Full | Fit::LongEdge(_) => false,
    };
    wanted || raw().is_some_and(|full| w.max(h) as f64 >= full as f64 * FULL_SIZE_SHARE)
}

/// The long edge of the RAW's picture, without decoding it.
#[cfg(feature = "raw")]
fn raw_long_edge(original: &Path) -> Option<u32> {
    match crate::raw::probe(original) {
        crate::raw::RawSupport::Supported(id) => Some(id.width.max(id.height)),
        crate::raw::RawSupport::Unsupported { .. } => None,
    }
}

#[cfg(not(feature = "raw"))]
fn raw_long_edge(_: &Path) -> Option<u32> {
    None
}

/// An unedited RAW at full size, as a new edit of it starts (docs/editing.md): the engine new
/// edits use, and the camera's look or its exposure match.
#[cfg(all(feature = "edit", feature = "raw"))]
fn develop_unedited(item: &ResolvedItem) -> Result<image::DynamicImage, String> {
    use crate::develop::{new_edit, offline, Want};
    let want = Want::New { engine3: item.new_edit.engine == 3 };
    let budget = crate::develop::cache::DEFAULT_BUDGET_GB * 1024 * 1024 * 1024;
    let (token, image) = offline::working_image_for(crate::develop::For::File, item.catalog, item.photo_id, &item.original, &want, budget)?;
    let record = new_edit::record(&item.original, &image, item.new_edit.camera_look.as_deref());
    render_working(item.photo_id, token, image, &record)
}

#[cfg(not(all(feature = "edit", feature = "raw")))]
fn develop_unedited(_: &ResolvedItem) -> Result<image::DynamicImage, String> {
    Err("this build has no RAW engine".into())
}

/// The pixels every JPEG export is made from, and ChairFrame's
/// (`app::chairframe::show_off_frame`): `item`'s version rendered on the photo's EXIF-oriented
/// frame ([`decode_export_source`]), then turned by the user rotation — the photo as the
/// loupe and grid draw it, display-oriented, so a file made from it is tagged Orientation 1.
pub(crate) fn render_export_image(item: &ResolvedItem) -> Result<image::DynamicImage, String> {
    let (edit_json, has_edit) = item.edit();
    let img = decode_export_source(&item.original, item.catalog, item.photo_id, edit_json, has_edit, &item.burst)?;
    Ok(crate::thumbnails::rotate_image(img, item.rotation))
}

/// The image to export: the edited render of the full-res source when there's an edit,
/// else the decoded embedded preview. Falls back to the embedded preview if the `edit`
/// engine is compiled out. `photo_id` is `catalog`'s (#259: an engine-2 export reuses only
/// that catalog's resident decode).
fn decode_export_source(
    original: &Path,
    catalog: CatalogIdentity,
    photo_id: i64,
    edit_json: &str,
    has_edit: bool,
    burst: &[crate::develop_source::FrameAt],
) -> Result<image::DynamicImage, String> {
    #[cfg(feature = "edit")]
    if has_edit {
        // Engines 2 and 3 (docs/editing.md): the same linear working image Develop
        // showed, through the same pipeline at full size — no tone matching.
        if crate::plugins::edit::renders_from_raw(edit_json) {
            #[cfg(feature = "raw")]
            {
                return export_from_raw(original, catalog, photo_id, edit_json, burst);
            }
            #[cfg(not(feature = "raw"))]
            {
                return Err("this version was developed on the RAW engine, which this build lacks".into());
            }
        }
        // The full-res source is already cropped to the camera's visible area and rotated
        // to display orientation (see `full_res_source` → `raw::decode_to_image`), so it
        // matches the frame the crop fractions were drawn on.
        let source = full_res_source(original)?;
        return crate::plugins::edit::render_image(source, edit_json, 0);
    }
    let _ = (edit_json, has_edit, catalog, photo_id, burst);
    let jpeg = crate::thumbnails::zoom_bytes(original)?;
    image::load_from_memory(&jpeg).map_err(|e| e.to_string())
}

/// An export of a version that renders from the RAW: the same working image the view renders (the Develop session's, or
/// one bounded offline load from the `.rawf` cache or the decoder) through the same
/// pipeline at full size — no tone matching — then checked against the view at Fit and
/// tallied (`plugins::edit::parity`). A failed check is logged, never a failed export.
#[cfg(all(feature = "edit", feature = "raw"))]
fn export_from_raw(
    original: &Path,
    catalog: CatalogIdentity,
    photo_id: i64,
    edit_json: &str,
    burst: &[crate::develop_source::FrameAt],
) -> Result<image::DynamicImage, String> {
    let budget = crate::develop::cache::DEFAULT_BUDGET_GB * 1024 * 1024 * 1024;
    let want = crate::develop::Want::for_record(edit_json)?.with_frames(|| burst.to_vec());
    let (token, image) = crate::develop::offline::working_image_for(crate::develop::For::File, catalog, photo_id, original, &want, budget)?;
    render_working(photo_id, token, image, edit_json)
}

/// `edit_json` rendered from `image` at full size, and checked against the view at Fit.
#[cfg(all(feature = "edit", feature = "raw"))]
fn render_working(
    photo_id: i64,
    token: crate::plugins::edit::SourceToken,
    image: std::sync::Arc<crate::plugins::edit::WorkingImage>,
    edit_json: &str,
) -> Result<image::DynamicImage, String> {
    use crate::plugins::edit::{parity, render_image_opts, RenderOpts, RenderSource};
    let out = render_image_opts(
        RenderSource::Working { token: token.clone(), image: image.clone() },
        edit_json,
        0,
        RenderOpts::default(),
    )?;
    match parity::fit_difference(&token, &image, edit_json, &out) {
        Ok(d) => parity::record(d),
        Err(e) => eprintln!("export: parity check skipped for photo {photo_id}: {e}"),
    }
    Ok(out)
}

/// Downscale `img` to `target_width`, preserving aspect; never upscales.
fn downscale_to_width(img: image::DynamicImage, target_width: u32) -> image::DynamicImage {
    use image::GenericImageView;
    let (w, h) = img.dimensions();
    if target_width == 0 || w <= target_width {
        return img;
    }
    let target_height = ((target_width as u64 * h as u64) / w as u64).max(1) as u32;
    img.resize_exact(target_width, target_height, image::imageops::FilterType::Lanczos3)
}

/// Downscale `img` so its long edge (the larger of width and height) does not exceed
/// `limit`, preserving aspect ratio. Never upscales. `limit = 0` is a no-op (full
/// resolution). This is the per-platform upload-size control for Flickr/SmugMug:
/// setting 0 / empty = full resolution (default), otherwise the image is resized down.
pub fn downscale_to_long_edge(img: image::DynamicImage, limit: u32) -> image::DynamicImage {
    use image::GenericImageView;
    if limit == 0 {
        return img;
    }
    let (w, h) = img.dimensions();
    let long_edge = w.max(h);
    if long_edge <= limit {
        // Already within the limit — no resize needed (never upscale).
        return img;
    }
    // Scale both dimensions so the long edge hits `limit` exactly.
    let (tw, th) = if w >= h {
        let th = ((limit as u64 * h as u64) / w as u64).max(1) as u32;
        (limit, th)
    } else {
        let tw = ((limit as u64 * w as u64) / h as u64).max(1) as u32;
        (tw, limit)
    };
    img.resize_exact(tw, th, image::imageops::FilterType::Lanczos3)
}

/// Encode an image to JPEG bytes at `quality` (1–100). Self-contained so JPEG export
/// works even when the `edit` render engine is compiled out.
fn encode_jpeg(img: &image::DynamicImage, quality: u8) -> Result<Vec<u8>, String> {
    use image::codecs::jpeg::JpegEncoder;
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_with_encoder(JpegEncoder::new_with_quality(&mut out, quality))
        .map_err(|e| e.to_string())?;
    Ok(out.into_inner())
}

/// Decode an original at full resolution for edited export. RAW originals go through
/// LibRaw when the `raw` feature is on; otherwise (or for non-RAW originals) we use the
/// best available decode — the embedded full-size preview for RAW, the file itself for
/// JPEG/PNG/etc.
#[cfg(feature = "edit")]
fn full_res_source(original: &Path) -> Result<image::DynamicImage, String> {
    if crate::scanner::is_raw(original) {
        #[cfg(feature = "raw")]
        {
            return crate::raw::decode_to_image(original)
                .map(|img| tone_match_to_preview(img, original));
        }
        #[cfg(not(feature = "raw"))]
        {
            // No RAW decoder: the embedded full-size preview is the best we have. Lower
            // resolution than a true decode, but the crop is still applied correctly.
            let jpeg = crate::thumbnails::zoom_bytes(original)?;
            return image::load_from_memory(&jpeg).map_err(|e| e.to_string());
        }
    }
    // A raster in its EXIF orientation, as the preview tier the edit was drawn on applies it
    // (`thumbnails::decode_oriented`): a bare `image::open` would leave the stored frame.
    use image::ImageDecoder as _;
    let mut decoder = image::ImageReader::open(original)
        .map_err(|e| e.to_string())?
        .with_guessed_format()
        .map_err(|e| e.to_string())?
        .into_decoder()
        .map_err(|e| e.to_string())?;
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    img.apply_orientation(orientation);
    Ok(img)
}

/// Close the tone gap between a plain LibRaw decode and the camera's embedded preview —
/// the proxy every edit was judged on. The camera bakes its picture-style tone curve
/// (S-curve + midtone lift) into the preview; a plain decode has only the sRGB transfer
/// curve, so exported pixels come out flatter and ~0.5–1 EV darker than what the editor
/// showed. Recover the camera's curve as a luma histogram-matching LUT (decode CDF →
/// preview CDF over the same full frame) and apply it per channel, like any tone curve —
/// the decode keeps its full-resolution real pixels, only the tonal mapping is aligned.
/// Best-effort: if the preview can't be read, return the decode unchanged (a darker
/// export beats a failed one).
#[cfg(all(feature = "edit", feature = "raw"))]
fn tone_match_to_preview(img: image::DynamicImage, original: &Path) -> image::DynamicImage {
    let preview = match crate::thumbnails::preview_bytes(original)
        .and_then(|b| image::load_from_memory(&b).map_err(|e| e.to_string()))
    {
        Ok(p) => p,
        Err(_) => return img,
    };
    let lut = tone_match_lut(&luma_histogram(&img), &luma_histogram(&preview));
    let mut rgb = img.into_rgb8();
    for p in rgb.pixels_mut() {
        p.0 = [
            lut[p.0[0] as usize],
            lut[p.0[1] as usize],
            lut[p.0[2] as usize],
        ];
    }
    image::DynamicImage::ImageRgb8(rgb)
}

/// 256-bin histogram of Rec. 709 luma over (gamma-encoded) pixels, subsampled to at most
/// ~1M samples — a tone curve derived from a histogram doesn't need every pixel of a
/// 60 MP frame.
#[cfg(all(feature = "edit", feature = "raw"))]
fn luma_histogram(img: &image::DynamicImage) -> [u64; 256] {
    use image::GenericImageView;
    let (w, h) = img.dimensions();
    let step = (((w as u64 * h as u64) as f64 / 1_000_000.0).sqrt().ceil() as u32).max(1);
    let mut hist = [0u64; 256];
    let mut y = 0;
    while y < h {
        let mut x = 0;
        while x < w {
            let [r, g, b, _] = img.get_pixel(x, y).0;
            let luma = (2126 * r as u32 + 7152 * g as u32 + 722 * b as u32) / 10000;
            hist[luma as usize] += 1;
            x += step;
        }
        y += step;
    }
    hist
}

/// Classic monotonic histogram-matching LUT: map each source level to the smallest
/// target level whose CDF is at least the source level's CDF. Comparisons are done as
/// cross-multiplications so the two histograms may hold different sample counts.
/// Degenerate inputs (either histogram empty) yield the identity.
///
/// Source levels with **no samples** are interpolated between their populated
/// neighbours (and toward 0/255 past the ends) rather than snapped to the previous
/// level: the LUT is applied per RGB channel, and a coloured pixel's channel value can
/// sit at a luma level the histogram never saw — snapping those would band.
#[cfg(all(feature = "edit", feature = "raw"))]
fn tone_match_lut(src: &[u64; 256], dst: &[u64; 256]) -> [u8; 256] {
    let total_src: u64 = src.iter().sum();
    let total_dst: u64 = dst.iter().sum();
    let mut lut = [0u8; 256];
    if total_src == 0 || total_dst == 0 {
        for (i, v) in lut.iter_mut().enumerate() {
            *v = i as u8;
        }
        return lut;
    }
    let mut cum_src = 0u64;
    let mut cum_dst = dst[0];
    let mut j = 0usize;
    for (i, v) in lut.iter_mut().enumerate() {
        cum_src += src[i];
        while j < 255 && cum_dst * total_src < cum_src * total_dst {
            j += 1;
            cum_dst += dst[j];
        }
        *v = j as u8;
    }
    // Interpolate the unpopulated source levels between populated anchors.
    let mut prev: Option<usize> = None;
    for i in 0..256 {
        if src[i] == 0 {
            continue;
        }
        match prev {
            Some(p) => {
                let (a, b) = (lut[p] as i32, lut[i] as i32);
                for k in p + 1..i {
                    lut[k] = (a + (b - a) * (k - p) as i32 / (i - p) as i32) as u8;
                }
            }
            None => {
                // Head: a straight line from 0 up to the first anchor's value.
                let b = lut[i] as i32;
                for k in 0..i {
                    lut[k] = (b * k as i32 / i as i32) as u8;
                }
            }
        }
        prev = Some(i);
    }
    if let Some(p) = prev {
        // Tail: a straight line from the last anchor's value up to 255.
        let a = lut[p] as i32;
        for k in p + 1..256 {
            lut[k] = (a + (255 - a) * (k - p) as i32 / (255 - p) as i32) as u8;
        }
    }
    lut
}

/// Reserve a destination this export owns: the first of `path`, `stem (2).ext`,
/// `stem (3).ext`, … that is free **and** whose `<name>.xmp` sidecar is free, both created
/// with an exclusive create (`O_EXCL`), so a re-export, a duplicate source filename or an
/// overlapping export of the same folder never gets — and never truncates — a name another
/// writer holds. Returns the reserved path and its open, empty file; the sidecar is left
/// reserved (empty) for the caller to fill or remove. On `AlreadyExists` for either name the
/// next candidate is tried (a primary reserved here is released first).
fn reserve_destination(path: &Path) -> Result<(PathBuf, std::fs::File), String> {
    use std::io::ErrorKind::AlreadyExists;
    let create = |p: &Path| std::fs::OpenOptions::new().write(true).create_new(true).open(p);
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|s| s.to_str());
    let candidates = std::iter::once(path.to_path_buf()).chain((2..10_000).map(|n| {
        let mut name = format!("{stem} ({n})");
        if let Some(ext) = ext {
            name.push('.');
            name.push_str(ext);
        }
        dir.join(name)
    }));
    for candidate in candidates {
        let file = match create(&candidate) {
            Ok(f) => f,
            Err(e) if e.kind() == AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", candidate.display())),
        };
        match create(&crate::xmp::sidecar_path(&candidate)) {
            Ok(_) => return Ok((candidate, file)),
            Err(e) => {
                drop(file);
                let _ = std::fs::remove_file(&candidate);
                if e.kind() != AlreadyExists {
                    return Err(format!("{}: {e}", candidate.display()));
                }
            }
        }
    }
    Err(format!("{}: no free name", path.display()))
}

/// Replace `path` whole with `bytes`: written to a temp file of this call's own (exclusive
/// create, beside `path`), then renamed over it. Two exports writing the same `path`
/// (`hashtags.txt`) each leave a complete file — the last rename wins, as React's overwrite
/// did — and neither ever truncates the file the other just wrote.
fn replace_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let tmp = dir.join(format!(".{name}-{}-{}.tmp", std::process::id(), uuid::Uuid::new_v4().simple()));
    let result = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut f| std::io::Write::write_all(&mut f, bytes))
        .and_then(|_| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(all(test, feature = "edit", feature = "raw"))]
mod lens_once;

#[cfg(test)]
mod tests {
    use super::downscale_to_long_edge;
    use image::{DynamicImage, GenericImageView, RgbImage};

    fn make_img(w: u32, h: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::new(w, h))
    }

    // limit = 0 → no resize at all (full resolution).
    #[test]
    fn zero_limit_is_noop() {
        let img = make_img(4000, 3000);
        let out = downscale_to_long_edge(img, 0);
        assert_eq!(out.dimensions(), (4000, 3000));
    }

    // Image already within the limit → returned unchanged (never upscale).
    #[test]
    fn below_limit_untouched() {
        let img = make_img(800, 600);
        let out = downscale_to_long_edge(img, 1080);
        assert_eq!(out.dimensions(), (800, 600));
    }

    // Image exactly at the limit → returned unchanged.
    #[test]
    fn at_limit_untouched() {
        let img = make_img(1080, 720);
        let out = downscale_to_long_edge(img, 1080);
        assert_eq!(out.dimensions(), (1080, 720));
    }

    // Landscape (width > height): long edge is width, scaled to limit.
    #[test]
    fn landscape_scaled_to_limit() {
        let img = make_img(4000, 3000);
        let out = downscale_to_long_edge(img, 2000);
        let (w, h) = out.dimensions();
        assert_eq!(w, 2000, "width should be the limit");
        assert_eq!(h, 1500, "height should be scaled proportionally");
    }

    // Portrait (height > width): long edge is height, scaled to limit.
    #[test]
    fn portrait_scaled_to_limit() {
        let img = make_img(3000, 4000);
        let out = downscale_to_long_edge(img, 2000);
        let (w, h) = out.dimensions();
        assert_eq!(h, 2000, "height should be the limit");
        assert_eq!(w, 1500, "width should be scaled proportionally");
    }

    // Square: both dimensions equal, scaled to limit.
    #[test]
    fn square_scaled_to_limit() {
        let img = make_img(2000, 2000);
        let out = downscale_to_long_edge(img, 1000);
        assert_eq!(out.dimensions(), (1000, 1000));
    }

    // After resize the long edge must not exceed the limit.
    #[test]
    fn long_edge_never_exceeds_limit() {
        for (w, h, limit) in [(5472, 3648, 1080), (3648, 5472, 1080), (1920, 1080, 1080)] {
            let img = make_img(w, h);
            let out = downscale_to_long_edge(img, limit);
            let (ow, oh) = out.dimensions();
            assert!(ow.max(oh) <= limit, "long edge {ow}x{oh} exceeds limit {limit}");
        }
    }

    // Never upscales a small image even if limit is larger.
    #[test]
    fn never_upscales() {
        let img = make_img(400, 300);
        let out = downscale_to_long_edge(img, 2000);
        assert_eq!(out.dimensions(), (400, 300), "should not upscale");
    }
}

/// K1 — editor↔export tone match. The Develop preview (`plugins::edit::render_jpeg`,
/// applied to the cached proxy) and the edited export (`render_export_jpeg`, applied to
/// the full-res source) must produce the **same tone**. They share the look/tone pipeline
/// (`plugins::edit::render_image`); this test proves that a non-trivial edit rendered on
/// the *same source pixels* comes out matching through both public entrypoints, within a
/// small per-pixel tolerance (the only allowed drift is JPEG requantization + the 90-vs-92
/// encode quality difference — never a tonal offset).
#[cfg(all(test, feature = "edit"))]
mod tone_match_tests {
    use super::render_export_jpeg;
    use image::{GenericImageView, Rgb, RgbImage};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_IMAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempJpeg {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TempJpeg {
        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempJpeg {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// The Show-off render of `path`'s version `edit_json`, unturned and full size.
    fn export_of(path: &Path, edit_json: &str) -> Vec<u8> {
        let item = super::ResolvedItem {
            photo_id: 0,
            catalog: crate::app::CatalogIdentity::unopened(1),
            original: path.to_path_buf(),
            keywords: Default::default(),
            edit_json: Some(edit_json.into()),
            burst: Vec::new(),
            version_id: None,
            version_name: None,
            new_edit: super::NewEdit::default(),
            rating: 0,
            label: String::new(),
            iptc: Default::default(),
            rotation: 0,
        };
        render_export_jpeg(&item, super::Fit::Full, super::JPEG_QUALITY).unwrap().0
    }

    fn write_temp_jpeg(prefix: &str, jpeg: &[u8]) -> TempJpeg {
        let seq = TEST_IMAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "chairphoto-{prefix}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("synthetic.jpg");
        std::fs::write(&path, jpeg).unwrap();
        TempJpeg { dir, path }
    }

    /// A synthetic image with a full tonal range and colour so a WB/EV/contrast/B&W edit
    /// exercises the whole look pipeline (a flat patch would hide most divergences). A
    /// horizontal luminance ramp crossed with vertical R/G/B bands.
    fn synthetic() -> RgbImage {
        let (w, h) = (96u32, 64u32);
        RgbImage::from_fn(w, h, |x, y| {
            let l = (x * 255 / (w - 1)) as u8; // 0..255 ramp left→right
            match y * 3 / h {
                0 => Rgb([l, l / 2, l / 4]),   // warm band
                1 => Rgb([l / 4, l, l / 2]),   // green band
                _ => Rgb([l / 2, l / 4, l]),   // cool band
            }
        })
    }

    fn to_jpeg(img: &RgbImage) -> Vec<u8> {
        use image::codecs::jpeg::JpegEncoder;
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img.clone())
            .write_with_encoder(JpegEncoder::new_with_quality(&mut out, 95))
            .unwrap();
        out.into_inner()
    }

    /// Mean absolute per-channel difference between two same-size JPEGs, after decoding.
    fn mean_abs_diff(a: &[u8], b: &[u8]) -> f32 {
        let ia = image::load_from_memory(a).unwrap().to_rgb8();
        let ib = image::load_from_memory(b).unwrap().to_rgb8();
        assert_eq!(ia.dimensions(), ib.dimensions(), "paths must agree on geometry");
        let mut sum = 0f64;
        let mut n = 0u64;
        for (pa, pb) in ia.pixels().zip(ib.pixels()) {
            for c in 0..3 {
                sum += (pa[c] as f64 - pb[c] as f64).abs();
                n += 1;
            }
        }
        (sum / n as f64) as f32
    }

    /// Render `edit_json` on the same source through both public entrypoints and assert
    /// the outputs match tonally. The source is written as a **JPEG file** so the export's
    /// non-RAW decode (`image::open`) and the preview's `render_jpeg` (fed the same JPEG
    /// bytes) start from identical pixels — isolating the render/tone pipeline, which is
    /// the thing this test guards.
    fn assert_paths_match(edit_json: &str, tol: f32) {
        let src = synthetic();
        let jpeg = to_jpeg(&src);

        // Preview path: the shared engine applied to the proxy JPEG.
        let preview = crate::plugins::edit::render_jpeg(&jpeg, edit_json, 0).unwrap();

        // Export path: the real `render_export_jpeg` on a non-RAW source file. `image::open`
        // decodes the JPEG we just wrote, then the same `render_image` runs, so any tonal
        // divergence between the two callers would show up here.
        let source = write_temp_jpeg("tone-match", &jpeg);
        let export = export_of(source.path(), edit_json);

        let diff = mean_abs_diff(&preview, &export);
        assert!(
            diff <= tol,
            "editor↔export tone mismatch for edit {edit_json}: mean |Δ| = {diff} (tol {tol})"
        );
    }

    #[test]
    fn tone_ev_wb_contrast_matches() {
        // A realistic tonal edit: brighten, warm, add contrast, lift shadows.
        assert_paths_match(
            r#"{"tone":{"ev":0.5,"contrast":0.3,"shadows":0.2,"highlights":-0.15,
                       "wb":{"temp":0.4,"tint":-0.2}}}"#,
            2.0,
        );
    }

    #[test]
    fn film_look_matches() {
        // The full film-look stack (B&W mixer, split toning, fade, vignette, grain). Grain
        // is deterministic in normalized image space, so the same source size renders the
        // same pattern through both paths.
        assert_paths_match(
            r#"{"bw":{"enabled":true,"r":0.9,"g":0.15,"b":-0.05},
                "split":{"shadow_hue":35,"shadow_sat":0.25,"highlight_hue":45,
                         "highlight_sat":0.12},
                "fade":0.2,"vignette":-0.3,"grain":{"amount":0.4,"size":1.2,"seed":7}}"#,
            2.0,
        );
    }

    #[test]
    fn crop_plus_tone_matches() {
        // A crop changes geometry identically on both sides (same fractions), and the tone
        // then applies to the same cropped pixels.
        assert_paths_match(
            r#"{"crop":{"x":0.1,"y":0.1,"w":0.8,"h":0.7,"aspect":"1:1"},
                "tone":{"ev":-0.3,"saturation":0.4,"vibrance":0.2}}"#,
            2.0,
        );
    }

    #[test]
    fn zones_record_matches_across_paths() {
        // The Darkroom's tone-strip curve must agree between preview and export like
        // every other tone stage (docs/plans/darkroom, slice 2).
        assert_paths_match(r#"{"zones":[0.6,0.4,0.2,0.0,-0.2,-0.4,-0.2,0.0]}"#, 2.0);
    }

    #[test]
    fn geometry_is_identical_across_paths() {
        // Beyond tone, the two paths must agree on output dimensions for a locked-aspect
        // crop (a per-pixel diff is only meaningful if geometry lines up).
        let src = synthetic();
        let jpeg = to_jpeg(&src);
        let edit = r#"{"crop":{"x":0.0,"y":0.0,"w":0.5,"h":0.6,"aspect":"1:1"}}"#;
        let preview = crate::plugins::edit::render_jpeg(&jpeg, edit, 0).unwrap();
        let source = write_temp_jpeg("geometry-match", &jpeg);
        let export = export_of(source.path(), edit);
        let dp = image::load_from_memory(&preview).unwrap().dimensions();
        let de = image::load_from_memory(&export).unwrap().dimensions();
        assert_eq!(dp, de, "preview {dp:?} and export {de:?} geometry must match");
    }
}

/// The RAW-decode → preview tone match (histogram-matching LUT) that closes the camera
/// picture-style gap: a plain LibRaw decode is flatter/darker than the embedded preview
/// the editor showed, so the export pipeline lifts the decode onto the preview's tone.
#[cfg(all(test, feature = "edit", feature = "raw"))]
mod preview_tone_match_tests {
    use super::{luma_histogram, tone_match_lut};
    use image::{DynamicImage, Rgb, RgbImage};

    /// A gradient image whose luma spans `lo..=hi` — a controllable histogram.
    fn gradient(lo: u8, hi: u8) -> DynamicImage {
        let (w, h) = (64u32, 64u32);
        let span = (hi - lo) as u32;
        DynamicImage::ImageRgb8(RgbImage::from_fn(w, h, |x, _| {
            let v = lo as u32 + x * span / (w - 1);
            Rgb([v as u8, v as u8, v as u8])
        }))
    }

    #[test]
    fn identical_histograms_give_identity() {
        let hist = luma_histogram(&gradient(0, 255));
        let lut = tone_match_lut(&hist, &hist);
        for (i, &v) in lut.iter().enumerate() {
            assert_eq!(v as usize, i, "identity expected at level {i}");
        }
    }

    #[test]
    fn empty_histogram_gives_identity() {
        let empty = [0u64; 256];
        let hist = luma_histogram(&gradient(0, 255));
        for lut in [tone_match_lut(&empty, &hist), tone_match_lut(&hist, &empty)] {
            for (i, &v) in lut.iter().enumerate() {
                assert_eq!(v as usize, i);
            }
        }
    }

    #[test]
    fn dark_source_lifts_toward_bright_target() {
        // Source occupies 0..=127, target the same shape shifted to 64..=191 (the
        // camera-preview situation: same scene, brighter tone curve). Levels the source
        // actually uses must map up by ~the shift.
        let src = luma_histogram(&gradient(0, 127));
        let dst = luma_histogram(&gradient(64, 191));
        let lut = tone_match_lut(&src, &dst);
        for level in [0usize, 32, 64, 96, 127] {
            let mapped = lut[level] as i32;
            let expected = level as i32 + 64;
            assert!(
                (mapped - expected).abs() <= 3,
                "level {level} mapped to {mapped}, expected ≈{expected}"
            );
        }
    }

    #[test]
    fn lut_is_monotonic() {
        // Monotonicity must hold even for disjoint, oddly-shaped histograms — a tone
        // curve that reverses ordering would posterize/solarize the export.
        let src = luma_histogram(&gradient(10, 240));
        let dst = luma_histogram(&gradient(100, 140));
        let lut = tone_match_lut(&src, &dst);
        for i in 1..256 {
            assert!(lut[i] >= lut[i - 1], "LUT reverses at level {i}");
        }
    }

    #[test]
    fn histogram_counts_all_pixels_of_small_images() {
        // Small images are not subsampled (step = 1): every pixel lands in a bin.
        let hist = luma_histogram(&gradient(0, 255));
        assert_eq!(hist.iter().sum::<u64>(), 64 * 64);
    }

    /// Manual end-to-end check against a real RAW + its embedded preview (needs LibRaw
    /// and a real file, so not part of the normal suite):
    ///   CHAIRPHOTO_TEST_RAW=/path/to/photo.ARW cargo test --lib real_raw -- --ignored --nocapture
    /// Asserts the tone-matched full decode lands within 5% mean luma of the preview —
    /// the WYSIWYG contract behind the "Instagram export is much darker" fix.
    #[test]
    #[ignore]
    fn real_raw_decode_tone_matches_preview() {
        let Ok(path) = std::env::var("CHAIRPHOTO_TEST_RAW") else {
            panic!("set CHAIRPHOTO_TEST_RAW to a RAW file path");
        };
        let path = std::path::PathBuf::from(path);
        let mean = |img: &DynamicImage| {
            let h = luma_histogram(img);
            let n: u64 = h.iter().sum();
            h.iter().enumerate().map(|(i, &c)| i as u64 * c).sum::<u64>() as f64
                / (n as f64 * 255.0)
        };
        let decode = super::full_res_source(&path).expect("full-res decode");
        let preview = image::load_from_memory(
            &crate::thumbnails::preview_bytes(&path).expect("embedded preview"),
        )
        .unwrap();
        let (md, mp) = (mean(&decode), mean(&preview));
        println!("tone-matched decode mean {md:.4}, preview mean {mp:.4}");
        assert!(
            (md - mp).abs() / mp < 0.05,
            "decode mean {md:.4} deviates >5% from preview mean {mp:.4}"
        );
    }
}

/// An engine-2 export on a real RAW (`CHAIRPHOTO_RAW_FIXTURE`): the full working image
/// through the view's pipeline — full size, no tone matching — checked against the view
/// and tallied as not differing.
#[cfg(all(test, feature = "edit", feature = "raw"))]
mod engine2_export_tests {
    #[test]
    fn a_raw_engine_export_is_full_size_and_equals_the_view() {
        let Ok(fixture) = std::env::var("CHAIRPHOTO_RAW_FIXTURE") else {
            println!("SKIPPED: a_raw_engine_export_is_full_size_and_equals_the_view — set CHAIRPHOTO_RAW_FIXTURE");
            return;
        };
        // Uses and clears develop's process-global offline slot (#133).
        let _serial = crate::develop::serial();
        let path = std::path::Path::new(&fixture);
        let json = r#"{"engine":2,"frame":2,"display":"camera.2","cameraEv":-0.3,"tone":{"contrast":0.2}}"#;
        let _ = crate::plugins::edit::parity::take();
        let img = super::decode_export_source(path, crate::app::CatalogIdentity::unopened(1), 424242, json, true, &[]).unwrap();
        let (token, image) = crate::develop::offline::working_image_for(crate::develop::For::File, crate::app::CatalogIdentity::unopened(1), 424242, path, &crate::develop::Want::Engine2, 0).unwrap();
        let _ = token;
        assert_eq!((img.width(), img.height()), image.size(crate::framing::Framing::Camera), "full size");
        let tally = crate::plugins::edit::parity::take();
        println!("export {}x{}; parity tally {tally:?}", img.width(), img.height());
        assert_eq!(tally, crate::plugins::edit::parity::ParityTally { checked: 1, differing: 0 });
        crate::develop::offline::clear();
    }
}

// --- the user's rotation in JPEG exports -------------------------------------------------

/// A JPEG export comes out the way the loupe and grid show the photo: its EXIF orientation,
/// then the user's non-destructive rotation (`photos.user_rotation`), baked into the pixels.
/// "Shows" is read the way an orientation-honouring viewer reads the file: its own
/// Orientation tag applied.
#[cfg(test)]
mod user_rotation_tests {
    use super::*;
    use crate::image_pool::{ImageKind, JobKey};
    use crate::test_support::TestTmpDir;
    use image::{DynamicImage, ImageDecoder, Rgb, RgbImage};

    /// Where the red marker sits.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Corner {
        TopLeft,
        TopRight,
        BottomRight,
        BottomLeft,
    }

    /// A 160×90 landscape JPEG, grey, with a red block in its stored top-left corner.
    fn marked_jpeg(dir: &Path, name: &str) -> PathBuf {
        let img = RgbImage::from_fn(160, 90, |x, y| if x < 24 && y < 24 { Rgb([230, 20, 20]) } else { Rgb([128, 128, 128]) });
        let mut bytes = std::io::Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(img)
            .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 95))
            .unwrap();
        let path = dir.join(name);
        std::fs::write(&path, bytes.into_inner()).unwrap();
        path
    }

    /// The one corner whose pixel is red.
    fn red_corner(img: &RgbImage) -> Corner {
        let (w, h) = img.dimensions();
        let red = |x: u32, y: u32| {
            let p = img.get_pixel(x, y);
            p[0] > 180 && p[1] < 80 && p[2] < 80
        };
        let hits: Vec<Corner> = [
            (Corner::TopLeft, 4, 4),
            (Corner::TopRight, w - 5, 4),
            (Corner::BottomRight, w - 5, h - 5),
            (Corner::BottomLeft, 4, h - 5),
        ]
        .into_iter()
        .filter(|&(_, x, y)| red(x, y))
        .map(|(c, _, _)| c)
        .collect();
        assert_eq!(hits.len(), 1, "exactly one red corner, got {hits:?}");
        hits[0]
    }

    /// The file as an orientation-honouring viewer shows it.
    fn as_shown(path: &Path) -> RgbImage {
        let mut decoder = image::ImageReader::open(path).unwrap().with_guessed_format().unwrap().into_decoder().unwrap();
        let orientation = decoder.orientation().unwrap();
        let mut img = DynamicImage::from_decoder(decoder).unwrap();
        img.apply_orientation(orientation);
        img.to_rgb8()
    }

    /// A catalog whose one photo is `name` (made by `make`), turned by `degrees`, open in an
    /// `AppState` so the loupe's own render can be asked for it too.
    struct Rig {
        state: crate::app::AppState,
        id: i64,
        dir: TestTmpDir,
        _cache: std::sync::MutexGuard<'static, ()>,
    }

    impl Rig {
        fn new(tag: &str, make: impl FnOnce(&Path) -> PathBuf, degrees: i64) -> Self {
            let cache = crate::thumbnails::tests::test_lock();
            let dir = TestTmpDir::new(tag);
            std::env::set_var("XDG_CACHE_HOME", dir.join("cache"));
            let root = dir.join("photos");
            std::fs::create_dir_all(&root).unwrap();
            let path = make(&root);
            let catalog = Catalog::open(&dir.join("t.chairphoto"), &root).unwrap();
            let id = catalog.upsert_photo(&path, None, 1, std::fs::metadata(&path).unwrap().len() as i64).unwrap().id;
            catalog.set_photo_rotation(id, degrees).unwrap();
            let state = crate::app::AppState::default();
            *state.catalog.lock().unwrap() = Some(catalog);
            Rig { state, id, dir, _cache: cache }
        }

        fn resolve(&self) -> ResolvedExport {
            crate::app::with_catalog(&self.state, |c| Ok(resolve_originals(c, &[self.id], &[], Versions::Shown))).unwrap()
        }

        /// The loupe's zoom tier of the photo, as the GPUI app draws it.
        fn loupe(&self) -> RgbImage {
            crate::media::render_image(&self.state, JobKey::Photo { id: self.id, kind: ImageKind::Zoom })
                .unwrap()
                .image
                .to_rgb8()
        }

        /// The one JPEG a preset wrote into a fresh folder.
        fn preset(&self, resolved: &ResolvedExport, preset: ExportPreset, tag: &str) -> PathBuf {
            let dest = self.dir.join(tag);
            assert_eq!(write_exports(resolved, preset, &dest, &[]).unwrap().exported, 1, "{tag}");
            let jpgs: Vec<PathBuf> = std::fs::read_dir(&dest)
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.extension().is_some_and(|e| e == "jpg"))
                .collect();
            assert_eq!(jpgs.len(), 1, "{tag}: {jpgs:?}");
            jpgs[0].clone()
        }

        /// Every JPEG render path's output for `resolved`'s one item: the Show-off and
        /// Instagram presets, `write_item_jpeg` (LocalSend, slideshow frames, Instagram
        /// posting) and `write_item_jpeg_with_long_edge` (Flickr/SmugMug), full size.
        fn every_path(&self, resolved: &ResolvedExport, tag: &str) -> Vec<(&'static str, RgbImage)> {
            let item = &resolved.items[0];
            let item_jpeg = self.dir.join(format!("{tag}-item.jpg"));
            write_item_jpeg(item, None, &item_jpeg).unwrap();
            let long_edge = self.dir.join(format!("{tag}-long-edge.jpg"));
            write_item_jpeg_with_long_edge(item, None, &long_edge).unwrap();
            vec![
                ("Show-off", as_shown(&self.preset(resolved, ExportPreset::ShowOff, &format!("{tag}-showoff")))),
                ("Instagram", as_shown(&self.preset(resolved, ExportPreset::Instagram, &format!("{tag}-instagram")))),
                ("write_item_jpeg", as_shown(&item_jpeg)),
                ("write_item_jpeg_with_long_edge", as_shown(&long_edge)),
            ]
        }
    }

    /// The user rotation is clockwise, as the loupe draws it (`thumbnails::rotate_image`).
    const TURNS: [(i64, (u32, u32), Corner); 4] = [
        (0, (160, 90), Corner::TopLeft),
        (90, (90, 160), Corner::TopRight),
        (180, (160, 90), Corner::BottomRight),
        (270, (90, 160), Corner::BottomLeft),
    ];

    /// An unedited landscape photo the user turned: every JPEG path exports it the way the
    /// loupe shows it, from the embedded preview's fast path included.
    #[test]
    fn an_unedited_export_is_turned_by_the_user_rotation() {
        for (degrees, size, corner) in TURNS {
            let rig = Rig::new("export-user-rotation", |root| marked_jpeg(root, "turned.jpg"), degrees);
            let loupe = rig.loupe();
            assert_eq!((loupe.dimensions(), red_corner(&loupe)), (size, corner), "{degrees}°: the loupe");
            for (path, shown) in rig.every_path(&rig.resolve(), "plain") {
                assert_eq!((shown.dimensions(), red_corner(&shown)), (size, corner), "{degrees}°: {path}");
            }
        }
    }

    /// `marked_jpeg` tagged EXIF Orientation 6 (stored landscape, shown portrait), or `None`
    /// without exiftool to tag it.
    fn exif_turned_jpeg(dir: &Path, name: &str) -> Option<PathBuf> {
        let path = marked_jpeg(dir, name);
        let ok = Command::new("exiftool")
            .args(["-q", "-overwrite_original", "-Orientation#=6"])
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        ok.then_some(path)
    }

    /// The loupe for a photo stored landscape with EXIF Orientation 6: turned clockwise by
    /// the tag, then by the user rotation.
    const EXIF_TURNS: [(i64, (u32, u32), Corner); 4] = [
        (0, (90, 160), Corner::TopRight),
        (90, (160, 90), Corner::BottomRight),
        (180, (90, 160), Corner::BottomLeft),
        (270, (160, 90), Corner::TopLeft),
    ];

    /// An unedited photo whose original carries an EXIF Orientation: the exported pixels are
    /// already oriented (the zoom tier applies the tag), so the export must not carry the
    /// tag along for a viewer to apply a second time.
    #[test]
    fn an_exif_oriented_export_is_not_turned_twice() {
        if Command::new("exiftool").arg("-ver").output().is_err() {
            println!("SKIPPED: an_exif_oriented_export_is_not_turned_twice — exiftool not installed");
            return;
        }
        for (degrees, size, corner) in EXIF_TURNS {
            let rig = Rig::new("export-exif-orientation", |root| exif_turned_jpeg(root, "tagged.jpg").unwrap(), degrees);
            let loupe = rig.loupe();
            assert_eq!((loupe.dimensions(), red_corner(&loupe)), (size, corner), "{degrees}°: the loupe");
            for (path, shown) in rig.every_path(&rig.resolve(), "plain") {
                assert_eq!((shown.dimensions(), red_corner(&shown)), (size, corner), "{degrees}°: {path}");
            }
        }
    }

    /// Review L1 (probe R2): the original's EXIF is copied into the export, but not what
    /// describes its stored frame. An Orientation-6 original carrying an IFD1 thumbnail (in
    /// the stored frame) and its stored size: the export has no IFD1 thumbnail for a viewer
    /// to show sideways, Orientation 1, and ExifImageWidth/Height of its own pixels.
    #[test]
    fn an_export_keeps_no_thumbnail_or_size_of_the_stored_frame() {
        if Command::new("exiftool").arg("-ver").output().is_err() {
            println!("SKIPPED: an_export_keeps_no_thumbnail_or_size_of_the_stored_frame — exiftool not installed");
            return;
        }
        let with_thumbnail = |root: &Path| {
            let path = exif_turned_jpeg(root, "tagged.jpg").unwrap();
            let thumb = root.join("thumb.jpg");
            DynamicImage::ImageRgb8(RgbImage::from_pixel(16, 9, Rgb([200, 0, 0]))).save(&thumb).unwrap();
            let ok = Command::new("exiftool")
                .args(["-q", "-overwrite_original", "-ExifImageWidth=160", "-ExifImageHeight=90"])
                .arg(format!("-ThumbnailImage<={}", thumb.display()))
                .arg(&path)
                .status()
                .unwrap();
            assert!(ok.success());
            std::fs::remove_file(&thumb).unwrap();
            path
        };
        let tags = |path: &Path| -> String {
            let out = Command::new("exiftool").args(["-G1", "-a", "-s", "-n"]).arg(path).output().unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        for degrees in [0, 90] {
            let rig = Rig::new("export-ifd1", with_thumbnail, degrees);
            let source = tags(&rig.resolve().items[0].original);
            assert!(source.contains("[IFD1]") && source.contains("ExifImageWidth"), "the fixture: {source}");
            for edited in [false, true] {
                let mut resolved = rig.resolve();
                if edited {
                    resolved.items[0].edit_json = Some(r#"{"tone":{"ev":0.01}}"#.into());
                }
                let tag = format!("{degrees}-{edited}");
                let out = rig.preset(&resolved, ExportPreset::ShowOff, &tag);
                let seen = tags(&out);
                let (w, h) = image::image_dimensions(&out).unwrap();
                assert!(!seen.contains("[IFD1]"), "{tag}: an IFD1 thumbnail is left:\n{seen}");
                let line = |name: &str| seen.lines().find(|l| l.split_whitespace().nth(1) == Some(name)).map(|l| l.rsplit(' ').next().unwrap().to_string());
                assert_eq!(line("Orientation").as_deref(), Some("1"), "{tag}:\n{seen}");
                // The export's size is readable here, so it is written, not only kept off.
                for (name, want) in [("ExifImageWidth", w), ("ExifImageHeight", h)] {
                    assert_eq!(line(name), Some(want.to_string()), "{tag}: {name} is this file's own size:\n{seen}");
                }
            }
        }
    }

    /// An edited version of a JPEG original with an EXIF Orientation: the edit renders on the
    /// oriented frame, the one the Darkroom's proxy and the grid's cover render show
    /// (`preview_bytes`), then the user rotation turns it.
    #[cfg(feature = "edit")]
    #[test]
    fn an_edited_exif_oriented_export_renders_on_the_oriented_frame() {
        if Command::new("exiftool").arg("-ver").output().is_err() {
            println!("SKIPPED: an_edited_exif_oriented_export_renders_on_the_oriented_frame — exiftool not installed");
            return;
        }
        for (degrees, size, corner) in EXIF_TURNS {
            let rig = Rig::new("export-exif-orientation-edit", |root| exif_turned_jpeg(root, "tagged.jpg").unwrap(), degrees);
            let mut resolved = rig.resolve();
            resolved.items[0].edit_json = Some(r#"{"tone":{"ev":0.01}}"#.into());
            for (path, shown) in rig.every_path(&resolved, "edited") {
                assert_eq!((shown.dimensions(), red_corner(&shown)), (size, corner), "{degrees}°: {path}");
            }
        }
    }

    /// An edited version of a turned photo: the edit renders on the photo's own frame, then
    /// the user rotation turns the result, as the grid's cover thumbnail does.
    #[cfg(feature = "edit")]
    #[test]
    fn an_edited_export_is_turned_by_the_user_rotation() {
        for (degrees, size, corner) in TURNS {
            let rig = Rig::new("export-user-rotation-edit", |root| marked_jpeg(root, "turned.jpg"), degrees);
            let mut resolved = rig.resolve();
            resolved.items[0].edit_json = Some(r#"{"tone":{"ev":0.01}}"#.into());
            for (path, shown) in rig.every_path(&resolved, "edited") {
                assert_eq!((shown.dimensions(), red_corner(&shown)), (size, corner), "{degrees}°: {path}");
            }
        }
    }
}

/// What goes out: which version, how big, and with what about the place.
#[cfg(test)]
mod what_goes_out_tests {
    use super::*;
    use crate::test_support::TestTmpDir;

    const CROP: &str = r#"{"crop":{"x":0,"y":0,"w":0.5,"h":1}}"#;

    fn jpeg(path: &Path, w: u32, h: u32) {
        let img = image::RgbImage::from_fn(w, h, |x, y| image::Rgb([(x * 255 / w) as u8, (y * 255 / h) as u8, 90]));
        std::fs::write(path, encode_jpeg(&image::DynamicImage::ImageRgb8(img), 95).unwrap()).unwrap();
    }

    struct Rig {
        catalog: Catalog,
        dir: TestTmpDir,
        _cache: std::sync::MutexGuard<'static, ()>,
    }

    impl Rig {
        fn new(tag: &str) -> Rig {
            let cache = crate::thumbnails::tests::test_lock();
            let dir = TestTmpDir::new(tag);
            std::env::set_var("XDG_CACHE_HOME", dir.join("cache"));
            std::fs::create_dir_all(dir.join("photos")).unwrap();
            let catalog = Catalog::open(&dir.join("t.chairphoto"), &dir.join("photos")).unwrap();
            Rig { catalog, dir, _cache: cache }
        }

        fn add(&self, name: &str) -> i64 {
            self.catalog.upsert_photo(&self.dir.join("photos").join(name), None, 1, 1).unwrap().id
        }

        fn photo(&self, name: &str) -> i64 {
            jpeg(&self.dir.join("photos").join(name), 160, 90);
            self.add(name)
        }

        fn export(&self, ids: &[i64], versions: Versions, options: JpegOptions, to: &str) -> (ExportResult, PathBuf) {
            let dest = self.dir.join(to);
            let resolved = resolve_originals(&self.catalog, ids, &[], versions);
            let never = std::sync::atomic::AtomicBool::new(false);
            (write_exports_with(&resolved, ExportPreset::ShowOff, options, &dest, &[], &never, &|_, _| {}).unwrap().result, dest)
        }
    }

    fn size(p: impl AsRef<Path>) -> (u32, u32) {
        image::image_dimensions(p).unwrap()
    }

    /// Every photo goes out with the look its thumbnail has, whichever of them is active.
    #[test]
    fn each_photo_goes_out_as_the_library_shows_it() {
        let rig = Rig::new("export-faces");
        let [plain, edited, pinned, two] = ["a.jpg", "b.jpg", "c.jpg", "d.jpg"].map(|n| rig.photo(n));
        let c = &rig.catalog;
        c.create_version_with(edited, "Half", CROP, crate::catalog::NewVersion::Change).unwrap();
        c.create_version_with(pinned, "Not this", CROP, crate::catalog::NewVersion::Change).unwrap();
        c.set_cover_pin(pinned, crate::catalog::CoverPin::Original).unwrap();
        let first = c.create_version_with(two, "First", CROP, crate::catalog::NewVersion::Change).unwrap();
        c.create_version_with(two, "Latest", r#"{"crop":{"x":0,"y":0,"w":0.25,"h":1}}"#, crate::catalog::NewVersion::Change).unwrap();
        let all = [plain, edited, pinned, two];

        assert_eq!(Versions::Shown.count_edited(c, &all), 2);
        let (r, out) = rig.export(&all, Versions::Shown, JpegOptions::default(), "shown");
        assert_eq!((r.exported, r.errors), (4, 0));
        assert_eq!(size(out.join("a.jpg")), (160, 90));
        assert_eq!(size(out.join("b - Half.jpg")), (80, 90));
        assert_eq!(size(out.join("c.jpg")), (160, 90), "pinned to the original");
        assert_eq!(size(out.join("d - Latest.jpg")), (40, 90));

        let (_, out) = rig.export(&all, Versions::ShownBut(two, Some(first)), JpegOptions::default(), "picked");
        assert_eq!(size(out.join("d - First.jpg")), (80, 90), "the version picked for the open photo");
        assert_eq!(size(out.join("b - Half.jpg")), (80, 90), "and the others as shown");

        assert_eq!(Versions::Originals.count_edited(c, &all), 0);
        let (_, out) = rig.export(&all, Versions::Originals, JpegOptions::default(), "originals");
        assert!(["a.jpg", "b.jpg", "c.jpg", "d.jpg"].iter().all(|n| size(out.join(n)) == (160, 90)));
    }

    #[test]
    fn a_version_that_is_gone_is_an_error_not_the_original() {
        let rig = Rig::new("export-gone");
        let (a, b) = (rig.photo("a.jpg"), rig.photo("b.jpg"));
        let others = rig.catalog.create_version_with(b, "B's", CROP, crate::catalog::NewVersion::Change).unwrap();
        for version in [others, 9999] {
            let (r, out) = rig.export(&[a], Versions::ShownBut(a, Some(version)), JpegOptions::default(), "out");
            assert_eq!((r.exported, r.errors), (0, 1));
            assert!(std::fs::read_dir(out).unwrap().next().is_none());
        }
    }

    #[test]
    fn the_long_edge_and_the_quality_are_the_ones_chosen() {
        let rig = Rig::new("export-size");
        let id = rig.photo("a.jpg");
        let write = |long_edge, quality, to: &str| {
            let out = rig.export(&[id], Versions::Shown, JpegOptions { long_edge, quality, location: false }, to).1.join("a.jpg");
            (size(&out), std::fs::metadata(&out).unwrap().len())
        };
        assert_eq!(write(Some(80), 92, "small").0, (80, 45));
        assert_eq!(write(Some(4000), 92, "big").0, (160, 90), "never enlarged");
        assert!(write(None, 40, "rough").1 < write(None, 92, "fine").1);
    }

    #[test]
    fn an_embedded_picture_is_enough_when_it_has_the_pixels_asked_for() {
        let (a7c, z8) = ((1616, 1080), (8256, 5504));
        let of = |full| move || Some(full);
        assert!(!is_enough(a7c, false, Fit::Full, of(6000)));
        assert!(!is_enough(a7c, false, Fit::LongEdge(0), of(6000)), "0 is full size");
        assert!(!is_enough(a7c, false, Fit::LongEdge(2048), of(6000)));
        assert!(is_enough(a7c, false, Fit::LongEdge(1616), || panic!("nobody needs the RAW's size")));
        assert!(is_enough(a7c, false, Fit::Width(1080), || None));
        assert!(!is_enough((1080, 1616), false, Fit::Width(1200), of(6000)), "a portrait's width");
        assert!(!is_enough(a7c, true, Fit::Width(1200), of(6000)), "turned by the user");
        assert!(is_enough(z8, false, Fit::Full, of(8280)), "a few pixels short is full size");
        assert!(is_enough(z8, false, Fit::LongEdge(9000), of(8280)));
        assert!(!is_enough(z8, false, Fit::Full, || None), "nobody can tell");
    }

    /// A file named as a RAW that LibRaw does not know, with a small picture inside.
    #[test]
    fn a_raw_that_cannot_be_developed_goes_out_as_the_preview_and_says_so() {
        let rig = Rig::new("export-preview");
        let (thumb, raw) = (rig.dir.join("thumb.jpg"), rig.dir.join("photos/a.NEF"));
        jpeg(&thumb, 120, 80);
        let tmp = rig.dir.join("big.jpg");
        jpeg(&tmp, 600, 400);
        let mut cmd = Command::new("exiftool");
        cmd.arg("-q").arg("-overwrite_original").arg(format!("-ThumbnailImage<={}", thumb.display())).arg(&tmp);
        if run_exiftool(cmd).is_err() {
            println!("SKIPPED: a_raw_that_cannot_be_developed_goes_out_as_the_preview_and_says_so — needs exiftool");
            return;
        }
        std::fs::rename(&tmp, &raw).unwrap();
        let id = rig.add("a.NEF");
        let (r, out) = rig.export(&[id], Versions::Shown, JpegOptions::default(), "full");
        assert_eq!((r.exported, r.from_preview, r.errors), (1, 1, 0));
        assert_eq!(size(out.join("a.jpg")), (120, 80));
        let small = JpegOptions { long_edge: Some(100), ..JpegOptions::default() };
        assert_eq!(rig.export(&[id], Versions::Shown, small, "small").0.from_preview, 0, "as big as was asked for");
    }

    #[test]
    fn the_place_goes_out_only_when_asked() {
        let rig = Rig::new("export-place");
        let id = rig.photo("a.jpg");
        let mut cmd = Command::new("exiftool");
        cmd.args(["-q", "-overwrite_original", "-GPSLatitude=59.9", "-GPSLatitudeRef=N", "-GPSLongitude=10.7", "-GPSLongitudeRef=E", "-Model=Some Camera"])
            .arg(rig.dir.join("photos/a.jpg"));
        if run_exiftool(cmd).is_err() {
            println!("SKIPPED: the_place_goes_out_only_when_asked — needs exiftool");
            return;
        }
        let iptc = IptcFields { title: "Harbour".into(), city: "Oslo".into(), country: "Norway".into(), ..IptcFields::default() };
        rig.catalog.set_iptc(id, &iptc).unwrap();
        for location in [false, true] {
            let options = JpegOptions { location, ..JpegOptions::default() };
            let (_, out) = rig.export(&[id], Versions::Shown, options, if location { "with" } else { "without" });
            for file in ["a.jpg", "a.jpg.xmp"] {
                let said = Command::new("exiftool").args(["-a", "-G", "-s"]).arg(out.join(file)).output().unwrap();
                let said = String::from_utf8_lossy(&said.stdout).into_owned();
                for place in ["GPSLatitude", "Oslo", "Norway"] {
                    assert_eq!(said.contains(place), location, "{file}, {place}:\n{said}");
                }
                assert!(said.contains("Harbour") && said.contains("Some Camera"), "{said}");
            }
        }
        assert!(!JpegOptions::default().location);
    }

    /// With real RAWs (`CHAIRPHOTO_RAW_CORPUS`): every unedited one comes out at full size, close
    /// to the camera's own picture, and how long it took.
    #[cfg(all(feature = "edit", feature = "raw"))]
    #[test]
    fn corpus_unedited_raws_come_out_at_full_size() {
        let Ok(dir) = std::env::var("CHAIRPHOTO_RAW_CORPUS") else {
            println!("SKIPPED: corpus_unedited_raws_come_out_at_full_size — set CHAIRPHOTO_RAW_CORPUS");
            return;
        };
        let _serial = crate::develop::serial();
        let rig = Rig::new("export-corpus");
        let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).filter(|p| crate::scanner::is_raw(p)).collect();
        files.sort();
        for (i, path) in files.iter().enumerate() {
            let name = path.file_name().unwrap().to_string_lossy();
            #[cfg(unix)]
            std::os::unix::fs::symlink(std::fs::canonicalize(path).unwrap(), rig.dir.join("photos").join(&*name)).unwrap();
            let id = rig.add(&name);
            let preview = image::load_from_memory(&crate::thumbnails::zoom_bytes(path).unwrap()).unwrap();
            let full = raw_long_edge(path).unwrap();
            let t = std::time::Instant::now();
            let (r, out) = rig.export(&[id], Versions::Shown, JpegOptions::default(), &format!("out{i}"));
            let took = t.elapsed();
            assert_eq!((r.exported, r.from_preview), (1, 0), "{name}");
            let made = image::open(out.join(&*name).with_extension("jpg")).unwrap();
            use image::GenericImageView as _;
            let (w, h) = made.dimensions();
            assert!(w.max(h) as f64 >= full as f64 * FULL_SIZE_SHARE, "{name}: {w}x{h} of {full}");
            let small = |i: &image::DynamicImage| i.resize_exact(300, 200, image::imageops::FilterType::Triangle).to_rgb8();
            let (a, b) = (small(&made), small(&preview));
            let diff = a.as_raw().iter().zip(b.as_raw()).map(|(a, b)| a.abs_diff(*b) as f64).sum::<f64>() / a.as_raw().len() as f64;
            println!("{name}: camera's {}x{}, exported {w}x{h} in {took:.1?}, {diff:.1} levels from the camera's", preview.width(), preview.height());
        }
        crate::develop::offline::clear();
    }
}

/// Overlapping photo exports into one folder (#115, Codex gate).
#[cfg(test)]
mod overlap_tests {
    use super::*;
    use crate::test_support::TestTmpDir;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::{channel, Receiver};

    fn item(original: PathBuf) -> ResolvedItem {
        ResolvedItem {
            photo_id: 1,
            catalog: crate::app::CatalogIdentity::unopened(1),
            original,
            keywords: ExportKeywords::default(),
            edit_json: None,
            burst: Vec::new(),
            version_id: None,
            version_name: None,
            new_edit: super::NewEdit::default(),
            rating: 0,
            label: String::new(),
            iptc: IptcFields::default(),
            rotation: 0,
        }
    }

    /// An original `IMG.CR3` with `bytes` and a sidecar carrying `marker`, under `dir`.
    fn original(dir: &Path, bytes: &str, marker: &str) -> ResolvedExport {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("IMG.CR3");
        std::fs::write(&path, bytes).unwrap();
        std::fs::write(
            crate::xmp::sidecar_path(&path),
            format!("<x:xmpmeta xmlns:x='adobe:ns:meta/'><rdf:RDF xmlns:rdf='http://www.w3.org/1999/02/22-rdf-syntax-ns#'><rdf:Description rdf:about='' xmlns:t='urn:test'><t:m>{marker}</t:m></rdf:Description></rdf:RDF></x:xmpmeta>"),
        )
        .unwrap();
        ResolvedExport { items: vec![item(path)], skipped_offline: 0, resolve_errors: 0 }
    }

    fn wait(rx: &Receiver<()>) {
        rx.recv_timeout(std::time::Duration::from_secs(60)).expect("the other export's step");
    }

    /// Two hand-off exports of two different originals both named `IMG.CR3` into one folder.
    /// The first is held after choosing its destination name and before writing a byte
    /// (`before_write`); the second runs whole in that window, with its own `hashtags.txt`;
    /// then the first resumes. Each must end in its own complete pair — `IMG.CR3` and
    /// `IMG (2).CR3`, each with the sidecar of its own original — and `hashtags.txt` is one
    /// export's complete text, with no temp file left.
    #[test]
    fn two_overlapping_exports_to_one_folder_end_with_distinct_complete_files() {
        let dir = TestTmpDir::new("export-overlap");
        let dest = dir.join("out");
        let a = original(&dir.join("a"), "AAAA original bytes", "from-a");
        let b = original(&dir.join("b"), "BBBB original bytes", "from-b");
        let never = AtomicBool::new(false);
        let (go_tx, go_rx) = channel::<()>();
        let (done_tx, done_rx) = channel::<()>();
        let tags_a = vec!["#alpha".to_string(), "#aaa".to_string()];
        let tags_b = vec!["#bravo".to_string(), "#bbb".to_string()];
        let (ra, rb) = std::thread::scope(|s| {
            let (b, dest, never, tags_b) = (&b, &dest, &never, &tags_b);
            let second = s.spawn(move || {
                wait(&go_rx);
                let r = write_exports_hooked(b, ExportPreset::HandOff, JpegOptions::default(), dest, tags_b, never, &|_, _| {}, &|_| {});
                done_tx.send(()).unwrap();
                r
            });
            let ra = write_exports_hooked(&a, ExportPreset::HandOff, JpegOptions::default(), &dest, &tags_a, &never, &|_, _| {}, &|_| {
                go_tx.send(()).unwrap();
                wait(&done_rx);
            });
            (ra, second.join().unwrap())
        });
        assert_eq!(ra.unwrap().result.exported, 1);
        assert_eq!(rb.unwrap().result.exported, 1);

        let mut names: Vec<String> =
            std::fs::read_dir(&dest).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, ["IMG (2).CR3", "IMG (2).CR3.xmp", "IMG.CR3", "IMG.CR3.xmp", "hashtags.txt"], "{names:?}");
        let mut seen = Vec::new();
        for name in ["IMG.CR3", "IMG (2).CR3"] {
            let bytes = std::fs::read_to_string(dest.join(name)).unwrap();
            let sidecar = std::fs::read_to_string(dest.join(format!("{name}.xmp"))).unwrap();
            let which = match bytes.as_str() {
                "AAAA original bytes" => "a",
                "BBBB original bytes" => "b",
                other => panic!("{name} is not one export's complete original: {other:?}"),
            };
            assert!(sidecar.contains(&format!("from-{which}")), "{name}'s sidecar pairs with its own original: {sidecar}");
            seen.push(which);
        }
        seen.sort();
        assert_eq!(seen, ["a", "b"], "both originals survive");
        let tags = std::fs::read_to_string(dest.join("hashtags.txt")).unwrap();
        assert!(tags == "#alpha #aaa" || tags == "#bravo #bbb", "{tags:?}");
    }

    /// A free name whose sidecar name is taken (a stale `.xmp`) is skipped, never merged into.
    #[test]
    fn a_name_whose_sidecar_exists_is_not_reserved() {
        let dir = TestTmpDir::new("export-reserve");
        std::fs::write(dir.join("IMG.CR3.xmp"), "stale").unwrap();
        let (path, _file) = reserve_destination(&dir.join("IMG.CR3")).unwrap();
        assert_eq!(path, dir.join("IMG (2).CR3"));
        assert!(!dir.join("IMG.CR3").exists(), "the released primary is removed");
        assert_eq!(std::fs::read_to_string(dir.join("IMG.CR3.xmp")).unwrap(), "stale");
    }

    /// #212: the hand-off copy carries over the original's permission bits. It can't use
    /// `fs::copy` for the copy itself (the destination must stay `reserve_destination`'s
    /// exclusive-create reservation, not a fresh file), so the bits are copied explicitly —
    /// through the still-open source and destination handles (`fchmod`, not a path lookup
    /// after both are dropped), so a path swapped for a symlink in the gap between the copy
    /// and the chmod can't redirect it. That race itself is impractical to force
    /// deterministically in a test; this only checks the end state the handle-based path
    /// produces.
    ///
    /// #212 nit: also covers an original with setuid/setgid bits set (0o7750) — the copy must
    /// mask those out (`& 0o777`), never carrying setuid/setgid over to a file this process
    /// now owns in the export destination.
    /// (Mutation-checked: dropping the `& 0o777` mask in `export_handoff` makes the plain
    /// 0o640 case still pass but this setuid/setgid case fail — `left: 0o7750, right: 0o750` —
    /// confirming the mask is what this case exercises.)
    #[test]
    fn hand_off_carries_over_the_originals_permission_bits() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TestTmpDir::new("export-handoff-perms");
        for (name, source_mode, want) in [("IMG.CR3", 0o640, 0o640), ("IMG2.CR3", 0o7750, 0o750)] {
            let original = dir.join(name);
            std::fs::write(&original, "raw bytes").unwrap();
            std::fs::set_permissions(&original, std::fs::Permissions::from_mode(source_mode)).unwrap();
            let dest = dir.join(format!("out-{name}"));
            std::fs::create_dir_all(&dest).unwrap();
            export_handoff(&item(original.clone()), &dest, &|_| {}).unwrap();
            let mode = std::fs::metadata(dest.join(name)).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, want, "{name}: source mode {source_mode:o}");
        }
    }

    /// #212: a failure after the RAW copy lands — here, the sidecar copy, because the
    /// source sidecar can't be read — removes the half-exported original too, not just the
    /// empty sidecar reservation. A failed hand-off must not leave what looks like a
    /// complete export missing its metadata.
    #[test]
    fn a_failed_sidecar_copy_removes_the_half_exported_original_too() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TestTmpDir::new("export-handoff-sidecar-fail");
        let original = dir.join("IMG.CR3");
        std::fs::write(&original, "raw bytes").unwrap();
        let sidecar = crate::xmp::sidecar_path(&original);
        std::fs::write(&sidecar, "xmp").unwrap();
        std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o000)).unwrap();
        let dest = dir.join("out");
        std::fs::create_dir_all(&dest).unwrap();
        let err = export_handoff(&item(original.clone()), &dest, &|_| {});
        // Restore so `TestTmpDir`'s drop can remove it.
        std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(err.is_err(), "an unreadable source sidecar makes the copy fail: {err:?}");
        assert!(!dest.join("IMG.CR3").exists(), "the half-exported original is removed, not left looking complete");
        assert!(!dest.join("IMG.CR3.xmp").exists());
    }
}

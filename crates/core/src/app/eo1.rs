//! The EO1 frame module's service bodies (docs/eo1.md): linking albums, the sync job, Send
//! selection, Unlink, and the crop the Set EO1 crop modal edits.
//!
//! **The sync is a job** (`JobRegistry::eo1`). [`claim_sync`] reads everything a run needs
//! under one catalog lock — the settings, each target's photos with their chosen version,
//! render inputs and existing records — checks the catalog the caller read its ids from, and
//! takes the EO1 abort (catalog → the EO1 abort, one transition). [`Eo1Job::run`] then works
//! on the caller's worker, never the UI thread: a newer sync, Cancel (the job's own
//! [`Eo1Job::abort_handle`]) or a catalog switch trips it, and it stops before its next
//! render, write or delete. Its record writes go through `with_catalog_as` with the identity
//! it was claimed from, so a switched catalog fails them closed.
//!
//! **What a run touches.** Only `<EO1 folder>/<EO1 album>/`, and there only names the module
//! recorded in `eo1__files`:
//!
//! 1. Before anything is written the EO1 folder must exist, be writable, and hold the share
//!    marker ([`crate::eo1::share`]) naming the share this catalog confirmed
//!    ([`confirm_folder`]). An unmounted share's empty mount point has no marker. Otherwise
//!    the run stops ([`ShareRefused`]) and the record is untouched.
//! 2. Each photo whose file is missing, or whose render inputs changed, is rendered and
//!    written as `<name>.part`, its record marked in progress, renamed into place, and its
//!    record finished. A stop anywhere leaves whole JPEGs and `.part` leftovers only, and the
//!    in-progress record makes the next run write that file again.
//! 3. A link's records whose photo left the album (or now goes under another name) are
//!    deleted, file first.
//! 4. Files the module has no record of are never touched — a name already held by one is
//!    skipped. Nor is a recorded file another catalog wrote since ([`crate::eo1::stamp`]):
//!    before replacing or deleting a file, a run reads the writer's stamp in it, and drops
//!    its own stale record instead.
//! 5. When anything changed and a server address is set, the server is asked to rescan
//!    ([`crate::eo1::rescan`], the module's only network call).
//!
//! **One writer at a time.** A newer run trips the older one and then waits for it to let go
//! of the share ([`WRITER`]), so two runs never write one `.part` at once. Lock order: the EO1
//! writer → catalog (a run takes catalog locks for its records while it holds the writer);
//! nothing takes the writer while holding the catalog.

use super::{AppState, CatalogIdentity, CoreEvent, EventSink, CATALOG_CHANGED};
use crate::catalog::{Catalog, CatalogError};
use crate::eo1::crop::{self, CropRect, Shape};
use crate::eo1::naming;
use crate::eo1::render::{self, Eo1Meta, Eo1Output};
use crate::eo1::store::{self, FileRecord, Link, LinkRefused, Source};
use crate::eo1::summary::{summary_line, Counts};
use crate::export::ResolvedItem;
use image::{DynamicImage, GenericImageView};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

// ── Settings ──────────────────────────────────────────────────────────────────

/// The module's settings keys (the catalog's `settings` table, `eo1.` namespace — the
/// module's own `ModuleSettings` reads and writes the same keys).
pub const KEY_FOLDER: &str = "eo1.folder";
pub const KEY_SERVER: &str = "eo1.server";
pub const KEY_LONG_EDGE: &str = "eo1.long_edge";
pub const KEY_QUALITY: &str = "eo1.quality";
/// The share this catalog confirmed (the id in the EO1 folder's marker); written only by
/// [`confirm_folder`], never by the preferences form.
pub const KEY_SHARE: &str = "eo1.share";

/// The long edges the module offers; the first is the default.
pub const LONG_EDGES: [u32; 2] = [3840, 1920];
/// The JPEG quality range offered, and the default.
pub const QUALITY_RANGE: (u8, u8) = (80, 95);
pub const DEFAULT_QUALITY: u8 = 90;

/// The module's settings as a run uses them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Eo1Settings {
    /// The EO1 folder (the mounted share); `None` = not set, so nothing syncs.
    pub folder: Option<PathBuf>,
    /// The share this catalog confirmed at `folder` ([`confirm_folder`]); `None` = not
    /// confirmed, so nothing syncs until it is.
    pub share: Option<String>,
    /// The server address for the rescan call; `None` = no network call at all.
    pub server: Option<String>,
    pub long_edge: u32,
    pub quality: u8,
}

/// A stored long edge: one of [`LONG_EDGES`], else the default.
pub fn parse_long_edge(value: Option<&str>) -> u32 {
    value.and_then(|v| v.trim().parse().ok()).filter(|v| LONG_EDGES.contains(v)).unwrap_or(LONG_EDGES[0])
}

/// A stored quality, clamped to [`QUALITY_RANGE`]; unreadable = the default.
pub fn parse_quality(value: Option<&str>) -> u8 {
    value
        .and_then(|v| v.trim().parse::<u8>().ok())
        .map(|q| q.clamp(QUALITY_RANGE.0, QUALITY_RANGE.1))
        .unwrap_or(DEFAULT_QUALITY)
}

/// Read the settings from `catalog`.
pub fn read_settings(catalog: &Catalog) -> crate::catalog::Result<Eo1Settings> {
    let text = |key| -> crate::catalog::Result<Option<String>> {
        Ok(catalog.get_setting(key)?.map(|v| v.trim().to_string()).filter(|v| !v.is_empty()))
    };
    Ok(Eo1Settings {
        folder: text(KEY_FOLDER)?.map(PathBuf::from),
        share: text(KEY_SHARE)?,
        server: text(KEY_SERVER)?,
        long_edge: parse_long_edge(text(KEY_LONG_EDGE)?.as_deref()),
        quality: parse_quality(text(KEY_QUALITY)?.as_deref()),
    })
}

// ── The share ─────────────────────────────────────────────────────────────────

/// What confirming the EO1 folder did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirmed {
    /// The share's id, now this catalog's.
    pub share: String,
    /// The folder had no marker: this confirmation made it a share.
    pub created: bool,
}

/// Why a folder was not confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unconfirmed {
    /// The folder is empty and has no marker, yet this catalog recorded `files` files there:
    /// most likely the share is not mounted and this is its mount point. Confirming with
    /// `force` makes it the share anyway.
    MayBeUnmounted { files: usize },
    Failed(String),
}

impl Unconfirmed {
    pub fn message(&self) -> String {
        match self {
            Unconfirmed::MayBeUnmounted { files } => format!(
                "The EO1 folder is empty, but this catalog wrote {files} {} there: the share is probably not mounted. \
                 Mount it and click Use this folder again, or click Use this folder anyway if this empty folder really is the share now.",
                if *files == 1 { "file" } else { "files" }
            ),
            Unconfirmed::Failed(e) => e.clone(),
        }
    }
}

impl From<String> for Unconfirmed {
    fn from(e: String) -> Self {
        Unconfirmed::Failed(e)
    }
}

impl From<Unconfirmed> for String {
    fn from(u: Unconfirmed) -> Self {
        u.message()
    }
}

/// Confirm `folder` as the EO1 folder of the catalog the caller read (`expected`): the user
/// chose it (Save with a new folder, or Use this folder). Adopts the share marker the folder
/// holds, adding this catalog to it, or creates one; then stores the folder and the share's
/// id. The only path that creates a marker: a run never does, so an unmounted share's empty
/// mount point is never taken for the share unless the user says so.
///
/// Re-confirming the folder the catalog already has, after its marker was lost, recreates
/// the marker with the catalog's own share id, so its records there stay its own. And when
/// that folder is empty while the catalog recorded files in it (its share is most likely
/// down), nothing is confirmed unless `force`: [`Unconfirmed::MayBeUnmounted`].
///
/// Blocking (the share, then the catalog lock; never both at once): call it from a worker.
pub fn confirm_folder(state: &AppState, expected: CatalogIdentity, folder: &Path, force: bool) -> Result<Confirmed, Unconfirmed> {
    let same = |settings: &Eo1Settings| settings.folder.as_deref() == Some(folder);
    let (catalog, before, recorded) = super::with_catalog_as(state, expected, |c| {
        // Brings an older `eo1__files` up to date now: its migration is a transaction of its
        // own, which cannot run inside the one below.
        store::ensure_schema(c.conn())?;
        let before = read_settings(c)?;
        // The files this catalog recorded in this folder: on its share, or before markers.
        let recorded = if same(&before) { store::count_on_share(c.conn(), before.share.as_deref().unwrap_or_default())? } else { 0 };
        Ok((c.catalog_uuid()?, before, recorded))
    })?;
    check_writable(folder)?;
    if !force && recorded > 0 && crate::eo1::share::read(folder) == crate::eo1::share::Found::Missing && folder_is_empty(folder) {
        return Err(Unconfirmed::MayBeUnmounted { files: recorded });
    }
    let reuse = if same(&before) { before.share.as_deref() } else { None };
    let (marker, created) = crate::eo1::share::confirm(folder, &catalog, reuse)?;
    let folder_text = folder.to_string_lossy().into_owned();
    // Records from before markers were written to the folder the catalog had then: the
    // share it confirms there now is theirs. Another folder leaves them to no share.
    let adopt = before.share.is_none() && same(&before);
    let stored = super::with_catalog_as(state, expected, |c| {
        let tx = c.conn().unchecked_transaction()?;
        if adopt {
            store::adopt_unshared(&tx, &marker.share)?;
        }
        c.set_setting(KEY_FOLDER, &folder_text)?;
        c.set_setting(KEY_SHARE, &marker.share)?;
        tx.commit()?;
        Ok(())
    });
    if let Err(e) = stored {
        // The catalog did not take the share: a marker this confirmation created names a
        // share no catalog stored, so it goes again.
        if created {
            crate::eo1::share::take_back(folder, &marker);
        }
        return Err(e.into());
    }
    Ok(Confirmed { share: marker.share, created })
}

/// Whether `folder` has nothing in it (unreadable counts as not empty: no refusal on a
/// guess).
fn folder_is_empty(folder: &Path) -> bool {
    std::fs::read_dir(folder).is_ok_and(|mut d| d.next().is_none())
}

/// Why a run (or Unlink) does not touch the EO1 folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareRefused {
    /// A folder is set but this catalog never confirmed it (set before the marker existed).
    NotConfirmed,
    /// Not there, or not writable.
    Offline,
    /// No marker: an unmounted share's mount point, or a share not yet confirmed.
    NoMarker,
    /// The marker names another share than the one this catalog confirmed.
    OtherShare,
    /// The marker cannot be read.
    Unreadable,
}

/// What a run answers for [`ShareRefused::NotConfirmed`].
pub const NOT_CONFIRMED: &str =
    "The EO1 folder is not set up for syncing yet: with the share mounted, click Use this folder in Preferences → EO1 frame.";
/// What a run answers when the EO1 folder is not there or not writable.
pub const FOLDER_OFFLINE: &str = "The EO1 folder is offline or not writable; nothing was written.";
/// What a run answers for [`ShareRefused::NoMarker`].
pub const NO_MARKER: &str = "The EO1 folder has no ChairPhoto marker (is the share mounted?); nothing was written. \
     If it is mounted and is the right folder, click Use this folder in Preferences → EO1 frame.";
/// What a run answers for [`ShareRefused::OtherShare`].
pub const OTHER_SHARE: &str = "The EO1 folder holds another share than the one this catalog syncs to; nothing was written. \
     If it is the right folder now, click Use this folder in Preferences → EO1 frame.";
/// What a run answers for [`ShareRefused::Unreadable`] (followed by
/// [`crate::eo1::share::UNREADABLE_RECOVERY`]).
pub const MARKER_UNREADABLE: &str = "The EO1 folder's marker (.chairphoto-eo1) can't be read; nothing was written.";

impl ShareRefused {
    pub fn message(self) -> String {
        match self {
            ShareRefused::Unreadable => format!("{MARKER_UNREADABLE} {}", crate::eo1::share::UNREADABLE_RECOVERY),
            other => other.text().to_string(),
        }
    }

    fn text(self) -> &'static str {
        match self {
            ShareRefused::NotConfirmed => NOT_CONFIRMED,
            ShareRefused::Offline => FOLDER_OFFLINE,
            ShareRefused::NoMarker => NO_MARKER,
            ShareRefused::OtherShare => OTHER_SHARE,
            ShareRefused::Unreadable => MARKER_UNREADABLE,
        }
    }

    /// Whether Use this folder (confirming the folder as it is) answers it.
    pub fn confirmable(self) -> bool {
        matches!(self, ShareRefused::NotConfirmed | ShareRefused::NoMarker | ShareRefused::OtherShare)
    }
}

/// The EO1 folder exists and a file can be written into it.
fn check_writable(folder: &Path) -> Result<(), String> {
    if !folder.is_dir() {
        return Err(FOLDER_OFFLINE.into());
    }
    let probe = folder.join(format!(".chairphoto-eo1-probe-{}.part", uuid::Uuid::new_v4().simple()));
    std::fs::write(&probe, b"").map_err(|_| FOLDER_OFFLINE.to_string())?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// Whether `folder` is share `share` now: there, writable, and holding a marker that names
/// it. Blocking (reads the share).
pub fn check_share(folder: &Path, share: &str) -> Result<(), ShareRefused> {
    check_writable(folder).map_err(|_| ShareRefused::Offline)?;
    match crate::eo1::share::read(folder) {
        crate::eo1::share::Found::Marker(m) if m.share == share => Ok(()),
        crate::eo1::share::Found::Marker(_) => Err(ShareRefused::OtherShare),
        crate::eo1::share::Found::Missing => Err(ShareRefused::NoMarker),
        crate::eo1::share::Found::Unreadable(_) => Err(ShareRefused::Unreadable),
    }
}

/// What stands between `settings` and a sync, for the preferences tab: `None` when the
/// folder is ready, or not set at all. Blocking (reads the share): call it from a worker.
pub fn share_problem(settings: &Eo1Settings) -> Option<ShareRefused> {
    let folder = settings.folder.as_deref()?;
    let Some(share) = settings.share.as_deref() else { return Some(ShareRefused::NotConfirmed) };
    check_share(folder, share).err()
}

// ── Links ─────────────────────────────────────────────────────────────────────

/// A link as the preferences list shows it: the ChairPhoto album's current name too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkRow {
    pub link: Link,
    /// The ChairPhoto album's name; `None` = the album no longer exists.
    pub album_name: Option<String>,
}

fn source_name(catalog: &Catalog, source: Source) -> crate::catalog::Result<Option<String>> {
    Ok(match source {
        Source::Album(id) => catalog.list_albums()?.into_iter().find(|a| a.id == id).map(|a| a.name),
        Source::SmartAlbum(id) => catalog.get_smart_album(id).ok().map(|a| a.name),
    })
}

/// Every link, with its album's name. Blocking (catalog lock).
pub fn list_links(state: &AppState, expected: CatalogIdentity) -> Result<Vec<LinkRow>, String> {
    super::with_catalog_as(state, expected, |c| {
        store::links(c.conn())?
            .into_iter()
            .map(|link| Ok(LinkRow { album_name: source_name(c, link.source)?, link }))
            .collect()
    })
}

/// Link `source` to the EO1 album `eo1_album` (sanitized here; empty = the album's own name).
/// Returns the new link's id and the EO1 album name it got. Blocking (catalog lock).
pub fn link_album(state: &AppState, expected: CatalogIdentity, source: Source, eo1_album: &str) -> Result<(i64, String), String> {
    super::with_catalog_as(state, expected, |c| {
        let Some(name) = source_name(c, source)? else {
            return Err(CatalogError::Validation("That album no longer exists.".into()));
        };
        let eo1 = naming::sanitize(eo1_album).unwrap_or_else(|| naming::default_album_name(&name));
        match store::create_link(c.conn(), source, &eo1)? {
            Ok(id) => Ok((id, eo1)),
            Err(LinkRefused::SourceLinked) => Err(CatalogError::Validation(format!("\"{name}\" is already linked to an EO1 album."))),
            Err(LinkRefused::AlbumTaken) => Err(CatalogError::Validation(format!("Another album already syncs to the EO1 album \"{eo1}\"."))),
        }
    })
}

/// The EO1 albums the share has now: the folders directly under `folder` the server would
/// show (not hidden, not a NAS folder like `@eaDir`). Empty when the share is offline.
/// Blocking (reads the share): call it from a worker.
pub fn eo1_albums(folder: &Path) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(folder) else { return Vec::new() };
    let mut names: Vec<String> = dir
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|n| !n.starts_with('.') && !n.starts_with('@'))
        .collect();
    names.sort_by_key(|n| n.to_lowercase());
    names
}

/// What Unlink did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unlinked {
    /// The link's files deleted from the EO1 album (0 when they were kept).
    pub deleted: usize,
    /// Files kept: with `delete_files`, those that could not be deleted (their record stays,
    /// owned by no link); without, every file the link wrote.
    pub kept: usize,
}

/// Remove link `link_id`, deleting the files it wrote from its EO1 album (`delete_files`) or
/// keeping them. Kept files stay recorded with no link, so no later sync deletes them.
///
/// Trips a running sync first and waits for it to let go of the share (the EO1 writer).
/// Deleting needs the EO1 folder: when it is offline nothing is unlinked. Blocking (the
/// share, the catalog lock): call it from a worker.
pub fn unlink(state: &AppState, expected: CatalogIdentity, link_id: i64, delete_files: bool) -> Result<Unlinked, String> {
    // Bound to a catalog that is no longer open: refuse before tripping that catalog's sync.
    super::with_catalog_as(state, expected, |_| Ok(()))?;
    state.jobs.eo1.trip()?;
    let _writer = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let (settings, link, records, me) = super::with_catalog_as(state, expected, |c| {
        let link = store::link(c.conn(), link_id)?.ok_or_else(|| CatalogError::NotFound("That link no longer exists.".into()))?;
        Ok((read_settings(c)?, link, store::link_records(c.conn(), link_id)?, c.catalog_uuid()?))
    })?;
    let mut done = Unlinked { deleted: 0, kept: 0 };
    if delete_files && !records.is_empty() {
        let folder = settings.folder.ok_or(NO_FOLDER)?;
        let share = settings.share.ok_or(NOT_CONFIRMED)?;
        check_share(&folder, &share).map_err(|r| r.message())?;
        let dir = folder.join(&link.eo1_album);
        // Files on another share (the folder pointed elsewhere then) are out of reach: kept.
        let (here, elsewhere): (Vec<&FileRecord>, Vec<&FileRecord>) =
            records.iter().partition(|r| r.share == share && r.eo1_album == link.eo1_album);
        done.kept += elsewhere.len();
        for record in here {
            let path = dir.join(&record.file_name);
            let removed = match whose(&path, &me) {
                Whose::Ours => std::fs::remove_file(&path),
                // Another catalog wrote it since: its file, and this record is stale.
                Whose::Theirs => {
                    super::with_catalog_as(state, expected, |c| Ok(store::delete_record_if(c.conn(), record)?))?;
                    done.kept += 1;
                    continue;
                }
                Whose::Unknown(e) => Err(e),
            };
            match removed {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && album_dir_readable(&dir) => {}
                Err(e) => {
                    eprintln!("eo1: couldn't delete {}: {e}", record.file_name);
                    done.kept += 1;
                    continue;
                }
            }
            // A record that changed since it was read stays, and says so.
            if super::with_catalog_as(state, expected, |c| Ok(store::delete_record_if(c.conn(), record)?))? {
                done.deleted += 1;
            } else {
                done.kept += 1;
            }
        }
    } else {
        done.kept = records.len();
    }
    super::with_catalog_as(state, expected, |c| Ok(store::delete_link(c.conn(), link_id)?))?;
    Ok(done)
}

// ── Crops ─────────────────────────────────────────────────────────────────────

/// What Confirm answers when the photo was turned since its preview was rendered: the crop
/// was drawn on the old frame.
pub const CROP_TURNED: &str = "The photo was turned since this crop was drawn. Look at it again, then confirm.";

/// Confirm `rect` as the EO1 crop of `photo_id`'s version `version_key` (0 = the original),
/// in the catalog the caller read the photo from, drawn on the frame turned by `rotation`
/// (the preview's, [`CropPreview::rotation`]). A photo turned since then is refused with
/// [`CROP_TURNED`] and nothing is stored: the rectangle belongs to the old frame. The check
/// and the write share one catalog lock hold. The rectangle is stored as given, with its
/// rotation; the run refits it to the frame ([`crop::fit`]), and carries it through a later
/// turn ([`CropPlan::Turned`]). Blocking (catalog lock).
pub fn set_crop(state: &AppState, expected: CatalogIdentity, photo_id: i64, version_key: i64, rotation: i64, rect: CropRect) -> Result<(), String> {
    if !rect.is_valid() {
        return Err("That crop is empty.".into());
    }
    let rotation = rotation.rem_euclid(360);
    super::with_catalog_as(state, expected, |c| {
        if c.photo_rotation(photo_id)?.rem_euclid(360) != rotation {
            return Ok(Err(CROP_TURNED.to_string()));
        }
        store::set_crop(c.conn(), photo_id, version_key, rect, rotation)?;
        Ok(Ok(()))
    })?
}

// ── The Set EO1 crop modal ────────────────────────────────────────────────────

/// One photo the Set EO1 crop modal offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CropCandidate {
    pub photo_id: i64,
    /// The chosen version the crop is for (0 = the original).
    pub version_key: i64,
    /// The original's file name, for the list.
    pub name: String,
    /// A linked album's photo a sync found square or landscape, with no crop confirmed: it
    /// is not sent until one is.
    pub needs_look: bool,
    /// A crop is confirmed for this version.
    pub confirmed: bool,
}

/// What the modal edits: the version's frame, downscaled, and the crop on it.
pub struct CropPreview {
    pub photo_id: i64,
    pub version_key: i64,
    /// The rendered frame (the sync's own render), at most [`PREVIEW_EDGE`] on its long edge.
    pub image: DynamicImage,
    /// The full frame's width / height.
    pub aspect: f64,
    /// The confirmed crop (refit to this frame), or the default the sync would use.
    pub rect: CropRect,
    /// The photo's user rotation the frame was rendered at (degrees clockwise): the frame
    /// the crop is drawn on. Confirm hands it back to [`set_crop`].
    pub rotation: i64,
    pub confirmed: bool,
}

/// The modal's preview's long edge.
pub const PREVIEW_EDGE: u32 = 1200;

/// The modal's list: the `selection` first, then every linked album's photos that need a
/// look, in the catalog the caller read them from. Blocking (catalog lock).
pub fn crop_candidates(state: &AppState, expected: CatalogIdentity, selection: &[i64]) -> Result<Vec<CropCandidate>, String> {
    super::with_catalog_as(state, expected, |c| {
        let mut ids: Vec<i64> = selection.to_vec();
        let mut linked = Vec::new();
        for link in store::links(c.conn())? {
            linked.extend(source_photos(c, link.source)?.unwrap_or_default());
        }
        let selected = ids.len();
        for id in linked {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        let mut out = Vec::new();
        for (i, id) in ids.into_iter().enumerate() {
            let Ok(photo) = c.get_photo(id) else { continue };
            let chosen = chosen_version(c, id)?;
            // No face centring: only whether a crop holds matters here.
            let plan = crop_plan(c, id, chosen.version_key, chosen.edit_json.as_deref(), chosen.rotation, false)?;
            let frame = store::frame(c.conn(), id, chosen.version_key, &chosen.edit_hash)?;
            let holds = frame.filter(|&(_, h)| h > 0).map(|(w, h)| plan.rect(w as f64 / h as f64).is_some());
            let confirmed = match plan {
                CropPlan::Confirmed(_) => true,
                // A crop carried through a turn counts once the frame is known to take it.
                CropPlan::Turned { .. } => holds == Some(true),
                CropPlan::Default { .. } => false,
            };
            let needs_look = holds == Some(false);
            if i >= selected && !needs_look {
                continue;
            }
            let name = Path::new(&photo.path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            out.push(CropCandidate { photo_id: id, version_key: chosen.version_key, name, needs_look, confirmed });
        }
        Ok(out)
    })
}

/// Render `photo_id`'s chosen version for the modal (as the sync renders it) and remember its
/// size, so the next sync knows its shape without rendering it again. Blocking (catalog lock,
/// then the render outside it).
pub fn crop_preview(state: &AppState, expected: CatalogIdentity, photo_id: i64, render: &FrameRenderer) -> Result<CropPreview, String> {
    let (chosen, item, plan, video) = super::with_catalog_as(state, expected, |c| {
        let photo = c.get_photo(photo_id)?;
        let chosen = chosen_version(c, photo_id)?;
        let item = crate::export::resolve_originals(c, &[photo_id], &[], chosen.version).items.into_iter().next();
        let plan = crop_plan(c, photo_id, chosen.version_key, chosen.edit_json.as_deref(), chosen.rotation, faces_enabled(c))?;
        Ok((chosen, item, plan, crate::scanner::is_video(Path::new(&photo.path))))
    })?;
    if video {
        return Err("A video is not sent to the EO1 frame.".into());
    }
    let item = item.ok_or("The photo's file is offline.")?;
    let frame = render(&item)?;
    let (w, h) = frame.dimensions();
    if w == 0 || h == 0 {
        return Err("The photo rendered empty.".into());
    }
    super::with_catalog_as(state, expected, |c| Ok(store::set_frame(c.conn(), photo_id, chosen.version_key, &chosen.edit_hash, (w, h))?))?;
    let aspect = w as f64 / h as f64;
    let (rect, confirmed) = match (plan, plan.rect(aspect)) {
        (CropPlan::Default { faces }, _) => (crop::default_crop(aspect, faces), false),
        (_, Some(rect)) => (rect, true),
        // A crop the turn made the wrong shape: the modal starts over on the default an
        // unconfirmed photo gets, centred on the tagged faces.
        (CropPlan::Turned { faces, .. }, None) => (crop::default_crop(aspect, faces), false),
        (CropPlan::Confirmed(_), None) => (crop::default_crop(aspect, None), false),
    };
    let image = if w.max(h) > PREVIEW_EDGE { frame.thumbnail(PREVIEW_EDGE, PREVIEW_EDGE) } else { frame };
    Ok(CropPreview { photo_id, version_key: chosen.version_key, image, aspect, rect, confirmed, rotation: chosen.rotation })
}

// ── The sync job ──────────────────────────────────────────────────────────────

/// What a run writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A linked album: its photos are written, and the files of photos that left it removed.
    Link(i64),
    /// Send selection: these photos are written once to `eo1_album` (sanitized), recorded but
    /// owned by no link, so no sync removes them.
    Send { eo1_album: String, photo_ids: Vec<i64> },
}

/// How a photo's crop is decided.
#[derive(Debug, Clone, Copy, PartialEq)]
enum CropPlan {
    /// Someone confirmed this crop in the modal, on the frame turned as it is now.
    Confirmed(CropRect),
    /// A crop confirmed on the frame turned otherwise (the user rotated the photo since),
    /// carried through the turn ([`crop::turned_rect`]): the same part of the picture. It
    /// holds only if the frame takes it as it is — at 180° it does; at 90° or 270° it is the
    /// wrong shape for 9:16 — else the photo needs a crop again rather than silently showing
    /// another part of the picture. `faces` is the default's centre, as in
    /// [`CropPlan::Default`]: where the modal reopens when the crop does not hold.
    Turned { rect: CropRect, faces: Option<(f64, f64)> },
    /// The default: centred on these (frame) coordinates of the tagged faces, else centred.
    Default { faces: Option<(f64, f64)> },
}

impl CropPlan {
    /// The rectangle this plan crops a frame of `aspect` to; `None`: it needs a crop.
    fn rect(self, aspect: f64) -> Option<CropRect> {
        match self {
            CropPlan::Confirmed(r) => Some(crop::fit(r, aspect)),
            CropPlan::Turned { rect: r, .. } => {
                let fitted = crop::fit(r, aspect);
                let same = [(fitted.x, r.x), (fitted.y, r.y), (fitted.w, r.w), (fitted.h, r.h)].iter().all(|(a, b)| (a - b).abs() < 1e-4);
                same.then_some(fitted)
            }
            CropPlan::Default { faces } => match crop::shape(aspect) {
                Shape::NeedsLook => None,
                Shape::NineBySixteen | Shape::Portrait => Some(crop::default_crop(aspect, faces)),
            },
        }
    }
}

/// One photo of a run, read under the claim's lock.
struct PlannedPhoto {
    photo_id: i64,
    version_key: i64,
    /// The original, resolved; `None` = offline or unresolvable.
    item: Option<ResolvedItem>,
    video: bool,
    edit_hash: String,
    crop: CropPlan,
    /// The size this version rendered at last time, for this edit.
    frame: Option<(u32, u32)>,
    meta: Eo1Meta,
    file_name: String,
    inputs_hash: String,
    /// The record of `file_name` in this EO1 album, if the module wrote it.
    record: Option<FileRecord>,
}

/// One album (or Send) of a run.
struct PlannedAlbum {
    link: Option<i64>,
    /// The ChairPhoto album's name ("Selection" for Send): the status line's.
    label: String,
    eo1_album: String,
    photos: Vec<PlannedPhoto>,
    /// The link's records to delete: their photo left the album or goes under a new name.
    stale: Vec<FileRecord>,
    /// Why this album is not synced at all (its ChairPhoto album is gone).
    refused: Option<String>,
}

/// What a run did for one album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumOutcome {
    pub link: Option<i64>,
    pub label: String,
    pub eo1_album: String,
    pub counts: Counts,
    /// Why this album was not synced, or why its sync stopped part-way.
    pub error: Option<String>,
}

impl AlbumOutcome {
    /// The status line: the summary, or the album and why it stopped.
    pub fn line(&self) -> String {
        match &self.error {
            None => summary_line(&self.label, &self.counts),
            Some(e) => format!("{} (stopped: {e})", summary_line(&self.label, &self.counts)),
        }
    }
}

/// What a run did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SyncOutcome {
    pub albums: Vec<AlbumOutcome>,
    /// The rescan call's answer, when one was made.
    pub rescan: Option<Result<(), String>>,
    /// Why the run stopped before finishing (Cancel, a switch, the share going away).
    pub stopped: Option<String>,
}

/// What a run answers when Cancel, a newer run or a catalog switch stopped it.
pub const SYNC_CANCELLED: &str = "EO1 sync cancelled";
/// What a run answers when there is no EO1 folder to write to.
pub const NO_FOLDER: &str = "Set the EO1 folder in Preferences first.";
/// The share went away during a run: it stops, and the next sync finishes the work.
pub const SHARE_GONE: &str = "The EO1 folder went away during the sync (is the share mounted?); the rest is left for the next sync.";

/// Renders a photo's frame: its chosen version, upright, as the Show-off export renders it.
/// The production one is [`show_off_frame`]; tests hand in one that needs no decoder.
pub type FrameRenderer = Arc<dyn Fn(&ResolvedItem) -> Result<DynamicImage, String> + Send + Sync>;

/// The production frame renderer: `export::render_export_image`, the pixels every JPEG
/// export is made from — the version on the EXIF-oriented frame, turned by the user rotation.
pub fn show_off_frame() -> FrameRenderer {
    Arc::new(crate::export::render_export_image)
}

/// Called with each `.part` file once its bytes are written, before it is renamed into place.
/// The production one does nothing; a test returns an error there to stop a run half-way.
pub type PartHook = Arc<dyn Fn(&Path) -> Result<(), String> + Send + Sync>;

/// The production [`PartHook`]: nothing.
pub fn no_part_hook() -> PartHook {
    Arc::new(|_| Ok(()))
}

/// A claimed run, not yet started. Dropping it writes nothing.
pub struct Eo1Job {
    state: AppState,
    read: CatalogIdentity,
    settings: Eo1Settings,
    albums: Vec<PlannedAlbum>,
    /// This catalog's identity (`catalog_uuid`): the stamp in every file it writes.
    me: String,
    abort: Arc<AtomicBool>,
    /// The run's job id: every `eo1:progress` it sends carries it.
    pub job: u64,
}

/// The one writer on the share (see the module docs).
static WRITER: Mutex<()> = Mutex::new(());

fn sha_hex(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p.as_bytes());
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// The render format: bumped when the render changes in a way that must rewrite every file.
/// It is in the inputs hash (a bump rewrites every file once) and in the edit hash that keys
/// the remembered frame sizes (a bump renders every frame again rather than trust a size an
/// older render recorded).
///
/// 2: the render follows the user rotation, and an edited version of a non-RAW original
/// renders on its EXIF-oriented frame (6bb3a472); before, such a version came out in its
/// stored frame, sideways, and its remembered size was the stored one.
const RENDER_FORMAT: &str = "eo1-render-2";

/// Whether the Faces module is enabled in this catalog (its default-crop centring is
/// optional: off, or compiled out, the crop is centred).
fn faces_enabled(catalog: &Catalog) -> bool {
    cfg!(feature = "faces")
        && catalog
            .get_setting("modules.enabled")
            .ok()
            .flatten()
            .is_some_and(|v| v.split(',').any(|id| id.trim() == "faces"))
}

#[cfg(feature = "faces")]
fn tagged_faces(catalog: &Catalog, photo_id: i64) -> Vec<(f64, f64, f64, f64)> {
    crate::plugins::faces::store::tagged_face_boxes(catalog.conn(), photo_id).unwrap_or_default()
}

#[cfg(not(feature = "faces"))]
fn tagged_faces(_: &Catalog, _: i64) -> Vec<(f64, f64, f64, f64)> {
    Vec::new()
}

/// A photo's chosen version (its cover; none = the original) and what identifies its look.
struct ChosenVersion {
    version: Option<i64>,
    version_key: i64,
    edit_json: Option<String>,
    /// Over the render format, the version's edit and the photo's user rotation
    /// (`photos.user_rotation`): a changed edit, a turn or a new render format renders a new
    /// frame. It keys the remembered frame size
    /// (`store::frame`) and feeds the inputs hash, so a turn rewrites the file.
    edit_hash: String,
    /// The photo's user rotation (degrees clockwise, normalized): the render turns the
    /// frame by it, and the face centre with it.
    rotation: i64,
}

/// What keys a version's remembered frame size: the render `format`, its edit record and the
/// photo's user rotation. A new format names a new frame, so a size an older render recorded
/// is never trusted ([`RENDER_FORMAT`]).
fn edit_hash(format: &str, edit: &str, rotation: i64) -> String {
    sha_hex(&[format, edit, "user_rotation", &rotation.to_string()])
}

fn chosen_version(catalog: &Catalog, photo_id: i64) -> crate::catalog::Result<ChosenVersion> {
    let version = catalog.cover_of(photo_id)?.map(|(id, _, _)| id);
    let edit_json = match version {
        Some(v) => catalog.get_version(v)?.map(|v| v.edit_json),
        None => None,
    };
    // Read like the render's own (`export::resolve_originals`), under the same lock hold.
    let rotation = catalog.photo_rotation(photo_id)?.rem_euclid(360);
    let edit = edit_json.as_deref().unwrap_or("");
    let edit_hash = edit_hash(RENDER_FORMAT, edit, rotation);
    Ok(ChosenVersion { version, version_key: naming::version_key(version), edit_json, edit_hash, rotation })
}

/// The confirmed crop, else the default (centred on the tagged faces when `faces`). The face
/// boxes are on the EXIF-oriented frame; the centre is carried through the version's crop,
/// then turned by the user `rotation`, as the render turns the frame. A crop confirmed at
/// another rotation is carried through the turn, with the default's centre beside it for
/// when it does not hold.
fn crop_plan(
    catalog: &Catalog,
    photo_id: i64,
    version_key: i64,
    edit_json: Option<&str>,
    rotation: i64,
    faces: bool,
) -> crate::catalog::Result<CropPlan> {
    let default_faces = || {
        let centre = if faces { crop::faces_centre(&tagged_faces(catalog, photo_id)) } else { None };
        centre.and_then(|c| crop::through_version_crop(c, edit_json)).map(|c| crop::turned(c, rotation))
    };
    Ok(match store::crop(catalog.conn(), photo_id, version_key)? {
        Some(confirmed) => match (rotation - confirmed.rotation).rem_euclid(360) {
            0 => CropPlan::Confirmed(confirmed.rect),
            turn => CropPlan::Turned { rect: crop::turned_rect(confirmed.rect, turn), faces: default_faces() },
        },
        None => CropPlan::Default { faces: default_faces() },
    })
}

/// Plan one photo for `eo1_album` (under the claim's lock).
fn plan_photo(
    catalog: &Catalog,
    photo_id: i64,
    eo1_album: &str,
    settings: &Eo1Settings,
    faces: bool,
) -> crate::catalog::Result<PlannedPhoto> {
    let photo = catalog.get_photo(photo_id)?;
    let ChosenVersion { version, version_key, edit_json, edit_hash, rotation } = chosen_version(catalog, photo_id)?;
    let resolved = crate::export::resolve_originals(catalog, &[photo_id], &[], version);
    let item = resolved.items.into_iter().next();
    let iptc = catalog.get_iptc(photo_id).unwrap_or_default();
    let meta = Eo1Meta { capture_time: photo.capture_time.clone(), title: iptc.title.clone(), caption: iptc.description.clone() };
    let stem = Path::new(&photo.path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let file_name = naming::file_name(photo.capture_time.as_deref(), &iptc.title, &stem, &photo.uuid);
    let crop_plan = crop_plan(catalog, photo_id, version_key, edit_json.as_deref(), rotation, faces)?;
    let crop_text = match crop_plan {
        CropPlan::Confirmed(r) => format!("confirmed {:.5} {:.5} {:.5} {:.5}", r.x, r.y, r.w, r.h),
        CropPlan::Turned { rect: r, .. } => format!("turned {:.5} {:.5} {:.5} {:.5}", r.x, r.y, r.w, r.h),
        CropPlan::Default { faces: Some((x, y)) } => format!("default {x:.4} {y:.4}"),
        CropPlan::Default { faces: None } => "default".into(),
    };
    let inputs_hash = sha_hex(&[
        RENDER_FORMAT,
        &photo_id.to_string(),
        &version_key.to_string(),
        &edit_hash,
        &crop_text,
        &settings.long_edge.to_string(),
        &settings.quality.to_string(),
        &meta.title,
        &meta.caption,
        meta.capture_time.as_deref().unwrap_or(""),
        &file_name,
    ]);
    Ok(PlannedPhoto {
        photo_id,
        version_key,
        video: crate::scanner::is_video(Path::new(&photo.path)),
        frame: store::frame(catalog.conn(), photo_id, version_key, &edit_hash)?,
        record: store::record(catalog.conn(), settings.share.as_deref().unwrap_or_default(), eo1_album, &file_name)?,
        item,
        edit_hash,
        crop: crop_plan,
        meta,
        file_name,
        inputs_hash,
    })
}

/// The photo ids a link's source holds now (`None` = the source is gone).
///
/// Membership, not what the grid lists: a member flagged missing (its folder being
/// rescanned, its volume unmounted) is still in the album or smart album, and a sync must
/// not take its file off the frame. `list_photos` hides it, so the members are read here.
/// An explicit album also keeps a stacked child the user added to it; a smart album leaves
/// stacked children out, as the library does (a camera JPEG under its RAW is not sent
/// twice). Only a trashed photo counts as gone.
fn source_photos(catalog: &Catalog, source: Source) -> crate::catalog::Result<Option<Vec<i64>>> {
    if source_name(catalog, source)?.is_none() {
        return Ok(None);
    }
    let (sql, binds): (String, Vec<Box<dyn rusqlite::ToSql>>) = match source {
        Source::Album(id) => (
            "SELECT ap.photo_id FROM album_photos ap JOIN photos p ON p.id = ap.photo_id
              -- includes-hidden: an EO1 link keeps missing and stacked members on the frame
              WHERE ap.album_id = ? AND p.trashed_at IS NULL ORDER BY ap.position, ap.photo_id"
                .to_string(),
            vec![Box::new(id)],
        ),
        Source::SmartAlbum(id) => {
            let (wheres, binds) = crate::catalog::rule_to_sql(&catalog.smart_album_rule_json(id)?)?;
            let mut sql = String::from(
                "SELECT p.id FROM photos p
                  -- includes-hidden: an EO1 link keeps missing matches on the frame
                  WHERE p.trashed_at IS NULL AND p.stack_parent_id IS NULL",
            );
            for w in &wheres {
                sql.push_str(" AND ");
                sql.push_str(w);
            }
            sql.push_str(" ORDER BY p.capture_time, p.id");
            (sql, binds)
        }
    };
    let params: Vec<&dyn rusqlite::ToSql> = binds.iter().map(|b| b.as_ref()).collect();
    let mut stmt = catalog.conn().prepare(&sql)?;
    let ids = stmt.query_map(params.as_slice(), |r| r.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Some(ids))
}

fn plan_album(catalog: &Catalog, target: &Target, settings: &Eo1Settings, faces: bool) -> crate::catalog::Result<PlannedAlbum> {
    match target {
        Target::Send { eo1_album, photo_ids } => {
            let eo1_album = naming::sanitize(eo1_album).unwrap_or_else(|| naming::default_album_name(""));
            let photos = photo_ids.iter().map(|&id| plan_photo(catalog, id, &eo1_album, settings, faces)).collect::<Result<_, _>>()?;
            Ok(PlannedAlbum { link: None, label: eo1_album.clone(), eo1_album, photos, stale: Vec::new(), refused: None })
        }
        Target::Link(id) => {
            let link = store::link(catalog.conn(), *id)?.ok_or_else(|| CatalogError::NotFound(format!("EO1 link {id}")))?;
            let label = source_name(catalog, link.source)?.unwrap_or_else(|| link.eo1_album.clone());
            let Some(ids) = source_photos(catalog, link.source)? else {
                return Ok(PlannedAlbum {
                    link: Some(link.id),
                    label,
                    eo1_album: link.eo1_album,
                    photos: Vec::new(),
                    stale: Vec::new(),
                    refused: Some("its ChairPhoto album no longer exists; nothing was removed".into()),
                });
            };
            let photos: Vec<PlannedPhoto> =
                ids.iter().map(|&pid| plan_photo(catalog, pid, &link.eo1_album, settings, faces)).collect::<Result<_, _>>()?;
            let current: std::collections::HashMap<i64, &str> = photos.iter().map(|p| (p.photo_id, p.file_name.as_str())).collect();
            // Only this share's records: another share's files are not here to delete.
            let share = settings.share.as_deref().unwrap_or_default();
            let stale = store::link_records(catalog.conn(), link.id)?
                .into_iter()
                .filter(|r| r.share == share && r.eo1_album == link.eo1_album && current.get(&r.photo_id) != Some(&r.file_name.as_str()))
                .collect();
            Ok(PlannedAlbum { link: Some(link.id), label, eo1_album: link.eo1_album, photos, stale, refused: None })
        }
    }
}

/// Claim a run over `targets` (`None` = every link). `expected`: the catalog the caller read
/// its ids from — `Some` fails closed with [`CATALOG_CHANGED`] once another is open. The
/// check, the reads and the claim run under one catalog lock, taking the EO1 abort inside it
/// (catalog → abort). Blocking (catalog lock): not on a UI thread.
pub fn claim_sync(state: &AppState, expected: Option<CatalogIdentity>, targets: Option<Vec<Target>>) -> Result<Eo1Job, String> {
    let guard = state.catalog.lock().map_err(|e| e.to_string())?;
    let catalog = guard.as_ref().ok_or("No catalog is open")?;
    if expected.is_some_and(|e| !e.is(catalog)) {
        return Err(CATALOG_CHANGED.into());
    }
    let settings = read_settings(catalog).map_err(|e| e.to_string())?;
    if settings.folder.is_none() {
        return Err(NO_FOLDER.into());
    }
    if settings.share.is_none() {
        return Err(NOT_CONFIRMED.into());
    }
    let targets = match targets {
        Some(t) => t,
        None => store::links(catalog.conn()).map_err(|e| e.to_string())?.into_iter().map(|l| Target::Link(l.id)).collect(),
    };
    if targets.is_empty() {
        return Err("No album is linked to EO1 yet.".into());
    }
    let faces = faces_enabled(catalog);
    let albums = targets.iter().map(|t| plan_album(catalog, t, &settings, faces)).collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
    let me = catalog.catalog_uuid().map_err(|e| e.to_string())?;
    let (abort, job) = state.jobs.eo1.install_fresh_numbered()?;
    let read = super::identity_of(catalog);
    drop(guard);
    Ok(Eo1Job { state: state.clone(), read, settings, albums, me, abort, job })
}

impl Eo1Job {
    /// This run's own abort flag: tripping it cancels this run and no other.
    pub fn abort_handle(&self) -> Arc<AtomicBool> {
        self.abort.clone()
    }

    /// How many photos the run will look at, over all its albums.
    pub fn photo_count(&self) -> usize {
        self.albums.iter().map(|a| a.photos.len()).sum()
    }

    /// Run with the production renderer, and the rescan call when a server address is set.
    /// Blocking: call it from a worker thread.
    pub fn run(self) -> Result<SyncOutcome, String> {
        self.run_with(&show_off_frame(), &no_part_hook(), &|server| crate::eo1::rescan::request_rescan(server))
    }

    /// [`run`](Self::run) with an explicit frame renderer, `.part` hook and rescan call.
    /// `Err` = the run stopped before writing anything (no folder, offline); a run that
    /// stopped part-way answers `Ok` with [`SyncOutcome::stopped`] set.
    pub fn run_with(self, render: &FrameRenderer, on_part: &PartHook, rescan: &dyn Fn(&str) -> Result<(), String>) -> Result<SyncOutcome, String> {
        // A newer run tripped the older one when it was claimed; wait for that one to let go
        // of the share before touching it.
        let _writer = WRITER.lock().unwrap_or_else(|e| e.into_inner());
        let Eo1Job { state, read, settings, albums, me, abort, job } = self;
        if abort.load(Ordering::Relaxed) {
            return Err(SYNC_CANCELLED.into());
        }
        let folder = settings.folder.clone().ok_or(NO_FOLDER)?;
        let share = settings.share.clone().ok_or(NOT_CONFIRMED)?;
        check_share(&folder, &share).map_err(|r| r.message())?;
        let folder_id = folder_identity(&folder);
        let total: usize = albums.iter().map(|a| a.photos.len()).sum();
        let mut run = Run {
            state: &state,
            read,
            settings: &settings,
            folder: &folder,
            share: &share,
            me: &me,
            folder_id,
            abort: &abort,
            job,
            render,
            on_part,
            done: 0,
            total,
        };
        let mut outcome = SyncOutcome::default();
        let (result, tally) = super::exports::collect_parity(|| {
            for album in &albums {
                let (out, stop) = run.album(album);
                outcome.albums.push(out);
                if let Some(stop) = stop {
                    outcome.stopped = Some(stop);
                    break;
                }
            }
        });
        let () = result;
        super::exports::record_parity_tally(&state, Some(read), tally);
        let changed = outcome.albums.iter().any(|a| a.counts.written + a.counts.removed > 0);
        if changed {
            if let Some(server) = settings.server.as_deref() {
                outcome.rescan = Some(rescan(server));
            }
        }
        Ok(outcome)
    }
}

/// One run's working state.
struct Run<'a> {
    state: &'a AppState,
    read: CatalogIdentity,
    settings: &'a Eo1Settings,
    folder: &'a Path,
    /// The share this run writes to: the EO1 folder's marker must name it.
    share: &'a str,
    /// This catalog's identity, stamped in every file it writes ([`crate::eo1::stamp`]).
    me: &'a str,
    /// The EO1 folder as this run found it ([`folder_identity`]).
    folder_id: Option<(u64, u64)>,
    abort: &'a AtomicBool,
    job: u64,
    render: &'a FrameRenderer,
    on_part: &'a PartHook,
    done: usize,
    total: usize,
}

/// What one photo came to.
enum Step {
    Written { soft: bool },
    Unchanged,
    NeedsCrop,
    Skipped,
    Failed,
}

impl Run<'_> {
    fn stopped(&self) -> bool {
        self.abort.load(Ordering::Relaxed)
    }

    /// The EO1 folder is still the share this run started on: a share that went away mid-run
    /// leaves an empty mount point (another directory at the same path, with no marker) that
    /// must not be written to or read as "deleted".
    fn still_the_share(&self) -> Result<(), String> {
        check_share(self.folder, self.share).map_err(|_| SHARE_GONE.to_string())?;
        if self.folder_id.is_some() && folder_identity(self.folder) != self.folder_id {
            return Err(SHARE_GONE.into());
        }
        Ok(())
    }

    /// A record write in the catalog this run was claimed from (fails closed after a switch).
    fn record<T>(&self, f: impl FnOnce(&Catalog) -> rusqlite::Result<T>) -> Result<T, String> {
        super::with_catalog_as(self.state, self.read, |c| Ok(f(c)?))
    }

    fn progress(&mut self, album: &str) {
        self.done += 1;
        self.state.send(CoreEvent::Eo1Progress(super::Eo1Progress { done: self.done, total: self.total, job: self.job, album: album.to_string() }));
    }

    /// Sync one album. Returns what it did, and why the whole run must stop, if it must.
    fn album(&mut self, album: &PlannedAlbum) -> (AlbumOutcome, Option<String>) {
        let mut out = AlbumOutcome {
            link: album.link,
            label: album.label.clone(),
            eo1_album: album.eo1_album.clone(),
            counts: Counts::default(),
            error: album.refused.clone(),
        };
        if album.refused.is_some() {
            self.finish_link(album, &out);
            return (out, None);
        }
        let dir = self.folder.join(&album.eo1_album);
        let stop = self.album_body(album, &dir, &mut out.counts);
        if let Some(why) = &stop {
            out.error = Some(why.clone());
        }
        self.finish_link(album, &out);
        (out, stop)
    }

    fn album_body(&mut self, album: &PlannedAlbum, dir: &Path, counts: &mut Counts) -> Option<String> {
        // The album folder is created only when a file is written into it, never for a
        // delete-only pass ([`Run::photo`]).
        // The members whose current file is in place after this run (written or unchanged):
        // only theirs may an old-name file be deleted for.
        let mut placed = std::collections::HashSet::new();
        for photo in &album.photos {
            if self.stopped() {
                return Some(SYNC_CANCELLED.into());
            }
            match self.photo(album, dir, photo) {
                Ok(Step::Written { soft }) => {
                    placed.insert(photo.photo_id);
                    counts.written += 1;
                    if soft {
                        counts.soft += 1;
                    }
                }
                Ok(Step::Unchanged) => {
                    placed.insert(photo.photo_id);
                    counts.unchanged += 1;
                }
                Ok(Step::NeedsCrop) => counts.need_crop += 1,
                Ok(Step::Skipped) => counts.skipped += 1,
                Ok(Step::Failed) => counts.failed += 1,
                // The share or the catalog went away: nothing after this can be trusted.
                Err(stop) => return Some(stop),
            }
            self.progress(&album.eo1_album);
        }
        // The share may have gone since the run started: check it again before reading "not
        // found" as "deleted".
        if !album.stale.is_empty() {
            if let Err(e) = self.still_the_share() {
                return Some(e);
            }
        }
        for record in &album.stale {
            if self.stopped() {
                return Some(SYNC_CANCELLED.into());
            }
            // A member under a new name: its old file goes only once the new one is there,
            // so a photo whose new file could not be written stays on the frame.
            let member = album.photos.iter().any(|p| p.photo_id == record.photo_id);
            if member && !placed.contains(&record.photo_id) {
                continue;
            }
            // The record was read at the claim; a Send may have taken the file over since.
            match self.record(|c| store::record_by_id(c.conn(), record.id)) {
                Ok(Some(now)) if now == *record => {}
                Ok(_) => continue,
                Err(e) => return Some(e),
            }
            let path = dir.join(&record.file_name);
            let removed = match whose(&path, self.me) {
                Whose::Ours => std::fs::remove_file(&path),
                // Another catalog wrote it since: its file, and this record is stale.
                Whose::Theirs => {
                    if let Err(e) = self.record(|c| store::delete_record_if(c.conn(), record)) {
                        return Some(e);
                    }
                    counts.skipped += 1;
                    continue;
                }
                Whose::Unknown(e) => Err(e),
            };
            match removed {
                Ok(()) => {}
                // Gone already, if the album folder it was in is there to say so. Without
                // it (removed by hand, or the share half gone) the record stays.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && album_dir_readable(dir) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    counts.skipped += 1;
                    continue;
                }
                Err(e) => {
                    eprintln!("eo1: couldn't delete {}: {e}", record.file_name);
                    counts.failed += 1;
                    continue;
                }
            }
            // Compare-and-delete: only the record as it was checked above.
            match self.record(|c| store::delete_record_if(c.conn(), record)) {
                Ok(true) => counts.removed += 1,
                Ok(false) => {}
                Err(e) => return Some(e),
            }
        }
        None
    }

    /// Write one photo if it needs writing. `Err` = stop the run.
    fn photo(&self, album: &PlannedAlbum, dir: &Path, photo: &PlannedPhoto) -> Result<Step, String> {
        if photo.video {
            return Ok(Step::Skipped);
        }
        let target = dir.join(&photo.file_name);
        let exists = target.is_file();
        match &photo.record {
            Some(r) if r.inputs_hash == photo.inputs_hash && exists => {
                // Sent where a link wrote the same file: the Send takes it over, as it does
                // when it rewrites it (`store::begin_write`), so no sync removes it.
                if album.link.is_none() && r.link_id.is_some() {
                    self.record(|c| store::release_record(c.conn(), r.id))?;
                }
                return Ok(Step::Unchanged);
            }
            // Recorded, and there: replaced only if this catalog wrote it. Another catalog's
            // write since makes the record stale (dropped; the file is that catalog's).
            Some(r) if exists => match whose(&target, self.me) {
                Whose::Ours => {}
                Whose::Theirs => {
                    self.record(|c| store::delete_record_if(c.conn(), r))?;
                    return Ok(Step::Skipped);
                }
                Whose::Unknown(e) => {
                    eprintln!("eo1: couldn't read {}: {e}", photo.file_name);
                    return Ok(Step::Failed);
                }
            },
            Some(_) => {}
            // A file the module never wrote: not ours to replace.
            None if exists => return Ok(Step::Skipped),
            None => {}
        }
        // Known from an earlier run to need a crop (square or landscape with none confirmed,
        // or a confirmed crop a turn made the wrong shape), and none confirmed since.
        if let Some((w, h)) = photo.frame.filter(|&(_, h)| h > 0) {
            if photo.crop.rect(w as f64 / h as f64).is_none() {
                return Ok(Step::NeedsCrop);
            }
        }
        let Some(item) = &photo.item else { return Ok(Step::Skipped) };
        let frame = match (self.render)(item) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("eo1: render failed for photo {}: {e}", photo.photo_id);
                return Ok(Step::Failed);
            }
        };
        let (fw, fh) = frame.dimensions();
        if fw == 0 || fh == 0 {
            return Ok(Step::Failed);
        }
        self.record(|c| store::set_frame(c.conn(), photo.photo_id, photo.version_key, &photo.edit_hash, (fw, fh)))?;
        let aspect = fw as f64 / fh as f64;
        let Some(rect) = photo.crop.rect(aspect) else { return Ok(Step::NeedsCrop) };
        let out = Eo1Output { long_edge: self.settings.long_edge, quality: self.settings.quality };
        let jpeg = match render::encode(&frame, rect, out, &photo.meta) {
            Ok(j) => j,
            Err(e) => {
                eprintln!("eo1: encode failed for photo {}: {e}", photo.photo_id);
                return Ok(Step::Failed);
            }
        };
        drop(frame);
        if self.stopped() {
            return Err(SYNC_CANCELLED.into());
        }
        if !dir.is_dir() {
            // The share may have gone since the run started (an empty mount point left
            // behind): never create the album folder there.
            self.still_the_share()?;
            std::fs::create_dir(dir).map_err(|e| format!("couldn't create the EO1 album folder: {e}"))?;
        }
        let bytes = match crate::eo1::stamp::stamp(&jpeg.bytes, self.me) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("eo1: couldn't stamp photo {}: {e}", photo.photo_id);
                return Ok(Step::Failed);
            }
        };
        let part = dir.join(naming::part_name(&photo.file_name));
        write_part(&part, &bytes).map_err(|e| format!("couldn't write to the EO1 folder: {e}"))?;
        (self.on_part)(&part)?;
        let write = store::NewWrite {
            share: self.share,
            eo1_album: &album.eo1_album,
            file_name: &photo.file_name,
            photo_id: photo.photo_id,
            version_key: photo.version_key,
            crop: rect,
            link_id: album.link,
        };
        self.record(|c| store::begin_write(c.conn(), &write))?;
        std::fs::rename(&part, &target).map_err(|e| format!("couldn't write to the EO1 folder: {e}"))?;
        self.record(|c| store::finish_write(c.conn(), self.share, &album.eo1_album, &photo.file_name, &photo.inputs_hash))?;
        Ok(Step::Written { soft: jpeg.soft })
    }

    /// Record a link's last sync (best effort: a switched catalog refuses it, rightly).
    fn finish_link(&self, album: &PlannedAlbum, out: &AlbumOutcome) {
        let Some(link) = album.link else { return };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        let line = out.line();
        if let Err(e) = self.record(|c| store::set_link_result(c.conn(), link, now, &line)) {
            eprintln!("eo1: couldn't record the sync of link {link}: {e}");
        }
    }
}

/// Which directory `folder` is (device and inode), to tell a share from the empty mount
/// point an unmount leaves at the same path. `None` where the platform does not say.
fn folder_identity(folder: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(folder).ok().map(|m| (m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = folder;
        None
    }
}

/// Whose a recorded file on the share is ([`crate::eo1::stamp`]).
enum Whose {
    /// This catalog wrote it, or it carries no stamp (written before stamps: the record
    /// decides, as it did then).
    Ours,
    /// Another catalog wrote it.
    Theirs,
    /// It could not be read (`NotFound`: it is gone).
    Unknown(std::io::Error),
}

/// Whose the file at `path` is, for the catalog `me`. Blocking (reads the file's head).
fn whose(path: &Path, me: &str) -> Whose {
    match crate::eo1::stamp::writer(path) {
        Ok(None) => Whose::Ours,
        Ok(Some(writer)) if writer == me => Whose::Ours,
        Ok(Some(_)) => Whose::Theirs,
        Err(e) => Whose::Unknown(e),
    }
}

/// Whether an album folder is there and can be read: only then does a file missing from it
/// count as deleted.
fn album_dir_readable(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok()
}

/// Write `bytes` to `part` whole and flushed to the disk (truncating a leftover of our own).
fn write_part(part: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::File::create(part)?;
    f.write_all(bytes)?;
    f.sync_all()
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests;

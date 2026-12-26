//! Volumes and physical photo locations — the storage layer described in
//! `docs/storage-and-import.md`.
//!
//! A photo's logical identity is its UUID; its *locations* are physical copies on
//! named *volumes*. The [`Catalog::resolve_photo_path`] resolver returns the best
//! currently-available copy, preferring a fast local cache over the primary over a
//! backup. All physical file access (thumbnails, previews, editor launch, export)
//! should go through the resolver rather than assuming a single path.
//!
//! For now everything lives under one default volume (the catalog root), so this
//! mirrors the previous single-path behaviour; multi-volume (NAS) support builds on
//! top of it without changing the read path.

use super::{
    sqlite_param_placeholders, Catalog, CatalogError, LocationRole, PhotoLocation, Result,
    StorageStatus, Volume, VolumeKind, SQLITE_PARAM_CHUNK,
};
use rusqlite::{params, OptionalExtension};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The volume that represents the catalog root. Created automatically.
const DEFAULT_VOLUME_NAME: &str = "catalog-root";

/// One place a photo's bytes might physically be, produced by
/// [`Catalog::photo_path_candidates`] in read-preference order. Pairing the absolute
/// `path` with its originating `volume_id` lets the off-lock stat pass consult the
/// volume-reachability cache to REORDER (never change) which copies it stats first.
#[derive(Debug, Clone, PartialEq)]
pub struct PathCandidate {
    /// The absolute path this copy would live at.
    pub path: PathBuf,
    /// The role this copy plays (local cache / primary / backup / export).
    pub role: LocationRole,
    /// The volume this copy is on, or `None` for the legacy catalog-root fallback
    /// (which is always tried, regardless of any volume's cached reachability).
    pub volume_id: Option<i64>,
}

/// Which resolver policy a caller needs.
///
/// The resolver answers "where is this photo?" for every caller — grid pixels, edit,
/// export, import path classification, `missing` reconciliation. With one shared "best
/// available copy" policy they all paid the same filesystem stats even though their needs
/// differ, so display and scan paths touched slow or offline storage for no benefit. These
/// modes split that policy at the resolver's seam: the pure-SQL half
/// ([`Catalog::photo_path_candidates`] / [`Catalog::volume_rows`]) and the statting half
/// ([`crate::volume_health::pick_existing`]).
///
/// The invariant that constrains all of this (AGENTS.md): *missing/unmounted storage is a
/// normal state, not evidence that the catalog row is invalid*. Only [`Self::FastDisplay`]
/// may answer "no copy" while a copy might in fact sit on a cached-unreachable volume, and
/// it is therefore allowed **only** where that answer feeds a display fallback. It must
/// never reach code that flags a row `missing`, removes/hides a row, or persists derived
/// state — those callers use [`Self::OriginalRequired`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveMode {
    /// Grid/loupe pixels, where a kept persistent thumbnail is an acceptable answer.
    /// Trusts the volume-reachability cache: a candidate on a *cached-unreachable* volume
    /// is not statted at all, so an offline (or hung) NAS never delays the fallback.
    /// Consequently this mode may return `None` while a copy exists — see the type docs.
    FastDisplay,
    /// Edit, export, video streaming, cache warm-up, and `missing` reconciliation: every
    /// caller that needs the real original bytes, or that records a decision about a row.
    /// Two passes, so the reachability cache may only *reorder* stats, never change the
    /// answer — a stale "unreachable" flag costs one deferred stat and nothing else.
    OriginalRequired,
    /// "Which volume and relative path does this absolute path belong to?" — answered from
    /// the `volumes` rows alone ([`Catalog::volume_rows`]). Never stats, so it is safe
    /// under the catalog lock and costs nothing when a volume is offline.
    PathClassification,
}

impl ResolveMode {
    /// Whether this mode may touch the filesystem at all. False only for
    /// [`Self::PathClassification`], which is answered from DB rows.
    pub const fn stats_filesystem(self) -> bool {
        !matches!(self, Self::PathClassification)
    }

    /// Whether a candidate on a cached-unreachable volume must still be statted before the
    /// resolver may answer "no copy exists". True for every mode allowed to decide
    /// something about a row; false only for [`Self::FastDisplay`].
    pub const fn verifies_unreachable(self) -> bool {
        matches!(self, Self::OriginalRequired)
    }
}

impl Catalog {
    // --- volumes ------------------------------------------------------------

    /// Register a named volume of a given kind with a per-machine base path.
    pub fn add_volume(&self, name: &str, base_path: &Path, kind: VolumeKind) -> Result<i64> {
        let uuid = uuid::Uuid::new_v4().to_string();
        self.conn.execute(
            "INSERT INTO volumes(uuid, name, base_path, kind) VALUES(?1, ?2, ?3, ?4)",
            params![uuid, name, base_path.to_string_lossy(), kind.as_db_str()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// All volume rows, PURE SQL — never stats. `reachable` is a `false` placeholder;
    /// callers that need real reachability either stat themselves ([`list_volumes`]) or
    /// consult the off-lock reachability cache. Use this from under the catalog lock to
    /// avoid a slow NAS stat serializing the whole app.
    pub fn volume_rows(&self) -> Result<Vec<Volume>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, uuid, name, base_path, kind FROM volumes ORDER BY name")?;
        let rows = stmt.query_map([], |r| {
            Ok(Volume {
                id: r.get(0)?,
                uuid: r.get(1)?,
                name: r.get(2)?,
                base_path: r.get(3)?,
                kind: VolumeKind::from_db_str(&r.get::<_, String>(4)?),
                reachable: false,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Every volume's `(id, base_path)` — the input the reachability cache
    /// ([`crate::volume_health::VolumeHealth::refresh`]) stats off the catalog lock. PURE
    /// SQL, like [`Catalog::volume_rows`], which it projects.
    pub fn volume_base_paths(&self) -> Result<Vec<(i64, String)>> {
        Ok(self
            .volume_rows()?
            .into_iter()
            .map(|v| (v.id, v.base_path))
            .collect())
    }

    /// All volumes, each flagged with whether its base path currently exists. This
    /// STATS each volume, so it must not be called while holding a lock that a hung NAS
    /// stat could serialize; it's kept for the Volumes preferences UI and cold callers.
    ///
    /// Reachability is the *only* thing this adds over [`volume_rows`]. Anything that just
    /// needs base paths — [`ResolveMode::PathClassification`] work such as
    /// [`volume_for_path`] — must use `volume_rows` and pay nothing when a volume is
    /// offline.
    pub fn list_volumes(&self) -> Result<Vec<Volume>> {
        Ok(self
            .volume_rows()?
            .into_iter()
            .map(|mut v| {
                v.reachable = volume_base_is_dir(&v.base_path);
                v
            })
            .collect())
    }

    /// Remove a volume registration. Refuses to remove the default (catalog-root)
    /// volume, which the resolver relies on. This forgets the catalog's *pointers* to
    /// copies on that volume (photo_locations cascade); it never deletes files on disk.
    pub fn remove_volume(&self, volume_id: i64) -> Result<()> {
        let name: Option<String> = self
            .conn
            .query_row("SELECT name FROM volumes WHERE id = ?1", params![volume_id], |r| {
                r.get(0)
            })
            .optional()?;
        match name {
            None => Err(CatalogError::NotFound(format!("volume {volume_id}"))),
            Some(n) if n == DEFAULT_VOLUME_NAME => Err(CatalogError::Validation(
                "the default catalog-root volume cannot be removed".into(),
            )),
            Some(_) => {
                self.conn
                    .execute("DELETE FROM volumes WHERE id = ?1", params![volume_id])?;
                Ok(())
            }
        }
    }

    fn volume_id_by_name(&self, name: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row("SELECT id FROM volumes WHERE name = ?1", params![name], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// The default volume (catalog root), creating it if missing.
    pub fn ensure_default_volume(&self) -> Result<i64> {
        if let Some(id) = self.volume_id_by_name(DEFAULT_VOLUME_NAME)? {
            return Ok(id);
        }
        let root = self.root().to_path_buf();
        self.add_volume(DEFAULT_VOLUME_NAME, &root, VolumeKind::Local)
    }

    /// Keep the default (catalog-root) volume's base path in sync with the current
    /// catalog root — so re-rooting the catalog (`app::catalogs::reroot_library`) moves the
    /// local volume too. Called on every open.
    pub(crate) fn sync_default_volume_root(&self) -> Result<()> {
        let id = self.ensure_default_volume()?;
        self.conn.execute(
            "UPDATE volumes SET base_path = ?1 WHERE id = ?2",
            params![self.root().to_string_lossy(), id],
        )?;
        Ok(())
    }

    /// Find the volume that contains `absolute` (longest matching base path) and the
    /// path relative to it. Falls back to the default volume (catalog root).
    ///
    /// [`ResolveMode::PathClassification`]: the answer is a prefix comparison over the
    /// `volumes` rows, so this reads [`volume_rows`] and performs ZERO base-path stats.
    /// Import runs it once per scanned file, and it runs under the catalog lock — statting
    /// every volume here (as it did before) put a NAS round-trip in front of each file and
    /// could serialize the whole app behind a hung mount. Reachability is deliberately left
    /// to resolver callers that run off-lock.
    pub fn volume_for_path(&self, absolute: &Path) -> Result<(i64, String)> {
        let mut best: Option<(i64, usize, String)> = None;
        for volume in self.volume_rows()? {
            let base = PathBuf::from(&volume.base_path);
            if let Ok(rel) = absolute.strip_prefix(&base) {
                let len = volume.base_path.len();
                let rel = rel.to_string_lossy().replace('\\', "/");
                if best.as_ref().map_or(true, |(_, best_len, _)| len > *best_len) {
                    best = Some((volume.id, len, rel));
                }
            }
        }
        if let Some((id, _, rel)) = best {
            return Ok((id, rel));
        }
        // Nothing matched — fall back to the default volume.
        let id = self.ensure_default_volume()?;
        let rel = self.to_relative(absolute)?;
        Ok((id, rel))
    }

    // --- locations ----------------------------------------------------------

    /// Record (or update) a photo's primary location, derived from an absolute path.
    pub fn set_primary_location(&self, photo_id: i64, absolute: &Path) -> Result<()> {
        let (volume_id, relative) = self.volume_for_path(absolute)?;
        self.add_location(photo_id, volume_id, &relative, LocationRole::Primary)
    }

    /// Insert or update one location for a photo. Unique per (photo, volume, role).
    pub fn add_location(
        &self,
        photo_id: i64,
        volume_id: i64,
        relative_path: &str,
        role: LocationRole,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO photo_locations(photo_id, volume_id, relative_path, role, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(photo_id, volume_id, role)
             DO UPDATE SET relative_path = excluded.relative_path",
            params![photo_id, volume_id, relative_path, role.as_db_str(), now()],
        )?;
        Ok(())
    }

    /// Remove all of a photo's location records on a given volume (e.g. after an
    /// offload frees the local copy, or when a volume is no longer used). This forgets
    /// the catalog's pointers; it never deletes files on disk.
    pub fn remove_locations_on_volume(&self, photo_id: i64, volume_id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM photo_locations WHERE photo_id = ?1 AND volume_id = ?2",
            params![photo_id, volume_id],
        )?;
        Ok(())
    }

    /// All physical locations recorded for a photo.
    pub fn photo_locations(&self, photo_id: i64) -> Result<Vec<PhotoLocation>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, photo_id, volume_id, relative_path, role
             FROM photo_locations WHERE photo_id = ?1",
        )?;
        let rows = stmt.query_map(params![photo_id], |r| {
            Ok(PhotoLocation {
                id: r.get(0)?,
                photo_id: r.get(1)?,
                volume_id: r.get(2)?,
                relative_path: r.get(3)?,
                role: LocationRole::from_db_str(&r.get::<_, String>(4)?),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Every photo id with a recorded copy under `folder` — the *scanned scope*.
    ///
    /// [`ResolveMode::PathClassification`]: pure prefix comparison over `volumes` and
    /// `photo_locations`, never a stat, so it is safe under the catalog lock and costs
    /// nothing when a volume is offline. This is what makes post-scan reconciliation
    /// proportional to the folder that was scanned instead of to the whole catalog.
    ///
    /// It is deliberately wider than "the files the walk saw": a row whose file was
    /// DELETED since the last scan never appears in the walk, and reconciling it is
    /// exactly the point. Volumes that merely *sit inside* `folder` are included whole.
    pub fn photo_ids_under(&self, folder: &Path) -> Result<Vec<i64>> {
        let mut ids: std::collections::BTreeSet<i64> = std::collections::BTreeSet::new();
        for volume in self.volume_rows()? {
            let base = PathBuf::from(&volume.base_path);
            let prefix = if let Ok(rel) = folder.strip_prefix(&base) {
                // `folder` sits inside this volume — restrict to its subtree ("" = all).
                let rel = rel.to_string_lossy().replace('\\', "/");
                if rel.is_empty() {
                    None
                } else {
                    Some(format!("{rel}/"))
                }
            } else if base.starts_with(folder) {
                None // the whole volume sits inside the scanned folder
            } else {
                continue;
            };
            self.collect_location_photo_ids(volume.id, prefix.as_deref(), &mut ids)?;
        }

        // Legacy rows with no location at all resolve only through the catalog-root
        // fallback, so match them on `photos.path` (root-relative by invariant).
        let root_prefix = if let Ok(rel) = folder.strip_prefix(self.root()) {
            let rel = rel.to_string_lossy().replace('\\', "/");
            if rel.is_empty() {
                Some(None)
            } else {
                Some(Some(format!("{rel}/")))
            }
        } else if self.root().starts_with(folder) {
            Some(None)
        } else {
            None
        };
        if let Some(prefix) = root_prefix {
            let sql = "SELECT id FROM photos p
                       WHERE NOT EXISTS(SELECT 1 FROM photo_locations l WHERE l.photo_id = p.id)";
            match prefix {
                None => {
                    let mut stmt = self.conn.prepare(sql)?;
                    for row in stmt.query_map([], |r| r.get::<_, i64>(0))? {
                        ids.insert(row?);
                    }
                }
                Some(p) => {
                    let mut stmt = self
                        .conn
                        .prepare(&format!("{sql} AND substr(p.path, 1, ?1) = ?2"))?;
                    let len = p.chars().count() as i64;
                    for row in stmt.query_map(params![len, p], |r| r.get::<_, i64>(0))? {
                        ids.insert(row?);
                    }
                }
            }
        }
        Ok(ids.into_iter().collect())
    }

    /// Photo ids with a location on `volume_id`, optionally restricted to a relative-path
    /// prefix. `substr` rather than `LIKE` so a path containing `%`/`_` needs no escaping.
    fn collect_location_photo_ids(
        &self,
        volume_id: i64,
        prefix: Option<&str>,
        out: &mut std::collections::BTreeSet<i64>,
    ) -> Result<()> {
        match prefix {
            None => {
                let mut stmt = self
                    .conn
                    .prepare("SELECT photo_id FROM photo_locations WHERE volume_id = ?1")?;
                for row in stmt.query_map(params![volume_id], |r| r.get::<_, i64>(0))? {
                    out.insert(row?);
                }
            }
            Some(p) => {
                let mut stmt = self.conn.prepare(
                    "SELECT photo_id FROM photo_locations
                     WHERE volume_id = ?1 AND substr(relative_path, 1, ?2) = ?3",
                )?;
                let len = p.chars().count() as i64;
                for row in stmt.query_map(params![volume_id, len, p], |r| r.get::<_, i64>(0))? {
                    out.insert(row?);
                }
            }
        }
        Ok(())
    }

    /// Every photo that holds a name directly in `folder`, by file name (#247): its logical
    /// path (`photos.path`, catalog-root-relative) names it, or one of its locations does —
    /// any role, on a volume whose base `folder` is under, the location's relative path read
    /// under that volume's own base. Trashed, missing and offline photos included: whether the
    /// file is there is not asked. Two queries per volume at most, never one per name, so an
    /// import asks once per folder ([`crate::scanner::free_name::CatalogNames`]).
    ///
    /// [`ResolveMode::PathClassification`]: prefix comparisons, no stat.
    pub fn names_held_in(&self, folder: &Path) -> Result<std::collections::HashMap<String, Vec<NameHolder>>> {
        let mut held: std::collections::HashMap<String, Vec<NameHolder>> = std::collections::HashMap::new();
        let child = |rel: &str, prefix: &str| rel.strip_prefix(prefix).filter(|n| !n.is_empty() && !n.contains('/')).map(str::to_string);
        if let Ok(rel) = folder.strip_prefix(self.root()) {
            let prefix = folder_prefix(rel);
            let mut stmt = self.conn.prepare(
                "SELECT id, uuid, path FROM photos WHERE path >= ?1 AND (?2 IS NULL OR path < ?2)",
            )?;
            let rows = stmt.query_map(params![prefix, prefix_end(&prefix)], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            })?;
            for row in rows {
                let (photo_id, uuid, path) = row?;
                if let Some(name) = child(&path, &prefix) {
                    held.entry(name).or_default().push(NameHolder { photo_id, uuid, by_path: true });
                }
            }
        }
        for volume in self.volume_rows()? {
            let Ok(rel) = folder.strip_prefix(&volume.base_path) else { continue };
            let prefix = folder_prefix(rel);
            let mut stmt = self.conn.prepare(LOCATIONS_IN_FOLDER_SQL)?;
            // `folder` is the volume's base itself: every relative path is in range, up to
            // `char::MAX`, the last code point (no stored path starts with it).
            let end = prefix_end(&prefix).unwrap_or_else(|| char::MAX.to_string());
            let rows = stmt.query_map(params![volume.id, prefix, end], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            })?;
            for row in rows {
                let (photo_id, uuid, path) = row?;
                let Some(name) = child(&path, &prefix) else { continue };
                let holders = held.entry(name).or_default();
                if !holders.iter().any(|h| h.photo_id == photo_id) {
                    holders.push(NameHolder { photo_id, uuid, by_path: false });
                }
            }
        }
        Ok(held)
    }

    /// The capture-identifying metadata (#246's tags) stored for each photo whose logical
    /// path is directly in `folder`, as `(photo_id, key, group, value)` — one query for the
    /// folder ([`crate::scanner::same_photo::stamp_from_metadata`] reads it).
    pub fn capture_metadata_in(&self, folder: &Path) -> Result<Vec<(i64, String, String, String)>> {
        let Ok(rel) = folder.strip_prefix(self.root()) else { return Ok(Vec::new()) };
        let prefix = folder_prefix(rel);
        let mut stmt = self.conn.prepare(
            "SELECT m.photo_id, m.key, m.group_name, m.value, p.path FROM photo_metadata m
             JOIN photos p ON p.id = m.photo_id
             WHERE p.path >= ?1 AND (?2 IS NULL OR p.path < ?2)
               AND m.key IN ('DateTimeOriginal', 'SubSecTimeOriginal', 'CreateDate',
                             'SerialNumber', 'InternalSerialNumber')",
        )?;
        let rows = stmt.query_map(params![prefix, prefix_end(&prefix)], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get::<_, String>(4)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (photo_id, key, group, value, path) = row?;
            if path.strip_prefix(&prefix).is_some_and(|n| !n.contains('/')) {
                out.push((photo_id, key, group, value));
            }
        }
        Ok(out)
    }

    /// Reconcile the `missing` flag across the WHOLE catalog: a photo is hidden
    /// (missing = 1) when its original can't be resolved AND it has no backup copy —
    /// i.e. genuinely gone (e.g. orphan rows left by a re-root). Photos that are merely
    /// offline (on an unmounted NAS) keep a backup location, so they're NOT hidden.
    /// Resolvable photos are un-hidden.
    ///
    /// This is O(catalog) and stats, so it is **explicit maintenance**, not something a
    /// scan runs for free — scans reconcile their own scope with
    /// [`reconcile_missing_for`]. Kept for callers that genuinely change the whole
    /// catalog at once (bundle import) and for the performance harness.
    pub fn reconcile_missing(&self) -> Result<usize> {
        let ids: Vec<i64> = {
            let mut stmt = self.conn.prepare("SELECT id FROM photos")?;
            let ids = stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ids
        };
        self.reconcile_missing_for(&ids)
    }

    /// Reconcile the `missing` flag for a bounded set of photos (duplicates and unknown
    /// ids are ignored). Returns how many rows actually changed.
    ///
    /// [`ResolveMode::OriginalRequired`] — it decides whether to hide a row, so it stats
    /// candidates itself and consults no reachability cache. Two things keep it cheap:
    ///
    /// - `missing = !resolvable && !has_backup`, so a photo with ANY backup location is
    ///   never missing whatever the disk says. `has_backup` is pure SQL, so it is computed
    ///   FIRST and the stats are skipped entirely for those photos. On a NAS-backed
    ///   library that is most of them, and it is also the case where the stat is most
    ///   expensive (an unmounted NAS path).
    /// - Plan → stat → write: the stats happen outside any transaction, and only the rows
    ///   whose flag actually changes are written, in one short transaction at the end.
    pub fn reconcile_missing_for(&self, photo_ids: &[i64]) -> Result<usize> {
        if photo_ids.is_empty() {
            return Ok(0);
        }
        // Plan (pure SQL): current flag + whether a backup copy is recorded. The SELECT
        // also de-duplicates ids and drops any that no longer exist.
        let mut planned: Vec<(i64, bool, bool)> = Vec::new();
        for chunk in photo_ids.chunks(SQLITE_PARAM_CHUNK) {
            let placeholders = sqlite_param_placeholders(chunk.len());
            let mut stmt = self.conn.prepare(&format!(
                "SELECT p.id, p.missing,
                        EXISTS(SELECT 1 FROM photo_locations l JOIN volumes v ON v.id = l.volume_id
                               WHERE l.photo_id = p.id AND v.kind = 'backup')
                 FROM photos p WHERE p.id IN ({placeholders})"
            ))?;
            let binds: Vec<&dyn rusqlite::ToSql> =
                chunk.iter().map(|i| i as &dyn rusqlite::ToSql).collect();
            let rows = stmt.query_map(binds.as_slice(), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? != 0, r.get::<_, bool>(2)?))
            })?;
            for row in rows {
                planned.push(row?);
            }
        }

        // Stat (no transaction held): only for photos that a backup can't already spare.
        let mut changed: Vec<(i64, bool)> = Vec::new();
        for (id, missing_now, has_backup) in planned {
            let missing = !has_backup && self.resolve_photo_path(id)?.is_none();
            if missing != missing_now {
                changed.push((id, missing));
            }
        }

        // Write only what changed, in one transaction.
        if changed.is_empty() {
            return Ok(0);
        }
        let tx = self.begin()?;
        for (id, missing) in &changed {
            self.conn.execute(
                "UPDATE photos SET missing = ?1 WHERE id = ?2",
                params![*missing as i64, id],
            )?;
        }
        tx.commit()?;
        Ok(changed.len())
    }

    /// Photos that are provably gone: no copy exists on any *reachable* volume, and no
    /// copy sits on an *unreachable* volume that might still hold it. Returns `(id, path)`
    /// for each. Conservative by design — a photo with any location on an offline volume
    /// (e.g. an unmounted NAS) is NEVER returned, since the file may be there once mounted.
    /// This is the data behind "remove unavailable photos from the catalog". It stats
    /// files (via the resolver, which checks local copies before backups, so a present
    /// original short-circuits without touching the NAS).
    pub fn find_unavailable_photos(&self) -> Result<Vec<(i64, String)>> {
        let reachable = self.volume_reachability()?;
        // Photos that have at least one location on an unreachable volume — we can't prove
        // those are gone, so they're off-limits for removal.
        let mut uncertain: std::collections::HashSet<i64> = std::collections::HashSet::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT photo_id, volume_id FROM photo_locations")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
            for row in rows {
                let (pid, vid) = row?;
                if !reachable.get(&vid).copied().unwrap_or(false) {
                    uncertain.insert(pid);
                }
            }
        }
        let photos: Vec<(i64, String)> = {
            let mut stmt = self.conn.prepare("SELECT id, path FROM photos")?;
            let v = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            v
        };
        let mut out = Vec::new();
        for (id, path) in photos {
            if uncertain.contains(&id) {
                continue; // might still live on an offline volume — never remove
            }
            if self.resolve_photo_path(id)?.is_some() {
                continue; // a reachable copy actually exists
            }
            out.push((id, path));
        }
        Ok(out)
    }

    /// Remove every photo [`find_unavailable_photos`] reports — deletes only the catalog
    /// rows (cascading to tags, locations, etc.); never touches any file on disk or NAS.
    /// Returns the `(id, path)` list that was removed, for reporting. Wrapped in one
    /// transaction.
    pub fn purge_unavailable_photos(&self) -> Result<Vec<(i64, String)>> {
        let gone = self.find_unavailable_photos()?;
        let tx = self.begin()?;
        for (id, _) in &gone {
            self.conn
                .execute("DELETE FROM photos WHERE id = ?1", params![id])?;
        }
        tx.commit()?;
        Ok(gone)
    }

    /// Photos whose image data is gone: at least one of their copies exists on disk but
    /// every existing copy is 0 bytes (an empty/corrupt file, e.g. a long-ago bad sync).
    /// Such a photo can never be displayed. Returns `(id, path)`. A photo with any
    /// non-empty copy is excluded; one with no existing copy at all is "unavailable", not
    /// "empty" (see [`find_unavailable_photos`]).
    pub fn find_empty_photos(&self) -> Result<Vec<(i64, String)>> {
        // Gather every located absolute path per photo.
        let mut by_photo: std::collections::HashMap<i64, Vec<PathBuf>> =
            std::collections::HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT l.photo_id, v.base_path, l.relative_path
                 FROM photo_locations l JOIN volumes v ON v.id = l.volume_id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            })?;
            for row in rows {
                let (pid, base, rel) = row?;
                by_photo.entry(pid).or_default().push(Path::new(&base).join(&rel));
            }
        }
        let photos: Vec<(i64, String)> = {
            let mut stmt = self.conn.prepare("SELECT id, path FROM photos")?;
            let v = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            v
        };
        let mut out = Vec::new();
        for (id, path) in photos {
            let mut paths = by_photo.remove(&id).unwrap_or_default();
            paths.push(self.to_absolute(&path)); // also consider the catalog-root path
            let mut any_existing = false;
            let mut all_empty = true;
            for p in &paths {
                if let Ok(md) = std::fs::metadata(p) {
                    if md.is_file() {
                        any_existing = true;
                        if md.len() > 0 {
                            all_empty = false;
                            break; // a good copy exists → not empty
                        }
                    }
                }
            }
            if any_existing && all_empty {
                out.push((id, path));
            }
        }
        Ok(out)
    }

    /// Remove every photo [`find_empty_photos`] reports — deletes only the catalog rows
    /// (cascading); never deletes the (empty) file on disk or NAS. Returns the removed list.
    pub fn purge_empty_photos(&self) -> Result<Vec<(i64, String)>> {
        let gone = self.find_empty_photos()?;
        let tx = self.begin()?;
        for (id, _) in &gone {
            self.conn
                .execute("DELETE FROM photos WHERE id = ?1", params![id])?;
        }
        tx.commit()?;
        Ok(gone)
    }

    // --- per-photo storage status -------------------------------------------

    /// Storage status of one photo, derived from its locations' volume kinds and
    /// reachability (see `docs/storage-and-import.md`). A backup *record* counts as
    /// backed-up even if the NAS is currently unmounted (reachability only decides
    /// Archived vs Offline when there's no local copy).
    pub fn photo_storage_status(&self, photo_id: i64) -> Result<StorageStatus> {
        // Delegates to the batch rather than running its own query. The two used to be
        // separate statements over the same tables, which is exactly how one of them
        // ends up with a rule the other lacks — the `role <> 'export'` filter was added
        // to one and silently missing from the other.
        let reachable = self.volume_reachability()?;
        Ok(self
            .photo_storage_statuses(&[photo_id], &reachable)?
            .into_iter()
            .next()
            .map(|(_, status)| status)
            .unwrap_or(StorageStatus::Missing))
    }

    /// Batch storage status for many photos (one query) — for the grid. Returns
    /// `(photo_id, status)` only for the requested ids that have rows; callers treat
    /// a missing id as no-locations.
    ///
    /// `reachable` (`volume_id → reachable`) is supplied by the caller so the NAS stats
    /// can happen OFF the catalog lock (via the [`crate::volume_health`] cache); this
    /// method never stats. A volume absent from the map is treated as unreachable.
    pub fn photo_storage_statuses(
        &self,
        photo_ids: &[i64],
        reachable: &std::collections::HashMap<i64, bool>,
    ) -> Result<Vec<(i64, StorageStatus)>> {
        if photo_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut per_photo: std::collections::HashMap<i64, Vec<(String, i64)>> =
            std::collections::HashMap::new();
        for chunk in photo_ids.chunks(SQLITE_PARAM_CHUNK) {
            let placeholders = sqlite_param_placeholders(chunk.len());
            let mut stmt = self.conn.prepare(&format!(
                "-- An export copy is outbound and one-way (docs/storage-and-import.md,
                 -- \"Export is one-way\"). It sits on whatever volume the user pointed the
                 -- export at, which may well be a backup-kind disk — but it is a hand-off,
                 -- not a safety copy, and must never make a photo read as backed up.
                 SELECT l.photo_id, v.kind, v.id FROM photo_locations l
                 JOIN volumes v ON v.id = l.volume_id
                 WHERE l.photo_id IN ({placeholders}) AND l.role <> 'export'"
            ))?;
            let binds: Vec<&dyn rusqlite::ToSql> =
                chunk.iter().map(|i| i as &dyn rusqlite::ToSql).collect();
            let rows = stmt.query_map(binds.as_slice(), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
            })?;
            for row in rows {
                let (pid, kind, vid) = row?;
                per_photo.entry(pid).or_default().push((kind, vid));
            }
        }
        Ok(photo_ids
            .iter()
            .map(|&pid| {
                let locs = per_photo.get(&pid).map(Vec::as_slice).unwrap_or(&[]);
                (pid, status_from_locations(locs, reachable))
            })
            .collect())
    }

    /// Map of volume id → reachable (computed once per status batch).
    fn volume_reachability(&self) -> Result<std::collections::HashMap<i64, bool>> {
        Ok(self
            .list_volumes()?
            .into_iter()
            .map(|v| (v.id, v.reachable))
            .collect())
    }

    // --- the resolver -------------------------------------------------------

    /// The ordered list of physical paths a photo *might* live at, best (most-preferred
    /// role) first, with the legacy catalog-root fallback appended LAST. PURE SQL — it
    /// never stats the filesystem, so it's safe to call while holding the catalog lock.
    ///
    /// This is the "which paths?" half of the resolver, split out so the "which of these
    /// exists?" half ([`crate::volume_health::pick_existing`]) can stat OFF the lock. A
    /// slow/offline NAS then can't serialize the whole app.
    pub fn photo_path_candidates(&self, photo_id: i64) -> Result<Vec<PathCandidate>> {
        let mut stmt = self.conn.prepare(
            "SELECT v.base_path, l.relative_path, l.role, v.id
             FROM photo_locations l JOIN volumes v ON v.id = l.volume_id
             WHERE l.photo_id = ?1",
        )?;
        let mut candidates: Vec<PathCandidate> = stmt
            .query_map(params![photo_id], |r| {
                let base: String = r.get(0)?;
                let relative: String = r.get(1)?;
                Ok(PathCandidate {
                    path: Path::new(&base).join(&relative),
                    role: LocationRole::from_db_str(&r.get::<_, String>(2)?),
                    volume_id: Some(r.get(3)?),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        candidates.sort_by_key(|c| c.role.priority());

        // Append the legacy catalog-root path LAST, for photos without locations (or as a
        // final fallback). volume_id = None marks it as the always-try root fallback.
        let photo = self.get_photo(photo_id)?;
        candidates.push(PathCandidate {
            path: self.to_absolute(&photo.path),
            role: LocationRole::Primary,
            volume_id: None,
        });

        Ok(candidates)
    }

    /// Return the best currently-available absolute path for a photo: among its
    /// locations on reachable volumes whose file actually exists, the one with the
    /// most-preferred role. Falls back to the catalog-root path. `None` means no
    /// copy is reachable right now (e.g. NAS unmounted).
    ///
    /// Single source of truth: builds the candidate list ([`photo_path_candidates`]) and
    /// returns the first path that exists. Statting callers on the hot path should split
    /// this themselves (candidates under the lock, `pick_existing` off it).
    ///
    /// This convenience form is always [`ResolveMode::OriginalRequired`]: it consults no
    /// reachability cache and stats every candidate in priority order, so it can be used
    /// by callers that record a decision about the row. Hot display paths must NOT use it
    /// — they hold the catalog lock across the stats and cannot ask for
    /// [`ResolveMode::FastDisplay`]; use the split form instead.
    pub fn resolve_photo_path(&self, photo_id: i64) -> Result<Option<PathBuf>> {
        Ok(self
            .photo_path_candidates(photo_id)?
            .into_iter()
            .find(|c| crate::volume_health::candidate_exists(&c.path))
            .map(|c| c.path))
    }

    /// Resolve a photo's path or fail — convenience for callers that need a path.
    pub fn require_photo_path(&self, photo_id: i64) -> Result<PathBuf> {
        self.resolve_photo_path(photo_id)?
            .ok_or_else(|| CatalogError::NotFound(format!("no reachable copy of photo {photo_id}")))
    }

    // --- migration backfill -------------------------------------------------

    /// One-time backfill (schema < 2): create the default volume and give every
    /// photo that lacks a location a primary one derived from its catalog-root path.
    pub(crate) fn backfill_default_volume(&self) -> Result<()> {
        let volume_id = self.ensure_default_volume()?;
        let mut stmt = self.conn.prepare(
            "SELECT id, path FROM photos
             WHERE id NOT IN (SELECT photo_id FROM photo_locations)",
        )?;
        let rows: Vec<(i64, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (photo_id, path) in rows {
            self.add_location(photo_id, volume_id, &path, LocationRole::Primary)?;
        }
        Ok(())
    }
}

// Per-thread count of volume base-path stats, so a unit test can prove that
// `ResolveMode::PathClassification` work performs none of them. Thread-local: `cargo test`
// runs tests in parallel threads, and each test drives its own catalog.
#[cfg(test)]
thread_local! {
    static VOLUME_BASE_STATS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The single reachability stat for a volume base path, funnelled through one function so
/// the test counter above sees every one of them.
/// The locations on one volume (`?1`) whose relative path is in `[?2, ?3)`, with their
/// photo's identity: a range over `idx_photo_locations_volume_path`.
const LOCATIONS_IN_FOLDER_SQL: &str = "SELECT l.photo_id, p.uuid, l.relative_path FROM photo_locations l
     JOIN photos p ON p.id = l.photo_id
     WHERE l.volume_id = ?1 AND l.relative_path >= ?2 AND l.relative_path < ?3";

/// A photo holding a name ([`Catalog::names_held_in`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameHolder {
    pub photo_id: i64,
    pub uuid: String,
    /// Held by the photo's logical path (`photos.path`), not only by one of its locations.
    pub by_path: bool,
}

/// The stored-path prefix of the files directly in the folder `rel` (relative to a root or
/// volume base): `"a/b/"`, or `""` for the root itself.
fn folder_prefix(rel: &Path) -> String {
    let rel = rel.to_string_lossy().replace('\\', "/");
    if rel.is_empty() {
        rel
    } else {
        format!("{rel}/")
    }
}

/// The first string after every string that starts with `prefix` (`"a/b/"` → `"a/b0"`, as
/// `'0'` follows `'/'`), so `path >= prefix AND path < end` uses `photos.path`'s index;
/// `None` for the empty prefix, which every path starts with.
fn prefix_end(prefix: &str) -> Option<String> {
    let stem = prefix.strip_suffix('/')?;
    Some(format!("{stem}0"))
}

fn volume_base_is_dir(base: &str) -> bool {
    #[cfg(test)]
    VOLUME_BASE_STATS.with(|c| c.set(c.get() + 1));
    Path::new(base).is_dir()
}

/// Take and reset this thread's volume base-path stat count (tests only).
#[cfg(test)]
fn take_volume_base_stats() -> usize {
    VOLUME_BASE_STATS.with(|c| c.replace(0))
}

/// Pure status derivation from a photo's `(volume_kind, volume_id)` locations and a
/// map of volume reachability. Kept separate so it's trivially unit-testable.
fn status_from_locations(
    locations: &[(String, i64)],
    reachable: &std::collections::HashMap<i64, bool>,
) -> StorageStatus {
    if locations.is_empty() {
        return StorageStatus::Missing;
    }
    let has_local = locations.iter().any(|(kind, _)| kind == "local");
    let backups: Vec<i64> = locations
        .iter()
        .filter(|(kind, _)| kind == "backup")
        .map(|(_, vid)| *vid)
        .collect();
    let has_backup = !backups.is_empty();
    let backup_reachable = backups
        .iter()
        .any(|vid| reachable.get(vid).copied().unwrap_or(false));

    match (has_local, has_backup) {
        (true, true) => StorageStatus::BackedUp,
        (true, false) => StorageStatus::LocalOnly,
        (false, true) if backup_reachable => StorageStatus::Archived,
        (false, true) => StorageStatus::Offline,
        (false, false) => StorageStatus::Missing,
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTmpDir;
    use crate::volume_health::VolumeHealth;
    use std::time::Duration;

    /// A catalog rooted at `<tmp>/photos`, plus the fixture dir (kept alive for cleanup).
    fn temp_catalog(tag: &str) -> (Catalog, TestTmpDir, PathBuf) {
        let dir = TestTmpDir::new(tag);
        let root = dir.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        let catalog = Catalog::open(&dir.join("t.chairphoto"), &root).unwrap();
        (catalog, dir, root)
    }

    /// Index a photo whose ONLY copy lives on a separate "NAS" volume, then take the mount
    /// away so a `VolumeHealth` refresh caches it as unreachable — while the file itself is
    /// still readable through its original path. That is the stale-flag case the resolver
    /// modes have to disagree about, and it is forced here rather than waited for.
    ///
    /// Returns `(photo_id, nas_volume_id, nas_base, nas_file)`.
    fn photo_on_detachable_nas(
        catalog: &Catalog,
        dir: &TestTmpDir,
        root: &Path,
    ) -> (i64, i64, PathBuf, PathBuf) {
        // The catalog-root copy is never created: the NAS holds the only bytes.
        let id = catalog
            .upsert_photo(&root.join("archive/a.arw"), None, 1, 1)
            .unwrap()
            .id;
        let nas_base = dir.join("nas");
        let nas_file = nas_base.join("archive/a.arw");
        std::fs::create_dir_all(nas_file.parent().unwrap()).unwrap();
        std::fs::write(&nas_file, b"x").unwrap();
        let nas = catalog
            .add_volume("NAS", &nas_base, VolumeKind::Backup)
            .unwrap();
        catalog
            .add_location(id, nas, "archive/a.arw", LocationRole::Backup)
            .unwrap();
        (id, nas, nas_base, nas_file)
    }

    /// The `missing` flag, read straight from the column (it is not on [`super::Photo`]).
    fn is_missing(catalog: &Catalog, photo_id: i64) -> bool {
        catalog
            .conn
            .query_row(
                "SELECT missing FROM photos WHERE id = ?1",
                params![photo_id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
            != 0
    }

    /// End-to-end through the real resolver seam (catalog candidates → `pick_existing`):
    /// with the NAS cached-unreachable, display gives up immediately so the grid can serve
    /// its persistent thumbnail, while every original-required caller still gets the file.
    #[test]
    fn offline_nas_splits_display_from_original_required() {
        let (catalog, dir, root) = temp_catalog("resolve-mode-offline-nas");
        let (id, nas, nas_base, nas_file) = photo_on_detachable_nas(&catalog, &dir, &root);

        // Force "NAS offline": point the health check at the mount while it is renamed
        // away, so the cached verdict is `false`. Restoring it makes the flag stale — the
        // file is present again but the cache still says unreachable.
        let detached = dir.join("nas-detached");
        std::fs::rename(&nas_base, &detached).unwrap();
        let health = VolumeHealth::with_ttl(Duration::MAX);
        health.refresh(&[(nas, nas_base.to_string_lossy().to_string())]);
        assert_eq!(health.reachable(nas), Some(false));
        std::fs::rename(&detached, &nas_base).unwrap();

        let candidates = catalog.photo_path_candidates(id).unwrap();
        assert!(
            candidates.iter().any(|c| c.volume_id == Some(nas)),
            "the NAS copy must be among the candidates"
        );

        assert_eq!(
            crate::volume_health::pick_existing(&candidates, &health, ResolveMode::FastDisplay),
            None,
            "display must fall back rather than stat a cached-unreachable volume"
        );
        assert_eq!(
            crate::volume_health::pick_existing(&candidates, &health, ResolveMode::OriginalRequired),
            Some(nas_file.clone()),
            "edit/export must still reach the original: the cache only reorders stats"
        );
        // The convenience resolver is OriginalRequired by construction (no cache at all).
        assert_eq!(catalog.resolve_photo_path(id).unwrap(), Some(nas_file));
    }

    /// The invariant this whole split is fenced by (AGENTS.md): unmounted storage is a
    /// normal state, never evidence that the row is invalid. `FastDisplay` answering `None`
    /// must therefore leave `missing` alone — reconciliation runs OriginalRequired.
    #[test]
    fn fast_display_none_never_marks_a_photo_missing() {
        let (catalog, dir, root) = temp_catalog("resolve-mode-missing-flag");
        let (id, nas, nas_base, _) = photo_on_detachable_nas(&catalog, &dir, &root);

        let health = VolumeHealth::with_ttl(Duration::MAX);
        let detached = dir.join("nas-detached");
        std::fs::rename(&nas_base, &detached).unwrap();
        health.refresh(&[(nas, nas_base.to_string_lossy().to_string())]);
        std::fs::rename(&detached, &nas_base).unwrap();

        let candidates = catalog.photo_path_candidates(id).unwrap();
        assert_eq!(
            crate::volume_health::pick_existing(&candidates, &health, ResolveMode::FastDisplay),
            None
        );
        catalog.reconcile_missing().unwrap();
        assert!(
            !is_missing(&catalog, id),
            "a photo whose copy is reachable must never be flagged missing"
        );
    }

    /// `volume_for_path` is [`ResolveMode::PathClassification`] work: it must answer from
    /// the `volumes` rows and stat nothing. Import calls it per scanned file under the
    /// catalog lock, so a stat here is a NAS round-trip per file.
    ///
    /// Pinned by counting base-path stats rather than timing: `list_volumes` (the only
    /// caller that legitimately wants reachability) shows the counter working.
    #[test]
    fn volume_for_path_classifies_without_statting_any_volume() {
        let (catalog, dir, root) = temp_catalog("volume-for-path-no-stat");
        // Two volumes whose base paths do NOT exist — an unmounted NAS and a detached card.
        let nas_base = dir.join("nas-not-mounted");
        let card_base = dir.join("card-not-inserted");
        let nas = catalog
            .add_volume("NAS", &nas_base, VolumeKind::Backup)
            .unwrap();
        catalog
            .add_volume("Card", &card_base, VolumeKind::Local)
            .unwrap();

        let _ = take_volume_base_stats();
        let (vid, rel) = catalog.volume_for_path(&nas_base.join("2019/a.arw")).unwrap();
        assert_eq!(
            take_volume_base_stats(),
            0,
            "classification must not stat any volume base path"
        );
        assert_eq!(vid, nas, "an unmounted volume still classifies its own paths");
        assert_eq!(rel, "2019/a.arw");

        // The catalog-root volume is picked for paths under the root, still without stats.
        let (root_vid, root_rel) = catalog.volume_for_path(&root.join("b.arw")).unwrap();
        assert_eq!(take_volume_base_stats(), 0);
        assert_eq!(root_vid, catalog.ensure_default_volume().unwrap());
        assert_eq!(root_rel, "b.arw");

        // Counter sanity: the reachability-reporting call does stat, once per volume.
        let volumes = catalog.list_volumes().unwrap();
        assert_eq!(take_volume_base_stats(), volumes.len());
        assert_eq!(volumes.len(), 3, "catalog-root + NAS + card");
    }

    /// `photo_ids_under` is the scan scope. It must include a row whose FILE is gone (the
    /// walk never sees it, and hiding it is the point of reconciliation) and exclude rows
    /// that live in a sibling folder the scan never looked at.
    #[test]
    fn photo_ids_under_covers_deleted_rows_and_stops_at_the_folder() {
        let (catalog, _dir, root) = temp_catalog("photo-ids-under");
        let mk = |rel: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"x").unwrap();
            (catalog.upsert_photo(&p, None, 1, 1).unwrap().id, p)
        };
        let (a_kept, _) = mk("trip/a.arw");
        let (a_gone, a_gone_path) = mk("trip/gone.arw");
        let (b, _) = mk("other/b.arw");
        std::fs::remove_file(&a_gone_path).unwrap();

        let scope = catalog.photo_ids_under(&root.join("trip")).unwrap();
        assert!(scope.contains(&a_kept));
        assert!(scope.contains(&a_gone), "a row whose file is gone is still in scope");
        assert!(!scope.contains(&b), "a sibling folder is out of scope");

        // Scanning the root covers everything; an unrelated folder covers nothing.
        let all = catalog.photo_ids_under(&root).unwrap();
        assert!([a_kept, a_gone, b].iter().all(|id| all.contains(id)));
        assert!(catalog
            .photo_ids_under(&root.join("nowhere"))
            .unwrap()
            .is_empty());
    }

    /// The scoped pass reconciles exactly its scope: a row under the scanned folder whose
    /// file vanished is hidden, and a row outside it is left alone even though its file is
    /// equally gone. Reconciling the untouched half is what made every scan an O(catalog)
    /// stat pass.
    #[test]
    fn reconcile_missing_for_touches_only_the_given_scope() {
        let (catalog, _dir, root) = temp_catalog("reconcile-scope");
        let mk = |rel: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"x").unwrap();
            let id = catalog.upsert_photo(&p, None, 1, 1).unwrap().id;
            std::fs::remove_file(&p).unwrap();
            id
        };
        let inside = mk("trip/a.arw");
        let outside = mk("other/b.arw");

        let scope = catalog.photo_ids_under(&root.join("trip")).unwrap();
        assert_eq!(catalog.reconcile_missing_for(&scope).unwrap(), 1);
        assert!(is_missing(&catalog, inside));
        assert!(!is_missing(&catalog, outside), "out-of-scope rows are untouched");

        // The full pass is still available as explicit maintenance and catches the rest.
        assert_eq!(catalog.reconcile_missing().unwrap(), 1);
        assert!(is_missing(&catalog, outside));
        // Idempotent: nothing left to change.
        assert_eq!(catalog.reconcile_missing().unwrap(), 0);
    }

    /// `missing = !resolvable && !has_backup`, so a recorded backup already decides the
    /// answer and the stats are pure waste. Counting them proves the short-circuit: the
    /// backed-up photo costs zero candidate stats even though its NAS is unmounted, which
    /// is exactly the copy that would be slowest to stat.
    #[test]
    fn reconcile_skips_the_stats_for_backed_up_photos() {
        let (catalog, dir, root) = temp_catalog("reconcile-short-circuit");
        let plain = root.join("plain.arw");
        std::fs::write(&plain, b"x").unwrap();
        let plain_id = catalog.upsert_photo(&plain, None, 1, 1).unwrap().id;

        let (backed_id, _nas, nas_base, _) = photo_on_detachable_nas(&catalog, &dir, &root);
        std::fs::rename(&nas_base, dir.join("nas-detached")).unwrap(); // NAS offline

        // Baseline: what the un-backed-up photo costs on its own (reconciliation is
        // idempotent, so measuring it twice is safe).
        let _ = crate::volume_health::take_candidate_stats();
        catalog.reconcile_missing_for(&[plain_id]).unwrap();
        let alone = crate::volume_health::take_candidate_stats();
        assert!(alone > 0, "the photo with no backup really is statted");

        catalog
            .reconcile_missing_for(&[plain_id, backed_id])
            .unwrap();
        assert_eq!(
            crate::volume_health::take_candidate_stats(),
            alone,
            "the backed-up photo on an unmounted NAS adds no stats at all"
        );
        assert!(!is_missing(&catalog, plain_id));
        assert!(!is_missing(&catalog, backed_id));
    }

    /// F2 of the #247 review: the names a folder's locations hold are read by a range over
    /// `idx_photo_locations_volume_path`, not a scan of every location in the catalog.
    #[test]
    fn the_names_locations_hold_are_read_by_index() {
        let (catalog, _dir, _root) = temp_catalog("names-held-plan");
        let plan: Vec<String> = catalog
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {LOCATIONS_IN_FOLDER_SQL}"))
            .unwrap()
            .query_map(params![1, "2026/06/28/", "2026/06/280"], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter().any(|step| step.contains("idx_photo_locations_volume_path") && step.contains("relative_path>?")),
            "{plan:?}"
        );
        assert!(!plan.iter().any(|step| step.starts_with("SCAN l")), "{plan:?}");
    }

    /// Even with the NAS genuinely gone, a photo with a backup location is spared. This is
    /// the offline-NAS half of reconciliation: "offline" is not "missing".
    #[test]
    fn reconcile_spares_a_photo_whose_only_copy_is_on_an_unmounted_volume() {
        let (catalog, dir, root) = temp_catalog("resolve-mode-offline-reconcile");
        let (id, _nas, nas_base, _) = photo_on_detachable_nas(&catalog, &dir, &root);
        std::fs::rename(&nas_base, dir.join("nas-detached")).unwrap();

        assert_eq!(catalog.resolve_photo_path(id).unwrap(), None);
        catalog.reconcile_missing().unwrap();
        assert!(
            !is_missing(&catalog, id),
            "an unmounted backup is a normal state, not a missing row"
        );
    }
}

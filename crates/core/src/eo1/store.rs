//! The EO1 module's own tables (`eo1__*`, docs/plugin-system.md "Plugin data storage"),
//! created lazily by [`ensure_schema`]; no core table is altered.
//!
//! - `eo1__links` — a ChairPhoto album or smart album linked to an EO1 album (a folder under
//!   the EO1 folder), with the last sync's time and result. One link per EO1 album, so two
//!   links never own one file.
//! - `eo1__files` — the record: one row per file the module wrote, keyed by EO1 album and
//!   file name, with the photo, version, crop and a hash of the render inputs, and the link
//!   that wrote it (`NULL` for Send selection, or a link's file kept on Unlink). The module
//!   only ever replaces or deletes a file that has a row here. A row whose `inputs_hash` is
//!   empty is a write in progress: the file may or may not have reached its name, so the
//!   next sync writes it again.
//! - `eo1__crops` — the confirmed 9:16 crop per photo version (`version_key` 0 = the
//!   original), with the user rotation of the frame it was drawn on (`rotation`, degrees
//!   clockwise; 0 for crops confirmed before it was stored, when the render ignored the
//!   rotation). A photo without a row gets the default crop when it is portrait, and waits
//!   ("needs a look") when it is square or landscape.
//! - `eo1__frames` — the size each photo version renders at, keyed by a hash of its edit
//!   record: what tells a later sync, without rendering again, that a landscape photo still
//!   needs a look, and what the crop modal lists.

use super::crop::CropRect;
use rusqlite::{params, Connection, OptionalExtension};

/// Create the module's tables if they are missing. Idempotent.
pub fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS eo1__links (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            source_kind   TEXT    NOT NULL CHECK (source_kind IN ('album', 'smart')),
            source_id     INTEGER NOT NULL,
            eo1_album     TEXT    NOT NULL,
            last_sync_at  INTEGER,
            last_result   TEXT    NOT NULL DEFAULT '',
            created_at    INTEGER NOT NULL,
            UNIQUE (source_kind, source_id)
        );
        CREATE UNIQUE INDEX IF NOT EXISTS eo1__links_album ON eo1__links (eo1_album COLLATE NOCASE);
        CREATE TABLE IF NOT EXISTS eo1__files (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            eo1_album     TEXT    NOT NULL,
            file_name     TEXT    NOT NULL,
            photo_id      INTEGER NOT NULL,
            version_key   INTEGER NOT NULL,
            crop          TEXT    NOT NULL,
            inputs_hash   TEXT    NOT NULL,
            link_id       INTEGER REFERENCES eo1__links(id) ON DELETE SET NULL,
            written_at    INTEGER NOT NULL,
            UNIQUE (eo1_album, file_name)
        );
        CREATE INDEX IF NOT EXISTS eo1__files_link ON eo1__files (link_id, photo_id);
        CREATE TABLE IF NOT EXISTS eo1__crops (
            photo_id      INTEGER NOT NULL REFERENCES photos(id) ON DELETE CASCADE,
            version_key   INTEGER NOT NULL,
            x REAL NOT NULL, y REAL NOT NULL, w REAL NOT NULL, h REAL NOT NULL,
            updated_at    INTEGER NOT NULL,
            rotation      INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (photo_id, version_key)
        );
        CREATE TABLE IF NOT EXISTS eo1__frames (
            photo_id      INTEGER NOT NULL REFERENCES photos(id) ON DELETE CASCADE,
            version_key   INTEGER NOT NULL,
            edit_hash     TEXT    NOT NULL,
            width         INTEGER NOT NULL,
            height        INTEGER NOT NULL,
            PRIMARY KEY (photo_id, version_key)
        );
        ",
    )?;
    // A table made before the crop's rotation was stored gains it, as 0: the frame those
    // crops were drawn on was the unturned one.
    let has_rotation = conn
        .prepare("SELECT 1 FROM pragma_table_info('eo1__crops') WHERE name = 'rotation'")?
        .exists([])?;
    if !has_rotation {
        conn.execute_batch("ALTER TABLE eo1__crops ADD COLUMN rotation INTEGER NOT NULL DEFAULT 0;")?;
    }
    Ok(())
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ── Links ─────────────────────────────────────────────────────────────────────

/// What a link syncs from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase", tag = "kind", content = "id")]
pub enum Source {
    Album(i64),
    SmartAlbum(i64),
}

impl Source {
    fn parts(self) -> (&'static str, i64) {
        match self {
            Source::Album(id) => ("album", id),
            Source::SmartAlbum(id) => ("smart", id),
        }
    }

    fn from_parts(kind: &str, id: i64) -> Source {
        if kind == "smart" {
            Source::SmartAlbum(id)
        } else {
            Source::Album(id)
        }
    }
}

/// A linked album.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Link {
    pub id: i64,
    pub source: Source,
    pub eo1_album: String,
    /// Unix seconds of the last sync; `None` = never synced.
    pub last_sync_at: Option<i64>,
    /// The last sync's summary line (or why it stopped); empty = never synced.
    pub last_result: String,
}

/// Every link, oldest first.
pub fn links(conn: &Connection) -> rusqlite::Result<Vec<Link>> {
    ensure_schema(conn)?;
    let mut stmt = conn.prepare(
        "SELECT id, source_kind, source_id, eo1_album, last_sync_at, last_result FROM eo1__links ORDER BY id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(Link {
            id: r.get(0)?,
            source: Source::from_parts(&r.get::<_, String>(1)?, r.get(2)?),
            eo1_album: r.get(3)?,
            last_sync_at: r.get(4)?,
            last_result: r.get(5)?,
        })
    })?;
    rows.collect()
}

/// One link by id.
pub fn link(conn: &Connection, id: i64) -> rusqlite::Result<Option<Link>> {
    Ok(links(conn)?.into_iter().find(|l| l.id == id))
}

/// Why a link could not be made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkRefused {
    /// That ChairPhoto album is already linked.
    SourceLinked,
    /// Another link already writes to that EO1 album.
    AlbumTaken,
}

/// Link `source` to `eo1_album` (already sanitized). Refused when either side is linked.
pub fn create_link(conn: &Connection, source: Source, eo1_album: &str) -> rusqlite::Result<Result<i64, LinkRefused>> {
    ensure_schema(conn)?;
    let (kind, id) = source.parts();
    let linked: bool = conn
        .query_row("SELECT 1 FROM eo1__links WHERE source_kind = ?1 AND source_id = ?2", params![kind, id], |_| Ok(()))
        .optional()?
        .is_some();
    if linked {
        return Ok(Err(LinkRefused::SourceLinked));
    }
    let taken: bool = conn
        .query_row("SELECT 1 FROM eo1__links WHERE eo1_album = ?1 COLLATE NOCASE", params![eo1_album], |_| Ok(()))
        .optional()?
        .is_some();
    if taken {
        return Ok(Err(LinkRefused::AlbumTaken));
    }
    conn.execute(
        "INSERT INTO eo1__links (source_kind, source_id, eo1_album, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![kind, id, eo1_album, now()],
    )?;
    Ok(Ok(conn.last_insert_rowid()))
}

/// Record a link's last sync.
pub fn set_link_result(conn: &Connection, id: i64, at: i64, result: &str) -> rusqlite::Result<()> {
    conn.execute("UPDATE eo1__links SET last_sync_at = ?2, last_result = ?3 WHERE id = ?1", params![id, at, result])?;
    Ok(())
}

/// Remove a link. Its file records stay, with no link (`link_id` set null): the caller has
/// either deleted those files and their records first, or keeps them, and a kept file is
/// then the module's like a sent one — never deleted by a sync.
pub fn delete_link(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    ensure_schema(conn)?;
    conn.execute("UPDATE eo1__files SET link_id = NULL WHERE link_id = ?1", params![id])?;
    conn.execute("DELETE FROM eo1__links WHERE id = ?1", params![id])?;
    Ok(())
}

// ── File records ──────────────────────────────────────────────────────────────

/// One file the module wrote.
#[derive(Debug, Clone, PartialEq)]
pub struct FileRecord {
    pub id: i64,
    pub eo1_album: String,
    pub file_name: String,
    pub photo_id: i64,
    pub version_key: i64,
    pub crop: Option<CropRect>,
    /// Empty: a write that may not have finished (see the module docs).
    pub inputs_hash: String,
    pub link_id: Option<i64>,
}

const RECORD_COLUMNS: &str = "id, eo1_album, file_name, photo_id, version_key, crop, inputs_hash, link_id";

fn record_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<FileRecord> {
    Ok(FileRecord {
        id: r.get(0)?,
        eo1_album: r.get(1)?,
        file_name: r.get(2)?,
        photo_id: r.get(3)?,
        version_key: r.get(4)?,
        crop: serde_json::from_str(&r.get::<_, String>(5)?).ok(),
        inputs_hash: r.get(6)?,
        link_id: r.get(7)?,
    })
}

/// The record of `file_name` in `eo1_album`, if the module wrote it.
pub fn record(conn: &Connection, eo1_album: &str, file_name: &str) -> rusqlite::Result<Option<FileRecord>> {
    ensure_schema(conn)?;
    conn.query_row(
        &format!("SELECT {RECORD_COLUMNS} FROM eo1__files WHERE eo1_album = ?1 AND file_name = ?2"),
        params![eo1_album, file_name],
        record_row,
    )
    .optional()
}

/// Every record a link wrote.
pub fn link_records(conn: &Connection, link_id: i64) -> rusqlite::Result<Vec<FileRecord>> {
    ensure_schema(conn)?;
    let mut stmt = conn.prepare(&format!("SELECT {RECORD_COLUMNS} FROM eo1__files WHERE link_id = ?1 ORDER BY id"))?;
    let rows = stmt.query_map(params![link_id], record_row)?;
    rows.collect()
}

/// How many files the module has recorded in all.
pub fn record_count(conn: &Connection) -> rusqlite::Result<usize> {
    ensure_schema(conn)?;
    conn.query_row("SELECT COUNT(*) FROM eo1__files", [], |r| r.get::<_, i64>(0)).map(|n| n as usize)
}

/// Before a file is renamed into place: its record, with an empty hash (a write in
/// progress). An existing record of that name keeps its link unless `link_id` is `None`
/// (Send selection takes a file over, so no sync deletes it).
pub fn begin_write(
    conn: &Connection,
    eo1_album: &str,
    file_name: &str,
    photo_id: i64,
    version_key: i64,
    crop: CropRect,
    link_id: Option<i64>,
) -> rusqlite::Result<()> {
    ensure_schema(conn)?;
    let crop = serde_json::to_string(&crop).unwrap_or_default();
    conn.execute(
        "INSERT INTO eo1__files (eo1_album, file_name, photo_id, version_key, crop, inputs_hash, link_id, written_at)
         VALUES (?1, ?2, ?3, ?4, ?5, '', ?6, ?7)
         ON CONFLICT (eo1_album, file_name) DO UPDATE SET
            photo_id = excluded.photo_id, version_key = excluded.version_key, crop = excluded.crop,
            inputs_hash = '', written_at = excluded.written_at,
            link_id = CASE WHEN excluded.link_id IS NULL THEN NULL ELSE eo1__files.link_id END",
        params![eo1_album, file_name, photo_id, version_key, crop, link_id, now()],
    )?;
    Ok(())
}

/// After the rename: the file is whole under its name, written from `inputs_hash`.
pub fn finish_write(conn: &Connection, eo1_album: &str, file_name: &str, inputs_hash: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE eo1__files SET inputs_hash = ?3 WHERE eo1_album = ?1 AND file_name = ?2",
        params![eo1_album, file_name, inputs_hash],
    )?;
    Ok(())
}

/// The record `id`, as it is now.
pub fn record_by_id(conn: &Connection, id: i64) -> rusqlite::Result<Option<FileRecord>> {
    ensure_schema(conn)?;
    conn.query_row(&format!("SELECT {RECORD_COLUMNS} FROM eo1__files WHERE id = ?1"), params![id], record_row).optional()
}

/// Delete `seen` only if the record is still as it was read: same file, owner and inputs.
/// `false` = it changed meanwhile (a Send took it over, a run rewrote it) and stays.
pub fn delete_record_if(conn: &Connection, seen: &FileRecord) -> rusqlite::Result<bool> {
    ensure_schema(conn)?;
    let n = conn.execute(
        "DELETE FROM eo1__files WHERE id = ?1 AND eo1_album = ?2 AND file_name = ?3 AND photo_id = ?4
            AND link_id IS ?5 AND inputs_hash = ?6",
        params![seen.id, seen.eo1_album, seen.file_name, seen.photo_id, seen.link_id, seen.inputs_hash],
    )?;
    Ok(n == 1)
}

/// Make `id` owned by no link (a Send found the link's file already as it would write it).
pub fn release_record(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    ensure_schema(conn)?;
    conn.execute("UPDATE eo1__files SET link_id = NULL WHERE id = ?1", params![id])?;
    Ok(())
}

// ── Crops ─────────────────────────────────────────────────────────────────────

/// A confirmed crop: the rectangle, on the frame turned by `rotation` (the photo's user
/// rotation when it was confirmed, degrees clockwise).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConfirmedCrop {
    pub rect: CropRect,
    pub rotation: i64,
}

/// The confirmed crop of a photo version.
pub fn crop(conn: &Connection, photo_id: i64, version_key: i64) -> rusqlite::Result<Option<ConfirmedCrop>> {
    ensure_schema(conn)?;
    conn.query_row(
        "SELECT x, y, w, h, rotation FROM eo1__crops WHERE photo_id = ?1 AND version_key = ?2",
        params![photo_id, version_key],
        |r| Ok(ConfirmedCrop { rect: CropRect { x: r.get(0)?, y: r.get(1)?, w: r.get(2)?, h: r.get(3)? }, rotation: r.get(4)? }),
    )
    .optional()
}

/// Confirm a crop for a photo version, drawn on its frame turned by `rotation`.
pub fn set_crop(conn: &Connection, photo_id: i64, version_key: i64, rect: CropRect, rotation: i64) -> rusqlite::Result<()> {
    ensure_schema(conn)?;
    conn.execute(
        "INSERT INTO eo1__crops (photo_id, version_key, x, y, w, h, updated_at, rotation) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (photo_id, version_key) DO UPDATE SET
            x = excluded.x, y = excluded.y, w = excluded.w, h = excluded.h, updated_at = excluded.updated_at,
            rotation = excluded.rotation",
        params![photo_id, version_key, rect.x, rect.y, rect.w, rect.h, now(), rotation.rem_euclid(360)],
    )?;
    Ok(())
}

// ── Frames ────────────────────────────────────────────────────────────────────

/// The size a photo version renders at, when it was rendered from the edit record whose
/// hash is `edit_hash`.
pub fn frame(conn: &Connection, photo_id: i64, version_key: i64, edit_hash: &str) -> rusqlite::Result<Option<(u32, u32)>> {
    ensure_schema(conn)?;
    conn.query_row(
        "SELECT width, height FROM eo1__frames WHERE photo_id = ?1 AND version_key = ?2 AND edit_hash = ?3",
        params![photo_id, version_key, edit_hash],
        |r| Ok((r.get::<_, i64>(0)? as u32, r.get::<_, i64>(1)? as u32)),
    )
    .optional()
}

/// Remember the size a photo version rendered at.
pub fn set_frame(conn: &Connection, photo_id: i64, version_key: i64, edit_hash: &str, size: (u32, u32)) -> rusqlite::Result<()> {
    ensure_schema(conn)?;
    conn.execute(
        "INSERT INTO eo1__frames (photo_id, version_key, edit_hash, width, height) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (photo_id, version_key) DO UPDATE SET
            edit_hash = excluded.edit_hash, width = excluded.width, height = excluded.height",
        params![photo_id, version_key, edit_hash, size.0 as i64, size.1 as i64],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE photos (id INTEGER PRIMARY KEY);").unwrap();
        ensure_schema(&c).unwrap();
        ensure_schema(&c).unwrap();
        c
    }

    /// A crops table made before the crop's rotation was stored gains the column, its rows
    /// reading as confirmed on the unturned frame.
    #[test]
    fn an_old_crops_table_gains_the_rotation_as_0() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE photos (id INTEGER PRIMARY KEY);
             INSERT INTO photos (id) VALUES (5);
             CREATE TABLE eo1__crops (
                 photo_id INTEGER NOT NULL REFERENCES photos(id) ON DELETE CASCADE,
                 version_key INTEGER NOT NULL,
                 x REAL NOT NULL, y REAL NOT NULL, w REAL NOT NULL, h REAL NOT NULL,
                 updated_at INTEGER NOT NULL,
                 PRIMARY KEY (photo_id, version_key));
             INSERT INTO eo1__crops VALUES (5, 0, 0.1, 0.0, 0.375, 1.0, 0);",
        )
        .unwrap();
        ensure_schema(&c).unwrap();
        ensure_schema(&c).unwrap();
        let rect = CropRect { x: 0.1, y: 0.0, w: 0.375, h: 1.0 };
        assert_eq!(crop(&c, 5, 0).unwrap(), Some(ConfirmedCrop { rect, rotation: 0 }));
    }

    #[test]
    fn one_link_per_source_and_per_eo1_album() {
        let c = conn();
        let a = create_link(&c, Source::Album(1), "Jul").unwrap().unwrap();
        assert_eq!(create_link(&c, Source::Album(1), "Other").unwrap(), Err(LinkRefused::SourceLinked));
        assert_eq!(create_link(&c, Source::SmartAlbum(1), "jul").unwrap(), Err(LinkRefused::AlbumTaken));
        let b = create_link(&c, Source::SmartAlbum(1), "Sommer").unwrap().unwrap();
        assert_ne!(a, b);
        assert_eq!(links(&c).unwrap().len(), 2);
    }

    #[test]
    fn a_send_takes_a_file_over_from_a_link_and_unlinking_keeps_records_unowned() {
        let c = conn();
        let link = create_link(&c, Source::Album(1), "Jul").unwrap().unwrap();
        let rect = CropRect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 };
        begin_write(&c, "Jul", "a.jpg", 1, 0, rect, Some(link)).unwrap();
        finish_write(&c, "Jul", "a.jpg", "h1").unwrap();
        begin_write(&c, "Jul", "b.jpg", 2, 0, rect, Some(link)).unwrap();
        assert_eq!(record(&c, "Jul", "b.jpg").unwrap().unwrap().inputs_hash, "", "a write in progress");
        assert_eq!(link_records(&c, link).unwrap().len(), 2);
        begin_write(&c, "Jul", "a.jpg", 1, 0, rect, None).unwrap();
        assert_eq!(record(&c, "Jul", "a.jpg").unwrap().unwrap().link_id, None, "sent: no sync deletes it");
        // A sync rewriting a sent file keeps it sent.
        begin_write(&c, "Jul", "a.jpg", 1, 0, rect, Some(link)).unwrap();
        assert_eq!(record(&c, "Jul", "a.jpg").unwrap().unwrap().link_id, None);
        delete_link(&c, link).unwrap();
        assert!(links(&c).unwrap().is_empty());
        assert_eq!(record(&c, "Jul", "b.jpg").unwrap().unwrap().link_id, None);
    }

    #[test]
    fn crops_and_frames_round_trip() {
        let c = conn();
        c.execute("INSERT INTO photos (id) VALUES (5)", []).unwrap();
        assert_eq!(crop(&c, 5, 0).unwrap(), None);
        let rect = CropRect { x: 0.1, y: 0.0, w: 0.375, h: 1.0 };
        set_crop(&c, 5, 0, rect, -90).unwrap();
        assert_eq!(crop(&c, 5, 0).unwrap(), Some(ConfirmedCrop { rect, rotation: 270 }));
        assert_eq!(crop(&c, 5, 1).unwrap(), None, "per version");
        set_frame(&c, 5, 0, "e1", (6000, 4000)).unwrap();
        assert_eq!(frame(&c, 5, 0, "e1").unwrap(), Some((6000, 4000)));
        assert_eq!(frame(&c, 5, 0, "e2").unwrap(), None, "another edit: unknown");
    }
}

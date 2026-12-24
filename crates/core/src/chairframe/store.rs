//! The module's own tables (docs/plugin-system.md "Plugin data storage"), created lazily by
//! [`ensure_schema`]; no core table is altered.
//!
//! `chairframe__crops`: the crop someone drew for a photo, version and frame shape, shared by
//! all albums, with the photo's user rotation when it was drawn. `version_id` is `NULL` for
//! the unedited original. A deleted version takes its crops with it: SQLite may give its id
//! to the next version, which must not inherit them.
//!
//! `chairframe__sent`: every file ChairPhoto sent and what is in it, by the name the server
//! keeps it under. A deleted version leaves its name behind, so its files are never taken for
//! the original's.

use super::crop::{CropRect, DrawnCrop};
use super::shape::Shape;
use rusqlite::{params, Connection, OptionalExtension};

/// Create the tables if they are missing. Idempotent.
pub fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS chairframe__crops (
            photo_id      INTEGER NOT NULL REFERENCES photos(id) ON DELETE CASCADE,
            version_id    INTEGER REFERENCES photo_versions(id) ON DELETE CASCADE,
            shape         TEXT    NOT NULL,
            x REAL NOT NULL, y REAL NOT NULL, w REAL NOT NULL, h REAL NOT NULL,
            rotation      INTEGER NOT NULL,
            updated_at    INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS chairframe__crops_key
            ON chairframe__crops (photo_id, IFNULL(version_id, 0), shape);
        CREATE TABLE IF NOT EXISTS chairframe__sent (
            album         TEXT    NOT NULL,
            name          TEXT    NOT NULL,
            photo_id      INTEGER NOT NULL REFERENCES photos(id) ON DELETE CASCADE,
            version_id    INTEGER REFERENCES photo_versions(id) ON DELETE SET NULL,
            version_name  TEXT,
            shape         TEXT    NOT NULL, -- '' = the whole photo
            title         TEXT    NOT NULL,
            sha256        TEXT    NOT NULL, -- '' = not known to have arrived
            sending       TEXT,             -- the sha256 of an upload whose end is not known
            sent_at       INTEGER NOT NULL,
            PRIMARY KEY (album, name)
        );
        CREATE INDEX IF NOT EXISTS chairframe__sent_photo ON chairframe__sent (photo_id);",
    )
}

/// A file ChairPhoto sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub photo_id: i64,
    /// `None` = the original, or a version that was deleted since: see `version_name`.
    pub version_id: Option<i64>,
    /// The version's name when it was sent. [`record_sending`] reads it from the catalog.
    pub version_name: Option<String>,
    pub album: String,
    pub name: String,
    /// The shape it was cropped to, `None` = the whole photo.
    pub cut: Option<Shape>,
    pub title: String,
    /// Of the file that arrived; empty when none is known to have.
    pub sha256: String,
    /// Of an upload that was started and whose end was never seen: it may have arrived.
    pub sending: Option<String>,
    /// Unix seconds.
    pub sent_at: i64,
}

const SENT: &str = "photo_id, version_id, version_name, album, name, shape, title, sha256, sent_at, sending";

fn row_to_sent(r: &rusqlite::Row<'_>) -> rusqlite::Result<Sent> {
    Ok(Sent {
        photo_id: r.get(0)?,
        version_id: r.get(1)?,
        version_name: r.get(2)?,
        album: r.get(3)?,
        name: r.get(4)?,
        cut: r.get::<_, String>(5)?.parse().ok(),
        title: r.get(6)?,
        sha256: r.get(7)?,
        sent_at: r.get(8)?,
        sending: r.get(9)?,
    })
}

/// Everything sent of a photo, newest first.
pub fn sent(conn: &Connection, photo_id: i64) -> rusqlite::Result<Vec<Sent>> {
    ensure_schema(conn)?;
    let sql = format!("SELECT {SENT} FROM chairframe__sent WHERE photo_id = ?1 ORDER BY sent_at DESC, rowid DESC");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([photo_id], row_to_sent)?;
    rows.collect()
}

/// The file sent of this photo, version and shape to this album.
pub fn sent_as(
    conn: &Connection,
    photo_id: i64,
    version_id: Option<i64>,
    album: &str,
    cut: Option<Shape>,
) -> rusqlite::Result<Option<Sent>> {
    let same = |s: &Sent| s.album == album && s.cut == cut && s.is_of(version_id);
    Ok(sent(conn, photo_id)?.into_iter().find(same))
}

impl Sent {
    /// Whether it was made from this version (`None` = the original).
    pub fn is_of(&self, version_id: Option<i64>) -> bool {
        self.version_id == version_id && (version_id.is_some() || self.version_name.is_none())
    }

    /// Whether a file of it is known to have arrived.
    pub fn arrived(&self) -> bool {
        !self.sha256.is_empty()
    }
}

/// Record a file that is about to be sent, in place of the one of the same photo, version and
/// shape in the same album, and of any the album had under this name. Written before the
/// upload, so that however the upload ends, the file is known again as ChairPhoto's own:
/// `sha256` is the file it replaces (empty = none), `sending` the new one. Answers the records
/// it replaced. Run it in a transaction.
pub fn record_sending(conn: &Connection, file: &Sent) -> rusqlite::Result<Vec<Sent>> {
    ensure_schema(conn)?;
    let mut replaced: Vec<Sent> = sent_as(conn, file.photo_id, file.version_id, &file.album, file.cut)?.into_iter().collect();
    let sql = format!("SELECT {SENT} FROM chairframe__sent WHERE album = ?1 AND name = ?2");
    let namesake = conn.query_row(&sql, params![file.album, file.name], row_to_sent).optional()?;
    replaced.extend(namesake.filter(|n| !replaced.contains(n)));
    for before in &replaced {
        forget(conn, &before.album, &before.name)?;
    }
    conn.execute(
        "INSERT INTO chairframe__sent
            (photo_id, version_id, version_name, album, name, shape, title, sha256, sent_at, sending)
         VALUES (?1, ?2, (SELECT name FROM photo_versions WHERE id = ?2), ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            file.photo_id,
            file.version_id,
            file.album,
            file.name,
            file.cut.map(|s| s.to_string()).unwrap_or_default(),
            file.title,
            file.sha256,
            now(),
            file.sending,
        ],
    )?;
    Ok(replaced)
}

/// The upload recorded under `name` arrived, and the server keeps it as `kept_as`. The
/// version's other files take its present name too, so that they still belong together when it
/// is deleted.
pub fn record_arrived(conn: &Connection, album: &str, name: &str, kept_as: &str, sha256: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE OR REPLACE chairframe__sent SET name = ?3, sha256 = ?4, sending = NULL, sent_at = ?5 WHERE album = ?1 AND name = ?2",
        params![album, name, kept_as, sha256, now()],
    )?;
    conn.execute(
        "UPDATE chairframe__sent SET version_name = (SELECT name FROM photo_versions v WHERE v.id = version_id)
         WHERE version_id = (SELECT version_id FROM chairframe__sent WHERE album = ?1 AND name = ?2)",
        params![album, kept_as],
    )?;
    Ok(())
}

/// The upload recorded under `name` arrived, but no frame will show it. It stays ChairPhoto's
/// own to replace, and counts as no file sent.
pub fn record_rejected(conn: &Connection, album: &str, name: &str, kept_as: &str, sha256: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE OR REPLACE chairframe__sent SET name = ?3, sha256 = '', sending = ?4 WHERE album = ?1 AND name = ?2",
        params![album, name, kept_as, sha256],
    )?;
    Ok(())
}

/// Drop the record of a file.
pub fn forget(conn: &Connection, album: &str, name: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM chairframe__sent WHERE album = ?1 AND name = ?2", params![album, name])?;
    Ok(())
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// The crop drawn for this photo, version and shape.
pub fn crop(conn: &Connection, photo_id: i64, version_id: Option<i64>, shape: Shape) -> rusqlite::Result<Option<DrawnCrop>> {
    ensure_schema(conn)?;
    conn.query_row(
        "SELECT x, y, w, h, rotation FROM chairframe__crops
         WHERE photo_id = ?1 AND IFNULL(version_id, 0) = IFNULL(?2, 0) AND shape = ?3",
        params![photo_id, version_id, shape.to_string()],
        |r| {
            let rect = CropRect { x: r.get(0)?, y: r.get(1)?, w: r.get(2)?, h: r.get(3)? };
            Ok(DrawnCrop { rect, rotation: r.get(4)? })
        },
    )
    .optional()
}

/// Keep a crop for this photo, version and shape, in place of the one before.
pub fn set_crop(conn: &Connection, photo_id: i64, version_id: Option<i64>, shape: Shape, crop: DrawnCrop) -> rusqlite::Result<()> {
    ensure_schema(conn)?;
    let CropRect { x, y, w, h } = crop.rect;
    conn.execute(
        "INSERT INTO chairframe__crops (photo_id, version_id, shape, x, y, w, h, rotation, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (photo_id, IFNULL(version_id, 0), shape) DO UPDATE SET
            x = excluded.x, y = excluded.y, w = excluded.w, h = excluded.h,
            rotation = excluded.rotation, updated_at = excluded.updated_at",
        params![photo_id, version_id, shape.to_string(), x, y, w, h, crop.rotation.rem_euclid(360), now()],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use crate::test_support::TestTmpDir;

    fn drawn(x: f64, rotation: i64) -> DrawnCrop {
        DrawnCrop { rect: CropRect { x, y: 0.0, w: 0.375, h: 1.0 }, rotation }
    }

    fn catalog_with_photo(tag: &str) -> (Catalog, TestTmpDir, i64) {
        let dir = TestTmpDir::new(&format!("chairframe-{tag}"));
        let root = dir.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        let catalog = Catalog::open(&dir.join("t.chairphoto"), &root).unwrap();
        let photo = catalog.upsert_photo(&root.join("a.arw"), None, 1, 1).unwrap().id;
        (catalog, dir, photo)
    }

    #[test]
    fn a_crop_is_kept_per_version_and_shape_and_replaced() {
        let (c, _dir, photo) = catalog_with_photo("crops");
        let version = c.create_version(photo, "Mono").unwrap();
        let (tall, wide) = (Shape::new(9, 16).unwrap(), Shape::new(16, 10).unwrap());
        let conn = c.conn();
        assert_eq!(crop(conn, photo, None, tall).unwrap(), None);
        set_crop(conn, photo, None, tall, drawn(0.1, -90)).unwrap();
        set_crop(conn, photo, None, wide, drawn(0.2, 0)).unwrap();
        set_crop(conn, photo, Some(version), tall, drawn(0.3, 0)).unwrap();
        set_crop(conn, photo, None, tall, drawn(0.4, -90)).unwrap();
        assert_eq!(crop(conn, photo, None, tall).unwrap(), Some(drawn(0.4, 270)));
        assert_eq!(crop(conn, photo, None, wide).unwrap(), Some(drawn(0.2, 0)));
        assert_eq!(crop(conn, photo, Some(version), tall).unwrap(), Some(drawn(0.3, 0)));
        assert_eq!(crop(conn, photo, Some(version), wide).unwrap(), None);
    }

    /// SQLite may give a removed photo's id to the next one, as it does a version's.
    #[test]
    fn a_removed_photo_takes_its_crops_along() {
        let (c, _dir, photo) = catalog_with_photo("removed");
        let tall = Shape::new(9, 16).unwrap();
        set_crop(c.conn(), photo, None, tall, drawn(0.1, 0)).unwrap();
        c.conn().execute("DELETE FROM photos WHERE id = ?1", [photo]).unwrap();
        assert_eq!(crop(c.conn(), photo, None, tall).unwrap(), None);
    }

    #[test]
    fn a_new_version_does_not_inherit_a_deleted_ones_crop() {
        let (c, _dir, photo) = catalog_with_photo("reused");
        let tall = Shape::new(9, 16).unwrap();
        let first = c.create_version(photo, "First").unwrap();
        set_crop(c.conn(), photo, None, tall, drawn(0.1, 0)).unwrap();
        set_crop(c.conn(), photo, Some(first), tall, drawn(0.2, 0)).unwrap();
        c.delete_version(first).unwrap();
        let second = c.create_version(photo, "Second").unwrap();
        assert_eq!(first, second, "the id is used again, which is what this is about");
        assert_eq!(crop(c.conn(), photo, Some(second), tall).unwrap(), None);
        assert_eq!(crop(c.conn(), photo, None, tall).unwrap(), Some(drawn(0.1, 0)), "the original's stays");
    }

    fn file(photo_id: i64, version_id: Option<i64>, name: &str, cut: Option<Shape>) -> Sent {
        let (album, title, sha256) = ("Cabin".into(), "Sunset".into(), "aa".into());
        Sent { photo_id, version_id, version_name: None, album, name: name.into(), cut, title, sha256, sending: None, sent_at: 0 }
    }

    #[test]
    fn a_file_is_recorded_per_version_album_and_shape() {
        let (c, _dir, photo) = catalog_with_photo("sent");
        let version = c.create_version(photo, "Mono").unwrap();
        let (conn, tall) = (c.conn(), Shape::new(9, 16));
        record_sending(conn, &file(photo, None, "a (9x16).jpg", tall)).unwrap();
        record_sending(conn, &file(photo, None, "a.jpg", None)).unwrap();
        record_sending(conn, &file(photo, Some(version), "a 2 (9x16).jpg", tall)).unwrap();
        record_sending(conn, &file(photo, None, "b (9x16).jpg", tall)).unwrap();
        let name = |version, album, cut| sent_as(conn, photo, version, album, cut).unwrap().map(|s| s.name);
        assert_eq!(name(None, "Cabin", tall).as_deref(), Some("b (9x16).jpg"), "in place of the one before");
        assert_eq!(name(None, "Cabin", None).as_deref(), Some("a.jpg"));
        assert_eq!(name(Some(version), "Cabin", tall).as_deref(), Some("a 2 (9x16).jpg"));
        assert_eq!(name(None, "Home", tall), None);
        assert_eq!(sent(conn, photo).unwrap().len(), 3);
    }

    #[test]
    fn a_deleted_versions_files_are_not_the_originals() {
        let (c, _dir, photo) = catalog_with_photo("sent-deleted");
        let version = c.create_version(photo, "Mono").unwrap();
        record_sending(c.conn(), &file(photo, Some(version), "a.jpg", None)).unwrap();
        c.delete_version(version).unwrap();
        assert_eq!(sent_as(c.conn(), photo, None, "Cabin", None).unwrap(), None);
        let left = sent(c.conn(), photo).unwrap();
        assert_eq!((left[0].version_id, left[0].version_name.as_deref()), (None, Some("Mono")));
    }
}

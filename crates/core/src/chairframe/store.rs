//! The module's own tables (docs/plugin-system.md "Plugin data storage"), created lazily by
//! [`ensure_schema`]; no core table is altered.
//!
//! `chairframe__crops`: the crop someone drew for a photo, version and frame shape, shared by
//! all albums, with the photo's user rotation when it was drawn. `version_id` is `NULL` for
//! the unedited original. A deleted version takes its crops with it: SQLite may give its id
//! to the next version, which must not inherit them.
//!
//! `chairframe__sent`: every file ChairPhoto sent, the server it went to, and what is in it.
//! These rows are the only way back to files that play on the house's frames, so they outlive
//! what they were made from. A deleted version leaves its name behind, and its files are never
//! taken for the original's. A photo removed from the catalog leaves its UUID behind: the rows
//! become [`strays`], and are the photo's again when it is imported anew ([`relink`]).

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
            id             INTEGER PRIMARY KEY AUTOINCREMENT, -- never used again
            server         TEXT    NOT NULL, -- its address when the file was sent
            album          TEXT    NOT NULL,
            name           TEXT    NOT NULL,
            photo_id       INTEGER REFERENCES photos(id) ON DELETE SET NULL,
            photo_uuid     TEXT    NOT NULL,
            version_id     INTEGER REFERENCES photo_versions(id) ON DELETE SET NULL,
            version_name   TEXT,
            shape          TEXT    NOT NULL, -- '' = the whole photo
            title          TEXT    NOT NULL,
            sha256         TEXT    NOT NULL, -- of ChairPhoto's file there; '' = none is known
            sending        TEXT,             -- of an upload whose end is not known
            shown          INTEGER NOT NULL, -- a file that frames can show is known to be there
            publication_id INTEGER REFERENCES publications(id) ON DELETE SET NULL,
            sent_at        INTEGER NOT NULL,
            UNIQUE (server, album, name)
        );
        CREATE INDEX IF NOT EXISTS chairframe__sent_photo ON chairframe__sent (photo_id);",
    )
}

/// A file ChairPhoto sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub id: i64,
    /// The server's address when it was sent.
    pub server: String,
    pub album: String,
    pub name: String,
    /// `None`: the photo was removed from the catalog.
    pub photo_id: Option<i64>,
    /// `None` = the original, or a version that was deleted since: see `version_name`.
    pub version_id: Option<i64>,
    /// The version's name, or the one it had last.
    pub version_name: Option<String>,
    /// The shape it was cropped to, `None` = the whole photo.
    pub cut: Option<Shape>,
    pub title: String,
    /// Of ChairPhoto's file there; empty when none is known to have arrived.
    pub sha256: String,
    /// Of an upload that was started and whose end was never seen: it may have arrived.
    pub sending: Option<String>,
    /// A file that frames can show is known to be there.
    pub shown: bool,
    /// The catalog's publication this file belongs to.
    pub publication_id: Option<i64>,
    /// Unix seconds.
    pub sent_at: i64,
}

impl Sent {
    /// Whether it was made from this version (`None` = the original).
    pub fn is_of(&self, version_id: Option<i64>) -> bool {
        self.version_id == version_id && (version_id.is_some() || self.version_name.is_none())
    }
}

const SELECT: &str = "SELECT s.id, s.server, s.album, s.name, s.photo_id, s.version_id, IFNULL(v.name, s.version_name), s.shape,
        s.title, s.sha256, s.sending, s.shown, s.publication_id, s.sent_at
    FROM chairframe__sent s LEFT JOIN photo_versions v ON v.id = s.version_id";

fn row_to_sent(r: &rusqlite::Row<'_>) -> rusqlite::Result<Sent> {
    Ok(Sent {
        id: r.get(0)?,
        server: r.get(1)?,
        album: r.get(2)?,
        name: r.get(3)?,
        photo_id: r.get(4)?,
        version_id: r.get(5)?,
        version_name: r.get(6)?,
        cut: r.get::<_, String>(7)?.parse().ok(),
        title: r.get(8)?,
        sha256: r.get(9)?,
        sending: r.get(10)?,
        shown: r.get(11)?,
        publication_id: r.get(12)?,
        sent_at: r.get(13)?,
    })
}

/// Everything sent of a photo, newest first.
pub fn sent(conn: &Connection, photo_id: i64) -> rusqlite::Result<Vec<Sent>> {
    ensure_schema(conn)?;
    let mut stmt = conn.prepare(&format!("{SELECT} WHERE s.photo_id = ?1 ORDER BY s.sent_at DESC, s.id DESC"))?;
    let rows = stmt.query_map([photo_id], row_to_sent)?;
    rows.collect()
}

pub fn sent_by_id(conn: &Connection, id: i64) -> rusqlite::Result<Option<Sent>> {
    ensure_schema(conn)?;
    conn.query_row(&format!("{SELECT} WHERE s.id = ?1"), [id], row_to_sent).optional()
}

/// The files of photos that are no longer in the catalog.
pub fn strays(conn: &Connection) -> rusqlite::Result<Vec<Sent>> {
    ensure_schema(conn)?;
    let mut stmt = conn.prepare(&format!("{SELECT} WHERE s.photo_id IS NULL ORDER BY s.server, s.album, s.name"))?;
    let rows = stmt.query_map([], row_to_sent)?;
    rows.collect()
}

/// Give the files of photos that were removed and imported again back to them. Answers those
/// files, the newest last.
pub fn relink(conn: &Connection) -> rusqlite::Result<Vec<Sent>> {
    ensure_schema(conn)?;
    let mut stmt = conn.prepare("SELECT s.id, p.id FROM chairframe__sent s JOIN photos p ON p.uuid = s.photo_uuid WHERE s.photo_id IS NULL ORDER BY s.sent_at")?;
    let back: Vec<(i64, i64)> = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut files = Vec::new();
    for (id, photo) in back {
        conn.execute("UPDATE chairframe__sent SET photo_id = ?2 WHERE id = ?1", [id, photo])?;
        files.extend(sent_by_id(conn, id)?);
    }
    Ok(files)
}

/// A file that is about to be sent under a name the album does not have.
#[derive(Debug, Clone)]
pub struct NewFile<'a> {
    pub server: &'a str,
    pub album: &'a str,
    pub name: &'a str,
    pub photo_id: i64,
    pub version_id: Option<i64>,
    pub cut: Option<Shape>,
    pub title: &'a str,
}

/// Record a file before it is sent, so that however the upload ends it is known as
/// ChairPhoto's own. `sending`: its sha256. Answers its id. The name must be free: [`forget`]
/// the record that has it, whose file is gone.
pub fn record_new(conn: &Connection, file: &NewFile<'_>, sending: &str) -> rusqlite::Result<i64> {
    ensure_schema(conn)?;
    conn.execute(
        "INSERT INTO chairframe__sent
            (server, album, name, photo_id, photo_uuid, version_id, version_name, shape, title, sha256, sending, shown, sent_at)
         VALUES (?1, ?2, ?3, ?4, (SELECT uuid FROM photos WHERE id = ?4), ?5, (SELECT name FROM photo_versions WHERE id = ?5),
            ?6, ?7, '', ?8, 0, ?9)",
        params![
            file.server,
            file.album,
            file.name,
            file.photo_id,
            file.version_id,
            file.cut.map(|s| s.to_string()).unwrap_or_default(),
            file.title,
            sending,
            now(),
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Record that file `id` is about to be replaced. `there`: the sha256 of the one on the
/// server now, which is ChairPhoto's.
pub fn record_replacing(conn: &Connection, id: i64, there: &str, sending: &str) -> rusqlite::Result<()> {
    conn.execute("UPDATE chairframe__sent SET sha256 = ?2, sending = ?3 WHERE id = ?1", params![id, there, sending])?;
    Ok(())
}

/// The addresses files were sent to, and how many to each.
pub fn servers(conn: &Connection) -> rusqlite::Result<Vec<(String, usize)>> {
    ensure_schema(conn)?;
    let mut stmt = conn.prepare("SELECT server, COUNT(*) FROM chairframe__sent GROUP BY server ORDER BY server")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

/// The server at address `from` is at `to` now. A file that has a namesake there, sent since,
/// stays behind; answers how many do.
pub fn move_server(conn: &Connection, from: &str, to: &str) -> rusqlite::Result<usize> {
    ensure_schema(conn)?;
    conn.execute("UPDATE OR IGNORE chairframe__sent SET server = ?2 WHERE server = ?1", [from, to])?;
    conn.query_row("SELECT COUNT(*) FROM chairframe__sent WHERE server = ?1", [from], |r| r.get(0))
}

/// The upload of file `id` surely did not arrive: what was there before still is.
pub fn record_unsent(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM chairframe__sent WHERE id = ?1 AND sha256 = ''", [id])?;
    conn.execute("UPDATE chairframe__sent SET sending = NULL WHERE id = ?1", [id])?;
    Ok(())
}

/// The upload of file `id` arrived, and the server keeps it as `name`. `shown`: frames can
/// show it. The version's other files take its present name too, for when it is deleted.
pub fn record_arrived(conn: &Connection, id: i64, name: &str, title: &str, sha256: &str, shown: bool) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE OR REPLACE chairframe__sent SET name = ?2, title = ?3, sha256 = ?4, sending = NULL, shown = ?5, sent_at = ?6 WHERE id = ?1",
        params![id, name, title, sha256, shown, now()],
    )?;
    conn.execute(
        "UPDATE chairframe__sent SET version_name = (SELECT name FROM photo_versions v WHERE v.id = version_id)
         WHERE version_id = (SELECT version_id FROM chairframe__sent WHERE id = ?1)",
        [id],
    )?;
    Ok(())
}

pub fn set_publication(conn: &Connection, id: i64, publication: Option<i64>) -> rusqlite::Result<()> {
    conn.execute("UPDATE chairframe__sent SET publication_id = ?2 WHERE id = ?1", params![id, publication])?;
    Ok(())
}

/// Drop the record of a file.
pub fn forget(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM chairframe__sent WHERE id = ?1", [id])?;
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

    fn file(name: &str, photo_id: i64, version_id: Option<i64>) -> NewFile<'_> {
        NewFile { server: "http://a", album: "Cabin", name, photo_id, version_id, cut: None, title: "Sunset" }
    }

    #[test]
    fn a_deleted_versions_files_are_not_the_originals() {
        let (c, _dir, photo) = catalog_with_photo("sent-deleted");
        let version = c.create_version(photo, "Mono").unwrap();
        record_new(c.conn(), &file("a.jpg", photo, Some(version)), "aa").unwrap();
        c.rename_version(version, "Silver").unwrap();
        assert_eq!(sent(c.conn(), photo).unwrap()[0].version_name.as_deref(), Some("Silver"), "its present name");
        c.delete_version(version).unwrap();
        let left = sent(c.conn(), photo).unwrap();
        assert_eq!((left[0].version_id, left[0].version_name.as_deref(), left[0].is_of(None)), (None, Some("Mono"), false));
    }

    #[test]
    fn an_upload_that_failed_leaves_what_was_there() {
        let (c, _dir, photo) = catalog_with_photo("sent-unsent");
        let conn = c.conn();
        let id = record_new(conn, &file("a.jpg", photo, None), "aa").unwrap();
        record_unsent(conn, id).unwrap();
        assert_eq!(sent(conn, photo).unwrap(), [], "nothing was there");
        let id = record_new(conn, &file("a.jpg", photo, None), "aa").unwrap();
        record_arrived(conn, id, "a.jpg", "Sunset", "aa", true).unwrap();
        record_replacing(conn, id, "aa", "bb").unwrap();
        record_unsent(conn, id).unwrap();
        let left = &sent(conn, photo).unwrap()[0];
        assert_eq!((left.sha256.as_str(), left.sending.as_ref(), left.shown), ("aa", None, true));
    }

    #[test]
    fn a_photo_that_is_imported_again_gets_its_files_back() {
        let (c, _dir, photo) = catalog_with_photo("sent-stray");
        let conn = c.conn();
        let uuid: String = conn.query_row("SELECT uuid FROM photos WHERE id = ?1", [photo], |r| r.get(0)).unwrap();
        let id = record_new(conn, &file("a.jpg", photo, None), "aa").unwrap();
        c.remove_photo(photo).unwrap();
        assert!(relink(conn).unwrap().is_empty());
        assert_eq!(strays(conn).unwrap().iter().map(|s| (s.id, s.photo_id)).collect::<Vec<_>>(), [(id, None)]);
        // Its id is used again by a photo it has nothing to do with.
        let other = c.upsert_photo(&_dir.join("photos/b.arw"), None, 1, 1).unwrap().id;
        assert!(relink(conn).unwrap().is_empty() && sent(conn, other).unwrap().is_empty());
        let again = c.upsert_photo(&_dir.join("photos/a.arw"), None, 1, 1).unwrap().id;
        conn.execute("UPDATE photos SET uuid = ?1 WHERE id = ?2", params![uuid, again]).unwrap();
        assert_eq!(relink(conn).unwrap()[0].photo_id, Some(again));
        assert!(strays(conn).unwrap().is_empty());
    }
}

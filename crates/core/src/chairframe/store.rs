//! The module's own table (docs/plugin-system.md "Plugin data storage"), created lazily by
//! [`ensure_schema`]; no core table is altered.
//!
//! `chairframe__crops`: the crop someone drew for a photo, version and frame shape, shared by
//! all albums, with the photo's user rotation when it was drawn. `version_id` is `NULL` for
//! the unedited original. A deleted version takes its crops with it: SQLite may give its id
//! to the next version, which must not inherit them.

use super::crop::{CropRect, DrawnCrop};
use super::shape::Shape;
use rusqlite::{params, Connection, OptionalExtension};

/// Create the table if it is missing. Idempotent.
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
            ON chairframe__crops (photo_id, IFNULL(version_id, 0), shape);",
    )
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
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let CropRect { x, y, w, h } = crop.rect;
    conn.execute(
        "INSERT INTO chairframe__crops (photo_id, version_id, shape, x, y, w, h, rotation, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (photo_id, IFNULL(version_id, 0), shape) DO UPDATE SET
            x = excluded.x, y = excluded.y, w = excluded.w, h = excluded.h,
            rotation = excluded.rotation, updated_at = excluded.updated_at",
        params![photo_id, version_id, shape.to_string(), x, y, w, h, crop.rotation.rem_euclid(360), now],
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
}

//! Culling marks — stars, pick/reject, colour label — written for a whole action at once, and
//! taken back.
//!
//! One key can mark every selected photo. [`Catalog::mark_photos`] writes such an action in
//! one transaction, all of it or nothing, and answers with what each photo held before: a
//! [`MarkChange`] per photo whose value moved. [`Catalog::restore_marks`] puts those values
//! back, and leaves alone any photo whose value is no longer the one the action wrote, since
//! something else has changed it in the meantime.
//!
//! A change names its photo by id *and* uuid: SQLite gives a removed row's id to the next
//! photo imported, which must not get the old one's marks.
//!
//! Marks live in the catalog only; no sidecar is written here.

use super::{now, Catalog, CatalogError, PickState, Result};
use rusqlite::{params, OptionalExtension};

/// One culling field with a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CullingMark {
    /// Stars, 0–5 (0 clears).
    Rating(i64),
    Pick(PickState),
    /// A colour label's stored name; `""` clears it.
    Label(String),
}

/// What one action did to one photo's field: `before` and `after` are the same field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkChange {
    pub photo_id: i64,
    pub uuid: String,
    pub before: CullingMark,
    pub after: CullingMark,
}

impl MarkChange {
    /// The change that takes this one back: undo's opposite, and so on.
    pub fn reversed(self) -> Self {
        MarkChange { before: self.after, after: self.before, ..self }
    }
}

/// What [`Catalog::restore_marks`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoredMarks {
    /// The changes taken back, as they were handed in.
    pub restored: Vec<MarkChange>,
    /// Photos left alone: changed since by something else, or no longer in the catalog.
    pub skipped: usize,
}

impl Catalog {
    /// Write `marks` in order, all of them or none; returns what each photo held before, for
    /// the photos whose value moved.
    pub fn mark_photos(&self, marks: &[(i64, CullingMark)]) -> Result<Vec<MarkChange>> {
        let tx = self.conn.unchecked_transaction()?;
        let mut changes = Vec::new();
        for (photo_id, mark) in marks {
            if matches!(mark, CullingMark::Rating(r) if !(0..=5).contains(r)) {
                return Err(CatalogError::Tag("rating must be 0..=5".into()));
            }
            // By id, whatever the photo's state: a stacked child is marked from the loupe.
            let row = tx
                .prepare_cached("SELECT uuid, rating, pick_state, color_label FROM photos WHERE id = ?1")?
                .query_row(params![photo_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
                })
                .optional()?;
            let Some((uuid, rating, pick, label)) = row else {
                return Err(CatalogError::NotFound(format!("photo {photo_id}")));
            };
            let before = match mark {
                CullingMark::Rating(_) => CullingMark::Rating(rating),
                CullingMark::Pick(_) => CullingMark::Pick(PickState::from_db_str(&pick)),
                CullingMark::Label(_) => CullingMark::Label(label),
            };
            if before != *mark {
                write_if(&tx, *photo_id, &uuid, &before, mark)?;
                changes.push(MarkChange { photo_id: *photo_id, uuid, before, after: mark.clone() });
            }
        }
        tx.commit()?;
        Ok(changes)
    }

    /// Take `changes` back, newest first, in one transaction: each photo whose field still
    /// holds the change's `after` gets its own `before` again; the others are left alone and
    /// counted.
    pub fn restore_marks(&self, changes: &[MarkChange]) -> Result<RestoredMarks> {
        let tx = self.conn.unchecked_transaction()?;
        let mut out = RestoredMarks::default();
        for change in changes.iter().rev() {
            if write_if(&tx, change.photo_id, &change.uuid, &change.after, &change.before)? {
                out.restored.push(change.clone());
            } else {
                out.skipped += 1;
            }
        }
        tx.commit()?;
        out.restored.reverse();
        Ok(out)
    }
}

/// Set one field to `to` on the photo that is still `(id, uuid)` and still holds `from`
/// (the same field); returns whether there was one.
fn write_if(conn: &rusqlite::Connection, id: i64, uuid: &str, from: &CullingMark, to: &CullingMark) -> Result<bool> {
    let set = |column: &str, from: &dyn rusqlite::ToSql, to: &dyn rusqlite::ToSql| -> Result<bool> {
        let sql = format!(
            "UPDATE photos SET {column} = ?1, updated_at = ?2 WHERE id = ?3 AND uuid = ?4 AND {column} = ?5"
        );
        Ok(conn.prepare_cached(&sql)?.execute(params![to, now(), id, uuid, from])? > 0)
    };
    match (from, to) {
        (CullingMark::Rating(a), CullingMark::Rating(b)) => set("rating", a, b),
        (CullingMark::Pick(a), CullingMark::Pick(b)) => set("pick_state", &a.as_db_str(), &b.as_db_str()),
        (CullingMark::Label(a), CullingMark::Label(b)) => set("color_label", a, b),
        _ => Err(CatalogError::Tag("a mark change must stay on one field".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use CullingMark::*;

    fn catalog(name: &str, n: usize) -> (std::path::PathBuf, Catalog, Vec<i64>) {
        let dir = std::env::temp_dir().join(format!("chairphoto-marks-{name}-{}", uuid::Uuid::new_v4()));
        let c = Catalog::open(&dir.join("t.chairphoto"), &dir).unwrap();
        let ids = (0..n).map(|i| c.upsert_photo(&dir.join(format!("p{i}.ARW")), None, 0, 1).unwrap().id).collect();
        (dir, c, ids)
    }

    fn ratings(c: &Catalog, ids: &[i64]) -> Vec<i64> {
        ids.iter().map(|&i| c.get_photo(i).unwrap().rating).collect()
    }

    #[test]
    fn an_action_answers_each_photos_own_earlier_value_and_is_taken_back() {
        let (dir, c, ids) = catalog("own", 4);
        c.mark_photos(&[(ids[0], Rating(3)), (ids[1], Rating(5)), (ids[2], Label("Red".into()))]).unwrap();
        let wiped = c.mark_photos(&ids.iter().map(|&i| (i, Rating(0))).collect::<Vec<_>>()).unwrap();
        assert_eq!(wiped.iter().map(|w| w.photo_id).collect::<Vec<_>>(), &ids[..2], "only what moved");
        let back = c.restore_marks(&wiped).unwrap();
        assert_eq!((back.restored.as_slice(), back.skipped), (wiped.as_slice(), 0));
        assert_eq!(ratings(&c, &ids), [3, 5, 0, 0]);
        // Redo is the reversed change.
        let redo: Vec<MarkChange> = back.restored.into_iter().map(MarkChange::reversed).collect();
        c.restore_marks(&redo).unwrap();
        assert_eq!(ratings(&c, &ids), [0, 0, 0, 0]);
        assert_eq!(c.get_photo(ids[2]).unwrap().label, "Red", "another field is not touched");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_value_changed_since_and_a_reused_id_are_left_alone() {
        let (dir, c, ids) = catalog("since", 3);
        let step = c.mark_photos(&ids.iter().map(|&i| (i, Rating(4))).collect::<Vec<_>>()).unwrap();
        c.set_culling(ids[1], Some(2), None, None).unwrap();
        // The last photo leaves the catalog and the next import gets its id.
        c.conn.execute("DELETE FROM photos WHERE id = ?1", params![ids[2]]).unwrap();
        let other = c.upsert_photo(&dir.join("other.ARW"), None, 0, 1).unwrap();
        assert_eq!(other.id, ids[2], "SQLite reused the id");
        c.set_culling(other.id, Some(4), None, None).unwrap();
        let back = c.restore_marks(&step).unwrap();
        assert_eq!((back.restored.len(), back.skipped), (1, 2));
        assert_eq!(ratings(&c, &ids), [0, 2, 4]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_action_that_fails_part_way_writes_nothing() {
        let (dir, c, ids) = catalog("atomic", 2);
        assert!(c.mark_photos(&[(ids[0], Rating(4)), (9_999, Rating(4))]).is_err());
        assert!(c.mark_photos(&[(ids[0], Rating(4)), (ids[1], Rating(6))]).is_err());
        assert_eq!(ratings(&c, &ids), [0, 0]);
        std::fs::remove_dir_all(dir).ok();
    }

    /// Two marks on one photo in one action (Compare's verdicts can do this) go back in order.
    #[test]
    fn repeated_marks_on_one_photo_unwind_to_the_first_value() {
        let (dir, c, ids) = catalog("twice", 1);
        let step = c
            .mark_photos(&[(ids[0], Pick(PickState::Reject)), (ids[0], Pick(PickState::Pick))])
            .unwrap();
        assert_eq!(c.restore_marks(&step).unwrap().skipped, 0);
        assert_eq!(c.get_photo(ids[0]).unwrap().pick_state, PickState::None);
        std::fs::remove_dir_all(dir).ok();
    }
}

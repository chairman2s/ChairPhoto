//! Which versions were merged from which photos (docs/editing.md "Merging a burst").
//!
//! Such a version is drawn from the files of all its frames, and it belongs to one of them. The
//! others know nothing of it, so whoever deletes one is told here what goes with it.

use super::{photo_identity_for, Catalog, Result};
use rusqlite::{params, OptionalExtension as _};
use std::collections::HashSet;

/// A version merged from a burst, by the photos this catalog holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedVersion {
    pub version_id: i64,
    /// The photo it is a version of.
    pub photo_id: i64,
    /// The photos it needs, itself included; one this catalog does not know is left out.
    pub frames: Vec<i64>,
}

/// How many of `versions` are lost when `gone` go: they need one of them and belong to a photo
/// that stays. (A version of a photo that goes, goes with it.)
pub fn merged_versions_needing(versions: &[MergedVersion], gone: &[i64]) -> usize {
    let gone: HashSet<i64> = gone.iter().copied().collect();
    versions.iter().filter(|v| !gone.contains(&v.photo_id) && v.frames.iter().any(|f| gone.contains(f))).count()
}

impl Catalog {
    /// Every version merged from a burst, photos in the trash included. Reads the settings of
    /// all versions: keep it off the UI thread.
    pub fn merged_versions(&self) -> Result<Vec<MergedVersion>> {
        let mut q = self.conn.prepare(r#"SELECT id, photo_id, edit_json FROM photo_versions WHERE edit_json LIKE '%"burst"%' ORDER BY id"#)?;
        let rows = q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))?;
        let mut found = Vec::new();
        for row in rows {
            let (version_id, photo_id, json) = row?;
            let mut frames = Vec::new();
            for identity in frame_identities(&json) {
                let id: Option<i64> = self
                    .conn
                    .query_row(
                        "-- includes-hidden: a frame in the trash is still on disk, and the
                         -- version still needs it.
                         SELECT id FROM photos WHERE uuid = ?1",
                        params![identity],
                        |r| r.get(0),
                    )
                    .optional()?;
                frames.extend(id);
            }
            if !frames.is_empty() {
                found.push(MergedVersion { version_id, photo_id, frames });
            }
        }
        Ok(found)
    }
}

/// The frames `edit_json` names, as identities. Read leniently, not as `RawSettings`: a version
/// that a newer build saved needs its photos too.
fn frame_identities(edit_json: &str) -> Vec<String> {
    let record: serde_json::Value = serde_json::from_str(edit_json).unwrap_or_default();
    let burst = record.pointer("/raw/burst").and_then(|b| b.as_array());
    burst.into_iter().flatten().filter_map(|f| photo_identity_for(f.get("uuid")?.as_str()?)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::NewVersion;

    fn catalog(photos: usize) -> (crate::test_support::TestTmpDir, Catalog, Vec<i64>) {
        let dir = crate::test_support::TestTmpDir::new("merged-versions");
        std::fs::create_dir_all(dir.join("library")).unwrap();
        let c = Catalog::open(&dir.join("c.chairphoto"), &dir.join("library")).unwrap();
        let add = |i: usize| {
            let path = c.root().join(format!("{i}.ARW"));
            std::fs::write(&path, b"x").unwrap();
            c.upsert_photo(&path, None, 0, 1).unwrap().id
        };
        let ids = (0..photos).map(add).collect();
        (dir, c, ids)
    }

    fn uuid(c: &Catalog, id: i64) -> String {
        c.conn().query_row("SELECT uuid FROM photos WHERE id = ?1", [id], |r| r.get(0)).unwrap()
    }

    /// A version of `of` merged from `frames`, with a setting no build of today knows.
    fn merge(c: &Catalog, of: i64, frames: &[String]) -> i64 {
        let burst: Vec<_> = frames.iter().map(|u| serde_json::json!({"uuid": u, "sha256": "0", "name": "x.ARW"})).collect();
        let json = serde_json::json!({"engine": 3, "raw": {"rev": 1, "burst": burst, "later": true}}).to_string();
        c.create_version_with(of, "Merged", &json, NewVersion::Change).unwrap()
    }

    #[test]
    fn a_photo_is_needed_by_the_merged_versions_of_other_photos() {
        let (_dir, c, p) = catalog(5);
        let u = |i: usize| uuid(&c, p[i]);
        let a = merge(&c, p[0], &[u(0), u(1), u(2).to_uppercase()]);
        let b = merge(&c, p[3], &[u(3), u(1), "11111111-1111-4111-8111-111111111111".into()]);
        c.create_version_with(p[4], r#"about a "burst""#, r#"{"note": {"burst": 1}}"#, NewVersion::Change).unwrap();
        c.create_version_with(p[4], "plain", "{}", NewVersion::Change).unwrap();

        let found = c.merged_versions().unwrap();
        assert_eq!(
            found,
            [
                MergedVersion { version_id: a, photo_id: p[0], frames: vec![p[0], p[1], p[2]] },
                MergedVersion { version_id: b, photo_id: p[3], frames: vec![p[3], p[1]] },
            ]
        );
        let need = |gone: &[i64]| merged_versions_needing(&found, gone);
        assert_eq!((need(&[p[1]]), need(&[p[2]]), need(&[p[1], p[2]])), (2, 1, 2));
        assert_eq!(need(&[p[0]]), 0, "its version goes with it");
        assert_eq!(need(&[p[0], p[1]]), 1);
        assert_eq!((need(&[p[4]]), need(&[])), (0, 0));

        // In the trash nothing is lost yet, and what is needed is still known.
        c.trash_photos(&[p[1]]).unwrap();
        assert_eq!(c.merged_versions().unwrap(), found);
        c.remove_photo(p[1]).unwrap();
        assert_eq!(c.merged_versions().unwrap()[0].frames, [p[0], p[2]]);
    }

    /// What went to the trash with its stack counts too.
    #[test]
    fn trashing_says_which_merged_versions_need_what_was_trashed() {
        let (_dir, c, p) = catalog(4);
        merge(&c, p[0], &[uuid(&c, p[0]), uuid(&c, p[2])]);
        c.conn().execute("UPDATE photos SET stack_parent_id = ?1 WHERE id = ?2", params![p[1], p[2]]).unwrap();
        assert_eq!(c.trash_photos(&[p[3]]).unwrap().needed, 0);
        let s = c.trash_photos(&[p[1]]).unwrap();
        assert_eq!((s.trashed, s.cascaded, s.needed), (1, 1, 1));
        assert_eq!(c.trash_photos(&[p[1]]).unwrap().needed, 0, "it was there already");
        assert_eq!(c.trash_photos(&[p[0]]).unwrap().needed, 0, "its own version");
    }
}

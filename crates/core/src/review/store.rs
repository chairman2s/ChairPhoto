//! The `review__*` tables: a review's record in its catalog. They are this module's own
//! (docs/plugin-system.md, "Plugin data storage"), made on first use, and never refer to a
//! core table by id: a photo is its UUID, so the record survives the photo's id being given
//! to another.
//!
//! What is here is what guests entered, with who entered it. Nothing in the catalog's own
//! data reads these tables; a suggestion becomes a tag, a name or a rating only through
//! `app::review::settle`, and each one only once: `review__decisions` holds what the owner
//! accepted or dropped.

use super::state::{Allowed, Change, Record, RecordPhoto};
use rusqlite::{params, Connection, OptionalExtension as _};

pub fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS review__sessions (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             title TEXT NOT NULL,
             allowed TEXT NOT NULL,
             started_at INTEGER NOT NULL,
             ended_at INTEGER,
             ended_why TEXT
         );
         CREATE TABLE IF NOT EXISTS review__photos (
             session_id INTEGER NOT NULL,
             place INTEGER NOT NULL,
             photo_uuid TEXT NOT NULL,
             PRIMARY KEY (session_id, place)
         );
         CREATE TABLE IF NOT EXISTS review__faces (
             session_id INTEGER NOT NULL,
             place INTEGER NOT NULL,
             face_id INTEGER NOT NULL,
             x REAL NOT NULL, y REAL NOT NULL, w REAL NOT NULL, h REAL NOT NULL,
             PRIMARY KEY (session_id, place, face_id)
         );
         CREATE TABLE IF NOT EXISTS review__guests (
             session_id INTEGER NOT NULL,
             number INTEGER NOT NULL,
             name TEXT NOT NULL,
             joined_at INTEGER NOT NULL,
             removed_at INTEGER,
             PRIMARY KEY (session_id, number)
         );
         CREATE TABLE IF NOT EXISTS review__picks (
             session_id INTEGER NOT NULL, guest INTEGER NOT NULL, place INTEGER NOT NULL,
             at INTEGER NOT NULL,
             PRIMARY KEY (session_id, guest, place)
         );
         CREATE TABLE IF NOT EXISTS review__stars (
             session_id INTEGER NOT NULL, guest INTEGER NOT NULL, place INTEGER NOT NULL,
             stars INTEGER NOT NULL, at INTEGER NOT NULL,
             PRIMARY KEY (session_id, guest, place)
         );
         CREATE TABLE IF NOT EXISTS review__tags (
             session_id INTEGER NOT NULL, guest INTEGER NOT NULL, place INTEGER NOT NULL,
             label TEXT NOT NULL, text TEXT NOT NULL, at INTEGER NOT NULL,
             PRIMARY KEY (session_id, guest, place, label)
         );
         CREATE TABLE IF NOT EXISTS review__names (
             session_id INTEGER NOT NULL, guest INTEGER NOT NULL, place INTEGER NOT NULL,
             face_id INTEGER NOT NULL, name TEXT NOT NULL, at INTEGER NOT NULL,
             PRIMARY KEY (session_id, guest, place, face_id)
         );
         CREATE TABLE IF NOT EXISTS review__decisions (
             session_id INTEGER NOT NULL, kind TEXT NOT NULL, place INTEGER NOT NULL,
             key TEXT NOT NULL, accepted INTEGER NOT NULL, at INTEGER NOT NULL,
             PRIMARY KEY (session_id, kind, place, key)
         );",
    )
}

/// A face as it was when the review started: the catalog's own box, by which a name is
/// later given to this face and no other.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FaceAt {
    pub face: i64,
    pub rect: [f64; 4],
}

/// Open a session: its row, its photos in order, their faces. Any session still marked open
/// is one the app did not see end (it was closed, or crashed): it is ended first.
pub fn open_session(conn: &Connection, title: &str, allowed: Allowed, photos: &[(String, Vec<FaceAt>)], now: i64) -> rusqlite::Result<i64> {
    let tx = conn.unchecked_transaction()?;
    tx.execute("UPDATE review__sessions SET ended_at = ?1, ended_why = 'Another review was started, or the app was closed.' WHERE ended_at IS NULL", [now])?;
    tx.execute("INSERT INTO review__sessions(title, allowed, started_at) VALUES(?1, ?2, ?3)", params![title, allowed.to_text(), now])?;
    let session = tx.last_insert_rowid();
    for (place, (uuid, faces)) in photos.iter().enumerate() {
        tx.execute("INSERT INTO review__photos(session_id, place, photo_uuid) VALUES(?1, ?2, ?3)", params![session, place as i64, uuid])?;
        for f in faces {
            tx.execute(
                "INSERT OR IGNORE INTO review__faces(session_id, place, face_id, x, y, w, h) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![session, place as i64, f.face, f.rect[0], f.rect[1], f.rect[2], f.rect[3]],
            )?;
        }
    }
    tx.commit()?;
    Ok(session)
}

/// Mark a session ended, once: a later call changes nothing.
pub fn end_session(conn: &Connection, session: i64, why: &str, now: i64) -> rusqlite::Result<()> {
    conn.execute("UPDATE review__sessions SET ended_at = ?2, ended_why = ?3 WHERE id = ?1 AND ended_at IS NULL", params![session, now, why])?;
    Ok(())
}

/// Write one change of an open session. A change for a session that has ended is not
/// written: nothing is added to a review after its end.
pub fn record(conn: &Connection, session: i64, change: &Change) -> rusqlite::Result<()> {
    let open: bool = conn.query_row("SELECT COUNT(*) FROM review__sessions WHERE id = ?1 AND ended_at IS NULL", [session], |r| r.get::<_, i64>(0))? == 1;
    if !open {
        return Ok(());
    }
    match change {
        Change::Joined { guest, name, at } => {
            conn.execute("INSERT OR IGNORE INTO review__guests(session_id, number, name, joined_at) VALUES(?1, ?2, ?3, ?4)", params![session, guest, name, at])?;
        }
        Change::Removed { guest } => {
            let tx = conn.unchecked_transaction()?;
            tx.execute("UPDATE review__guests SET removed_at = strftime('%s','now') WHERE session_id = ?1 AND number = ?2", params![session, guest])?;
            for table in ["review__picks", "review__stars", "review__tags", "review__names"] {
                // The table's name is one of the four above, never anything read.
                tx.execute(&format!("DELETE FROM {table} WHERE session_id = ?1 AND guest = ?2"), params![session, guest])?;
            }
            tx.commit()?;
        }
        Change::Pick { guest, photo, on: true, at } => {
            conn.execute("INSERT OR IGNORE INTO review__picks(session_id, guest, place, at) VALUES(?1, ?2, ?3, ?4)", params![session, guest, *photo as i64, at])?;
        }
        Change::Pick { guest, photo, on: false, .. } => {
            conn.execute("DELETE FROM review__picks WHERE session_id = ?1 AND guest = ?2 AND place = ?3", params![session, guest, *photo as i64])?;
        }
        Change::Stars { guest, photo, stars: 0, .. } => {
            conn.execute("DELETE FROM review__stars WHERE session_id = ?1 AND guest = ?2 AND place = ?3", params![session, guest, *photo as i64])?;
        }
        Change::Stars { guest, photo, stars, at } => {
            conn.execute("INSERT OR REPLACE INTO review__stars(session_id, guest, place, stars, at) VALUES(?1, ?2, ?3, ?4, ?5)", params![session, guest, *photo as i64, stars, at])?;
        }
        Change::Tag { guest, photo, text, on: true, at } => {
            conn.execute(
                "INSERT OR IGNORE INTO review__tags(session_id, guest, place, label, text, at) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![session, guest, *photo as i64, text.to_lowercase(), text, at],
            )?;
        }
        Change::Tag { guest, photo, text, on: false, .. } => {
            conn.execute("DELETE FROM review__tags WHERE session_id = ?1 AND guest = ?2 AND place = ?3 AND label = ?4", params![session, guest, *photo as i64, text.to_lowercase()])?;
        }
        Change::Name { guest, photo, face, name: Some(name), at } => {
            conn.execute(
                "INSERT OR REPLACE INTO review__names(session_id, guest, place, face_id, name, at) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![session, guest, *photo as i64, face, name, at],
            )?;
        }
        Change::Name { guest, photo, face, name: None, .. } => {
            conn.execute("DELETE FROM review__names WHERE session_id = ?1 AND guest = ?2 AND place = ?3 AND face_id = ?4", params![session, guest, *photo as i64, face])?;
        }
    }
    Ok(())
}

/// A session's row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    pub id: i64,
    pub title: String,
    pub allowed: Allowed,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub ended_why: Option<String>,
    /// Guests who joined and were not removed.
    pub guests: usize,
    pub photos: usize,
}

/// Every session, the newest first.
pub fn sessions(conn: &Connection) -> rusqlite::Result<Vec<SessionRow>> {
    let mut stmt = conn.prepare(
        "SELECT s.id, s.title, s.allowed, s.started_at, s.ended_at, s.ended_why,
                (SELECT COUNT(*) FROM review__guests g WHERE g.session_id = s.id AND g.removed_at IS NULL),
                (SELECT COUNT(*) FROM review__photos p WHERE p.session_id = s.id)
           FROM review__sessions s ORDER BY s.id DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(SessionRow {
            id: r.get(0)?,
            title: r.get(1)?,
            allowed: Allowed::from_text(&r.get::<_, String>(2)?),
            started_at: r.get(3)?,
            ended_at: r.get(4)?,
            ended_why: r.get(5)?,
            guests: r.get::<_, i64>(6)? as usize,
            photos: r.get::<_, i64>(7)? as usize,
        })
    })?;
    rows.collect()
}

pub fn session(conn: &Connection, id: i64) -> rusqlite::Result<Option<SessionRow>> {
    Ok(sessions(conn)?.into_iter().find(|s| s.id == id))
}

/// A session's photos by place: each one's UUID.
pub fn photos(conn: &Connection, session: i64) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT photo_uuid FROM review__photos WHERE session_id = ?1 ORDER BY place")?;
    let rows = stmt.query_map([session], |r| r.get(0))?;
    rows.collect()
}

/// The faces a session's photo had when it started.
pub fn faces(conn: &Connection, session: i64, place: usize) -> rusqlite::Result<Vec<FaceAt>> {
    let mut stmt = conn.prepare("SELECT face_id, x, y, w, h FROM review__faces WHERE session_id = ?1 AND place = ?2 ORDER BY face_id")?;
    let rows = stmt.query_map(params![session, place as i64], |r| Ok(FaceAt { face: r.get(0)?, rect: [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?] }))?;
    rows.collect()
}

/// A session's guests who were not removed: number and name.
pub fn guests(conn: &Connection, session: i64) -> rusqlite::Result<Vec<(u32, String)>> {
    let mut stmt = conn.prepare("SELECT number, name FROM review__guests WHERE session_id = ?1 AND removed_at IS NULL ORDER BY number")?;
    let rows = stmt.query_map([session], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

/// Of a guest who was not removed. A removal deletes what the guest entered, in one
/// transaction; this keeps the rule where the record is read as well, whatever was written
/// after it.
const PRESENT: &str = "guest IN (SELECT number FROM review__guests g WHERE g.session_id = ?1 AND g.removed_at IS NULL)";

/// What guests entered in a session, with `photos` as they are now (one per place).
pub fn entered(conn: &Connection, session: i64, photos: Vec<RecordPhoto>) -> rusqlite::Result<Record> {
    let place = |r: &rusqlite::Row, i: usize| r.get::<_, i64>(i).map(|p| p.max(0) as usize);
    let mut record = Record { photos, ..Default::default() };
    let mut stmt = conn.prepare(&format!("SELECT guest, place FROM review__picks WHERE session_id = ?1 AND {PRESENT} ORDER BY guest, place"))?;
    record.picks = stmt.query_map([session], |r| Ok((r.get(0)?, place(r, 1)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut stmt = conn.prepare(&format!("SELECT guest, place, stars FROM review__stars WHERE session_id = ?1 AND {PRESENT} ORDER BY guest, place"))?;
    record.stars = stmt.query_map([session], |r| Ok((r.get(0)?, place(r, 1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut stmt = conn.prepare(&format!("SELECT guest, place, text FROM review__tags WHERE session_id = ?1 AND {PRESENT} ORDER BY guest, place, label"))?;
    record.tags = stmt.query_map([session], |r| Ok((r.get(0)?, place(r, 1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut stmt = conn.prepare(&format!("SELECT guest, place, face_id, name FROM review__names WHERE session_id = ?1 AND {PRESENT} ORDER BY guest, place, face_id"))?;
    record.names = stmt.query_map([session], |r| Ok((r.get(0)?, place(r, 1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?;
    Ok(record)
}

/// What kind of thing was decided. `place` is the photo's; for an album it is 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Tag,
    Name,
    Rating,
    Album,
}

impl Kind {
    fn word(self) -> &'static str {
        match self {
            Kind::Tag => "tag",
            Kind::Name => "name",
            Kind::Rating => "rating",
            Kind::Album => "album",
        }
    }
}

/// The key of a tag's decision: the label without case.
pub fn tag_key(text: &str) -> String {
    text.to_lowercase()
}

/// The key of a name's decision: the face, then the name without case.
pub fn name_key(face: i64, name: &str) -> String {
    format!("{face}:{}", name.to_lowercase())
}

/// Record that the owner accepted or dropped something.
pub fn decide(conn: &Connection, session: i64, kind: Kind, place: usize, key: &str, accepted: bool, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO review__decisions(session_id, kind, place, key, accepted, at) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![session, kind.word(), place as i64, key, accepted, now],
    )?;
    Ok(())
}

/// Whether something was decided already, and how.
pub fn decided(conn: &Connection, session: i64, kind: Kind, place: usize, key: &str) -> rusqlite::Result<Option<bool>> {
    conn.query_row(
        "SELECT accepted FROM review__decisions WHERE session_id = ?1 AND kind = ?2 AND place = ?3 AND key = ?4",
        params![session, kind.word(), place as i64, key],
        |r| r.get(0),
    )
    .optional()
}

/// Everything decided in a session: kind, place and key, as [`decide`] wrote them.
pub fn decisions(conn: &Connection, session: i64) -> rusqlite::Result<std::collections::HashSet<(String, usize, String)>> {
    let mut stmt = conn.prepare("SELECT kind, place, key FROM review__decisions WHERE session_id = ?1")?;
    let rows = stmt.query_map([session], |r| Ok((r.get(0)?, r.get::<_, i64>(1)?.max(0) as usize, r.get(2)?)))?;
    rows.collect()
}

impl Kind {
    /// The key [`decisions`] has for a decision of this kind.
    pub fn key(self, place: usize, key: &str) -> (String, usize, String) {
        (self.word().to_string(), place, key.to_string())
    }
}

/// Delete a session and everything entered in it.
pub fn discard(conn: &Connection, session: i64) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    for table in ["review__photos", "review__faces", "review__guests", "review__picks", "review__stars", "review__tags", "review__names", "review__decisions"] {
        // The table's name is one of the eight above, never anything read.
        tx.execute(&format!("DELETE FROM {table} WHERE session_id = ?1"), [session])?;
    }
    tx.execute("DELETE FROM review__sessions WHERE id = ?1", [session])?;
    tx.commit()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        ensure_schema(&conn).unwrap();
        ensure_schema(&conn).unwrap();
        conn
    }

    fn open(conn: &Connection) -> i64 {
        let photos = vec![("uuid-a".to_string(), vec![]), ("uuid-b".to_string(), vec![FaceAt { face: 7, rect: [0.1, 0.2, 0.3, 0.4] }])];
        open_session(conn, "Christmas", Allowed::ALL, &photos, 1000).unwrap()
    }

    #[test]
    fn every_change_is_kept_with_who_made_it_and_undone_by_its_opposite() {
        let conn = db();
        let s = open(&conn);
        let changes = [
            Change::Joined { guest: 1, name: "Anna".into(), at: 1 },
            Change::Joined { guest: 2, name: "Tom".into(), at: 2 },
            Change::Pick { guest: 1, photo: 0, on: true, at: 3 },
            Change::Pick { guest: 2, photo: 0, on: true, at: 3 },
            Change::Pick { guest: 2, photo: 1, on: true, at: 3 },
            Change::Pick { guest: 2, photo: 1, on: false, at: 4 },
            Change::Stars { guest: 1, photo: 1, stars: 2, at: 5 },
            Change::Stars { guest: 1, photo: 1, stars: 4, at: 6 },
            Change::Stars { guest: 2, photo: 1, stars: 3, at: 6 },
            Change::Stars { guest: 2, photo: 1, stars: 0, at: 7 },
            Change::Tag { guest: 1, photo: 0, text: "Lametta".into(), on: true, at: 8 },
            Change::Tag { guest: 2, photo: 0, text: "Snow".into(), on: true, at: 8 },
            Change::Tag { guest: 2, photo: 0, text: "Snow".into(), on: false, at: 9 },
            Change::Name { guest: 1, photo: 1, face: 7, name: Some("Jonas".into()), at: 10 },
            Change::Name { guest: 2, photo: 1, face: 7, name: Some("Lea".into()), at: 10 },
            Change::Name { guest: 2, photo: 1, face: 7, name: None, at: 11 },
        ];
        for change in &changes {
            record(&conn, s, change).unwrap();
        }
        let got = entered(&conn, s, vec![RecordPhoto::default(); 2]).unwrap();
        assert_eq!(got.picks, [(1, 0), (2, 0)]);
        assert_eq!(got.stars, [(1, 1, 4)]);
        assert_eq!(got.tags, [(1, 0, "Lametta".to_string())]);
        assert_eq!(got.names, [(1, 1, 7, "Jonas".to_string())]);
        assert_eq!(guests(&conn, s).unwrap(), [(1, "Anna".to_string()), (2, "Tom".to_string())]);
        assert_eq!(photos(&conn, s).unwrap(), ["uuid-a", "uuid-b"]);
        assert_eq!(faces(&conn, s, 1).unwrap(), [FaceAt { face: 7, rect: [0.1, 0.2, 0.3, 0.4] }]);
    }

    /// Whatever order the record was written in, what a removed guest entered is not read.
    #[test]
    fn what_a_removed_guest_entered_is_never_read() {
        let conn = db();
        let s = open(&conn);
        for change in [
            Change::Joined { guest: 1, name: "Anna".into(), at: 1 },
            Change::Joined { guest: 2, name: "Tom".into(), at: 1 },
            Change::Pick { guest: 1, photo: 0, on: true, at: 2 },
            Change::Removed { guest: 2 },
            // These were accepted before the removal and written after it.
            Change::Pick { guest: 2, photo: 0, on: true, at: 2 },
            Change::Stars { guest: 2, photo: 0, stars: 5, at: 2 },
            Change::Tag { guest: 2, photo: 0, text: "Rude".into(), on: true, at: 2 },
            Change::Name { guest: 2, photo: 1, face: 7, name: Some("Nobody".into()), at: 2 },
        ] {
            record(&conn, s, &change).unwrap();
        }
        let got = entered(&conn, s, vec![RecordPhoto::default(); 2]).unwrap();
        assert_eq!((got.picks, got.stars, got.tags, got.names), (vec![(1, 0)], vec![], vec![], vec![]));
    }

    #[test]
    fn a_removed_guest_leaves_a_name_and_nothing_else() {
        let conn = db();
        let s = open(&conn);
        for change in [
            Change::Joined { guest: 1, name: "Anna".into(), at: 1 },
            Change::Joined { guest: 2, name: "Uninvited".into(), at: 2 },
            Change::Pick { guest: 2, photo: 0, on: true, at: 3 },
            Change::Stars { guest: 2, photo: 0, stars: 1, at: 3 },
            Change::Tag { guest: 2, photo: 0, text: "rude".into(), on: true, at: 3 },
            Change::Name { guest: 2, photo: 1, face: 7, name: Some("rude".into()), at: 3 },
            Change::Pick { guest: 1, photo: 0, on: true, at: 3 },
            Change::Removed { guest: 2 },
        ] {
            record(&conn, s, &change).unwrap();
        }
        let got = entered(&conn, s, vec![RecordPhoto::default(); 2]).unwrap();
        assert_eq!((got.picks, got.stars.len(), got.tags.len(), got.names.len()), (vec![(1, 0)], 0, 0, 0));
        assert_eq!(guests(&conn, s).unwrap(), [(1, "Anna".to_string())]);
        assert_eq!(session(&conn, s).unwrap().unwrap().guests, 1);
        let kept: i64 = conn.query_row("SELECT COUNT(*) FROM review__guests WHERE session_id = ?1 AND removed_at IS NOT NULL", [s], |r| r.get(0)).unwrap();
        assert_eq!(kept, 1, "that they were there stays on record");
    }

    #[test]
    fn nothing_is_added_to_a_session_after_its_end() {
        let conn = db();
        let s = open(&conn);
        record(&conn, s, &Change::Joined { guest: 1, name: "Anna".into(), at: 1 }).unwrap();
        end_session(&conn, s, "You ended it.", 2000).unwrap();
        end_session(&conn, s, "again", 3000).unwrap();
        record(&conn, s, &Change::Pick { guest: 1, photo: 0, on: true, at: 2001 }).unwrap();
        record(&conn, s, &Change::Joined { guest: 2, name: "Late".into(), at: 2001 }).unwrap();
        let row = session(&conn, s).unwrap().unwrap();
        assert_eq!((row.ended_at, row.ended_why.as_deref(), row.guests), (Some(2000), Some("You ended it."), 1));
        assert_eq!(entered(&conn, s, vec![]).unwrap().picks, []);
        // Nor to one that never was.
        record(&conn, 999, &Change::Pick { guest: 1, photo: 0, on: true, at: 1 }).unwrap();
        assert_eq!(entered(&conn, 999, vec![]).unwrap().picks, []);
    }

    #[test]
    fn opening_a_session_ends_one_the_app_never_saw_end() {
        let conn = db();
        let first = open(&conn);
        let second = open(&conn);
        assert_ne!(first, second);
        let rows = sessions(&conn).unwrap();
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), [second, first], "the newest first");
        assert_eq!(rows[1].ended_why.as_deref(), Some("Another review was started, or the app was closed."));
        assert_eq!(rows[0].ended_at, None);
        assert_eq!((rows[0].photos, rows[0].allowed), (2, Allowed::ALL));
    }

    #[test]
    fn a_decision_is_kept_once_and_a_discarded_session_is_gone_for_good() {
        let conn = db();
        let s = open(&conn);
        assert_eq!(decided(&conn, s, Kind::Tag, 0, &tag_key("Lametta")).unwrap(), None);
        decide(&conn, s, Kind::Tag, 0, &tag_key("Lametta"), true, 5).unwrap();
        decide(&conn, s, Kind::Name, 1, &name_key(7, "Jonas"), false, 5).unwrap();
        assert_eq!(decided(&conn, s, Kind::Tag, 0, "lametta").unwrap(), Some(true));
        assert_eq!(decided(&conn, s, Kind::Tag, 1, "lametta").unwrap(), None, "another photo's is its own");
        assert_eq!(decided(&conn, s, Kind::Name, 1, "7:jonas").unwrap(), Some(false));
        record(&conn, s, &Change::Joined { guest: 1, name: "Anna".into(), at: 1 }).unwrap();
        discard(&conn, s).unwrap();
        assert_eq!(sessions(&conn).unwrap(), []);
        assert_eq!(decided(&conn, s, Kind::Tag, 0, "lametta").unwrap(), None);
        assert_eq!(guests(&conn, s).unwrap(), []);
        assert!(open(&conn) > s, "its id is not given to the next");
    }

    #[test]
    fn hostile_text_is_data() {
        let conn = db();
        let s = open(&conn);
        let nasty = "'); DROP TABLE review__sessions;--";
        record(&conn, s, &Change::Joined { guest: 1, name: nasty.into(), at: 1 }).unwrap();
        record(&conn, s, &Change::Tag { guest: 1, photo: 0, text: nasty.into(), on: true, at: 1 }).unwrap();
        assert_eq!(guests(&conn, s).unwrap(), [(1, nasty.to_string())]);
        assert_eq!(entered(&conn, s, vec![RecordPhoto::default()]).unwrap().tags, [(1, 0, nasty.to_string())]);
        assert_eq!(sessions(&conn).unwrap().len(), 1);
    }
}

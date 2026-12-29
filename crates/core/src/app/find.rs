//! Find by pointing: loads what a search needs from the open catalog
//! (docs/find-by-pointing.md). The search itself is [`crate::find`].
//!
//! **Read only.** The catalog is opened a second time for the load, so a long one never holds
//! the catalog lock. That connection can write no data (`query_only`) and is closed when the
//! load ends: a connection that outlives the catalog's own keeps SQLite from folding the
//! `-wal` file into the catalog on a switch, and a copy of the file would lack the latest
//! changes. It is opened read-write all the same, so that it folds the file in itself when the
//! catalog is closed during the load.
//!
//! **One catalog.** Everything a search holds is keyed by photo ids of the catalog it was read
//! from; [`Library::catalog`] says which. A caller opens a found photo through
//! `with_catalog_as` with it, and drops the library on a catalog switch. SQLite gives the id of
//! a removed photo out again, so whatever leaves the search is checked against the photo's uuid.
//!
//! **Blocking.** [`load`] and [`Library::is_current`] read the disk, a round is some tens of
//! milliseconds of arithmetic on every core: call all of it on a worker.

use super::{with_catalog_as, with_catalog_identified, AppState, CatalogIdentity};
use crate::catalog::{Catalog, Photo};
use crate::find::facts::{Day, Detail, Details, TagName};
use crate::find::rounds::Pool;
use crate::find::search::Tuning;
use crate::find::vectors::Vectors;
use crate::plugins::smarttags::store::blob_to_embedding;
use rusqlite::{Connection, OpenFlags, OptionalExtension as _};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(test)]
mod tests;

/// Why [`load`] stopped when `stop` was set.
pub const STOPPED: &str = "Loading was stopped";

/// How many vectors the middle of the library is taken from.
const SAMPLE: i64 = 4096;
/// Photos read between two looks at `stop` and two reports of progress.
const STEP: usize = 2000;

/// The photos of one catalog that can be found by pointing.
pub struct Library {
    pub catalog: CatalogIdentity,
    pub pool: Pool,
    /// The photos the Library shows that have no picture vector, and so cannot be found here.
    pub without: usize,
    /// By row; ids alone do not say that a photo is still the same one.
    uuids: Vec<Box<str>>,
    written: Written,
}

/// How much had been written to the catalog: by other connections (`data_version`, as the
/// catalog's own connection sees it) and by its own. Comparable within one opening only.
type Written = (i64, i64);

fn written(catalog: &Catalog) -> crate::catalog::Result<Written> {
    let other = catalog.conn().query_row("PRAGMA data_version", [], |r| r.get(0))?;
    Ok((other, catalog.conn().query_row("SELECT total_changes()", [], |r| r.get(0))?))
}

/// Load every photo the Library's grid shows (not in the trash, not missing, not stacked under
/// another) that has a picture vector. `progress` hears `(done, of)`; setting `stop` ends it
/// with [`STOPPED`]. A catalog where Smart Tagging never ran gives an empty pool, not an error.
pub fn load(state: &AppState, stop: &AtomicBool, progress: &dyn Fn(usize, usize)) -> Result<Library, String> {
    // Counted before the read: what is written in between makes this out of date, never missed.
    let (catalog, (path, written)) = with_catalog_identified(state, |c| Ok((c.db_path().to_path_buf(), written(c)?)))?;
    let conn = open_to_read(&path).map_err(|e| e.to_string())?;
    let (pool, uuids, without) = read(&conn, stop, progress)?;
    Ok(Library { catalog, pool, without, uuids, written })
}

fn open_to_read(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 5000;")?;
    Ok(conn)
}

impl Library {
    /// Whether the open catalog is the one this was read from, with nothing written since.
    pub fn is_current(&self, state: &AppState) -> bool {
        with_catalog_as(state, self.catalog, written).is_ok_and(|w| w == self.written)
    }

    /// The row of photo `id`, when it can be found by pointing.
    pub fn row_of(&self, id: i64) -> Option<usize> {
        self.pool.ids.binary_search(&id).ok()
    }

    /// The catalog's row for the photo at `row`, for opening it. An error when the open catalog
    /// is another one (`CATALOG_CHANGED`), or, to follow "cannot be opened: ", what became of
    /// the photo when the Library no longer shows it.
    pub fn photo(&self, state: &AppState, row: usize) -> Result<Photo, String> {
        let id = self.pool.ids[row];
        with_catalog_as(state, self.catalog, |c| {
            let now: Option<(String, bool, bool)> = c
                .conn()
                .query_row(
                    "SELECT uuid, trashed_at IS NOT NULL, missing <> 0
                       FROM photos -- includes-hidden: says whether it is the trash or a missing file
                      WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            Ok(match now {
                Some((uuid, false, false)) if *uuid == *self.uuids[row] => Ok(c.get_photo(id)?),
                Some((uuid, trashed, _)) if *uuid == *self.uuids[row] => {
                    Err(if trashed { "it is in the trash now" } else { "its file is missing now" })
                }
                _ => Err("it is no longer in the catalog"),
            })
        })?
        .map_err(str::to_string)
    }

    /// The photos the Library shows of the day the photo at `row` was taken, with and without a
    /// picture vector, by time; only itself when its day is not known.
    pub fn same_day(&self, state: &AppState, row: usize) -> Result<Vec<i64>, String> {
        let photo = self.photo(state, row)?;
        let Some(time) = photo.capture_time.filter(|t| Day::parse(t).is_some()) else { return Ok(vec![photo.id]) };
        with_catalog_as(state, self.catalog, |c| {
            let mut stmt = c.conn().prepare(
                "SELECT id FROM photos_visible WHERE stack_parent_id IS NULL AND substr(capture_time, 1, 10) = substr(?1, 1, 10)
                  ORDER BY capture_time, id",
            )?;
            let ids = stmt.query_map([time], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            Ok(ids)
        })
    }

    /// The ids of the photos at `rows` that are still in the Library, and still the same photos.
    pub fn still_here(&self, state: &AppState, rows: &[u32]) -> Result<Vec<i64>, String> {
        let ids: Vec<i64> = rows.iter().map(|&r| self.pool.ids[r as usize]).collect();
        with_catalog_as(state, self.catalog, |c| {
            let mut stmt = c.conn().prepare("SELECT id, uuid FROM photos_visible WHERE id IN (SELECT value FROM json_each(?1))")?;
            let mut found = stmt.query([format!("{ids:?}")])?;
            let mut here = Vec::with_capacity(ids.len());
            while let Some(photo) = found.next()? {
                let id = photo.get(0)?;
                let same = self.row_of(id).is_some_and(|row| photo.get_ref(1).is_ok_and(|u| u.as_str() == Ok(&*self.uuids[row])));
                here.extend(same.then_some(id));
            }
            Ok(here)
        })
    }
}

fn read(conn: &Connection, stop: &AtomicBool, progress: &dyn Fn(usize, usize)) -> Result<(Pool, Vec<Box<str>>, usize), String> {
    let sql = |e: rusqlite::Error| e.to_string();
    // One snapshot for all of it: an import running meanwhile is in all of it or in none.
    let conn = conn.unchecked_transaction().map_err(sql)?;
    let total: i64 =
        conn.query_row("SELECT COUNT(*) FROM photos_visible WHERE stack_parent_id IS NULL", [], |r| r.get(0)).map_err(sql)?;
    let total = total as usize;
    let mut pool = Pool { ids: vec![], vectors: Vectors::new(vec![0.0], 0), details: Details::default(), tuning: Tuning::default() };
    progress(0, total);
    if !has_table(&conn, "smarttags__embeddings").map_err(sql)? {
        return Ok((pool, vec![], total));
    }
    let Some(mean) = middle(&conn).map_err(sql)? else { return Ok((pool, vec![], total)) };
    pool.vectors = Vectors::new(mean, total);

    let mut names = Names::default();
    let mut uuids: Vec<Box<str>> = Vec::with_capacity(total);
    let mut done = 0;
    let mut stmt = conn
        .prepare(
            "SELECT p.id, e.vector, p.capture_time, p.gps_latitude, p.gps_longitude, p.iptc_city, p.camera_model, p.uuid
               FROM photos_visible p LEFT JOIN smarttags__embeddings e ON e.photo_id = p.id
              WHERE p.stack_parent_id IS NULL ORDER BY p.id",
        )
        .map_err(sql)?;
    let mut rows = stmt.query([]).map_err(sql)?;
    while let Some(row) = rows.next().map_err(sql)? {
        done += 1;
        if done % STEP == 0 {
            if stop.load(Ordering::Relaxed) {
                return Err(STOPPED.into());
            }
            progress(done, total);
        }
        let vector = row.get_ref(1).map_err(sql)?.as_blob_or_null().map_err(|e| e.to_string())?;
        // A vector of another length is one of another model: not comparable, so none.
        let Some(vector) = vector.and_then(|b| blob_to_embedding(b).ok()) else { continue };
        if !pool.vectors.push(&vector) {
            continue;
        }
        pool.ids.push(row.get(0).map_err(sql)?);
        uuids.push(row.get(7).map_err(sql)?);
        let text = |i: usize| row.get::<_, Option<String>>(i).map(|t| t.unwrap_or_default().trim().to_string());
        let spot: (Option<f64>, Option<f64>) = (row.get(3).map_err(sql)?, row.get(4).map_err(sql)?);
        pool.details.photos.push(Detail {
            taken: Day::parse(&text(2).map_err(sql)?),
            spot: spot.0.zip(spot.1).map(|(a, b)| (a as f32, b as f32)),
            town: names.towns.place(text(5).map_err(sql)?),
            camera: names.cameras.place(text(6).map_err(sql)?),
            tags: Vec::new(),
        });
    }
    drop(rows);
    drop(stmt);
    pool.details.towns = names.towns.list;
    pool.details.cameras = names.cameras.list;
    if stop.load(Ordering::Relaxed) {
        return Err(STOPPED.into());
    }
    read_tags(&conn, &mut pool).map_err(sql)?;
    progress(total, total);
    let without = total - pool.ids.len();
    Ok((pool, uuids, without))
}

/// Distinct texts, by the order they were met.
#[derive(Default)]
struct Texts {
    list: Vec<String>,
    places: HashMap<String, u32>,
}

impl Texts {
    fn place(&mut self, text: String) -> Option<u32> {
        if text.is_empty() {
            return None;
        }
        if let Some(&at) = self.places.get(&text) {
            return Some(at);
        }
        let at = self.list.len() as u32;
        self.places.insert(text.clone(), at);
        self.list.push(text);
        Some(at)
    }
}

#[derive(Default)]
struct Names {
    towns: Texts,
    cameras: Texts,
}

fn has_table(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)", [name], |r| r.get(0))
}

/// The mean of up to [`SAMPLE`] vectors spread over the library, of the length most of them
/// have; `None` when there is none.
fn middle(conn: &Connection) -> rusqlite::Result<Option<Vec<f32>>> {
    let (first, last): (Option<i64>, Option<i64>) =
        conn.query_row("SELECT (SELECT MIN(photo_id) FROM smarttags__embeddings), (SELECT MAX(photo_id) FROM smarttags__embeddings)", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    let Some((first, last)) = first.zip(last) else { return Ok(None) };
    let step = ((last - first) / SAMPLE).max(1);
    let mut sample: Vec<Vec<f32>> = Vec::new();
    let mut stmt = conn.prepare("SELECT photo_id, vector FROM smarttags__embeddings WHERE photo_id >= ?1 ORDER BY photo_id LIMIT 1")?;
    let mut at = first;
    while at <= last {
        let (id, blob): (i64, Vec<u8>) = match stmt.query_row([at], |r| Ok((r.get(0)?, r.get(1)?))) {
            Err(rusqlite::Error::QueryReturnedNoRows) => break,
            found => found?,
        };
        sample.extend(blob_to_embedding(&blob).ok().filter(|v| !v.is_empty()));
        at = (at + step).max(id + 1);
    }
    let mut lengths: HashMap<usize, usize> = HashMap::new();
    sample.iter().for_each(|v| *lengths.entry(v.len()).or_default() += 1);
    let length = lengths.into_iter().max_by_key(|&(length, n)| (n, length)).map(|l| l.0);
    Ok(length.map(|length| Vectors::mean_of(length, sample.into_iter())))
}

/// The tags of every photo, with the tags above them, automatic ones left out.
fn read_tags(conn: &Connection, pool: &mut Pool) -> rusqlite::Result<()> {
    let people: std::collections::HashSet<i64> = if has_table(conn, "faces__faces")? {
        let mut stmt = conn.prepare("SELECT DISTINCT person_tag_id FROM faces__faces WHERE person_tag_id IS NOT NULL AND state = 'confirmed'")?;
        let ids = stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        ids
    } else {
        Default::default()
    };
    let mut place: HashMap<i64, u32> = HashMap::new();
    let mut parents: Vec<Option<i64>> = Vec::new();
    let mut stmt = conn.prepare("SELECT id, name, parent_id FROM tags WHERE auto_rule IS NULL ORDER BY id")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        place.insert(id, pool.details.tags.len() as u32);
        pool.details.tags.push(TagName { id, name: row.get(1)?, person: people.contains(&id) });
        parents.push(row.get(2)?);
    }
    let above: Vec<Option<u32>> = parents.iter().map(|p| p.and_then(|p| place.get(&p).copied())).collect();
    let mut stmt = conn.prepare("SELECT photo_id, tag_id FROM photo_tags")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let Ok(at) = pool.ids.binary_search(&row.get::<_, i64>(0)?) else { continue };
        let tags = &mut pool.details.photos[at].tags;
        let mut next = place.get(&row.get::<_, i64>(1)?).copied();
        // Up to the root; a tag that is there already has its own way up in the list, which
        // also ends a loop in a damaged tree.
        while let Some(tag) = next.filter(|t| !tags.contains(t)) {
            tags.push(tag);
            next = above[tag as usize];
        }
    }
    Ok(())
}

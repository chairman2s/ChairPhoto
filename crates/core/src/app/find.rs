//! Find by pointing: loads what a search needs from the open catalog
//! (docs/find-by-pointing.md). The search itself is [`crate::find`].
//!
//! **Read only.** The catalog is opened a second time for reading alone, so a long first load
//! never holds the catalog lock and nothing here can write.
//!
//! **One catalog.** Everything a search holds is keyed by photo ids of the catalog it was read
//! from; [`Library::catalog`] says which. A caller opens a found photo through
//! `with_catalog_as` with it, and drops the library on a catalog switch.
//!
//! **Blocking.** [`load`] and [`Library::is_current`] read the disk, a round is some tens of
//! milliseconds of arithmetic on every core: call all of it on a worker.

use super::{with_catalog_identified, AppState, CatalogIdentity};
use crate::catalog::Photo;
use crate::find::facts::{Day, Detail, Details, TagName};
use crate::find::rounds::Pool;
use crate::find::search::Tuning;
use crate::find::vectors::Vectors;
use crate::plugins::smarttags::store::blob_to_embedding;
use rusqlite::{Connection, OpenFlags};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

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
    /// The connection it was read through, and what `data_version` said then.
    read: Mutex<(Connection, i64)>,
}

/// Load every photo the Library's grid shows (not in the trash, not missing, not stacked under
/// another) that has a picture vector. `progress` hears `(done, of)`; setting `stop` ends it
/// with [`STOPPED`]. A catalog where Smart Tagging never ran gives an empty pool, not an error.
pub fn load(state: &AppState, stop: &AtomicBool, progress: &dyn Fn(usize, usize)) -> Result<Library, String> {
    let (catalog, path) = with_catalog_identified(state, |c| Ok(c.db_path().to_path_buf()))?;
    let conn = open_to_read(&path).map_err(|e| e.to_string())?;
    let version = data_version(&conn).map_err(|e| e.to_string())?;
    let (pool, without) = read(&conn, stop, progress)?;
    Ok(Library { catalog, pool, without, read: Mutex::new((conn, version)) })
}

fn open_to_read(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
    Ok(conn)
}

fn data_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA data_version", [], |r| r.get(0))
}

impl Library {
    /// Whether nothing was written to the catalog file since this was read.
    pub fn is_current(&self) -> bool {
        let read = self.read.lock().unwrap_or_else(|e| e.into_inner());
        data_version(&read.0).is_ok_and(|v| v == read.1)
    }

    /// The row of photo `id`, when it can be found by pointing.
    pub fn row_of(&self, id: i64) -> Option<usize> {
        self.pool.ids.binary_search(&id).ok()
    }

    /// The catalog's row for the photo at `row`, for opening it; an error when the open
    /// catalog is another one or the photo has left the Library since.
    pub fn photo(&self, state: &AppState, row: usize) -> Result<Photo, String> {
        super::with_catalog_as(state, self.catalog, |c| c.get_photo(self.pool.ids[row]))
    }
}

fn read(conn: &Connection, stop: &AtomicBool, progress: &dyn Fn(usize, usize)) -> Result<(Pool, usize), String> {
    let sql = |e: rusqlite::Error| e.to_string();
    // One snapshot for all of it: an import running meanwhile is in all of it or in none.
    let conn = conn.unchecked_transaction().map_err(sql)?;
    let total: i64 =
        conn.query_row("SELECT COUNT(*) FROM photos_visible WHERE stack_parent_id IS NULL", [], |r| r.get(0)).map_err(sql)?;
    let total = total as usize;
    let mut pool = Pool { ids: vec![], vectors: Vectors::new(vec![0.0], 0), details: Details::default(), tuning: Tuning::default() };
    progress(0, total);
    if !has_table(&conn, "smarttags__embeddings").map_err(sql)? {
        return Ok((pool, total));
    }
    let Some(mean) = middle(&conn).map_err(sql)? else { return Ok((pool, total)) };
    pool.vectors = Vectors::new(mean, total);

    let mut names = Names::default();
    let mut done = 0;
    let mut stmt = conn
        .prepare(
            "SELECT p.id, e.vector, p.capture_time, p.gps_latitude, p.gps_longitude, p.iptc_city, p.camera_model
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
    Ok((pool, without))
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

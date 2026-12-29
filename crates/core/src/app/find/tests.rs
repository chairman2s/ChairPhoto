use super::*;
use crate::app::{with_catalog, CATALOG_CHANGED};
use crate::catalog::Catalog;
use crate::find::facts::{Condition, Fact};
use crate::find::rounds::{Answer, Start, Terms};
use crate::find::search::{Chance, SHOWN};
use crate::plugins::smarttags::store::{embedding_to_blob, ensure_schema, upsert_embedding};
use crate::test_support::TestTmpDir;
use rusqlite::params;
use std::cell::RefCell;

fn open(dir: &TestTmpDir, name: &str) -> AppState {
    let root = dir.join(format!("{name}-photos"));
    std::fs::create_dir_all(&root).unwrap();
    let state = AppState::default();
    *state.catalog.lock().unwrap() = Some(Catalog::open(&dir.join(format!("{name}.chairphoto")), &root).unwrap());
    state
}

/// Photos 1 to `n`, with no vectors.
fn add_photos(state: &AppState, n: i64) {
    with_catalog(state, |c| {
        for id in 1..=n {
            c.conn().execute(
                "INSERT INTO photos (id, uuid, path, mtime_ns, size, extension, created_at, updated_at) VALUES (?1, ?2, ?3, 0, 0, 'jpg', 0, 0)",
                params![id, format!("00000000-0000-4000-8000-{id:012}"), format!("p{id}.jpg")],
            )?;
        }
        Ok(())
    })
    .unwrap();
}

fn sql(state: &AppState, text: &str) {
    with_catalog(state, |c| Ok(c.conn().execute_batch(text)?)).unwrap();
}

fn give_vector(state: &AppState, id: i64, vector: &[f32]) {
    with_catalog(state, |c| {
        ensure_schema(c.conn())?;
        Ok(upsert_embedding(c.conn(), id, &embedding_to_blob(vector))?)
    })
    .unwrap();
}

fn vector(id: i64) -> Vec<f32> {
    let mut chance = Chance::new(id as u64);
    (0..8).map(|_| chance.unit() as f32 - 0.5).collect()
}

fn terms(conditions: &[Condition], seed: u64) -> Terms {
    Terms { conditions: conditions.to_vec(), tiles: SHOWN, seed }
}

fn load_all(state: &AppState) -> Library {
    load(state, &AtomicBool::new(false), &|_, _| {}).unwrap()
}

#[test]
fn it_loads_what_the_grid_shows_and_counts_what_has_no_vector() {
    let dir = TestTmpDir::new("find-load");
    let state = open(&dir, "a");
    add_photos(&state, 8);
    for id in 1..=6 {
        give_vector(&state, id, &vector(id));
    }
    // 2 is in the trash, 3 is stacked under 1, 4 is missing; 5's vector is another model's;
    // 7 and 8 were never looked at.
    sql(&state, "UPDATE photos SET trashed_at = 1 WHERE id = 2; UPDATE photos SET stack_parent_id = 1 WHERE id = 3; UPDATE photos SET missing = 1 WHERE id = 4;");
    give_vector(&state, 5, &[1.0, 0.0]);
    let library = load_all(&state);
    assert_eq!(library.pool.ids, [1, 6]);
    assert_eq!(library.pool.vectors.len(), 2);
    assert_eq!(library.pool.details.photos.len(), 2);
    assert_eq!(library.without, 3, "5, 7 and 8");
    assert_eq!((library.row_of(6), library.row_of(5)), (Some(1), None));
}

#[test]
fn a_catalog_smart_tagging_never_saw_loads_empty() {
    let dir = TestTmpDir::new("find-none");
    let state = open(&dir, "a");
    add_photos(&state, 3);
    let library = load_all(&state);
    assert!(library.pool.ids.is_empty());
    assert_eq!(library.without, 3);
    assert!(library.pool.first(Start::Anywhere, &terms(&[], 1)).is_none());
    // The table is there, and empty: the index was started and stopped.
    with_catalog(&state, |c| Ok(ensure_schema(c.conn())?)).unwrap();
    assert_eq!(load_all(&state).without, 3);
}

#[test]
fn it_reads_dates_places_people_and_the_tags_above_a_tag() {
    let dir = TestTmpDir::new("find-details");
    let state = open(&dir, "a");
    add_photos(&state, 2);
    give_vector(&state, 1, &vector(1));
    give_vector(&state, 2, &vector(2));
    let (mila, lake, auto) = with_catalog(&state, |c| {
        Ok((c.create_tag("People/Mila")?, c.create_tag("Places/Lake Constance")?, c.create_tag("Monochrome")?))
    })
    .unwrap();
    sql(
        &state,
        &format!(
            "UPDATE photos SET capture_time = '2019-08-17T20:41:03', gps_latitude = 47.66, gps_longitude = 9.36, iptc_city = 'Hagnau', camera_model = 'ILCE-7M3' WHERE id = 1;
             UPDATE tags SET auto_rule = 'monochrome' WHERE id = {auto};
             INSERT INTO photo_tags (photo_id, tag_id, created_at) VALUES (1, {mila}, 0), (1, {lake}, 0), (1, {auto}, 0);
             CREATE TABLE IF NOT EXISTS faces__faces (photo_id INTEGER, person_tag_id INTEGER, state TEXT);",
        ),
    );
    sql(&state, &format!("INSERT INTO faces__faces (photo_id, person_tag_id, state) VALUES (1, {}, 'confirmed'), (1, {}, 'suggested')", mila, lake));
    let library = load_all(&state);
    let details = &library.pool.details;
    let photo = &details.photos[0];
    assert_eq!(photo.taken, Some(Day { year: 2019, month: 8, day: 17 }));
    assert_eq!(details.words(&Fact::Town(photo.town.unwrap())), "Hagnau");
    assert_eq!(details.words(&Fact::Camera(photo.camera.unwrap())), "ILCE-7M3");
    let mut names: Vec<(&str, bool)> = photo.tags.iter().map(|&t| (details.tags[t as usize].name.as_str(), details.tags[t as usize].person)).collect();
    names.sort_unstable();
    assert_eq!(names, [("Lake Constance", false), ("Mila", true), ("People", false), ("Places", false)], "no automatic tag");
    assert_eq!(details.photos[1], Detail::default(), "nothing is known of the other");
}

#[test]
fn it_reports_progress_and_stops_when_told() {
    let dir = TestTmpDir::new("find-stop");
    let state = open(&dir, "a");
    let n = STEP as i64 + 10;
    with_catalog(&state, |c| {
        ensure_schema(c.conn())?;
        let tx = c.conn().unchecked_transaction()?;
        for id in 1..=n {
            tx.execute(
                "INSERT INTO photos (id, uuid, path, mtime_ns, size, extension, created_at, updated_at) VALUES (?1, ?1, ?1, 0, 0, 'jpg', 0, 0)",
                [id],
            )?;
            upsert_embedding(&tx, id, &embedding_to_blob(&vector(id)))?;
        }
        Ok(tx.commit()?)
    })
    .unwrap();
    let heard = RefCell::new(vec![]);
    load(&state, &AtomicBool::new(false), &|done, of| heard.borrow_mut().push((done, of))).unwrap();
    let n = n as usize;
    assert_eq!(*heard.borrow(), [(0, n), (STEP, n), (n, n)]);
    assert_eq!(load(&state, &AtomicBool::new(true), &|_, _| {}).err().as_deref(), Some(STOPPED));
}

#[test]
fn nothing_it_opens_can_write() {
    let dir = TestTmpDir::new("find-readonly");
    let state = open(&dir, "a");
    add_photos(&state, 2);
    let read = open_to_read(&dir.join("a.chairphoto")).unwrap();
    assert!(read.execute("UPDATE photos SET rating = 5", []).is_err());
}

#[test]
fn it_knows_when_the_catalog_has_moved_on() {
    let dir = TestTmpDir::new("find-stale");
    let state = open(&dir, "a");
    add_photos(&state, 2);
    give_vector(&state, 1, &vector(1));
    let library = load_all(&state);
    assert!(library.is_current(&state));
    give_vector(&state, 2, &vector(2));
    assert!(!library.is_current(&state), "written through the catalog's own connection");
    let library = load_all(&state);
    assert!(library.is_current(&state));
    Connection::open(dir.join("a.chairphoto")).unwrap().execute("UPDATE photos SET rating = 1", []).unwrap();
    assert!(!library.is_current(&state), "written by another one");
    let other = open(&dir, "b");
    assert!(!load_all(&state).is_current(&other), "another catalog");
}

/// Both catalogs have photos 1 to 3: a switch in the middle of a search must not open the
/// other catalog's photo of the same id.
#[test]
fn a_photo_of_another_catalog_is_never_opened() {
    let dir = TestTmpDir::new("find-switch");
    let (state, other) = (open(&dir, "a"), open(&dir, "b"));
    for s in [&state, &other] {
        add_photos(s, 3);
        (1..=3).for_each(|id| give_vector(s, id, &vector(id)));
    }
    let library = load_all(&state);
    assert_eq!(library.photo(&state, 1).unwrap().id, 2);
    *state.catalog.lock().unwrap() = other.catalog.lock().unwrap().take();
    assert_eq!(library.photo(&state, 1).err().as_deref(), Some(CATALOG_CHANGED));
    // The search itself goes on until its owner drops it; it only holds numbers.
    assert!(library.pool.first(Start::Anywhere, &terms(&[], 1)).is_some());
}

/// The connection the photos are read through must not be the last one on the file: SQLite
/// folds the `-wal` file into the catalog when the last connection closes, and a catalog
/// copied while its `-wal` stays behind lacks the latest changes.
#[test]
fn closing_the_catalog_during_a_search_leaves_no_wal_behind() {
    let dir = TestTmpDir::new("find-wal");
    let state = open(&dir, "a");
    add_photos(&state, 3);
    give_vector(&state, 1, &vector(1));
    let wal = dir.join("a.chairphoto-wal");
    let library = load_all(&state);
    assert!(wal.exists(), "the test needs the catalog in WAL mode");
    *state.catalog.lock().unwrap() = None;
    assert!(!wal.exists(), "the search keeps the catalog's -wal file alive");
    drop(library);

    // Closed while the photos are being read: whoever closes last folds it in.
    let state = open(&dir, "a");
    sql(&state, "UPDATE photos SET rating = 3");
    load(&state, &AtomicBool::new(false), &|_, _| drop(state.catalog.lock().unwrap().take())).unwrap();
    assert!(!wal.exists(), "a load that outlives the catalog leaves the -wal file");
}

#[test]
fn a_photo_that_left_the_library_is_refused() {
    let dir = TestTmpDir::new("find-left");
    let state = open(&dir, "a");
    add_photos(&state, 4);
    (1..=4).for_each(|id| give_vector(&state, id, &vector(id)));
    let library = load_all(&state);
    sql(&state, "UPDATE photos SET trashed_at = 1 WHERE id = 1; UPDATE photos SET missing = 1 WHERE id = 2; DELETE FROM photos WHERE id = 4;");
    assert!(library.photo(&state, 0).unwrap_err().contains("trash"));
    assert!(library.photo(&state, 1).unwrap_err().contains("missing"));
    assert_eq!(library.photo(&state, 2).unwrap().id, 3);
    assert!(library.photo(&state, 3).is_err());
    // SQLite gives the last id out again.
    sql(&state, "INSERT INTO photos (id, uuid, path, mtime_ns, size, extension, created_at, updated_at) VALUES (4, '00000000-0000-4000-8000-0000000000ff', 'new.jpg', 0, 0, 'jpg', 0, 0)");
    assert!(library.photo(&state, 3).is_err(), "another photo with the id of the one found");
    assert_eq!(library.still_here(&state, &[0, 1, 2, 3]).unwrap(), [3], "nor in the grid");
}

#[test]
fn a_day_is_all_of_its_photos_that_the_library_shows() {
    let dir = TestTmpDir::new("find-day");
    let state = open(&dir, "a");
    add_photos(&state, 7);
    [1, 2, 7].iter().for_each(|&id| give_vector(&state, id, &vector(id)));
    sql(&state, "UPDATE photos SET capture_time = '2019-08-17T10:00:0' || (9 - id) WHERE id <= 5;
                 UPDATE photos SET capture_time = '2019-08-18T10:00:00' WHERE id = 6;
                 UPDATE photos SET trashed_at = 1 WHERE id = 4; UPDATE photos SET stack_parent_id = 1 WHERE id = 5;");
    let library = load_all(&state);
    assert_eq!(library.same_day(&state, 0).unwrap(), [3, 2, 1], "3 has no vector; by time");
    assert_eq!(library.same_day(&state, 2).unwrap(), [7], "no date");
}

#[test]
fn one_photo_with_a_vector_is_one_that_can_be_found() {
    let dir = TestTmpDir::new("find-one");
    let state = open(&dir, "a");
    add_photos(&state, 1);
    give_vector(&state, 1, &vector(1));
    let library = load_all(&state);
    assert_eq!((library.pool.ids.len(), library.without), (1, 0));
    assert_eq!(library.pool.first(Start::Anywhere, &terms(&[], 1)).unwrap().shown, [0]);
}

/// The first load and a round at the size of a large library, printed. The vectors are
/// groups of alike random ones: the time does not depend on what they show.
///
/// `cargo test --release -p chairphoto-core app::find::tests::large_library -- --ignored --nocapture`,
/// with `CHAIRPHOTO_PERF_PHOTOS` for another size than 168,000. Writes about 450 MB.
#[test]
#[ignore]
fn large_library() {
    let n: i64 = std::env::var("CHAIRPHOTO_PERF_PHOTOS").ok().and_then(|v| v.parse().ok()).unwrap_or(168_000);
    let dir = TestTmpDir::new("find-large");
    let state = open(&dir, "a");
    with_catalog(&state, |c| {
        ensure_schema(c.conn())?;
        let tx = c.conn().unchecked_transaction()?;
        for t in 1..=200 {
            tx.execute(
                "INSERT INTO tags (id, name, name_norm, full_path, full_path_norm, created_at, updated_at) VALUES (?1, 't' || ?1, 't' || ?1, 't' || ?1, 't' || ?1, 0, 0)",
                [t],
            )?;
        }
        let mut chance = Chance::new(1);
        let mut middle = vec![0f32; 512];
        for id in 1..=n {
            if id % 40 == 1 {
                middle.iter_mut().for_each(|m| *m = chance.unit() as f32 - 0.5);
            }
            let vector: Vec<f32> = middle.iter().map(|m| m + 0.8 * (chance.unit() as f32 - 0.5)).collect();
            let taken = format!("{}-{:02}-{:02}T12:00:00", 2005 + id * 21 / (n + 1), id % 12 + 1, id % 28 + 1);
            tx.execute(
                "INSERT INTO photos (id, uuid, path, mtime_ns, size, extension, capture_time, camera_model, created_at, updated_at) VALUES (?1, ?1, ?1, 0, 0, 'jpg', ?2, 'Camera ' || (?1 % 7), 0, 0)",
                params![id, taken],
            )?;
            for t in 0..3 {
                tx.execute("INSERT OR IGNORE INTO photo_tags VALUES (?1, ?2, 0)", [id, (id * (t + 7)) % 200 + 1])?;
            }
            upsert_embedding(&tx, id, &embedding_to_blob(&vector))?;
        }
        Ok(tx.commit()?)
    })
    .unwrap();
    let started = std::time::Instant::now();
    let library = load_all(&state);
    println!("{n} photos: loaded in {:?}", started.elapsed());
    let pool = &library.pool;
    let started = std::time::Instant::now();
    let mut round = pool.first(Start::Anywhere, &terms(&[], 1)).unwrap();
    println!("the first twelve in {:?}", started.elapsed());
    let mut times: Vec<std::time::Duration> = (0..40)
        .map(|i| {
            let answer = Answer { closer: round.shown[..2].to_vec(), wrong: round.shown[11..].to_vec(), none: false };
            let started = std::time::Instant::now();
            round = pool.next(&round, &answer, &terms(&[], i)).unwrap();
            started.elapsed()
        })
        .collect();
    times.sort_unstable();
    println!("a round: median {:?}, slowest of 40 {:?}", times[20], times[39]);
    let taps: Vec<usize> = (0..6).collect();
    let started = std::time::Instant::now();
    let shared = pool.shared(&taps).len();
    println!("what six taps share ({shared} facts) in {:?}", started.elapsed());
}

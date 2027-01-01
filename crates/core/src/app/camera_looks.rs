//! Learning how each camera renders its own JPEGs, from the user's photos (docs/editing.md
//! "The camera's look") — a background job. It **blocks** (reads RAWs, possibly off a NAS):
//! run it on a worker.
//!
//! For every body with a few RAWs in the catalog, [`WANTED`] photos spread over its dates are
//! read; each RAW is compared with the JPEG its camera put inside it, and
//! `chairphoto_rawdev::colour::fit` makes one look of them. New engine-3 edits start from it
//! (`develop::session`), each refined by its own photo's JPEG and stamped whole on the
//! version, so learning again never changes a saved version. Nothing leaves the machine and
//! no photo is written to.
//!
//! Photos whose JPEG is the camera's ordinary rendering teach (`metadata::style`). One made with
//! a tone mapping the camera set by itself (DRO Auto and its like) helps out only when a body
//! has too few of those; one with a chosen tone mapping, or in a creative or black-and-white
//! style, never does. A body always used that way keeps the general look, which each photo's
//! own JPEG still refines.
//!
//! It runs only while new edits use engine 3, and only for bodies that are due: not learned
//! yet, learned by another revision of the engine, or learned from few ordinary photos when
//! the library has since doubled.
//!
//! **Ownership** (`JobRegistry::camera_looks`): as `app::sharpness`. A newer claim or a catalog
//! switch trips it; it stops before the next photo and stores nothing for the body it was on.
//! Reads and writes go through a secondary connection to the catalog it was claimed against.
//! LibRaw runs under its crash marker (`raw::decode_mosaic`). While the Darkroom prepares a
//! photo the job waits, so that only one of them holds a RAW in memory.

use super::{AppState, CameraLookProgress, CoreEvent, EventSink as _};
use crate::catalog::Catalog;
use crate::develop::look;
use crate::metadata::style::{self, Teachers};
use chairphoto_rawdev::colour::{self, CameraLook, FitOptions, Matched};
use chairphoto_rawdev::{highlights, ingest, Linear};
use image::{DynamicImage, Rgb32FImage};
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Photos a look is taught by.
pub const WANTED: usize = 36;
/// Fewer do not make a camera's look: a single style or scene would pass for the camera.
pub const FEWEST: usize = 4;
/// A body whose first photos all fail is one engine 3 cannot read.
const HOPELESS: usize = 8;

/// What a stopped job answers.
pub const LOOKS_CANCELLED: &str = "Learning the cameras' looks was cancelled";

/// The job's ownership: its generation of the family's abort flag, and the id its events carry.
#[derive(Clone)]
pub struct LooksClaim {
    pub abort: Arc<AtomicBool>,
    pub job: u64,
}

impl LooksClaim {
    fn aborted(&self) -> bool {
        self.abort.load(Ordering::Relaxed)
    }
}

/// Trip the running job and claim a new one. One abort lock: cheap enough for a UI thread.
pub fn claim(state: &AppState) -> Result<LooksClaim, String> {
    let (abort, job) = state.jobs.camera_looks.install_fresh_numbered()?;
    Ok(LooksClaim { abort, job })
}

/// A body and the number of photos its new look was taught by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Learned {
    pub camera: String,
    pub photos: u32,
}

fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS cameralook__looks (
             make    TEXT NOT NULL,
             model   TEXT NOT NULL,
             -- `develop::look::pack`; NULL = tried, and there was not enough to learn from.
             look    TEXT,
             -- `chairphoto_rawdev::REVISION` that learned it.
             rev     INTEGER NOT NULL,
             -- Photos that taught it, and RAWs of the body the catalog held then.
             photos  INTEGER NOT NULL,
             held    INTEGER NOT NULL,
             -- Those of `photos` whose JPEG was an ordinary one. NULL = learned before others
             -- could teach.
             ordinary INTEGER,
             PRIMARY KEY (make, model)
         );",
    )?;
    if conn.prepare("SELECT ordinary FROM cameralook__looks").is_err() {
        conn.execute_batch("ALTER TABLE cameralook__looks ADD COLUMN ordinary INTEGER")?;
    }
    Ok(())
}

/// The learned look of the camera that took `photo_id`, packed. `None` until there is one that
/// fits the newest engine revision's colours ([`crate::raw::look_fits`]).
pub fn of_photo(c: &Catalog, photo_id: i64) -> Option<String> {
    // Without the table (nothing learned here yet) the query fails, which is the same answer.
    c.conn()
        .query_row(
            "SELECT l.look, l.rev, l.model FROM photos p JOIN cameralook__looks l
               ON l.make = COALESCE(p.camera_make, '') AND l.model = p.camera_model
             WHERE p.id = ?1",
            [photo_id],
            |r| Ok((r.get::<_, Option<String>>(0)?, r.get(1)?, r.get::<_, String>(2)?)),
        )
        .ok()
        .and_then(|(look, rev, model)| look.filter(|_| crate::raw::look_fits(&model, rev)))
}

/// The bodies with a learned look and the photos that taught each, for Preferences.
pub fn learned(c: &Catalog) -> Vec<Learned> {
    let read = || -> rusqlite::Result<Vec<Learned>> {
        let mut q = c.conn().prepare("SELECT make, model, photos FROM cameralook__looks WHERE look IS NOT NULL ORDER BY model")?;
        let rows = q.query_map([], |r| Ok(Learned { camera: name(&r.get::<_, String>(0)?, &r.get::<_, String>(1)?), photos: r.get(2)? }))?;
        rows.collect()
    };
    read().unwrap_or_default()
}

/// `make model`, without the make twice ("Canon Canon EOS R5").
fn name(make: &str, model: &str) -> String {
    let first = make.split_whitespace().next().unwrap_or("");
    if first.is_empty() || model.to_lowercase().starts_with(&first.to_lowercase()) {
        model.to_string()
    } else {
        format!("{make} {model}")
    }
}

struct Body {
    make: String,
    model: String,
    /// RAWs of it in the catalog.
    held: usize,
}

/// The bodies to learn now, the most used first.
fn due(conn: &Connection) -> rusqlite::Result<Vec<Body>> {
    let raws = crate::scanner::RAW_EXTENSIONS.iter().map(|e| format!("'{e}'")).collect::<Vec<_>>().join(",");
    let mut q = conn.prepare(&format!(
        "SELECT COALESCE(p.camera_make, '') AS make, p.camera_model AS model, COUNT(*) AS held, l.rev, COALESCE(l.ordinary, l.photos), l.held,
                l.look IS NULL AND l.ordinary IS NULL
         FROM photos p LEFT JOIN cameralook__looks l ON l.make = COALESCE(p.camera_make, '') AND l.model = p.camera_model
         WHERE p.trashed_at IS NULL AND p.camera_model <> '' AND lower(p.extension) IN ({raws})
         GROUP BY 1, 2 HAVING COUNT(*) >= {FEWEST} ORDER BY 3 DESC, 1, 2"
    ))?;
    let rows = q.query_map([], |r| {
        let body = Body { make: r.get(0)?, model: r.get(1)?, held: r.get::<_, i64>(2)? as usize };
        let before: Option<(u32, usize, usize)> = match r.get::<_, Option<u32>>(3)? {
            Some(rev) => Some((rev, r.get::<_, i64>(4)? as usize, r.get::<_, i64>(5)? as usize)),
            None => None,
        };
        // Given up on when a tone mapping set by the camera still ruled a photo out.
        let anew: bool = r.get(6)?;
        let due = anew || before.is_none_or(|(rev, ordinary, held)| rev != chairphoto_rawdev::REVISION || (ordinary < WANTED && body.held >= 2 * held.max(1)));
        Ok(due.then_some(body))
    })?;
    rows.filter_map(Result::transpose).collect()
}

/// The body's photos in the order to try them: [`WANTED`] spread evenly over its dates, then
/// the ones between them, for those that turn out unusable.
fn candidates(conn: &Connection, body: &Body) -> rusqlite::Result<Vec<i64>> {
    let mut q = conn.prepare(
        "SELECT id, extension FROM photos WHERE trashed_at IS NULL AND COALESCE(camera_make, '') = ?1 AND camera_model = ?2
         ORDER BY capture_time, id",
    )?;
    let rows = q.query_map(params![body.make, body.model], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let all: Vec<(i64, String)> = rows.collect::<rusqlite::Result<_>>()?;
    let ids: Vec<i64> = all.into_iter().filter(|(_, e)| crate::scanner::RAW_EXTENSIONS.contains(&e.to_lowercase().as_str())).map(|(id, _)| id).collect();
    Ok(spread(&ids))
}

fn spread(ids: &[i64]) -> Vec<i64> {
    /// Enough that a body with one ordinary JPEG in eight still gives [`WANTED`].
    const ROUNDS: usize = 8;
    let n = ids.len().min(WANTED * ROUNDS);
    let picked: Vec<i64> = (0..n).map(|i| ids[i * ids.len() / n]).collect();
    // One round is every photo when there are no more than WANTED.
    let rounds = n.div_ceil(WANTED).max(1);
    (0..rounds).flat_map(|r| picked.iter().skip(r).step_by(rounds).copied()).collect()
}

/// One photo as a teacher: its RAW, small and linear, matched with its camera's JPEG.
fn matched(path: &Path, abort: &AtomicBool) -> Result<Matched, String> {
    let crate::raw::RawMosaic { mut mosaic, info, .. } = crate::raw::decode_mosaic(path, abort, chairphoto_rawdev::REVISION).map_err(|e| e.to_string())?;
    highlights::rebuild(&mut mosaic);
    let small = ingest::reduced(&mosaic)?;
    let light = colour::light(mosaic.wb);
    drop(mosaic);
    let picture = Rgb32FImage::from_raw(small.width as u32, small.height as u32, small.rgb).ok_or("size")?;
    let mut picture = DynamicImage::ImageRgb32F(picture);
    picture.apply_orientation(info.orientation);
    let picture = picture.into_rgb32f();
    let linear = Linear { width: picture.width() as usize, height: picture.height() as usize, rgb: picture.into_raw() };
    let jpeg = crate::thumbnails::preview_bytes(path)?;
    // Whatever its tags say, or lack.
    if crate::thumbnails::is_grayscale_jpeg(&jpeg) {
        return Err("a black-and-white JPEG".into());
    }
    let jpeg = image::load_from_memory(&jpeg).map_err(|e| e.to_string())?.to_rgb8();
    let mut m = colour::match_photo(&linear, &look::teacher(&jpeg))?;
    m.light = light;
    Ok(m)
}

/// Run the job `claim` owns: learn every body that is due. Blocks. Answers what it learned;
/// `Err` when it was stopped or the catalog could not be read. A body finished before a stop
/// stays learned.
pub fn learn_claimed(state: &AppState, claim: &LooksClaim) -> Result<Vec<Learned>, String> {
    learn_with(state, claim, &style::teachers, &matched)
}

fn learn_with(
    state: &AppState,
    claim: &LooksClaim,
    fit_to_teach: &dyn Fn(&[PathBuf], &AtomicBool) -> Option<Teachers>,
    teacher: &dyn Fn(&Path, &AtomicBool) -> Result<Matched, String>,
) -> Result<Vec<Learned>, String> {
    // The catalog's location, read with the generation checked in the same lock hold.
    let (db_path, root) = {
        let guard = state.catalog.lock().map_err(|e| e.to_string())?;
        if claim.aborted() {
            return Err(LOOKS_CANCELLED.into());
        }
        let c = guard.as_ref().ok_or("No catalog is open")?;
        let chosen = c.get_setting(crate::develop_source::NEW_EDIT_ENGINE_KEY).map_err(|e| e.to_string())?;
        if crate::develop_source::new_edit_engine(chosen.as_deref()) != 3 {
            return Ok(Vec::new());
        }
        (c.db_path().to_path_buf(), c.root().to_path_buf())
    };
    let sec = Catalog::open_secondary(&db_path, &root).map_err(|e| format!("couldn't open catalog connection: {e}"))?;
    let conn = sec.conn();
    let text = |e: rusqlite::Error| e.to_string();
    ensure_schema(conn).map_err(text)?;
    let mut done = Vec::new();
    for body in due(conn).map_err(text)? {
        let camera = name(&body.make, &body.model);
        let ids = candidates(conn, &body).map_err(text)?;
        let total = ids.len().min(WANTED);
        let (mut photos, mut failed, mut away) = (Vec::new(), 0, 0);
        // Reads one more teacher; whether there is any use in another.
        let mut read = |photos: &mut Vec<Matched>, path: &Path| -> Result<bool, String> {
            wait_for_the_darkroom(state, &claim.abort);
            if claim.aborted() {
                return Err(LOOKS_CANCELLED.into());
            }
            match teacher(path, &claim.abort) {
                Ok(m) => photos.push(m),
                Err(_) => failed += 1,
            }
            state.send(CoreEvent::CameraLookProgress(CameraLookProgress { camera: camera.clone(), done: photos.len(), total, job: claim.job }));
            Ok(photos.len() < total && !(photos.is_empty() && failed >= HOPELESS))
        };
        let look_of = |photos: &[Matched]| {
            let look = (photos.len() >= FEWEST).then(|| colour::fit(photos, &CameraLook::general(), &FitOptions::default()).0);
            look.filter(|l| l.photos as usize >= FEWEST)
        };
        let mut go_on = true;
        let mut auto = Vec::new();
        for some in ids.chunks(WANTED) {
            let paths: Vec<PathBuf> = some.iter().filter_map(|id| sec.resolve_photo_path(*id).ok().flatten()).collect();
            away += some.len() - paths.len();
            let Some(good) = fit_to_teach(&paths, &claim.abort) else {
                if claim.aborted() {
                    return Err(LOOKS_CANCELLED.into());
                }
                eprintln!("camera looks: exiftool did not run, so no photo can be told fit to teach");
                return Ok(done);
            };
            for path in paths.iter().filter(|p| good.ordinary.contains(*p)) {
                go_on = go_on && read(&mut photos, path)?;
            }
            if !go_on {
                break;
            }
            auto.extend(paths.into_iter().filter(|p| good.auto.contains(p)));
        }
        let ordinary = photos.len();
        let mut look = look_of(&photos);
        if look.is_none() && !auto.is_empty() {
            for path in &auto {
                go_on = go_on && read(&mut photos, path)?;
            }
            look = look_of(&photos);
        }
        let packed = look.as_ref().and_then(look::pack);
        if claim.aborted() {
            return Err(LOOKS_CANCELLED.into());
        }
        if packed.is_none() && away > 0 {
            continue; // its photos are on storage that is not here now: ask again next time
        }
        let taught = look.as_ref().map_or(0, |l| l.photos);
        conn.execute(
            "INSERT OR REPLACE INTO cameralook__looks(make, model, look, rev, photos, held, ordinary) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![body.make, body.model, packed, chairphoto_rawdev::REVISION, taught, body.held as i64, ordinary as i64],
        )
        .map_err(text)?;
        if packed.is_some() {
            done.push(Learned { camera, photos: taught });
        }
    }
    Ok(done)
}

/// Hold back while the Darkroom is preparing the photo on its stage.
fn wait_for_the_darkroom(state: &AppState, abort: &AtomicBool) {
    while !abort.load(Ordering::Relaxed) && matches!(state.jobs.develop.status(), Ok(Some(s)) if !s.resident) {
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chairphoto_rawdev::colour::{match_photo, Painter};
    use std::sync::atomic::AtomicUsize;

    /// A made-up scene and the JPEG a camera half a stop brighter than the general look would
    /// make of it.
    fn scene(seed: u32) -> Matched {
        let (w, h) = (192usize, 128usize);
        let mut look = CameraLook::general();
        look.baseline_ev += 0.5;
        let noise = |x: usize, y: usize, c: u32| {
            let mut v = (x / 6) as u32 ^ ((y / 6) as u32) << 8 ^ c << 16 ^ seed << 20;
            for _ in 0..3 {
                v = (v ^ v >> 15).wrapping_mul(0x2c1b_3c6d).wrapping_add(0x9e37_79b9);
            }
            (v >> 8) as f32 / (1 << 24) as f32
        };
        let rgb: Vec<f32> = (0..w * h).flat_map(|i| [0, 1, 2].map(|c| (noise(i % w, i / w, c) * 5.0 - 6.0).exp2())).collect();
        let linear = Linear { width: w, height: h, rgb };
        let painter = Painter::new(&look, 0.0, 0.5);
        let jpeg = colour::Display { width: w, height: h, rgb: linear.rgb.chunks_exact(3).flat_map(|p| painter.pixel([p[0], p[1], p[2]])).collect() };
        let mut m = match_photo(&linear, &jpeg).unwrap();
        m.light = 0.5;
        m
    }

    /// An open catalog with `bodies` × that many RAWs, new edits on engine 3.
    fn setup(tag: &str, bodies: &[(&str, usize)]) -> (crate::test_support::TestTmpDir, AppState) {
        let dir = crate::test_support::TestTmpDir::new(&format!("looks-{tag}"));
        std::fs::create_dir_all(dir.join("library")).unwrap();
        let catalog = Catalog::open(&dir.join("c.chairphoto"), &dir.join("library")).unwrap();
        catalog.set_setting(crate::develop_source::NEW_EDIT_ENGINE_KEY, "3").unwrap();
        for (model, n) in bodies {
            add(&catalog, model, 0..*n);
        }
        let state = AppState::default();
        *state.catalog.lock().unwrap() = Some(catalog);
        (dir, state)
    }

    fn add(c: &Catalog, model: &str, numbers: std::ops::Range<usize>) {
        for i in numbers {
            let path = c.root().join(format!("{model}-{i:03}.ARW"));
            std::fs::write(&path, b"x").unwrap();
            let id = c.upsert_photo(&path, None, 0, 1).unwrap().id;
            let time = format!("2026-01-01T00:{:02}:{:02}", i / 60, i % 60);
            c.conn().execute("UPDATE photos SET camera_make = 'Sony', camera_model = ?2, capture_time = ?3 WHERE id = ?1", params![id, model, time]).unwrap();
        }
    }

    fn with<T>(state: &AppState, f: impl FnOnce(&Catalog) -> T) -> T {
        f(state.catalog.lock().unwrap().as_ref().unwrap())
    }

    fn look_of(state: &AppState, file: &str) -> Option<String> {
        with(state, |c| {
            let id = c.conn().query_row("SELECT id FROM photos WHERE path LIKE ?1", [format!("%{file}")], |r| r.get(0)).unwrap();
            of_photo(c, id)
        })
    }

    fn run(state: &AppState, teacher: &dyn Fn(&Path) -> Result<Matched, String>) -> Result<Vec<Learned>, String> {
        learn_with(state, &claim(state).unwrap(), &|paths, _| Some(Teachers { ordinary: paths.iter().cloned().collect(), ..Teachers::default() }), &|p, _| teacher(p))
    }

    /// Seeds by file, so a photo teaches the same whenever it is read.
    fn teach(path: &Path) -> Result<Matched, String> {
        let digits: String = path.file_stem().unwrap().to_string_lossy().chars().rev().take(3).collect();
        Ok(scene(digits.parse().unwrap()))
    }

    #[test]
    fn a_body_is_learned_once_and_again_when_its_library_has_doubled() {
        let (_dir, state) = setup("once", &[("A", 5), ("B", FEWEST - 1)]);
        assert_eq!(look_of(&state, "A-000.ARW"), None, "before the table exists");
        assert_eq!(run(&state, &teach).unwrap(), [Learned { camera: "Sony A".into(), photos: 5 }]);
        let first = look_of(&state, "A-000.ARW").expect("learned");
        let got = look::unpack(&first).unwrap();
        assert!((got.baseline_ev - CameraLook::general().baseline_ev - 0.5).abs() < 0.15, "{}", got.baseline_ev);
        assert_eq!(look_of(&state, "B-000.ARW"), None, "too few photos");
        assert_eq!(with(&state, learned).len(), 1);

        let never = |_: &Path| -> Result<Matched, String> { panic!("nothing is due") };
        assert_eq!(run(&state, &never).unwrap(), []);
        with(&state, |c| add(c, "A", 5..10));
        assert_eq!(run(&state, &teach).unwrap()[0].photos, 10);
        assert_ne!(look_of(&state, "A-000.ARW").unwrap(), first);
    }

    #[test]
    fn nothing_is_read_while_new_edits_use_engine_2() {
        let (_dir, state) = setup("engine2", &[("A", 6)]);
        with(&state, |c| c.set_setting(crate::develop_source::NEW_EDIT_ENGINE_KEY, "2").unwrap());
        assert_eq!(run(&state, &|_| panic!("read a photo")).unwrap(), []);
    }

    /// **Forced interleaving.** The job is stopped — a newer claim, as a catalog switch trips
    /// it — while a photo is being read: no other photo is read and nothing is stored.
    #[test]
    fn a_stopped_job_reads_no_further_and_stores_nothing() {
        let (_dir, state) = setup("stop", &[("A", 6)]);
        let read = AtomicUsize::new(0);
        let stopped = run(&state, &|p| {
            if read.fetch_add(1, Ordering::Relaxed) == 4 {
                claim(&state).unwrap();
            }
            teach(p)
        });
        assert_eq!((stopped, read.into_inner()), (Err(LOOKS_CANCELLED.into()), 5));
        assert_eq!(look_of(&state, "A-000.ARW"), None);
        let old = claim(&state).unwrap();
        state.jobs.lock_for_publish().unwrap().trip_and_replace_all();
        assert!(old.aborted(), "a catalog switch stops it");
    }

    #[test]
    fn an_unreadable_body_is_given_up_early_and_not_tried_again() {
        let (_dir, state) = setup("hopeless", &[("A", 50)]);
        let read = AtomicUsize::new(0);
        let fail = |_: &Path| {
            read.fetch_add(1, Ordering::Relaxed);
            Err("not a mosaic".to_string())
        };
        assert_eq!(run(&state, &fail).unwrap(), []);
        assert_eq!(run(&state, &fail).unwrap(), []);
        assert_eq!(read.into_inner(), HOPELESS);
    }

    #[test]
    fn a_body_whose_photos_are_away_is_asked_for_again() {
        let (dir, state) = setup("away", &[("A", 5)]);
        std::fs::rename(dir.join("library"), dir.join("unmounted")).unwrap();
        assert_eq!(run(&state, &|_| panic!("nothing to read")).unwrap(), []);
        std::fs::rename(dir.join("unmounted"), dir.join("library")).unwrap();
        assert_eq!(run(&state, &teach).unwrap().len(), 1);
    }

    /// A photo with a tone-mapped or styled JPEG is not read; a body with nothing else is not
    /// asked for again. Without exiftool nothing is learned and nothing is remembered.
    #[test]
    fn only_ordinary_jpegs_teach() {
        let (_dir, state) = setup("ordinary", &[("A", 12), ("B", 6)]);
        let even_a = |p: &Path| {
            let name = p.file_stem().unwrap().to_string_lossy().into_owned();
            name.starts_with('A') && name.ends_with(['0', '2', '4', '6', '8'])
        };
        let learn = |some: bool| {
            let pick = |paths: &[PathBuf], _: &AtomicBool| some.then(|| Teachers { ordinary: paths.iter().filter(|p| even_a(p)).cloned().collect(), ..Teachers::default() });
            learn_with(&state, &claim(&state).unwrap(), &pick, &|p, _| {
                assert!(even_a(p), "{p:?} was read");
                teach(p)
            })
        };
        assert_eq!(learn(false).unwrap(), []);
        assert_eq!(learn(true).unwrap(), [Learned { camera: "Sony A".into(), photos: 6 }]);
        assert_eq!(with(&state, |c| due(c.conn()).unwrap().len()), 0);
    }

    /// Of `A`, `B`, …: the first `n` photos of each are ordinary, the rest tone mapped by the
    /// camera itself. Answers what was learned and which photos were read.
    fn learn_mixed(state: &AppState, n: usize) -> (Vec<Learned>, Vec<String>) {
        let ordinary = |p: &PathBuf| p.file_stem().unwrap().to_string_lossy()[2..].parse::<usize>().unwrap() < n;
        let sort = |paths: &[PathBuf], _: &AtomicBool| {
            let (ordinary, auto) = paths.iter().cloned().partition(ordinary);
            Some(Teachers { ordinary, auto })
        };
        let read = std::sync::Mutex::new(Vec::new());
        let done = learn_with(state, &claim(state).unwrap(), &sort, &|p, _| {
            read.lock().unwrap().push(p.file_stem().unwrap().to_string_lossy().into_owned());
            teach(p)
        });
        let mut read = read.into_inner().unwrap();
        read.sort();
        (done.unwrap(), read)
    }

    #[test]
    fn photos_the_camera_tone_mapped_teach_only_when_ordinary_ones_are_too_few() {
        let (_dir, state) = setup("auto-spare", &[("A", 9)]);
        let (done, read) = learn_mixed(&state, FEWEST);
        assert_eq!((done[0].photos as usize, read.len()), (FEWEST, FEWEST), "enough without: {read:?}");

        let (_dir, state) = setup("auto-needed", &[("A", 9)]);
        let (done, read) = learn_mixed(&state, FEWEST - 1);
        assert_eq!((done[0].photos, read.len()), (9, 9), "too few without: {read:?}");
        assert_eq!(learn_mixed(&state, 0), (vec![], vec![]), "and not again");

        // Many of them make do, but once the library has doubled, ordinary ones take over.
        let (_dir, state) = setup("auto-then-ordinary", &[("A", WANTED + 4)]);
        assert_eq!(learn_mixed(&state, 0).0[0].photos as usize, WANTED);
        with(&state, |c| add(c, "A", WANTED + 4..2 * WANTED + 8));
        let (done, read) = learn_mixed(&state, 20);
        assert_eq!((done[0].photos, read.len()), (20, 20), "{read:?}");
    }

    /// A catalog from before: a body that got no look is tried once more, one that has a look
    /// keeps it, and so does every version, which carries its own.
    #[test]
    fn a_body_given_up_on_under_the_older_rule_gets_another_chance() {
        let (_dir, state) = setup("older-rule", &[("A", 6), ("B", 6)]);
        with(&state, |c| {
            c.conn().execute_batch(&format!(
                "CREATE TABLE cameralook__looks (make TEXT NOT NULL, model TEXT NOT NULL, look TEXT, rev INTEGER NOT NULL,
                     photos INTEGER NOT NULL, held INTEGER NOT NULL, PRIMARY KEY (make, model));
                 INSERT INTO cameralook__looks VALUES ('Sony', 'A', NULL, {rev}, 0, 6), ('Sony', 'B', 'kept', {rev}, 6, 6);",
                rev = chairphoto_rawdev::REVISION
            ))
        })
        .unwrap();
        let (done, read) = learn_mixed(&state, 0);
        assert_eq!((done, read.len()), (vec![Learned { camera: "Sony A".into(), photos: 6 }], 6));
        assert_eq!(look_of(&state, "B-000.ARW").as_deref(), Some("kept"));
        assert_eq!(learn_mixed(&state, 0).1, Vec::<String>::new());
    }

    /// A look continues from the camera's colour matrix. Where revision 11 has another one for a
    /// body, a look learned before waits for the next learning, and new edits start from the
    /// general look until then.
    #[test]
    fn a_look_learned_on_another_matrix_is_not_handed_out() {
        let (_dir, state) = setup("matrix", &[("ILCE-7RM6", 5), ("ILCE-7M4", 5)]);
        run(&state, &teach).unwrap();
        assert!(look_of(&state, "ILCE-7RM6-000.ARW").is_some());
        with(&state, |c| c.conn().execute("UPDATE cameralook__looks SET rev = 10", [])).unwrap();
        assert_eq!(look_of(&state, "ILCE-7RM6-000.ARW"), None);
        assert!(look_of(&state, "ILCE-7M4-000.ARW").is_some(), "its matrix is the same");
        run(&state, &teach).unwrap();
        assert!(look_of(&state, "ILCE-7RM6-000.ARW").is_some());
    }

    #[test]
    fn photos_are_picked_across_the_whole_library() {
        let ids: Vec<i64> = (0..1000).collect();
        let first = &spread(&ids)[..WANTED];
        assert!(first[0] < 30 && first[WANTED - 1] > 940);
        assert!(first.windows(2).all(|w| (20..=40).contains(&(w[1] - w[0]))), "{first:?}");
        let mut few = spread(&ids[..50]);
        few.sort();
        assert_eq!(few, ids[..50], "every photo of a small library, once");
        assert_eq!(spread(&[]), Vec::<i64>::new());
    }

    /// Real RAWs of one body (`CHAIRPHOTO_LOOK_CORPUS`): learned as the job does it, and what
    /// it costs.
    #[test]
    fn corpus_teaches_a_look() {
        let Ok(dir) = std::env::var("CHAIRPHOTO_LOOK_CORPUS") else {
            println!("SKIPPED: corpus_teaches_a_look — set CHAIRPHOTO_LOOK_CORPUS");
            return;
        };
        let files: Vec<PathBuf> = std::fs::read_dir(dir).unwrap().flatten().map(|f| f.path()).collect();
        let Teachers { mut ordinary, auto } = style::teachers(&files, &AtomicBool::new(false)).unwrap();
        if ordinary.len() < FEWEST {
            ordinary.extend(auto);
        }
        let mut photos = Vec::new();
        for f in &files {
            let name = f.file_name().unwrap().to_string_lossy();
            if !ordinary.contains(f) {
                println!("{name}: not an ordinary rendering");
                continue;
            }
            let t = std::time::Instant::now();
            match matched(f, &AtomicBool::new(false)) {
                Ok(m) => {
                    println!("{name}: agreement {:.2}, light {:.2}, {:.2?}", m.agreement, m.light, t.elapsed());
                    photos.push(m);
                }
                Err(e) => println!("{name}: {e}"),
            }
        }
        let t = std::time::Instant::now();
        let (look, fits) = colour::fit(&photos, &CameraLook::general(), &FitOptions::default());
        let errors: Vec<f32> = fits.iter().map(|f| (f.error * 2550.0).round() / 10.0).collect();
        println!("{} photos in {:.2?}; levels off the JPEG: {errors:?}", look.photos, t.elapsed());
        let packed = look::pack(&look).unwrap();
        if let Ok(file) = std::env::var("CHAIRPHOTO_LOOK_FILE") {
            std::fs::write(file, packed).unwrap();
        }
    }
}

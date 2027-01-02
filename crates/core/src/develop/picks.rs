//! The person's picks, developed ahead. A photo marked as a pick is one they mean to edit, so
//! while they pause, during a cull or after it, one worker puts its draft and then its picture
//! into the RAW cache: the Darkroom then reads it instead of developing it.
//!
//! It is the last of everybody who develops:
//! - It starts [`PAUSE`] after the person's last key, click or drag ([`person_active`]), and the
//!   next one stops the photo it is on. That photo stays first in the queue.
//! - It starts only while no Darkroom worker and no Library render or export develops, and any
//!   of them stops it (`offline::Spare`).
//! - Without a quick develop (`engine3::worth_picking`), or on battery, it makes the drafts only.
//! - The first ones also wait in memory, finished, while there is room (`engine3::bring`).
//! - Picks that wait to be opened may fill three quarters of the cache ([`has_room`]); after that
//!   it makes drafts only. So a large cull never pushes its own first picks out.
//!
//! Nothing is resident, announced or written to the catalog: the cache is keyed by the file, so
//! what is made here can only ever be that file's picture.
//!
//! **Ownership**: the queue holds the photos of the running app, each with its catalog. The flag
//! for a photo is installed under the lock of that catalog (`JobRegistry::picks`), so a switch
//! trips it or the claim fails; a photo of a catalog no longer open is dropped.

use super::session::{self, ToPrepare};
use super::{cache, engine3, offline, Want};
use crate::app::{with_catalog_as, AppState, CatalogIdentity};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Settings key: `"0"` turns it off. On by default.
pub const PICKS_KEY: &str = "develop.preparePicks";

/// How long the person does nothing before it starts.
pub const PAUSE: Duration = Duration::from_millis(1500);
/// How often a worker that has to wait looks again.
const LOOK_AGAIN: Duration = Duration::from_millis(250);
/// More picks than this do not wait at once: the cache holds about fifty 67-megapixel photos.
const LONGEST: usize = 500;
/// A pick nobody opened for this long no longer counts as waiting.
const STALE: Duration = Duration::from_secs(12 * 3600);

/// A pick whose picture is in the cache and that was not opened since.
struct Made {
    photo: (CatalogIdentity, i64),
    bytes: u64,
    when: Instant,
}

#[derive(Default)]
struct Inner {
    /// In the order they were picked.
    waiting: VecDeque<(CatalogIdentity, i64)>,
    made: Vec<Made>,
    /// Whether the worker runs. It ends when nothing waits.
    working: bool,
    last_active: Option<Instant>,
}

/// The picks that wait, and those made and not opened yet.
#[derive(Default)]
pub struct Queue(Mutex<Inner>);

impl Queue {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The Darkroom opened this photo: the room its picture took is free for another.
    pub(crate) fn opened(&self, catalog: CatalogIdentity, photo_id: i64) {
        self.lock().made.retain(|m| m.photo != (catalog, photo_id));
    }

    /// The photos that wait, first picked first.
    pub fn waiting(&self) -> Vec<(CatalogIdentity, i64)> {
        self.lock().waiting.iter().copied().collect()
    }

    /// Take the person for active until `long` from now, for tests of the front end.
    #[doc(hidden)]
    pub fn hold(&self, long: Duration) {
        self.lock().last_active = Some(Instant::now() + long);
    }

    /// How long until the person has paused; `None` when they have.
    fn to_wait(&self) -> Option<Duration> {
        let since = self.lock().last_active?.elapsed();
        PAUSE.checked_sub(since).filter(|d| !d.is_zero())
    }
}

/// See [`crate::app::editing::person_active`].
pub(crate) fn person_active(state: &AppState) {
    let mut q = state.jobs.picks_queue.lock();
    q.last_active = q.last_active.max(Some(Instant::now()));
    let working = q.working;
    drop(q);
    if working {
        let _ = state.jobs.picks.trip();
    }
}

/// See [`crate::app::editing::picks_changed`].
pub(crate) fn changed(state: &AppState, catalog: CatalogIdentity, changes: &[(i64, bool)]) {
    if !queue(state, catalog, changes) {
        return;
    }
    let worker = state.without_events();
    let begun = std::thread::Builder::new().name("develop-picks".into()).spawn(move || work(&worker));
    if let Err(e) = begun {
        eprintln!("develop: picks are not made ahead: {e}");
        state.jobs.picks_queue.lock().working = false;
    }
}

/// Put `changes` into the queue, and say whether a worker has to be started for it: it is then
/// counted as running.
fn queue(state: &AppState, catalog: CatalogIdentity, changes: &[(i64, bool)]) -> bool {
    let mut q = state.jobs.picks_queue.lock();
    for &(id, picked) in changes {
        let photo = (catalog, id);
        if !picked {
            q.waiting.retain(|p| *p != photo);
            q.made.retain(|m| m.photo != photo);
        } else if !q.waiting.contains(&photo) && q.waiting.len() < LONGEST {
            q.waiting.push_back(photo);
        }
    }
    let start = !q.working && !q.waiting.is_empty();
    q.working |= start;
    start
}

/// How the making of one pick ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Done {
    /// Its picture is in the cache and takes this much.
    Picture(u64),
    /// Its draft is, or there is nothing to make of it.
    NoPicture,
    /// It was stopped: again after the next pause.
    Stopped,
}

/// What the worker does next.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Wait(Duration),
    Next,
    End,
}

fn work(state: &AppState) {
    let (t, mut pictures) = (Instant::now(), 0);
    // Whatever goes wrong, a later pick can start another worker.
    struct Ends<'a>(&'a AppState);
    impl Drop for Ends<'_> {
        fn drop(&mut self) {
            if std::thread::panicking() {
                let mut q = self.0.jobs.picks_queue.lock();
                q.waiting.clear();
                q.working = false;
            }
        }
    }
    let _ends = Ends(state);
    loop {
        let mut make = |photo: &ToPrepare, stop: &AtomicBool, room: &dyn Fn(u64) -> bool| {
            let made = make(state, &cache::root(), photo, stop, room);
            pictures += matches!(made, Done::Picture(_)) as usize;
            made
        };
        match step(state, &mut make) {
            // Nobody else holds the state any more: the app is gone.
            Step::Wait(_) if std::sync::Arc::strong_count(&state.jobs) == 1 => break,
            Step::Wait(d) => std::thread::sleep(d),
            Step::Next => {}
            Step::End => break,
        }
    }
    if pictures > 0 {
        eprintln!("develop: {pictures} picks ready in the cache, {:.1?} after the first was picked", t.elapsed());
    }
}

/// Makes one photo; the last argument says whether a picture of so many bytes may be added.
type Make<'a> = dyn FnMut(&ToPrepare, &AtomicBool, &dyn Fn(u64) -> bool) -> Done + 'a;

/// One step of the worker: the first photo that waits, if nobody else needs the computer.
fn step(state: &AppState, make: &mut Make) -> Step {
    let q = &state.jobs.picks_queue;
    let (catalog, id) = {
        let mut q = q.lock();
        match q.waiting.front() {
            Some(first) => *first,
            None => {
                // Under the lock `queue` takes: a pick from now on starts another worker.
                q.working = false;
                return Step::End;
            }
        }
    };
    if let Some(wait) = q.to_wait() {
        return Step::Wait(wait.min(LOOK_AGAIN));
    }
    let done_with = |made: Option<u64>| {
        let mut q = q.lock();
        // Not by its place: it may have been unpicked, and picked again, meanwhile.
        let waited = q.waiting.iter().position(|p| *p == (catalog, id));
        if let Some(at) = waited {
            q.waiting.remove(at);
            q.made.retain(|m| m.photo != (catalog, id));
            q.made.extend(made.map(|bytes| Made { photo: (catalog, id), bytes, when: Instant::now() }));
        }
        Step::Next
    };
    let prep = session::prep_settings(state);
    let Some(photo) = crate::app::editing::to_prepare(state, catalog, id) else { return done_with(None) };
    // Still wanted, in a catalog that is still open: its flag is installed under that lock.
    let claimed = with_catalog_as(state, catalog, |c| {
        let on = c.get_setting(PICKS_KEY)?.as_deref() != Some("0");
        let wanted: bool =
            c.conn().query_row("SELECT EXISTS (SELECT 1 FROM photos WHERE id = ?1 AND pick_state = 'pick' AND trashed_at IS NULL)", [id], |r| r.get(0))?;
        Ok((on && wanted).then(|| state.jobs.picks.install_fresh()))
    });
    let Ok(Some(Ok(stop))) = claimed else { return done_with(None) };
    // The person may have come back before the flag was there to trip.
    if let Some(wait) = q.to_wait() {
        return Step::Wait(wait.min(LOOK_AGAIN));
    }
    let Some(_spare) = offline::Spare::begin(&stop) else { return Step::Wait(LOOK_AGAIN) };
    let room = |bytes: u64| {
        let mut q = q.lock();
        q.made.retain(|m| m.when.elapsed() < STALE);
        has_room(q.made.iter().map(|m| m.bytes), bytes, prep.cache_budget_bytes)
    };
    match make(&photo, &stop, &room) {
        Done::Stopped => Step::Wait(LOOK_AGAIN),
        Done::Picture(bytes) => done_with(Some(bytes)),
        Done::NoPicture => done_with(None),
    }
}

/// Whether a picture of `next` bytes may join the picks that wait in a cache of `budget` bytes.
fn has_room(made: impl Iterator<Item = u64>, next: u64, budget: u64) -> bool {
    made.sum::<u64>() + next <= budget / 4 * 3
}

/// Make the draft of `photo`, and its picture where that is quick and there is room for it.
fn make(state: &AppState, root: &Path, photo: &ToPrepare, stop: &AtomicBool, room: &dyn Fn(u64) -> bool) -> Done {
    let prep = session::prep_settings(state);
    let budget = prep.cache_budget_bytes;
    if budget == 0 {
        return Done::NoPicture; // nothing made here would be kept
    }
    let stopped = || stop.load(Ordering::Relaxed);
    let t = Instant::now();
    let Some(settings) = Want::for_open(photo.record.as_deref(), prep.new_engine).drafted() else { return Done::NoPicture };
    let Some(draft) = session::drafted(root, &photo.path, &settings, photo.look.as_deref(), stop, budget) else {
        return if stopped() { Done::Stopped } else { Done::NoPicture };
    };
    if draft.wrote {
        session::trim(root, &prep);
    }
    let on_battery = on_battery(Path::new("/sys/class/power_supply"));
    let crate::raw::RawSupport::Supported(frame) = crate::raw::probe(&photo.path) else { return Done::NoPicture };
    let pixels = frame.width as u64 * frame.height as u64;
    let bring = || {
        if !on_battery {
            engine3::bring(root, &photo.path, &settings, pixels, stop, budget);
        }
    };
    if let Some(bytes) = engine3::cached_bytes(root, &photo.path, &settings) {
        bring();
        return Done::Picture(bytes);
    }
    // Three half floats a pixel; the clip map adds a fiftieth.
    if !engine3::worth_picking() || on_battery || !room(pixels * 6) {
        return Done::NoPicture;
    }
    // The develop takes what the draft was made from, once; the draft itself is not needed.
    let unpacked = Mutex::new(draft.unpacked);
    drop(draft.image);
    let read = |file: &Path, abort: &AtomicBool, revision: u32| match unpacked.lock().ok().and_then(|mut u| u.take()) {
        Some(raw) => Ok(raw),
        None => crate::raw::decode_mosaic(file, abort, revision),
    };
    match engine3::fill(root, &photo.path, &settings, stop, budget, &read) {
        Ok(()) => {
            bring();
            eprintln!("develop: pick {} made ahead in {:.2?}", photo.photo_id, t.elapsed());
            engine3::cached_bytes(root, &photo.path, &settings).map_or(Done::NoPicture, Done::Picture)
        }
        Err(_) if stopped() => Done::Stopped,
        Err(e) => {
            eprintln!("develop: pick {} not made ahead: {e}", photo.photo_id);
            Done::NoPicture
        }
    }
}

/// Whether the computer runs on its battery, by what Linux says in `supplies`. A mouse's or a
/// headset's battery (`scope` Device) does not count; where nothing is said, it does not.
fn on_battery(supplies: &Path) -> bool {
    std::fs::read_dir(supplies).into_iter().flatten().flatten().any(|supply| {
        let says = |what: &str, word: &str| std::fs::read_to_string(supply.path().join(what)).is_ok_and(|s| s.trim() == word);
        says("type", "Battery") && says("status", "Discharging") && !says("scope", "Device")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::catalog_identity;
    use crate::catalog::{Catalog, CullingMark, PickState};
    use crate::test_support::TestTmpDir;

    /// An app with `n` RAW files, all picks.
    fn app(dir: &TestTmpDir, name: &str, n: usize) -> (AppState, CatalogIdentity, Vec<i64>) {
        let state = AppState::default();
        let (from, ids) = open(&state, dir, name, n);
        (state, from, ids)
    }

    /// Open another catalog in `state`, as a switch does.
    fn open(state: &AppState, dir: &TestTmpDir, name: &str, n: usize) -> (CatalogIdentity, Vec<i64>) {
        let root = dir.join(name);
        std::fs::create_dir_all(&root).unwrap();
        let c = Catalog::open(&root.join("t.chairphoto"), &root).unwrap();
        let ids: Vec<i64> = (0..n)
            .map(|i| {
                let file = root.join(format!("p{i}.ARW"));
                std::fs::write(&file, b"raw").unwrap();
                c.upsert_photo(&file, None, 0, 3).unwrap().id
            })
            .collect();
        c.mark_photos(&ids.iter().map(|&i| (i, CullingMark::Pick(PickState::Pick))).collect::<Vec<_>>()).unwrap();
        *state.catalog.lock().unwrap() = Some(c);
        (catalog_identity(state).unwrap(), ids)
    }

    /// Queue `ids`, with no worker started for it.
    fn pick(state: &AppState, from: CatalogIdentity, ids: &[i64]) {
        queue(state, from, &ids.iter().map(|&i| (i, true)).collect::<Vec<_>>());
    }

    /// Step until the queue is empty; what `make` was asked for.
    fn run(state: &AppState, mut make: impl FnMut(i64, &AtomicBool, &dyn Fn(u64) -> bool) -> Done) -> Vec<i64> {
        let mut asked = Vec::new();
        for _ in 0..200 {
            let step = step(state, &mut |p: &ToPrepare, stop: &AtomicBool, room: &dyn Fn(u64) -> bool| {
                asked.push(p.photo_id);
                make(p.photo_id, stop, room)
            });
            match step {
                Step::End => return asked,
                Step::Wait(_) => std::thread::sleep(Duration::from_millis(5)),
                Step::Next => {}
            }
        }
        panic!("the queue never ended: {asked:?}");
    }

    #[test]
    fn picks_are_made_once_each_in_the_order_they_were_picked() {
        let _serial = crate::develop::serial();
        let dir = TestTmpDir::new("picks-order");
        let (state, from, ids) = app(&dir, "a", 4);
        assert!(queue(&state, from, &[(ids[2], true), (ids[0], true), (ids[2], true)]), "the first picks start a worker");
        assert!(!queue(&state, from, &[(ids[1], true), (ids[3], true)]), "the next ones find it running");
        // Taken back before its turn; another is no pick in the catalog, or is in the trash.
        queue(&state, from, &[(ids[0], false)]);
        with_catalog_as(&state, from, |c| c.mark_photos(&[(ids[1], CullingMark::Pick(PickState::None))])).unwrap();
        assert_eq!(run(&state, |_, _, _| Done::Picture(5)), [ids[2], ids[3]]);
        assert!(queue(&state, from, &[(ids[0], true)]), "a worker that ended is started again");
        with_catalog_as(&state, from, |c| Ok(c.conn().execute("UPDATE photos SET trashed_at = 1", [])?)).unwrap();
        assert!(run(&state, |_, _, _| Done::Picture(5)).is_empty(), "not from the trash");
    }

    /// Nothing starts until the person pauses, and what runs is stopped by their next key and
    /// then begun again, before the photos behind it.
    #[test]
    fn the_person_comes_first() {
        let _serial = crate::develop::serial();
        let dir = TestTmpDir::new("picks-person");
        let (state, from, ids) = app(&dir, "a", 2);
        pick(&state, from, &ids);
        person_active(&state);
        assert!(matches!(step(&state, &mut |_: &ToPrepare, _: &AtomicBool, _: &dyn Fn(u64) -> bool| panic!("not yet")), Step::Wait(_)));
        let back = |ago: Duration| state.jobs.picks_queue.lock().last_active = Instant::now().checked_sub(ago);
        back(PAUSE);
        let mut keys = 0;
        let asked = run(&state, |_, stop, _| {
            assert!(!stop.load(Ordering::Relaxed));
            keys += 1;
            if keys == 1 {
                person_active(&state);
                assert!(stop.load(Ordering::Relaxed), "told to stop at once");
                back(PAUSE);
                return Done::Stopped;
            }
            Done::NoPicture
        });
        assert_eq!(asked, [ids[0], ids[0], ids[1]]);
    }

    /// A Darkroom worker, and a render outside it, stop a pick; none starts beside them.
    #[test]
    fn everybody_else_who_develops_comes_first() {
        let _serial = crate::develop::serial();
        let dir = TestTmpDir::new("picks-others");
        let (state, from, ids) = app(&dir, "a", 1);
        pick(&state, from, &ids);
        let works = offline::SessionWorks::begin();
        assert_eq!(step(&state, &mut |_: &ToPrepare, _: &AtomicBool, _: &dyn Fn(u64) -> bool| panic!("beside the Darkroom")), Step::Wait(LOOK_AGAIN));
        drop(works);
        let mut works = None;
        let asked = run(&state, |_, stop, _| match works.take() {
            None => {
                works = Some(offline::SessionWorks::begin());
                assert!(stop.load(Ordering::Relaxed), "told to stop at once");
                drop(works.take());
                works = Some(offline::SessionWorks::begin());
                drop(works.take());
                Done::NoPicture
            }
            Some(_) => unreachable!(),
        });
        assert_eq!(asked, ids);
    }

    /// Another catalog with the same ids: a switch stops the pick being made, and what waited
    /// for the old catalog is never looked up in the new one.
    #[test]
    fn a_catalog_switch_drops_the_picks_of_the_old_one() {
        let _serial = crate::develop::serial();
        let dir = TestTmpDir::new("picks-switch");
        let (state, from, ids) = app(&dir, "a", 3);
        pick(&state, from, &ids);
        let mut new = None;
        let asked = run(&state, |_, stop, _| {
            assert!(new.is_none(), "a photo of the old catalog after the switch");
            state.jobs.lock_for_publish().unwrap().trip_and_replace_all();
            assert!(stop.load(Ordering::Relaxed), "the switch trips it");
            new = Some(open(&state, &dir, "b", 3));
            Done::Stopped
        });
        assert_eq!(asked, [ids[0]]);
        let (from, same) = new.unwrap();
        assert_eq!(same, ids, "the ids collide");
        pick(&state, from, &same[1..]);
        assert_eq!(run(&state, |_, _, _| Done::NoPicture), &ids[1..]);
    }

    /// Picks nobody has opened yet are not pushed out of the cache by later ones; one that is
    /// opened, or is no pick any more, makes room.
    #[test]
    fn waiting_picks_keep_their_room() {
        let _serial = crate::develop::serial();
        assert!(has_room([30, 30].into_iter(), 15, 100));
        assert!(!has_room([30, 30].into_iter(), 16, 100));
        let dir = TestTmpDir::new("picks-room");
        let (state, from, ids) = app(&dir, "a", 5);
        with_catalog_as(&state, from, |c| c.set_setting(cache::BUDGET_KEY, "4")).unwrap();
        const GB: u64 = 1 << 30;
        let fits = |state: &AppState, ids: &[i64]| {
            pick(state, from, ids);
            let mut fitted = Vec::new();
            run(state, |id, _, room| {
                if room(GB) {
                    fitted.push(id);
                    return Done::Picture(GB);
                }
                Done::NoPicture
            });
            fitted
        };
        assert_eq!(fits(&state, &ids), &ids[..3], "three quarters of it");
        state.jobs.picks_queue.opened(from, ids[0]);
        queue(&state, from, &[(ids[1], false)]);
        assert_eq!(fits(&state, &ids[3..]), &ids[3..]);
    }

    /// Off in Preferences, nothing is made.
    #[test]
    fn it_can_be_turned_off() {
        let _serial = crate::develop::serial();
        let dir = TestTmpDir::new("picks-off");
        let (state, from, ids) = app(&dir, "a", 2);
        with_catalog_as(&state, from, |c| c.set_setting(PICKS_KEY, "0")).unwrap();
        pick(&state, from, &ids);
        assert!(run(&state, |_, _, _| Done::NoPicture).is_empty());
    }

    /// The worker itself, with files no decoder takes: it ends, and a later pick starts another.
    #[test]
    fn the_worker_ends_and_can_be_started_again() {
        let _serial = crate::develop::serial();
        let _cache = crate::thumbnails::tests::test_lock();
        let dir = TestTmpDir::new("picks-worker");
        std::env::set_var("XDG_CACHE_HOME", dir.join("cache"));
        let (state, from, ids) = app(&dir, "a", 2);
        for id in &ids {
            changed(&state, from, &[(*id, true)]);
            let t = Instant::now();
            while state.jobs.picks_queue.lock().working {
                assert!(t.elapsed() < Duration::from_secs(20), "it never ended");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(state.jobs.picks_queue.lock().waiting.is_empty());
        }
    }

    #[test]
    fn only_the_computers_own_battery_counts() {
        let dir = TestTmpDir::new("picks-battery");
        let supply = |name: &str, files: &[(&str, &str)]| {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            for (file, says) in files {
                std::fs::write(dir.join(name).join(file), format!("{says}\n")).unwrap();
            }
        };
        assert!(!on_battery(&dir.join("none")), "a computer that says nothing");
        supply("AC", &[("type", "Mains")]);
        supply("mouse", &[("type", "Battery"), ("status", "Discharging"), ("scope", "Device")]);
        supply("BAT0", &[("type", "Battery"), ("status", "Charging")]);
        assert!(!on_battery(&dir.join("")));
        supply("BAT0", &[("status", "Discharging")]);
        assert!(on_battery(&dir.join("")));
    }
}

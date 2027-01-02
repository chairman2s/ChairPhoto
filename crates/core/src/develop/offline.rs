//! Working images for renders outside the Develop session (docs/plans/raw-foundation,
//! slice 5): an engine-2 or engine-3 version on the Library loupe, a cover thumbnail, a render the
//! session did not ask for. Such a record means "this RAW through this pipeline", so
//! without the session's image it is rendered from one loaded here — never from the
//! camera preview.
//!
//! Bounded: the session's own image is used when it holds the photo; otherwise one image
//! is loaded at a time (the slot's lock serializes loads) from the `.rawf` cache or the
//! decoder, and only the most recent is kept — for [`KEEP`], so the loupe's zoom render
//! right after its fit render does not load again. Its token carries a generation with the
//! top bit set, so it never names a session image, and a fresh one per load, so the
//! framed-base cache can never serve a previous file's pixels.
//!
//! A first engine-3 develop can take minutes, so it runs outside the slot's lock, one at a time
//! (`DEVELOPING`), and the image pool has another worker meanwhile.
//! The photo open in the Darkroom goes first: while the session loads one, an engine-3
//! develop started here is stopped, and begun again afterwards ([`SessionLoad`]).
//! Last of all come the person's picks made ahead (`super::picks`): they start only while
//! nobody else has anything to develop, and stop for everyone ([`Spare`]).
//!
//! Lock order: `DEVELOPING`, `SLOT`. The session lookup (`RESIDENT`, a leaf) happens before this slot is taken,
//! never under it.

use super::{with_resident, For, Want};
use crate::app::CatalogIdentity;
use crate::plugins::edit::{SourceToken, WorkingImage};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, TryLockError};
use std::time::Duration;

/// How long the last offline image stays after its load.
pub const KEEP: Duration = Duration::from_secs(60);
const OFFLINE_GENERATION: u64 = 1 << 63;

struct Offline {
    key: super::cache::CacheKey,
    /// The catalog `photo_id` belongs to (#259): the slot answers only that catalog's photo.
    catalog: CatalogIdentity,
    photo_id: i64,
    token: SourceToken,
    image: Arc<WorkingImage>,
}

impl Offline {
    fn answers(&self, catalog: CatalogIdentity, photo_id: i64, key: &super::cache::CacheKey, want: &Want, what: For) -> Option<(SourceToken, Arc<WorkingImage>)> {
        (self.catalog == catalog && self.photo_id == photo_id && &self.key == key && want.fits(&self.image) && what.takes(&self.image))
            .then(|| (self.token.clone(), self.image.clone()))
    }
}

static SLOT: Mutex<Option<Offline>> = Mutex::new(None);
static NEXT: AtomicU64 = AtomicU64::new(0);
/// Held by the one engine-3 develop that runs here; taken before `SLOT`.
static DEVELOPING: Mutex<()> = Mutex::new(());
/// Counts [`clear`]s: a load that one overtook is handed out but not kept.
static CLEARED: AtomicU64 = AtomicU64::new(0);

/// Who may develop: the session's loads now running, and the stop flag of the develop here.
struct Develops {
    session: usize,
    here: Option<Arc<AtomicBool>>,
    /// Darkroom workers that are not done yet, what they make ahead included.
    workers: usize,
    /// The stop flag of the pick being made ahead.
    spare: Option<Arc<AtomicBool>>,
}

impl Develops {
    fn stop_the_spare(&self) {
        if let Some(stop) = &self.spare {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

static DEVELOPS: (Mutex<Develops>, Condvar) = (Mutex::new(Develops { session: 0, here: None, workers: 0, spare: None }), Condvar::new());

fn develops() -> std::sync::MutexGuard<'static, Develops> {
    DEVELOPS.0.lock().unwrap_or_else(|e| e.into_inner())
}

/// Held by the session while it loads the open photo.
pub(super) struct SessionLoad(());

impl SessionLoad {
    pub(super) fn begin() -> SessionLoad {
        let mut d = develops();
        d.session += 1;
        if let Some(stop) = &d.here {
            stop.store(true, Ordering::Relaxed);
        }
        SessionLoad(())
    }
}

impl Drop for SessionLoad {
    fn drop(&mut self) {
        develops().session -= 1;
        DEVELOPS.1.notify_all();
    }
}

/// Held by a Darkroom worker from its start to its end.
pub(super) struct SessionWorks(());

impl SessionWorks {
    pub(super) fn begin() -> SessionWorks {
        let mut d = develops();
        d.workers += 1;
        d.stop_the_spare();
        SessionWorks(())
    }
}

impl Drop for SessionWorks {
    fn drop(&mut self) {
        develops().workers -= 1;
    }
}

/// Held while a pick is made ahead, which whoever comes meanwhile stops.
pub(super) struct Spare(());

impl Spare {
    /// `None` while somebody else has something to develop. One at a time.
    pub(super) fn begin(stop: &Arc<AtomicBool>) -> Option<Spare> {
        let mut d = develops();
        if d.session > 0 || d.workers > 0 || d.here.is_some() || d.spare.is_some() {
            return None;
        }
        d.spare = Some(stop.clone());
        Some(Spare(()))
    }
}

impl Drop for Spare {
    fn drop(&mut self) {
        develops().spare = None;
    }
}

/// Run `develop` when no session load runs, again whenever one stopped it.
fn after_the_session<T>(mut develop: impl FnMut(&AtomicBool) -> Result<T, String>) -> Result<T, String> {
    loop {
        let stop = Arc::new(AtomicBool::new(false));
        {
            let waited = DEVELOPS.1.wait_while(develops(), |d| d.session > 0);
            let mut d = waited.unwrap_or_else(|e| e.into_inner());
            d.here = Some(stop.clone());
            d.stop_the_spare();
        }
        let got = develop(&stop);
        develops().here = None;
        if got.is_ok() || !stop.load(Ordering::Relaxed) {
            return got;
        }
    }
}

/// The working image to render `photo_id` of `catalog` (at `path`) from outside the
/// session: the session's when it holds that catalog's photo, else the kept offline image
/// when it is that photo's file as it is on disk now, else a fresh load (which first drops
/// the previous offline image). Both lookups match the catalog as well as the id (#259), so
/// another catalog's photo with this id is never reused for it; both also match `want`, so
/// one engine's image is never reused for the other's record, and `what`, so nothing a graphics
/// card drew ends in a file.
pub fn working_image_for(
    what: For,
    catalog: CatalogIdentity,
    photo_id: i64,
    path: &Path,
    want: &Want,
    cache_budget_bytes: u64,
) -> Result<(SourceToken, Arc<WorkingImage>), String> {
    let key = || super::cache::CacheKey::for_file(path).ok_or_else(|| format!("cannot read {}", path.display()));
    let load = |stop: &AtomicBool| super::session::load_image_for(what, path, want, stop, cache_budget_bytes);
    if would_develop(what, catalog, photo_id, path, want) {
        // Minutes, maybe: not under the slot's lock, which quick loads need meanwhile.
        return crate::image_pool::while_waiting(|| {
            let _one = DEVELOPING.lock().unwrap_or_else(|e| e.into_inner());
            if !would_develop(what, catalog, photo_id, path, want) {
                return working_image_for(what, catalog, photo_id, path, want, cache_budget_bytes); // made meanwhile
            }
            let (key, cleared, t) = (key()?, CLEARED.load(Ordering::Relaxed), std::time::Instant::now());
            let (image, from) = after_the_session(load)?;
            let mut slot = SLOT.lock().unwrap_or_else(|e| e.into_inner());
            Ok(keep(&mut slot, key, catalog, photo_id, image, from, t, cleared))
        });
    }
    if let Some(found) = with_resident(|r| r.find_photo(catalog, photo_id, want, what)) {
        return Ok(found);
    }
    let key = key()?;
    let mut slot = SLOT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(found) = slot.as_ref().and_then(|o| o.answers(catalog, photo_id, &key, want, what)) {
        return Ok(found);
    }
    *slot = None; // one offline image in memory at a time, even while the next loads
    let (cleared, t) = (CLEARED.load(Ordering::Relaxed), std::time::Instant::now());
    let (image, from) = load(&AtomicBool::new(false))?;
    Ok(keep(&mut slot, key, catalog, photo_id, image, from, t, cleared))
}

/// Whether [`working_image_for`] would have to develop the file with engine 3, which can take
/// minutes: its image is neither in memory nor in the cache.
pub fn would_develop(what: For, catalog: CatalogIdentity, photo_id: i64, path: &Path, want: &Want) -> bool {
    let Some(settings) = want.engine3() else { return false };
    if super::engine3::cached(&super::cache::root(), path, &settings, what) || with_resident(|r| r.find_photo(catalog, photo_id, want, what)).is_some() {
        return false;
    }
    let Some(key) = super::cache::CacheKey::for_file(path) else { return false };
    let slot = SLOT.lock().unwrap_or_else(|e| e.into_inner());
    slot.as_ref().and_then(|o| o.answers(catalog, photo_id, &key, want, what)).is_none()
}

/// Keep a loaded image in the slot, unless a [`clear`] overtook its load.
#[allow(clippy::too_many_arguments)]
fn keep(
    slot: &mut Option<Offline>,
    key: super::cache::CacheKey,
    catalog: CatalogIdentity,
    photo_id: i64,
    image: WorkingImage,
    from: &str,
    since: std::time::Instant,
    cleared: u64,
) -> (SourceToken, Arc<WorkingImage>) {
    let image = Arc::new(image);
    let token = SourceToken::Working { photo_id, generation: OFFLINE_GENERATION | NEXT.fetch_add(1, Ordering::Relaxed) };
    eprintln!("develop: offline working image for photo {photo_id} from {from} in {:.2?}", since.elapsed());
    if CLEARED.load(Ordering::Relaxed) == cleared {
        *slot = Some(Offline { key, catalog, photo_id, token: token.clone(), image: image.clone() });
        let mine = token.clone();
        let _ = std::thread::Builder::new().name("develop-offline-expiry".into()).spawn(move || {
            std::thread::sleep(KEEP);
            expire(&mine);
        });
    }
    (token, image)
}

/// Drop the offline image if it is still the one `token` names.
fn expire(token: &SourceToken) {
    let mut slot = SLOT.lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().is_some_and(|o| &o.token == token) {
        *slot = None;
    }
}

/// Drop the offline image (an ownership change in Develop, a catalog switch). Never waits for
/// a load, which can take minutes: that one is then not kept.
pub fn clear() {
    CLEARED.fetch_add(1, Ordering::Relaxed);
    match SLOT.try_lock() {
        Ok(mut slot) => *slot = None,
        Err(TryLockError::Poisoned(e)) => *e.into_inner() = None,
        Err(TryLockError::WouldBlock) => {}
    }
}

/// Whether an offline image is held (tests).
#[cfg(test)]
pub fn held() -> Option<SourceToken> {
    SLOT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|o| o.token.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Darkroom's photo first: its load stops a develop here, which begins again once the
    /// session is done; one that fails by itself is not repeated.
    #[test]
    fn a_develop_here_gives_way_to_the_sessions() {
        let _serial = serial();
        let mut runs = 0;
        let mut session = None;
        let got = after_the_session(|stop| {
            runs += 1;
            if runs == 1 {
                assert!(!stop.load(Ordering::Relaxed));
                let load = SessionLoad::begin();
                assert!(stop.load(Ordering::Relaxed), "told to stop at once");
                session = Some(std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(60));
                    drop(load);
                }));
                return Err("decode aborted".into());
            }
            assert_eq!(develops().session, 0, "not before the session is done");
            Ok(runs)
        });
        session.unwrap().join().unwrap();
        assert_eq!(got, Ok(2));
        let mut runs = 0;
        let failed: Result<(), String> = after_the_session(|_| {
            runs += 1;
            Err("no such file".into())
        });
        assert_eq!((failed.unwrap_err().as_str(), runs), ("no such file", 1));
    }

    /// An engine-3 image that is nowhere yet is known to need a develop; a cover does not
    /// start one, and engine 2, or an image in memory, never needs one.
    #[test]
    fn a_first_develop_is_foreseen_and_no_thumbnail_starts_it() {
        let _serial = serial();
        let _cache = crate::thumbnails::tests::test_lock();
        crate::develop::release_all();
        let dir = crate::test_support::TestTmpDir::new("develop-offline-foreseen");
        std::env::set_var("XDG_CACHE_HOME", dir.join("cache"));
        let file = dir.join("x.ARW");
        std::fs::write(&file, b"not a raw file").unwrap();
        let settings = super::super::engine3::new_settings();
        let want = Want::Engine3(settings.clone());
        assert!(would_develop(For::File, cat(), 7, &file, &want));
        assert!(!would_develop(For::File, cat(), 7, &file, &Want::Engine2));
        let json = serde_json::json!({ "engine": 3, "raw": settings }).to_string();
        let e = crate::plugins::edit::cover::cover_thumb(&file, cat(), 7, &json).unwrap_err();
        assert!(e.contains("not been made"), "{e}");

        // The open photo as a graphics card drew it, then as the processor did.
        for on_card in [true, false] {
            let mut image = Arc::into_inner(test_image(4, 4)).unwrap();
            let clipped = Arc::new(crate::plugins::edit::ClipMap { bits: vec![0; 2] });
            image.made_by = crate::plugins::edit::MadeBy::Engine3 { settings: settings.clone(), clipped, no_sharpening: false, on_card };
            let token = SourceToken::Working { photo_id: 7, generation: 3 };
            assert!(with_resident(|r| r.insert(cat(), token, Arc::new(image))));
            assert!(!would_develop(For::Screen, cat(), 7, &file, &want));
            assert_eq!(would_develop(For::File, cat(), 7, &file, &want), on_card, "a file is the processor's");
            crate::develop::release_all();
        }
        crate::develop::release_all();
    }

    /// Closing the Darkroom does not wait for a load that runs here.
    #[test]
    fn clearing_does_not_wait_for_a_load() {
        let _serial = serial();
        let before = CLEARED.load(Ordering::Relaxed);
        let loading = SLOT.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        drop(loading);
        assert!(CLEARED.load(Ordering::Relaxed) > before);
    }
    use crate::develop::{serial, test_image};

    /// The catalog the tests' photos belong to.
    fn cat() -> CatalogIdentity {
        CatalogIdentity::unopened(1)
    }

    /// #259: another catalog's photo with the same id is not this one — neither the session's
    /// image of it nor the kept offline image is reused; a load is attempted instead (here it
    /// fails: the path is not a RAW).
    #[test]
    fn another_catalogs_image_of_the_same_id_is_never_reused() {
        let _serial = serial();
        crate::develop::release_all();
        let other = CatalogIdentity::unopened(2);
        let session = SourceToken::Working { photo_id: 7, generation: 3 };
        assert!(with_resident(|r| r.insert(other, session.clone(), test_image(4, 4))));
        assert!(working_image_for(For::File, cat(), 7, Path::new("/nonexistent/x.arw"), &Want::Engine2, 0).is_err(), "not the other catalog's session image");
        crate::develop::release_all();

        // The same file, kept for the other catalog's photo 7. The load it falls to reads the
        // decode cache, so the cache is this test's own.
        let _cache = crate::thumbnails::tests::test_lock();
        let dir = crate::test_support::TestTmpDir::new("develop-offline-catalog");
        std::env::set_var("XDG_CACHE_HOME", dir.join("cache"));
        let file = dir.join("x.ARW");
        std::fs::write(&file, b"not a raw file").unwrap();
        let key = super::super::cache::CacheKey::for_file(&file).unwrap();
        let kept = SourceToken::Working { photo_id: 7, generation: OFFLINE_GENERATION | 902 };
        *SLOT.lock().unwrap() = Some(Offline { key, catalog: other, photo_id: 7, token: kept.clone(), image: test_image(2, 2) });
        match working_image_for(For::File, cat(), 7, &file, &Want::Engine2, 0) {
            Ok((t, _)) => panic!("reused {t:?}, the other catalog's offline image"),
            Err(_) => assert!(held().is_none(), "the other catalog's image was dropped for the load"),
        }
    }

    #[test]
    fn the_sessions_image_is_used_and_nothing_is_loaded() {
        let _serial = serial();
        crate::develop::release_all();
        let token = SourceToken::Working { photo_id: 7, generation: 3 };
        assert!(with_resident(|r| r.insert(cat(), token.clone(), test_image(4, 4))));
        // A path that does not exist: had it tried to load, this would be an error.
        let (t, _) = working_image_for(For::File, cat(), 7, Path::new("/nonexistent/x.arw"), &Want::Engine2, 0).unwrap();
        assert_eq!(t, token);
        assert!(held().is_none());
        crate::develop::release_all();
    }

    #[test]
    fn a_missing_file_is_an_error_and_holds_nothing() {
        let _serial = serial();
        crate::develop::release_all();
        assert!(working_image_for(For::File, cat(), 8, Path::new("/nonexistent/y.arw"), &Want::Engine2, 0).is_err());
        assert!(held().is_none());
    }

    #[test]
    fn expiry_drops_only_the_image_it_names() {
        let _serial = serial();
        clear();
        let key = super::super::cache::CacheKey::for_file(Path::new("/")).unwrap();
        let a = SourceToken::Working { photo_id: 1, generation: OFFLINE_GENERATION | 900 };
        let b = SourceToken::Working { photo_id: 1, generation: OFFLINE_GENERATION | 901 };
        *SLOT.lock().unwrap() = Some(Offline { key, catalog: cat(), photo_id: 1, token: b.clone(), image: test_image(2, 2) });
        expire(&a); // an older load's timer
        assert_eq!(held(), Some(b.clone()));
        expire(&b);
        assert!(held().is_none());
    }

    /// With a real RAW (`CHAIRPHOTO_RAW_FIXTURE`): the second request reuses the first load.
    #[test]
    fn a_second_render_reuses_the_loaded_image() {
        let Ok(fixture) = std::env::var("CHAIRPHOTO_RAW_FIXTURE") else {
            println!("SKIPPED: a_second_render_reuses_the_loaded_image — set CHAIRPHOTO_RAW_FIXTURE");
            return;
        };
        let _serial = serial();
        crate::develop::release_all();
        let p = Path::new(&fixture);
        let (t1, i1) = working_image_for(For::File, cat(), 9, p, &Want::Engine2, 0).unwrap();
        let (t2, i2) = working_image_for(For::File, cat(), 9, p, &Want::Engine2, 0).unwrap();
        assert_eq!(t1, t2);
        assert!(Arc::ptr_eq(&i1, &i2));
        clear();
    }
}

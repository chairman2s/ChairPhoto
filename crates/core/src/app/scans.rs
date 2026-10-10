//! Folder scans and card import — the bodies the GPUI app runs for Import ▾.
//!
//! Every function here **blocks** (walks, copies, SQLite on a secondary connection): run it
//! on a worker, never a UI thread. Progress goes out through `state`'s event sink —
//! `scan:progress` for scans, `import:progress` for the copy off a card.
//!
//! Scans run two-phase (I6): Phase A inserts rows fast so the grid populates, then returns
//! the Phase B [`EnrichJob`] for the caller to run on its own worker. Both honour the scan
//! generation installed by `begin_scan_generation`, so a catalog switch or a second scan
//! stops the previous one before it can write to a torn-down catalog.
//!
//! A card import owns the **import** generation (`JobRegistry::import`): a newer import,
//! [`cancel_import`] and a catalog switch each trip it, and the import then stops before its
//! next file and does not index what it copied into a catalog it no longer owns.

use super::catalogs::{send_scan_done, EnrichJob};
use super::{begin_scan_generation, AppState, CoreEvent, EventSink, ImportProgress};
use crate::catalog::Catalog;
use crate::scanner::{PendingEnrich, ScanProgress, ScanResult};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// A Phase A body: given a secondary connection, the scan generation's flag and a progress
/// sink, walk and insert, and hand Phase B its work.
pub type PhaseA<'a> =
    dyn FnOnce(&Catalog, &AtomicBool, &dyn Fn(ScanProgress)) -> Result<(ScanResult, PendingEnrich), String> + 'a;

/// Run a two-phase scan's Phase A and return its result with the Phase B job to run next.
///
/// Under one brief catalog lock, reads the catalog path and root and starts a fresh scan
/// generation (tripping any earlier scan, including a still-running detached Phase B), and
/// runs Phase A on
/// its own secondary connection so the shared one keeps serving reads. A Phase A failure
/// sends the terminal `scan:progress {phase:"done"}` itself, so a progress indicator always
/// clears. Stale queue rows a previous aborted Phase B left behind are merged into this
/// scan's Phase B (I6d), so a rescan drains them without re-walking.
pub fn scan_two_phase(state: &AppState, phase_a: Box<PhaseA<'_>>) -> Result<(ScanResult, EnrichJob), String> {
    scan_two_phase_as(state, None, phase_a)
}

/// [`scan_two_phase`], with `expected`: only into that catalog. The identity is checked
/// **before** the generation is installed, both under one catalog lock hold (lock order
/// catalog → scan abort, `app::jobs`). So a request bound to a catalog that is no longer
/// open fails closed with `CATALOG_CHANGED` without tripping the open catalog's scan, and a
/// switch, which takes the catalog lock first, lands either before both (refused) or after
/// both (and trips this scan).
fn scan_two_phase_as(
    state: &AppState,
    expected: Option<super::CatalogIdentity>,
    phase_a: Box<PhaseA<'_>>,
) -> Result<(ScanResult, EnrichJob), String> {
    let (path, root, abort) = {
        let guard = state.catalog.lock().map_err(|e| e.to_string())?;
        let catalog = guard.as_ref().ok_or("No catalog is open")?;
        if expected.is_some_and(|e| !e.is(catalog)) {
            return Err(super::CATALOG_CHANGED.into());
        }
        let abort = begin_scan_generation(state)?;
        (catalog.db_path().to_path_buf(), catalog.root().to_path_buf(), abort)
    };
    let phase_a_out = Catalog::open_secondary(&path, &root).map_err(|e| e.to_string()).and_then(|scan_catalog| {
        let events = state.clone();
        let emit = move |p: ScanProgress| events.send(CoreEvent::ScanProgress(p));
        phase_a(&scan_catalog, &abort, &emit)
    });
    let (result, mut pending) = match phase_a_out {
        Ok(v) => v,
        Err(e) => {
            send_scan_done(state);
            return Err(e);
        }
    };
    // Best-effort: a failed load (e.g. the catalog closed mid-flight) enriches only what
    // Phase A produced.
    let stale = match state.catalog.lock() {
        Ok(guard) => match guard.as_ref() {
            Some(c) => c.load_pending_enrichment().unwrap_or_default(),
            None => Vec::new(),
        },
        Err(_) => Vec::new(),
    };
    pending.imported = crate::scanner::merge_stale_pending(pending.imported, stale);
    Ok((result, EnrichJob::after_scan(state.clone(), path, root, abort, pending)))
}

/// Rescan the whole library (the catalog root) in place.
pub fn rescan_library(state: &AppState) -> Result<(ScanResult, EnrichJob), String> {
    scan_two_phase(
        state,
        Box::new(|c, abort, progress| {
            // The root from the same connection as the scan (no re-root window).
            let root = c.root().to_path_buf();
            crate::scanner::scan_folder_phase_a(c, &root, abort, progress)
        }),
    )
}

/// Scan `folder` (recursively) into the open catalog. Read-only on photo files.
pub fn scan_folder(state: &AppState, folder: PathBuf) -> Result<(ScanResult, EnrichJob), String> {
    scan_two_phase(state, Box::new(move |c, abort, progress| crate::scanner::scan_folder_phase_a(c, &folder, abort, progress)))
}

/// Index an existing archive on a non-root volume in place — nothing is copied.
pub fn scan_nas_folder(state: &AppState, folder: PathBuf) -> Result<(ScanResult, EnrichJob), String> {
    scan_nas_folder_in(state, None, folder)
}

/// [`scan_nas_folder`] into the catalog `expected` names only; otherwise `CATALOG_CHANGED`.
pub fn scan_nas_folder_as(
    state: &AppState,
    expected: super::CatalogIdentity,
    folder: PathBuf,
) -> Result<(ScanResult, EnrichJob), String> {
    scan_nas_folder_in(state, Some(expected), folder)
}

fn scan_nas_folder_in(
    state: &AppState,
    expected: Option<super::CatalogIdentity>,
    folder: PathBuf,
) -> Result<(ScanResult, EnrichJob), String> {
    scan_two_phase_as(
        state,
        expected,
        Box::new(move |c, abort, progress| crate::scanner::scan_external_folder_phase_a(c, &folder, abort, progress)),
    )
}

/// The photos on a card/source folder, each flagged as a duplicate when the library already
/// holds it at its date-tree destination (the same name, size and capture, #246), or as
/// offloaded when its row's photo was offloaded (#231 F5) — as the copy will decide. Reads
/// the catalog on its own connection, never under the shared lock past the first read.
///
/// Claims the card-scan generation itself ([`claim_card_scan`]); a front end that wants to
/// Cancel it, or to follow its `card_scan:progress`, claims first and calls
/// [`list_card_photos_claimed`].
pub fn list_card_photos(state: &AppState, source: &Path) -> Result<Vec<crate::scanner::CardPhoto>, String> {
    let claim = claim_card_scan(state)?;
    list_card_photos_claimed(state, &claim, source)
}

/// A card scan's ownership: its generation of the card-scan abort flag, and the job id its
/// `card_scan:progress` events carry.
#[derive(Clone)]
pub struct CardScanClaim {
    pub abort: std::sync::Arc<AtomicBool>,
    pub job: u64,
}

/// Claim the card-scan generation: trip the running card scan (its exiftool is killed, its
/// result is never delivered), install a fresh flag and number the job. One abort lock, never
/// the catalog's — cheap enough for a UI thread, so a Cancel or a switch before the worker
/// starts still stops it.
pub fn claim_card_scan(state: &AppState) -> Result<CardScanClaim, String> {
    let (abort, job) = state.jobs.card_scan.install_fresh_numbered()?;
    Ok(CardScanClaim { abort, job })
}

/// Stop the running card scan. A no-op when none runs.
pub fn cancel_card_scan(state: &AppState) -> Result<(), String> {
    state.jobs.card_scan.trip()
}

/// [`list_card_photos`] under a claim the caller made ([`claim_card_scan`]). Streams
/// `card_scan:progress` for the claim's job and stops with
/// [`crate::scanner::CARD_SCAN_CANCELLED`] once the claim is tripped — including a scan that
/// finished in the instant it was superseded: a superseded scan returns no listing.
pub fn list_card_photos_claimed(
    state: &AppState,
    claim: &CardScanClaim,
    source: &Path,
) -> Result<Vec<crate::scanner::CardPhoto>, String> {
    let cancelled = || Err(crate::scanner::CARD_SCAN_CANCELLED.to_string());
    if claim.abort.load(Ordering::Relaxed) {
        return cancelled();
    }
    let (db_path, dest) = {
        let guard = state.catalog.lock().map_err(|e| e.to_string())?;
        let catalog = guard.as_ref().ok_or("No catalog is open")?;
        (catalog.db_path().to_path_buf(), catalog.root().to_path_buf())
    };
    let catalog = crate::catalog::Catalog::open_secondary(&db_path, &dest).map_err(|e| e.to_string())?;
    let job = claim.job;
    let listed = crate::scanner::list_card_photos_abortable(source, &dest, Some(&catalog), &claim.abort, &|phase, done, total| {
        if !claim.abort.load(Ordering::Relaxed) {
            state.send(CoreEvent::CardScanProgress(super::CardScanProgress {
                job,
                phase: phase.as_str().to_string(),
                done,
                total,
            }));
        }
    })?;
    if claim.abort.load(Ordering::Relaxed) {
        return cancelled();
    }
    Ok(listed)
}

/// What an import stopped by [`cancel_import`], a newer import or a catalog switch reports.
pub const IMPORT_CANCELLED: &str = "Import cancelled";

/// Import from a card: copy the supported images from `source` (only `selected`, by full
/// path, when given) into the library root under Year/Month/Day, index the copies into one
/// import batch labelled `name` (default: the source folder), and queue them for backup.
///
/// Claims the import generation first. The copy — the slow part, gigabytes — runs without
/// the catalog lock and streams `import:progress`; it stops before the next file once the
/// generation is tripped, and then the copies are **not** indexed: the error names how many
/// files are already in the library folder (a rescan picks them up; nothing is deleted). The
/// copy (for the names the catalog's rows hold, #247) and the index phase read and write
/// through a secondary connection to the catalog the import started against, and the import
/// ends with the terminal `scan:progress {phase:"done"}`.
pub fn ingest_from_card(
    state: &AppState,
    source: &Path,
    name: Option<&str>,
    selected: Option<std::collections::HashSet<String>>,
) -> Result<ScanResult, String> {
    let claim = claim_import(state)?;
    ingest_from_card_claimed(state, &claim, source, name, selected)
}

/// An import's ownership: its generation of the import abort flag, and the job id its
/// `import:progress` events carry.
#[derive(Clone)]
pub struct ImportClaim {
    pub abort: std::sync::Arc<AtomicBool>,
    pub job: u64,
}

/// Claim the import generation: trip the running import, install a fresh flag and number the
/// job. One abort lock, never the catalog's — cheap enough for a UI thread, which is the
/// point: a front end that claims when the user presses Import can cancel (or a switch can
/// trip) the import before its worker has even started, and knows the job id its progress
/// will carry before any arrives.
pub fn claim_import(state: &AppState) -> Result<ImportClaim, String> {
    let (abort, job) = state.jobs.import.install_fresh_numbered()?;
    Ok(ImportClaim { abort, job })
}

/// [`ingest_from_card`] under an import generation the caller already claimed
/// ([`claim_import`]). Already tripped: it copies nothing.
pub fn ingest_from_card_claimed(
    state: &AppState,
    claim: &ImportClaim,
    source: &Path,
    name: Option<&str>,
    selected: Option<std::collections::HashSet<String>>,
) -> Result<ScanResult, String> {
    ingest_claimed_with(state, claim, source, name, selected, &|| {}, &|_| {})
}

/// [`ingest_from_card_claimed`], calling `after_copy` once the copy finished un-cancelled and
/// before the import commits to indexing, and `after_indexed(n)` after each copy indexed —
/// where a test puts a Cancel.
fn ingest_claimed_with(
    state: &AppState,
    claim: &ImportClaim,
    source: &Path,
    name: Option<&str>,
    selected: Option<std::collections::HashSet<String>>,
    after_copy: &dyn Fn(),
    after_indexed: &dyn Fn(usize),
) -> Result<ScanResult, String> {
    let (abort, job) = (&*claim.abort, claim.job);
    if abort.load(Ordering::Relaxed) {
        return Err(cancelled_message(0));
    }
    let (db_path, dest) = {
        let guard = state.catalog.lock().map_err(|e| e.to_string())?;
        let catalog = guard.as_ref().ok_or("No catalog is open")?;
        (catalog.db_path().to_path_buf(), catalog.root().to_path_buf())
    };
    // The import's own connection to the catalog it started against, opened before the copy:
    // the copy reads the names its rows hold (#247), and the index phase writes through it.
    // A switch meanwhile never redirects either to the catalog opened since.
    let catalog = Catalog::open_secondary(&db_path, &dest).map_err(|e| e.to_string())?;
    let (result, copied, aborted) = {
        let events = state.clone();
        crate::scanner::copy_from_card_abortable(&catalog, source, &dest, selected.as_ref(), abort, move |done, total| {
            events.send(CoreEvent::ImportProgress(ImportProgress { job, done, total }))
        })?
    };
    if aborted || abort.load(Ordering::Relaxed) {
        return Err(cancelled_message(copied.len()));
    }
    after_copy();

    // Index the copies. A card import supersedes a running scan, as `run_blocking_scan`
    // always did, but only once it commits to indexing. The check of this import's flag and
    // the replacement of the scan generation happen under both locks
    // (`install_fresh_if_owner`), so an import cancelled after its copy never stops a
    // rescan's enrichment. The import flag is checked once more after that: a switch or
    // Cancel landing after the commit must not see these rows indexed. A tripped scan stays
    // tripped; its queued enrichment rows are drained by the next scan (I6d). The indexing
    // itself stops before its next copy once the flag trips (Cancel, a newer import, a
    // switch): what it indexed so far is committed whole, and the rest wait for a rescan
    // (`scanner::index_ingested_abortable`).
    let Some(_scan) = state.jobs.scan.install_fresh_if_owner(&state.jobs.import, abort)? else {
        return Err(cancelled_message(copied.len()));
    };
    let indexed = (|| {
        if abort.load(Ordering::Relaxed) {
            return Err(cancelled_message(copied.len()));
        }
        let total = copied.len();
        let indexed = crate::scanner::index_ingested_with(&catalog, &dest, source, copied, name, result, abort, after_indexed)?;
        if indexed.aborted() {
            return Err(cancelled_while_indexing(indexed.indexed, total));
        }
        Ok(indexed.result)
    })();
    send_scan_done(state);
    indexed
}

fn cancelled_message(copied: usize) -> String {
    if copied == 0 {
        format!("{IMPORT_CANCELLED} before any file was copied.")
    } else {
        format!(
            "{IMPORT_CANCELLED}: {copied} file{} already copied into the library folder \
             {} not indexed yet — Rescan library picks {} up.",
            if copied == 1 { "" } else { "s" },
            if copied == 1 { "is" } else { "are" },
            if copied == 1 { "it" } else { "them" },
        )
    }
}

/// What an import stopped during indexing reports: the copies indexed so far are in the
/// catalog, whole; the rest are in the library folder for the next rescan.
fn cancelled_while_indexing(indexed: usize, total: usize) -> String {
    let rest = total - indexed;
    format!(
        "{IMPORT_CANCELLED}: {indexed} of {total} copied files indexed; the other {rest} {} in the library folder, \
         not indexed yet — Rescan library picks {} up.",
        if rest == 1 { "is" } else { "are" },
        if rest == 1 { "it" } else { "them" },
    )
}

/// Stop the running card or bundle import before its next file. A no-op when none runs.
pub fn cancel_import(state: &AppState) -> Result<(), String> {
    state.jobs.import.trip()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::events::EventSink;
    use std::sync::{Arc, Mutex};

    /// Records every event's name, so a test can see the progress and the terminal signal.
    #[derive(Default)]
    struct Names(Mutex<Vec<String>>);

    impl EventSink for Names {
        fn send(&self, event: CoreEvent) {
            self.0.lock().unwrap().push(event.name().to_string());
        }
    }

    fn setup(tag: &str, files: usize) -> (crate::test_support::TestTmpDir, AppState, Arc<Names>, PathBuf) {
        let dir = crate::test_support::TestTmpDir::new(&format!("scans-{tag}"));
        let root = dir.join("library");
        let card = dir.join("card");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&card).unwrap();
        for i in 0..files {
            std::fs::write(card.join(format!("IMG_{i}.jpg")), format!("jpeg {i}")).unwrap();
        }
        let state = AppState::default();
        let names = Arc::new(Names::default());
        state.set_events(names.clone());
        *state.catalog.lock().unwrap() = Some(Catalog::open(&dir.join("c.chairphoto"), &root).unwrap());
        (dir, state, names, card)
    }

    fn photos(state: &AppState) -> usize {
        state.catalog.lock().unwrap().as_ref().unwrap().count_photos(&Default::default()).unwrap()
    }

    #[test]
    fn a_card_import_copies_indexes_and_reports_progress() {
        let (_dir, state, names, card) = setup("ingest", 3);
        let result = ingest_from_card(&state, &card, Some("Trip"), None).unwrap();
        assert_eq!((result.scanned, result.created), (3, 3));
        assert_eq!(photos(&state), 3);
        let names = names.0.lock().unwrap();
        assert_eq!(names.iter().filter(|n| *n == "import:progress").count(), 3);
        assert_eq!(names.last().map(String::as_str), Some("scan:progress"), "the terminal done");
    }

    // --- the card scan's ownership (#272) -------------------------------------------------

    /// A newer scan trips the older one, and so does Cancel: a tripped scan starts no chunk and
    /// returns the cancel error, never a listing — whatever it had read. The newest lists.
    #[test]
    fn a_superseded_or_cancelled_card_scan_returns_no_listing() {
        use crate::scanner::CARD_SCAN_CANCELLED;
        let (_dir, state, _names, card) = setup("card-scan-claims", 3);
        let older = claim_card_scan(&state).unwrap();
        let newer = claim_card_scan(&state).unwrap();
        assert!(newer.job > older.job, "ids follow the order of the starts");
        assert!(older.abort.load(Ordering::Relaxed), "the newer claim tripped the older");
        assert!(!newer.abort.load(Ordering::Relaxed));
        assert_eq!(list_card_photos_claimed(&state, &older, &card).unwrap_err(), CARD_SCAN_CANCELLED);

        let listed = list_card_photos_claimed(&state, &newer, &card).unwrap();
        assert_eq!(listed.len(), 3, "the newest scan lists the card");

        let cancelled = claim_card_scan(&state).unwrap();
        cancel_card_scan(&state).unwrap();
        assert!(cancelled.abort.load(Ordering::Relaxed));
        assert_eq!(list_card_photos_claimed(&state, &cancelled, &card).unwrap_err(), CARD_SCAN_CANCELLED);
        // Cancelling a scan does not stop an import: the families are separate.
        let import = claim_import(&state).unwrap();
        cancel_card_scan(&state).unwrap();
        assert!(!import.abort.load(Ordering::Relaxed));
    }

    /// The scan's progress carries its job id and walks finding, metadata, checking; a scan
    /// tripped while it checks (a Cancel, a newer scan) has read the whole card and still
    /// returns no listing and sends nothing after the trip.
    #[test]
    fn a_card_scan_streams_its_phases_and_a_trip_after_the_last_read_still_returns_nothing() {
        use crate::scanner::CARD_SCAN_CANCELLED;
        struct Events(Mutex<Vec<(u64, String)>>, Mutex<Option<AppState>>);
        impl EventSink for Events {
            fn send(&self, event: CoreEvent) {
                let CoreEvent::CardScanProgress(p) = event else { return };
                self.0.lock().unwrap().push((p.job, p.phase.clone()));
                if p.phase == "checking" {
                    if let Some(state) = self.1.lock().unwrap().as_ref() {
                        cancel_card_scan(state).unwrap();
                    }
                }
            }
        }
        let (_dir, shared, _names, card) = setup("card-scan-phases", 3);
        // A second state sharing the catalog and the jobs, with a sink of this test's own.
        let state = AppState { catalog: shared.catalog.clone(), jobs: shared.jobs.clone(), ..AppState::default() };
        let events = Arc::new(Events(Mutex::default(), Mutex::default()));
        state.set_events(events.clone());

        let claim = claim_card_scan(&state).unwrap();
        let listed = list_card_photos_claimed(&state, &claim, &card).unwrap();
        assert_eq!(listed.len(), 3);
        let seen = events.0.lock().unwrap().clone();
        assert!(seen.iter().all(|(job, _)| *job == claim.job), "{seen:?}");
        let phases: Vec<&str> = seen.iter().map(|(_, p)| p.as_str()).collect();
        assert_eq!(phases.first(), Some(&"finding"));
        assert!(phases.contains(&"metadata"));
        assert_eq!(phases.last(), Some(&"checking"));

        // Now the same, with a Cancel landing as the check starts.
        *events.1.lock().unwrap() = Some(state.clone());
        events.0.lock().unwrap().clear();
        let claim = claim_card_scan(&state).unwrap();
        assert_eq!(list_card_photos_claimed(&state, &claim, &card).unwrap_err(), CARD_SCAN_CANCELLED);
        let after: Vec<String> = events.0.lock().unwrap().iter().map(|(_, p)| p.clone()).collect();
        assert_eq!(after.last().map(String::as_str), Some("checking"), "nothing is sent after the trip: {after:?}");
    }

    // --- the names a copy finds taken (#247) ----------------------------------------------

    /// **Forced interleaving** (AGENTS.md, "Catalog identity"). The names a card's copy finds
    /// taken by catalog rows are read from the catalog the import started against, on its
    /// own connection. As the copy starts, the open catalog is swapped for one whose ids
    /// collide and which holds no row at `IMG_1.jpg` (no switch delivered, the import not
    /// tripped): the copy still sees the first catalog's row holding that name — its file
    /// gone — and puts the card's `IMG_1.jpg` at ` (2)`; the copies are indexed into the
    /// first catalog, and the second gains nothing.
    #[test]
    fn the_names_a_copy_finds_taken_are_the_started_catalogs() {
        const HELD: &str = "11111111-1111-4111-8111-111111111111";
        let (dir, state, _names, card) = setup("247-swap", 2);
        let secs = 1_782_648_000;
        let mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        for i in 0..2 {
            let f = std::fs::File::options().write(true).open(card.join(format!("IMG_{i}.jpg"))).unwrap();
            f.set_modified(mtime).unwrap();
        }
        let root = dir.join("library");
        let day = root.join(chrono::DateTime::from_timestamp(secs as i64, 0).unwrap().format("%Y/%m/%d").to_string());
        std::fs::create_dir_all(&day).unwrap();
        let held = day.join("IMG_1.jpg");
        std::fs::write(&held, b"the old capture").unwrap();
        let held_id = {
            let guard = state.catalog.lock().unwrap();
            guard.as_ref().unwrap().upsert_photo_with_identity(&held, None, 1, 15, Some(HELD)).unwrap().id
        };
        std::fs::remove_file(&held).unwrap();
        let b = Catalog::open(&dir.join("b.chairphoto"), &root).unwrap();
        let elsewhere = day.join("elsewhere.jpg");
        std::fs::write(&elsewhere, b"b's photo").unwrap();
        assert_eq!(b.upsert_photo_with_identity(&elsewhere, None, 1, 9, None).unwrap().id, held_id, "colliding ids");

        struct SwapOnFirst(AppState, Mutex<Option<Catalog>>);
        impl EventSink for SwapOnFirst {
            fn send(&self, event: CoreEvent) {
                if matches!(event, CoreEvent::ImportProgress(_)) {
                    if let Some(b) = self.1.lock().unwrap().take() {
                        *self.0.catalog.lock().unwrap() = Some(b);
                    }
                }
            }
        }
        let swapping = AppState { catalog: state.catalog.clone(), jobs: state.jobs.clone(), ..AppState::default() };
        swapping.set_events(Arc::new(SwapOnFirst(state.clone(), Mutex::new(Some(b)))));
        let result = ingest_from_card(&swapping, &card, None, None).unwrap();
        assert_eq!(result.created, 2, "{result:?}");
        assert!(!held.exists(), "the name the started catalog's row holds stays empty");
        assert!(day.join("IMG_1 (2).jpg").exists());

        let started = Catalog::open_secondary(&dir.join("c.chairphoto"), &root).unwrap();
        let mut paths: Vec<String> = started.list_photos(&Default::default()).unwrap().into_iter().map(|p| p.path).collect();
        paths.sort();
        let rel = |name: &str| format!("{}/{name}", day.strip_prefix(&root).unwrap().to_string_lossy());
        assert_eq!(paths, [rel("IMG_0.jpg"), rel("IMG_1 (2).jpg"), rel("IMG_1.jpg")]);
        assert_eq!(photos(&state), 1, "the swapped-in catalog gained nothing");
    }

    /// **Forced interleaving.** A Cancel between the first and second file: the copy stops,
    /// and the one copied file is not indexed (it waits for a rescan, and is not deleted).
    #[test]
    fn a_cancel_mid_copy_stops_and_indexes_nothing() {
        let (dir, state, _names, card) = setup("cancel", 4);
        struct CancelOnFirst(AppState, std::sync::atomic::AtomicBool);
        impl EventSink for CancelOnFirst {
            fn send(&self, event: CoreEvent) {
                if matches!(event, CoreEvent::ImportProgress(_)) && !self.1.swap(true, Ordering::SeqCst) {
                    cancel_import(&self.0).unwrap();
                }
            }
        }
        // A second state sharing everything but the sink: the cancel runs inside the copy's own
        // progress callback, so it lands after file 1 every time.
        let cancelling = AppState { catalog: state.catalog.clone(), jobs: state.jobs.clone(), ..AppState::default() };
        cancelling.set_events(Arc::new(CancelOnFirst(state.clone(), Default::default())));
        let err = ingest_from_card(&cancelling, &card, None, None).unwrap_err();
        assert!(err.starts_with(IMPORT_CANCELLED), "{err}");
        assert!(err.contains("1 file already copied"), "{err}");
        assert_eq!(photos(&state), 0, "nothing indexed after the cancel");
        let copied = walkdir::WalkDir::new(dir.join("library")).into_iter().filter_map(|e| e.ok()).filter(|e| e.file_type().is_file()).count();
        assert_eq!(copied, 1, "the copy stopped before the second file, and kept the first");
    }

    /// **Forced interleaving.** A rescan's enrichment is running (its scan generation is
    /// live) when a card import finishes its copy; the import is cancelled right then, before
    /// it commits to indexing. The cancelled import indexes nothing and the rescan's
    /// enrichment keeps running. Without the Cancel, the import does supersede the scan.
    #[test]
    fn a_cancelled_import_leaves_a_running_rescan_alone() {
        let (_dir, state, _names, card) = setup("cancel-vs-scan", 1);
        let enrichment = state.jobs.scan.install_fresh().unwrap();
        let claim = claim_import(&state).unwrap();
        let cancel = || cancel_import(&state).unwrap();
        let err = ingest_claimed_with(&state, &claim, &card, None, None, &cancel, &|_| {}).unwrap_err();
        assert!(err.contains("1 file already copied"), "{err}");
        assert!(!enrichment.load(Ordering::Relaxed), "the cancelled import stopped the rescan's enrichment");
        assert_eq!(photos(&state), 0);

        let claim = claim_import(&state).unwrap();
        std::fs::write(card.join("IMG_new.jpg"), b"another").unwrap();
        ingest_claimed_with(&state, &claim, &card, None, None, &|| {}, &|_| {}).unwrap();
        assert!(enrichment.load(Ordering::Relaxed), "an import that indexes supersedes the scan");
    }

    /// **Forced interleaving** (#114 Codex, finding D). Cancel, a newer import and a catalog
    /// switch each land after the first of three copies is indexed: indexing stops before the
    /// second. The first is committed whole — its row, identity sidecar, import batch and
    /// queued backup — in the catalog the import started against; the other two stay in the
    /// library folder, unindexed, and the report says so.
    #[test]
    fn cancel_switch_or_a_newer_import_stops_indexing_between_photos() {
        for how in ["cancel", "newer", "switch"] {
            let (dir, state, _names, card) = setup(&format!("index-abort-{how}"), 3);
            let a = state.catalog.clone();
            let claim = claim_import(&state).unwrap();
            let trip = |n: usize| {
                if n != 1 {
                    return;
                }
                match how {
                    "cancel" => cancel_import(&state).unwrap(),
                    "newer" => drop(claim_import(&state).unwrap()),
                    _ => {
                        crate::app::catalogs::detach_catalog_and_trip_jobs(&state).unwrap();
                        let b = Catalog::open(&dir.join("b.chairphoto"), &dir.join("b")).unwrap();
                        crate::app::catalogs::publish_catalog_and_reset_jobs(&state, b).unwrap();
                    }
                }
            };
            let err = ingest_claimed_with(&state, &claim, &card, Some("Trip"), None, &|| {}, &trip).unwrap_err();
            assert_eq!(
                err,
                "Import cancelled: 1 of 3 copied files indexed; the other 2 are in the library folder, not indexed yet — \
                 Rescan library picks them up.",
                "{how}"
            );
            // The catalog the import started against (a secondary connection to it, after a switch).
            let started = Catalog::open_secondary(&dir.join("c.chairphoto"), &dir.join("library")).unwrap();
            let rows = started.list_photos(&Default::default()).unwrap();
            assert_eq!(rows.len(), 1, "{how}: one photo indexed, not three");
            let photo = &rows[0];
            let path = started.require_photo_path(photo.id).unwrap();
            assert_eq!(crate::xmp::read_identifier(&path).as_deref(), Some(photo.uuid.as_str()), "{how}: its identity sidecar");
            assert!(started.import_batch_uuid_for_photo(photo.id).unwrap().is_some(), "{how}: its import batch");
            let backups: Vec<i64> = started.list_pending_operations().unwrap().iter().map(|o| o.photo_id).collect();
            assert_eq!(backups, [photo.id], "{how}: its queued backup");
            let files = walkdir::WalkDir::new(dir.join("library"))
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_file() && e.path().extension().is_some_and(|x| x == "jpg"))
                .count();
            assert_eq!(files, 3, "{how}: every copy stays in the library folder");
            if how == "switch" {
                assert_eq!(crate::app::with_catalog(&state, |c| c.count_photos(&Default::default())).unwrap(), 0, "B untouched");
            }
            drop(a);
        }
    }

    #[test]
    fn a_newer_import_trips_the_older_one() {
        let (_dir, state, _names, _card) = setup("supersede", 0);
        let first = state.jobs.import.install_fresh().unwrap();
        let _second = state.jobs.import.install_fresh().unwrap();
        assert!(first.load(Ordering::Relaxed));
    }

    #[test]
    fn a_rescan_returns_its_phase_b_which_ends_with_done() {
        let (dir, state, names, _card) = setup("rescan", 0);
        std::fs::write(dir.join("library/a.jpg"), b"jpeg").unwrap();
        let (result, job) = rescan_library(&state).unwrap();
        assert_eq!(result.created, 1);
        names.0.lock().unwrap().clear();
        job.run();
        assert_eq!(names.0.lock().unwrap().last().map(String::as_str), Some("scan:progress"));
    }
}

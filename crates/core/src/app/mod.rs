//! Application state and the services the front end calls, with no UI toolkit.
//!
//! [`AppState`] (the open catalog, volume health, and every background job's ownership
//! state in [`jobs::JobRegistry`]) plus the helpers more than one domain needs. The GPUI app
//! links it directly.
//!
//! Startup is [`boot_with`] (crash markers, upload sweep, theme watcher, decode analyzers, the
//! image pool) and then [`open_default_catalog`].
//!
//! Blocking work goes through [`spawn_blocking`] on the runtime from [`runtime`], the one
//! tokio runtime of the process.

use crate::catalog::Catalog;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};

pub mod ai;
mod boot;
pub mod catalogs;
pub mod editing;
#[cfg(feature = "chairframe")]
pub mod chairframe;
#[cfg(feature = "flickr")]
pub mod flickr;
pub mod bundles;
#[cfg(all(feature = "raw", feature = "edit"))]
pub mod burst_merge;
pub mod cache;
#[cfg(all(feature = "raw", feature = "edit"))]
pub mod camera_looks;
#[cfg(feature = "collage")]
pub mod collage;
pub mod events;
pub mod exports;
#[cfg(feature = "faces")]
pub mod faces;
#[cfg(feature = "find")]
pub mod find;
pub mod identity;
#[cfg(feature = "instagram")]
pub mod instagram;
pub mod iptc;
pub mod iptc_owed;
pub mod jobs;
#[cfg(any(feature = "flickr", feature = "smugmug"))]
pub mod oauth;
pub mod publications;
#[cfg(feature = "localsend")]
pub mod localsend;
#[cfg(feature = "review")]
pub mod review;
pub mod scans;
pub mod sharpness;
#[cfg(feature = "smarttags")]
pub mod smarttags;
#[cfg(feature = "slideshow")]
pub mod slideshow;
#[cfg(feature = "smugmug")]
pub mod smugmug;
pub mod storage;
pub mod tags;
pub mod uploads;

pub use boot::{boot_with, Boot};
// `catalogs::switch_catalog` is not re-exported here: the Tauri shell re-exported this module
// flat beside a command of the same name (removed in #165). Callers name it by its module.
pub use catalogs::{
    default_catalog_path, detach_catalog_and_trip_jobs, detach_catalog_and_trip_jobs_with,
    load_recent_catalogs, load_recent_catalogs_in, open_default_catalog,
    publish_catalog_and_reset_jobs, record_recent_catalog, record_recent_catalog_in, spawn_detached_phase_b, EnrichJob, RecentCatalog,
};
pub use events::*;

pub use jobs::JobRegistry;
// Every family with a queryable status slot needs these. Unconditional since #34: identity
// repair publishes one and is not feature-gated — see the "Status slots" section of `jobs`.
pub use jobs::{JobClaim, JobStatus};

/// The process's tokio runtime handle: the current one when called from inside a runtime
/// (a test's `#[tokio::test]`), otherwise a process-wide multi-thread
/// runtime created on first use.
pub fn runtime() -> tokio::runtime::Handle {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    tokio::runtime::Handle::try_current().unwrap_or_else(|_| {
        RUNTIME
            .get_or_init(|| {
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .thread_name("chairphoto-rt")
                    .build()
                    .expect("build the tokio runtime")
            })
            .handle()
            .clone()
    })
}

/// Run blocking disk/SQLite/image work on the runtime's blocking pool.
pub fn spawn_blocking<F, R>(f: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    runtime().spawn_blocking(f)
}

/// Shared application state: the open catalog, volume health, every job's ownership
/// state, and where events go.
///
/// Cloning is cheap and **shares** everything (each field is an `Arc`), so a worker thread
/// holds a clone rather than reaching back through a UI toolkit for "the" state.
#[derive(Clone, Default)]
pub struct AppState {
    pub catalog: Arc<Mutex<Option<Catalog>>>,
    /// Short-TTL cache of per-volume reachability, so NAS stats happen off the catalog
    /// lock (on a blocking worker). See `volume_health`.
    pub volume_health: Arc<crate::volume_health::VolumeHealth>,
    /// Every background job's ownership state — abort generations, job-id sequences and
    /// queryable status slots — behind the one protocol they all run. Grouped rather than
    /// left as loose fields so a catalog switch cannot reach some families and miss others.
    /// **Declare new job families in [`JobRegistry`], never directly here.**
    pub jobs: Arc<JobRegistry>,
    /// The photos a storage operation (backup, offload, restore — a user's verb or a drain)
    /// is working on right now, so two never work one photo at once (#254). See
    /// [`storage::StorageClaims`].
    pub storage_claims: Arc<storage::StorageClaims>,
    /// The frontend's event sink, installed once at startup ([`AppState::set_events`]).
    /// Until then — and in tests that install none — events are dropped.
    events: Arc<OnceLock<Arc<dyn EventSink>>>,
}

impl AppState {
    /// Install the frontend's sink. Only the first call takes effect; returns whether this
    /// one did.
    pub fn set_events(&self, sink: Arc<dyn EventSink>) -> bool {
        self.events.set(sink).is_ok()
    }

    /// The same state with no front end to tell: for a worker that has nothing to report and
    /// may outlive the front end, which its sink would keep alive.
    pub fn without_events(&self) -> AppState {
        AppState { events: Arc::default(), ..self.clone() }
    }
}

/// Background work sends through the state it already holds.
impl EventSink for AppState {
    fn send(&self, event: CoreEvent) {
        if let Some(sink) = self.events.get() {
            sink.send(event);
        }
    }
}

/// The develop session's status slot lives with its worker (`develop::session`); it is
/// re-exported here so `JobRegistry` names every family's status in one place.
#[cfg(all(feature = "raw", feature = "edit"))]
pub use crate::develop::session::DevelopStatus;

/// Snapshot of the running face-indexing job (`faces_index_status`).
///
/// `stage` ([`crate::app::faces::STAGE_CONVERTING`] or `STAGE_INDEXING`, #192) tells apart the
/// one-time legacy-region conversion pass that runs before indexing proper: both report
/// through this same slot and `faces:progress`, and without it the conversion's own count
/// looks like indexing restarting from 0.
#[cfg(feature = "faces")]
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct FacesJobStatus {
    pub job: u64,
    pub done: usize,
    pub total: usize,
    pub stage: &'static str,
}

#[cfg(feature = "faces")]
impl JobStatus for FacesJobStatus {
    fn job_id(&self) -> u64 {
        self.job
    }
}

/// Snapshot of the running face-matching job (`faces_match_status`).
///
/// Carries the pipeline step as well as the counters, because matching's `total` restarts
/// at each phase — a bare `done`/`total` would look like the job was going backwards.
#[cfg(feature = "faces")]
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct FacesMatchJobStatus {
    pub job: u64,
    pub done: usize,
    pub total: usize,
    pub phase: &'static str,
}

#[cfg(feature = "faces")]
impl JobStatus for FacesMatchJobStatus {
    fn job_id(&self) -> u64 {
        self.job
    }
}

/// Snapshot of the running Smart Tagging embedding-index job (`smarttags_index_status`).
#[cfg(feature = "smarttags")]
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct SmarttagsJobStatus {
    pub job: u64,
    pub done: usize,
    pub total: usize,
}

#[cfg(feature = "smarttags")]
impl JobStatus for SmarttagsJobStatus {
    fn job_id(&self) -> u64 {
        self.job
    }
}

/// Snapshot of the running sidecar-identity repair pass (`identity_repair_status`), #34.
///
/// `total` is the un-dismissed queue ROWS when the pass started, not copies: the pass
/// retries each owed field, so a copy owing both `identifier` and `import_batch` is two
/// units of work here while the debt panel's header counts it as one copy. The two answer
/// different questions and are deliberately not the same number.
///
/// Unlike every other status here this is not feature-gated — identity debt is core.
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentityRepairJobStatus {
    pub job: u64,
    pub done: usize,
    pub total: usize,
}

impl JobStatus for IdentityRepairJobStatus {
    fn job_id(&self) -> u64 {
        self.job
    }
}

/// Snapshot of a running bulk resolution of non-UUID identity conflicts
/// (`identity_resolve_status`, #150): copies done of `total` when it started. Its own family,
/// so a bulk Overwrite/Dismiss and a repair pass never stop each other.
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentityResolveJobStatus {
    pub job: u64,
    pub done: usize,
    pub total: usize,
}

impl JobStatus for IdentityResolveJobStatus {
    fn job_id(&self) -> u64 {
        self.job
    }
}

const _: () = {
    #[allow(dead_code)]
    fn assert_send_sync<T: Send + Sync>() {}
    #[allow(dead_code)]
    fn check() {
        assert_send_sync::<AppState>();
    }
};

/// Begin a new scan generation (I6c). Trips the *previous* generation's abort flag — so
/// any in-flight scan from an earlier call (its Phase A, or a still-running detached
/// Phase B) stops writing — then installs and returns a fresh, un-tripped flag for this
/// scan. Because the previous scan's workers hold a clone of the *old* Arc (now tripped),
/// and this scan holds the fresh one, a second scan cannot race the earlier scan's
/// detached Phase B on the same catalog.
///
/// The scan publishes no queryable status slot (its progress is event-only), so the whole
/// transition is [`jobs::AbortGeneration::install_fresh`] — the slot-less half of what
/// `jobs::JobFamily::begin` does for Faces and Smart Tagging.
pub fn begin_scan_generation(state: &AppState) -> Result<Arc<AtomicBool>, String> {
    state.jobs.scan.install_fresh()
}

/// Run `f` against the open catalog, holding the catalog lock for its duration.
///
/// **Never on the UI thread.** The lock is shared with every blocking worker; a UI-thread
/// caller that waits for it here parks every repaint for as long as the workers keep the
/// lock busy. That was a 2.2 s freeze on every Develop → Library switch in the Tauri app
/// (the Library mounts ~25 commands at once, and the `get_setting`s among them blocked the
/// window while the tag counts ran). The GPUI app runs catalog work on its job runner.
pub fn with_catalog<T>(
    state: &AppState,
    f: impl FnOnce(&Catalog) -> crate::catalog::Result<T>,
) -> Result<T, String> {
    let guard = state.catalog.lock().map_err(|e| e.to_string())?;
    let catalog = guard.as_ref().ok_or("No catalog is open")?;
    f(catalog).map_err(|e| e.to_string())
}

// ── Catalog identity ─────────────────────────────────────────────────────────

/// Which open catalog a snapshot was read from — the guard for a write keyed by row ids.
///
/// Photo, op and batch ids are per catalog: id 7 in one catalog is an unrelated photo in the
/// next. A front end reads a list on a worker, shows it, and later sends a write keyed by
/// those ids. A catalog switch can land in between: `catalogs::switch_catalog_in` publishes
/// the new catalog *before* `catalog:switched` reaches the UI. Then the write lands on the new
/// catalog's rows. To prevent that, capture the identity **with** the snapshot
/// ([`with_catalog_identified`]) and write through [`with_catalog_as`]. The write then fails
/// closed with [`CATALOG_CHANGED`] when the open catalog is no longer that one. The check
/// and the write run under the same catalog lock, so no switch fits between them.
///
/// Reads that put a photo on screen are bound the same way where a front end keeps no
/// catalog check of its own: an edit render carries the identity in its job
/// (`image_pool::EditJob::catalog`, #251), and the worker reads the photo under it or answers
/// [`CATALOG_CHANGED`] and renders nothing.
///
/// The identity is the open handle's [`Catalog::instance_id`], not its path, so a switch away
/// and back also counts as a change. That errs towards refusing a write the user can redo.
/// Lock order: it adds no lock; it is checked under the catalog lock the write takes anyway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CatalogIdentity(u64);

/// What [`with_catalog_as`] answers when the catalog it was bound to is no longer open.
pub const CATALOG_CHANGED: &str = "The catalog changed since this was read";

/// The open catalog's identity, read under a brief lock. Prefer [`with_catalog_identified`]
/// when a read goes with it, so both come from the same catalog by construction.
pub fn catalog_identity(state: &AppState) -> Result<CatalogIdentity, String> {
    with_catalog_identified(state, |_| Ok(())).map(|(id, ())| id)
}

/// [`with_catalog`], also returning the identity of the catalog `f` read — captured under the
/// same lock, so the snapshot and the identity cannot disagree.
pub fn with_catalog_identified<T>(
    state: &AppState,
    f: impl FnOnce(&Catalog) -> crate::catalog::Result<T>,
) -> Result<(CatalogIdentity, T), String> {
    with_catalog(state, |c| Ok((CatalogIdentity(c.instance_id()), f(c)?)))
}

/// [`with_catalog`], but only while the open catalog is still `expected`. Otherwise it fails
/// closed with [`CATALOG_CHANGED`] and does not run `f`. The check and `f` share one lock
/// hold, so a switch cannot land between them.
pub fn with_catalog_as<T>(
    state: &AppState,
    expected: CatalogIdentity,
    f: impl FnOnce(&Catalog) -> crate::catalog::Result<T>,
) -> Result<T, String> {
    let guard = state.catalog.lock().map_err(|e| e.to_string())?;
    let catalog = guard.as_ref().ok_or("No catalog is open")?;
    if catalog.instance_id() != expected.0 {
        return Err(CATALOG_CHANGED.into());
    }
    f(catalog).map_err(|e| e.to_string())
}

/// The identity of `catalog`, for code that already holds the catalog lock and must say
/// which catalog it read (a job's claim, a render's parity tally).
pub(crate) fn identity_of(catalog: &Catalog) -> CatalogIdentity {
    CatalogIdentity(catalog.instance_id())
}

impl CatalogIdentity {
    /// Whether `catalog` is the handle this identity names — for code that already holds the
    /// catalog lock (e.g. a multi-step job's plan or record phase).
    pub fn is(&self, catalog: &Catalog) -> bool {
        catalog.instance_id() == self.0
    }

    /// An identity no open catalog has (handle ids start at 1 and count up), for tests of
    /// code that only compares identities.
    #[cfg(test)]
    pub(crate) fn unopened(n: u64) -> Self {
        CatalogIdentity(u64::MAX - n)
    }
}

/// Serialized (it crossed the Tauri shell's IPC until #165, and an event payload can carry it)
/// an identity is an opaque decimal string: a front end only hands it back. A string, not a
/// number, so no JavaScript number ever rounds it.
/// Forging one gains nothing: it is a guard compared under the catalog lock, never a key.
impl serde::Serialize for CatalogIdentity {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for CatalogIdentity {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = <String as serde::Deserialize>::deserialize(d)?;
        s.parse().map(CatalogIdentity).map_err(serde::de::Error::custom)
    }
}

/// Like `with_catalog`, but runs the closure on a blocking worker thread so the
/// UI thread and the async runtime are never stalled by SQLite work.
pub async fn with_catalog_blocking<T: Send + 'static>(
    state: &AppState,
    f: impl FnOnce(&Catalog) -> crate::catalog::Result<T> + Send + 'static,
) -> Result<T, String> {
    let catalog = state.catalog.clone();
    spawn_blocking(move || {
        let guard = catalog.lock().map_err(|e| e.to_string())?;
        let c = guard.as_ref().ok_or("No catalog is open")?;
        f(c).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Storage status (local-only / backed-up / archived / offline / missing) for many photos at
/// once — the grid's storage badges. Returns `(photo_id, status)` pairs. Blocking: call it
/// on a worker.
///
/// It locks, releases, stats and locks again: the volume stats run OFF the catalog lock, so
/// a slow or offline NAS cannot serialize the whole app behind one badge fetch.
pub fn photo_storage_statuses(
    state: &AppState,
    photo_ids: &[i64],
) -> Result<Vec<(i64, crate::catalog::StorageStatus)>, String> {
    // 1. Under the lock: the (volume id, base path) pairs (pure SQL, no stats).
    let pairs = with_catalog(state, |c| c.volume_base_paths())?;
    // 2. Off the lock: stat (or reuse the cached) reachability.
    let reachable = state.volume_health.refresh(&pairs);
    // 3. Back under the lock: derive the statuses from that reachability.
    with_catalog(state, |c| c.photo_storage_statuses(photo_ids, &reachable))
}

/// Whether a file of any of `photo_ids` can be found now: how the app sees that storage it lost
/// is back. A volume that does not answer is asked for once (and remembered for a while,
/// `VolumeHealth`), and no file on it is looked for.
///
/// **Blocking**, and on a hung mount for long: run it on a worker, one at a time.
pub fn any_copy_back(state: &AppState, photo_ids: &[i64]) -> Result<bool, String> {
    let (volumes, photos) = with_catalog(state, |c| {
        let photos = photo_ids.iter().map(|&id| c.photo_path_candidates(id)).collect::<crate::catalog::Result<Vec<_>>>()?;
        Ok((c.volume_base_paths()?, photos))
    })?;
    state.volume_health.refresh(&volumes);
    let fast = crate::catalog::ResolveMode::FastDisplay;
    Ok(photos.iter().any(|copies| crate::volume_health::pick_existing(copies, &state.volume_health, fast).is_some()))
}

// ── Shared test helpers (env-var serialization) ───────────────────────────────
//
// Several test modules in this crate (this file's submodules, and `appearance`)
// mutate process-wide environment variables (e.g. XDG_DATA_HOME, XDG_STATE_HOME)
// and therefore need a *single* process-wide Mutex so that
// mutations from different test modules are serialized even when cargo runs them
// concurrently on multiple threads.
//
// Rules:
//   • Every test module that calls `std::env::set_var` / `remove_var` on any key
//     that affects an env-derived path (`app_data_dir()`, the Omarchy state root, …)
//     MUST acquire `test_env_helpers::ENV_LOCK`
//     (via `EnvGuard::set`) before mutating and hold it until the test ends.
//   • Use `test_env_helpers::EnvGuard::set(key, value)` — do NOT declare a
//     separate `static ENV_LOCK` inside individual test modules; separate statics
//     are independent instances and provide no cross-module exclusion.
//
// The module lives in its own file so that another crate's test binary could compile the same
// helper into itself, as the Tauri shell's did until #165 (`#[cfg(test)]` items are invisible
// across crates, and a separate process needs its own lock anyway).
#[cfg(test)]
pub(crate) mod test_env_helpers;

/// The bytes the Darkroom's `.rawf` decode cache holds (Preferences → Darkroom): 0 in a build
/// without the decoder and the engine (`raw` + `edit`), which decodes nothing into it.
/// **Blocking** (walks the cache directory): run it off the UI thread.
pub fn decode_cache_usage() -> u64 {
    #[cfg(all(feature = "raw", feature = "edit"))]
    return crate::develop::cache::usage_bytes();
    #[cfg(not(all(feature = "raw", feature = "edit")))]
    0
}

/// Preferences → Darkroom → Clear: empty the decode cache. Returns the bytes freed; 0 in a
/// build without `raw` + `edit`. Photos open in Develop stay open — their working images are
/// in memory; only the next first open pays a decode. **Blocking**: off the UI thread.
pub fn decode_cache_clear() -> u64 {
    #[cfg(all(feature = "raw", feature = "edit"))]
    return crate::develop::cache::trim_to(0);
    #[cfg(not(all(feature = "raw", feature = "edit")))]
    0
}

/// The app's data dir (`$XDG_DATA_HOME/chairphoto` or `~/.local/share/chairphoto`) —
/// home of the default catalog DB and the user's LUT folder.
pub fn app_data_dir() -> Result<PathBuf, String> {
    // This crate's unit tests: isolated before the first resolution, whichever test it is.
    #[cfg(test)]
    crate::test_home::isolate();
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("HOME is not set")?;
    let dir = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"))
        .join("chairphoto");
    // Tests never use the real one (`test_home`).
    #[cfg(any(test, feature = "test-hooks"))]
    crate::test_home::check(&dir, ".local/share", "XDG_DATA_HOME");
    Ok(dir)
}

/// The directory the downloaded models live under (face and Smart Tagging): [`app_data_dir`].
/// In a test build, the data directory as it was before `test_home::isolate` moved it, so
/// tests find the models the developer downloaded, as they did before (`test_home`).
pub fn models_base_dir() -> Result<PathBuf, String> {
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(home) = crate::test_home::models_data_home() {
        return Ok(home.join("chairphoto"));
    }
    app_data_dir()
}

/// The folder holding user-supplied `.cube` LUTs (created on first use). Edit records
/// reference LUTs by bare filename resolved against this folder.
pub fn luts_dir() -> Result<PathBuf, String> {
    let dir = app_data_dir()?.join("luts");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// Unix seconds, for stamping rows written by the command layer (AI/Smart Tagging
/// suggestion timestamps, face matcher rejection memory and cluster creation, tag-merge
/// tombstones).
///
/// Ungated: tag maintenance is core, so this is reachable in a build with every plugin
/// feature compiled out.
///
/// Saturates to 0 rather than panicking if the system clock is before the epoch — a
/// bad timestamp is not worth taking the app down for.
pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Expand a leading "~" or "~/" to $HOME. Other paths pass through unchanged.
pub fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if path == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(path)
}

/// A destination that doesn't already exist: `path` if free, else `stem (2).ext`,
/// `stem (3).ext`, … so a repeat render (collage, slideshow) never clobbers an earlier file.
pub fn unique_path(path: &std::path::Path) -> PathBuf {
    unique_candidates(path).find(|c| !c.exists()).unwrap_or_else(|| path.to_path_buf()) // 10k collisions: pathological
}

/// [`unique_path`], but the name is taken: the first free candidate is created empty with an
/// exclusive create (`O_EXCL`), so a concurrent writer choosing names the same way never gets
/// the same one, and the caller owns — and may remove — exactly the file it was handed.
pub fn reserve_unique_path(path: &std::path::Path) -> Result<PathBuf, String> {
    reserve_unique_path_where(path, |_| true)
}

/// [`reserve_unique_path`] over only the candidates `usable` allows — where a name free on
/// disk can still be taken, as one a catalog row holds is (#247).
pub fn reserve_unique_path_where(
    path: &std::path::Path,
    usable: impl Fn(&std::path::Path) -> bool,
) -> Result<PathBuf, String> {
    for candidate in unique_candidates(path).filter(|c| usable(c)) {
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(_) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", candidate.display())),
        }
    }
    Err(format!("{}: no free name", path.display()))
}

/// `path`, then `stem (2).ext` … `stem (9999).ext`.
fn unique_candidates(path: &std::path::Path) -> impl Iterator<Item = PathBuf> + '_ {
    let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("output");
    let ext = path.extension().and_then(|s| s.to_str());
    std::iter::once(path.to_path_buf()).chain((2..10_000).map(move |n| {
        let mut name = format!("{stem} ({n})");
        if let Some(ext) = ext {
            name.push('.');
            name.push_str(ext);
        }
        dir.join(name)
    }))
}


#[cfg(test)]
mod tests {
    use super::*;

    struct Count(std::sync::atomic::AtomicUsize);

    impl EventSink for Count {
        fn send(&self, _event: CoreEvent) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn ev() -> CoreEvent {
        CoreEvent::CatalogSwitched("x".into())
    }

    /// A worker holds a clone taken before the sink was installed; its events must still
    /// reach the frontend, because a clone shares the state rather than copying it.
    #[test]
    fn a_clone_shares_the_sink_installed_after_it_was_taken() {
        let state = AppState::default();
        let worker = state.clone();
        worker.send(ev()); // before install: dropped, not an error
        let sink = Arc::new(Count(Default::default()));
        assert!(state.set_events(sink.clone()));
        worker.send(ev());
        state.send(ev());
        assert_eq!(sink.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// **Forced interleaving.** A list is read with its identity, then the catalog switches
    /// (both phases), then the write keyed by the list's ids arrives: it fails closed and the
    /// new catalog's row with the same id is untouched. A write bound to the new catalog works.
    #[test]
    fn a_write_bound_to_the_old_catalog_fails_closed_after_a_switch() {
        let dir = crate::test_support::TestTmpDir::new("catalog-identity");
        let open = |n: &str| Catalog::open(&dir.join(format!("{n}.chairphoto")), &dir.join(n)).unwrap();
        let (a, b) = (open("a"), open("b"));
        let a_id = a.upsert_photo(&dir.join("a/x.jpg"), None, 1, 1).unwrap().id;
        let b_id = b.upsert_photo(&dir.join("b/y.jpg"), None, 1, 1).unwrap().id;
        assert_eq!(a_id, b_id, "the ids collide, as real catalogs' do");
        let state = AppState::default();
        *state.catalog.lock().unwrap() = Some(a);

        let (seen, ids) = with_catalog_identified(&state, |c| Ok(vec![c.get_photo(a_id)?.id])).unwrap();
        assert_eq!(catalog_identity(&state).unwrap(), seen);
        catalogs::detach_catalog_and_trip_jobs(&state).unwrap();
        catalogs::publish_catalog_and_reset_jobs(&state, b).unwrap();

        let err = with_catalog_as(&state, seen, |c| c.set_culling(ids[0], Some(5), None, None)).unwrap_err();
        assert_eq!(err, CATALOG_CHANGED);
        assert_eq!(with_catalog(&state, |c| c.get_photo(b_id)).unwrap().rating, 0, "the new catalog's photo kept its rating");

        let now = catalog_identity(&state).unwrap();
        assert_ne!(now, seen);
        with_catalog_as(&state, now, |c| c.set_culling(b_id, Some(3), None, None)).unwrap();
        assert_eq!(with_catalog(&state, |c| c.get_photo(b_id)).unwrap().rating, 3);
    }

    #[test]
    fn only_the_first_sink_is_installed() {
        let state = AppState::default();
        let first = Arc::new(Count(Default::default()));
        let second = Arc::new(Count(Default::default()));
        assert!(state.set_events(first.clone()));
        assert!(!state.set_events(second.clone()));
        state.send(ev());
        assert_eq!(first.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(second.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}

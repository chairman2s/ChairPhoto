//! The `develop` job family: one claim per opened photo. `open` claims, probes, and starts
//! the worker on its own thread (never the image pool — a two-second decode must not
//! block tile serving); the worker loads the working image — from the `.rawf` decode cache
//! when it can, else LibRaw, writing the cache — publishes it, emits `develop:source`, and
//! then prepares the neighbours (N+1, then N−1) into the same claim's memory budget without
//! announcing them. `close` trips the claim. Every step is preceded by an abort check, so a
//! switch mid-decode stops at the next one and clears only its own slot.
//!
//! **The first picture.** Before the worker loads an engine-3 image it makes the photo's
//! **draft** ([`super::draft`]): the sensor data, unpacked once, binned to screen size — or the
//! draft kept from an earlier open — with the camera's look measured on it. It is made
//! resident under the claim's draft token and announced (`develop:source` with `draft`), all
//! before the develop takes its turn and outside it. The image made behind it comes from the
//! same unpacked data and takes the draft's look. A draft is never the slot's `resident`.
//!
//! When the open photo's image is there the worker goes on, until the claim is tripped: the
//! neighbours' drafts (resident under the claim, [`preload_drafts`]); then the drafts of the
//! photos further along the filmstrip ([`drafts_ahead`]), which only fill the cache, so that a
//! step to one of them reads its first picture in a few hundredths of a second; and last the
//! neighbours' images. Nothing of this runs beside the open photo's develop: it cost that
//! develop 8 % a neighbour.
//!
//! The slot describes the open session, not the worker: it stays set (`resident: true`)
//! after the worker ends, until the next claim or a failure clears it. Readers check the
//! resident set too, so a slot that outlives its image (a `close` after the worker ended)
//! reads as "not resident", never as other pixels.

use crate::app::{CoreEvent, EventSink};
use super::{release_all, with_resident, For, Want};
use crate::app::jobs::{JobClaim, JobStatus};
use crate::app::editing::{DevelopTicket, DEVELOP_SUPERSEDED};
use crate::app::{AppState, CatalogIdentity};
use crate::develop_source::{DevelopSource, LensInfo};
use crate::plugins::edit::{MadeBy, SourceToken, WorkingImage};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Settings key: `"0"` turns neighbour preload off. On by default.
pub const PRELOAD_KEY: &str = "develop.preloadNeighbours";

/// What the worker reads from the catalog's settings, once, at the claim.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Prep {
    /// The decode cache's size limit.
    pub cache_budget_bytes: u64,
    pub preload: bool,
    /// The engine new edits are made with (`NEW_EDIT_ENGINE_KEY`).
    pub new_engine: u32,
}

/// One photo a session prepares: its file, and the settings that say which working image.
#[derive(Debug, Clone)]
pub struct ToPrepare {
    pub photo_id: i64,
    pub path: PathBuf,
    /// The settings shown when it opens (`None`: the original).
    pub record: Option<String>,
    /// How its camera renders, when the catalog has learned it (`app::camera_looks`).
    pub look: Option<String>,
    /// When it was asked for, for the log: the wait the person sees starts there.
    pub asked: std::time::Instant,
}

/// The `.rawf` cache budget this catalog's settings ask for, in bytes.
pub(crate) fn cache_budget_bytes(state: &AppState) -> u64 {
    prep_settings(state).cache_budget_bytes
}

pub(super) fn prep_settings(state: &AppState) -> Prep {
    let get = |k: &str| -> Option<String> {
        let guard = state.catalog.lock().ok()?;
        guard.as_ref()?.get_setting(k).ok().flatten()
    };
    let gb = get(super::cache::BUDGET_KEY)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|g| g.is_finite() && *g >= 0.0)
        .unwrap_or(super::cache::DEFAULT_BUDGET_GB as f64);
    Prep {
        cache_budget_bytes: (gb * 1024.0 * 1024.0 * 1024.0) as u64,
        preload: get(PRELOAD_KEY).as_deref() != Some("0"),
        new_engine: crate::develop_source::new_edit_engine(get(crate::develop_source::NEW_EDIT_ENGINE_KEY).as_deref()),
    }
}

/// The develop family's status slot: which photo the claim is for and whether its
/// working image is resident. `generation` is the job id — the token's second half.
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DevelopStatus {
    pub job: u64,
    pub photo_id: i64,
    pub generation: u64,
    pub resident: bool,
}

impl JobStatus for DevelopStatus {
    fn job_id(&self) -> u64 {
        self.job
    }
}

/// Event `develop:source`: the source state for a photo changed.
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DevelopSourceEvent {
    pub photo_id: i64,
    pub job: u64,
    /// The ticket of the open that this answers, so that a front end that has asked again since
    /// (another version, another amount of sharpening) can leave it. None: not known.
    #[serde(skip)]
    pub ticket: Option<DevelopTicket>,
    #[serde(flatten)]
    pub source: DevelopSource,
}

/// What claiming the family for a photo decided: the answer is already known; or the photo
/// was already resident (a preloaded neighbour) and is adopted under the new claim, whose
/// worker only prepares the neighbours; or a load must run under this claim.
pub(crate) enum Claimed {
    Ready(DevelopSource),
    Adopted(JobClaim<DevelopStatus>, SourceToken),
    Decode(JobClaim<DevelopStatus>),
}

/// The ownership transition of an open, with no thread and no decode: trip whatever the
/// family was doing and claim it for `photo_id`, keeping only the images of `photo_id` and
/// its `neighbours` (re-keyed to the new claim) and releasing the rest — or answer from the
/// current claim when it is already for this photo and resident. Every path that returns
/// without a claim has still released the previous photo's image.
///
/// `catalog` is the catalog `photo_id` (and `neighbours`) were read from: the claim is taken
/// only while it is still the open one (`JobFamily::begin_as`, else
/// [`CATALOG_CHANGED`](crate::app::CATALOG_CHANGED) before anything is tripped), and only
/// that catalog's resident images are answered from or kept (#259). An image of `photo_id`
/// that is not what `want` asks for — another engine's — is dropped, not adopted.
pub(crate) fn claim(
    state: &AppState,
    catalog: CatalogIdentity,
    photo_id: i64,
    want: &Want,
    probe: DevelopSource,
    neighbours: &[i64],
) -> Result<Claimed, String> {
    let DevelopSource::Raw { .. } = &probe else {
        // Not a supported RAW: nothing to prepare. The claim is not taken, so a previous
        // photo's image is released by the trip here all the same.
        let _ = state.jobs.develop.cancel();
        release_all();
        return Ok(Claimed::Ready(probe));
    };
    // Same photo, still resident? Then the current claim already answers.
    if let Ok(Some(status)) = state.jobs.develop.status() {
        if status.photo_id == photo_id && status.resident {
            let token = SourceToken::Working { photo_id, generation: status.generation };
            if with_resident(|r| r.get_in(catalog, &token).is_some_and(|i| want.fits(&i))) {
                return Ok(Claimed::Ready(with_token(probe, &token)));
            }
        }
    }
    let claim = state.jobs.develop.begin_as(&state.catalog, Some(catalog), |job| DevelopStatus {
        job,
        photo_id,
        generation: job,
        resident: false,
    })?;
    // Everything not about this photo or its neighbours is unreachable from now on: drop it
    // before any load starts, so memory never holds a stale photo alongside a new decode.
    // What stays is re-keyed to this claim — the previous claim's tokens name nothing — and
    // only if it is this catalog's photo: another catalog's image of a kept id is another
    // photo (#259). The previous claim's worker, if still running, was tripped by `begin_as`
    // before this, so it inserts nothing from now on (`publish`, `preload_insert`).
    let mut keep = vec![photo_id];
    keep.extend(neighbours.iter().copied().filter(|&n| n != photo_id));
    let kept = with_resident(|r| {
        r.drop_unfit(catalog, photo_id, want);
        r.retain_rekey(catalog, &keep, claim.job)
    });
    if kept.contains(&photo_id) {
        let token = SourceToken::Working { photo_id, generation: claim.job };
        claim.slot.publish(|job| DevelopStatus { job, photo_id, generation: job, resident: true });
        return Ok(Claimed::Adopted(claim, token));
    }
    Ok(Claimed::Decode(claim))
}

/// Claim the family for `photo_id` and start preparing its working image and then its
/// `neighbours` (N+1 first). Returns the state right now:
/// `Preview{preparing:true}` while the load runs, `Raw{token}` when the image is already
/// resident (the same photo, or a preloaded neighbour), or the honest exceptions.
///
/// The claim takes effect only if `ticket` is newer than every open or close that already
/// has (`editing::DevelopOrder`); a stale open claims nothing and answers
/// [`DEVELOP_SUPERSEDED`](crate::app::editing::DEVELOP_SUPERSEDED).
///
/// `catalog` is the catalog `photo` and `neighbours` were read from (#259).
pub fn open(
    state: &AppState,
    ticket: DevelopTicket,
    catalog: CatalogIdentity,
    photo: ToPrepare,
    probe: DevelopSource,
    neighbours: Vec<ToPrepare>,
    ahead: Ahead,
) -> Result<DevelopSource, String> {
    let prep = prep_settings(state);
    let photo_id = photo.photo_id;
    let want = Want::for_open(photo.record.as_deref(), prep.new_engine).with_frames(|| photo.record.as_deref().map(|r| super::burst::frames_as(state, catalog, r)).unwrap_or_default());
    let ids: Vec<i64> = if prep.preload { neighbours.iter().map(|n| n.photo_id).collect() } else { Vec::new() };
    let claimed = state.jobs.develop_order.apply(ticket, || claim(state, catalog, photo_id, &want, probe.clone(), &ids))?;
    let Some(claimed) = claimed else {
        return Err(DEVELOP_SUPERSEDED.into());
    };
    let (claim, answer, current_ready) = match claimed {
        Claimed::Ready(source) => return Ok(source),
        Claimed::Adopted(claim, token) => (claim, with_token(probe.clone(), &token), true),
        Claimed::Decode(claim) => {
            // A draft made ahead, when this photo was a neighbour: the first picture is there.
            let draft = with_resident(|r| r.draft_of(catalog, photo_id, claim.job)).filter(|(_, image)| want.drafted_as(image));
            let answer = draft.map_or(DevelopSource::Preview { preparing: true }, |(token, _)| draft_source(probe.clone(), &token, &want));
            (claim, answer, false)
        }
    };
    let (neighbours, ahead) = if prep.preload { (neighbours, ahead) } else { (Vec::new(), Ahead::none()) };
    let state = state.clone();
    std::thread::Builder::new()
        .name(format!("develop-decode-{photo_id}"))
        .spawn(move || prepare(claim, state, catalog, ticket, (photo, want), probe, current_ready, (neighbours, ahead), prep))
        .map_err(|e| format!("could not start the decode thread: {e}"))?;
    Ok(answer)
}

/// Trip the claim and release every working image. Idempotent. Does nothing if an open made
/// after this close has already claimed (`editing::DevelopOrder`).
pub fn close(state: &AppState, ticket: DevelopTicket) -> Result<(), String> {
    state.jobs.develop_order.apply(ticket, || release(state)).map(|_| ())
}

/// The close's transition: trip the claim, release every working image.
fn release(state: &AppState) -> Result<(), String> {
    state.jobs.develop.cancel()?;
    release_all();
    Ok(())
}

/// Whether `token` names a resident image of `catalog`'s photo.
fn resident_in(catalog: CatalogIdentity, token: &SourceToken) -> bool {
    with_resident(|r| r.get_in(catalog, token).is_some())
}

/// The source state right now for `photo_id` of `catalog`, from the slot and the resident
/// set.
pub fn current(state: &AppState, catalog: CatalogIdentity, photo_id: i64, probe: DevelopSource) -> DevelopSource {
    match state.jobs.develop.status() {
        Ok(Some(s)) if s.photo_id == photo_id => {
            let token = SourceToken::Working { photo_id, generation: s.generation };
            if !s.resident {
                match with_resident(|r| r.draft_of(catalog, photo_id, s.generation)) {
                    Some((draft, _)) => with_token(probe, &draft),
                    None => DevelopSource::Preview { preparing: true },
                }
            } else if resident_in(catalog, &token) {
                with_token(probe, &token)
            } else {
                // The session outlived its image (Develop was closed after the worker
                // ended): nothing is resident and nothing is being prepared.
                probe
            }
        }
        _ => probe,
    }
}

fn with_token(probe: DevelopSource, token: &SourceToken) -> DevelopSource {
    let resident_image = super::resident(token);
    match probe {
        DevelopSource::Raw { camera, megapixels, bits, decoder, .. } => DevelopSource::Raw {
            camera,
            megapixels,
            bits,
            decoder,
            token: Some(token.to_query()),
            camera_ev: resident_image.as_ref().and_then(|i| i.camera_ev),
            camera_look: resident_image.as_ref().and_then(|i| i.camera_look.clone()),
            as_shot_wb: resident_image.as_ref().and_then(|i| {
                crate::plugins::edit::linear::as_shot_kelvin(&i.cam_mul, &i.pre_mul, &i.rgb_cam, &i.wbct).map(|(k, t)| [k, t])
            }),
            engine: resident_image.as_ref().map_or(2, |i| i.engine()),
            raw_settings: resident_image.as_ref().and_then(|i| match &i.made_by {
                MadeBy::Engine3 { settings, .. } | MadeBy::Draft { settings } => Some(settings.clone()),
                MadeBy::Engine2 { .. } => None,
            }),
            draft: resident_image.as_ref().is_some_and(|i| i.is_draft()),
            no_sharpening: resident_image.as_ref().is_some_and(|i| matches!(i.made_by, MadeBy::Engine3 { no_sharpening: true, .. })),
            engine_note: resident_image.as_ref().and_then(|i| match &i.made_by {
                MadeBy::Engine2 { instead } => instead.clone(),
                MadeBy::Engine3 { .. } | MadeBy::Draft { .. } => None,
            }),
            lens: resident_image.as_ref().and_then(|i| i.lens.as_ref()).map(|l| LensInfo {
                source: l.source.clone(),
                vignetting: l.vignetting.is_some(),
                distortion: l.distortion.is_some(),
                chromatic: l.chromatic.is_some(),
            }),
        },
        other => other,
    }
}

/// The working image `want` asks for, made from the file at `path` (or from the decode
/// cache), and where it came from. Only a new edit's falls back from engine 3 to engine 2,
/// and the image then says why.
pub(crate) fn load_image(
    path: &std::path::Path,
    want: &Want,
    abort: &std::sync::atomic::AtomicBool,
    cache_budget_bytes: u64,
) -> Result<(WorkingImage, &'static str), String> {
    load_image_for(For::Screen, path, want, abort, cache_budget_bytes)
}

/// [`load_image`] for the screen or for a file.
pub(crate) fn load_image_for(
    what: For,
    path: &std::path::Path,
    want: &Want,
    abort: &std::sync::atomic::AtomicBool,
    cache_budget_bytes: u64,
) -> Result<(WorkingImage, &'static str), String> {
    load_image_from(what, path, want, abort, cache_budget_bytes, &crate::raw::decode_mosaic)
}

/// [`load_image`], with `read` to unpack a file for engine 3: `raw::decode_mosaic`, or the
/// session's, which has this file's sensor data from its draft.
fn load_image_from(
    what: For,
    path: &std::path::Path,
    want: &Want,
    abort: &std::sync::atomic::AtomicBool,
    cache_budget_bytes: u64,
    read: &super::burst::Read,
) -> Result<(WorkingImage, &'static str), String> {
    let root = super::cache::root();
    let engine3 = |s: &crate::develop_source::RawSettings| super::engine3::load(what, &root, path, s, &[], abort, cache_budget_bytes, read);
    let mut instead = None;
    match want {
        Want::Engine3(settings) => return engine3(settings).map_err(|e| e.to_string()),
        Want::Burst(settings, frames) => {
            return super::engine3::load(what, &root, path, settings, frames, abort, cache_budget_bytes, read).map_err(|e| e.to_string())
        }
        Want::New { engine3: true } => match engine3(&super::engine3::new_settings()) {
            Ok(done) => return Ok(done),
            Err(e) if abort.load(Ordering::Relaxed) => return Err(e.to_string()),
            Err(e) => instead = Some(e.to_string()),
        },
        Want::Engine2 | Want::New { engine3: false } => {}
    }
    let (decoded, from) = load_linear_in(&root, path, abort, cache_budget_bytes)?;
    let mut image = working_image_from(decoded);
    image.made_by = MadeBy::Engine2 { instead };
    Ok((image, from))
}

/// Load `path`'s linear decode: the `.rawf` cache when it holds this file for this decoder,
/// else LibRaw (under its crash marker), writing the cache and trimming it to the budget.
/// A cache that cannot be written costs the next open a decode, nothing more.
fn load_linear_in(
    root: &std::path::Path,
    path: &std::path::Path,
    abort: &std::sync::atomic::AtomicBool,
    cache_budget_bytes: u64,
) -> Result<(crate::raw::LinearDecode, &'static str), String> {
    use super::cache;
    let key = cache::CacheKey::for_file(path);
    if let Some(d) = key.as_ref().and_then(|k| cache::read_in(root, k)) {
        return Ok((d, "cache"));
    }
    let d = crate::raw::decode_linear(path, abort)?;
    if let Some(key) = key {
        if !abort.load(Ordering::Relaxed) && cache_budget_bytes > 0 {
            if let Err(e) = cache::write_in(root, &key, &d) {
                eprintln!("develop: {e}");
            }
            cache::trim_in(root, crate::raw::decoder_version(), cache_budget_bytes);
        }
    }
    Ok((d, "decode"))
}

/// The worker: load, publish, announce; then preload the neighbours. Runs on its own thread
/// with the claim.
#[allow(clippy::too_many_arguments)]
fn prepare(
    claim: JobClaim<DevelopStatus>,
    state: AppState,
    catalog: CatalogIdentity,
    ticket: DevelopTicket,
    (ToPrepare { photo_id, path, look, asked, .. }, want): (ToPrepare, Want),
    probe: DevelopSource,
    current_ready: bool,
    (neighbours, ahead): (Vec<ToPrepare>, Ahead),
    prep: Prep,
) {
    let _works = super::offline::SessionWorks::begin();
    let generation = claim.job;
    let abort = claim.abort.clone();
    let aborted = || abort.load(Ordering::Relaxed);
    let emit = |source: DevelopSource| {
        state.send(CoreEvent::DevelopSource(DevelopSourceEvent { photo_id, job: generation, ticket: Some(ticket), source }));
    };
    // Terminal for a failure: the slot goes (only if still ours), then the event.
    let fail = || claim.slot.clear();
    if !current_ready {
        if aborted() {
            return fail();
        }
        let t = std::time::Instant::now();
        let first = super::offline::SessionLoad::begin();
        // The first picture, before the develop takes its turn.
        let First { token: draft, unpacked } = first_picture(&claim, catalog, &super::cache::root(), (photo_id, &path), &want, look.as_deref(), &prep, asked);
        if aborted() {
            return fail();
        }
        if let Some(token) = &draft {
            emit(draft_source(probe.clone(), token, &want));
        }
        let unpacked = std::sync::Mutex::new(unpacked);
        // The develop takes the file this worker unpacked for the draft, once; any other (a
        // burst's frames) is read from the disk.
        let read = |file: &std::path::Path, abort: &std::sync::atomic::AtomicBool, revision: u32| match unpacked.lock().ok().and_then(|mut u| u.take()) {
            Some(raw) if file == path => Ok(raw),
            _ => crate::raw::decode_mosaic(file, abort, revision),
        };
        // Nothing else runs beside the develop: one neighbour's draft made meanwhile cost it 8 %
        // (three threads, a 24 MP frame), and the photo that is open comes first.
        let (mut image, from) = match load_image_from(For::Screen, &path, &want, &abort, prep.cache_budget_bytes, &read) {
            Ok(d) => d,
            Err(e) => {
                if let Some(token) = &draft {
                    // No image will take its place: the stage goes back to the camera's preview.
                    with_resident(|r| r.remove(token));
                }
                if !aborted() {
                    eprintln!("develop: decode of photo {photo_id} failed: {e}");
                    fail();
                    emit(DevelopSource::Failed { reason: e });
                }
                return fail();
            }
        };
        drop(first);
        if aborted() {
            return fail();
        }
        look_of(&path, &mut image, look.as_deref(), draft.as_ref().and_then(super::resident).as_deref());
        let image = Arc::new(image);
        if aborted() {
            return fail();
        }
        eprintln!("develop: photo {photo_id} ready from {from} in {:.2?}, {:.2?} after it was asked for", t.elapsed(), asked.elapsed());
        let token = SourceToken::Working { photo_id, generation };
        match publish(&claim, catalog, photo_id, &token, image) {
            Published::Resident => emit(with_token(probe, &token)),
            Published::OverBudget => {
                if let Some(token) = &draft {
                    // No image takes its place here either.
                    with_resident(|r| r.remove(token));
                }
                fail();
                emit(DevelopSource::Failed { reason: "working image exceeds the memory budget".into() });
                return;
            }
            Published::Superseded => return,
        }
    }
    // The neighbours first, N+1 then N−1 (their drafts, then their pictures, those in the
    // cache before those to develop); the drafts further along the filmstrip come last.
    preload_neighbours(&claim, catalog, &neighbours, &prep);
    drafts_ahead(&claim, &super::cache::root(), &ahead, &prep);
}

/// Each neighbour's first picture ([`first_picture`]) into the claim's budget, silently, where
/// its image is not there already: nothing is emitted and the slot is not touched. The sensor
/// data unpacked for one is not kept for the image, which may never be made. Stops at a trip.
pub(crate) fn preload_drafts(claim: &JobClaim<DevelopStatus>, catalog: CatalogIdentity, neighbours: &[ToPrepare], prep: &Prep) {
    let (generation, abort) = (claim.job, &claim.abort);
    for ToPrepare { photo_id, path, record, look, .. } in neighbours {
        if abort.load(Ordering::Relaxed) {
            return;
        }
        let want = Want::for_open(record.as_deref(), prep.new_engine);
        let has_image = with_resident(|r| {
            if !abort.load(Ordering::Relaxed) {
                r.drop_unfit(catalog, *photo_id, &want);
            }
            r.get_in(catalog, &SourceToken::Working { photo_id: *photo_id, generation }).is_some()
        });
        if !has_image {
            first_picture(claim, catalog, &super::cache::root(), (*photo_id, path), &want, look.as_deref(), prep, std::time::Instant::now());
        }
    }
}

/// Prepare each neighbour (of `catalog`) into the claim's budget, silently: nothing is
/// emitted, the slot is not touched, and a neighbour that fails is simply not preloaded.
/// Stops at the first neighbour the budget refuses — the current photo is never evicted for
/// one — and at any trip. The same ownership checks as [`publish`]: a tripped claim inserts
/// nothing, and an insert the slot no longer owns takes itself back out.
pub(crate) fn preload_neighbours(
    claim: &JobClaim<DevelopStatus>,
    catalog: CatalogIdentity,
    neighbours: &[ToPrepare],
    prep: &Prep,
) {
    let generation = claim.job;
    let abort = claim.abort.clone();
    // Every neighbour's first picture before any neighbour's image: a draft costs a fraction of
    // a second, an image seconds.
    preload_drafts(claim, catalog, neighbours, prep);
    let in_cache = |n: &ToPrepare| {
        Want::for_open(n.record.as_deref(), prep.new_engine).engine3().is_some_and(|s| super::engine3::cached(&super::cache::root(), &n.path, &s, For::Screen))
    };
    for ToPrepare { photo_id: nid, path: npath, record, look, .. } in cached_first(neighbours, in_cache) {
        if abort.load(Ordering::Relaxed) {
            return;
        }
        let token = SourceToken::Working { photo_id: *nid, generation };
        let want = Want::for_open(record.as_deref(), prep.new_engine);
        let kept = with_resident(|r| {
            if !abort.load(Ordering::Relaxed) {
                r.drop_unfit(catalog, *nid, &want);
            }
            r.get_in(catalog, &token).is_some()
        });
        if kept {
            continue; // from the previous claim
        }
        if !matches!(crate::raw::probe(npath), crate::raw::RawSupport::Supported(_)) {
            continue;
        }
        if want.engine3().is_some_and(|s| !super::engine3::worth_ahead(&super::cache::root(), npath, &s)) {
            continue; // it is developed when it is opened
        }
        let t = std::time::Instant::now();
        let Ok((mut image, from)) = load_image(npath, &want, &abort, prep.cache_budget_bytes) else { continue };
        if abort.load(Ordering::Relaxed) {
            return;
        }
        let draft = with_resident(|r| r.draft_of(catalog, *nid, generation)).map(|(_, image)| image);
        look_of(npath, &mut image, look.as_deref(), draft.as_deref());
        if !preload_insert(claim, catalog, &token, Arc::new(image)) {
            return;
        }
        eprintln!("develop: neighbour {nid} preloaded from {from} in {:.2?}", t.elapsed());
    }
}

/// What [`first_picture`] leaves for the develop behind it.
#[derive(Default)]
pub(crate) struct First {
    /// The draft's token, when one is resident under the claim.
    pub token: Option<SourceToken>,
    /// The file's sensor data, when it was unpacked here: the develop takes it instead of
    /// reading the file again.
    pub unpacked: Option<crate::raw::RawMosaic>,
}

/// The first picture of `photo_id` under this claim: its draft ([`super::draft`]), kept from an
/// earlier open or made now from the sensor data, with the camera's look measured on it, made
/// resident under the claim's draft token.
///
/// There is none when the image wanted is not engine 3's of one frame, the engine cannot take
/// the file (the load behind finds that out for itself and says why), the frame is small, or
/// the claim was tripped — nothing is inserted then ([`preload_insert`]). A draft already
/// resident under this claim (the photo was a neighbour) is answered as it is.
#[allow(clippy::too_many_arguments)]
pub(crate) fn first_picture(
    claim: &JobClaim<DevelopStatus>,
    catalog: CatalogIdentity,
    root: &std::path::Path,
    (photo_id, path): (i64, &std::path::Path),
    want: &Want,
    look: Option<&str>,
    prep: &Prep,
    asked: std::time::Instant,
) -> First {
    let Some(settings) = want.drafted() else { return First::default() };
    let abort = &claim.abort;
    if let Some((token, _)) = with_resident(|r| r.draft_of(catalog, photo_id, claim.job)).filter(|(_, image)| want.drafted_as(image)) {
        return First { token: Some(token), unpacked: None };
    }
    let t = std::time::Instant::now();
    let Some(Drafted { image, unpacked, how, wrote, took }) = drafted(root, path, &settings, look, abort, prep.cache_budget_bytes) else {
        return First::default();
    };
    if wrote {
        trim(root, prep);
    }
    let first = First { token: None, unpacked };
    let token = SourceToken::Draft { photo_id, generation: claim.job };
    let t_made = t.elapsed();
    if !preload_insert(claim, catalog, &token, Arc::new(image)) {
        return first;
    }
    eprintln!(
        "develop: photo {photo_id} draft ready from {} in {:.2?}, {:.2?} after it was asked for (read {:.2?}: unpack {:.2?} beside the camera's JPEG {:.2?}; draft {:.2?}, look {} {:.2?}, hand-over {:.2?})",
        how.0,
        t.elapsed(),
        asked.elapsed(),
        took[0],
        took[3],
        took[4],
        took[1],
        how.1,
        took[2],
        t.elapsed() - t_made,
    );
    First { token: Some(token), ..first }
}

/// A draft with its look, as [`drafted`] found or made it.
pub(super) struct Drafted {
    pub(super) image: WorkingImage,
    /// The file's sensor data, when it was unpacked for it.
    pub(super) unpacked: Option<crate::raw::RawMosaic>,
    /// Where the draft came from, and whether its look was kept with it or measured now.
    how: (&'static str, &'static str),
    /// The cache got a file for it just now: its budget is due a check ([`trim`]).
    pub(super) wrote: bool,
    /// Reading (the cache; or unpacking, with the camera's JPEG read beside it), making the
    /// draft, the look; and of the reading, the unpack and the camera's JPEG, each alone.
    took: [std::time::Duration; 5],
}

/// The draft of the file at `path` for a develop with `settings`, with the look a new edit
/// starts with (`look`: its camera's learned one): from the cache in `root`, or made from the
/// sensor data and kept there with the look measured on it. `None` when there is none to be
/// had, or `abort` was set on the way. Touches nothing but the cache: whose draft it is, and
/// whether anyone may see it, is the caller's business.
pub(super) fn drafted(
    root: &std::path::Path,
    path: &std::path::Path,
    settings: &crate::develop_source::RawSettings,
    look: Option<&str>,
    abort: &std::sync::atomic::AtomicBool,
    cache_budget_bytes: u64,
) -> Option<Drafted> {
    let aborted = || abort.load(Ordering::Relaxed);
    let t = std::time::Instant::now();
    let (mut kept, mut jpeg, mut unpacked) = (super::draft::kept(root, path, settings), None, None);
    let (mut t_unpack, mut t_jpeg) = Default::default();
    let from = if kept.is_some() { "the cache" } else { "the sensor data" };
    if kept.is_none() {
        // The camera's own JPEG, which the look is measured against, is decoded meanwhile.
        let (raw, teacher) = std::thread::scope(|s| {
            let teacher = s.spawn(|| (camera_jpeg(path), t.elapsed()));
            let raw = crate::raw::decode_mosaic(path, abort, settings.rev);
            t_unpack = t.elapsed();
            let (teacher, took) = teacher.join().unwrap_or_default();
            t_jpeg = took;
            (raw, teacher)
        });
        jpeg = Some(teacher);
        unpacked = Some(raw.ok()?);
    }
    let t_read = t.elapsed();
    if aborted() {
        return None;
    }
    let kept = match (kept.take(), &unpacked) {
        (Some(kept), _) => kept,
        (None, Some(raw)) => super::draft::make(raw, settings).ok()?,
        (None, None) => return None,
    };
    let mut image = super::draft::image_from(&kept, settings).filter(|_| !aborted())?;
    let t_draft = t.elapsed();
    // The look: the one kept with the draft, or measured now and kept for the next time.
    let base = super::draft::look_base(look);
    let mut wrote = false;
    let how = match kept.look_from(base) {
        Some(measured) => {
            image.camera_look = Some(measured);
            "kept"
        }
        None => {
            let jpeg = jpeg.unwrap_or_else(|| camera_jpeg(path));
            image.camera_look = measure_look(&image, look, jpeg.as_ref());
            if aborted() {
                return None;
            }
            // Without the camera's JPEG (no tool to read it, none in the file) the look is the
            // camera's as it is. The draft is shown with it; kept as this photo's it would be
            // taken for a measured one for good, so the next open tries again.
            let look = image.camera_look.clone().filter(|_| jpeg.is_some()).map(|text| super::draft::KeptLook { base, text });
            if look.is_some() || unpacked.is_some() {
                wrote = super::draft::remember(root, path, settings, &super::draft::Kept { look, ..kept }, cache_budget_bytes);
            }
            if jpeg.is_some() {
                "measured"
            } else {
                "not measured, no camera JPEG:"
            }
        }
    };
    Some(Drafted { image, unpacked, how: (from, how), wrote, took: [t_read, t_draft - t_read, t.elapsed() - t_draft, t_unpack, t_jpeg] })
}

/// Photos further along the filmstrip than the neighbours, whose drafts are made ahead.
pub struct Ahead {
    /// Nearest first.
    pub ids: Vec<i64>,
    /// The file, the record shown and the camera's look of one of them, read when its turn
    /// comes; `None` for one that has no reachable RAW.
    pub resolve: Box<dyn Fn(i64) -> Option<ToPrepare> + Send>,
}

impl Ahead {
    pub fn none() -> Ahead {
        Ahead { ids: Vec::new(), resolve: Box::new(|_| None) }
    }
}

/// Make sure the cache in `root` holds the draft and its look of each photo `ahead`, so that
/// opening it shows its first picture without unpacking or measuring anything. Last of all the
/// worker's work and given up at the claim's trip, between two photos and inside one. Nothing
/// becomes resident and nothing is announced: the cache is keyed by the file, so what is made
/// here can only ever be that file's draft, whatever catalog or claim comes next.
pub(crate) fn drafts_ahead(claim: &JobClaim<DevelopStatus>, root: &std::path::Path, ahead: &Ahead, prep: &Prep) -> usize {
    let abort = &claim.abort;
    if prep.cache_budget_bytes == 0 {
        return 0; // nothing made here would be kept
    }
    let (t, mut made) = (std::time::Instant::now(), 0);
    for id in &ahead.ids {
        if abort.load(Ordering::Relaxed) {
            break;
        }
        let Some(ToPrepare { path, record, look, .. }) = (ahead.resolve)(*id) else { continue };
        let Some(settings) = Want::for_open(record.as_deref(), prep.new_engine).drafted() else { continue };
        if abort.load(Ordering::Relaxed) {
            break;
        }
        if drafted(root, &path, &settings, look.as_deref(), abort, prep.cache_budget_bytes).is_some_and(|d| d.wrote) {
            made += 1;
        }
    }
    if made > 0 {
        // Once for the pass: what was written counts against the budget like any decode.
        trim(root, prep);
        eprintln!("develop: {made} drafts made ahead in {:.2?}", t.elapsed());
    }
    made
}

/// Bring the RAW cache in `root` back under its budget after drafts were written to it: the
/// decodes are trimmed as they are written, a draft is not.
pub(super) fn trim(root: &std::path::Path, prep: &Prep) {
    super::cache::trim_in(root, crate::raw::decoder_version(), prep.cache_budget_bytes);
}

/// `neighbours` with those whose picture `cached` says is in the cache first, each group in
/// the order given (N+1 before N−1): a read from the cache is there in a fraction of a second.
fn cached_first<'a>(neighbours: &'a [ToPrepare], cached: impl Fn(&ToPrepare) -> bool) -> Vec<&'a ToPrepare> {
    let (there, to_make): (Vec<&ToPrepare>, Vec<&ToPrepare>) = neighbours.iter().partition(|n| cached(n));
    there.into_iter().chain(to_make).collect()
}

/// [`with_token`] for a draft that stands in for `want`: with the settings `want` asks for.
/// The draft itself may have been made for another record of the same develop but for its
/// sharpening (`Want::drafted_as`); what is edited on it is stamped with what is announced.
fn draft_source(probe: DevelopSource, token: &SourceToken, want: &Want) -> DevelopSource {
    match with_token(probe, token) {
        DevelopSource::Raw { camera, megapixels, bits, decoder, token, camera_ev, camera_look, as_shot_wb, engine, raw_settings, draft, no_sharpening, engine_note, lens } => DevelopSource::Raw {
            raw_settings: if draft { want.drafted().or(raw_settings) } else { raw_settings },
            camera,
            megapixels,
            bits,
            decoder,
            token,
            camera_ev,
            camera_look,
            as_shot_wb,
            engine,
            draft,
            no_sharpening,
            engine_note,
            lens,
        },
        other => other,
    }
}

/// The look new edits of an engine-3 image start with: the one its draft was given, so that the
/// image replaces the draft without a change of colour and the measurement is made once, at
/// screen size; measured on the image itself where no draft was made ([`match_camera`]).
/// Engine 2's exposure match is the image's own, as ever.
pub(crate) fn look_of(path: &std::path::Path, image: &mut WorkingImage, look: Option<&str>, draft: Option<&WorkingImage>) {
    match (&image.made_by, draft.and_then(|d| d.camera_look.clone())) {
        (MadeBy::Engine3 { settings, .. }, Some(measured)) if settings.burst.is_empty() => image.camera_look = Some(measured),
        _ => match_camera(path, image, look),
    }
}

/// Insert a neighbour's image under this claim, as `catalog`'s photo; `false` when the claim
/// was tripped (nothing is inserted: [`insert_unless_tripped`]), refused (budget), or taken
/// back out because the claim was superseded meanwhile — either way, stop preloading.
pub(crate) fn preload_insert(
    claim: &JobClaim<DevelopStatus>,
    catalog: CatalogIdentity,
    token: &SourceToken,
    image: Arc<WorkingImage>,
) -> bool {
    if insert_unless_tripped(claim, catalog, token, image) != Some(true) {
        return false;
    }
    if claim.abort.load(Ordering::Relaxed) || !claim.slot.owns() {
        with_resident(|r| r.remove(token));
        return false;
    }
    true
}

/// Make `image` resident under `token` as `catalog`'s photo, unless `claim` is tripped:
/// `None` then, and nothing is inserted; else whether the budget took it.
///
/// The ownership check comes **before** the insert, under the set's own lock (#259). Every
/// ownership change — a newer claim (`begin_as` trips, then [`claim`] re-keys), a close, a
/// catalog switch (`trip_and_clear_all` trips, then releases) — trips the old claim's flag
/// before it takes this lock to release or re-key. So either this insert's hold comes first
/// and that release removes the image, or it comes after and sees the flag: a tripped
/// worker's decode is never resident after the release meant to remove it, not even for an
/// instant. Only the flag is read under the lock: the set stays a leaf (no slot lock).
fn insert_unless_tripped(
    claim: &JobClaim<DevelopStatus>,
    catalog: CatalogIdentity,
    token: &SourceToken,
    image: Arc<WorkingImage>,
) -> Option<bool> {
    let inserted = with_resident(|r| (!claim.abort.load(Ordering::Relaxed)).then(|| r.insert(catalog, token.clone(), image)));
    #[cfg(test)]
    tests::after_insert();
    inserted
}

/// The outcome of a worker's publish step.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Published {
    /// The image is resident and this claim's slot says so.
    Resident,
    /// The set refused the image; the slot stays "preparing" until `done` clears it.
    OverBudget,
    /// A newer claim took the family between the decode and here: this worker's image is
    /// gone again and the newer claim's slot and images are untouched.
    Superseded,
}

/// Make a decoded image resident under this claim's token, as `catalog`'s photo, and say so
/// in the slot — or, if the claim was superseded, leave it out or take it back out. A
/// tripped claim inserts nothing ([`insert_unless_tripped`], #259). The slot is checked
/// after the insert as well, because the slot lock and the resident lock are never held
/// together (the set is a leaf): whatever took the slot without tripping this claim's flag
/// first still finds no stale image left behind.
pub(crate) fn publish(
    claim: &JobClaim<DevelopStatus>,
    catalog: CatalogIdentity,
    photo_id: i64,
    token: &SourceToken,
    image: Arc<WorkingImage>,
) -> Published {
    let generation = claim.job;
    match insert_unless_tripped(claim, catalog, token, image) {
        None => return Published::Superseded,
        Some(false) => return Published::OverBudget,
        Some(true) => {}
    }
    claim.slot.publish(|job| DevelopStatus { job, photo_id, generation, resident: true });
    if claim.slot.owns() {
        Published::Resident
    } else {
        with_resident(|r| r.remove(token));
        Published::Superseded
    }
}

/// Put on `image` what new edits of this frame need to look as its camera made it
/// ([`camera_match`]).
pub(crate) fn match_camera(path: &std::path::Path, image: &mut WorkingImage, look: Option<&str>) {
    (image.camera_ev, image.camera_look) = camera_match(path, image, look);
}

/// Engine 2's exposure offset, or the look engine 3's records carry. `look`: the camera's, if
/// learned.
pub(crate) fn camera_match(path: &std::path::Path, image: &WorkingImage, look: Option<&str>) -> (Option<f32>, Option<String>) {
    if matches!(image.made_by, MadeBy::Engine2 { .. }) {
        return (measure_camera_ev(path, image), None);
    }
    let t = std::time::Instant::now();
    let matched = measure_look(image, look, camera_jpeg(path).as_ref());
    eprintln!("develop: camera look ({}) in {:.2?}", if look.is_some() { "learned" } else { "general" }, t.elapsed());
    (None, matched)
}

/// The camera's own JPEG of the frame at `path`: the app's preview when it has one, and
/// otherwise the same picture without the preview's making (`thumbnails::camera_picture`).
fn camera_jpeg(path: &std::path::Path) -> Option<image::RgbImage> {
    crate::thumbnails::camera_picture(path)
}

/// The look a new edit of `image` starts with (`look::of_photo`): `look`, the camera's learned
/// one, or the general one, refined by `jpeg`.
fn measure_look(image: &WorkingImage, look: Option<&str>, jpeg: Option<&image::RgbImage>) -> Option<String> {
    let camera = look.and_then(|l| super::look::unpack(l).ok());
    super::look::of_photo(image, camera.as_ref(), jpeg)
}

/// How far this frame's camera JPEG sits from the camera transform's as-shot render, in EV
/// (`linear::camera_match_ev` on a 256 px copy of the camera's frame against the app's own
/// preview, which is oriented and already converted to sRGB). `None` when there is no
/// preview or the frames differ in shape; the caller's records then carry no offset.
fn measure_camera_ev(path: &std::path::Path, image: &WorkingImage) -> Option<f32> {
    let t = std::time::Instant::now();
    let preview = crate::thumbnails::preview_bytes(path).ok()?;
    let camera = image::load_from_memory(&preview).ok()?.to_rgb8();
    let t_prev = t.elapsed();
    let small = crate::plugins::edit::linear::downscale_linear(&image.picture(crate::framing::Framing::Camera), 256);
    let t_down = t.elapsed();
    let ev = crate::plugins::edit::linear::camera_match_ev(&small, &camera);
    eprintln!("develop: camera match {ev:?} EV in {:.2?} (preview {t_prev:.2?}, downscale {:.2?}, match {:.2?})", t.elapsed(), t_down - t_prev, t.elapsed() - t_down);
    ev
}

/// The decoder's 16-bit linear output as engine 2's f32 working image: normalized to
/// sensor white, oriented for display.
pub fn working_image_from(d: crate::raw::LinearDecode) -> WorkingImage {
    use image::{DynamicImage, Rgb32FImage};
    use rayon::prelude::*;
    // 200 million values for a 67 MP decode: across cores, it is part of every cache hit.
    let f: Vec<f32> = d.rgb16.par_iter().map(|&v| v as f32 / 65535.0).collect();
    let frames = d.frames.oriented(d.orientation, d.width, d.height);
    let img = Rgb32FImage::from_raw(d.width, d.height, f).expect("rgb16 length matches its dimensions");
    let mut dynimg = DynamicImage::ImageRgb32F(img);
    dynimg.apply_orientation(d.orientation);
    WorkingImage {
        area: Arc::new(dynimg.into_rgb32f()),
        frames,
        made_by: MadeBy::Engine2 { instead: None },
        cam_mul: d.cam_mul,
        pre_mul: d.pre_mul,
        rgb_cam: d.rgb_cam,
        wbct: d.wbct,
        decoder: crate::raw::decoder_version(),
        camera_ev: None,
        camera_look: None,
        lens: d.lens,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use crate::develop::{resident, resident_bytes, serial, test_image};

    fn state() -> (AppState, crate::test_support::TestTmpDir) {
        // The resident set is process-global and now survives a claim for the photos it
        // keeps: every test starts from an empty one (callers hold `serial()`).
        release_all();
        let dir = crate::test_support::TestTmpDir::new("develop-session");
        let root = dir.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        let catalog = Catalog::open(&dir.join("t.chairphoto"), &root).unwrap();
        let state = AppState::default();
        *state.catalog.lock().unwrap() = Some(catalog);
        (state, dir)
    }

    fn raw_probe() -> DevelopSource {
        DevelopSource::Raw { camera: "Test".into(), megapixels: 1.0, bits: 16, decoder: "test".into(), token: None, camera_ev: None, camera_look: None, as_shot_wb: None, engine: 2, raw_settings: None, no_sharpening: false, draft: false, engine_note: None, lens: None }
    }

    /// The open catalog's identity: the one the tests' photo ids are read from.
    fn cat(state: &AppState) -> CatalogIdentity {
        crate::app::catalog_identity(state).unwrap()
    }

    fn decode_claim(state: &AppState, photo_id: i64) -> JobClaim<DevelopStatus> {
        decode_claim_with(state, photo_id, &[])
    }

    fn decode_claim_with(state: &AppState, photo_id: i64, neighbours: &[i64]) -> JobClaim<DevelopStatus> {
        match claim(state, cat(state), photo_id, &Want::Engine2, raw_probe(), neighbours).unwrap() {
            Claimed::Decode(c) => c,
            Claimed::Adopted(_, t) => panic!("expected a decode claim, got an adoption of {t:?}"),
            Claimed::Ready(s) => panic!("expected a decode claim, got {s:?}"),
        }
    }

    fn token_of(claim: &JobClaim<DevelopStatus>, photo_id: i64) -> SourceToken {
        SourceToken::Working { photo_id, generation: claim.job }
    }

    /// A picture that cannot be made is `Failed` with its reason. The decoder knows the camera, so
    /// it is not `Unsupported`.
    #[test]
    fn a_picture_that_cannot_be_made_is_a_failure_with_its_reason() {
        struct Sources(std::sync::Mutex<Vec<DevelopSource>>);
        impl crate::app::EventSink for Sources {
            fn send(&self, e: CoreEvent) {
                if let CoreEvent::DevelopSource(e) = e {
                    self.0.lock().unwrap().push(e.source);
                }
            }
        }
        let _serial = serial();
        let (state, dir) = state();
        let seen = Arc::new(Sources(Default::default()));
        assert!(state.set_events(seen.clone()));
        let photo = ToPrepare { photo_id: 1, path: dir.join("gone.ARW"), look: None, record: None, asked: std::time::Instant::now() };
        let claim = decode_claim(&state, 1);
        prepare(claim, state.clone(), cat(&state), state.jobs.develop_order.ticket(), (photo, Want::Engine2), raw_probe(), false, (Vec::new(), Ahead::none()), Prep { cache_budget_bytes: 0, preload: false, new_engine: 2 });
        let seen = seen.0.lock().unwrap();
        assert!(matches!(&seen[..], [DevelopSource::Failed { reason }] if !reason.is_empty()), "{seen:?}");
        assert!(state.jobs.develop.status().unwrap().is_none(), "the slot is free");
    }

    /// The two RAW engines: the open photo asked for again with a record of the other engine
    /// (a version switch) is a new claim and a new decode — the resident image is released,
    /// not handed over — and the same engine again is answered at once.
    #[test]
    fn the_other_engines_record_never_gets_the_resident_image() {
        let _serial = serial();
        let (state, _dir) = state();
        let a = decode_claim(&state, 1);
        let ta = token_of(&a, 1);
        assert_eq!(publish(&a, cat(&state), 1, &ta, test_image(8, 8)), Published::Resident);
        let settings = crate::develop::engine3::new_settings();
        let three = Want::Engine3(settings.clone());
        let Claimed::Decode(b) = claim(&state, cat(&state), 1, &three, raw_probe(), &[]).unwrap() else { panic!("engine 2's image was handed over") };
        assert!(a.abort.load(Ordering::Relaxed));
        assert_eq!(resident_bytes(), 0);

        let mut image = test_image(8, 8).clone_for_test();
        image.made_by = MadeBy::Engine3 { settings, clipped: Arc::new(crate::plugins::edit::ClipMap { bits: vec![0; 8] }), no_sharpening: false, on_card: false };
        assert_eq!(publish(&b, cat(&state), 1, &token_of(&b, 1), Arc::new(image)), Published::Resident);
        assert!(matches!(
            claim(&state, cat(&state), 1, &three, raw_probe(), &[]).unwrap(),
            Claimed::Ready(DevelopSource::Raw { engine: 3, raw_settings: Some(_), engine_note: None, token: Some(_), .. })
        ));
        assert!(matches!(claim(&state, cat(&state), 1, &Want::Engine2, raw_probe(), &[]).unwrap(), Claimed::Decode(_)));
    }

    /// The same with another amount of sharpening: the resident image is released and the older
    /// token names nothing, so neither a frame nor a Library render pairs one amount's record
    /// with the other's image.
    #[test]
    fn another_amount_of_sharpening_never_gets_the_resident_image() {
        let _serial = serial();
        let (state, _dir) = state();
        let with = |percent| crate::develop_source::RawSettings {
            sharpen: crate::develop_source::Sharpen::of(percent),
            ..crate::develop::engine3::new_settings()
        };
        let made = |percent| {
            let mut image = test_image(8, 8).clone_for_test();
            let clipped = Arc::new(crate::plugins::edit::ClipMap { bits: vec![0; 8] });
            image.made_by = MadeBy::Engine3 { settings: with(percent), clipped, no_sharpening: percent == 0, on_card: false };
            Arc::new(image)
        };
        let open = |percent| claim(&state, cat(&state), 1, &Want::Engine3(with(percent)), raw_probe(), &[]).unwrap();
        let Claimed::Decode(a) = open(100) else { panic!("nothing is resident") };
        let ta = token_of(&a, 1);
        assert_eq!(publish(&a, cat(&state), 1, &ta, made(100)), Published::Resident);
        assert!(with_resident(|r| r.find_photo(cat(&state), 1, &Want::Engine3(with(40)), For::Screen)).is_none());
        let Claimed::Decode(b) = open(40) else { panic!("the other amount's image was handed over") };
        assert!(a.abort.load(Ordering::Relaxed) && resident(&ta).is_none());
        // The superseded worker lands late: its image goes nowhere.
        assert_ne!(publish(&a, cat(&state), 1, &ta, made(100)), Published::Resident);
        assert_eq!(resident_bytes(), 0);
        assert_eq!(publish(&b, cat(&state), 1, &token_of(&b, 1), made(40)), Published::Resident);
        let Claimed::Ready(DevelopSource::Raw { raw_settings, no_sharpening, .. }) = open(40) else { panic!("resident") };
        assert_eq!((raw_settings, no_sharpening), (Some(with(40)), false));
        // The front end hears that a photo is one that is not sharpened.
        let Claimed::Decode(c) = open(0) else { panic!("off is an amount like any other") };
        assert_eq!(publish(&c, cat(&state), 1, &token_of(&c, 1), made(0)), Published::Resident);
        assert!(matches!(open(0), Claimed::Ready(DevelopSource::Raw { no_sharpening: true, .. })));
    }

    // --- the first picture (develop::draft) ---------------------------------------------------

    fn draft_token(claim: &JobClaim<DevelopStatus>, photo_id: i64) -> SourceToken {
        SourceToken::Draft { photo_id, generation: claim.job }
    }

    fn new3() -> Want {
        Want::New { engine3: true }
    }

    fn claim3(state: &AppState, photo_id: i64, neighbours: &[i64]) -> JobClaim<DevelopStatus> {
        match claim(state, cat(state), photo_id, &new3(), raw_probe(), neighbours).unwrap() {
            Claimed::Decode(c) => c,
            _ => panic!("expected a decode claim"),
        }
    }

    fn engine3_image() -> Arc<WorkingImage> {
        let mut image = test_image(8, 8).clone_for_test();
        let settings = crate::develop::engine3::new_settings();
        image.made_by = MadeBy::Engine3 { settings, clipped: Arc::new(crate::plugins::edit::ClipMap { bits: vec![0; 8] }), no_sharpening: false, on_card: false };
        Arc::new(image)
    }

    fn a_draft() -> Arc<WorkingImage> {
        crate::develop::draft::tests::image(&crate::develop::engine3::new_settings())
    }

    const PREP: Prep = Prep { cache_budget_bytes: 1 << 30, preload: true, new_engine: 3 };

    /// A file that is no RAW, with a draft of it in the cache under `root`: a first picture
    /// that needs no decoder.
    fn kept_draft(dir: &std::path::Path, root: &std::path::Path, name: &str) -> PathBuf {
        use crate::develop::draft;
        let file = dir.join(name);
        std::fs::write(&file, name.as_bytes()).unwrap();
        let settings = crate::develop::engine3::new_settings();
        let raw = draft::tests::frame(chairphoto_rawdev::Cfa::Bayer([0, 1, 1, 2]), 2 * draft::LONG_SIDE + 40, 240);
        draft::remember(root, &file, &settings, &draft::make(&raw, &settings).unwrap(), 1 << 30);
        file
    }

    fn first(claim: &JobClaim<DevelopStatus>, state: &AppState, root: &std::path::Path, photo_id: i64, path: &std::path::Path) -> First {
        first_picture(claim, cat(state), root, (photo_id, path), &new3(), None, &PREP, std::time::Instant::now())
    }

    /// The draft is resident before the image and announced as what it is: a token of its own
    /// kind, the engine, settings and look the image will have, and still being prepared. The
    /// image then comes beside it under the working token, with the draft's look.
    #[test]
    fn the_draft_is_shown_before_the_image_and_says_it_is_one() {
        let _serial = serial();
        let (state, dir) = state();
        let file = kept_draft(&dir, &dir.join("cache"), "1.ARW");
        let a = claim3(&state, 1, &[]);
        assert!(matches!(current(&state, cat(&state), 1, raw_probe()), DevelopSource::Preview { preparing: true }));

        let First { token, unpacked } = first(&a, &state, &dir.join("cache"), 1, &file);
        assert_eq!(token, Some(draft_token(&a, 1)));
        assert!(unpacked.is_none(), "from the cache: the file was not read");
        let draft = resident(&draft_token(&a, 1)).expect("the draft is resident");
        assert!(draft.is_draft() && draft.camera_look.is_some());
        assert!(resident(&token_of(&a, 1)).is_none(), "the working token names no draft");
        let status = state.jobs.develop.status().unwrap().unwrap();
        assert_eq!((status.photo_id, status.resident), (1, false), "the picture is still being prepared");
        let DevelopSource::Raw { token, draft: true, engine: 3, raw_settings, camera_look, .. } = current(&state, cat(&state), 1, raw_probe()) else {
            panic!("a draft is announced as one")
        };
        assert_eq!(token, Some(format!("d:1:{}", a.job)));
        assert_eq!((raw_settings, &camera_look), (Some(crate::develop::engine3::new_settings()), &draft.camera_look));

        // The image lands: it takes the draft's look and the working token.
        let mut image = engine3_image().clone_for_test();
        look_of(&file, &mut image, None, Some(&draft));
        assert_eq!(image.camera_look, draft.camera_look);
        assert_eq!(publish(&a, cat(&state), 1, &token_of(&a, 1), Arc::new(image)), Published::Resident);
        let DevelopSource::Raw { token, draft: false, camera_look: landed, .. } = current(&state, cat(&state), 1, raw_probe()) else { panic!("the image") };
        assert_eq!((token, landed), (Some(format!("w:1:{}", a.job)), camera_look), "nothing changes colour");
        assert!(resident(&draft_token(&a, 1)).is_some(), "a frame asked of the draft a moment ago still finds it");
        // Engine 2's exposure match and a merged burst's look are the image's own.
        let mut two = test_image(8, 8).clone_for_test();
        look_of(&file, &mut two, None, Some(&draft));
        assert_eq!(two.camera_look, None);
    }

    /// **Forced.** A draft that is finished after its claim was tripped lands nowhere: after a
    /// newer open of the same photo has published its image, after an open of another photo,
    /// after a close. And one inserted in the instant before the claim is superseded takes
    /// itself back out.
    #[test]
    fn a_late_draft_lands_nowhere() {
        let _serial = serial();
        let (state, dir) = state();
        let root = dir.join("cache");
        let file = kept_draft(&dir, &root, "1.ARW");
        // The same photo opened again with other settings; the newer claim's image is there.
        let a = claim3(&state, 1, &[]);
        let with = crate::develop_source::RawSettings { denoise: 0.5, ..crate::develop::engine3::new_settings() };
        let Claimed::Decode(b) = claim(&state, cat(&state), 1, &Want::Engine3(with.clone()), raw_probe(), &[]).unwrap() else { panic!() };
        let mut image = engine3_image().clone_for_test();
        image.made_by = MadeBy::Engine3 { settings: with, clipped: Arc::new(crate::plugins::edit::ClipMap { bits: vec![0; 8] }), no_sharpening: false, on_card: false };
        assert_eq!(publish(&b, cat(&state), 1, &token_of(&b, 1), Arc::new(image)), Published::Resident);
        let late = first(&a, &state, &root, 1, &file);
        assert!(late.token.is_none(), "the older open's draft is not announced");
        assert!(!preload_insert(&a, cat(&state), &draft_token(&a, 1), a_draft()));
        assert!(resident(&draft_token(&a, 1)).is_none() && resident(&draft_token(&b, 1)).is_none());
        assert_eq!(with_resident(|r| r.len()), 1, "only the newer claim's image");
        assert!(matches!(current(&state, cat(&state), 1, raw_probe()), DevelopSource::Raw { draft: false, token: Some(_), .. }));

        // Another photo was opened.
        let c = claim3(&state, 2, &[]);
        assert!(first(&b, &state, &root, 1, &file).token.is_none());
        assert_eq!(resident_bytes(), 0);
        // Develop was closed.
        close(&state, state.jobs.develop_order.ticket()).unwrap();
        assert!(first(&c, &state, &root, 2, &file).token.is_none());
        assert_eq!(resident_bytes(), 0);

        // Superseded between the insert and the slot check.
        let d = claim3(&state, 1, &[]);
        let other = state.clone();
        let ran = at_next_insert(move || {
            let _ = other.jobs.develop.begin(&other.catalog, |job| DevelopStatus { job, photo_id: 9, generation: job, resident: false });
        });
        assert!(first(&d, &state, &root, 1, &file).token.is_none());
        assert!(ran() && resident(&draft_token(&d, 1)).is_none());
        assert_eq!(resident_bytes(), 0);
    }

    /// A draft is its photo's, its catalog's and its claim's: a step keeps the drafts of the
    /// photo opened and of its neighbours under the new claim and releases every other; a
    /// draft never makes its photo "adopted", and no working image is looked up by a draft.
    #[test]
    fn a_draft_for_one_photo_is_never_another_photos() {
        let _serial = serial();
        let (state, dir) = state();
        let a = claim3(&state, 1, &[2, 3]);
        for photo in [1, 2, 3] {
            assert!(preload_insert(&a, cat(&state), &draft_token(&a, photo), a_draft()));
        }
        assert!(with_resident(|r| r.draft_of(cat(&state), 1, a.job)).is_some());
        for want in [new3(), Want::Engine3(crate::develop::engine3::new_settings()), Want::Engine2, Want::New { engine3: false }] {
            assert!(with_resident(|r| r.find_photo(cat(&state), 1, &want, For::Screen)).is_none(), "{want:?}: a render outside the session took a draft");
        }

        // A step to photo 2, whose neighbours are 1 and 4: a decode claim, not an adoption.
        let b = claim3(&state, 2, &[1, 4]);
        assert!(a.abort.load(Ordering::Relaxed));
        for photo in [1, 2, 3] {
            assert!(resident(&draft_token(&a, photo)).is_none(), "the previous claim's draft tokens name nothing");
            assert!(resident(&token_of(&b, photo)).is_none(), "no draft became a working image");
        }
        assert!(resident(&draft_token(&b, 2)).is_some() && resident(&draft_token(&b, 1)).is_some());
        assert!(resident(&draft_token(&b, 3)).is_none(), "photo 3 is no longer adjacent");
        assert!(with_resident(|r| r.draft_of(cat(&state), 4, b.job)).is_none());
        // Its first picture is the draft made ahead, as it is.
        let ahead = first(&b, &state, &dir.join("no-cache"), 2, &dir.join("gone.ARW"));
        assert_eq!(ahead.token, Some(draft_token(&b, 2)));

        // A version developed otherwise: the photo's draft is not that picture's.
        let other = Want::Engine3(crate::develop_source::RawSettings { denoise: 0.5, ..crate::develop::engine3::new_settings() });
        let Claimed::Decode(c) = claim(&state, cat(&state), 2, &other, raw_probe(), &[1]).unwrap() else { panic!() };
        assert!(resident(&draft_token(&c, 2)).is_none() && resident(&draft_token(&c, 1)).is_some());
        // Engine 2 has no draft.
        let Claimed::Decode(e) = claim(&state, cat(&state), 1, &Want::Engine2, raw_probe(), &[]).unwrap() else { panic!() };
        assert!(resident(&draft_token(&e, 1)).is_none());
        assert_eq!(resident_bytes(), 0);

        // Another catalog's photo of the same id.
        let f = claim3(&state, 1, &[]);
        assert!(preload_insert(&f, cat(&state), &draft_token(&f, 1), a_draft()));
        let first_catalog = cat(&state);
        *state.catalog.lock().unwrap() = Some(Catalog::open(&dir.join("b.chairphoto"), &dir.join("b")).unwrap());
        assert_ne!(first_catalog, cat(&state));
        assert!(with_resident(|r| r.draft_of(cat(&state), 1, f.job)).is_none());
        assert!(matches!(current(&state, cat(&state), 1, raw_probe()), DevelopSource::Preview { preparing: true }), "not the other catalog's draft");
        let g = claim3(&state, 1, &[]);
        assert!(resident(&draft_token(&g, 1)).is_none() && resident(&draft_token(&f, 1)).is_none());
        assert_eq!(resident_bytes(), 0);
    }

    /// A token and an image of different kinds are never paired, whoever asks.
    #[test]
    fn a_draft_and_an_image_never_share_a_token() {
        let _serial = serial();
        let (state, _dir) = state();
        let a = claim3(&state, 1, &[]);
        assert!(!preload_insert(&a, cat(&state), &token_of(&a, 1), a_draft()), "a draft under a working token");
        assert!(!preload_insert(&a, cat(&state), &draft_token(&a, 1), engine3_image()), "an image under a draft token");
        assert_eq!(publish(&a, cat(&state), 1, &token_of(&a, 1), a_draft()), Published::OverBudget);
        assert_eq!(resident_bytes(), 0);
    }

    /// The worker, whole: the draft is announced first; when the image behind it cannot be made
    /// the draft goes too, and the failure is the last word. A file engine 3 cannot take has no
    /// draft at all.
    #[test]
    fn the_worker_announces_the_draft_first_and_takes_it_back_when_no_image_follows() {
        struct Sources(std::sync::Mutex<Vec<DevelopSource>>);
        impl crate::app::EventSink for Sources {
            fn send(&self, e: CoreEvent) {
                if let CoreEvent::DevelopSource(e) = e {
                    self.0.lock().unwrap().push(e.source);
                }
            }
        }
        let _serial = serial();
        let _cache = crate::thumbnails::tests::test_lock();
        let (state, dir) = state();
        std::env::set_var("XDG_CACHE_HOME", dir.join("xdg"));
        let seen = Arc::new(Sources(Default::default()));
        assert!(state.set_events(seen.clone()));
        let file = kept_draft(&dir, &crate::develop::cache::root(), "1.ARW");
        let run = |photo_id: i64, path: PathBuf| {
            let claim = claim3(&state, photo_id, &[]);
            let photo = ToPrepare { photo_id, path, look: None, record: None, asked: std::time::Instant::now() };
            prepare(claim, state.clone(), cat(&state), state.jobs.develop_order.ticket(), (photo, new3()), raw_probe(), false, (Vec::new(), Ahead::none()), PREP);
            std::mem::take(&mut *seen.0.lock().unwrap())
        };
        let events = run(1, file);
        assert!(matches!(&events[..], [DevelopSource::Raw { draft: true, token: Some(_), .. }, DevelopSource::Failed { .. }]), "{events:?}");
        assert_eq!(resident_bytes(), 0, "the draft does not outlive the failure");
        assert!(state.jobs.develop.status().unwrap().is_none());

        let junk = dir.join("2.ARW");
        std::fs::write(&junk, b"no sensor data").unwrap();
        let events = run(2, junk);
        assert!(matches!(&events[..], [DevelopSource::Failed { .. }]), "{events:?}");
        assert_eq!(resident_bytes(), 0);
    }

    /// With a real RAW at `CHAIRPHOTO_RAW_FIXTURE` (and a neighbour at `_2`): the worker on a
    /// first open and on a cache hit. The draft is announced before the image both times, the
    /// image has the draft's look, the second open measures nothing, and the neighbour's draft
    /// is there before the open photo's image. The `develop:` lines say what each step took.
    #[test]
    fn fixture_the_worker_shows_the_draft_then_the_image() {
        let Ok(fixture) = std::env::var("CHAIRPHOTO_RAW_FIXTURE") else {
            println!("SKIPPED: fixture_the_worker_shows_the_draft_then_the_image — set CHAIRPHOTO_RAW_FIXTURE");
            return;
        };
        struct Sources(std::sync::Mutex<Vec<(DevelopSource, bool)>>, i64);
        impl crate::app::EventSink for Sources {
            fn send(&self, e: CoreEvent) {
                if let CoreEvent::DevelopSource(e) = e {
                    // Whether the neighbour's draft is resident when this is announced.
                    let ahead = with_resident(|r| r.draft_of_any(self.1)).is_some();
                    self.0.lock().unwrap().push((e.source, ahead));
                }
            }
        }
        let _serial = serial();
        let _cache = crate::thumbnails::tests::test_lock();
        let (state, dir) = state();
        std::env::set_var("XDG_CACHE_HOME", dir.join("xdg"));
        let seen = Arc::new(Sources(Default::default(), 2));
        assert!(state.set_events(seen.clone()));
        let neighbours = |asked| match std::env::var("CHAIRPHOTO_RAW_FIXTURE_2") {
            Ok(second) => vec![ToPrepare { photo_id: 2, path: second.into(), record: None, look: None, asked }],
            Err(_) => Vec::new(),
        };
        let mut looks = Vec::new();
        for round in ["first open", "cache hit"] {
            let asked = std::time::Instant::now();
            let probe = crate::develop_source::probe_source(std::path::Path::new(&fixture));
            let claim = match claim(&state, cat(&state), 1, &new3(), probe.clone(), &[2]).unwrap() {
                Claimed::Decode(c) => c,
                _ => panic!("{round}: expected a decode claim"),
            };
            let photo = ToPrepare { photo_id: 1, path: fixture.clone().into(), look: None, record: None, asked };
            prepare(claim, state.clone(), cat(&state), state.jobs.develop_order.ticket(), (photo, new3()), probe, false, (neighbours(asked), Ahead::none()), PREP);
            let events = std::mem::take(&mut *seen.0.lock().unwrap());
            let [(DevelopSource::Raw { draft: true, camera_look: first, engine: 3, .. }, _), (DevelopSource::Raw { draft: false, camera_look: last, engine: 3, .. }, ahead)] = &events[..] else {
                panic!("{round}: {events:?}")
            };
            assert!(first.is_some() && first == last, "{round}: the image has the draft's look");
            assert!(!*ahead, "{round}: nothing is made beside the open photo's develop");
            assert_eq!(with_resident(|r| r.draft_of_any(2)).is_some(), !neighbours(asked).is_empty(), "{round}: the neighbour's draft follows it");
            looks.push(first.clone());
            close(&state, state.jobs.develop_order.ticket()).unwrap();
        }
        assert_eq!(looks[0], looks[1], "the kept look is the measured one");
    }

    /// Neighbours get their first pictures ahead, silently and under the claim: resident as
    /// drafts, the slot untouched, and nothing once the claim is tripped.
    #[test]
    fn neighbours_get_their_drafts_ahead_under_the_claim() {
        let _serial = serial();
        let _cache = crate::thumbnails::tests::test_lock();
        let (state, dir) = state();
        std::env::set_var("XDG_CACHE_HOME", dir.join("xdg"));
        let root = crate::develop::cache::root();
        let neighbour = |photo_id: i64| ToPrepare {
            photo_id,
            path: kept_draft(&dir, &root, &format!("{photo_id}.ARW")),
            record: None,
            look: None,
            asked: std::time::Instant::now(),
        };
        let neighbours = [neighbour(2), neighbour(3)];
        let a = claim3(&state, 1, &[2, 3]);
        preload_neighbours(&a, cat(&state), &neighbours, &PREP);
        for photo in [2, 3] {
            let draft = resident(&draft_token(&a, photo)).expect("made ahead");
            assert!(draft.is_draft() && draft.camera_look.is_some());
            assert!(resident(&token_of(&a, photo)).is_none());
        }
        let status = state.jobs.develop.status().unwrap().unwrap();
        assert_eq!((status.photo_id, status.resident), (1, false), "the slot is the open photo's");

        // The step: the open answers with the draft at once.
        let ticket = state.jobs.develop_order.ticket();
        let photo = ToPrepare { photo_id: 3, path: dir.join("3.ARW"), record: None, look: None, asked: std::time::Instant::now() };
        let answer = open(&state, ticket, cat(&state), photo, raw_probe(), Vec::new(), Ahead::none()).unwrap();
        // Under the new claim's own number. The slot is not asked for it: this file is no RAW,
        // so the worker behind the open fails and clears the slot whenever it gets there.
        let stale = format!("d:3:{}", a.job);
        assert!(matches!(&answer, DevelopSource::Raw { draft: true, token: Some(t), engine: 3, .. } if t.starts_with("d:3:") && *t != stale), "{answer:?}");

        // A tripped claim makes none.
        close(&state, state.jobs.develop_order.ticket()).unwrap();
        preload_neighbours(&a, cat(&state), &neighbours, &PREP);
        assert_eq!(resident_bytes(), 0);
    }

    /// Drafts further along the filmstrip: each photo's draft and look end up in the cache,
    /// nearest first, and nowhere else — nothing resident, the slot untouched. A photo with no
    /// RAW, one whose version is not engine 3's, and one that cannot be read are passed over;
    /// a second pass finds everything there; a tripped claim reads no photo at all.
    #[test]
    fn drafts_further_along_are_made_ready_in_the_cache_and_nowhere_else() {
        use crate::develop::draft;
        let _serial = serial();
        let _cache = crate::thumbnails::tests::test_lock();
        let (state, dir) = state();
        std::env::set_var("XDG_CACHE_HOME", dir.join("xdg"));
        let root = dir.join("rawcache");
        let settings = crate::develop::engine3::new_settings();
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        for id in [5, 7, 9] {
            kept_draft(&dir, &root, &format!("{id}.ARW"));
        }
        std::fs::write(dir.join("8.ARW"), b"not a raw").unwrap();
        for id in [5, 9] {
            camera_jpeg_of(&dir.join(format!("{id}.ARW")));
        }
        let ahead = Ahead {
            ids: vec![5, 6, 7, 8, 9],
            resolve: Box::new({
                let (dir, asked) = (dir.to_path_buf(), asked.clone());
                move |id| {
                    asked.lock().unwrap().push(id);
                    let record = (id == 7).then(|| r#"{"engine":2,"display":"camera.2"}"#.to_string());
                    // 6 has no reachable RAW.
                    (id != 6).then(|| ToPrepare { photo_id: id, path: dir.join(format!("{id}.ARW")), record, look: None, asked: std::time::Instant::now() })
                }
            }),
        };
        let a = claim3(&state, 1, &[2]);
        assert_eq!(drafts_ahead(&a, &root, &ahead, &PREP), 2, "5 and 9");
        assert_eq!(*asked.lock().unwrap(), [5, 6, 7, 8, 9]);
        for (name, ready) in [("5.ARW", true), ("9.ARW", true), ("7.ARW", false)] {
            let kept = draft::kept(&root, &dir.join(name), &settings).expect("kept");
            assert_eq!(kept.look_from(draft::look_base(None)).is_some(), ready, "{name}");
        }
        assert_eq!(resident_bytes(), 0, "a draft made ahead is nobody's until its photo is opened");
        let status = state.jobs.develop.status().unwrap().unwrap();
        assert_eq!((status.photo_id, status.resident), (1, false));
        assert_eq!(drafts_ahead(&a, &root, &ahead, &PREP), 0, "all there");
        // Opened, its first picture needs nothing but the cache.
        let b = claim3(&state, 5, &[]);
        let first = first(&b, &state, &root, 5, &dir.join("5.ARW"));
        assert!(first.token.is_some() && first.unpacked.is_none());
        // The claim before is tripped: it reads nothing more.
        asked.lock().unwrap().clear();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(drafts_ahead(&a, &root, &ahead, &PREP), 0);
        assert!(asked.lock().unwrap().is_empty() && !root.exists());
    }

    /// The camera's JPEG of the file at `path`, for a look to be measured against: a preview in
    /// the cache, since no decoder opens these files.
    fn camera_jpeg_of(path: &std::path::Path) {
        let picture = image::RgbImage::from_fn(300, 200, |x, y| image::Rgb([(x / 2) as u8, (y + 20) as u8, ((x + y) / 3) as u8]));
        crate::thumbnails::tests::plant_preview(path, &picture);
    }

    fn ahead_of(dir: &std::path::Path, ids: &[i64], asked: &Arc<std::sync::Mutex<Vec<i64>>>, at: impl Fn(i64) + Send + 'static) -> Ahead {
        let (dir, asked) = (dir.to_path_buf(), asked.clone());
        Ahead {
            ids: ids.to_vec(),
            resolve: Box::new(move |id| {
                asked.lock().unwrap().push(id);
                at(id);
                Some(ToPrepare { photo_id: id, path: dir.join(format!("{id}.ARW")), record: None, look: None, asked: std::time::Instant::now() })
            }),
        }
    }

    /// A look that could not be measured against the camera's JPEG (no tool to read it, a
    /// file without one) is the camera's as it is: the draft is shown with it, and it is not
    /// kept as this photo's. The next time the JPEG can be read, the look is measured and kept.
    #[test]
    fn a_look_measured_without_the_cameras_jpeg_is_not_kept() {
        use crate::develop::draft;
        let _serial = serial();
        let _cache = crate::thumbnails::tests::test_lock();
        let (state, dir) = state();
        std::env::set_var("XDG_CACHE_HOME", dir.join("xdg"));
        let root = dir.join("rawcache");
        let settings = crate::develop::engine3::new_settings();
        let file = kept_draft(&dir, &root, "5.ARW");
        let asked = Arc::default();
        let a = claim3(&state, 1, &[]);
        for _ in 0..2 {
            drafts_ahead(&a, &root, &ahead_of(&dir, &[5], &asked, |_| ()), &PREP);
            assert!(draft::kept(&root, &file, &settings).expect("the draft stays").look.is_none(), "a look nobody measured was kept");
        }
        let shown = first(&a, &state, &root, 5, &file).token.and_then(|t| resident(&t)).expect("the draft");
        assert!(shown.camera_look.is_some(), "the draft is shown with the camera's look");
        assert!(draft::kept(&root, &file, &settings).unwrap().look.is_none());
        camera_jpeg_of(&file);
        assert_eq!(drafts_ahead(&a, &root, &ahead_of(&dir, &[5], &asked, |_| ()), &PREP), 1);
        assert!(draft::kept(&root, &file, &settings).unwrap().look_from(draft::look_base(None)).is_some());
    }

    /// Drafts made ahead stay within the cache's budget, the oldest going first; with no cache
    /// at all (0 GB) no photo is even read.
    #[test]
    fn drafts_made_ahead_keep_to_the_cache_budget() {
        let _serial = serial();
        let _cache = crate::thumbnails::tests::test_lock();
        let (state, dir) = state();
        std::env::set_var("XDG_CACHE_HOME", dir.join("xdg"));
        let root = dir.join("rawcache");
        for id in [5, 6, 7] {
            camera_jpeg_of(&kept_draft(&dir, &root, &format!("{id}.ARW")));
        }
        let one = crate::develop::cache::usage_bytes_in(&root) / 3;
        let asked: Arc<std::sync::Mutex<Vec<i64>>> = Arc::default();
        let a = claim3(&state, 1, &[]);
        let none = Prep { cache_budget_bytes: 0, ..PREP };
        assert_eq!(drafts_ahead(&a, &root, &ahead_of(&dir, &[5, 6, 7], &asked, |_| ()), &none), 0);
        assert!(asked.lock().unwrap().is_empty(), "photos were read for a cache that keeps nothing");
        let small = Prep { cache_budget_bytes: one * 2 + one / 2, ..PREP };
        assert_eq!(drafts_ahead(&a, &root, &ahead_of(&dir, &[5, 6, 7], &asked, |_| ()), &small), 3);
        let used = crate::develop::cache::usage_bytes_in(&root);
        assert!(used <= small.cache_budget_bytes && used >= one * 2, "{used} of {}", small.cache_budget_bytes);
    }

    /// **Forced.** The claim is tripped while the drafts ahead are being made: the photo being
    /// read then is given up and no further one is read.
    #[test]
    fn drafts_ahead_stop_at_a_trip_in_the_middle() {
        use crate::develop::draft;
        let _serial = serial();
        let _cache = crate::thumbnails::tests::test_lock();
        let (state, dir) = state();
        std::env::set_var("XDG_CACHE_HOME", dir.join("xdg"));
        let root = dir.join("rawcache");
        let settings = crate::develop::engine3::new_settings();
        for id in [5, 6, 7] {
            camera_jpeg_of(&kept_draft(&dir, &root, &format!("{id}.ARW")));
        }
        let asked: Arc<std::sync::Mutex<Vec<i64>>> = Arc::default();
        let a = claim3(&state, 1, &[]);
        let trip = {
            let state = state.clone();
            move |id| {
                if id == 6 {
                    close(&state, state.jobs.develop_order.ticket()).unwrap();
                }
            }
        };
        assert_eq!(drafts_ahead(&a, &root, &ahead_of(&dir, &[5, 6, 7], &asked, trip), &PREP), 1, "only the one before the trip");
        assert_eq!(*asked.lock().unwrap(), [5, 6]);
        let looks: Vec<bool> = [5, 6, 7].iter().map(|id| draft::kept(&root, &dir.join(format!("{id}.ARW")), &settings).unwrap().look.is_some()).collect();
        assert_eq!(looks, [true, false, false]);
    }

    /// A draft that serves another record of the same develop but for its sharpening (no draft
    /// is sharpened) is announced with the settings of the record now asked for, not with
    /// those of the record it was made for: an edit starting on it is stamped with them.
    #[test]
    fn a_draft_is_announced_with_the_settings_now_asked_for() {
        let _serial = serial();
        let (state, dir) = state();
        let other = {
            let mut s = crate::develop::engine3::new_settings();
            s.sharpen = Some(crate::develop_source::Sharpen { amount: 40, ..s.sharpen.expect("new edits are sharpened") });
            s
        };
        assert_ne!(other, crate::develop::engine3::new_settings());
        let a = claim3(&state, 1, &[]);
        assert!(preload_insert(&a, cat(&state), &draft_token(&a, 1), crate::develop::draft::tests::image(&other)));
        let photo = ToPrepare { photo_id: 1, path: dir.join("1.ARW"), record: None, look: None, asked: std::time::Instant::now() };
        let answer = open(&state, state.jobs.develop_order.ticket(), cat(&state), photo, raw_probe(), Vec::new(), Ahead::none()).unwrap();
        let DevelopSource::Raw { draft: true, raw_settings: Some(announced), .. } = &answer else { panic!("{answer:?}") };
        assert_eq!(*announced, crate::develop::engine3::new_settings());
    }

    /// Neighbours whose picture is in the cache come before those that must be developed.
    #[test]
    fn neighbours_in_the_cache_are_loaded_first() {
        let n = |photo_id: i64| ToPrepare { photo_id, path: PathBuf::from(format!("{photo_id}.ARW")), record: None, look: None, asked: std::time::Instant::now() };
        let order = |cached: &[i64]| cached_first(&[n(2), n(3), n(4)], |p| cached.contains(&p.photo_id)).iter().map(|p| p.photo_id).collect::<Vec<_>>();
        assert_eq!(order(&[]), [2, 3, 4]);
        assert_eq!(order(&[3]), [3, 2, 4]);
        assert_eq!(order(&[4, 3]), [3, 4, 2]);
    }

    /// **Forced.** Opening another photo trips the first claim, releases its image, and
    /// the first token names nothing from then on.
    #[test]
    fn open_for_another_photo_trips_the_previous_claim() {
        let _serial = serial();
        let (state, _dir) = state();
        let a = decode_claim(&state, 1);
        let ta = token_of(&a, 1);
        assert_eq!(publish(&a, cat(&state), 1, &ta, test_image(8, 8)), Published::Resident);
        assert!(resident(&ta).is_some());
        assert!(matches!(current(&state, cat(&state), 1, raw_probe()), DevelopSource::Raw { token: Some(_), .. }));

        let b = decode_claim(&state, 2);

        assert!(a.abort.load(Ordering::Relaxed), "the first worker is told to stop");
        assert!(!b.abort.load(Ordering::Relaxed));
        assert!(resident(&ta).is_none(), "the first photo's image is released at the claim");
        assert_eq!(resident_bytes(), 0);
        assert!(!a.slot.owns());
        let status = state.jobs.develop.status().unwrap().unwrap();
        assert_eq!((status.photo_id, status.resident), (2, false));
        // The first photo now reads as "not this claim": the probe without a token.
        assert!(matches!(current(&state, cat(&state), 1, raw_probe()), DevelopSource::Raw { token: None, .. }));
        assert!(matches!(current(&state, cat(&state), 2, raw_probe()), DevelopSource::Preview { preparing: true }));
    }

    /// **Forced.** A decode that finishes after a newer open has claimed the family must not
    /// stay resident, and must not disturb what the newer claim published.
    #[test]
    fn a_superseded_decode_releases_only_its_own_image() {
        let _serial = serial();
        let (state, _dir) = state();
        let a = decode_claim(&state, 1);
        let b = decode_claim(&state, 2);
        let (ta, tb) = (token_of(&a, 1), token_of(&b, 2));
        // B is fast (a cached decode, later) and publishes first.
        assert_eq!(publish(&b, cat(&state), 2, &tb, test_image(8, 8)), Published::Resident);
        // A's straggler arrives with its 800 MB.
        assert_eq!(publish(&a, cat(&state), 1, &ta, test_image(8, 8)), Published::Superseded);

        assert!(resident(&ta).is_none(), "the superseded image is gone again");
        assert!(resident(&tb).is_some(), "and the owner's image was not touched");
        let status = state.jobs.develop.status().unwrap().unwrap();
        assert_eq!((status.job, status.photo_id, status.resident), (b.job, 2, true));
        // And A's terminal clear is a no-op on B's slot.
        a.slot.clear();
        assert!(state.jobs.develop.status().unwrap().is_some());
    }

    /// The source answer for a resident photo says which lens tables its image carries —
    /// what the Darkroom's Lens switch offers.
    #[test]
    fn the_raw_answer_carries_the_images_lens_tables() {
        let _serial = serial();
        let (state, _dir) = state();
        let a = decode_claim(&state, 1);
        let ta = token_of(&a, 1);
        let mut img = WorkingImage::clone_for_test(&test_image(8, 8));
        img.lens = Some(crate::lens::LensCorrection {
            source: "Sony built-in".into(),
            vignetting: Some(crate::lens::Radial { knots: vec![0.0, 1.0], values: vec![1.0, 1.5] }),
            distortion: None,
            chromatic: None,
        });
        assert_eq!(publish(&a, cat(&state), 1, &ta, Arc::new(img)), Published::Resident);
        match current(&state, cat(&state), 1, raw_probe()) {
            DevelopSource::Raw { token: Some(_), lens, .. } => assert_eq!(
                lens,
                Some(LensInfo { source: "Sony built-in".into(), vignetting: true, distortion: false, chromatic: false })
            ),
            other => panic!("{other:?}"),
        }
    }

    /// The source answer for a resident photo carries the camera match its image was
    /// prepared with, so the Darkroom can stamp it on a new record.
    #[test]
    fn the_raw_answer_carries_the_images_camera_match() {
        let _serial = serial();
        let (state, _dir) = state();
        let a = decode_claim(&state, 1);
        let ta = token_of(&a, 1);
        let mut img = WorkingImage::clone_for_test(&test_image(8, 8));
        img.camera_ev = Some(-1.5);
        img.camera_look = Some("1.abc".into());
        assert_eq!(publish(&a, cat(&state), 1, &ta, Arc::new(img)), Published::Resident);
        match current(&state, cat(&state), 1, raw_probe()) {
            DevelopSource::Raw { token: Some(_), camera_ev, .. } => assert_eq!(camera_ev, Some(-1.5)),
            other => panic!("{other:?}"),
        }
        let json = serde_json::to_value(current(&state, cat(&state), 1, raw_probe())).unwrap();
        assert_eq!((&json["cameraEv"], &json["cameraLook"]), (&serde_json::json!(-1.5), &serde_json::json!("1.abc")));
        close(&state, crate::app::editing::develop_ticket(&state)).unwrap();
        a.slot.clear();
    }

    /// Leaving Develop trips the claim and releases the image; the token it minted is then
    /// refused (a 404 on `edit://`), never answered with other pixels.
    #[test]
    fn close_releases_the_image_and_the_stale_token_names_nothing() {
        let _serial = serial();
        let (state, _dir) = state();
        let a = decode_claim(&state, 1);
        let ta = token_of(&a, 1);
        assert_eq!(publish(&a, cat(&state), 1, &ta, test_image(8, 8)), Published::Resident);

        close(&state, crate::app::editing::develop_ticket(&state)).unwrap();

        assert!(a.abort.load(Ordering::Relaxed));
        assert!(resident(&ta).is_none());
        assert_eq!(resident_bytes(), 0);
        close(&state, crate::app::editing::develop_ticket(&state)).unwrap(); // idempotent
        // The slot is still the worker's to clear (close trips; it does not unpublish), and
        // the photo reads as preparing until it does — the frontend has left anyway.
        a.slot.clear();
        assert!(matches!(current(&state, cat(&state), 1, raw_probe()), DevelopSource::Raw { token: None, .. }));
    }

    /// The same photo opened again while resident answers from the current claim without
    /// decoding again or releasing anything.
    #[test]
    fn reopening_the_resident_photo_answers_without_a_new_claim() {
        let _serial = serial();
        let (state, _dir) = state();
        let a = decode_claim(&state, 1);
        let ta = token_of(&a, 1);
        assert_eq!(publish(&a, cat(&state), 1, &ta, test_image(8, 8)), Published::Resident);

        match claim(&state, cat(&state), 1, &Want::Engine2, raw_probe(), &[]).unwrap() {
            Claimed::Ready(DevelopSource::Raw { token: Some(t), .. }) => assert_eq!(t, ta.to_query()),
            other => panic!("expected the resident token, got {:?}", matches!(other, Claimed::Decode(_))),
        }
        assert!(!a.abort.load(Ordering::Relaxed), "the running claim is not tripped");
        assert!(resident(&ta).is_some());
    }

    /// Opening a non-RAW takes no claim but still releases whatever the previous open left
    /// resident. (Slice 8 removed the engine switch; a RAW always prepares.)
    #[test]
    fn an_open_that_prepares_nothing_still_releases_the_previous_image() {
        let _serial = serial();
        let (state, _dir) = state();
        let a = decode_claim(&state, 1);
        let ta = token_of(&a, 1);
        assert_eq!(publish(&a, cat(&state), 1, &ta, test_image(8, 8)), Published::Resident);

        assert!(matches!(claim(&state, cat(&state), 2, &Want::Engine2, DevelopSource::Jpeg, &[]).unwrap(), Claimed::Ready(DevelopSource::Jpeg)));
        assert!(a.abort.load(Ordering::Relaxed));
        assert!(resident(&ta).is_none());
    }

    /// **Forced.** Stepping to a photo the previous claim preloaded as a neighbour adopts
    /// its image at once — no load, no preview state — under the new claim's generation.
    /// The previous claim's tokens name nothing afterwards, and the previous current photo
    /// stays only because it is a neighbour of the new one.
    #[test]
    fn stepping_to_a_preloaded_neighbour_adopts_it_and_keeps_only_the_new_neighbours() {
        let _serial = serial();
        let (state, _dir) = state();
        let a = decode_claim_with(&state, 1, &[2, 3]);
        let (t1, t2, t3) = (token_of(&a, 1), token_of(&a, 2), token_of(&a, 3));
        assert_eq!(publish(&a, cat(&state), 1, &t1, test_image(8, 8)), Published::Resident);
        assert!(preload_insert(&a, cat(&state), &t2, test_image(8, 8)));
        assert!(preload_insert(&a, cat(&state), &t3, test_image(8, 8)));

        // The user steps to photo 2, whose neighbours are 1 and 4 (3 is no longer adjacent).
        let (b, token) = match claim(&state, cat(&state), 2, &Want::Engine2, raw_probe(), &[1, 4]).unwrap() {
            Claimed::Adopted(b, token) => (b, token),
            _ => panic!("a preloaded neighbour must be adopted, not decoded again"),
        };
        assert_eq!(token, token_of(&b, 2));
        assert!(a.abort.load(Ordering::Relaxed), "the previous worker is told to stop");
        assert!(resident(&token).is_some(), "photo 2's pixels survived the step");
        assert!(resident(&token_of(&b, 1)).is_some(), "photo 1 stays: it is a neighbour now");
        for old in [&t1, &t2, &t3] {
            assert!(resident(old).is_none(), "the previous claim's tokens name nothing: {old:?}");
        }
        assert!(resident(&token_of(&b, 3)).is_none(), "photo 3 is no longer adjacent: released");
        let status = state.jobs.develop.status().unwrap().unwrap();
        assert_eq!((status.photo_id, status.resident), (2, true));
        assert!(matches!(current(&state, cat(&state), 2, raw_probe()), DevelopSource::Raw { token: Some(_), .. }));
    }

    /// **Forced.** A tripped worker that finishes a neighbour after a newer claim took the
    /// family takes its insert back out, and stops preloading.
    #[test]
    fn a_superseded_preload_takes_itself_back_out() {
        let _serial = serial();
        let (state, _dir) = state();
        let a = decode_claim_with(&state, 1, &[2]);
        let _b = decode_claim(&state, 5);
        let late = token_of(&a, 2);
        assert!(!preload_insert(&a, cat(&state), &late, test_image(8, 8)), "refused: the claim is gone");
        assert!(resident(&late).is_none());
        assert_eq!(resident_bytes(), 0);
    }

    // --- ownership before insert, and the catalog (#259) ----------------------------------

    thread_local! {
        /// Run by every insert attempt right after the resident set's lock is released
        /// (`insert_unless_tripped`): where a test looks at the set between a worker's insert
        /// and its own ownership checks.
        static AFTER_INSERT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn after_insert() {
        if let Some(hook) = AFTER_INSERT.with(|h| h.borrow_mut().take()) {
            hook();
        }
    }

    /// Run `f` at the next insert attempt on this thread; returns whether it ran.
    fn at_next_insert(f: impl FnOnce() + 'static) -> impl Fn() -> bool {
        let ran = std::rc::Rc::new(std::cell::Cell::new(false));
        let mark = ran.clone();
        AFTER_INSERT.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                mark.set(true);
                f();
            }))
        });
        move || ran.get()
    }

    /// **Forced.** A worker whose claim a catalog switch tripped publishes afterwards: its
    /// decode is never resident, not even between its insert and its slot check — the instant
    /// in which, before #259, a new catalog's render or claim for the same id could take it
    /// (review L1). The check comes before the insert, under the set's lock.
    #[test]
    fn a_tripped_worker_never_makes_its_decode_resident() {
        let _serial = serial();
        let (state, _dir) = state();
        let a = decode_claim(&state, 1);
        let ta = token_of(&a, 1);
        crate::app::catalogs::detach_catalog_and_trip_jobs(&state).unwrap();
        let seen: std::rc::Rc<std::cell::Cell<Option<bool>>> = std::rc::Rc::default();
        let look = seen.clone();
        let probe = ta.clone();
        let ran = at_next_insert(move || look.set(Some(resident(&probe).is_some())));
        assert_eq!(publish(&a, crate::app::CatalogIdentity::unopened(9), 1, &ta, test_image(8, 8)), Published::Superseded);
        assert!(ran(), "the insert was attempted");
        assert_eq!(seen.get(), Some(false), "resident between the insert and the slot check");
        assert_eq!(resident_bytes(), 0);

        // The same for a neighbour's preload.
        let tn = token_of(&a, 2);
        let look = seen.clone();
        let probe = tn.clone();
        let _ran = at_next_insert(move || look.set(Some(resident(&probe).is_some())));
        assert!(!preload_insert(&a, crate::app::CatalogIdentity::unopened(9), &tn, test_image(8, 8)));
        assert_eq!(seen.get(), Some(false), "a tripped preload resident between insert and check");
    }

    /// A develop claim belongs to the catalog its photo was read from: one made for a catalog
    /// no longer open fails closed before it trips anything, and a claim in another catalog
    /// adopts nothing of a decode resident for the first catalog's photo with the same id.
    #[test]
    fn a_claim_is_its_catalogs_and_adopts_only_its_catalogs_decodes() {
        let _serial = serial();
        let (state, dir) = state();
        let a = cat(&state);
        let running = decode_claim(&state, 1);
        let ta = token_of(&running, 1);
        assert_eq!(publish(&running, a, 1, &ta, test_image(37, 23)), Published::Resident);

        // B opens (its photo 1 is another photo); A's view, not yet told, steps to photo 2.
        let b_catalog = Catalog::open(&dir.join("b.chairphoto"), &dir.join("b")).unwrap();
        *state.catalog.lock().unwrap() = Some(b_catalog);
        let b = cat(&state);
        assert!(matches!(claim(&state, a, 2, &Want::Engine2, raw_probe(), &[1]), Err(e) if e == crate::app::CATALOG_CHANGED));
        assert!(!running.abort.load(Ordering::Relaxed), "the refused claim tripped nothing");

        // B's own open of its photo 1 adopts nothing of A's decode: it decodes, and A's goes.
        match claim(&state, b, 1, &Want::Engine2, raw_probe(), &[]).unwrap() {
            Claimed::Decode(_) => {}
            Claimed::Adopted(_, t) => panic!("B adopted A's decode of photo 1 as {t:?}"),
            Claimed::Ready(s) => panic!("B answered from A's decode: {s:?}"),
        }
        assert_eq!(resident_bytes(), 0, "A's decode was released, not kept for B");
    }

    // --- the order of opens and closes (#203, #225) ---------------------------------------

    /// **Forced order.** ← Library and straight back: the pool runs the new open's claim
    /// before the close made ahead of it. The close then takes no effect — the newer claim's
    /// worker is not tripped and its slot and image stay.
    #[test]
    fn a_close_made_before_an_open_does_not_trip_the_open_that_ran_first() {
        let _serial = serial();
        let (state, _dir) = state();
        let order = &state.jobs.develop_order;
        let (t_close, t_open) = (order.ticket(), order.ticket());
        let b = match order.apply(t_open, || claim(&state, cat(&state), 2, &Want::Engine2, raw_probe(), &[])).unwrap() {
            Some(Claimed::Decode(b)) => b,
            _ => panic!("the open claims"),
        };
        let tb = token_of(&b, 2);
        assert_eq!(publish(&b, cat(&state), 2, &tb, test_image(8, 8)), Published::Resident);

        close(&state, t_close).unwrap();

        assert!(!b.abort.load(Ordering::Relaxed), "the late close did not trip the newer claim");
        assert!(resident(&tb).is_some(), "nor release its image");
        let status = state.jobs.develop.status().unwrap().unwrap();
        assert_eq!((status.job, status.photo_id, status.resident), (b.job, 2, true));
        // A close made after the open still releases it.
        close(&state, order.ticket()).unwrap();
        assert!(b.abort.load(Ordering::Relaxed));
        assert!(resident(&tb).is_none());
    }

    /// **Forced order** (#225, probe P6). The open of photo 2 is stuck reading its RAW header;
    /// photo 3's open, made later, claims meanwhile. When photo 2's open reaches its claim it
    /// takes nothing — photo 3's worker runs on — and answers that it was superseded. An open
    /// older than a close that took effect claims nothing either.
    #[test]
    fn an_open_that_answers_after_a_newer_one_claims_nothing() {
        let _serial = serial();
        let (state, dir) = state();
        let order = &state.jobs.develop_order;
        let (t2, t3) = (order.ticket(), order.ticket());
        let b = match order.apply(t3, || claim(&state, cat(&state), 3, &Want::Engine2, raw_probe(), &[])).unwrap() {
            Some(Claimed::Decode(b)) => b,
            _ => panic!("the newer open claims"),
        };

        let late = open(&state, t2, cat(&state), ToPrepare { photo_id: 2, path: dir.join("photos/2.ARW"), record: None, look: None, asked: std::time::Instant::now() }, raw_probe(), Vec::new(), Ahead::none());

        assert_eq!(late.unwrap_err(), DEVELOP_SUPERSEDED);
        assert!(!b.abort.load(Ordering::Relaxed), "photo 3's worker runs on");
        let status = state.jobs.develop.status().unwrap().unwrap();
        assert_eq!((status.job, status.photo_id), (b.job, 3));

        let (t_open, t_close) = (order.ticket(), order.ticket());
        close(&state, t_close).unwrap();
        assert!(b.abort.load(Ordering::Relaxed), "the close took effect");
        let late = open(&state, t_open, cat(&state), ToPrepare { photo_id: 4, path: dir.join("photos/4.ARW"), record: None, look: None, asked: std::time::Instant::now() }, raw_probe(), Vec::new(), Ahead::none());
        assert_eq!(late.unwrap_err(), DEVELOP_SUPERSEDED);
        let status = state.jobs.develop.status().unwrap().unwrap();
        assert_eq!(status.photo_id, 3, "no claim was made for photo 4");
        b.slot.clear();
    }

    /// The session status stays after the worker's success (it describes the open photo,
    /// not the worker), so a remount re-attaches to the resident image; after Develop is
    /// closed the same status reads as "not resident", never as preparing forever.
    #[test]
    fn the_session_outlives_its_worker_but_not_its_image() {
        let _serial = serial();
        let (state, _dir) = state();
        let a = decode_claim(&state, 1);
        let t = token_of(&a, 1);
        assert_eq!(publish(&a, cat(&state), 1, &t, test_image(8, 8)), Published::Resident);
        // The worker ends here on success — it does not clear the slot.
        assert!(matches!(current(&state, cat(&state), 1, raw_probe()), DevelopSource::Raw { token: Some(_), .. }));
        match claim(&state, cat(&state), 1, &Want::Engine2, raw_probe(), &[]).unwrap() {
            Claimed::Ready(DevelopSource::Raw { token: Some(q), .. }) => assert_eq!(q, t.to_query()),
            _ => panic!("reopening the resident photo must answer at once"),
        }
        close(&state, crate::app::editing::develop_ticket(&state)).unwrap();
        assert!(matches!(current(&state, cat(&state), 1, raw_probe()), DevelopSource::Raw { token: None, .. }));
    }

    /// A photo the decode cache holds loads from it without calling LibRaw: the "file" here
    /// is not a RAW at all, so a decode would fail — the cache hit is the only way through.
    #[test]
    fn a_cached_decode_loads_without_the_decoder() {
        let dir = crate::test_support::TestTmpDir::new("develop-cache-hit");
        let root = dir.join("cache");
        let file = dir.join("a.ARW");
        std::fs::write(&file, b"not a raw file").unwrap();
        let key = super::super::cache::CacheKey::for_file(&file).unwrap();
        let d = crate::raw::LinearDecode {
            width: 4,
            height: 2,
            frames: crate::framing::Frames::whole(4, 2),
            rgb16: (0..24).collect(),
            orientation: image::metadata::Orientation::NoTransforms,
            cam_mul: [1.0; 4],
            pre_mul: [1.0; 4],
            rgb_cam: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            wbct: Vec::new(),
            lens: None,
        };
        super::super::cache::write_in(&root, &key, &d).unwrap();
        let abort = std::sync::atomic::AtomicBool::new(false);
        let (got, from) = load_linear_in(&root, &file, &abort, u64::MAX).unwrap();
        assert_eq!(from, "cache");
        assert_eq!(got.rgb16, d.rgb16);
        // Change the file: the key changes, it is a miss, and the decoder is asked (and
        // refuses a text file) — never the stale decode.
        std::fs::write(&file, b"not a raw file, now longer").unwrap();
        assert!(load_linear_in(&root, &file, &abort, u64::MAX).is_err());
    }
}

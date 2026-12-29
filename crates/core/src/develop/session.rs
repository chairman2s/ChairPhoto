//! The `develop` job family: one claim per opened photo. `open` claims, probes, and starts
//! the worker on its own thread (never the image pool — a two-second decode must not
//! block tile serving); the worker loads the working image — from the `.rawf` decode cache
//! when it can, else LibRaw, writing the cache — publishes it, emits `develop:source`, and
//! then prepares the neighbours (N+1, then N−1) into the same claim's memory budget without
//! announcing them. `close` trips the claim. Every step is preceded by an abort check, so a
//! switch mid-decode stops at the next one and clears only its own slot.
//!
//! The slot describes the open session, not the worker: it stays set (`resident: true`)
//! after the worker ends, until the next claim or a failure clears it. Readers check the
//! resident set too, so a slot that outlives its image (a `close` after the worker ended)
//! reads as "not resident", never as other pixels.

use crate::app::{CoreEvent, EventSink};
use super::{release_all, with_resident, Want};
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
}

/// The `.rawf` cache budget this catalog's settings ask for, in bytes.
pub(crate) fn cache_budget_bytes(state: &AppState) -> u64 {
    prep_settings(state).cache_budget_bytes
}

fn prep_settings(state: &AppState) -> Prep {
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
        Claimed::Decode(claim) => (claim, DevelopSource::Preview { preparing: true }, false),
    };
    let neighbours = if prep.preload { neighbours } else { Vec::new() };
    let state = state.clone();
    std::thread::Builder::new()
        .name(format!("develop-decode-{photo_id}"))
        .spawn(move || prepare(claim, state, catalog, ticket, (photo, want), probe, current_ready, neighbours, prep))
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
                DevelopSource::Preview { preparing: true }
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
                MadeBy::Engine3 { settings, .. } => Some(settings.clone()),
                MadeBy::Engine2 { .. } => None,
            }),
            no_sharpening: resident_image.as_ref().is_some_and(|i| matches!(i.made_by, MadeBy::Engine3 { no_sharpening: true, .. })),
            engine_note: resident_image.as_ref().and_then(|i| match &i.made_by {
                MadeBy::Engine2 { instead } => instead.clone(),
                MadeBy::Engine3 { .. } => None,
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
    let root = super::cache::root();
    let engine3 = |s: &crate::develop_source::RawSettings| super::engine3::load(&root, path, s, &[], abort, cache_budget_bytes);
    let mut instead = None;
    match want {
        Want::Engine3(settings) => return engine3(settings).map_err(|e| e.to_string()),
        Want::Burst(settings, frames) => {
            return super::engine3::load(&root, path, settings, frames, abort, cache_budget_bytes).map_err(|e| e.to_string())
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
    (ToPrepare { photo_id, path, look, .. }, want): (ToPrepare, Want),
    probe: DevelopSource,
    current_ready: bool,
    neighbours: Vec<ToPrepare>,
    prep: Prep,
) {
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
        let (mut image, from) = match load_image(&path, &want, &abort, prep.cache_budget_bytes) {
            Ok(d) => d,
            Err(e) => {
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
        match_camera(&path, &mut image, look.as_deref());
        let image = Arc::new(image);
        if aborted() {
            return fail();
        }
        eprintln!("develop: photo {photo_id} ready from {from} in {:.2?}", t.elapsed());
        let token = SourceToken::Working { photo_id, generation };
        match publish(&claim, catalog, photo_id, &token, image) {
            Published::Resident => emit(with_token(probe, &token)),
            Published::OverBudget => {
                fail();
                emit(DevelopSource::Failed { reason: "working image exceeds the memory budget".into() });
                return;
            }
            Published::Superseded => return,
        }
    }
    preload_neighbours(&claim, catalog, &neighbours, &prep);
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
    for ToPrepare { photo_id: nid, path: npath, record, look } in neighbours {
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
        match_camera(npath, &mut image, look.as_deref());
        if !preload_insert(claim, catalog, &token, Arc::new(image)) {
            return;
        }
        eprintln!("develop: neighbour {nid} preloaded from {from} in {:.2?}", t.elapsed());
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
    let camera = look.and_then(|l| super::look::unpack(l).ok());
    let jpeg = crate::thumbnails::preview_bytes(path).ok().and_then(|b| image::load_from_memory(&b).ok()).map(|i| i.to_rgb8());
    let matched = super::look::of_photo(image, camera.as_ref(), jpeg.as_ref());
    eprintln!("develop: camera look ({}) in {:.2?}", if camera.is_some() { "learned" } else { "general" }, t.elapsed());
    (None, matched)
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
        area: dynimg.into_rgb32f(),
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
        DevelopSource::Raw { camera: "Test".into(), megapixels: 1.0, bits: 16, decoder: "test".into(), token: None, camera_ev: None, camera_look: None, as_shot_wb: None, engine: 2, raw_settings: None, no_sharpening: false, engine_note: None, lens: None }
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
        let photo = ToPrepare { photo_id: 1, path: dir.join("gone.ARW"), look: None, record: None };
        let claim = decode_claim(&state, 1);
        prepare(claim, state.clone(), cat(&state), state.jobs.develop_order.ticket(), (photo, Want::Engine2), raw_probe(), false, Vec::new(), Prep { cache_budget_bytes: 0, preload: false, new_engine: 2 });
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
        image.made_by = MadeBy::Engine3 { settings, clipped: Arc::new(crate::plugins::edit::ClipMap { bits: vec![0; 8] }), no_sharpening: false };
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
            image.made_by = MadeBy::Engine3 { settings: with(percent), clipped, no_sharpening: percent == 0 };
            Arc::new(image)
        };
        let open = |percent| claim(&state, cat(&state), 1, &Want::Engine3(with(percent)), raw_probe(), &[]).unwrap();
        let Claimed::Decode(a) = open(100) else { panic!("nothing is resident") };
        let ta = token_of(&a, 1);
        assert_eq!(publish(&a, cat(&state), 1, &ta, made(100)), Published::Resident);
        assert!(with_resident(|r| r.find_photo(cat(&state), 1, &Want::Engine3(with(40)))).is_none());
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

        let late = open(&state, t2, cat(&state), ToPrepare { photo_id: 2, path: dir.join("photos/2.ARW"), record: None, look: None }, raw_probe(), Vec::new());

        assert_eq!(late.unwrap_err(), DEVELOP_SUPERSEDED);
        assert!(!b.abort.load(Ordering::Relaxed), "photo 3's worker runs on");
        let status = state.jobs.develop.status().unwrap().unwrap();
        assert_eq!((status.job, status.photo_id), (b.job, 3));

        let (t_open, t_close) = (order.ticket(), order.ticket());
        close(&state, t_close).unwrap();
        assert!(b.abort.load(Ordering::Relaxed), "the close took effect");
        let late = open(&state, t_open, cat(&state), ToPrepare { photo_id: 4, path: dir.join("photos/4.ARW"), record: None, look: None }, raw_probe(), Vec::new());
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

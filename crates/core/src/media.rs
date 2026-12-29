//! Blocking render bodies behind the image pool: a photo's thumbnail, preview or zoom tier, an
//! edit render (the `edit` feature) or a face avatar (the `faces` feature), for the job a
//! [`JobKey`] names.
//!
//! [`render_image`] is the runner the GPUI app's [`ImagePool`](crate::image_pool::ImagePool)
//! calls (#101): it returns the decoded, rotated image through the on-disk tier caches, so
//! nothing is encoded only to be decoded again. `render_edit_image` (the `edit` feature) is the
//! Darkroom's frame, rendered from a photo's resolved preview/zoom tier or a resident RAW
//! working image. (The Tauri shell's protocols served the same renders as encoded bytes until
//! #165 removed them.)

use crate::app::AppState;
use crate::catalog::ResolveMode;
use crate::image_pool::{ImageKind, JobKey};
use crate::thumbnails::{preview_bytes, thumbnail_bytes, zoom_bytes};
use image::DynamicImage;
use std::path::PathBuf;

/// One photo tier, resolved: a reachable copy (if any), the user rotation, the cover
/// version's record and the offline thumbnail's key (thumbnails only), and whether it is a
/// video.
struct Resolved {
    absolute: Option<PathBuf>,
    rotation: i64,
    cover: Option<String>,
    /// Where the photo's offline thumbnail is kept (#258): under its catalog's UUID and its
    /// own, never under the photo id another catalog may also use. `None`: none is kept.
    offline: Option<crate::thumbnails::OfflineThumbKey>,
    /// The catalog the photo id was resolved in: a cover render reuses only that catalog's
    /// resident decode (#259).
    catalog: crate::app::CatalogIdentity,
    is_video: bool,
}

/// Gather the path CANDIDATES (pure SQL) and the rotation under a brief lock, then stat them
/// OFF the lock via `pick_existing` so a slow/offline NAS can't serialize the whole app.
/// `pick_existing` still returns the best available copy (local cache > primary > backup);
/// the reachability cache only reorders the stats.
fn resolve(state: &AppState, id: i64, kind: ImageKind) -> Result<Resolved, String> {
    let (candidates, rotation, cover, offline, identity) = {
        let guard = state.catalog.lock().map_err(|e| e.to_string())?;
        let catalog = guard.as_ref().ok_or("no catalog open")?;
        let identity = crate::app::identity_of(catalog);
        let candidates = catalog.photo_path_candidates(id).map_err(|e| e.to_string())?;
        let rotation = catalog.photo_rotation(id).unwrap_or(0);
        // The cover version's settings, when the grid should show a version's look, and the
        // offline thumbnail's key, read in the same hold as the paths: the same photo.
        let (cover, offline) = match kind {
            ImageKind::Thumb => (
                catalog.cover_of(id).ok().flatten().map(|(_, _, json)| json),
                catalog.offline_thumb_key(id).ok().flatten(),
            ),
            _ => (None, None),
        };
        (candidates, rotation, cover, offline, identity)
    };
    let is_video = candidates.iter().any(|c| crate::scanner::is_video(&c.path));
    // A thumbnail has a persistent fallback below, so it resolves in FastDisplay: a
    // cached-unreachable volume is never statted and the grid falls back at once. Preview
    // and zoom have no fallback — they need the original, so they keep strict checking.
    let mode = match kind {
        ImageKind::Thumb => ResolveMode::FastDisplay,
        ImageKind::Preview | ImageKind::Zoom => ResolveMode::OriginalRequired,
    };
    let absolute = crate::volume_health::pick_existing(&candidates, &state.volume_health, mode);
    Ok(Resolved { absolute, rotation, cover, offline, catalog: identity, is_video })
}

/// A decoded image from [`render_image`]: display-ready (oriented, user rotation applied,
/// sRGB) pixels, usually `Rgb8` straight from a cached JPEG.
#[derive(Clone, Debug)]
pub struct DecodedImage {
    pub image: DynamicImage,
    /// A video whose poster frame could not be made (no `ffmpeg`, an unreadable clip): this
    /// is [`video_tile`], not the clip's pixels. A front end can mark it as a video.
    pub video_tile: bool,
    /// A thumbnail rendered from the photo's cover version (`plugins::edit::cover`), not the
    /// original's frame: the version may be cropped, straightened or warped, so anything
    /// placed in the original's coordinates (face boxes) does not line up with it.
    pub cover: bool,
}

impl DecodedImage {
    fn pixels(image: DynamicImage) -> Self {
        Self { image, video_tile: false, cover: false }
    }
}

/// Render one job for a front end that draws decoded pixels (the GPUI app's pool runner):
/// a photo tier through the disk caches, cover thumbnails, the persistent-thumbnail fallback
/// and the user rotation, returning the image.
///
/// The thumb/preview/zoom tiers come from the on-disk JPEG caches — one decode and no
/// re-encode: the user rotation is a pixel permutation. The one encode left is the persistent
/// thumbnail of a *rotated* photo (`thumbnails::encode_rotated_jpeg`). An edit key renders
/// through `render_edit_image`, with no JPEG/PNG. A video with no poster frame is
/// [`video_tile`] ([`DecodedImage::video_tile`]) rather than an error: there is no inline
/// playback (#97).
///
/// It matches on [`JobKey`], whose `Edit` and `Avatar` variants exist only with this crate's
/// `edit` and `faces` features, so the match must live in this crate under those same gates. In
/// a front end it would be gated by the front end's features instead, and Cargo's feature
/// unification can turn the core's on while the front end's is off (another workspace member
/// asked for it) — a non-exhaustive match that fails to compile.
pub fn render_image(state: &AppState, key: JobKey) -> Result<DecodedImage, String> {
    let (id, kind) = match key {
        JobKey::Photo { id, kind } => (id, kind),
        #[cfg(feature = "edit")]
        JobKey::Edit(job) => return render_edit_image(state, &job).map(DecodedImage::pixels),
        // The People view's avatar crop (#223 F1): a small square of a face, not a photo
        // tier — `image_store::runner` submits it to the same pool as any other job.
        #[cfg(feature = "faces")]
        JobKey::Avatar(job) => return crate::plugins::faces::avatar::render_avatar(state, &job).map(DecodedImage::pixels),
    };
    let resolved = resolve(state, id, kind)?;
    let is_video = resolved.is_video;
    match decode_tier(id, kind, resolved) {
        Ok((image, cover)) => Ok(DecodedImage { cover, ..DecodedImage::pixels(image) }),
        Err(e) if is_video => {
            eprintln!("video poster for photo {id}: {e}; showing the video tile");
            Ok(DecodedImage { image: video_tile(), video_tile: true, cover: false })
        }
        Err(e) => Err(e),
    }
}

/// How the error starts when no file of the photo can be found: its storage may only be away.
pub const NO_COPY: &str = "no reachable copy";

/// [`render_image`]'s photo body: the cached tier's JPEG, decoded once and rotated, and
/// whether it is the cover version's render ([`DecodedImage::cover`]).
fn decode_tier(id: i64, kind: ImageKind, resolved: Resolved) -> Result<(DynamicImage, bool), String> {
    let Resolved { absolute, rotation, cover, offline, catalog, .. } = resolved;
    #[cfg(not(feature = "edit"))]
    let _ = catalog;
    let decode = |bytes: &[u8]| image::load_from_memory(bytes).map_err(|e| e.to_string());
    let rotate = |img| crate::thumbnails::rotate_image(img, rotation);
    let Some(absolute) = absolute else {
        let e = format!("{NO_COPY} of photo {id}");
        return match kind {
            // The kept thumbnail is already rotated, and it is this catalog's photo: its key
            // names both by UUID (#258).
            ImageKind::Thumb => {
                let kept = offline.as_ref().and_then(crate::thumbnails::read_persistent_thumb).ok_or(e)?;
                decode(&kept).map(|i| (i, false))
            }
            _ => Err(e),
        };
    };
    match kind {
        ImageKind::Thumb => {
            if let Some(json) = &cover {
                #[cfg(feature = "edit")]
                match crate::plugins::edit::cover::cover_thumb(&absolute, catalog, id, json) {
                    Ok(bytes) => {
                        // The offline fallback above is the original's own thumbnail, which
                        // the plain path below refreshes on every render — so a rotation
                        // change never leaves it stale. A photo whose tile shows its face
                        // (#252: every edited one) never takes that path, so the face path
                        // refreshes it the same way, writing only when it differs. The cost is the plain path's own:
                        // the cached thumbnail read, plus for a rotated photo one decode and
                        // q90 encode of it, on this worker — once per process while nothing
                        // it depends on moved ([`rotated_fallbacks`]).
                        if let Ok(plain) = thumbnail_bytes(&absolute) {
                            if ((rotation % 360) + 360) % 360 == 0 {
                                keep_offline_thumb(offline.as_ref(), &plain);
                            } else if let Some(key) =
                                offline.as_ref().filter(|k| !rotated_fallbacks::current(k, rotation, &plain))
                            {
                                if let Ok(rotated) =
                                    decode(&plain).map(rotate).and_then(|img| crate::thumbnails::encode_rotated_jpeg(&img))
                                {
                                    keep_offline_thumb(Some(key), &rotated);
                                    rotated_fallbacks::checked(key, rotation, &plain);
                                }
                            }
                        }
                        return decode(&bytes).map(|i| (rotate(i), true));
                    }
                    Err(e) => eprintln!("cover thumbnail for photo {id}: {e}"),
                }
                #[cfg(not(feature = "edit"))]
                let _ = json;
            }
            let bytes = thumbnail_bytes(&absolute)?;
            let img = rotate(decode(&bytes)?);
            // The persistent copy: the cached JPEG as-is, or, for a rotated photo, a q90
            // re-encode of these same pixels (the file the Tauri shell's byte path used to write too).
            if let Some(offline) = &offline {
                if ((rotation % 360) + 360) % 360 == 0 {
                    crate::thumbnails::save_persistent_thumb(offline, &bytes);
                } else if let Ok(rotated) = crate::thumbnails::encode_rotated_jpeg(&img) {
                    crate::thumbnails::save_persistent_thumb(offline, &rotated);
                }
            }
            Ok((img, false))
        }
        ImageKind::Preview => decode(&preview_bytes(&absolute)?).map(|i| (rotate(i), false)),
        ImageKind::Zoom => decode(&zoom_bytes(&absolute)?).map(|i| (rotate(i), false)),
    }
}

/// Keep `bytes` as the photo's offline fallback thumbnail unless that is what it holds.
#[cfg(feature = "edit")]
fn keep_offline_thumb(key: Option<&crate::thumbnails::OfflineThumbKey>, bytes: &[u8]) {
    let Some(key) = key else { return };
    if crate::thumbnails::read_persistent_thumb(key).as_deref() != Some(bytes) {
        crate::thumbnails::save_persistent_thumb(key, bytes);
    }
}

/// The rotated face tiles whose offline fallback this process already brought up to date
/// (review of #252b, L3). Checking one costs a decode, a rotation and a q90 encode of the
/// cached thumbnail (~6.4 ms of pool CPU per 512 px tile), and the face path checks on every
/// `ImageStore` miss — so a tile is checked again only when something it depends on moved:
/// the rotation, the cached thumbnail's bytes (by hash), or the kept file (its length and
/// mtime: removed, or rewritten by another writer). In memory only, and bounded.
#[cfg(feature = "edit")]
mod rotated_fallbacks {
    use crate::thumbnails::{persistent_thumb_path, OfflineThumbKey};
    use std::collections::hash_map::DefaultHasher;
    use std::collections::HashMap;
    use std::hash::{Hash, Hasher};
    use std::sync::Mutex;
    use std::time::SystemTime;

    /// What a check saw: the rotation, the cached thumbnail's hash, the kept file's length
    /// and mtime after it.
    type Seen = (i64, u64, u64, Option<SystemTime>);

    /// Entries kept before the memo starts over (a few MB at most).
    const CAP: usize = 65_536;

    static SEEN: Mutex<Option<HashMap<OfflineThumbKey, Seen>>> = Mutex::new(None);

    /// The keys checked, one entry per check (tests).
    #[cfg(test)]
    pub(super) static CHECKS: Mutex<Vec<OfflineThumbKey>> = Mutex::new(Vec::new());

    fn hash(bytes: &[u8]) -> u64 {
        let mut h = DefaultHasher::new();
        bytes.hash(&mut h);
        h.finish()
    }

    fn kept(key: &OfflineThumbKey) -> Option<(u64, Option<SystemTime>)> {
        let meta = std::fs::symlink_metadata(persistent_thumb_path(key)).ok()?;
        Some((meta.len(), meta.modified().ok()))
    }

    /// Whether `key`'s fallback was brought up to date for `rotation` and these cached
    /// thumbnail bytes, and the kept file is still what that left.
    pub(super) fn current(key: &OfflineThumbKey, rotation: i64, plain: &[u8]) -> bool {
        let Some((len, mtime)) = kept(key) else { return false };
        let seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
        seen.as_ref().and_then(|m| m.get(key)).is_some_and(|&s| s == (rotation, hash(plain), len, mtime))
    }

    /// `key`'s fallback was just brought up to date for `rotation` from `plain`.
    pub(super) fn checked(key: &OfflineThumbKey, rotation: i64, plain: &[u8]) {
        #[cfg(test)]
        CHECKS.lock().unwrap_or_else(|p| p.into_inner()).push(key.clone());
        let Some((len, mtime)) = kept(key) else { return };
        let mut seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
        let map = seen.get_or_insert_with(HashMap::new);
        if map.len() >= CAP {
            map.clear();
        }
        map.insert(key.clone(), (rotation, hash(plain), len, mtime));
    }
}

/// The generic tile a video shows when no poster frame can be made: 16:9, dark, with a
/// light "play" triangle in a ring. Drawn, not loaded — it must work with no assets and no
/// `ffmpeg`.
pub fn video_tile() -> DynamicImage {
    const W: u32 = 512;
    const H: u32 = 288;
    let (cx, cy, r) = (W as f32 / 2.0, H as f32 / 2.0, 44.0_f32);
    // The triangle: left edge at `left`, tip at `tip`, half-height shrinking to 0 at the tip.
    let (left, tip) = (-r * 0.45, r * 0.7);
    DynamicImage::ImageRgb8(image::RgbImage::from_fn(W, H, |x, y| {
        let (dx, dy) = (x as f32 + 0.5 - cx, y as f32 + 0.5 - cy);
        let in_triangle =
            dx >= left && dx <= tip && dy.abs() <= (tip - dx) / (tip - left) * r * 0.6;
        if in_triangle {
            image::Rgb([0xe6, 0xe6, 0xe6])
        } else if dx * dx + dy * dy <= r * r {
            image::Rgb([0x4a, 0x4a, 0x4a])
        } else {
            image::Rgb([0x26, 0x26, 0x26])
        }
    }))
}

/// What an edit render produced before encoding: a frame, or the sensor-clipping overlay,
/// which `clip_overlay_png` hands back already encoded.
#[cfg(feature = "edit")]
enum EditOut {
    Frame(DynamicImage),
    ClipPng(Vec<u8>),
}

#[cfg(feature = "edit")]
/// The blocking body of an edit render, for a front end that uploads pixels (the GPUI
/// Darkroom, #101): the frame `render_proxy` (or the hi-res and engine-2 paths) produced.
/// Resolves the photo's path and renders from the embedded preview or zoom tier or the
/// resident RAW working image, never the original file; `base_only` skips the look. The
/// clipping overlay (`clip`) arrives from the renderer as PNG and is decoded here.
pub fn render_edit_image(state: &AppState, job: &crate::image_pool::EditJob) -> Result<DynamicImage, String> {
    use crate::plugins::edit::timing::Stages;
    let mut t = Stages::start(format!(
        "render_edit_image photo={} max_edge={} hi_res={} base_only={} source={}",
        job.photo_id, job.max_edge, job.hi_res, job.base_only, job.source.to_query()
    ));
    let out = match render_edit(state, job, &mut t)? {
        EditOut::Frame(out) => out,
        EditOut::ClipPng(bytes) => image::load_from_memory(&bytes).map_err(|e| e.to_string())?,
    };
    t.report(&format!("{}x{}", out.width(), out.height()));
    Ok(out)
}

#[cfg(feature = "edit")]
/// `f` on the open catalog, only while it is the one `job` was asked for (`EditJob::catalog`,
/// #251) — `app::with_catalog_as`'s check and read under one lock hold — else
/// [`CATALOG_CHANGED`](crate::app::CATALOG_CHANGED), the answer a front end drops as stale.
/// Unlike `with_catalog_as`, no catalog open at all (a switch between its two phases) is the
/// same answer: the job's catalog is not open either way.
fn in_job_catalog<T>(
    state: &AppState,
    job: &crate::image_pool::EditJob,
    f: impl FnOnce(&crate::catalog::Catalog) -> crate::catalog::Result<T>,
) -> Result<T, String> {
    let guard = state.catalog.lock().map_err(|e| e.to_string())?;
    match guard.as_ref() {
        Some(catalog) if job.catalog.is(catalog) => f(catalog).map_err(|e| e.to_string()),
        _ => Err(crate::app::CATALOG_CHANGED.into()),
    }
}

#[cfg(feature = "edit")]
/// [`render_edit_image`]'s body: a frame, or the clipping overlay as the renderer encoded it.
fn render_edit(
    state: &AppState,
    job: &crate::image_pool::EditJob,
    t: &mut crate::plugins::edit::timing::Stages,
) -> Result<EditOut, String> {
    use crate::plugins::edit::{self, RenderOpts, RenderSource, SourceToken};
    // The job's photo id is its catalog's (#251): read under the catalog lock only while that
    // catalog is still the open one, or answer `CATALOG_CHANGED` and render nothing. The check
    // and the read share one lock hold ([`in_job_catalog`]), so no switch fits between them.
    // A working-image job reads no row, but its photo belongs to a catalog all the same: it
    // is checked too, so every edit job of a catalog no longer open is refused alike.
    let candidates = in_job_catalog(state, job, |c| match &job.source {
        SourceToken::Working { .. } | SourceToken::Draft { .. } => Ok(Vec::new()),
        SourceToken::Preview => c.photo_path_candidates(job.photo_id),
    })?;
    // A draft's token: the stage's stand-in while the image is made, drawn from the resident
    // draft or not at all. Only a plain frame is: the clipping overlay is the sensor's own
    // and waits for the image, and so does every render that names no draft.
    if let SourceToken::Draft { .. } = &job.source {
        if job.clip {
            return Err(edit::DRAFT_REFUSED.into());
        }
        let image = working_image(&job.source)?;
        let source = RenderSource::Draft { token: job.source.clone(), image };
        let out = edit::render_proxy(source, &job.edit_json, job.max_edge, RenderOpts { skip_look: job.base_only })?;
        t.mark("render");
        return Ok(EditOut::Frame(out));
    }
    // A working-image token renders from the resident RAW decode, or nothing: a stale
    // token (photo switched, session closed) is a 404, never a fallback to other pixels.
    if let SourceToken::Working { .. } = &job.source {
        let opts = RenderOpts { skip_look: job.base_only };
        let image = working_image(&job.source)?;
        if job.clip {
            return Ok(EditOut::ClipPng(edit::clip_overlay_png(
                job.source.clone(),
                image,
                &job.edit_json,
                job.max_edge,
            )?));
        }
        let out = edit::render_proxy(
            RenderSource::Working { token: job.source.clone(), image },
            &job.edit_json,
            job.max_edge,
            opts,
        )?;
        t.mark("render");
        return Ok(EditOut::Frame(out));
    }
    // The path candidates were gathered above under a brief lock (pure SQL); stat + decode +
    // render run off the lock so a slow/offline NAS can't serialize the app. The paths are
    // the job's catalog's photo, so the pixels read from them are too, whatever opens next.
    t.mark("candidates");
    // OriginalRequired: an edit render needs the real original, so a cached-unreachable
    // flag must never stand in for a stat.
    let path = crate::volume_health::pick_existing(
        &candidates,
        &state.volume_health,
        crate::catalog::ResolveMode::OriginalRequired,
    )
    .ok_or_else(|| format!("no reachable copy of photo {}", job.photo_id))?;
    t.mark("pick_path");
    if job.clip {
        return Err("the sensor-clipping overlay needs the RAW working image".into());
    }
    let opts = RenderOpts { skip_look: job.base_only };
    // An engine-2 or -3 record with no session token (the Library loupe, a version outside
    // Develop): the RAW through its pipeline from a bounded offline load, never the
    // camera preview. `hi_res` needs nothing more — these are always the full decode.
    #[cfg(feature = "raw")]
    if edit::renders_from_raw(&job.edit_json) {
        let want = crate::develop::Want::for_record(&job.edit_json)?.with_frames(|| crate::develop::burst::frames_as(state, job.catalog, &job.edit_json));
        let budget = crate::develop::session::cache_budget_bytes(state);
        // The resident or kept decode it may reuse is matched by the job's catalog as well as
        // the photo id (#259), so it is this catalog's photo whatever a switch left behind;
        // a fresh load reads `path`, which is this catalog's too.
        let (token, image) = crate::develop::offline::working_image_for(crate::develop::For::Screen, job.catalog, job.photo_id, &path, &want, budget)?;
        #[cfg(test)]
        tests::after_working_image();
        // The load can take seconds. A switch that landed meanwhile closed the job's catalog:
        // the job is answered like every edit job of a closed catalog (#251), with
        // `CATALOG_CHANGED` and no frame, rather than a render nobody can show.
        in_job_catalog(state, job, |_| Ok(()))?;
        t.mark("working_image");
        let out = edit::render_proxy(RenderSource::Working { token, image }, &job.edit_json, job.max_edge, opts)?;
        t.mark("render");
        return Ok(EditOut::Frame(out));
    }
    let out = if job.hi_res {
        // Zoom tier: too large to keep resident — decode per render.
        let jpeg = crate::thumbnails::zoom_bytes(&path)?;
        t.mark("zoom_bytes");
        let img = image::load_from_memory(&jpeg).map_err(|e| e.to_string())?;
        t.mark("decode");
        edit::render_image_opts(RenderSource::Decoded(img), &job.edit_json, job.max_edge, opts)?
    } else {
        // Proxy tier: live sliders render this many times a second — through the decode
        // cache and the framed-base cache, so a look-only frame pays look + encode.
        let jpeg = crate::thumbnails::preview_bytes(&path)?;
        t.mark("preview_bytes");
        edit::render_proxy(RenderSource::PreviewJpeg(&jpeg), &job.edit_json, job.max_edge, opts)?
    };
    t.mark("render");
    Ok(EditOut::Frame(out))
}

#[cfg(feature = "edit")]
/// The resident working image a token names — or a clear error, never other pixels.
pub fn working_image(token: &crate::plugins::edit::SourceToken) -> Result<std::sync::Arc<crate::plugins::edit::WorkingImage>, String> {
    #[cfg(feature = "raw")]
    {
        return crate::develop::resident(token)
            .ok_or_else(|| format!("working image {} is not resident", token.to_query()));
    }
    #[cfg(not(feature = "raw"))]
    {
        let _ = token;
        Err("this build has no RAW decoder; no working image can be resident".into())
    }
}

#[cfg(all(test, feature = "edit", feature = "raw"))]
mod tests {
    use super::*;
    use image::GenericImageView as _;

    thread_local! {
        /// Run by an engine-2 render right after its working image is found or loaded, on the
        /// rendering thread: where a test lands a catalog switch mid-render.
        static AFTER_WORKING_IMAGE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    }

    /// The hook `render_edit` calls (see [`AFTER_WORKING_IMAGE`]).
    pub(super) fn after_working_image() {
        if let Some(hook) = AFTER_WORKING_IMAGE.with(|h| h.borrow_mut().take()) {
            hook();
        }
    }

    // --- the engine-2 render's catalog (#259) ---------------------------------------------

    /// A catalog whose photo 1 is a JPEG on disk (so its path resolves, and a RAW load of it
    /// fails), open in `state`; the resident set empty and held for the test, and the decode
    /// cache the test's own (`XDG_CACHE_HOME`), since a load reads it.
    struct Engine2 {
        state: AppState,
        _dir: crate::test_support::TestTmpDir,
        _cache: std::sync::MutexGuard<'static, ()>,
        _serial: crate::develop::Serial,
    }

    fn engine2(tag: &str) -> Engine2 {
        let serial = crate::develop::serial();
        let cache = crate::thumbnails::tests::test_lock();
        crate::develop::release_all();
        let dir = crate::test_support::TestTmpDir::new(tag);
        std::env::set_var("XDG_CACHE_HOME", dir.join("cache"));
        let root = dir.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        let path = crate::thumbnails::tests::write_test_jpeg(&root, "p.jpg", 80, 60);
        let catalog = crate::catalog::Catalog::open(&dir.join("t.chairphoto"), &root).unwrap();
        assert_eq!(catalog.upsert_photo(&path, None, 1, std::fs::metadata(&path).unwrap().len() as i64).unwrap().id, 1);
        let state = AppState::default();
        *state.catalog.lock().unwrap() = Some(catalog);
        Engine2 { state, _dir: dir, _cache: cache, _serial: serial }
    }

    fn engine2_job(catalog: crate::app::CatalogIdentity) -> crate::image_pool::EditJob {
        crate::image_pool::EditJob {
            photo_id: 1,
            edit_json: r#"{"engine":2,"display":"camera.2"}"#.into(),
            max_edge: 64,
            hi_res: false,
            base_only: false,
            source: crate::plugins::edit::SourceToken::Preview,
            clip: false,
            catalog,
        }
    }

    /// Make a 37×23 synthetic decode resident as photo 1 of `catalog`.
    fn resident_photo_1(catalog: crate::app::CatalogIdentity) {
        let token = crate::plugins::edit::SourceToken::Working { photo_id: 1, generation: 777_777 };
        assert!(crate::develop::with_resident(|r| r.insert(catalog, token, crate::develop::test_image(37, 23))));
    }

    /// #259 (review L1, probe P2): a decode resident for another catalog's photo 1 is not
    /// this catalog's photo 1. An engine-2 render asked for the open catalog never renders it;
    /// it loads its own photo's file (here not a RAW, so the load fails) instead.
    #[test]
    fn an_engine2_render_never_takes_another_catalogs_resident_decode() {
        let rig = engine2("media-engine2-foreign");
        resident_photo_1(crate::app::CatalogIdentity::unopened(1));
        let job = engine2_job(crate::app::catalog_identity(&rig.state).unwrap());
        match render_edit_image(&rig.state, &job) {
            Ok(frame) => panic!("rendered a {:?} frame: the other catalog's resident decode", frame.dimensions()),
            Err(e) => assert_ne!(e, crate::app::CATALOG_CHANGED, "the job's catalog is open"),
        }
        crate::develop::release_all();
    }

    /// The control: this catalog's own resident decode is reused — the 37×23 frame.
    #[test]
    fn an_engine2_render_reuses_its_own_catalogs_resident_decode() {
        let rig = engine2("media-engine2-own");
        let catalog = crate::app::catalog_identity(&rig.state).unwrap();
        resident_photo_1(catalog);
        let frame = render_edit_image(&rig.state, &engine2_job(catalog)).unwrap();
        assert_eq!(frame.dimensions(), (37, 23));
        crate::develop::release_all();
    }

    /// #259 (review L2): the re-check after the working image is found. A switch that lands
    /// while it loads closes the job's catalog, so the job answers `CATALOG_CHANGED` and
    /// renders nothing — even though the image it found is its own catalog's photo.
    #[test]
    fn an_engine2_render_overtaken_by_a_switch_answers_catalog_changed() {
        let rig = engine2("media-engine2-switch");
        let catalog = crate::app::catalog_identity(&rig.state).unwrap();
        resident_photo_1(catalog);
        let state = rig.state.clone();
        let (other, other_root) = (rig._dir.join("other.chairphoto"), rig._dir.join("other"));
        AFTER_WORKING_IMAGE.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                let b = crate::catalog::Catalog::open(&other, &other_root).unwrap();
                *state.catalog.lock().unwrap() = Some(b);
            }))
        });
        let answer = render_edit_image(&rig.state, &engine2_job(catalog)).map(|f| f.dimensions());
        assert_eq!(answer, Err(crate::app::CATALOG_CHANGED.to_string()), "a frame for a catalog no longer open");
        AFTER_WORKING_IMAGE.with(|h| assert!(h.borrow().is_none(), "the switch landed after the working image"));
        crate::develop::release_all();
    }

    /// A working-image token nothing resident answers to is an error, never a fall-through
    /// to the preview pixels.
    #[test]
    fn a_stale_working_token_is_an_error_not_other_pixels() {
        let token = crate::plugins::edit::SourceToken::Working { photo_id: 999_999, generation: 1 };
        let err = match working_image(&token) {
            Err(e) => e,
            Ok(_) => panic!("a token nothing minted found an image"),
        };
        assert!(err.contains("w:999999:1") && err.contains("not resident"), "{err}");
    }

    /// A thumbnail says whether its pixels are the cover version's render (#152): the face
    /// overlay must not place original-frame boxes on one. The plain thumbnail, the kept
    /// thumbnail of an unreachable original, and the preview are the original's frame.
    #[cfg(feature = "edit")]
    #[test]
    fn a_cover_thumbnail_says_it_is_not_the_original_frame() {
        use crate::thumbnails::tests::{test_lock, write_test_jpeg, TestTmpDir};
        let _guard = test_lock();
        let tmp = TestTmpDir::new("media-cover");
        std::env::set_var("XDG_CACHE_HOME", tmp.path().join("cache"));
        let path = write_test_jpeg(tmp.path(), "cover.jpg", 800, 600);
        let offline = crate::thumbnails::OfflineThumbKey::new(&uuid::Uuid::new_v4().to_string(), &uuid::Uuid::new_v4().to_string());
        let tier = |kind, cover: Option<&str>| {
            let resolved =
                Resolved { absolute: Some(path.clone()), rotation: 0, cover: cover.map(str::to_string), offline: offline.clone(), catalog: crate::app::CatalogIdentity::unopened(1), is_video: false };
            decode_tier(424_242, kind, resolved).map(|(_, cover)| cover)
        };
        assert_eq!(tier(ImageKind::Thumb, Some(r#"{"tone":{"ev":1}}"#)), Ok(true), "the cover's render");
        assert_eq!(tier(ImageKind::Thumb, None), Ok(false), "the plain thumbnail");
        assert_eq!(tier(ImageKind::Preview, Some(r#"{"tone":{"ev":1}}"#)), Ok(false), "only thumbnails show the cover");
        let kept = Resolved { absolute: None, rotation: 0, cover: Some(r#"{"tone":{"ev":1}}"#.into()), offline, catalog: crate::app::CatalogIdentity::unopened(1), is_video: false };
        assert_eq!(decode_tier(424_242, ImageKind::Thumb, kept).map(|(_, c)| c), Ok(false), "the kept thumbnail");
    }

    /// Review of #252b, L3: a rotated face tile's offline fallback is checked — decoded,
    /// rotated, encoded and compared — once, not on every render; and again when the rotation
    /// changes or the kept file is gone, which it then writes again.
    #[cfg(feature = "edit")]
    #[test]
    fn a_rotated_face_tiles_fallback_is_checked_once_until_something_moves() {
        use crate::thumbnails::tests::{test_lock, write_test_jpeg, TestTmpDir};
        use crate::thumbnails::{persistent_thumb_path, OfflineThumbKey};
        let _guard = test_lock();
        let tmp = TestTmpDir::new("media-rotated-fallback-memo");
        std::env::set_var("XDG_CACHE_HOME", tmp.path().join("cache"));
        let path = write_test_jpeg(tmp.path(), "r.jpg", 800, 600);
        let key = OfflineThumbKey::new(&uuid::Uuid::new_v4().to_string(), &uuid::Uuid::new_v4().to_string()).unwrap();
        let render = |rotation| {
            let resolved = Resolved {
                absolute: Some(path.clone()),
                rotation,
                cover: Some(r#"{"tone":{"ev":1}}"#.into()),
                offline: Some(key.clone()),
                catalog: crate::app::CatalogIdentity::unopened(1),
                is_video: false,
            };
            assert_eq!(decode_tier(424_243, ImageKind::Thumb, resolved).map(|(_, cover)| cover), Ok(true));
        };
        let checks = || rotated_fallbacks::CHECKS.lock().unwrap().iter().filter(|k| **k == key).count();
        render(90);
        assert_eq!(checks(), 1, "the first render checks it");
        let kept = persistent_thumb_path(&key);
        let written = std::fs::read(&kept).unwrap();
        render(90);
        render(90);
        assert_eq!(checks(), 1, "not again while nothing moved");
        assert_eq!(std::fs::read(&kept).unwrap(), written);
        render(270);
        assert_eq!(checks(), 2, "the rotation moved");
        assert_ne!(std::fs::read(&kept).unwrap(), written, "and the fallback follows it");
        std::fs::remove_file(&kept).unwrap();
        render(270);
        assert_eq!(checks(), 3, "the kept file went");
        assert!(kept.is_file(), "and is written again");
    }
}

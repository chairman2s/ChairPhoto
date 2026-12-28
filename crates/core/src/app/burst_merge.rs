//! "Merge burst": several RAWs of one moment become a **new version** of the sharpest of them
//! (docs/editing.md "Merging a burst") — a background job. It **blocks** for minutes: run it on
//! a worker.
//!
//! The originals are only read. What is saved is an ordinary engine-3 record on the reference
//! photo that names the frames ([`BurstFrame`]) and starts from the camera's look, as every new
//! edit does; its picture goes into the decode cache. When merging would not make the photo
//! better, nothing is saved and the answer says so.
//!
//! It runs only while new edits use engine 3, and only if the merge fits into memory
//! (`develop::burst::room_for`).
//!
//! **Ownership** (`JobRegistry::burst_merge`): a newer merge, [`cancel`] or a catalog switch trips
//! it, and it saves nothing. The photo ids are of the catalog they were read from: every access is
//! through [`with_catalog_as`], and the version is written in the same lock hold that checks the
//! claim. One merge at a time holds the frames in memory ([`MERGING`]); the Darkroom does not
//! wait for it.

use super::{with_catalog_as, AppState, BurstMergeProgress, CatalogIdentity, CoreEvent, EventSink as _};
use crate::catalog::{CatalogError, NewVersion, PathCandidate, Photo, ResolveMode};
use crate::develop::{burst, cache, engine3, look};
use crate::develop_source::{new_edit_engine, BurstFrame, NEW_EDIT_ENGINE_KEY};
use crate::raw::{RawIdentity, RawSupport};
use chairphoto_rawdev::burst::Used;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::Duration;

/// What a stopped merge answers.
pub const MERGE_CANCELLED: &str = "Merging the burst was cancelled; nothing was saved";
/// Why there is no merge while new edits use engine 2.
pub const NEEDS_ENGINE_3: &str = "Merging a burst needs RAW engine 3 for new edits (Preferences › Darkroom)";

/// The job's ownership: its generation of the family's abort flag, and the id its events carry.
#[derive(Clone)]
pub struct MergeClaim {
    pub abort: Arc<AtomicBool>,
    pub job: u64,
}

impl MergeClaim {
    fn go_on(&self) -> Result<(), String> {
        if self.abort.load(Ordering::Relaxed) { Err(MERGE_CANCELLED.into()) } else { Ok(()) }
    }
}

/// Trip the running merge and claim a new one. One abort lock: cheap enough for a UI thread.
pub fn claim(state: &AppState) -> Result<MergeClaim, String> {
    let (abort, job) = state.jobs.burst_merge.install_fresh_numbered()?;
    Ok(MergeClaim { abort, job })
}

/// Stop the running merge. It answers [`MERGE_CANCELLED`] soon after.
pub fn cancel(state: &AppState) -> Result<(), String> {
    state.jobs.burst_merge.trip()
}

/// What a merge did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedBurst {
    /// The photo and its new version; `None` when merging would not have helped.
    pub saved: Option<(i64, i64)>,
    /// What was used, in plain words.
    pub sentence: String,
}

/// Held by the one merge whose frames are in memory.
static MERGING: Mutex<()> = Mutex::new(());

/// What the job needs of the outside; tests bring their own.
struct Tools<'a> {
    identify: &'a dyn Fn(&Path) -> Result<RawIdentity, String>,
    read: &'a burst::Read<'a>,
    /// Free memory, if it is known.
    free: Option<u64>,
}

/// Merge the RAWs among `photos` of catalog `from` — a stack brings the frames under it. Blocks.
/// `Err` when they are no burst, when it does not fit, or when it was stopped.
pub fn merge_claimed(state: &AppState, claim: &MergeClaim, from: CatalogIdentity, photos: &[i64]) -> Result<MergedBurst, String> {
    let identify = |path: &Path| match crate::raw::probe(path) {
        RawSupport::Supported(id) => Ok(id),
        RawSupport::Unsupported { reason, .. } => Err(reason),
    };
    merge_with(state, claim, from, photos, &Tools { identify: &identify, read: &crate::raw::decode_mosaic, free: burst::available() })
}

struct Frame {
    photo: Photo,
    name: String,
    places: Vec<PathCandidate>,
    path: PathBuf,
}

fn merge_with(state: &AppState, claim: &MergeClaim, from: CatalogIdentity, photos: &[i64], tools: &Tools) -> Result<MergedBurst, String> {
    claim.go_on()?;
    let chosen = with_catalog_as(state, from, |c| c.get_setting(NEW_EDIT_ENGINE_KEY))?;
    if new_edit_engine(chosen.as_deref()) != 3 {
        return Err(NEEDS_ENGINE_3.into());
    }
    let mut frames = with_catalog_as(state, from, |c| {
        let mut found: Vec<Photo> = Vec::new();
        for &id in photos {
            found.push(c.get_photo(id)?);
            found.extend(c.list_stack_children(id)?);
        }
        found.retain(|p| crate::scanner::is_raw(Path::new(&p.path)));
        // As they were taken, whatever the order of the clicks.
        found.sort_by(|a, b| (&a.capture_time, &a.path, a.id).cmp(&(&b.capture_time, &b.path, b.id)));
        found.dedup_by_key(|p| p.id);
        found
            .into_iter()
            .map(|photo| {
                let name = photo.path.rsplit('/').next().unwrap_or(&photo.path).to_string();
                Ok(Frame { places: c.photo_path_candidates(photo.id)?, name, photo, path: PathBuf::new() })
            })
            .collect::<crate::catalog::Result<Vec<_>>>()
    })?;
    if frames.len() < 2 {
        return Err("Select two or more RAW photos of one burst to merge them".into());
    }
    let mut camera: Option<(RawIdentity, String)> = None;
    for f in &mut frames {
        claim.go_on()?;
        f.path = crate::volume_health::pick_existing(&f.places, &state.volume_health, ResolveMode::OriginalRequired)
            .ok_or_else(|| format!("The original of {} cannot be reached, so the burst cannot be merged", f.name))?;
        let id = (tools.identify)(&f.path).map_err(|why| format!("{} cannot be merged: {why}", f.name))?;
        match &camera {
            None => camera = Some((id, f.name.clone())),
            Some((first, name)) if *first != id => {
                let of = |i: &RawIdentity| format!("{} {}, {} × {}", i.make, i.model, i.width, i.height);
                return Err(format!("{} and {} are not one burst: {} against {}", name, f.name, of(first), of(&id)));
            }
            Some(_) => {}
        }
    }
    let _one = loop {
        match MERGING.try_lock() {
            Ok(g) => break g,
            Err(TryLockError::Poisoned(e)) => break e.into_inner(),
            Err(TryLockError::WouldBlock) => {
                claim.go_on()?;
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    if let Some((id, _)) = &camera {
        burst::room_for(frames.len(), id.width as usize * id.height as usize, tools.free)?;
    }
    let mut hashes = Vec::new();
    for f in &frames {
        claim.go_on()?;
        hashes.push(crate::catalog::sha256_file(&f.path).map_err(|e| format!("{} cannot be read: {e}", f.name))?);
    }

    let paths: Vec<PathBuf> = frames.iter().map(|f| f.path.clone()).collect();
    let step = |read: usize| state.send(CoreEvent::BurstMergeProgress(BurstMergeProgress { read, frames: paths.len(), job: claim.job }));
    let mut settings = engine3::new_settings();
    let made = burst::develop(&paths, None, settings.denoise, &claim.abort, tools.read, &step);
    claim.go_on()?; // before its "aborted" passes for a failure
    let burst::Made { decode, report, needed } = made.map_err(|e| format!("The burst could not be merged: {e}"))?;
    let used = Counted::new(&frames, &report.frames);
    let reference = &frames[report.reference];
    if used.merged == 0 {
        return Ok(MergedBurst { saved: None, sentence: used.nothing(&reference.name) });
    }

    settings.burst = needed
        .iter()
        .map(|&i| BurstFrame { uuid: frames[i].photo.uuid.clone(), sha256: hashes[i].clone(), name: frames[i].name.clone() })
        .collect();
    if let Some(key) = cache::CacheKey::for_file(&reference.path) {
        engine3::remember(&cache::root(), &key, &settings, &decode, crate::develop::session::cache_budget_bytes(state));
    }
    let learned = with_catalog_as(state, from, |c| Ok(super::camera_looks::of_photo(c, reference.photo.id)))?;
    let mut image = engine3::image_from(decode, &settings);
    crate::develop::session::match_camera(&reference.path, &mut image, learned.as_deref());
    // As the Darkroom stamps a new edit (`chairphoto_model::editing::RawStamp`).
    let mut record = serde_json::json!({ "engine": 3, "raw": settings });
    match &image.camera_look {
        Some(l) if look::unpack(l).is_ok() => {
            record["display"] = "camera.3".into();
            record["cameraLook"] = l.clone().into();
        }
        _ => record["display"] = "camera.2".into(),
    }
    drop(image);
    let version = with_catalog_as(state, from, |c| {
        if claim.go_on().is_err() {
            return Ok(None);
        }
        // Every frame is still the photo it was: a re-minted identity would never be found.
        for f in &frames {
            if c.get_photo(f.photo.id)?.uuid != f.photo.uuid {
                return Err(CatalogError::Validation(format!("{} changed its identity while the burst was merged; merge it again", f.name)));
            }
        }
        c.create_version_with(reference.photo.id, &used.version_name(), &record.to_string(), NewVersion::Change).map(Some)
    })?;
    let version = version.ok_or(MERGE_CANCELLED)?;
    Ok(MergedBurst { saved: Some((reference.photo.id, version)), sentence: used.sentence(&reference.name) })
}

/// The report as people read it.
struct Counted {
    /// Besides the reference.
    merged: usize,
    all: usize,
    /// Name and reason of each frame left out.
    out: Vec<(String, &'static str)>,
}

impl Counted {
    fn new(frames: &[Frame], used: &[Used]) -> Counted {
        let out = frames.iter().zip(used).filter_map(|(f, u)| match u {
            Used::Rejected(why) => Some((f.name.clone(), *why)),
            _ => None,
        });
        Counted { merged: used.iter().filter(|u| matches!(u, Used::Merged(_))).count(), all: used.len(), out: out.collect() }
    }

    fn version_name(&self) -> String {
        format!("Merged burst ({} of {})", self.merged + 1, self.all)
    }

    fn left_out(&self) -> String {
        let list: Vec<String> = self.out.iter().map(|(name, why)| format!("{name} ({why})")).collect();
        list.join(", ")
    }

    fn sentence(&self, reference: &str) -> String {
        let what = match self.out.len() {
            0 if self.all == 2 => "Both frames merged".into(),
            0 => format!("All {} frames merged", self.all),
            _ => format!("{} of {} frames merged, without {}", self.merged + 1, self.all, self.left_out()),
        };
        format!("{what}. The result is a new version of {reference}.")
    }

    fn nothing(&self, reference: &str) -> String {
        const NO_GAIN: &str = "no better than the reference alone";
        match self.out.iter().all(|(_, why)| *why == NO_GAIN) {
            true => format!("Merging these {} frames would not look better than {reference} alone, so nothing was saved.", self.all),
            false => format!("No frame could be merged with {reference}, so nothing was saved: {}.", self.left_out()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use crate::develop::Want;
    use crate::develop_source::burst_frames;
    use crate::raw::{MosaicError, PictureInfo, RawMosaic};
    use chairphoto_rawdev::{Cfa, Mosaic};

    const W: usize = 240;
    const H: usize = 192;

    /// What the file called `name` holds: one scene, each frame with noise of its own and moved a
    /// little; "other" another scene.
    fn mosaic(name: &str) -> Mosaic {
        let cfa = Cfa::Bayer([0, 1, 1, 2]);
        let n: u32 = name.chars().filter_map(|c| c.to_digit(10)).fold(0, |a, d| a * 10 + d);
        let scene = |x: f32, y: f32| match name.contains("other") {
            true => 0.2 + 0.1 * (y * 0.17 + 2.0).sin() * (x * 0.031).cos() + if x > y { 0.1 } else { 0.0 },
            false => 0.2 + 0.05 * ((x * 0.11).sin() * (y * 0.09).cos() + 0.6 * (x * 0.31 + y * 0.23).sin() + 0.5 * ((x - y) * 0.05).sin()),
        };
        let (dx, dy) = (n as f32 * 0.7, n as f32 * -0.4);
        let data = (0..W * H).map(|p| {
            let (x, y) = ((p % W) as f32 - dx, (p / W) as f32 - dy);
            let mut r = (p as u32 ^ n << 20).wrapping_mul(0x9e37_79b9);
            for _ in 0..3 {
                r = (r ^ r >> 15).wrapping_mul(0x2c1b_3c6d);
            }
            scene(x, y) * [0.7, 1.0, 0.6][cfa.at(p % W, p / W)] + 0.02 * ((r >> 8) as f32 / (1 << 24) as f32 - 0.5)
        });
        Mosaic {
            width: W,
            height: H,
            data: data.collect(),
            cfa,
            wb: [2.0, 1.0, 1.5],
            cam_to_srgb: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            iso: Some(800.0),
            camera: "Sony A".into(),
        }
    }

    fn read(path: &Path, _: &AtomicBool) -> Result<RawMosaic, MosaicError> {
        let info = PictureInfo {
            width: W as u32,
            height: H as u32,
            orientation: image::metadata::Orientation::NoTransforms,
            cam_mul: [2.0, 1.0, 1.5, 1.0],
            pre_mul: [2.0, 1.0, 1.5, 0.0],
            rgb_cam: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            wbct: Vec::new(),
            lens: None,
        };
        let name = path.file_name().unwrap().to_string_lossy();
        // Each at another aperture, and the odd one from a lens that says nothing.
        let f_number = [("b0", 22.0), ("b1", 16.0), ("b2", 11.0)].iter().find(|(n, _)| name.starts_with(n)).map(|(_, f)| *f);
        let optics = f_number.map(|f_number| chairphoto_rawdev::sharpen::Optics { f_number, pitch_um: 2.4 });
        Ok(RawMosaic { mosaic: mosaic(&name), info, optics })
    }

    fn identify(path: &Path) -> Result<RawIdentity, String> {
        let width = if path.to_string_lossy().contains("crop") { 100 } else { W as u32 };
        Ok(RawIdentity { make: "Sony".into(), model: "A".into(), width, height: H as u32 })
    }

    struct Test {
        dir: crate::test_support::TestTmpDir,
        state: AppState,
        ids: Vec<i64>,
        _cache: std::sync::MutexGuard<'static, ()>,
    }

    fn catalog(dir: &Path, names: &[&str]) -> (Catalog, Vec<i64>) {
        std::fs::create_dir_all(dir.join("library")).unwrap();
        let c = Catalog::open(&dir.join("c.chairphoto"), &dir.join("library")).unwrap();
        c.set_setting(NEW_EDIT_ENGINE_KEY, "3").unwrap();
        let add = |(i, name): (usize, &&str)| {
            let path = c.root().join(name);
            std::fs::write(&path, format!("the bytes of {name}")).unwrap();
            let id = c.upsert_photo(&path, None, 0, 1).unwrap().id;
            c.conn().execute("UPDATE photos SET capture_time = ?2 WHERE id = ?1", (id, format!("2026-01-01T00:00:{i:02}"))).unwrap();
            id
        };
        let ids = names.iter().enumerate().map(add).collect();
        (c, ids)
    }

    /// An open catalog with these files, its own decode cache, new edits on engine 3.
    fn setup(tag: &str, names: &[&str]) -> Test {
        let _cache = crate::thumbnails::tests::test_lock();
        let dir = crate::test_support::TestTmpDir::new(&format!("burst-merge-{tag}"));
        std::env::set_var("XDG_CACHE_HOME", dir.join("cache"));
        let (c, ids) = catalog(&dir.join("a"), names);
        let state = AppState::default();
        *state.catalog.lock().unwrap() = Some(c);
        Test { dir, state, ids, _cache }
    }

    impl Test {
        fn with<T>(&self, f: impl FnOnce(&Catalog) -> T) -> T {
            f(self.state.catalog.lock().unwrap().as_ref().unwrap())
        }

        fn run_with(&self, ids: &[i64], read: &burst::Read, free: Option<u64>) -> Result<MergedBurst, String> {
            let from = self.with(crate::app::identity_of);
            merge_with(&self.state, &claim(&self.state).unwrap(), from, ids, &Tools { identify: &identify, read, free })
        }

        fn run(&self) -> Result<MergedBurst, String> {
            self.run_with(&self.ids, &read, None)
        }

        fn versions(&self) -> i64 {
            self.with(|c| c.conn().query_row("SELECT COUNT(*) FROM photo_versions", [], |r| r.get(0)).unwrap())
        }
    }

    /// The whole way: a frame of another scene is left out and said so; the new version names the frames
    /// that were used; its picture comes from the cache and, without it, from the same files, bit
    /// for bit — but not from a file that has changed or gone.
    #[test]
    fn a_burst_becomes_a_version_that_opens_again_only_as_it_was_made() {
        let t = setup("whole", &["b0.ARW", "b1.ARW", "b2.ARW", "other3.ARW"]);
        let done = t.run().unwrap();
        let (photo, version) = done.saved.expect("saved");
        let v = t.with(|c| c.get_version(version).unwrap().unwrap());
        assert_eq!((v.photo_id, v.name.as_str()), (photo, "Merged burst (3 of 4)"));
        let first = t.with(|c| c.get_photo(photo).unwrap()).path;
        assert_eq!(done.sentence, format!("3 of 4 frames merged, without other3.ARW (another scene). The result is a new version of {first}."));

        let record: serde_json::Value = serde_json::from_str(&v.edit_json).unwrap();
        assert_eq!((&record["engine"], &record["display"]), (&3.into(), &"camera.3".into()));
        let frames = t.with(|c| burst_frames(c, &v.edit_json));
        assert_eq!((frames.len(), &frames[0].frame.name), (3, &first), "the reference first, the other scene not at all");
        for f in &frames {
            assert_eq!(f.frame.uuid, t.with(|c| c.get_photo_by_uuid(&f.frame.uuid).unwrap()).uuid);
            assert_eq!(std::fs::read_to_string(&f.places[0].path).unwrap(), format!("the bytes of {}", f.frame.name), "untouched");
        }

        let path = t.with(|c| c.require_photo_path(photo).unwrap());
        let idle = AtomicBool::new(false);
        let want = Want::for_record(&v.edit_json).unwrap();
        let (kept, from) = crate::develop::session::load_image(&path, &want, &idle, 1 << 30).unwrap();
        assert_eq!((from, want.fits(&kept)), ("cache", true));
        assert!(!Want::New { engine3: true }.fits(&kept), "a new edit starts from the single frame");

        let settings = crate::plugins::edit::record_raw_settings(&v.edit_json).unwrap();
        assert_eq!(settings.sharpen, Some(crate::develop_source::Sharpen::AUTOMATIC), "as every new edit");
        let off = crate::develop_source::RawSettings { sharpen: None, ..settings.clone() };
        let again = |frames: &[crate::develop_source::FrameAt]| burst::again(&path, &settings, frames, &idle, &read);
        let soft = engine3::image_from(again(&frames).unwrap(), &off).area;
        assert!(soft != kept.area, "it is sharpened");
        let (cached, from) = crate::develop::session::load_image(&path, &Want::Burst(off, Vec::new()), &idle, 1 << 30).unwrap();
        assert!(from == "cache" && cached.area == soft, "turned off without merging again");
        assert!(engine3::image_from(again(&frames).unwrap(), &settings).area == kept.area, "merged again, another picture");
        std::fs::write(&frames[1].places[0].path, "edited").unwrap();
        let e = again(&frames).err().unwrap().to_string();
        assert!(e.starts_with(&frames[1].frame.name) && e.contains("has changed"), "{e}");
        std::fs::remove_file(&frames[1].places[0].path).unwrap();
        let e = again(&frames).err().unwrap().to_string();
        assert!(e.starts_with(&frames[1].frame.name) && e.contains("cannot be found"), "{e}");
        // The cache is gone too: an error, never the reference alone.
        std::fs::remove_dir_all(t.dir.join("cache")).unwrap();
        let e = crate::develop::session::load_image(&path, &want.with_frames(|| frames.clone()), &idle, 0).err().unwrap();
        assert!(e.contains("cannot be found"), "{e}");
    }

    #[test]
    fn nothing_is_saved_when_no_other_frame_helps() {
        let t = setup("alone", &["b0.ARW", "other1.ARW"]);
        let done = t.run().unwrap();
        assert_eq!((done.saved, t.versions()), (None, 0));
        assert!(done.sentence.contains("nothing was saved") && done.sentence.contains("another scene"), "{}", done.sentence);
        let said = |out: Vec<(String, &'static str)>| Counted { merged: 0, all: 3, out }.nothing("a.ARW");
        let gain = "no better than the reference alone";
        assert_eq!(said(vec![("b".into(), gain), ("c".into(), gain)]), "Merging these 3 frames would not look better than a.ARW alone, so nothing was saved.");
    }

    /// **Forced interleaving.** Cancelled while a frame is read; and the catalog replaced by one
    /// with the same ids, with and without the switch tripping the job. Nothing is saved in either.
    #[test]
    fn a_stopped_merge_saves_nothing_here_or_in_another_catalog() {
        let names = ["b0.ARW", "b1.ARW"];
        let t = setup("stop", &names);
        let cancelled = t.run_with(&t.ids, &|p, a| { cancel(&t.state).unwrap(); read(p, a) }, None);
        assert_eq!((cancelled, t.versions()), (Err(MERGE_CANCELLED.into()), 0));

        for trips in [false, true] {
            let (other, ids) = catalog(&t.dir.join(format!("other-{trips}")), &names);
            assert_eq!(ids, t.ids);
            let other = std::cell::RefCell::new(Some(other));
            let swapped = t.run_with(&ids, &|p, a| {
                if let Some(o) = other.borrow_mut().take() {
                    *t.state.catalog.lock().unwrap() = Some(o);
                    if trips {
                        t.state.jobs.lock_for_publish().unwrap().trip_and_replace_all();
                    }
                }
                read(p, a)
            }, None);
            let why = if trips { MERGE_CANCELLED } else { crate::app::CATALOG_CHANGED };
            assert_eq!((swapped, t.versions()), (Err(why.into()), 0));
        }
    }

    #[test]
    fn what_cannot_be_merged_is_refused_before_a_frame_is_read() {
        let t = setup("refuse", &["b0.ARW", "b1.ARW", "crop2.ARW", "b3.jpg"]);
        let never: &burst::Read = &|_, _| panic!("read a frame");
        let refused = |ids: &[i64], free| t.run_with(ids, never, free).unwrap_err();
        let two = &t.ids[..2];
        assert!(refused(&[t.ids[0], t.ids[3]], None).contains("two or more RAW"), "a JPEG is no frame");
        assert!(refused(&t.ids[..3], None).contains("b0.ARW and crop2.ARW are not one burst"));
        assert!(refused(two, Some(1 << 29)).contains("free memory"));
        // A stack brings its frames.
        t.with(|c| c.set_stack_parent(t.ids[1], t.ids[0]).unwrap());
        assert!(refused(&t.ids[..1], Some(1 << 29)).contains("2 frames"));
        t.with(|c| c.set_setting(NEW_EDIT_ENGINE_KEY, "2").unwrap());
        assert_eq!(refused(two, None), NEEDS_ENGINE_3);
        assert_eq!(t.versions(), 0);
    }
}

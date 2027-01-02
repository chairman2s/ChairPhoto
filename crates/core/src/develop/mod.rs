//! The Develop session's working images (docs/plans/raw-foundation): the full-resolution
//! linear decode of the RAW the Darkroom has open, held in memory for the session and
//! owned by the `develop` job family — a photo switch, a Develop exit, or a catalog switch
//! trips the claim and the images are released. Only compiled with both the decoder
//! (`raw`) and the engine (`edit`); without either, Develop keeps rendering the preview.
//!
//! # Ownership
//!
//! The set is a process-global behind its own mutex, and that mutex is a **leaf** in the
//! lock order documented in `app::jobs`: it is taken after any registry lock and never
//! held while taking another. Membership follows the `develop` claim: `session::open` and
//! `session::close` release on every ownership change, a catalog switch releases in its
//! detach phase (`DetachGuards::trip_and_clear_all`), and a superseded worker removes only
//! its own token. A stale token — one whose claim was tripped — therefore names nothing,
//! and `edit://` answers it with a 404 rather than other pixels.
//!
//! Every ownership change trips the old claim's abort flag *before* it releases or re-keys
//! the set, and a worker inserts only after checking its flag under the set's own lock
//! (`session::publish`, `session::preload_insert`), so a tripped worker's decode never lands
//! after the release that was meant to remove it (#259).
//!
//! # Drafts
//!
//! While a working image is made, the set may hold a **draft** of the same photo ([`draft`]):
//! a stand-in at screen size under a token of its own kind (`SourceToken::Draft`), inserted,
//! re-keyed and released by the same rules. It is never taken for a working image: no
//! [`Want`] is met by one, [`ResidentSet::find_photo`] and the adoption of a new claim look at
//! working images only, and the budget's promise that the open photo always fits does not
//! count them.
//!
//! # Catalog
//!
//! Photo ids are per catalog, so each resident image also records the catalog its photo id
//! was read from (`app::CatalogIdentity`, #259). Every lookup by photo id —
//! [`ResidentSet::find_photo`] (a render outside the session reusing the session's decode)
//! and [`ResidentSet::retain_rekey`] (a new claim adopting a preloaded neighbour) — matches
//! the catalog too, so another catalog's photo with the same id is never taken for this
//! one's, whatever a switch leaves behind.

pub mod burst;
pub mod cache;
mod card;
pub mod draft;
pub mod engine3;
mod kept;
pub mod look;
pub(crate) mod new_edit;
pub mod offline;
pub mod picks;
pub mod session;
mod turn;
#[cfg(test)]
mod camera_fit;

pub use session::working_image_from;

use crate::app::CatalogIdentity;
use crate::develop_source::{FrameAt, RawSettings};
use crate::plugins::edit::{MadeBy, SourceToken, WorkingImage};
use std::sync::{Arc, Mutex};

/// Get the graphics card ready in the background, when new edits of the open catalog are drawn
/// by engine 3: so that the first photo opened does not go without it.
#[cfg(feature = "raw-gpu")]
pub fn get_card_ready(state: &crate::app::AppState) {
    use crate::develop_source::{new_edit_engine, NEW_EDIT_ENGINE_KEY};
    let chosen = crate::app::with_catalog(state, |c| c.get_setting(NEW_EDIT_ENGINE_KEY));
    if chosen.is_ok_and(|c| new_edit_engine(c.as_deref()) == 3) {
        card::get_ready();
    }
}

/// What a picture is made for. A graphics card's pictures cannot be told from the processor's by
/// eye, but their last bits differ from card to card. So the screen takes either, and a file is
/// always written from the processor's: the same edit gives the same file on every computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum For {
    /// Something to look at.
    Screen,
    /// An export, a share, a print: whatever leaves the app.
    File,
}

impl For {
    /// Whether `image` may be used for it.
    fn takes(self, image: &WorkingImage) -> bool {
        self == For::Screen || !matches!(image.made_by, MadeBy::Engine3 { on_card: true, .. })
    }
}

/// Which working image a render or an open needs.
#[derive(Clone, Debug, PartialEq)]
pub enum Want {
    /// A saved engine-2 record's.
    Engine2,
    /// A saved engine-3 record's: made with exactly these settings, or not at all — a saved
    /// version never falls back to another engine's picture.
    Engine3(RawSettings),
    /// A saved merged burst's: engine 3's, from the frames its settings name.
    /// [`Want::with_frames`] says where they are.
    Burst(RawSettings, Vec<FrameAt>),
    /// Whatever a new edit should use: engine 3 where it can take the file when `engine3` is
    /// set, else engine 2.
    New { engine3: bool },
}

impl Want {
    /// What `edit_json` must be drawn from. An error when this build cannot draw it as saved.
    pub fn for_record(edit_json: &str) -> Result<Want, String> {
        match crate::plugins::edit::record_engine(edit_json) {
            3 => {
                let settings = crate::plugins::edit::record_raw_settings(edit_json)?;
                engine3::check(&settings)?;
                match settings.burst.is_empty() {
                    true => Ok(Want::Engine3(settings)),
                    false => {
                        let frames = settings.burst.iter().map(|f| FrameAt { frame: f.clone(), places: Vec::new() }).collect();
                        Ok(Want::Burst(settings, frames))
                    }
                }
            }
            _ => Ok(Want::Engine2),
        }
    }

    /// What to prepare when a photo showing `record` opens: that record's own image if it
    /// renders from the RAW, else a new edit's (`new_engine`, the user's choice). A record
    /// this build cannot draw gets a new edit's too; the stage then says why it cannot draw it.
    pub fn for_open(record: Option<&str>, new_engine: u32) -> Want {
        let new = Want::New { engine3: new_engine == 3 };
        match record {
            Some(json) if crate::plugins::edit::renders_from_raw(json) => Want::for_record(json).unwrap_or(new),
            _ => new,
        }
    }

    /// The same, knowing where a merged burst's frames may be (`develop_source::burst_frames`):
    /// `find` is asked only for one. Without it only the picture in the cache can be had.
    pub fn with_frames(self, find: impl FnOnce() -> Vec<FrameAt>) -> Want {
        match self {
            Want::Burst(settings, nowhere) => {
                let found = find();
                Want::Burst(settings, if found.len() == nowhere.len() { found } else { nowhere })
            }
            other => other,
        }
    }

    /// The settings engine 3 would develop it with first, if it is asked at all.
    pub(crate) fn engine3(&self) -> Option<RawSettings> {
        match self {
            Want::Engine3(s) | Want::Burst(s, _) => Some(s.clone()),
            Want::New { engine3: true } => Some(engine3::new_settings()),
            Want::Engine2 | Want::New { engine3: false } => None,
        }
    }

    /// The settings of the draft that stands in while this image is made: engine 3's, of one
    /// frame. A merged burst has none (its picture is not any one frame's), nor has engine 2.
    pub(crate) fn drafted(&self) -> Option<RawSettings> {
        self.engine3().filter(|s| s.burst.is_empty())
    }

    /// Whether `image` is the draft of what was asked for. The sharpening does not count: no
    /// draft is sharpened.
    pub fn drafted_as(&self, image: &WorkingImage) -> bool {
        match (&image.made_by, self.drafted()) {
            (MadeBy::Draft { settings }, Some(want)) => settings.unsharpened() == want.unsharpened(),
            _ => false,
        }
    }

    /// Whether `image` is what was asked for. A draft never is.
    pub fn fits(&self, image: &WorkingImage) -> bool {
        match (self, &image.made_by) {
            (_, MadeBy::Draft { .. }) => false,
            (Want::Engine2 | Want::New { engine3: false }, made) => matches!(made, MadeBy::Engine2 { .. }),
            (Want::Engine3(want) | Want::Burst(want, _), MadeBy::Engine3 { settings, .. }) => want == settings,
            (Want::Engine3(_) | Want::Burst(..), MadeBy::Engine2 { .. }) => false,
            (Want::New { engine3: true }, MadeBy::Engine3 { settings, .. }) => *settings == engine3::new_settings(),
            // Engine 2's, but because engine 3 was asked and refused.
            (Want::New { engine3: true }, MadeBy::Engine2 { instead }) => instead.is_some(),
        }
    }
}

/// One resident working image: the token it is reachable by, the catalog its photo id
/// belongs to, and the pixels.
struct Resident {
    token: SourceToken,
    catalog: CatalogIdentity,
    image: Arc<WorkingImage>,
}

/// Resident working images: the current photo and its preloaded neighbours, bounded by
/// bytes. Inserting beyond the budget is refused rather than evicting the
/// current photo; a `clear` on every ownership change is the cleanup the product demands.
pub struct ResidentSet {
    budget_bytes: usize,
    images: Vec<Resident>,
}

/// One 67 MP float image is ~800 MB; four fit a 64 GB machine with room, and one fits a
/// 16 GB laptop.
pub const DEFAULT_BUDGET_BYTES: usize = 4 * 1024 * 1024 * 1024;

impl ResidentSet {
    pub const fn new(budget_bytes: usize) -> Self {
        ResidentSet { budget_bytes, images: Vec::new() }
    }

    /// The image `token` names. A token is minted under one develop claim (its generation is
    /// the claim's job id, never reused), so it names one catalog's photo.
    pub fn get(&self, token: &SourceToken) -> Option<Arc<WorkingImage>> {
        self.images.iter().find(|r| &r.token == token).map(|r| r.image.clone())
    }

    /// [`get`](Self::get), only if the image is `catalog`'s photo.
    pub fn get_in(&self, catalog: CatalogIdentity, token: &SourceToken) -> Option<Arc<WorkingImage>> {
        self.images.iter().find(|r| &r.token == token && r.catalog == catalog).map(|r| r.image.clone())
    }

    /// A resident image of `photo_id` in `catalog` that is what `want` asks for, with its token
    /// (a render outside the session reuses the session's decode rather than loading its own).
    /// Another catalog's
    /// photo with this id is not it (#259).
    pub fn find_photo(&self, catalog: CatalogIdentity, photo_id: i64, want: &Want, what: For) -> Option<(SourceToken, Arc<WorkingImage>)> {
        self.images
            .iter()
            .find(|r| r.catalog == catalog && matches!(r.token, SourceToken::Working { photo_id: p, .. } if p == photo_id) && want.fits(&r.image) && what.takes(&r.image))
            .map(|r| (r.token.clone(), r.image.clone()))
    }

    /// Make `image` resident under `token`, as `catalog`'s photo. `false` when the image would
    /// exceed the budget (unless the set is empty: the current photo always fits — a budget
    /// below one image would otherwise mean no Develop at all).
    ///
    /// Drafts do not make the set "not empty": a draft resident before its photo's image must
    /// not be what the budget refuses that image for.
    pub fn insert(&mut self, catalog: CatalogIdentity, token: SourceToken, image: Arc<WorkingImage>) -> bool {
        // A draft under a working image's token would be taken for one, and the other way round.
        if token.is_draft() != image.is_draft() {
            return false;
        }
        let used: usize = self.images.iter().map(|r| r.image.bytes()).sum();
        let only_drafts = self.images.iter().all(|r| r.token.is_draft());
        if !only_drafts && used + image.bytes() > self.budget_bytes {
            return false;
        }
        self.images.retain(|r| r.token != token);
        self.images.push(Resident { token, catalog, image });
        true
    }

    pub fn clear(&mut self) {
        self.images.clear();
    }

    /// Drop one token's image, if resident. A superseded worker's cleanup: it must not
    /// touch the image a newer claim has meanwhile published.
    pub fn remove(&mut self, token: &SourceToken) -> bool {
        let before = self.images.len();
        self.images.retain(|r| &r.token != token);
        self.images.len() != before
    }

    /// Drop `photo_id`'s images in `catalog` that are not what `want` asks for, and its drafts
    /// that are not the draft of that.
    pub fn drop_unfit(&mut self, catalog: CatalogIdentity, photo_id: i64, want: &Want) {
        self.images.retain(|r| {
            r.catalog != catalog || r.token.resident().is_none_or(|(p, _)| p != photo_id) || want.fits(&r.image) || want.drafted_as(&r.image)
        });
    }

    /// The resident draft of `photo_id` in `catalog` under the claim `generation`, with its token.
    pub fn draft_of(&self, catalog: CatalogIdentity, photo_id: i64, generation: u64) -> Option<(SourceToken, Arc<WorkingImage>)> {
        let token = SourceToken::Draft { photo_id, generation };
        self.get_in(catalog, &token).filter(|i| i.is_draft()).map(|i| (token, i))
    }

    /// Any resident draft of `photo_id`, whichever catalog and claim.
    #[cfg(test)]
    pub(crate) fn draft_of_any(&self, photo_id: i64) -> Option<Arc<WorkingImage>> {
        self.images.iter().find(|r| matches!(r.token, SourceToken::Draft { photo_id: p, .. } if p == photo_id)).map(|r| r.image.clone())
    }

    /// The ownership change of a new claim in `catalog`: keep that catalog's images of `keep`
    /// (the newly opened photo and its neighbours) under the new `generation`, and drop
    /// everything else — another catalog's image of a kept id included (#259). The old tokens
    /// name nothing afterwards — a URL minted under the previous claim 404s, exactly as if
    /// the image had been released — while the pixels survive the step, which is what makes
    /// stepping to a preloaded neighbour instant. Their drafts are kept and re-keyed alike.
    /// Returns the photo ids whose **working image** was kept: a draft is not one.
    pub fn retain_rekey(&mut self, catalog: CatalogIdentity, keep: &[i64], generation: u64) -> Vec<i64> {
        self.images.retain(|r| r.catalog == catalog && r.token.resident().is_some_and(|(photo_id, _)| keep.contains(&photo_id)));
        let mut kept = Vec::new();
        for r in self.images.iter_mut() {
            r.token = r.token.rekeyed(generation);
            if let SourceToken::Working { photo_id, .. } = r.token {
                kept.push(photo_id);
            }
        }
        kept
    }

    pub fn len(&self) -> usize {
        self.images.len()
    }

    pub fn is_empty(&self) -> bool {
        self.images.is_empty()
    }
}

static RESIDENT: Mutex<ResidentSet> = Mutex::new(ResidentSet::new(DEFAULT_BUDGET_BYTES));

/// The working image a token names, if it is resident right now.
pub fn resident(token: &SourceToken) -> Option<Arc<WorkingImage>> {
    RESIDENT.lock().ok()?.get(token)
}

pub(crate) fn with_resident<T>(f: impl FnOnce(&mut ResidentSet) -> T) -> T {
    let mut guard = RESIDENT.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut guard)
}

/// Release every working image. The cleanup half of every ownership transition — the
/// catalog switch calls it from its detach phase, so a switch cannot leave a replaced
/// catalog's decode resident and reachable by a token that names the new catalog's ids.
pub(crate) fn release_all() {
    with_resident(|r| r.clear());
    offline::clear();
}

/// [`release_all`] for a catalog switch: nothing of the old catalog stays in memory.
pub(crate) fn forget_all() {
    release_all();
    kept::clear();
}

/// How many bytes the resident images hold right now — the number a "did it clean up"
/// check reads.
pub fn resident_bytes() -> usize {
    with_resident(|r| r.images.iter().map(|r| r.image.bytes()).sum())
}

/// The resident set is process-global, so tests that assert on it must not interleave:
/// each takes this lock for its whole body.
///
/// A catalog switch's phase one releases the whole set ([`release_all`] from
/// `DetachGuards::trip_and_clear_all`), whichever `AppState` it runs on, so it takes this
/// lock too — in `trip_and_clear_all` itself, under `cfg(test)`, so that no switch-running
/// test anywhere in the crate has to remember it (#133). That is why the lock is
/// re-entrant per thread: a develop test that holds it may run a switch on the same thread.
/// A switch on *another* thread waits for the holder's test to end.
#[cfg(test)]
pub(crate) fn serial() -> Serial {
    static LOCK: Mutex<()> = Mutex::new(());
    if SERIAL_HELD.with(|h| h.get()) {
        return Serial(None);
    }
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    SERIAL_HELD.with(|h| h.set(true));
    Serial(Some(guard))
}

#[cfg(test)]
thread_local! {
    static SERIAL_HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// [`serial`]'s guard: the outermost one on a thread holds the lock.
#[cfg(test)]
pub(crate) struct Serial(#[allow(dead_code)] Option<std::sync::MutexGuard<'static, ()>>);

#[cfg(test)]
impl Drop for Serial {
    fn drop(&mut self) {
        if self.0.is_some() {
            SERIAL_HELD.with(|h| h.set(false));
        }
    }
}

/// A small synthetic working image for ownership tests (`w`×`h`, all black).
#[cfg(test)]
pub(crate) fn test_image(w: u32, h: u32) -> Arc<WorkingImage> {
    use crate::framing::Frames;
    Arc::new(WorkingImage {
        frames: Frames::whole(w, h),
        area: Arc::new(image::Rgb32FImage::new(w, h)),
        made_by: crate::plugins::edit::MadeBy::Engine2 { instead: None },
        cam_mul: [1.0; 4],
        pre_mul: [1.0; 4],
        rgb_cam: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        wbct: Vec::new(),
        decoder: "test",
        camera_ev: None,
        camera_look: None,
        lens: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framing::Framing;
    use crate::plugins::edit::ClipMap;

    /// Runs only with a real RAW at `CHAIRPHOTO_RAW_FIXTURE`: the distance between the
    /// engine-2 as-shot render and the camera's own preview, as mean sRGB values — the
    /// number that sets `BASELINE_EV` and the display default (docs/plans/raw-foundation,
    /// slice 2). Prints every stage's mean so a brightness bug is localizable.
    #[test]
    fn fixture_working_image_renders_near_the_camera_preview() {
        let Ok(fixture) = std::env::var("CHAIRPHOTO_RAW_FIXTURE") else {
            println!("SKIPPED: fixture_working_image_renders_near_the_camera_preview — set CHAIRPHOTO_RAW_FIXTURE");
            return;
        };
        use crate::plugins::edit::{render_proxy, RenderOpts, RenderSource, SourceToken};
        let path = std::path::Path::new(&fixture);
        let d = crate::raw::decode_linear(path, &std::sync::atomic::AtomicBool::new(false)).unwrap();
        let mean16 = d.rgb16.iter().map(|&v| v as f64).sum::<f64>() / d.rgb16.len() as f64 / 65535.0;
        let image = Arc::new(working_image_from(d));
        let picture = image.picture(Framing::Camera);
        let src = &*picture;
        let mean_lin = src.as_raw().iter().map(|&v| v as f64).sum::<f64>() / src.as_raw().len() as f64;
        let max_lin = src.as_raw().iter().cloned().fold(0.0f32, f32::max);
        println!("linear: mean16={mean16:.4} mean_f32={mean_lin:.4} max_f32={max_lin:.3} {}x{}", src.width(), src.height());
        // Stage by stage: the downscale, the display transform, and both together.
        {
            use crate::plugins::edit::linear::{to_display, DisplayTransform, BASELINE_EV};
            let small = crate::plugins::edit::linear::downscale_linear(src, 720);
            let m = |v: &[f32]| v.iter().map(|&x| x as f64).sum::<f64>() / v.len() as f64;
            println!("stage: downscale_linear(720) mean_f32={:.4} max={:.3}", m(small.as_raw()), small.as_raw().iter().cloned().fold(0.0f32, f32::max));
            let mu = |v: &[u8]| v.iter().map(|&x| x as f64).sum::<f64>() / v.len() as f64;
            for ev in [0.0f32, 0.5, 1.0, 1.5] {
                let d = to_display(&small, DisplayTransform::Srgb, ev);
                let soft = to_display(&small, DisplayTransform::Soft { shoulder: 0.8 }, ev);
                println!("stage: baseline {ev:+.1} EV → srgb mean={:.1}  soft mean={:.1}", mu(d.as_raw()), mu(soft.as_raw()));
            }
            let _ = BASELINE_EV;
        }
        let token = SourceToken::Working { photo_id: 1, generation: 1 };
        let out = render_proxy(RenderSource::Working { token, image: image.clone() }, r#"{"engine": 2, "frame": 2}"#, 720, RenderOpts::default()).unwrap().to_rgb8();
        let mean_out = out.as_raw().iter().map(|&v| v as f64).sum::<f64>() / out.as_raw().len() as f64;
        let preview = crate::thumbnails::preview_bytes(path).unwrap();
        let pv = image::load_from_memory(&preview).unwrap().to_rgb8();
        let mean_pv = pv.as_raw().iter().map(|&v| v as f64).sum::<f64>() / pv.as_raw().len() as f64;
        println!("display: engine2 mean={mean_out:.1}/255  camera preview mean={mean_pv:.1}/255  ({}x{} vs {}x{})", out.width(), out.height(), pv.width(), pv.height());
        assert!(mean_lin < 0.9, "the linear working image is not nearly white");
    }

    /// Every file under `dir`, recursively.
    fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = vec![];
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    out.push(p);
                }
            }
        }
        out
    }

    /// With a folder of RAWs (`CHAIRPHOTO_RAW_CORPUS`; run with `--release`): how far each
    /// engine-2 render's corners fall below its centre, with the camera's lens correction
    /// off and on, against the camera's own JPEG — which the camera corrects in-body
    /// (docs/plans/lens-corrections, slice 2). The scene is the same in all three, so the
    /// gap between a render's falloff and the camera's is the lens's share of it.
    #[test]
    fn corpus_lens_correction_brings_corners_to_the_cameras() {
        let Ok(dir) = std::env::var("CHAIRPHOTO_RAW_CORPUS") else {
            println!("SKIPPED: corpus_lens_correction_brings_corners_to_the_cameras — set CHAIRPHOTO_RAW_CORPUS");
            return;
        };
        use crate::plugins::edit::{linear, render_proxy, RenderOpts, RenderSource, SourceToken};
        let mut files: Vec<_> = walk(std::path::Path::new(&dir)).into_iter().filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("arw"))).collect();
        files.sort();
        // Mean linear luma of the four corner boxes over the centre box, in EV.
        let falloff = |img: &image::RgbImage| -> f64 {
            let (w, h) = (img.width(), img.height());
            let luma = |x0: u32, y0: u32, bw: u32, bh: u32| {
                let mut sum = 0.0f64;
                for y in y0..y0 + bh {
                    for x in x0..x0 + bw {
                        let p = img.get_pixel(x, y).0;
                        let lin = |v: u8| (v as f64 / 255.0).powf(2.2);
                        sum += 0.2126 * lin(p[0]) + 0.7152 * lin(p[1]) + 0.0722 * lin(p[2]);
                    }
                }
                sum / (bw * bh) as f64
            };
            let (cw, ch) = (w / 12, h / 12);
            let corners = (luma(0, 0, cw, ch) + luma(w - cw, 0, cw, ch) + luma(0, h - ch, cw, ch) + luma(w - cw, h - ch, cw, ch)) / 4.0;
            let centre = luma(w * 2 / 5, h * 2 / 5, w / 5, h / 5);
            (corners / centre).log2()
        };
        let (mut gap_off, mut gap_on) = (0.0, 0.0);
        for (i, path) in files.iter().enumerate() {
            let d = crate::raw::decode_linear(path, &std::sync::atomic::AtomicBool::new(false)).unwrap();
            assert!(d.lens.as_ref().is_some_and(|l| l.vignetting.is_some()), "{}: no vignetting table", path.display());
            let image = Arc::new(working_image_from(d));
            let preview = crate::thumbnails::preview_bytes(path).unwrap();
            let camera = image::load_from_memory(&preview).unwrap().to_rgb8();
            let ev = linear::camera_match_ev(&linear::downscale_linear(&image.picture(Framing::Camera), 256), &camera).unwrap_or(0.0);
            let render = |lens: bool| {
                let json = format!(r#"{{"engine":2,"frame":2,"display":"camera.2","cameraEv":{ev}{}}}"#, if lens { r#","lens":{"builtin":true}"# } else { "" });
                let token = SourceToken::Working { photo_id: 900 + i as i64, generation: lens as u64 };
                render_proxy(RenderSource::Working { token, image: image.clone() }, &json, 720, RenderOpts::default()).unwrap().to_rgb8()
            };
            let (off, on) = (render(false), render(true));
            let camera = image::imageops::resize(&camera, off.width(), off.height(), image::imageops::FilterType::Triangle);
            let (fc, f0, f1) = (falloff(&camera), falloff(&off), falloff(&on));
            gap_off += (f0 - fc).abs();
            gap_on += (f1 - fc).abs();
            println!(
                "{}: corners vs centre — camera JPEG {fc:+.2} EV, RAW uncorrected {f0:+.2} EV, corrected {f1:+.2} EV",
                path.file_name().unwrap().to_string_lossy()
            );
        }
        let n = files.len().max(1) as f64;
        println!("mean |gap to the camera|: uncorrected {:.2} EV, corrected {:.2} EV", gap_off / n, gap_on / n);
        assert!(gap_on < gap_off, "the correction brings the corners closer to the camera's");
    }

    /// With a real RAW (`CHAIRPHOTO_RAW_FIXTURE`): the clip overlay marks the sensor's
    /// clipped share at the stage size, and a −3 EV pull changes nothing about it.
    #[test]
    fn fixture_clip_overlay_marks_what_the_sensor_clipped() {
        let Ok(fixture) = std::env::var("CHAIRPHOTO_RAW_FIXTURE") else {
            println!("SKIPPED: fixture_clip_overlay_marks_what_the_sensor_clipped — set CHAIRPHOTO_RAW_FIXTURE");
            return;
        };
        use crate::plugins::edit::{clip_overlay_png, SourceToken};
        let d = crate::raw::decode_linear(std::path::Path::new(&fixture), &std::sync::atomic::AtomicBool::new(false)).unwrap();
        let image = Arc::new(working_image_from(d));
        let picture = image.picture(Framing::Camera);
        let full = picture.as_raw().chunks_exact(3).filter(|p| p.iter().any(|&c| c >= 1.0)).count();
        let token = SourceToken::Working { photo_id: 1, generation: 77 };
        let marked = |json: &str| {
            let png = clip_overlay_png(token.clone(), image.clone(), json, 1400).unwrap();
            let m = image::load_from_memory(&png).unwrap().to_rgba8();
            (m.pixels().filter(|p| p.0[3] > 0).count(), m.width() * m.height())
        };
        let (a, n) = marked(r#"{"engine":2,"frame":2,"display":"camera.2"}"#);
        let (b, _) = marked(r#"{"engine":2,"frame":2,"display":"camera.2","tone":{"ev":-3}}"#);
        println!(
            "clip: full-res clipped {:.3}% ; overlay at 1400 marks {:.3}% ({a} of {n})",
            100.0 * full as f64 / (picture.width() as f64 * picture.height() as f64),
            100.0 * a as f64 / n as f64
        );
        assert_eq!(a, b, "no slider moves the sensor's clipping");
    }

    /// With a real RAW (`CHAIRPHOTO_RAW_FIXTURE`): how far an engine-2 export sits from the
    /// view at Fit — resampling order alone — for several records. Sets
    /// `parity::PARITY_TOLERANCE`.
    #[test]
    fn fixture_export_matches_the_view_at_fit() {
        let Ok(fixture) = std::env::var("CHAIRPHOTO_RAW_FIXTURE") else {
            println!("SKIPPED: fixture_export_matches_the_view_at_fit — set CHAIRPHOTO_RAW_FIXTURE");
            return;
        };
        use crate::plugins::edit::{parity, render_image_opts, RenderOpts, RenderSource, SourceToken};
        let d = crate::raw::decode_linear(std::path::Path::new(&fixture), &std::sync::atomic::AtomicBool::new(false)).unwrap();
        let image = Arc::new(working_image_from(d));
        for (i, json) in [
            r#"{"engine":2,"display":"camera.2"}"#,
            r#"{"engine":2,"display":"camera.2","tone":{"ev":0.7,"contrast":0.4,"shadows":0.3}}"#,
            r#"{"engine":2,"display":"camera.2","straighten":2,"crop":{"x":0.1,"y":0.1,"w":0.7,"h":0.8},"grain":{"amount":0.5,"size":1.2},"vignette":-0.4}"#,
        ]
        .iter()
        .enumerate()
        {
            let token = SourceToken::Working { photo_id: 1, generation: 500 + i as u64 };
            let out = render_image_opts(RenderSource::Working { token: token.clone(), image: image.clone() }, json, 0, RenderOpts::default()).unwrap();
            let d = parity::fit_difference(&token, &image, json, &out).unwrap();
            println!("parity: record {i} mean |Δ| at Fit {d:.2} (tolerance {})", parity::PARITY_TOLERANCE);
            assert!(d <= parity::PARITY_TOLERANCE, "resampling alone should stay inside the tolerance");
        }
    }

    /// With a real RAW (`CHAIRPHOTO_RAW_FIXTURE`): the as-shot Kelvin and tint the camera's
    /// multipliers place, and that rendering them changes nothing.
    #[test]
    fn fixture_as_shot_kelvin_is_plausible_and_renders_as_shot() {
        let Ok(fixture) = std::env::var("CHAIRPHOTO_RAW_FIXTURE") else {
            println!("SKIPPED: fixture_as_shot_kelvin_is_plausible_and_renders_as_shot — set CHAIRPHOTO_RAW_FIXTURE");
            return;
        };
        use crate::plugins::edit::linear;
        let d = crate::raw::decode_linear(std::path::Path::new(&fixture), &std::sync::atomic::AtomicBool::new(false)).unwrap();
        println!("kelvin: cam_mul {:?} pre_mul {:?}", d.cam_mul, d.pre_mul);
        let (k, t) = linear::as_shot_kelvin(&d.cam_mul, &d.pre_mul, &d.rgb_cam, &d.wbct).expect("an as-shot light");
        println!("kelvin: as shot {k:.0} K, tint {t:+.1}");
        // The camera's own labelled presets (Sony stores WB_RGBLevels<N>K), when exiftool
        // can read them: what the model makes of each.
        if let Ok(out) = std::process::Command::new("exiftool").args(["-s", "-WB_RGBLevels*"]).arg(&fixture).output() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let Some((name, vals)) = line.split_once(':') else { continue };
                let v: Vec<f32> = vals.split_whitespace().filter_map(|x| x.parse().ok()).collect();
                if v.len() != 3 {
                    continue;
                }
                let cm = [v[0], v[1], v[2], v[1]];
                if let Some((pk, pt)) = linear::as_shot_kelvin(&cm, &d.pre_mul, &d.rgb_cam, &d.wbct) {
                    println!("kelvin: preset {:<28} → {pk:6.0} K, tint {pt:+.1}", name.trim());
                }
            }
        }
        assert!((1667.0..25000.0).contains(&k));
        let m = linear::wb_matrix(&linear::WbSpec::Kelvin { kelvin: k, tint: t }, &d.cam_mul, &d.pre_mul, &d.rgb_cam, &d.wbct).unwrap();
        for (i, row) in m.iter().enumerate() {
            for (j, v) in row.iter().enumerate() {
                assert!((v - if i == j { 1.0 } else { 0.0 }).abs() < 1e-3, "{m:?}");
            }
        }
    }

    fn rss_mb() -> f64 {
        let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        s.lines()
            .find(|l| l.starts_with("VmRSS:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|kb| kb.parse::<f64>().ok())
            .map(|kb| kb / 1024.0)
            .unwrap_or(f64::NAN)
    }

    /// With a real RAW (`CHAIRPHOTO_RAW_FIXTURE`): the process's resident memory before a
    /// decode, with the working image resident (and its offline twin), and after the
    /// release a Develop exit performs — the plan's "RSS before/after a quit from the
    /// Darkroom", measured without a window.
    #[test]
    fn fixture_memory_is_returned_when_develop_releases() {
        let Ok(fixture) = std::env::var("CHAIRPHOTO_RAW_FIXTURE") else {
            println!("SKIPPED: fixture_memory_is_returned_when_develop_releases — set CHAIRPHOTO_RAW_FIXTURE");
            return;
        };
        let _serial = serial();
        release_all();
        let path = std::path::Path::new(&fixture);
        let before = rss_mb();
        let d = crate::raw::decode_linear(path, &std::sync::atomic::AtomicBool::new(false)).unwrap();
        let image = Arc::new(working_image_from(d));
        let bytes = image.bytes();
        let token = SourceToken::Working { photo_id: 1, generation: 1 };
        assert!(with_resident(|r| r.insert(CatalogIdentity::unopened(1), token.clone(), image)));
        // A render at the stage size, so the framed-base cache holds its share too.
        let img = resident(&token).unwrap();
        let _ = crate::plugins::edit::render_proxy(
            crate::plugins::edit::RenderSource::Working { token: token.clone(), image: img.clone() },
            r#"{"engine":2,"display":"camera.2"}"#,
            1400,
            crate::plugins::edit::RenderOpts::default(),
        )
        .unwrap();
        drop(img);
        let resident_mb = rss_mb();
        release_all();
        let after = rss_mb();
        println!(
            "memory: before {before:.0} MB · working image {:.0} MB resident → RSS {resident_mb:.0} MB · after release {after:.0} MB ({:+.0} MB vs before)",
            bytes as f64 / 1048576.0,
            after - before
        );
        assert_eq!(resident_bytes(), 0);
        assert!(after - before < bytes as f64 / 1048576.0 / 4.0, "most of the working image went back to the OS");
    }

    /// With two real RAWs (`CHAIRPHOTO_RAW_FIXTURE`, `CHAIRPHOTO_RAW_FIXTURE_2`): slider
    /// frames at the drag tier (720 px, look-only, framed base warm) alone, then while the
    /// second photo is prepared on another thread — from the decoder, then from the
    /// `.rawf` cache — the way neighbour preload runs during a drag. Prints p50/p95.
    #[test]
    fn fixture_neighbour_preparation_and_drag_frames() {
        let (Ok(a), Ok(b)) = (std::env::var("CHAIRPHOTO_RAW_FIXTURE"), std::env::var("CHAIRPHOTO_RAW_FIXTURE_2")) else {
            println!("SKIPPED: fixture_neighbour_preparation_and_drag_frames — set CHAIRPHOTO_RAW_FIXTURE and _2");
            return;
        };
        use crate::plugins::edit::{render_proxy, RenderOpts, RenderSource};
        use std::sync::atomic::{AtomicBool, Ordering};
        let d = crate::raw::decode_linear(std::path::Path::new(&a), &AtomicBool::new(false)).unwrap();
        let image = Arc::new(working_image_from(d));
        let token = SourceToken::Working { photo_id: 1, generation: 900 };
        let frame = |i: usize| {
            let ev = (i % 20) as f32 * 0.05 - 0.5;
            let json = format!(r#"{{"engine":2,"display":"camera.2","tone":{{"ev":{ev}}}}}"#);
            let t = std::time::Instant::now();
            render_proxy(RenderSource::Working { token: token.clone(), image: image.clone() }, &json, 720, RenderOpts::default()).unwrap();
            t.elapsed().as_secs_f64() * 1000.0
        };
        frame(0); // warm the framed base
        let stats = |mut v: Vec<f64>| {
            v.sort_by(|x, y| x.partial_cmp(y).unwrap());
            (v[v.len() / 2], v[(v.len() * 95) / 100], v.len())
        };
        let alone: Vec<f64> = (0..60).map(frame).collect();
        let (p50, p95, _) = stats(alone);
        println!("drag: alone               p50 {p50:6.1} ms  p95 {p95:6.1} ms");
        for (label, from_cache) in [("decoding a neighbour", false), ("neighbour from .rawf", true)] {
            let b = b.clone();
            let root = std::env::temp_dir().join(format!("chairphoto-drag-bench-{}", std::process::id()));
            if from_cache {
                // Prime the cache so the timed load is a read.
                let path = std::path::Path::new(&b);
                let key = super::cache::CacheKey::for_file(path).unwrap();
                let d = crate::raw::decode_linear(path, &AtomicBool::new(false)).unwrap();
                super::cache::write_in(&root, &key, &d).unwrap();
            }
            let done = Arc::new(AtomicBool::new(false));
            let done2 = done.clone();
            let root2 = root.clone();
            let worker = std::thread::spawn(move || {
                let t = std::time::Instant::now();
                let path = std::path::Path::new(&b);
                let d = if from_cache {
                    super::cache::read_in(&root2, &super::cache::CacheKey::for_file(path).unwrap()).unwrap()
                } else {
                    crate::raw::decode_linear(path, &AtomicBool::new(false)).unwrap()
                };
                let _img = working_image_from(d);
                done2.store(true, Ordering::Relaxed);
                t.elapsed().as_secs_f64() * 1000.0
            });
            let mut during = Vec::new();
            let mut i = 0;
            while !done.load(Ordering::Relaxed) {
                during.push(frame(i));
                i += 1;
            }
            let took = worker.join().unwrap();
            let _ = std::fs::remove_dir_all(&root);
            if during.is_empty() {
                println!("drag: {label:<22} (finished in {took:.0} ms before a frame)");
                continue;
            }
            let (p50, p95, n) = stats(during);
            println!("drag: {label:<22} p50 {p50:6.1} ms  p95 {p95:6.1} ms  ({n} frames over {took:.0} ms)");
        }
    }

    fn img(w: u32, h: u32) -> Arc<WorkingImage> {
        test_image(w, h)
    }

    /// The catalog the tests' photos belong to.
    fn cat() -> CatalogIdentity {
        CatalogIdentity::unopened(1)
    }

    /// #259: a resident image is one catalog's photo. Another catalog's photo with the same
    /// id — say a decode a tripped worker left behind across a switch — is neither found for
    /// this catalog's render nor adopted by this catalog's claim; the claim drops it.
    #[test]
    fn another_catalogs_image_of_the_same_id_is_neither_found_nor_adopted() {
        let (a, b) = (CatalogIdentity::unopened(1), CatalogIdentity::unopened(2));
        let mut set = ResidentSet::new(usize::MAX);
        let a_token = SourceToken::Working { photo_id: 5, generation: 7 };
        assert!(set.insert(a, a_token.clone(), img(37, 23)));
        assert_eq!(set.find_photo(a, 5, &Want::Engine2, For::Screen).map(|(t, _)| t), Some(a_token.clone()), "A finds its own");
        assert!(set.find_photo(b, 5, &Want::Engine2, For::Screen).is_none(), "B's photo 5 is another photo");

        assert!(set.retain_rekey(b, &[5], 8).is_empty(), "B's claim adopts nothing");
        assert!(set.is_empty(), "and A's image is dropped with the rest");
        assert!(set.get(&SourceToken::Working { photo_id: 5, generation: 8 }).is_none());
    }

    #[test]
    fn remove_drops_only_the_named_token() {
        let mut set = ResidentSet::new(usize::MAX);
        let a = SourceToken::Working { photo_id: 1, generation: 1 };
        let b = SourceToken::Working { photo_id: 2, generation: 2 };
        assert!(set.insert(cat(), a.clone(), img(4, 4)));
        assert!(set.insert(cat(), b.clone(), img(4, 4)));
        assert!(set.remove(&a));
        assert!(!set.remove(&a), "already gone");
        assert!(set.get(&a).is_none());
        assert!(set.get(&b).is_some(), "the other image is untouched");
    }

    /// One photo's image is found, and kept over a claim, only by what asked for its engine.
    #[test]
    fn an_image_answers_only_for_its_own_engine() {
        let by = |made_by: MadeBy| {
            let mut i = test_image(4, 4).clone_for_test();
            i.made_by = made_by;
            Arc::new(i)
        };
        let settings = engine3::new_settings();
        let two = by(MadeBy::Engine2 { instead: None });
        let fell_back = by(MadeBy::Engine2 { instead: Some("not a mosaic".into()) });
        let three = by(MadeBy::Engine3 { settings: settings.clone(), clipped: Arc::new(ClipMap { bits: vec![0; 2] }), no_sharpening: false, on_card: false });
        let new = |n: u32| Want::for_open(None, n);
        let saved = |json: &str| Want::for_open(Some(json), 3);
        let e3 = serde_json::json!({ "engine": 3, "raw": settings }).to_string();
        // (want, fits engine 2's, engine 2's as a fallback, engine 3's)
        for (want, fits) in [
            (new(2), [true, true, false]),
            (new(3), [false, true, true]),
            (saved(r#"{"engine":2}"#), [true, true, false]),
            (saved(r#"{"tone":{"ev":1}}"#), [false, true, true]),
            (saved(&e3), [false, false, true]),
            (Want::Engine3(RawSettings { denoise: 0.25, ..settings.clone() }), [false, false, false]),
        ] {
            assert_eq!([&two, &fell_back, &three].map(|i| want.fits(i)), fits, "{want:?}");
        }
        let mut set = ResidentSet::new(usize::MAX);
        let token = |p: i64| SourceToken::Working { photo_id: p, generation: 1 };
        set.insert(cat(), token(1), two.clone());
        set.insert(cat(), token(2), two);
        assert!(set.find_photo(cat(), 1, &saved(&e3), For::Screen).is_none());
        set.drop_unfit(cat(), 1, &saved(&e3));
        assert_eq!(set.retain_rekey(cat(), &[1, 2], 2), [2], "photo 1's needs a decode");

        // What a graphics card drew fits the version, and only a screen may have it.
        let drawn = by(MadeBy::Engine3 { settings, clipped: Arc::new(ClipMap { bits: vec![0; 2] }), no_sharpening: false, on_card: true });
        set.insert(cat(), token(3), drawn);
        assert!(set.find_photo(cat(), 3, &saved(&e3), For::Screen).is_some());
        assert!(set.find_photo(cat(), 3, &saved(&e3), For::File).is_none());
        set.insert(cat(), token(4), three);
        assert!(set.find_photo(cat(), 4, &saved(&e3), For::File).is_some());
    }

    #[test]
    fn retain_rekey_keeps_only_the_named_photos_under_the_new_generation() {
        let mut set = ResidentSet::new(usize::MAX);
        for id in [1, 2, 3] {
            assert!(set.insert(cat(), SourceToken::Working { photo_id: id, generation: 7 }, img(4, 4)));
        }
        let mut kept = set.retain_rekey(cat(), &[2, 3, 9], 8);
        kept.sort();
        assert_eq!(kept, vec![2, 3]);
        assert_eq!(set.len(), 2);
        for id in [2, 3] {
            assert!(set.get(&SourceToken::Working { photo_id: id, generation: 8 }).is_some());
            assert!(set.get(&SourceToken::Working { photo_id: id, generation: 7 }).is_none(), "old tokens name nothing");
        }
        assert!(set.get(&SourceToken::Working { photo_id: 1, generation: 7 }).is_none());
        assert!(set.retain_rekey(cat(), &[], 9).is_empty());
        assert!(set.is_empty());
    }

    #[test]
    fn resident_set_never_evicts_the_current_photo() {
        let one = img(100, 100); // 120 000 bytes
        let mut set = ResidentSet::new(one.bytes() + 10);
        let cur = SourceToken::Working { photo_id: 1, generation: 1 };
        assert!(set.insert(cat(), cur.clone(), one.clone()));
        let neighbour = SourceToken::Working { photo_id: 2, generation: 1 };
        assert!(!set.insert(cat(), neighbour.clone(), img(100, 100)), "over budget: refused");
        assert!(set.get(&cur).is_some(), "…and the current photo stays");
        assert!(set.get(&neighbour).is_none());
        // A budget too small for even one image still admits the current photo.
        let mut tiny = ResidentSet::new(1);
        assert!(tiny.insert(cat(), cur.clone(), one));
        set.clear();
        assert!(set.is_empty());
    }
}

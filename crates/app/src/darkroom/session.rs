//! [`Darkroom`]: the Develop surface's state — React's `DevelopSurface` (it outlives each
//! photo) and the state half of `DarkroomView` (one [`OpenPhoto`] per photo, so nothing —
//! working record, pending autosave, stage — crosses from one photo to the next).
//!
//! # Opening and leaving
//!
//! The shell decides what is on the stage (`ShellState::surface`); the Darkroom follows it
//! ([`Darkroom::sync`], run whenever the shell changes). On `Surface::Develop` it opens the
//! shell's active photo, bound to the catalog its row was read from (`ShellState::rows_from`);
//! a different active photo (the filmstrip, ← / →) saves the pending change and opens that
//! one; any other surface saves and leaves — the develop session is released and the
//! Library's rows re-read (covers and version counts may have changed).
//!
//! A photo opened again while a commit (or version operation) of its earlier open is still on
//! the worker reads its versions only once that has landed (`Darkroom::finish_leaving`): the
//! Runner is a pool that may run a newer task first, and a read that overtook the commit
//! creating "Version 1" would show the Original and make a second "Version 1" (#189). Until
//! the read answers its record is not editable.
//!
//! The develop session's opens and closes each carry a ticket minted when the call is made
//! (`Darkroom::session_call`), and core lets an open claim or a close trip only if no newer
//! call has (`editing::DevelopOrder`): a close or an older open that the pool runs after a
//! newer open never trips its claim (#203), and the calls run side by side, so one open that
//! stalls on a share does not hold back the next photo's (#225).
//!
//! # The record, the stage, the save
//!
//! Every control produces the next record ([`Darkroom::apply`], the record maths in
//! `chairphoto_model::darkroom::controls`). Each change goes to the [`DarkroomStage`] (fast
//! frames while dragging, the full frame after it settles), follows the tone strip's zone masses from each taken fast frame (#271) and measures them
//! for the full record after the settle, and — after [`AUTOSAVE_QUIET`] — commits a history step to the
//! active version through core (`app::editing::write_version_then_refresh_monochrome`), on a
//! worker, one commit at a time. A photo with no version gets "Version N" on its first
//! change. While the RAW is being prepared the autosave waits (the engine a save is stamped
//! with is not decided yet); leaving saves whatever is pending regardless.
//!
//! # The first picture (engine 3's draft)
//!
//! While the RAW's picture is developed, core announces its **draft** (`develop::draft`): the
//! same sensor data at screen size, with the engine, settings, look and white balance the
//! picture will have. The stage draws from the draft's token ([`OpenPhoto::stage_token`]) with
//! the record stamped as it will be, so tone, white balance and colour are live at once and
//! mean what they will mean on the picture; when that lands the stage moves to it, starting
//! from the draft's frame, and the record, the zoom and the overlays stay as they are.
//!
//! The draft is the stage's alone and no version's image: [`OpenPhoto::source_token`] is none
//! while it is shown, so the clipping layer, the settled masses, the auto-tone fragment, the
//! proofs and duels and the loupe print wait for the picture or keep to the camera's preview,
//! as they do while it is prepared without one. The photo still counts as preparing: the badge
//! says so, the autosave waits, and a new edit's Sharpening slider waits (`Sharpening::Later`).
//! Leaving meanwhile saves the record as it is stamped, for the picture: nothing in it is the
//! draft's.
//!
//! Once a draft is on the stage the camera's preview does not come back for that record. A
//! picture that lands before the draft's frame was drawn leaves the draft's stage drawing
//! ([`OpenPhoto::standin`]) and takes its frame; a record whose RAW is asked for again
//! meanwhile holds the stage on the draft's frame (`parked`). Only a develop that fails, and
//! a version that is not drawn from this RAW develop, go back to the preview.
//!
//! # Sharpening (engine 3)
//!
//! Capture sharpening is part of the RAW's working image, not of the frame render, so another
//! amount (`OpenPhoto::sharpening`, [`Darkroom::set_sharpening`]) needs another image. From the
//! change until that image is there the stage is **held** (`Resharpen`): it keeps the picture
//! before the change, asks for no frame — no request ever pairs a record with the image of
//! another amount — and the badge says that the sharpening is being updated. The session is
//! asked once the amount has been still for [`RESHARPEN_QUIET`]; core has the unsharpened
//! picture in its cache. An amount changed back before that is simply drawn again. While the
//! photo's first image is still being made, a change waits for it, so a drag never starts the
//! noise reduction over.
//!
//! # Catalog identity
//!
//! Every read and write keyed by the photo or its version is bound to the [`CatalogIdentity`]
//! the photo was opened under (`with_catalog_as` in core). A switch the UI has not heard of
//! yet makes them fail closed — the autosave reports "The catalog changed…" and keeps the
//! change unsaved; `catalog:switched` closes the Darkroom without saving (the photo it shows
//! belongs to a catalog that is no longer open) and returns to the Library. Renders are bound
//! the same way (#251): every frame, the clipping layer, the Duel's and the Proof sheet's
//! variants and the loupe print carry that identity (`EditJob::catalog`), and the worker
//! renders one only while its catalog is open, checked under the catalog lock — in a switch's
//! window it renders nothing (`CATALOG_CHANGED`, dropped like a cancellation), never the new
//! catalog's photo of that id; and a render for the old catalog's photo id can never be
//! adopted by a stage of the new one, since the keys differ.
//!
//! # The filmstrip (#134)
//!
//! The strip is the Library's rows, a window around the open photo. Each frame shows the
//! photo's cover look — its cover version's edited thumbnail, the same render the Library
//! grid's tier makes — keyed by the cover token of its row (version and revision) and the
//! catalog the rows were read from (`ImageStore::request_looks`, under the strip's own
//! claim): a row re-read with a new token asks again and drops the earlier look's result; a
//! photo that leaves the window is released; a render that finishes in another catalog is
//! refused on the worker; `catalog:switched` empties the store. Like React's, the tokens are
//! the rows': a frame changes when the Library's rows are re-read, not on every autosave.
//!
//! # The rails (#112)
//!
//! A preset, a proof, a duel pick or a reset is one named step through a labelled
//! [`Darkroom::apply`]; crop, rotate, perspective and the lens switch are record changes like
//! any slider's. What changes *which* version is edited, or its place in history — a history
//! step (the panel, Ctrl+Z / Ctrl+Shift+Z / Ctrl+Y), the version shelf, "+ New version",
//! "Develop with the new engine", the cover, a duel's ⑂ — is a **version operation**
//! (`rails`): it saves what is pending first and runs after any commit already on the
//! worker, one at a time, as React chained them after its autosave (`chainRef`). A save that
//! fails drops the operations queued behind it (the change stays on screen, the banner says
//! why); leaving the photo drops those still queued, and the status line says so. While an
//! operation that replaces the record — a history step, a version switch, "Develop with the
//! new engine" — is on the worker the record is not editable
//! (`OpenPhoto::editable`): a change is refused, not made and then dropped as React's
//! `setWorking(record)` did (saved on top of a step it would also cut the redo branch the
//! step left). "+ New version", the cover and a duel's ⑂ keep the record, so a change made
//! while they run is kept and saved after them — after "+ New version", into the new
//! version, also when the photo is left before the fork lands.
//!
//! Presets live in the catalog's settings (`basic-editor.presets`), read-modify-written on a
//! worker under one catalog lock; they and the crop overlay (`editor.crop_overlay`) are
//! written one at a time per key, in the order made (`Darkroom::write_in_order`), so a stale
//! write can never land after a newer one in the catalog or on screen.

use super::stage::{DarkroomStage, FrameMasses, FrameTier, StageFailure, SETTLE};
use crate::image_store::{ClaimId, ImageStore, Submit};
use crate::model::{AppModel, AppModelEvent};
use crate::shell::state::{RowsLanded, ShellState, Surface};
use crate::storage::Runner;
use chairphoto_core::app::editing::{self, Around, DevelopTicket, Shown};
use chairphoto_core::app::{with_catalog_as, AppState, CatalogIdentity, CoreEvent};
use chairphoto_core::catalog::{CoverPin, NewVersion, Photo, PhotoVersion, VersionHistory};
use chairphoto_core::develop_source::{new_edit_engine, newest_revision, opens_alike, DevelopSource, Sharpen, NEW_EDIT_ENGINE_KEY};
use chairphoto_core::plugins::edit::SourceToken;
use chairphoto_model::darkroom::develop_source::{badge_for, badge_for_sharpening, badge_for_undrawn, is_preparing, reduce_source, BadgeTone, SourceBadge, SourceState};
use chairphoto_model::darkroom::filmstrip::{around, cover_look, nearest_first, window_around, CoverLook, STRIP_RADIUS};
use chairphoto_model::darkroom::history::{describe_change, should_amend, LastStep};
use chairphoto_model::darkroom::kelvin::{KelvinContext, WbPrefer, WB_SLIDER_KEY};
use chairphoto_model::darkroom::render_timing::{RENDER_TIMING_KEY, RENDER_TIMING_SUMMARY_KEY};
use chairphoto_model::darkroom::stage_json::stage_json_for;
use chairphoto_model::darkroom::geometry::OVERLAY_KEY;
use chairphoto_model::darkroom::upgrade::stamps_newest;
use chairphoto_model::editing::{
    as_linear_record, frame_of, is_burst, is_engine1_version, is_linear, parse_edit, sharpening, with_sharpening, CropOverlay, Field, RawStamp, VersionEdit, ENGINE_RAWDEV,
};
use chairphoto_model::presets::{parse_user_presets, DevelopPreset, USER_PRESETS_KEY};
use gpui_kit::{AppContext as _, Context, Entity, Subscription, Task};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

mod rails;
pub use rails::DarkroomEvent;

/// A version operation waiting for the commit before it (see the module docs).
type Op = Box<dyn FnOnce(&mut Darkroom, u64, &mut Context<Darkroom>)>;

/// A catalog-setting write waiting for the one before it of the same key.
type SettingWrite = Box<dyn FnOnce(&mut Darkroom, &mut Context<Darkroom>)>;

/// The Darkroom's writes of one catalog setting, one on the worker at a time
/// (`Darkroom::write_in_order`).
#[derive(Default)]
struct SettingChain {
    running: bool,
    queued: VecDeque<SettingWrite>,
}

/// A call on the develop session (`Darkroom::session_call`).
enum SessionCall {
    /// Claim it for open `seq`'s photo, for what is `shown`, with the neighbours to preload.
    /// `ask` numbers the calls for one photo ([`OpenPhoto::asks`]).
    Open { seq: u64, ask: u64, from: CatalogIdentity, photo_id: i64, shown: Shown, around: Around },
    Close,
}

/// "🖥 Loupe print" on or off (`"0"` off; anything else, or nothing stored, on).
pub const PRINT_ON_LOUPE_KEY: &str = "basic-editor.printOnLoupe";

/// Quiet time after a change before it is saved as a history step (React: 600 ms).
pub const AUTOSAVE_QUIET: Duration = Duration::from_millis(600);

/// How long the sharpening must be still before the RAW is made again with it.
pub const RESHARPEN_QUIET: Duration = Duration::from_millis(300);

/// What decides the RAW's image for `record`: its engine and settings, nothing for one that is on
/// no RAW engine.
fn raw_engine(record: &VersionEdit) -> (Field<f64>, Field<serde_json::Value>) {
    match is_linear(record) {
        true => (record.engine.clone(), record.raw.clone()),
        false => (Field::Absent, Field::Absent),
    }
}

/// The resident image has another amount of sharpening than the working record (see the module
/// docs): the stage is held until the record's own is there.
struct Resharpen {
    /// Runs out when the amount has been still long enough to ask for it.
    timer: Option<Task<()>>,
    /// The session has been asked, and with that the resident image is released: its token
    /// names nothing any more, whatever amount the record goes back to.
    asked: bool,
}

/// What the Sharpening slider is for the open photo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sharpening {
    /// Not offered: the version is not engine 3's.
    Hidden,
    /// Engine 3 does not sharpen this photo.
    NotForThisPhoto,
    /// A new edit whose RAW is still being prepared: it will start on the automatic amount.
    Later,
    /// Percent of the automatic amount; 0 is off.
    Amount(u8),
}

/// Where the `.cube` LUTs live: `app::luts_dir` in the app; a test's own folder in tests.
pub type LutsDir = Arc<dyn Fn() -> Result<PathBuf, String> + Send + Sync>;

/// The develop session's calls into core, run on a worker: claim it for a photo (the edit it
/// shows, which decides the engine, and its neighbours to preload) and release it, each with the ticket minted when the call was
/// made. `editing::develop_open` / `develop_close` in the app; tests record what took effect.
#[derive(Clone)]
pub struct DevelopCalls {
    pub open: Arc<dyn Fn(&AppState, DevelopTicket, CatalogIdentity, i64, &Shown, &Around) -> Result<DevelopSource, String> + Send + Sync>,
    pub close: Arc<dyn Fn(&AppState, DevelopTicket) -> Result<(), String> + Send + Sync>,
}

impl Default for DevelopCalls {
    fn default() -> Self {
        DevelopCalls {
            open: Arc::new(|state, ticket, from, photo_id, shown, around| editing::develop_open(state, Some(from), photo_id, shown, around, ticket)),
            close: Arc::new(editing::develop_close),
        }
    }
}

/// See [`OpenPhoto::upgrading`].
pub(super) struct Upgrade {
    /// The version it started from: what is shown again if it cannot be done.
    pub version_id: i64,
    pub name: String,
    pub record: VersionEdit,
}

/// The versions "Delete old versions" names, as they were when it was clicked.
#[derive(Clone, Debug, PartialEq)]
pub struct DeleteOld {
    pub ids: Vec<i64>,
    pub names: Vec<String>,
    /// The upgraded copy to show instead, when the version on the stage is one of them.
    pub instead: Option<i64>,
}

/// One photo in the Darkroom.
pub struct OpenPhoto {
    /// Bumped per open: a worker's answer for an earlier open is dropped.
    pub seq: u64,
    pub photo: Photo,
    /// The catalog the photo's row was read from: every read and write here, and every
    /// frame its stages render (`EditJob::catalog`, #251), is bound to it.
    pub from: CatalogIdentity,
    /// The version edited (`None`: the Original — the first change creates one).
    pub version_id: Option<i64>,
    /// A commit created `version_id` but its first write failed: the shell has not been
    /// given the version yet, so the next commit reads its row back.
    version_unlisted: bool,
    /// How many versions the photo had, for the "Version N" a first change creates.
    pub versions_len: usize,
    /// The photo's versions, for the shelf (read at the open and after each operation).
    pub versions: Vec<PhotoVersion>,
    /// How the photo's Library face is chosen (#252): automatically (the version changed
    /// last), or pinned to the original or a version. Read from the photo's row at the open,
    /// set by the pin operations.
    pub pin: CoverPin,
    /// The proof last adopted: the name "+ New version" gives.
    adopted_label: Option<String>,
    /// Version operations waiting for the commit on the worker.
    ops: VecDeque<Op>,
    /// The perspective handles are up: the stage renders the picture un-warped.
    pub perspective_mode: bool,
    /// The proof sheet's auto-tone fragment (`None` until measured for this source).
    pub auto_fragment: Option<VersionEdit>,
    auto_seq: u64,
    /// The record the clipping layer was last asked for.
    clip_shown: String,
    /// The working record: what the controls show.
    pub working: VersionEdit,
    /// What the version holds (last saved or loaded), as JSON and as a record.
    committed_json: String,
    committed: VersionEdit,
    last_step: Option<LastStep>,
    /// A caller-named change ("Reset", later "Proof: Portra") for the next commit.
    next_label: Option<String>,
    /// The version is resolved: autosave may run.
    pub loaded: bool,
    /// Opened while a commit or version operation of the photo's earlier open was still on
    /// the worker (`Darkroom::leaving`): its versions are read once that lands, as a read
    /// made now could overtake it on the pool (#189). Changes are refused until they are.
    reopened_during_commit: bool,
    /// While that read waits: `Some(active)`, the shell's version to resolve to then.
    awaiting_left: Option<Option<i64>>,
    pub history: Option<VersionHistory>,
    pub source: SourceState,
    /// The engine the develop session was last asked to prepare for (`raw_engine`).
    /// None: before the versions were read, so for the photo's Library face, which only the
    /// image itself tells for sure (`Shown::Unread`).
    asked_for: Option<(Field<f64>, Field<serde_json::Value>)>,
    /// The record that open named (`None`: the Original); once the versions are read, the
    /// Library face's for one made before.
    asked_record: Option<String>,
    /// How many times the session was asked to prepare this photo: only the last one's answer
    /// counts. An earlier one's may hold the image of the other engine.
    asks: u64,
    /// The last one's ticket: an event that answers an earlier one is dropped.
    asked_ticket: Option<DevelopTicket>,
    /// The stage is held for another amount of sharpening.
    resharpen: Option<Resharpen>,
    /// The version was made on engine 1 (the camera preview): it keeps rendering there.
    pub engine1_version: bool,
    /// A version on its way to the newest engine (`Darkroom::upgrade_version`): the Original is
    /// shown while its picture, which the copy starts from, is prepared. Changes are refused.
    pub(super) upgrading: Option<Upgrade>,
    /// "Delete old versions" was clicked: what it would delete, until the user answers.
    pub delete_asked: Option<DeleteOld>,
    pub stage: Entity<DarkroomStage>,
    /// The sensor-clipping layer, while it is on.
    pub clip_stage: Option<Entity<DarkroomStage>>,
    pub show_clipping: bool,
    /// The tone strip's zone masses for the settled record (empty until measured).
    pub masses: Vec<f32>,
    pub(super) masses_seq: u64,
    /// The stage generation the bars' masses describe (a taken fast frame's, or the settled
    /// record's). A fast frame's masses apply only while newer than this (#271).
    masses_gen: u64,
    masses_timer: Option<Task<()>>,
    /// The loupe print's settle (`Darkroom::schedule_print`).
    print_timer: Option<Task<()>>,
    autosave_timer: Option<Task<()>>,
    /// A commit is on the worker; another change waits for it (`commit_again`).
    committing: bool,
    /// A version operation that replaces the working record (a history step, a version
    /// switch, "Develop with the new engine") is on the worker: changes are refused until it
    /// answers (see [`Darkroom::apply`]).
    replacing: bool,
    commit_again: bool,
    pub saving: bool,
    /// A commit of this open saved: the photo's face may have moved to the version (#252),
    /// so its row's face is read again once the photo is left within Develop — the filmstrip
    /// shows the face its row names.
    saved: bool,
    _stage_watch: Vec<Subscription>,
    /// The draft's stage, kept while its frame is still being drawn and the picture's stage
    /// has none: that frame goes to the picture's stage when it arrives, so the stage is not
    /// empty between the two. Gone once either has drawn.
    pub(super) standin: Option<(Entity<DarkroomStage>, Subscription)>,
    /// The record's RAW was asked for again while its draft was on the stage (another amount
    /// of sharpening): the stage is held on the draft's frame until core answers with the
    /// draft again or with the picture. Never back to the camera's preview in between.
    parked: bool,
}

impl OpenPhoto {
    /// The working record as saved: stamped with the engine that renders it (engine 1 =
    /// as is; on the RAW = `as_linear_record` with the engine that made the resident image and
    /// this frame's camera match). A record rebuilt from the working one's geometry must carry
    /// its frame (`frame_of`).
    pub fn stamped(&self, record: &VersionEdit) -> VersionEdit {
        match self.stamp() {
            Some(stamp) => as_linear_record(record, &stamp),
            None => record.clone(),
        }
    }

    /// The RAW engine and settings the working record names; absent for one with none.
    fn raw_engine(&self) -> (Field<f64>, Field<serde_json::Value>) {
        raw_engine(&self.working)
    }

    /// The record shown, as the session is asked to prepare it; none for the Original until a
    /// change has put it on an engine (its version is only made by the autosave).
    fn shown_record(&self) -> Option<String> {
        (self.version_id.is_some() || is_linear(&self.working)).then(|| self.working.to_json())
    }

    /// What a record starting now is stamped with: nothing on the preview.
    pub fn stamp(&self) -> Option<RawStamp> {
        let stamp = self.source.stamp().filter(|_| !self.engine1_version)?;
        // The resident image has the amount of the record before. One starting now has its own,
        // which is being made. So has a new edit on a draft: no draft is sharpened, and the one
        // shown may have been made for a version with an amount of its own. (A record that names
        // its RAW settings keeps them: `as_linear_record` stamps only what has none.)
        let new_on_draft = self.source.token.is_none() && self.source.draft_token.is_some() && !is_linear(&self.working);
        Some(if self.held() || new_on_draft { stamp.with_sharpening(Sharpen::AUTOMATIC.amount) } else { stamp })
    }

    /// The stage keeps an older picture until the RAW is made with the record's sharpening.
    pub fn held(&self) -> bool {
        self.resharpen.is_some()
    }

    /// The Sharpening slider for what is edited. `new_engine`: what new edits are made with.
    fn sharpening(&self, new_engine: Option<u32>) -> Sharpening {
        if self.engine1_version {
            return Sharpening::Hidden;
        }
        let amount = match (is_linear(&self.working), self.stamp()) {
            // A new edit on the draft, which is not sharpened: the amount is chosen on the
            // picture. (A version on the RAW shows its own, as while it is prepared.)
            (false, _) if self.on_draft() => return Sharpening::Later,
            (true, _) => sharpening(&self.working),
            (false, Some(stamp)) => stamp.sharpening(),
            (false, None) if self.preparing() && new_engine == Some(3) => return Sharpening::Later,
            (false, None) => None,
        };
        match amount {
            None => Sharpening::Hidden,
            Some(_) if self.source.no_sharpening() => Sharpening::NotForThisPhoto,
            Some(percent) => Sharpening::Amount(percent),
        }
    }

    /// Whether the picture held or shown is the working record's but, at most, for the
    /// sharpening. (At most: a held one's image is gone, so its own amount needs a new one too.)
    fn same_but_for_sharpening(&self) -> bool {
        let Some(stamp) = self.source.stamp().filter(|_| self.source_token().is_some()) else { return false };
        match is_linear(&self.working) {
            true => stamp.fits(&self.working) || stamp.fits_but_for_sharpening(&self.working),
            false => stamp.engine == ENGINE_RAWDEV && !stamp.is_burst(),
        }
    }

    /// The engine a record starting now is made for: 1 for an engine-1 version, else the
    /// source's.
    pub fn engine(&self) -> u32 {
        if self.engine1_version {
            1
        } else {
            self.source.engine
        }
    }

    /// The source badge: what the stage renders from, or why it cannot draw what is shown
    /// (`failure`, the stage's). None before the source is known.
    pub fn badge(&self, failure: Option<&StageFailure>) -> Option<SourceBadge> {
        let source = self.source.source.as_ref()?;
        Some(match failure {
            Some(f) if self.on_draft() => badge_for_undrawn(&f.message),
            _ if self.source.token.is_none() => badge_for(source),
            _ if self.engine1_version => SourceBadge {
                label: "camera preview · this version's engine".into(),
                title: "This version was developed on the camera preview. It keeps rendering exactly as it was saved; the RAW is ready for a new version.".into(),
                tone: BadgeTone::Warn,
            },
            Some(f) => badge_for_undrawn(&f.message),
            None if self.held() => badge_for_sharpening(),
            None => badge_for(source),
        })
    }

    /// The token renders name: none for an engine-1 version (it renders from the preview).
    /// The RAW's picture's, never its draft's.
    pub fn source_token(&self) -> Option<&str> {
        if self.engine1_version {
            None
        } else {
            self.source.token.as_deref()
        }
    }

    /// The stage shows the RAW's draft: the picture is still being prepared, and the draft is
    /// the one of the develop the working record names (or will be stamped with).
    pub fn on_draft(&self) -> bool {
        !self.engine1_version
            && self.source.token.is_none()
            && self.source.draft_token.is_some()
            && self.source.stamp().is_some_and(|s| s.fits(&self.working) || s.fits_but_for_sharpening(&self.working))
    }

    /// The token the stage draws from: the picture's, and until it is there its draft's.
    /// Nothing but the stage may use it: core draws a draft for no other render.
    pub fn stage_token(&self) -> Option<&str> {
        match self.source_token() {
            None if self.on_draft() => self.source.draft_token.as_deref(),
            token => token,
        }
    }

    /// Kelvin white balance: on the RAW with an as-shot light.
    pub fn kelvin(&self, prefer: WbPrefer) -> Option<KelvinContext> {
        let as_shot = self.source.as_shot_wb?;
        self.stage_token()?;
        Some(KelvinContext { as_shot, prefer })
    }

    pub fn preparing(&self) -> bool {
        is_preparing(self.source.source.as_ref())
    }

    /// Whether the working record differs from what the version holds.
    pub fn dirty(&self) -> bool {
        self.working.to_json() != self.committed_json
    }

    /// The version renders from the RAW, which is still being prepared.
    fn awaits_raw(&self) -> bool {
        is_linear(&self.working) && self.stage_token().is_none() && (self.preparing() || self.source.source.is_none())
    }

    /// What the stage renders: until the version's own pixels are there, the camera's picture.
    /// (Asking for the version itself would develop the RAW a second time.)
    fn stage_json(&self) -> String {
        if self.awaits_raw() {
            return VersionEdit::default().to_json();
        }
        stage_json_for(&self.stamped(&self.working), self.perspective_mode)
    }

    fn clip_json(&self) -> String {
        let geometry = VersionEdit {
            crop: self.working.crop.clone(),
            straighten: self.working.straighten.clone(),
            perspective: self.working.perspective.clone(),
            frame: frame_of(&self.working),
            ..VersionEdit::default()
        };
        stage_json_for(&self.stamped(&geometry), self.perspective_mode)
    }

    /// The version being edited, from the shelf's list.
    pub fn version(&self) -> Option<&PhotoVersion> {
        self.version_id.and_then(|id| self.versions.iter().find(|v| v.id == id))
    }

    /// A version operation (or a commit) is on the worker.
    pub fn busy(&self) -> bool {
        self.committing
    }

    /// Changes are taken: no operation that replaces the working record is on the worker,
    /// and — re-opened during its earlier open's commit — the versions have been read.
    pub fn editable(&self) -> bool {
        !self.replacing && self.upgrading.is_none() && !(self.reopened_during_commit && !self.loaded)
    }
}

/// What a commit's worker answers: the version id it created, if it did — known even when
/// the write after it failed, so "Version N" is created at most once — and the write's
/// result.
struct Commit {
    created: Option<i64>,
    result: Result<Committed, String>,
}

/// A commit's write: the version's row (read back when it was just created or is not yet
/// the shell's), the version written, the history after the step, and the saved JSON.
struct Committed {
    version: Option<PhotoVersion>,
    version_id: i64,
    history: VersionHistory,
    saved: String,
}

/// The Develop surface. See the module docs.
pub struct Darkroom {
    app: AppState,
    model: Entity<AppModel>,
    shell: Entity<ShellState>,
    images: Entity<ImageStore>,
    /// The filmstrip's hold on its frames' thumbnails.
    strip_claim: ClaimId,
    /// [`request_strip_thumbs`](Self::request_strip_thumbs)'s last-built wanted list (the
    /// strip's window, nearest-first) and the rows generation + open photo id it was built
    /// for. `sync` calls that function on every shell notify while the same photo stays
    /// open, so this is reused — the image store is still asked every time (cheap by
    /// design, and needed to pick up e.g. an eviction elsewhere) — unless the rows were
    /// actually re-read or the open photo changed (#191 N1).
    strip_wanted: Vec<(i64, Option<CoverLook>)>,
    strip_wanted_for: Option<(u64, i64)>,
    pool: Arc<dyn Submit>,
    luts_dir: LutsDir,
    develop: DevelopCalls,
    pub open: Option<OpenPhoto>,
    /// Photos left (a step, ← Library) while a commit of theirs was on the worker. Each is
    /// kept until that commit answers, so a change made meanwhile is committed after it —
    /// to the version it created or wrote, as React's `chainRef` did — and a failure is
    /// reported (the banner and the status line) instead of dropped with the view.
    leaving: Vec<OpenPhoto>,
    seq: u64,
    /// The `.cube` files in the LUT folder (read when the Darkroom opens).
    pub luts: Vec<String>,
    /// The error banner (an autosave or a LUT import that failed).
    pub error: Option<String>,
    /// `develop.wbSlider`: which white balance a fresh RAW edit shows.
    pub wb_prefer: WbPrefer,
    /// The engine new edits on a RAW are made with (`develop.newEditEngine`), read at each
    /// open (`None`: not yet). Core reads it itself; here it only says whether the resident
    /// image is that one.
    new_edit_engine: Option<u32>,
    /// `editor.renderTiming`: log every frame and keep the summary.
    pub timing_log: bool,
    /// A develop session is held (opened and not closed yet).
    session_held: bool,
    /// The photo the develop session was last asked for, and the one before it: which way the
    /// person is going through the filmstrip, for the drafts made ahead.
    travel: (Option<i64>, Option<i64>),
    /// The composition overlay drawn in the crop box (`editor.crop_overlay`).
    pub overlay: CropOverlay,
    /// The user's presets (`basic-editor.presets`), read with the settings.
    pub user_presets: Vec<DevelopPreset>,
    /// A passing notice ("Saved preset …").
    pub notice: Option<String>,
    notice_timer: Option<Task<()>>,
    /// Per setting key (the user presets, the crop overlay), the writes in the order made.
    setting_writes: HashMap<&'static str, SettingChain>,
    /// "🖥 Loupe print" (`basic-editor.printOnLoupe`, default on): the working print is put
    /// on the pop-out loupe (`ShellState::set_loupe_print`) after each settle.
    pub print_on_loupe: bool,
    /// Clicks of the print toggle: a stored value read across a click, or while a click's
    /// write is still on the worker, is older than the click and does not undo it.
    print_clicks: u64,
    /// Tests: how many times [`request_strip_thumbs`](Self::request_strip_thumbs) actually
    /// rebuilt the strip's wanted list, rather than reusing it (#191 N1).
    #[cfg(test)]
    strip_rebuild_count: u32,
    _subscriptions: [Subscription; 3],
}

impl Darkroom {
    pub fn new(
        model: &Entity<AppModel>,
        shell: Entity<ShellState>,
        images: Entity<ImageStore>,
        pool: Arc<dyn Submit>,
        cx: &mut Context<Self>,
    ) -> Self {
        let app = model.read(cx).state().clone();
        let _subscriptions = [
            cx.observe(&shell, |this, _, cx| this.sync(cx)),
            cx.subscribe(&shell, |this, _, _: &RowsLanded, cx| this.adopt_row_pin(cx)),
            cx.subscribe(model, |this, _, event: &AppModelEvent, cx| {
                if let AppModelEvent::Core(e) = event {
                    this.on_core_event(e, cx);
                }
            }),
        ];
        let strip_claim = images.update(cx, |store, _| store.new_claim());
        Darkroom {
            app,
            model: model.clone(),
            shell,
            images,
            strip_claim,
            strip_wanted: Vec::new(),
            strip_wanted_for: None,
            pool,
            luts_dir: Arc::new(chairphoto_core::app::luts_dir),
            develop: DevelopCalls::default(),
            open: None,
            leaving: Vec::new(),
            seq: 0,
            luts: Vec::new(),
            error: None,
            wb_prefer: WbPrefer::Kelvin,
            new_edit_engine: None,
            timing_log: false,
            session_held: false,
            travel: (None, None),
            overlay: CropOverlay::Thirds,
            user_presets: Vec::new(),
            notice: None,
            notice_timer: None,
            setting_writes: HashMap::new(),
            print_on_loupe: true,
            print_clicks: 0,
            #[cfg(test)]
            strip_rebuild_count: 0,
            _subscriptions,
        }
    }

    /// Tests: render through `pool` (a hand-driven fake) and keep LUTs in `luts_dir`.
    pub fn set_backends(&mut self, pool: Arc<dyn Submit>, luts_dir: LutsDir) {
        self.pool = pool;
        self.luts_dir = luts_dir;
    }

    /// Tests: claim and release the develop session through `calls`.
    #[cfg(test)]
    pub fn set_develop_calls(&mut self, calls: DevelopCalls) {
        self.develop = calls;
    }

    pub fn shell(&self) -> &Entity<ShellState> {
        &self.shell
    }

    pub fn images(&self) -> &Entity<ImageStore> {
        &self.images
    }

    /// Kelvin white balance for the open photo, if it has one.
    pub fn kelvin(&self) -> Option<KelvinContext> {
        self.open.as_ref().and_then(|o| o.kelvin(self.wb_prefer))
    }

    // --- following the shell --------------------------------------------------------------

    /// Open, switch or leave as the shell's surface and active photo say.
    pub fn sync(&mut self, cx: &mut Context<Self>) {
        let shell = self.shell.read(cx);
        if shell.surface != Surface::Develop {
            if self.open.is_some() || self.session_held {
                self.leave(true, cx);
            }
            return;
        }
        let active = shell.library.selection().active.cloned();
        let from = shell.rows_from();
        let version = shell.active_version().cloned();
        match (active, from) {
            (Some(photo), Some(from)) => {
                if self.open.as_ref().is_some_and(|o| o.photo.id == photo.id && o.from == from) {
                    // The rows may have been re-read: a frame's cover look may be new.
                    self.request_strip_thumbs(cx);
                    return;
                }
                self.leave_photo(true, cx);
                self.open_photo(photo, from, version, cx);
            }
            _ => {
                // Nothing to develop (the selection emptied, or the rows are from no catalog
                // yet): back to the Library, as React's Develop needed an active photo.
                self.leave(true, cx);
                self.shell.update(cx, |s, cx| s.show_library(cx));
            }
        }
    }

    fn open_photo(&mut self, photo: Photo, from: CatalogIdentity, version: Option<PhotoVersion>, cx: &mut Context<Self>) {
        self.seq += 1;
        let seq = self.seq;
        let version = version.filter(|v| v.photo_id == photo.id);
        let working = parse_edit(version.as_ref().map(|v| v.edit_json.as_str()));
        let engine1_version = version.is_some() && is_engine1_version(&working);
        let photo_id = photo.id;
        let pin = photo.cover_pin;
        let stage = self.new_stage(photo_id, from, SourceToken::Preview, None, cx);
        let _stage_watch = Self::watch_stage(&stage, cx);
        let committed_json = working.to_json();
        let active = version.as_ref().map(|v| v.id);
        // A commit of this photo's earlier open still on the worker: the pool may run a read
        // made now before it, so the versions are read once it lands (`finish_leaving`).
        let waits = self.leaving.iter().any(|o| o.photo.id == photo_id && o.from == from);
        let open = OpenPhoto {
            seq,
            photo,
            from,
            version_id: active,
            version_unlisted: false,
            versions_len: 0,
            versions: Vec::new(),
            pin,
            adopted_label: None,
            ops: VecDeque::new(),
            perspective_mode: false,
            auto_fragment: None,
            auto_seq: 0,
            clip_shown: String::new(),
            committed: working.clone(),
            committed_json,
            working,
            last_step: None,
            next_label: None,
            loaded: false,
            reopened_during_commit: waits,
            awaiting_left: waits.then_some(active),
            history: None,
            source: SourceState::default(),
            asked_for: None,
            asked_record: None,
            asks: 0,
            asked_ticket: None,
            resharpen: None,
            engine1_version,
            upgrading: None,
            delete_asked: None,
            stage,
            clip_stage: None,
            show_clipping: false,
            masses: Vec::new(),
            masses_seq: 0,
            masses_gen: 0,
            masses_timer: None,
            print_timer: None,
            autosave_timer: None,
            committing: false,
            replacing: false,
            commit_again: false,
            saving: false,
            saved: false,
            _stage_watch,
            standin: None,
            parked: false,
        };
        self.open = Some(open);
        self.error = None;
        self.rendered_changed(cx);
        self.request_strip_thumbs(cx);
        if !waits {
            self.resolve_version(seq, active, false, cx);
        }
        self.open_session(seq, cx);
        self.read_settings(seq, cx);
        self.measure_auto_tone(cx);
        cx.notify();
    }

    fn new_stage(
        &self,
        photo_id: i64,
        catalog: CatalogIdentity,
        source: SourceToken,
        clip: Option<String>,
        cx: &mut Context<Self>,
    ) -> Entity<DarkroomStage> {
        let pool = self.pool.clone();
        let log = self.timing_log;
        cx.new(|cx| {
            let json = clip.clone().unwrap_or_default();
            let mut stage = DarkroomStage::new(pool, photo_id, catalog, source, json, cx);
            stage.set_timing_log(log);
            if clip.is_some() {
                stage.clip_layer()
            } else {
                stage
            }
        })
    }

    /// Follow the open photo's stage: its frames redraw the view, and a taken fast frame's
    /// masses move the tone strip's bars (#271).
    fn watch_stage(stage: &Entity<DarkroomStage>, cx: &mut Context<Self>) -> Vec<Subscription> {
        vec![
            cx.observe(stage, |this, _, cx| {
                this.standin_drew(cx);
                cx.notify()
            }),
            cx.subscribe(stage, |this, _, m: &FrameMasses, cx| this.adopt_frame_masses(m.generation, m.masses, cx)),
        ]
    }

    /// The stand-in ([`OpenPhoto::standin`]) or the stage drew: the stand-in's frame goes to a
    /// stage that has none, and either way the stand-in has done its work.
    fn standin_drew(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.open.as_mut() else { return };
        let Some((standin, _)) = &open.standin else { return };
        let drawn = open.stage.read(cx).frame().is_some();
        if !drawn && standin.read(cx).frame().is_none() && !standin.read(cx).idle() {
            return; // still drawing
        }
        let (standin, _) = open.standin.take().expect("checked");
        if let Some(frame) = (!drawn).then(|| standin.update(cx, |s, _| s.take_frame())).flatten() {
            open.stage.update(cx, |s, _| s.start_from(frame));
        }
        standin.update(cx, |s, cx| s.close(cx));
        cx.notify();
    }

    /// A taken fast frame's masses (#271): the bars follow a drag between settles. Applied only
    /// while the frame is newer than what the bars show, so a late frame never overwrites a
    /// newer fast frame's masses or the settled measurement of its own or a later record.
    pub(super) fn adopt_frame_masses(&mut self, generation: u64, masses: [f32; 8], cx: &mut Context<Self>) {
        let Some(open) = self.open.as_mut() else { return };
        // The stage renders without the crop (and un-warped while the perspective handles are
        // up) but the settled masses are of the full record: with either, a fast frame's
        // masses describe another picture, so the bars wait for the settle.
        let framed = !matches!(open.working.crop, chairphoto_model::editing::Field::Absent | chairphoto_model::editing::Field::Null);
        if framed || open.perspective_mode {
            return;
        }
        if generation > open.masses_gen {
            open.masses_gen = generation;
            open.masses = masses.to_vec();
            cx.notify();
        }
    }

    /// Run `work` on a worker; `done` runs with its answer only while open `seq` is.
    fn run<T: Send + 'static>(
        &self,
        seq: u64,
        work: impl FnOnce(&AppState) -> Result<T, String> + Send + 'static,
        done: impl FnOnce(&mut Self, Result<T, String>, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let state = self.app.clone();
        let rx = Runner::get(cx).run(move || work(&state));
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("the worker stopped".into()));
            this.update(cx, |this, cx| {
                if this.open.as_ref().is_some_and(|o| o.seq == seq) {
                    done(this, result, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// The shell's active version when it is this photo's, else the first, else none until
    /// the first change; and its history. `waited`: read after the earlier open's commits
    /// landed — what the open started from (the shell's copy of the version, read before
    /// they did) may be stale, so the version's record is taken whatever its id.
    fn resolve_version(&mut self, seq: u64, active: Option<i64>, waited: bool, cx: &mut Context<Self>) {
        let from = self.open.as_ref().map(|o| o.from).expect("open");
        let photo_id = self.open.as_ref().map(|o| o.photo.id).expect("open");
        self.run(
            seq,
            move |state| {
                with_catalog_as(state, from, |c| {
                    let versions = c.list_versions(photo_id)?;
                    let v = versions.iter().find(|v| Some(v.id) == active).or(versions.first()).cloned();
                    let history = match &v {
                        Some(v) => Some(c.version_history(v.id)?),
                        None => None,
                    };
                    let face = c.cover_of(photo_id)?.map(|(_, _, json)| json);
                    Ok((versions, v, history, face))
                })
            },
            move |this, result, cx| {
                let Some(open) = this.open.as_mut() else { return };
                match result {
                    Ok((versions, v, history, face)) => {
                        let before = (open.stage_token().map(str::to_string), open.stage_json());
                        open.versions_len = versions.len();
                        open.versions = versions;
                        // Not the shell's version (or the shell's copy may predate the
                        // earlier open's commits): adopt what this one holds.
                        if waited || v.as_ref().is_some_and(|v| Some(v.id) != open.version_id) {
                            let record = parse_edit(v.as_ref().map(|v| v.edit_json.as_str()));
                            open.committed_json = record.to_json();
                            open.committed = record.clone();
                            open.working = record;
                            open.last_step = None;
                            if let Some(v) = v.clone() {
                                this.shell.update(cx, |s, cx| s.set_active_version(Some(v), cx));
                            }
                        }
                        let open = this.open.as_mut().expect("open");
                        open.engine1_version = v.as_ref().is_some_and(|v| is_engine1_version(&parse_edit(Some(&v.edit_json))));
                        open.version_id = v.map(|v| v.id);
                        open.history = history;
                        open.loaded = true;
                        if open.asked_for.is_none() {
                            // Now it is known what was asked for: surely, where that is a new
                            // edit's; else as far as the image agrees (`follow_engine`).
                            let of_face = raw_engine(&parse_edit(face.as_deref()));
                            open.asked_for = (of_face == Default::default()).then_some(of_face);
                            open.asked_record = face;
                        }
                        let waiting = !open.ops.is_empty();
                        this.follow_engine(false, cx);
                        this.restage(before, cx);
                        if waiting {
                            // Operations asked for while the version resolved: what is pending
                            // is saved first, then they run in order (`idle`).
                            this.commit(seq, cx);
                            if !this.open.as_ref().is_some_and(|o| o.committing) {
                                this.idle(seq, false, cx);
                            }
                        } else {
                            this.schedule_autosave(cx);
                        }
                    }
                    Err(e) => {
                        // Versions unreadable (or the catalog changed): autosave stays off, so
                        // nothing is written over a version this view never resolved, and
                        // what was asked for meanwhile does not run.
                        let dropped = this.open.as_mut().map(|o| std::mem::take(&mut o.ops).len()).unwrap_or(0);
                        let also = if dropped > 0 { " — what was asked for meanwhile was not done" } else { "" };
                        this.error = Some(format!("Could not read the versions: {e}{also}"));
                    }
                }
                cx.notify();
            },
            cx,
        );
    }

    /// Claim the develop session for the photo (its RAW starts preparing) with its
    /// neighbours to preload, N+1 first, and the photos further along the filmstrip whose
    /// first pictures are made ready (`filmstrip::around`).
    fn open_session(&mut self, seq: u64, cx: &mut Context<Self>) {
        let ids = self.shell.read(cx).library.photo_ids();
        let Some(open) = self.open.as_mut() else { return };
        let (from, photo_id) = (open.from, open.photo.id);
        if self.travel.0 != Some(photo_id) {
            self.travel = (Some(photo_id), self.travel.0);
        }
        let came_from = self.travel.1.and_then(|before| ids.iter().position(|&id| id == before));
        let around = ids.iter().position(|&id| id == photo_id).map(|at| around(&ids, at, came_from)).unwrap_or_default();
        self.session_held = true;
        let shown = match open.shown_record() {
            Some(record) => Shown::Version(record),
            // The Original starts new versions: what new edits are made with.
            None if open.loaded => Shown::Original,
            None => Shown::Unread,
        };
        open.asked_for = (shown != Shown::Unread).then(|| open.raw_engine());
        open.asked_record = shown.record().map(str::to_string);
        open.asks += 1;
        let ask = open.asks;
        self.session_call(SessionCall::Open { seq, ask, from, photo_id, shown, around }, cx);
    }

    /// The working record was replaced (a version switch, a history step, the versions read):
    /// if the resident image is not the one it renders from — it belongs to the other RAW
    /// engine — prepare its own. Until that is there the stage has no RAW, as when the photo
    /// opened; never one engine's picture under the other's record. Asked once per record's
    /// engine: a record this build cannot draw is not asked for again and again.
    ///
    /// `keep`: the same version, so where only the sharpening differs the stage keeps its
    /// picture meanwhile ([`Resharpen`]).
    fn follow_engine(&mut self, keep: bool, cx: &mut Context<Self>) {
        let Some(open) = self.open.as_mut() else { return };
        if open.shown_record().is_none() && !open.loaded {
            return; // nobody knows yet what is shown; reading the versions asks again
        }
        let released = open.resharpen.as_ref().is_some_and(|r| r.asked);
        if !keep && open.resharpen.take().is_some() && released {
            // Another version: its picture is not the one held.
            open.source = SourceState { source: Some(DevelopSource::Preview { preparing: true }), ..SourceState::default() };
        }
        let released = released && keep;
        if open.asked_for.as_ref() == Some(&open.raw_engine()) {
            match open.resharpen.as_mut() {
                // Back to the amount that is on its way.
                Some(r) if r.asked => r.timer = None,
                _ => open.resharpen = None,
            }
            return;
        }
        let fits = !released && match (open.source.stamp(), &open.source.source) {
            (Some(stamp), _) if is_linear(&open.working) => stamp.fits(&open.working),
            // A record that will start on the RAW starts on the engine chosen for new edits —
            // engine 2, where that one was tried and could not take the file — and on this photo
            // alone, not on the burst the version left was merged from.
            (Some(stamp), _) if stamp.is_burst() => false,
            (Some(_), Some(DevelopSource::Raw { engine_note: Some(_), .. })) => true,
            // Nor on another version's sharpening.
            (Some(stamp), _) => {
                // Nor on an older revision of the engine, which only its versions are drawn by.
                self.new_edit_engine.is_none_or(|n| stamp.engine == f64::from(n))
                    && (stamp.engine != ENGINE_RAWDEV || newest_revision().is_none_or(|rev| stamps_newest(&stamp, rev)))
                    && stamp.sharpening().is_none_or(|p| p == Sharpen::AUTOMATIC.amount)
            }
            // The other record's image could not be made; this one's may.
            (None, Some(DevelopSource::Unsupported { .. } | DevelopSource::Failed { .. })) => {
                open.asked_for.is_none() && raw_engine(&parse_edit(open.asked_record.as_deref())) == open.raw_engine()
            }
            // Another picture is being prepared, which on engine 3 can take minutes: it is not
            // waited for. (A photo opens before its versions are read, so this is common.)
            // Until the engine chosen is known nobody can say; reading it asks again.
            (None, source) if source.is_none() || is_preparing(source.as_ref()) => self
                .new_edit_engine
                .is_none_or(|engine| opens_alike(open.asked_record.as_deref(), open.shown_record().as_deref(), engine)),
            // Not a RAW: the answer comes back here (`on_source`).
            (None, _) => true,
        };
        if fits {
            open.resharpen = None;
            if !is_preparing(open.source.source.as_ref()) && open.source.source.is_some() {
                open.asked_for.get_or_insert_with(|| raw_engine(&open.working));
            }
            return;
        }
        if keep && open.same_but_for_sharpening() {
            let seq = open.seq;
            let quiet = cx.background_executor().timer(RESHARPEN_QUIET);
            let timer = cx.spawn(async move |this, cx| {
                quiet.await;
                this.update(cx, |this, cx| this.resharpen_now(seq, cx)).ok();
            });
            let first = open.resharpen.replace(Resharpen { timer: Some(timer), asked: released }).is_none();
            if first {
                open.stage.update(cx, |s, cx| s.hold(cx));
                if let Some(clip) = &open.clip_stage {
                    clip.update(cx, |s, cx| s.hold(cx));
                    open.clip_shown.clear();
                }
                open.masses_timer = None;
                open.print_timer = None;
            }
            return;
        }
        open.resharpen = None;
        if open.on_draft() && !open.parked {
            // The draft serves this record too, and comes back under the next open's token.
            open.parked = true;
            open.stage.update(cx, |s, cx| s.hold(cx));
            open.masses_timer = None;
            open.print_timer = None;
        }
        open.source = SourceState { source: Some(DevelopSource::Preview { preparing: true }), ..SourceState::default() };
        let seq = open.seq;
        self.open_session(seq, cx);
    }

    /// The amount of sharpening has been still: have the RAW made with it.
    fn resharpen_now(&mut self, seq: u64, cx: &mut Context<Self>) {
        let Some(r) = self.open.as_mut().filter(|o| o.seq == seq).and_then(|o| o.resharpen.as_mut()) else { return };
        r.timer = None;
        r.asked = true;
        self.open_session(seq, cx);
    }

    /// Send `call` to the worker now, with a ticket minted now. The Runner's pool may run a
    /// newer call first, and core's open trips whatever claim came before it while its close
    /// trips whatever claim is installed; core lets a call take effect only if no call made
    /// after it already has (`editing::DevelopOrder`). So a close (← Library) or an earlier
    /// open (→ →) that runs late never aborts a newer open's decode (#203), and nothing waits
    /// for an open that stalls on a share before the next one runs (#225).
    fn session_call(&mut self, call: SessionCall, cx: &mut Context<Self>) {
        let ticket = editing::develop_ticket(&self.app);
        let state = self.app.clone();
        let develop = self.develop.clone();
        match call {
            SessionCall::Open { seq, ask, from, photo_id, shown, around } => {
                if let Some(open) = self.open.as_mut() {
                    open.asked_ticket = Some(ticket);
                }
                let rx = Runner::get(cx).run(move || (develop.open)(&state, ticket, from, photo_id, &shown, &around));
                cx.spawn(async move |this, cx| {
                    let result = rx.await.unwrap_or_else(|_| Err("the worker stopped".into()));
                    this.update(cx, |this, cx| {
                        if this.open.as_ref().is_some_and(|o| o.seq == seq && o.asks == ask) {
                            match result {
                                Ok(source) => this.on_source(&source, None, cx),
                                Err(e) => {
                                    eprintln!("darkroom: develop open photo {photo_id}: {e}");
                                    // Not a picture that is held for good, nor a draft's frame the
                                    // stage is parked on: say why there is no other.
                                    if this.open.as_ref().is_some_and(|o| o.held() || o.parked) {
                                        this.on_source(&DevelopSource::Failed { reason: e }, None, cx);
                                    }
                                }
                            }
                        }
                    })
                    .ok();
                })
                .detach();
            }
            SessionCall::Close => {
                let rx = Runner::get(cx).run(move || (develop.close)(&state, ticket));
                cx.spawn(async move |_, _| {
                    if let Ok(Err(e)) = rx.await {
                        eprintln!("darkroom: develop close: {e}");
                    }
                })
                .detach();
            }
        }
    }

    /// `develop.wbSlider`, `develop.newEditEngine`, `editor.renderTiming`, the crop overlay, the user presets, the
    /// loupe print, and the LUT folder.
    fn read_settings(&mut self, seq: u64, cx: &mut Context<Self>) {
        let Some(from) = self.open.as_ref().map(|o| o.from) else { return };
        // Preferences may have changed it since the last photo.
        self.new_edit_engine = None;
        let luts_dir = self.luts_dir.clone();
        let print_clicks = self.print_clicks;
        self.run(
            seq,
            move |state| {
                let (wb, timing, overlay, presets, print, engine) = with_catalog_as(state, from, |c| {
                    Ok((
                        c.get_setting(WB_SLIDER_KEY)?,
                        c.get_setting(RENDER_TIMING_KEY)?,
                        c.get_setting(OVERLAY_KEY)?,
                        c.get_setting(USER_PRESETS_KEY)?,
                        c.get_setting(PRINT_ON_LOUPE_KEY)?,
                        c.get_setting(NEW_EDIT_ENGINE_KEY)?,
                    ))
                })?;
                let luts = luts_dir().and_then(|d| editing::list_luts_in(&d)).unwrap_or_default();
                Ok((wb, timing, overlay, presets, print, engine, luts))
            },
            move |this, result, cx| {
                if let Ok((wb, timing, overlay, presets, print, engine, luts)) = result {
                    let engine = Some(new_edit_engine(engine.as_deref()));
                    if std::mem::replace(&mut this.new_edit_engine, engine) != engine {
                        let keep = this.open.as_ref().is_some_and(|o| o.held());
                        this.follow_engine(keep, cx);
                    }
                    let writing = this.setting_writes.get(PRINT_ON_LOUPE_KEY).is_some_and(|w| w.running);
                    if this.print_clicks == print_clicks && !writing {
                        // Default on (React: `v !== "0"`).
                        this.print_on_loupe_read(print.as_deref() != Some("0"), cx);
                    }
                    this.wb_prefer = WbPrefer::from_setting(wb.as_deref());
                    this.timing_log = timing.as_deref() == Some("1");
                    // The same switch times Develop → Library (DarkroomView.tsx's
                    // `setShellTimingEnabled`).
                    crate::shell::timing::ShellTimer::set_enabled(this.timing_log, cx);
                    if let Some(o) = overlay.as_deref().and_then(CropOverlay::from_key) {
                        this.overlay = o;
                    }
                    this.user_presets = parse_user_presets(presets.as_deref());
                    this.luts = luts;
                    if let Some(open) = &this.open {
                        let on = this.timing_log;
                        open.stage.update(cx, |s, _| s.set_timing_log(on));
                    }
                    cx.notify();
                }
            },
            cx,
        );
    }

    fn on_core_event(&mut self, event: &CoreEvent, cx: &mut Context<Self>) {
        match event {
            // The photo on the stage belongs to a catalog that is no longer open: close
            // without saving (the write would be refused anyway) and go back to the Library.
            // Not redundant with the shell's own move to the Library: following that (`sync`
            // → `leave(true)`) would attempt an autosave the new catalog refuses, and re-read
            // the rows before the model has read the new catalog.
            CoreEvent::CatalogSwitched(_) => {
                if self.open.is_some() || self.session_held {
                    self.leave(false, cx);
                    self.error = None;
                    if self.shell.read(cx).surface == Surface::Develop {
                        self.shell.update(cx, |s, cx| s.show_library(cx));
                    }
                }
            }
            #[cfg(feature = "raw")]
            CoreEvent::DevelopSource(e) => {
                // An earlier open's image, sent before a newer one released it.
                let asked = self.open.as_ref().and_then(|o| o.asked_ticket);
                if e.ticket.zip(asked).is_some_and(|(of, last)| of < last) {
                    return;
                }
                let source = e.source.clone();
                self.on_source(&source, Some(e.photo_id), cx);
            }
            _ => {}
        }
    }

    /// An open's own answer, as the worker's result hands it over.
    #[cfg(all(test, feature = "raw"))]
    pub(super) fn on_source_for_test(&mut self, source: &DevelopSource, cx: &mut Context<Self>) {
        self.on_source(source, None, cx);
    }

    /// A source state for the open photo (the open's answer, or `develop:source`). A new
    /// RAW token moves the stage to the working image: a new stage, so no frame of the
    /// preview path can land after the switch.
    ///
    /// A draft never takes the picture's place: one that arrives when the picture is there is
    /// dropped. Nor does an open's own answer "preparing" take a draft's, when the worker's
    /// event with the draft overtook it.
    fn on_source(&mut self, source: &DevelopSource, event_photo: Option<i64>, cx: &mut Context<Self>) {
        let Some(open) = self.open.as_mut().filter(|o| event_photo.is_none_or(|id| id == o.photo.id)) else { return };
        let late_draft = matches!(source, DevelopSource::Raw { draft: true, .. }) && open.source.token.is_some();
        let overtaken = event_photo.is_none() && matches!(source, DevelopSource::Preview { preparing: true }) && open.source.draft_token.is_some();
        if late_draft || overtaken {
            return;
        }
        let before = (open.stage_token().map(str::to_string), open.stage_json());
        let (was_preparing, was_on_draft) = (open.preparing(), open.on_draft());
        if open.held() && is_preparing(Some(source)) {
            return; // the picture held stays
        }
        open.source = reduce_source(std::mem::take(&mut open.source), source, event_photo, open.photo.id);
        // Parked until core says what there is: the draft again, the picture, or neither.
        open.parked &= matches!(open.source.source, Some(DevelopSource::Preview { preparing: true }));
        if let Some(r) = open.resharpen.as_mut() {
            r.asked = false;
            if open.source.token.is_none() {
                open.resharpen = None;
            } else if r.timer.is_some() {
                return; // moved on meanwhile, and about to ask for the next amount
            }
        }
        // The version may have changed while this was prepared. On the draft only its amount
        // of sharpening can have: the stage then keeps the draft's frame until the picture is
        // made with it, as it keeps a picture.
        let keep = open.held() || was_on_draft;
        self.follow_engine(keep, cx);
        self.restage(before, cx);
        if was_preparing && !self.open.as_ref().is_some_and(|o| o.preparing()) {
            // The RAW is decided: a change made while it prepared can be saved now.
            self.schedule_autosave(cx);
        }
        self.finish_upgrade(cx);
        cx.notify();
    }

    /// After the source or the engine may have changed (`before`: the token and stage record
    /// then): a new token moves the stage to the other pixels — a new stage, so no frame of the
    /// old source can land after the switch; a changed record re-renders.
    ///
    /// A held stage stays as it is.
    fn restage(&mut self, before: (Option<String>, String), cx: &mut Context<Self>) {
        let Some(open) = self.open.as_ref().filter(|o| !o.held() && !o.parked) else { return };
        let after = open.stage_token().map(str::to_string);
        // Held, the stage may have missed a token.
        let held = open.stage.read(cx).held();
        let token = after.as_deref().and_then(SourceToken::parse).unwrap_or(SourceToken::Preview);
        if before.0 != after || held && *open.stage.read(cx).source() != token {
            let (photo_id, from) = (open.photo.id, open.from);
            let from_raw = token != SourceToken::Preview;
            // The picture takes its draft's place, or the draft the camera's preview's: the
            // same photo under the same record.
            let lands = token.is_draft() || open.stage.read(cx).source().is_draft() && matches!(token, SourceToken::Working { .. });
            // The picture's stage after a draft's that has not drawn yet: that one goes on
            // drawing, and hands its frame over (`standin_drew`).
            let wait = token != SourceToken::Preview && open.stage.read(cx).source().is_draft() && open.stage.read(cx).frame().is_none();
            let stage = self.new_stage(photo_id, from, token, None, cx);
            let open = self.open.as_mut().expect("open");
            if let Some(frame) = (held && from_raw || lands).then(|| open.stage.update(cx, |s, _| s.take_frame())).flatten() {
                // The same picture, sharpened otherwise, or the same photo's next stand-in or
                // its picture: no blank stage in between.
                stage.update(cx, |s, _| s.start_from(frame));
            } else if let Some((earlier, _)) = open.standin.as_ref().filter(|_| lands) {
                // An earlier draft's frame, still on its way, will do as well.
                let frame = earlier.update(cx, |s, _| s.take_frame());
                if let Some(frame) = frame {
                    stage.update(cx, |s, _| s.start_from(frame));
                }
            }
            let old = std::mem::replace(&mut open.stage, stage.clone());
            open._stage_watch = Self::watch_stage(&stage, cx);
            // The new stage counts its generations from zero.
            open.masses_gen = 0;
            if let Some((earlier, _)) = open.standin.take() {
                earlier.update(cx, |s, cx| s.close(cx));
            }
            if wait {
                let watch = cx.observe(&old, |this, _, cx| this.standin_drew(cx));
                self.open.as_mut().expect("open").standin = Some((old, watch));
            } else {
                old.update(cx, |s, cx| s.close(cx));
            }
            let open = self.open.as_mut().expect("open");
            if let Some(clip) = open.clip_stage.take() {
                clip.update(cx, |s, cx| s.close(cx));
            }
            if std::mem::take(&mut open.show_clipping) {
                self.set_clipping(true, cx);
            }
            self.rendered_changed(cx);
            // The auto-tone fragment is measured on what the stage shows.
            self.measure_auto_tone(cx);
        } else if held || before.1 != open.stage_json() {
            if open.show_clipping && open.clip_stage.is_none() {
                self.set_clipping(true, cx); // asked for while held
            }
            self.rendered_changed(cx);
        } else {
            // The stage's record leaves the crop out: the print's full record may still differ.
            self.schedule_print(cx);
        }
    }

    // --- changes ----------------------------------------------------------------------------

    /// A control produced the next record. `label` names the change for history when the
    /// caller knows it better than a diff ("Reset"; #112's "Preset: X", "Proof: Y").
    ///
    /// Refused while an operation that replaces the record (a history step, a version switch,
    /// the new-engine fork) is on the worker ([`OpenPhoto::editable`]): the change would be
    /// made on a record about to be replaced, and saving it on top of a history step would
    /// cut the redo branch the step left. React let the change happen and then dropped it
    /// (`setWorking(record)`); here the controls show the refusal instead (the rail is
    /// dimmed, a slider snaps back) and nothing is silently lost.
    pub fn apply(&mut self, next: VersionEdit, label: Option<&str>, cx: &mut Context<Self>) {
        let Some(open) = self.open.as_mut() else { return };
        if !open.editable() {
            // A re-render puts the refused change's slider thumb back on the record.
            cx.notify();
            return;
        }
        if next == open.working {
            return;
        }
        let before = (open.stage_token().map(str::to_string), open.stage_json());
        let sharpened = sharpening(&next).is_some() && next.raw != open.working.raw;
        open.working = next;
        if let Some(l) = label {
            open.next_label = Some(l.to_string());
        }
        // While the first image is made, the change waits for it (`on_source`).
        if sharpened && open.source.source.is_some() && !open.preparing() {
            self.follow_engine(true, cx);
        }
        let open = self.open.as_ref().expect("open");
        if before.0.as_deref() != open.stage_token() || !open.held() && open.stage.read(cx).held() {
            self.restage(before, cx);
        } else {
            self.rendered_changed(cx);
        }
        self.schedule_autosave(cx);
        cx.notify();
    }

    /// The Sharpening slider for the open photo.
    pub fn sharpening(&self) -> Sharpening {
        self.open.as_ref().map_or(Sharpening::Hidden, |o| o.sharpening(self.new_edit_engine))
    }

    /// Sharpen the photo's RAW to `percent` of the automatic amount, 0 for not at all. An edit
    /// not on an engine yet gets its stamp now, since the amount is part of it.
    pub fn set_sharpening(&mut self, percent: u8, cx: &mut Context<Self>) {
        let (Some(open), Sharpening::Amount(now)) = (self.open.as_ref(), self.sharpening()) else {
            cx.notify(); // the thumb goes back
            return;
        };
        if percent != now {
            let next = with_sharpening(&open.stamped(&open.working), percent);
            self.apply(next, None, cx);
        }
    }

    /// "Reset": back to as shot — every adjustment cleared, framing included. The sharpening is
    /// one: it goes back to the automatic amount, which every new edit starts with. The version
    /// stays on engine 3 while the picture there is its own, whatever new edits are made with;
    /// one this build cannot draw becomes a new edit.
    /// A merged burst stays merged: the frames are what the version is, not an adjustment.
    pub fn reset(&mut self, cx: &mut Context<Self>) {
        const AUTOMATIC: u8 = Sharpen::AUTOMATIC.amount;
        let blank = match self.open.as_ref() {
            Some(o) if is_burst(&o.working) => VersionEdit {
                engine: o.working.engine.clone(),
                raw: with_sharpening(&o.working, AUTOMATIC).raw,
                display: o.working.display.clone(),
                camera_look: o.working.camera_look.clone(),
                camera_ev: o.working.camera_ev.clone(),
                ..VersionEdit::default()
            },
            Some(o) if sharpening(&o.working).is_some() && o.same_but_for_sharpening() => {
                let new = VersionEdit::default();
                o.stamp().map_or(new.clone(), |s| as_linear_record(&new, &s.with_sharpening(AUTOMATIC)))
            }
            _ => VersionEdit::default(),
        };
        self.apply(blank, Some("Reset"), cx);
    }

    /// The record the stage shows changed: a fast frame now (throttled), the full one after
    /// the settle, then the zone masses for the full record.
    fn rendered_changed(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.open.as_mut().filter(|o| !o.held() && !o.parked) else { return };
        let json = open.stage_json();
        open.stage.update(cx, |s, cx| s.edit_changed(json, cx));
        // The clipping layer follows the geometry (straighten, perspective) and the handles.
        let clip = open.clip_json();
        if let Some(stage) = open.clip_stage.clone().filter(|_| clip != open.clip_shown) {
            open.clip_shown = clip.clone();
            stage.update(cx, |s, cx| s.edit_changed(clip, cx));
        }
        open.masses_seq += 1;
        let masses_seq = open.masses_seq;
        let timer = cx.background_executor().timer(SETTLE);
        open.masses_timer = Some(cx.spawn(async move |this, cx| {
            timer.await;
            this.update(cx, |this, cx| this.measure_masses(masses_seq, cx)).ok();
        }));
        self.schedule_print(cx);
    }

    fn measure_masses(&mut self, masses_seq: u64, cx: &mut Context<Self>) {
        // Not on the draft either: the settled measurement is the picture's. The bars keep
        // following the frames meanwhile.
        let Some(open) = self.open.as_ref().filter(|o| !o.held() && !o.on_draft()) else { return };
        let (seq, from, photo_id) = (open.seq, open.from, open.photo.id);
        let record_gen = open.stage.read(cx).generation();
        let full = open.stamped(&open.working).to_json();
        let token = open.source_token().map(str::to_string);
        self.run(
            seq,
            move |state| editing::zone_masses(state, Some(from), photo_id, &full, token.as_deref()),
            move |this, result, cx| {
                // Cosmetic: a failure leaves the last fill.
                if let Ok(m) = result {
                    this.adopt_settled_masses(masses_seq, record_gen, m, cx);
                }
            },
            cx,
        );
    }

    /// The full record's masses (the settle's measurement, authoritative): applied only if no
    /// change was made since it started (`masses_seq`), whatever the bars show now.
    pub(super) fn adopt_settled_masses(&mut self, masses_seq: u64, record_gen: u64, masses: [f32; 8], cx: &mut Context<Self>) {
        let Some(open) = self.open.as_mut() else { return };
        if open.masses_seq == masses_seq {
            open.masses_gen = open.masses_gen.max(record_gen);
            open.masses = masses.to_vec();
            cx.notify();
        }
    }

    /// The ◩ Clipping toggle: a second stage renders the sensor-clipping overlay for the
    /// geometry (tone does not move it, so slider drags do not refetch it).
    pub fn set_clipping(&mut self, on: bool, cx: &mut Context<Self>) {
        let Some(open) = self.open.as_mut() else { return };
        if open.held() {
            // There is no image to ask of: the layer comes with the next one (`restage`).
            open.show_clipping = on;
            if let Some(clip) = open.clip_stage.take_if(|_| !on) {
                clip.update(cx, |s, cx| s.close(cx));
            }
            cx.notify();
            return;
        }
        let token = open.source_token().and_then(SourceToken::parse);
        let (photo_id, from) = (open.photo.id, open.from);
        let json = open.clip_json();
        let clip_stage = match (on, token) {
            (true, Some(token)) => {
                let stage = self.new_stage(photo_id, from, token, Some(json), cx);
                stage.update(cx, |s, cx| {
                    s.request(FrameTier::Full, cx);
                });
                Some(stage)
            }
            _ => None,
        };
        let open = self.open.as_mut().expect("open");
        open.clip_shown = open.clip_json();
        if let Some(old) = std::mem::replace(&mut open.clip_stage, clip_stage) {
            old.update(cx, |s, cx| s.close(cx));
        }
        open.show_clipping = on && open.clip_stage.is_some();
        cx.notify();
    }

    // --- autosave -----------------------------------------------------------------------------

    fn schedule_autosave(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.open.as_mut() else { return };
        if !open.loaded || open.preparing() || !open.dirty() {
            open.autosave_timer = None;
            return;
        }
        let seq = open.seq;
        let timer = cx.background_executor().timer(AUTOSAVE_QUIET);
        open.autosave_timer = Some(cx.spawn(async move |this, cx| {
            timer.await;
            this.update(cx, |this, cx| {
                if this.open.as_ref().is_some_and(|o| o.seq == seq) {
                    this.flush(cx);
                }
            })
            .ok();
        }));
    }

    /// Save the working record now, if it differs from what the version holds (Ctrl+S, a
    /// step, a switch, leaving). One commit at a time: a flush while one runs follows it.
    pub fn flush(&mut self, cx: &mut Context<Self>) {
        if let Some(seq) = self.open.as_ref().map(|o| o.seq) {
            self.commit(seq, cx);
        }
    }

    /// The open photo, or one being left whose commit is still on the worker, by its `seq`.
    fn photo_mut(&mut self, seq: u64) -> Option<&mut OpenPhoto> {
        match self.open.as_mut() {
            Some(o) if o.seq == seq => Some(o),
            _ => self.leaving.iter_mut().find(|o| o.seq == seq),
        }
    }

    /// Rows landed: the open photo's pin is taken from its row, read from the open photo's
    /// catalog after whatever changed it — a pinned version deleted from the Inspector lifts
    /// the pin (review of #252, N3), and the bar's ★ must say so. Only once a whole page has
    /// landed and none is in flight: a pin the Darkroom set is followed by its own row read,
    /// and until that lands the rows still carry the pin before it (a face read for another
    /// photo also says rows landed).
    fn adopt_row_pin(&mut self, cx: &mut Context<Self>) {
        let shell = self.shell.read(cx);
        let Some(open) = self.open.as_mut() else { return };
        if shell.rows_from() != Some(open.from) || shell.rows_in_flight() {
            return;
        }
        let Some(pin) = shell.library.photos().iter().find(|p| p.id == open.photo.id).map(|p| p.cover_pin) else { return };
        if open.pin != pin {
            open.pin = pin;
            cx.notify();
        }
    }

    /// [`flush`](Self::flush) for photo `seq`: the open one, or one being left.
    fn commit(&mut self, seq: u64, cx: &mut Context<Self>) {
        let Some(open) = self.photo_mut(seq) else { return };
        open.autosave_timer = None;
        if !open.loaded || !open.dirty() {
            return;
        }
        if open.committing {
            open.commit_again = true;
            return;
        }
        let record = open.working.clone();
        let change = describe_change(&open.committed, &record, open.next_label.take().as_deref());
        let before = (std::mem::replace(&mut open.committed_json, record.to_json()), std::mem::replace(&mut open.committed, record.clone()));
        let now = now_ms();
        let at_tip = open.history.as_ref().is_some_and(|h| h.head.is_some() && h.head == h.steps.last().map(|s| s.seq));
        let amend = open.version_id.is_some() && should_amend(open.last_step.as_ref(), &change, now, at_tip);
        let saved = open.stamped(&record).to_json();
        let (seq, from, photo_id, vid) = (open.seq, open.from, open.photo.id, open.version_id);
        let name = format!("Version {}", open.versions_len + 1);
        let read_row = vid.is_none() || open.version_unlisted;
        let saved_on_engine1_while_preparing = open.preparing() && open.engine() == 1;
        open.committing = true;
        open.saving = true;
        let label = change.label.clone();
        let state = self.app.clone();
        let rx = Runner::get(cx).run(move || -> Commit {
            let (version_id, created) = match vid {
                Some(v) => (v, None),
                None => match with_catalog_as(&state, from, |c| c.create_version(photo_id, &name)) {
                    Ok(v) => (v, Some(v)),
                    Err(e) => return Commit { created: None, result: Err(e) },
                },
            };
            let result = (|| {
                let history = editing::write_version_then_refresh_monochrome(&state, Some(from), version_id, |c| {
                    c.commit_version_edit(version_id, &saved, &label, amend)
                })?;
                let version = if read_row {
                    with_catalog_as(&state, from, |c| c.list_versions(photo_id))?.into_iter().find(|v| v.id == version_id)
                } else {
                    None
                };
                Ok(Committed { version, version_id, history, saved })
            })();
            Commit { created, result }
        });
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Commit { created: None, result: Err("the worker stopped".into()) });
            this.update(cx, |this, cx| this.committed(seq, change, before, saved_on_engine1_while_preparing, result, now, cx)).ok();
        })
        .detach();
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn committed(
        &mut self,
        seq: u64,
        change: chairphoto_model::darkroom::history::Change,
        before: (String, VersionEdit),
        engine1_while_preparing: bool,
        commit: Commit,
        now: i64,
        cx: &mut Context<Self>,
    ) {
        // The write has happened (or failed) whatever is open now; only the open photo's own
        // commit updates the view. A photo being left takes its answer too: a change made
        // while this commit ran is committed after it, and a failure is reported.
        let is_open = self.open.as_ref().is_some_and(|o| o.seq == seq);
        let Some(open) = self.photo_mut(seq) else { return };
        open.committing = false;
        open.saving = false;
        if let Some(created) = commit.created {
            // Recorded whatever the write did: a failed first write is retried into this
            // version (React set `versionIdRef` right after `createVersion`).
            open.version_id = Some(created);
            open.versions_len += 1;
            open.version_unlisted = true;
        }
        let mut failed = false;
        match commit.result {
            Ok(c) => {
                if engine1_while_preparing && is_engine1_version(&parse_edit(Some(&c.saved))) {
                    open.engine1_version = true;
                }
                open.version_id = Some(c.version_id);
                open.history = Some(c.history);
                open.saved = true;
                open.last_step = Some(LastStep { key: change.key, at: now });
                let photo_id = open.photo.id;
                if let Some(v) = &c.version {
                    if !open.versions.iter().any(|x| x.id == v.id) {
                        open.versions.push(v.clone());
                    }
                }
                if let Some(v) = open.versions.iter_mut().find(|v| v.id == c.version_id) {
                    v.edit_json = c.saved.clone();
                }
                let active = match c.version {
                    Some(v) => {
                        open.version_unlisted = false;
                        // The shell's active version is the open photo's only.
                        is_open.then(|| PhotoVersion { edit_json: c.saved.clone(), ..v })
                    }
                    None => {
                        let active = self.shell.read(cx).active_version().cloned();
                        active.filter(|v| v.id == c.version_id && v.photo_id == photo_id).map(|v| PhotoVersion { edit_json: c.saved.clone(), ..v })
                    }
                };
                if let Some(v) = active {
                    self.shell.update(cx, |s, cx| s.set_active_version(Some(v), cx));
                }
            }
            Err(e) => {
                open.committed_json = before.0;
                open.committed = before.1;
                failed = true;
                if is_open {
                    self.error = Some(format!("Autosave failed: {e}"));
                } else {
                    // The view has moved on: say which photo, on the banner and the status
                    // line (the Library shows no banner).
                    let line = format!("Autosave failed for {}: {e}", file_name(&open.photo));
                    self.error = Some(line.clone());
                    self.model.update(cx, |m, cx| m.set_status(line, cx));
                }
            }
        }
        self.idle(seq, failed, cx);
        // A refused or failed save is not retried on a timer (a switched-away catalog would
        // refuse it forever): the next change, Ctrl+S or leaving tries again.
        cx.notify();
    }

    /// Photo `seq`'s commit or version operation answered (`failed`: a commit that did not
    /// save). What waited for it runs now, in order: a change made meanwhile is committed
    /// (it is the user's, so it is tried); then the queued version operations — dropped
    /// instead when the save before them failed; then, idle, the autosave is rescheduled. A
    /// photo being left is dropped once nothing more is on the worker for it.
    fn idle(&mut self, seq: u64, failed: bool, cx: &mut Context<Self>) {
        let is_open = self.open.as_ref().is_some_and(|o| o.seq == seq);
        let again = self.photo_mut(seq).map(|o| std::mem::take(&mut o.commit_again)).unwrap_or(false);
        if again {
            self.commit(seq, cx);
            if self.photo_mut(seq).is_some_and(|o| o.committing) {
                return;
            }
        }
        if !is_open {
            self.finish_leaving(seq, cx);
            return;
        }
        if failed {
            if let Some(o) = self.open.as_mut() {
                o.ops.clear();
            }
            return;
        }
        while let Some(op) = self.open.as_mut().filter(|o| o.seq == seq).and_then(|o| o.ops.pop_front()) {
            op(self, seq, cx);
            if self.photo_mut(seq).is_some_and(|o| o.committing) {
                return;
            }
        }
        if self.open.as_ref().is_some_and(|o| o.seq == seq) {
            self.schedule_autosave(cx);
        }
    }

    // --- leaving ------------------------------------------------------------------------------

    /// Leave the open photo: save what is pending (unless `save` is false: the catalog it
    /// belongs to is gone), close its stages.
    fn leave_photo(&mut self, save: bool, cx: &mut Context<Self>) {
        if save {
            // Starts a commit, or — one running — marks the change to follow it.
            self.flush(cx);
        }
        let Some(mut open) = self.open.take() else { return };
        // The print was this photo's: the pop-out follows its target again.
        open.print_timer = None;
        self.clear_print(cx);
        // Operations queued for this photo (a cover toggle or "+ New version" clicked during
        // an autosave, say) were asked of the view being left: not done — and the status line
        // says so, as the view that showed them has moved on.
        let dropped = std::mem::take(&mut open.ops).len();
        if dropped > 0 {
            let what = if dropped == 1 { "a version operation".to_string() } else { format!("{dropped} version operations") };
            let line = format!("Darkroom: {} was left before {what} could run — not done", file_name(&open.photo));
            self.model.update(cx, |m, cx| m.set_status(line, cx));
        }
        if !save {
            open.commit_again = false;
        }
        if self.timing_log {
            let summary = open.stage.read(cx).timing_summary().to_json();
            eprintln!("[edit-timing] summary {summary}");
            let from = open.from;
            Runner::get(cx).spawn({
                let state = self.app.clone();
                move || {
                    let _ = with_catalog_as(&state, from, |c| c.set_setting(RENDER_TIMING_SUMMARY_KEY, &summary));
                }
            });
        }
        open.stage.update(cx, |s, cx| s.close(cx));
        if let Some((standin, _)) = &open.standin {
            standin.update(cx, |s, cx| s.close(cx));
        }
        if let Some(clip) = &open.clip_stage {
            clip.update(cx, |s, cx| s.close(cx));
        }
        if open.committing {
            // Its commit's answer, and the change that may follow it, still belong to it.
            open.autosave_timer = None;
            open.masses_timer = None;
            self.leaving.push(open);
        } else if save && open.saved && {
            let shell = self.shell.read(cx);
            shell.surface == Surface::Develop && shell.rows_from() == Some(open.from)
        } {
            // A step to another photo: the strip's frame for this one shows its new face —
            // its row's face read again, not the whole library (review of #252, M1).
            // (Leaving Develop re-reads the rows itself, in `leave`.)
            let (photo, from) = (open.photo.id, open.from);
            self.shell.update(cx, |s, cx| s.refresh_face(photo, from, cx));
        }
        cx.notify();
    }

    /// A left photo's commit answered: once nothing more is on the worker for it, it is
    /// dropped — and, saved into the catalog the Library shows, the rows are re-read (the
    /// re-read at leaving ran before this save landed).
    fn finish_leaving(&mut self, seq: u64, cx: &mut Context<Self>) {
        let Some(i) = self.leaving.iter().position(|o| o.seq == seq && !o.committing) else { return };
        let left = self.leaving.remove(i);
        let shell = self.shell.read(cx);
        if !left.dirty() && shell.rows_from() == Some(left.from) {
            if shell.surface != Surface::Develop {
                self.shell.update(cx, |s, cx| s.refresh_rows(cx));
            } else if left.saved {
                // Stepped on within Develop: only this photo's face can have moved.
                let (photo, from) = (left.photo.id, left.from);
                self.shell.update(cx, |s, cx| s.refresh_face(photo, from, cx));
            }
        }
        // The photo was opened again meanwhile: its versions are read now that nothing of its
        // earlier open is left on the worker (#189).
        let (photo_id, from) = (left.photo.id, left.from);
        if self.leaving.iter().any(|o| o.photo.id == photo_id && o.from == from) {
            return;
        }
        let waiting = self.open.as_mut().filter(|o| o.photo.id == photo_id && o.from == from).and_then(|o| {
            let active = o.awaiting_left.take()?;
            Some((o.seq, active))
        });
        if let Some((seq, active)) = waiting {
            self.resolve_version(seq, active, true, cx);
        }
    }

    /// Leave Develop: the photo (saving unless `save` is false), the develop session, and a
    /// re-read of the Library's rows (a cover's look or a version count may have changed).
    fn leave(&mut self, save: bool, cx: &mut Context<Self>) {
        let had_photo = self.open.is_some();
        self.leave_photo(save, cx);
        // No strip: its frames are let go.
        self.request_strip_thumbs(cx);
        if self.session_held {
            self.session_held = false;
            self.session_call(SessionCall::Close, cx);
        }
        if save && had_photo {
            self.shell.update(cx, |s, cx| s.refresh_rows(cx));
        }
    }

    /// "Import…": validate a `.cube` file, copy it into the LUT folder (the file itself is
    /// only read), and select it for the photo it was imported on.
    ///
    /// Not [`run`](Self::run): the folder is the Darkroom's, not the photo's, so the list is
    /// refreshed whatever is open when the copy lands; only the selection is the photo's,
    /// and it is applied only while that photo is still the open one (a step in between
    /// leaves the next photo's record alone).
    pub fn import_lut(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let Some(seq) = self.open.as_ref().map(|o| o.seq) else { return };
        let luts_dir = self.luts_dir.clone();
        let rx = Runner::get(cx).run(move || -> Result<(String, Vec<String>), String> {
            let dir = luts_dir()?;
            let name = editing::import_lut_into(&dir, &path)?;
            Ok((name, editing::list_luts_in(&dir)?))
        });
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("the worker stopped".into()));
            this.update(cx, |this, cx| match result {
                Ok((name, luts)) => {
                    this.luts = luts;
                    let next = this
                        .open
                        .as_ref()
                        .filter(|o| o.seq == seq)
                        .map(|o| chairphoto_model::darkroom::controls::set_lut(&o.working, Some(&name)));
                    if let Some(next) = next {
                        this.apply(next, None, cx);
                    }
                    cx.notify();
                }
                Err(e) => {
                    this.error = Some(e);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    // --- the filmstrip --------------------------------------------------------------------

    /// The strip's photos (the Library's order and filter, a window around the open one).
    pub fn strip(&self, cx: &gpui_kit::App) -> (usize, Vec<Photo>, usize) {
        let shell = self.shell.read(cx);
        let photos = shell.library.photos();
        let ids: Vec<i64> = photos.iter().map(|p| p.id).collect();
        let current = self.open.as_ref().map_or(-1, |o| o.photo.id);
        let w = window_around(&ids, current, STRIP_RADIUS);
        let shown = photos[w.start..w.start + w.ids.len()].to_vec();
        (w.start, shown, photos.len())
    }

    /// The strip's frames: each photo's cover look as its row names it, from the catalog the
    /// rows were read from (see the module docs), the open photo's first, then outwards
    /// (`nearest_first`). No strip (one photo, or none open), no frames: the claim is let go.
    ///
    /// `sync` calls this on every shell notify while the same photo stays open. The image
    /// store is asked every time regardless — `request_looks` may be called every frame by
    /// design, and that is what lets it pick up a change elsewhere (an eviction, a
    /// rotation) even when nothing here changed. What is skipped when nothing changed is
    /// rebuilding the wanted list itself: `strip()`'s clone of the window (up to
    /// `2*STRIP_RADIUS+1` rows) and the `nearest_first` ordering, redone only when the
    /// Library's rows were actually re-read or the open photo changed (#191 N1).
    fn request_strip_thumbs(&mut self, cx: &mut Context<Self>) {
        let shell = self.shell.read(cx);
        let (from, generation) = (shell.rows_from(), shell.library.rows_generation());
        let photo_id = self.open.as_ref().map(|o| o.photo.id);
        let key = photo_id.map(|id| (generation, id));
        if self.strip_wanted_for != key {
            #[cfg(test)]
            {
                self.strip_rebuild_count += 1;
            }
            let (_, shown, total) = self.strip(cx);
            self.strip_wanted = match (&self.open, from) {
                (Some(open), Some(_)) if total > 1 => {
                    let current = shown.iter().position(|p| p.id == open.photo.id).unwrap_or(shown.len());
                    nearest_first(shown.len(), current)
                        .into_iter()
                        .map(|i| (shown[i].id, cover_look(shown[i].cover_token.as_deref())))
                        .collect()
                }
                _ => Vec::new(),
            };
            self.strip_wanted_for = key;
        }
        let owner = self.strip_claim;
        let wanted = &self.strip_wanted;
        self.images.update(cx, |store, cx| match from {
            Some(from) if !wanted.is_empty() => store.request_looks(owner, from, wanted, cx),
            _ => store.release_looks(owner),
        });
    }

    /// Tests: how many times [`request_strip_thumbs`](Self::request_strip_thumbs) has
    /// actually rebuilt the strip's wanted list (#191 N1).
    #[cfg(test)]
    pub(crate) fn strip_rebuild_count(&self) -> u32 {
        self.strip_rebuild_count
    }

    /// Tests: the ids in the strip's cached wanted list, in the order it last asked the image
    /// store for them (#191 M2).
    #[cfg(test)]
    pub(crate) fn strip_wanted_ids(&self) -> Vec<i64> {
        self.strip_wanted.iter().map(|(id, _)| *id).collect()
    }

    /// Move to `photo_id` (a strip click, ← / →): the shell's active photo changes, and
    /// [`sync`](Self::sync) saves this photo and opens that one.
    pub fn step_to(&mut self, photo_id: i64, cx: &mut Context<Self>) {
        if self.open.as_ref().is_some_and(|o| o.photo.id == photo_id) {
            return;
        }
        self.shell.update(cx, |s, cx| s.select_with(cx, |l| l.select_single(photo_id)));
    }
}

/// The photo's file name, for the status line.
fn file_name(photo: &Photo) -> String {
    std::path::Path::new(&photo.path).file_name().map_or_else(|| photo.path.clone(), |n| n.to_string_lossy().into_owned())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

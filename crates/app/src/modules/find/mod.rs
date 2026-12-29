//! The "Find by pointing" module (docs/find-by-pointing.md): a main view that finds one photo
//! by tapping the ones closer to it, round after round.
//!
//! - [`chairphoto_core::find`] has the arithmetic and [`chairphoto_core::app::find`] loads what
//!   it needs, read only; [`chairphoto_model::find::Session`] is one search.
//! - [`Finder`] owns the loaded library and the search, and runs all of it on the storage
//!   [`Runner`]; [`view::FindView`] draws it and takes the input.
//!
//! **One catalog.** The library, and with it every row of a search, belongs to one opening of
//! one catalog. A switch drops both; until the event arrives, opening a photo goes through
//! `with_catalog_as` and is refused, and images are asked for under that identity.
//!
//! **Never writes.** Showing photos in the grid sets the Library's scope; nothing is stored.

pub mod view;

#[cfg(test)]
mod tests;

use super::{view as view_factory, Contributions, MainView, Module, ModuleHost, ModuleInstance, ModuleMeta};
use crate::image_store::{ClaimId, ImageStore};
use crate::keymap::contexts;
use crate::model::{AppModel, DeepLinkTarget};
use crate::shell::state::Surface;
use crate::shell::ShellState;
use crate::storage::Runner;
use chairphoto_core::app::find::{self as core_find, Library, STOPPED};
use chairphoto_core::app::{with_catalog_as, AppState, CatalogIdentity, CoreEvent};
use chairphoto_core::catalog::Photo;
use chairphoto_core::find::facts::{Condition, Fact};
use chairphoto_core::find::rounds::Start;
use chairphoto_core::image_pool::ImageKind;
use chairphoto_model::deep_link::DeepLinkView;
use chairphoto_model::find::{Job, Mark, Session, MANY};
use futures::StreamExt as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::{App, AppContext as _, Context, Entity, KeyBinding, Subscription};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub const FIND_ID: &str = "find";
/// The main view's id, which `/` shows (`AppView::find_by_pointing`).
pub const FIND_VIEW_ID: &str = "find";

gpui_kit::actions!(
    find_by_pointing,
    [
        FocusLeft,
        FocusRight,
        FocusUp,
        FocusDown,
        /// Space: the photo in focus is closer.
        MarkCloser,
        /// X: it is the wrong kind of picture.
        MarkWrong,
        /// Enter: the next round, or open the photo that was found.
        GoOn,
        /// N: none of these is close.
        NoneClose,
        /// Backspace: the round before.
        StepBack,
        /// F: the photo in focus is the one.
        Found,
        /// Escape: back to the Library; the search stays as it is.
        Leave,
    ]
);

/// The view's keys; `/`, which opens it from anywhere, is the shell's.
pub fn bindings() -> Vec<KeyBinding> {
    let c = Some(contexts::FIND);
    vec![
        KeyBinding::new("left", FocusLeft, c),
        KeyBinding::new("right", FocusRight, c),
        KeyBinding::new("up", FocusUp, c),
        KeyBinding::new("down", FocusDown, c),
        KeyBinding::new("space", MarkCloser, c),
        KeyBinding::new("x", MarkWrong, c),
        KeyBinding::new("enter", GoOn, c),
        KeyBinding::new("n", NoneClose, c),
        KeyBinding::new("backspace", StepBack, c),
        KeyBinding::new("f", Found, c),
        KeyBinding::new("escape", Leave, c),
    ]
}

pub struct FindModule;

impl Module for FindModule {
    fn meta(&self) -> ModuleMeta {
        ModuleMeta::new(FIND_ID, "Find by pointing")
            .description("Find a photo you remember without typing: tap the ones that look closer until it is there. Press / to start.")
            .backend_feature("find")
    }

    fn load(&self, host: ModuleHost, cx: &mut App) -> Result<Box<dyn ModuleInstance>, String> {
        let app = host.model().read(cx).state().clone();
        let (model, shell, images) = (host.model().clone(), host.shell().clone(), host.images().cloned());
        let finder = cx.new(|cx| Finder::new(app, model, shell, images, cx));
        Ok(Box::new(FindInstance { finder }))
    }
}

struct FindInstance {
    finder: Entity<Finder>,
}

impl ModuleInstance for FindInstance {
    fn contributions(&self) -> Contributions {
        let finder = self.finder.clone();
        Contributions {
            main_views: vec![MainView {
                id: FIND_VIEW_ID.into(),
                label: "Find".into(),
                icon: Some(Icon::new(IconName::Search)),
                alone: true,
                view: view_factory(move |_, cx| view::FindView::new(finder.clone(), cx)),
            }],
            ..Default::default()
        }
    }

    fn on_event(&mut self, event: &CoreEvent, cx: &mut App) {
        if let CoreEvent::CatalogSwitched(_) = event {
            self.finder.update(cx, |f, cx| f.reset(cx));
        }
    }

    fn on_unload(&mut self, cx: &mut App) {
        self.finder.update(cx, |f, cx| {
            f.live = false;
            f.reset(cx);
        });
    }
}

/// What the view shows when there is no search to show.
#[derive(Debug, Clone, PartialEq)]
pub enum Loading {
    /// No library is being read.
    No,
    /// `(done, of)` photos; `(0, 0)` until the count is known.
    Reading(usize, usize),
    Failed(String),
}

/// Where a new search starts, as the person chose it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum From {
    Nothing,
    /// A photo like the one meant, by id in the open catalog.
    Photo(i64),
    /// Any photo with this tag.
    Tag(i64),
}

/// The photo that was recognised, read from the catalog.
pub struct FoundPhoto {
    row: usize,
    pub photo: Photo,
}

pub struct Finder {
    app: AppState,
    model: Entity<AppModel>,
    shell: Entity<ShellState>,
    images: Option<Entity<ImageStore>>,
    claim: Option<ClaimId>,
    /// Off after `on_unload`: nothing more is started.
    live: bool,
    visible: bool,
    library: Option<Arc<Library>>,
    pub loading: Loading,
    /// Set to end the load under way.
    stop: Arc<AtomicBool>,
    /// Moves on with every search asked for and with a reset: what was started before lands
    /// nowhere.
    generation: u64,
    session: Option<Session>,
    found: Option<FoundPhoto>,
    /// The tile the keys act on.
    pub focus: usize,
    tiles: usize,
    searches: u64,
    /// The view should take the keyboard.
    wants_keys: bool,
    _shell: Subscription,
}

impl Finder {
    fn new(
        app: AppState,
        model: Entity<AppModel>,
        shell: Entity<ShellState>,
        images: Option<Entity<ImageStore>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let _shell = cx.observe(&shell, |this, _, cx| this.sync(cx));
        let claim = images.as_ref().map(|i| i.update(cx, |s, _| s.new_claim()));
        Finder {
            app,
            model,
            shell,
            images,
            claim,
            live: true,
            visible: false,
            library: None,
            loading: Loading::No,
            stop: Arc::default(),
            generation: 0,
            session: None,
            found: None,
            focus: 0,
            tiles: MANY,
            searches: 0,
            wants_keys: false,
            _shell,
        }
    }

    // --- following the shell ---------------------------------------------------------------

    /// Coming on stage starts a search, or goes on with the one that was left.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let visible = matches!(&self.shell.read(cx).surface, Surface::Module(id) if id == FIND_VIEW_ID);
        if visible == self.visible || !self.live {
            return;
        }
        self.visible = visible;
        self.wants_keys = visible;
        if visible && self.session.is_none() && !matches!(self.loading, Loading::Reading(..)) {
            self.search(From::Nothing, cx);
        }
        self.sync_images(cx);
        cx.notify();
    }

    /// Whether the view should take the keyboard now; asked once per time on stage.
    pub fn take_wants_keys(&mut self) -> bool {
        std::mem::take(&mut self.wants_keys)
    }

    /// Drop everything read from the catalog that was open.
    fn reset(&mut self, cx: &mut Context<Self>) {
        self.stop.store(true, Ordering::Relaxed);
        self.generation += 1;
        self.library = None;
        self.loading = Loading::No;
        self.session = None;
        self.found = None;
        self.visible = false;
        self.sync_images(cx);
        if !self.live {
            if let (Some(images), Some(claim)) = (&self.images, self.claim.take()) {
                images.update(cx, |s, _| s.drop_claim(claim));
            }
        }
        cx.notify();
    }

    // --- searches --------------------------------------------------------------------------

    /// Start a new search. The library is read first when it has not been, or when the
    /// catalog has been written to since.
    pub fn search(&mut self, from: From, cx: &mut Context<Self>) {
        if !self.live {
            return;
        }
        self.stop.store(true, Ordering::Relaxed);
        self.stop = Arc::default();
        self.generation += 1;
        self.searches += 1;
        self.session = None;
        self.found = None;
        self.focus = 0;
        self.loading = Loading::Reading(0, 0);
        self.sync_images(cx);
        cx.notify();

        let (generation, stop, app, before) = (self.generation, self.stop.clone(), self.app.clone(), self.library.take());
        let (tell, mut heard) = futures::channel::mpsc::unbounded();
        cx.spawn(async move |this, cx| {
            while let Some((done, of)) = heard.next().await {
                let current = this.update(cx, |f, cx| {
                    let current = f.generation == generation && matches!(f.loading, Loading::Reading(..));
                    if current {
                        f.loading = Loading::Reading(done, of);
                        cx.notify();
                    }
                    current
                });
                if !current.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
        let rx = Runner::get(cx).run(move || match before.filter(|l| l.is_current()) {
            Some(library) => Ok(library),
            None => core_find::load(&app, &stop, &|done, of| {
                let _ = tell.unbounded_send((done, of));
            })
            .map(Arc::new),
        });
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.await else { return };
            this.update(cx, |f, cx| {
                if f.generation == generation {
                    f.loaded(result, from, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn loaded(&mut self, result: Result<Arc<Library>, String>, from: From, cx: &mut Context<Self>) {
        match result {
            Ok(library) => {
                self.loading = Loading::No;
                let (start, conditions) = match from {
                    From::Photo(id) => (library.row_of(id).map_or(Start::Anywhere, Start::Like), vec![]),
                    From::Tag(id) => {
                        let tag = library.pool.details.tags.iter().position(|t| t.id == id);
                        let said = tag.map(|t| Condition { fact: Fact::Tag(t as u32), so: true });
                        (Start::Anywhere, said.into_iter().collect())
                    }
                    From::Nothing => (Start::Anywhere, vec![]),
                };
                let empty = library.pool.ids.is_empty();
                self.library = Some(library);
                if !empty {
                    let (session, job) = Session::begin(start, self.tiles, conditions, self.searches);
                    self.session = Some(session);
                    self.run(job, cx);
                }
            }
            // Only a newer search or a reset stops a load, and then this is not called.
            Err(e) if e == STOPPED => self.loading = Loading::No,
            Err(e) => self.loading = Loading::Failed(e),
        }
        cx.notify();
    }

    fn run(&mut self, job: Job, cx: &mut Context<Self>) {
        let Some(library) = self.library.clone() else { return };
        let generation = self.generation;
        let rx = Runner::get(cx).run(move || job.run(&library.pool));
        cx.spawn(async move |this, cx| {
            let Ok(done) = rx.await else { return };
            this.update(cx, |f, cx| {
                let landed = f.generation == generation && f.session.as_mut().is_some_and(|s| s.land(done));
                if landed {
                    let shown = f.session.as_ref().and_then(|s| s.now()).map_or(0, |s| s.round.shown.len());
                    f.focus = f.focus.min(shown.saturating_sub(1));
                    f.sync_images(cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Change the search, and run what that asks for.
    pub fn change(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Session) -> Option<Job>) {
        let Some(job) = self.session.as_mut().and_then(f) else { return };
        if self.session.as_ref().is_some_and(|s| s.found().is_none()) {
            self.found = None;
        }
        self.run(job, cx);
    }

    pub fn mark(&mut self, tile: usize, mark: Mark, cx: &mut Context<Self>) {
        self.focus = tile;
        self.change(cx, |s| s.mark(tile, mark));
        cx.notify();
    }

    /// Enter: open the photo that was found, else the next round.
    pub fn go_on(&mut self, cx: &mut Context<Self>) {
        if self.found.is_some() {
            return self.open_found(cx);
        }
        self.focus = 0;
        self.change(cx, |s| s.go_on());
    }

    pub fn set_tiles(&mut self, tiles: usize, cx: &mut Context<Self>) {
        self.tiles = tiles;
        self.change(cx, |s| s.set_tiles(tiles));
        cx.notify();
    }

    // --- the photo that was found ----------------------------------------------------------

    /// That is the one: read its row to say what it is and to open it.
    pub fn found_at(&mut self, tile: usize, cx: &mut Context<Self>) {
        let (Some(session), Some(library)) = (self.session.as_mut(), self.library.clone()) else { return };
        if !session.found_at(tile) {
            return;
        }
        let Some(row) = session.found() else { return };
        self.focus = tile;
        self.found = None;
        let (app, generation) = (self.app.clone(), self.generation);
        let rx = Runner::get(cx).run(move || library.photo(&app, row));
        cx.spawn(async move |this, cx| {
            let Ok(read) = rx.await else { return };
            this.update(cx, |f, cx| {
                if f.generation != generation || f.session.as_ref().and_then(|s| s.found()) != Some(row) {
                    return;
                }
                match read {
                    Ok(photo) => f.found = Some(FoundPhoto { row, photo }),
                    Err(e) => f.say(format!("That photo cannot be opened: {e}"), cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// The photo that was found, in the Library's loupe.
    pub fn open_found(&mut self, cx: &mut Context<Self>) {
        let (Some(found), Some(from)) = (&self.found, self.catalog()) else { return };
        let photo = found.photo.clone();
        let target = DeepLinkTarget::Photo {
            id: photo.id,
            uuid: photo.uuid.clone(),
            path: photo.path.clone(),
            view: DeepLinkView::Loupe,
            photo: Box::new(photo),
            from,
        };
        self.shell.update(cx, |s, cx| s.apply_deep_link(target, cx));
    }

    /// Every photo of that day, in the grid.
    pub fn show_day(&mut self, cx: &mut Context<Self>) {
        if let (Some(found), Some(library)) = (&self.found, &self.library) {
            let ids = library.pool.same_day(found.row);
            self.show_in_grid(ids, cx);
        }
    }

    /// Everything still possible, in the grid.
    pub fn show_possible(&mut self, cx: &mut Context<Self>) {
        let (Some(step), Some(library)) = (self.session.as_ref().and_then(|s| s.now()), &self.library) else { return };
        let ids = step.round.outlook.possible.iter().map(|&row| library.pool.ids[row as usize]).collect();
        self.show_in_grid(ids, cx);
    }

    /// The ids go to the grid only while the catalog they came from is the open one; a switch
    /// after that clears the grid's scope itself.
    fn show_in_grid(&mut self, ids: Vec<i64>, cx: &mut Context<Self>) {
        let Some(from) = self.catalog() else { return };
        let (app, generation) = (self.app.clone(), self.generation);
        let rx = Runner::get(cx).run(move || with_catalog_as(&app, from, |_| Ok(())));
        cx.spawn(async move |this, cx| {
            let Ok(open) = rx.await else { return };
            this.update(cx, |f, cx| {
                if f.generation != generation {
                    return;
                }
                match open {
                    Ok(()) => f.shell.update(cx, |s, cx| {
                        s.update_scope(cx, |l| l.select_only(Some(ids)));
                        s.show_library(cx);
                    }),
                    Err(e) => f.say(e, cx),
                }
            })
            .ok();
        })
        .detach();
    }

    fn say(&self, line: String, cx: &mut Context<Self>) {
        self.model.update(cx, |m, cx| m.set_status(line, cx));
    }

    pub fn leave(&mut self, cx: &mut Context<Self>) {
        self.shell.update(cx, |s, cx| s.show_library(cx));
    }

    // --- images ----------------------------------------------------------------------------

    /// Ask for the thumbnails on screen, the round's before the trail's, and hold no others.
    fn sync_images(&mut self, cx: &mut Context<Self>) {
        let (Some(images), Some(claim)) = (self.images.clone(), self.claim) else { return };
        let mut rows: Vec<usize> = Vec::new();
        if let Some(session) = self.session.as_ref().filter(|_| self.visible) {
            let (now, before) = session.trail().split_last().map_or((None, &[][..]), |(n, b)| (Some(n), b));
            rows.extend(now.into_iter().flat_map(|s| s.round.shown.iter().copied()));
            rows.extend(before.iter().rev().flat_map(|s| s.marks.keys().map(|&t| s.round.shown[t])));
        }
        let ids = self.library.as_ref().map_or(&[][..], |l| &l.pool.ids);
        let wanted: Vec<(i64, ImageKind)> = rows.into_iter().map(|r| (ids[r], ImageKind::Thumb)).collect();
        let from = self.catalog();
        images.update(cx, |s, cx| {
            s.set_claim(claim, wanted.iter().copied());
            if !wanted.is_empty() {
                s.request_batch_in(from, &wanted, cx);
            }
        });
    }

    // --- what the view reads ---------------------------------------------------------------

    pub fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }

    pub fn library(&self) -> Option<&Arc<Library>> {
        self.library.as_ref()
    }

    pub fn catalog(&self) -> Option<CatalogIdentity> {
        self.library.as_ref().map(|l| l.catalog)
    }

    pub fn found(&self) -> Option<&FoundPhoto> {
        self.found.as_ref()
    }

    pub fn tiles(&self) -> usize {
        self.tiles
    }

    pub fn images(&self) -> Option<&Entity<ImageStore>> {
        self.images.as_ref()
    }

    /// The Library's active photo, when a search can start from it.
    pub fn photo_to_start_from(&self, cx: &App) -> Option<i64> {
        let shell = self.shell.read(cx);
        let library = self.library.as_ref().filter(|l| shell.rows_from() == Some(l.catalog))?;
        let id = shell.library.selection().active_id?;
        library.row_of(id).map(|_| id)
    }

    /// The tag the Library is filtered by, and its name, when a search can start from it.
    pub fn tag_to_start_from(&self, cx: &App) -> Option<(i64, String)> {
        let shell = self.shell.read(cx);
        let library = self.library.as_ref().filter(|l| shell.rows_from() == Some(l.catalog))?;
        let id = shell.library.scope().tag_id?;
        library.pool.details.tags.iter().find(|t| t.id == id).map(|t| (id, t.name.clone()))
    }
}

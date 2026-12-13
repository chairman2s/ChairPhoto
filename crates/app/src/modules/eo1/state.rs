//! [`Eo1State`]: the EO1 module's live state, shared by its preferences tab and its dialogs —
//! the settings as stored, the linked albums, and the one sync that may run at a time.
//!
//! **Off the UI thread.** Every catalog read and write, every claim and every run goes to the
//! storage [`Runner`]; a result carries the generation it started under, and a catalog switch
//! (or unloading the module) bumps it, so a late answer about the old catalog is dropped. A
//! run's own answer still reaches the status line: it says what happened on the share.
//!
//! **Catalog identity** (#92). The settings and the links are read from the catalog the UI
//! has read (`AppModel::catalog_identity`), and only while it is the open one
//! (`with_catalog_as`); Save, Link, Unlink and Sync are bound
//! to it, and Send selection to the catalog its rows were read from, so after a switch — even
//! before `catalog:switched` reaches the UI — they fail closed in core instead of acting on
//! another catalog's albums and photos. Core's switch also trips a running sync.
//!
//! **The share** (docs/eo1.md "The share marker"). Saving a new EO1 folder is the user's
//! confirmation of it, and Use this folder confirms the folder as it is: both go through
//! core's `confirm_folder`, which adopts or creates the folder's marker. Saving with the
//! folder unchanged never confirms it, so a share that is down when the user only changes
//! the quality is not replaced by its empty mount point. [`Eo1State::folder_problem`] says
//! what stands between the folder and a sync, read off the UI thread on every reload.
//!
//! **One sync at a time.** Sync, Link (which syncs once) and Send are refused while a run is
//! going; Cancel trips that run's own abort flag (before its claim lands, the claimed job is
//! dropped unrun).

use crate::model::{AppModel, AppModelEvent};
use crate::shell::ShellState;
use crate::storage::Runner;
use chairphoto_core::app::eo1::{
    self as core_eo1, claim_sync, list_links, no_part_hook, Eo1Job, Eo1Settings, FrameRenderer, LinkRow, ShareRefused,
    SyncOutcome, Target, Unlinked,
};
use chairphoto_core::app::{with_catalog_as, AppState, CatalogIdentity, CoreEvent};
use chairphoto_core::eo1::store::Source;
use chairphoto_model::eo1 as m;
use gpui_kit::{Context, Entity, SharedString, Subscription};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Where a run's external pieces come from: the frame renderer and the rescan call. Tests
/// hand in ones that need no decoder and no network.
#[derive(Clone)]
pub struct Eo1Backend {
    pub frames: FrameRenderer,
    pub rescan: Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>,
}

impl Default for Eo1Backend {
    fn default() -> Self {
        Eo1Backend { frames: core_eo1::show_off_frame(), rescan: Arc::new(|s| chairphoto_core::eo1::rescan::request_rescan(s)) }
    }
}

/// The running sync.
#[derive(Debug, Default)]
pub struct Running {
    /// Bumped per start: a superseded answer is dropped.
    pub attempt: u64,
    pub cancelled: bool,
    /// The claimed job's id, once the claim landed.
    pub job: Option<u64>,
    abort: Option<Arc<AtomicBool>>,
}

/// What the dialogs show of the catalog's albums.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumChoice {
    pub source: Source,
    pub name: String,
}

pub struct Eo1State {
    app: AppState,
    model: Entity<AppModel>,
    shell: Entity<ShellState>,
    pub backend: Eo1Backend,
    /// The settings as stored; `None` until read.
    pub settings: Option<Eo1Settings>,
    /// The catalog the settings and links were read from.
    pub settings_from: Option<CatalogIdentity>,
    pub links: Vec<LinkRow>,
    /// What stands between the EO1 folder and a sync (no marker, another share, offline),
    /// as last read; `None` = ready, or no folder set.
    pub folder_problem: Option<ShareRefused>,
    /// Use this folder was refused because the folder is empty where this catalog wrote
    /// files (its share is probably not mounted): the warning, until the user mounts the
    /// share or clicks Use this folder anyway.
    pub confirm_warning: Option<String>,
    pub running: Option<Running>,
    attempt: u64,
    /// The newest status line a run produced (the summary), for the preferences tab.
    pub last_run: Option<String>,
    /// Bumped by every committed save (the settings view refills its fields).
    pub saves: u64,
    generation: u64,
    live: bool,
    _subscriptions: Vec<Subscription>,
}

impl Eo1State {
    pub fn new(app: AppState, backend: Eo1Backend, model: Entity<AppModel>, shell: Entity<ShellState>, cx: &mut Context<Self>) -> Self {
        let subscriptions = vec![cx.subscribe(&model, |this, _, event: &AppModelEvent, cx| match event {
            AppModelEvent::CatalogRead => this.reload(cx),
            AppModelEvent::Core(CoreEvent::CatalogSwitched(_)) => this.catalog_switched(cx),
            AppModelEvent::Core(CoreEvent::Eo1Progress(p)) => this.on_progress(p.job, p.done, p.total, &p.album, cx),
            _ => {}
        })];
        let mut this = Eo1State {
            app,
            model: model.clone(),
            shell,
            backend,
            settings: None,
            settings_from: None,
            links: Vec::new(),
            folder_problem: None,
            confirm_warning: None,
            running: None,
            attempt: 0,
            last_run: None,
            saves: 0,
            generation: 0,
            live: true,
            _subscriptions: subscriptions,
        };
        this.reload(cx);
        this
    }

    pub fn app(&self) -> &AppState {
        &self.app
    }

    pub fn model(&self) -> &Entity<AppModel> {
        &self.model
    }

    pub fn shell(&self) -> &Entity<ShellState> {
        &self.shell
    }

    /// Bumped by every catalog switch (and by unloading the module).
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn busy(&self) -> bool {
        self.running.is_some()
    }

    /// Run `work` on the [`Runner`]; `land` with its result unless the catalog was switched or
    /// the module unloaded meanwhile.
    fn run<R: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&AppState) -> R + Send + 'static,
        land: impl FnOnce(&mut Self, R, &mut Context<Self>) + 'static,
    ) {
        let generation = self.generation;
        let app = self.app.clone();
        let rx = Runner::get(cx).run(move || work(&app));
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.await else { return };
            this.update(cx, |s, cx| {
                if s.generation != generation || !s.live {
                    return;
                }
                land(s, result, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn status(&self, line: impl Into<SharedString>, cx: &mut Context<Self>) {
        let line = line.into();
        self.model.update(cx, |m, cx| m.set_status(line, cx));
    }

    // --- catalog lifecycle ----------------------------------------------------------------

    fn catalog_switched(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.settings = None;
        self.settings_from = None;
        self.links.clear();
        self.folder_problem = None;
        self.confirm_warning = None;
        // Core's switch tripped the run; its answer is about the old catalog's share writes
        // and still reaches the status line, but this catalog has no run going.
        self.running = None;
        cx.notify();
    }

    pub fn unload(&mut self, cx: &mut Context<Self>) {
        self.cancel(cx);
        self.live = false;
        self.generation += 1;
        cx.notify();
    }

    /// Read the settings and the links from the catalog the UI has read (the model's
    /// identity), never whichever is open now: after a switch the UI has not heard of yet,
    /// the read fails closed and `catalog:switched` brings the new catalog's.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(from) = self.model.read(cx).catalog_identity() else { return };
        self.run(
            cx,
            move |app| {
                let settings = with_catalog_as(app, from, core_eo1::read_settings)?;
                let links = list_links(app, from)?;
                // Reads the share: here, on the worker, off the catalog lock.
                let problem = core_eo1::share_problem(&settings);
                Ok::<_, String>((from, settings, links, problem))
            },
            |s, result, _| match result {
                Ok((from, settings, links, problem)) => {
                    s.settings_from = Some(from);
                    s.settings = Some(settings);
                    s.links = links;
                    s.folder_problem = problem;
                }
                Err(e) => eprintln!("eo1: settings not read: {e}"),
            },
        );
    }

    /// Save the preferences form, validated, into the catalog it was read from. A folder that
    /// differs from the stored one is confirmed first (`confirm_folder`: the user just chose
    /// it); if that fails nothing is saved. An unchanged folder is left as it is, confirmed
    /// or not.
    pub fn save_settings(&mut self, folder: &str, server: &str, long_edge: u32, quality: &str, cx: &mut Context<Self>) -> Result<(), String> {
        let server = m::server(server)?;
        let quality = m::quality(quality)?;
        let Some(from) = self.settings_from else {
            return Err("The EO1 settings are still loading; try again.".into());
        };
        let folder = folder.trim().to_string();
        let pairs = [
            (core_eo1::KEY_SERVER, server),
            (core_eo1::KEY_LONG_EDGE, long_edge.to_string()),
            (core_eo1::KEY_QUALITY, quality.to_string()),
        ];
        self.run(
            cx,
            move |app| {
                let stored = with_catalog_as(app, from, core_eo1::read_settings)?;
                let chosen = (!folder.is_empty()).then(|| std::path::PathBuf::from(&folder));
                let mut confirmed = None;
                if chosen != stored.folder {
                    match &chosen {
                        Some(path) => confirmed = Some(core_eo1::confirm_folder(app, from, path, false).map_err(String::from)?),
                        None => with_catalog_as(app, from, |c| c.set_settings(&[(core_eo1::KEY_FOLDER, ""), (core_eo1::KEY_SHARE, "")]))?,
                    }
                }
                let settings = with_catalog_as(app, from, |c| {
                    let pairs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
                    c.set_settings(&pairs)?;
                    core_eo1::read_settings(c)
                })?;
                let problem = core_eo1::share_problem(&settings);
                Ok::<_, String>((settings, confirmed, problem))
            },
            |s, result, cx| match result {
                Ok((settings, confirmed, problem)) => {
                    s.settings = Some(settings);
                    s.folder_problem = problem;
                    s.saves += 1;
                    s.status(m::saved_line(confirmed.map(|c| c.created)), cx);
                }
                Err(e) => s.status(format!("EO1: could not save the settings: {e}"), cx),
            },
        );
        Ok(())
    }

    /// Use this folder: confirm the stored EO1 folder as it is, adopting the share marker it
    /// holds or making it a share (the user says the share is mounted and this is it).
    /// Core refuses an empty folder where this catalog wrote files unless `force` (Use this
    /// folder anyway): the refusal becomes [`Self::confirm_warning`]. `input` is the folder
    /// field: when it names another folder than the saved one, nothing is confirmed (Save
    /// confirms a new folder), so the button never acts on a folder the user is not looking at.
    pub fn confirm_folder(&mut self, input: &str, force: bool, cx: &mut Context<Self>) {
        let (Some(from), Some(folder)) = (self.settings_from, self.settings.as_ref().and_then(|s| s.folder.clone())) else {
            return;
        };
        if !m::same_folder(input, Some(&folder.to_string_lossy())) {
            self.status("EO1: the folder field differs from the saved folder: Save to use it (Save confirms a new folder).", cx);
            return;
        }
        self.confirm_warning = None;
        self.run(
            cx,
            move |app| core_eo1::confirm_folder(app, from, &folder, force),
            |s, result, cx| {
                match result {
                    Ok(c) => s.status(m::saved_line(Some(c.created)), cx),
                    Err(e @ core_eo1::Unconfirmed::MayBeUnmounted { .. }) => {
                        s.status("EO1: the EO1 folder is empty; is the share mounted?", cx);
                        s.confirm_warning = Some(e.message());
                    }
                    Err(e) => s.status(format!("EO1: could not use that folder: {}", e.message()), cx),
                }
                s.reload(cx);
            },
        );
    }

    // --- albums ---------------------------------------------------------------------------

    /// The albums and smart albums of the catalog the UI has read, for the Link dialog, with
    /// that catalog's identity. `land` gets them on the UI thread.
    pub fn read_albums(
        &mut self,
        cx: &mut Context<Self>,
        land: impl FnOnce(Result<(CatalogIdentity, Vec<AlbumChoice>), String>, &mut gpui_kit::App) + 'static,
    ) {
        let app = self.app.clone();
        let from = self.model.read(cx).catalog_identity();
        let rx = Runner::get(cx).run(move || {
            let from = from.ok_or_else(|| "No catalog is open.".to_string())?;
            let albums = with_catalog_as(&app, from, |c| {
                let mut out: Vec<AlbumChoice> =
                    c.list_albums()?.into_iter().map(|a| AlbumChoice { source: Source::Album(a.id), name: a.name }).collect();
                out.extend(c.list_smart_albums()?.into_iter().map(|a| AlbumChoice { source: Source::SmartAlbum(a.id), name: a.name }));
                Ok(out)
            })?;
            Ok((from, albums))
        });
        cx.spawn(async move |_, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("the worker stopped".into()));
            cx.update(|cx| land(result, cx));
        })
        .detach();
    }

    /// "Link album to EO1…": link `source` (read from `from`) to `eo1_album`, then sync it
    /// once. `done` gets the outcome of the link itself (the dialog closes on `Ok`).
    pub fn link(
        &mut self,
        from: CatalogIdentity,
        source: Source,
        eo1_album: String,
        cx: &mut Context<Self>,
        done: impl FnOnce(Result<String, String>, &mut gpui_kit::App) + 'static,
    ) {
        let app = self.app.clone();
        let rx = Runner::get(cx).run(move || core_eo1::link_album(&app, from, source, &eo1_album));
        cx.spawn(async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("the worker stopped".into()));
            let answer = result.as_ref().map(|(_, name)| name.clone()).map_err(Clone::clone);
            this.update(cx, |s, cx| {
                if let Ok((id, _)) = result {
                    s.reload(cx);
                    s.sync(from, Some(vec![Target::Link(id)]), cx);
                }
            })
            .ok();
            cx.update(|cx| done(answer, cx));
        })
        .detach();
    }

    /// Unlink `link_id`, deleting its files from the EO1 album or keeping them.
    pub fn unlink(&mut self, link_id: i64, delete_files: bool, cx: &mut Context<Self>) {
        let Some(from) = self.settings_from else { return };
        self.run(
            cx,
            move |app| core_eo1::unlink(app, from, link_id, delete_files),
            move |s, result: Result<Unlinked, String>, cx| {
                match result {
                    Ok(u) if delete_files => s.status(format!("EO1: unlinked, {} deleted", crate::storage::ui::plural(u.deleted, "file", "files")), cx),
                    Ok(u) => s.status(format!("EO1: unlinked, {} kept", crate::storage::ui::plural(u.kept, "file", "files")), cx),
                    Err(e) => s.status(format!("EO1: could not unlink: {e}"), cx),
                }
                s.reload(cx);
            },
        );
    }

    // --- syncing --------------------------------------------------------------------------

    /// "Sync EO1 albums now": every link, as one job.
    pub fn sync_all(&mut self, cx: &mut Context<Self>) {
        match self.settings_from {
            Some(from) => self.sync(from, None, cx),
            None => self.status("EO1: the settings are still loading; try again.", cx),
        }
    }

    /// "Send selection to EO1…": the selection, read from `from`, to `eo1_album` once.
    pub fn send(&mut self, from: CatalogIdentity, photo_ids: Vec<i64>, eo1_album: String, cx: &mut Context<Self>) {
        self.sync(from, Some(vec![Target::Send { eo1_album, photo_ids }]), cx);
    }

    /// Claim a run over `targets` (`None` = every link) on the worker, then run it there.
    pub fn sync(&mut self, from: CatalogIdentity, targets: Option<Vec<Target>>, cx: &mut Context<Self>) {
        if self.running.is_some() {
            self.status("An EO1 sync is already running.", cx);
            return;
        }
        self.attempt += 1;
        let attempt = self.attempt;
        self.running = Some(Running { attempt, ..Running::default() });
        self.status("EO1: preparing…", cx);
        cx.notify();
        let app = self.app.clone();
        let backend = self.backend.clone();
        let claim = Runner::get(cx).run(move || claim_sync(&app, Some(from), targets));
        cx.spawn(async move |this, cx| {
            let job: Eo1Job = match claim.await.unwrap_or_else(|_| Err("the worker stopped".into())) {
                Ok(job) => job,
                Err(e) => {
                    this.update(cx, |s, cx| s.land(attempt, Err(e), cx)).ok();
                    return;
                }
            };
            let go = this.update(cx, |s, cx| s.claimed(attempt, &job, cx)).unwrap_or(false);
            if !go {
                this.update(cx, |s, cx| s.land(attempt, Err(core_eo1::SYNC_CANCELLED.into()), cx)).ok();
                return;
            }
            let run = cx.update(|cx| {
                Runner::get(cx).run(move || {
                    let rescan = backend.rescan.clone();
                    job.run_with(&backend.frames, &no_part_hook(), &move |s| rescan(s))
                })
            });
            let result = run.await.unwrap_or_else(|_| Err("the EO1 sync stopped unexpectedly".into()));
            this.update(cx, |s, cx| s.land(attempt, result, cx)).ok();
        })
        .detach();
    }

    /// The claim of run `attempt` landed: keep its id and abort flag. `false` = Cancel came
    /// first (or the run was superseded): it never runs.
    fn claimed(&mut self, attempt: u64, job: &Eo1Job, cx: &mut Context<Self>) -> bool {
        let Some(running) = self.running.as_mut().filter(|r| r.attempt == attempt) else { return false };
        running.job = Some(job.job);
        running.abort = Some(job.abort_handle());
        cx.notify();
        !running.cancelled
    }

    fn land(&mut self, attempt: u64, result: Result<SyncOutcome, String>, cx: &mut Context<Self>) {
        if self.running.as_ref().is_some_and(|r| r.attempt == attempt) {
            self.running = None;
        }
        let line = match result {
            Ok(outcome) => outcome_line(&outcome),
            Err(e) => format!("EO1: {e}"),
        };
        self.last_run = Some(line.clone());
        self.status(line, cx);
        if self.live {
            self.reload(cx);
        }
        cx.notify();
    }

    fn on_progress(&mut self, job: u64, done: usize, total: usize, album: &str, cx: &mut Context<Self>) {
        if self.running.as_ref().and_then(|r| r.job) == Some(job) {
            self.status(m::progress_line(album, done, total), cx);
        }
    }

    /// Cancel the running sync: trip its job once claimed, else keep it from running.
    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(r) = self.running.as_mut() {
            r.cancelled = true;
            if let Some(abort) = &r.abort {
                abort.store(true, Ordering::Relaxed);
            }
        }
        cx.notify();
    }
}

/// The status line for a whole run: each album's summary, then how it ended.
pub fn outcome_line(outcome: &SyncOutcome) -> String {
    let mut parts: Vec<String> = outcome.albums.iter().map(|a| a.line()).collect();
    if let Some(stop) = &outcome.stopped {
        if !outcome.albums.iter().any(|a| a.error.as_deref() == Some(stop.as_str())) {
            parts.push(format!("EO1 stopped: {stop}"));
        }
    }
    if let Some(Err(e)) = &outcome.rescan {
        parts.push(format!("the server's rescan failed ({e}); it rescans by itself within 5 minutes"));
    }
    if parts.is_empty() {
        "EO1: nothing to sync".into()
    } else {
        parts.join("; ")
    }
}

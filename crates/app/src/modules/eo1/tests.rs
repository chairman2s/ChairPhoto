//! Headless tests of the EO1 module: its actions and preferences tab; Sync now, Link and
//! Send on the storage worker against a temp EO1 folder (a frame renderer that needs no
//! decoder, a rescan that needs no network); the summary and this job's progress on the
//! status line; Cancel before the claim lands; Unlink; and a catalog switch with colliding
//! ids, with and without `catalog:switched` delivered.

use super::state::{Eo1Backend, Eo1State};
use super::views::SendDialog;
use super::{EO1_ID, LINK_ACTION, SEND_ACTION, SYNC_ACTION};
use crate::modules::ModuleRegistry;
use crate::storage::Runner;
use crate::tests::{colliding_catalog, core_switch, deliver_switch, start, App, TempDir};
use chairphoto_core::app::eo1::{FrameRenderer, KEY_FOLDER, SYNC_CANCELLED};
use chairphoto_core::app::{CoreEvent, Eo1Progress, EventSink as _};
use chairphoto_core::catalog::Catalog;
use chairphoto_core::eo1::store::Source;
use gpui_kit::component::input::InputState;
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

// ── Fixtures ──────────────────────────────────────────────────────────────────

/// Run every queued worker step (and what those queue), parking in between.
fn work(cx: &mut TestAppContext) -> usize {
    let mut total = 0;
    loop {
        let ran = cx.update(|cx| Runner::get(cx).run_pending());
        cx.run_until_parked();
        if ran == 0 {
            return total;
        }
        total += ran;
    }
}

/// Run exactly the steps queued now.
fn step(cx: &mut TestAppContext) -> usize {
    let ran = cx.update(|cx| Runner::get(cx).run_pending());
    cx.run_until_parked();
    ran
}

/// A portrait 9:16 frame for every photo, without decoding the (fake) original, counting
/// the renders.
fn backend(renders: Arc<AtomicUsize>, rescans: Arc<AtomicUsize>) -> Eo1Backend {
    let frames: FrameRenderer = Arc::new(move |_| {
        renders.fetch_add(1, Ordering::SeqCst);
        Ok(image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(1080, 1920, image::Rgb([90, 120, 200]))))
    });
    Eo1Backend {
        frames,
        rescan: Arc::new(move |_| {
            rescans.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }),
    }
}

struct Rig {
    app: App,
    dir: TempDir,
    folder: PathBuf,
    ids: Vec<i64>,
    album: i64,
    state: Entity<Eo1State>,
    renders: Arc<AtomicUsize>,
}

impl Rig {
    /// A catalog with `n` photos (files exist) in an album "Christmas", the EO1 folder set
    /// to a temp share, every photo selected, and the module's state over it.
    fn new(tag: &str, n: usize, cx: &mut TestAppContext) -> Rig {
        let dir = TempDir::new(tag);
        let app = start(cx);
        let db = dir.0.join("photos.chairphoto");
        let root = dir.0.join("photos");
        let folder = dir.0.join("eo1-share");
        std::fs::create_dir_all(root.join("2026")).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        let catalog = Catalog::open(&db, &root).unwrap();
        let ids: Vec<i64> = (0..n)
            .map(|i| {
                let p = root.join(format!("2026/p{i}.jpg"));
                std::fs::write(&p, format!("jpeg {i}")).unwrap();
                catalog.upsert_photo(&p, None, 0, 6).unwrap().id
            })
            .collect();
        let album = catalog.create_album("Christmas").unwrap();
        catalog.add_photos_to_album(album, &ids).unwrap();
        catalog.set_setting(KEY_FOLDER, &folder.to_string_lossy()).unwrap();
        *app.state.catalog.lock().unwrap() = Some(catalog);
        app.state.send(CoreEvent::CatalogSwitched(db.to_string_lossy().to_string()));
        cx.run_until_parked();
        work(cx);
        app.wired.shell.update(cx, |s, cx| {
            s.library.select_all();
            cx.notify();
        });
        let renders = Arc::new(AtomicUsize::new(0));
        let rescans = Arc::new(AtomicUsize::new(0));
        let be = backend(renders.clone(), rescans);
        let (state_app, model, shell) = (app.state.clone(), app.wired.model.clone(), app.wired.shell.clone());
        let state = cx.new(|cx| Eo1State::new(state_app, be, model, shell, cx));
        work(cx);
        Rig { app, dir, folder, ids, album, state, renders }
    }

    fn status(&self, cx: &mut TestAppContext) -> String {
        self.app.wired.model.read_with(cx, |m, _| m.status.to_string())
    }

    fn files(&self, album: &str) -> Vec<String> {
        let Ok(dir) = std::fs::read_dir(self.folder.join(album)) else { return Vec::new() };
        let mut names: Vec<String> = dir.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    /// Link "Christmas" to the EO1 album of its name through the state (the Link dialog's
    /// call); its sync runs to the end.
    fn link(&self, cx: &mut TestAppContext) -> Result<String, String> {
        let from = self.state.read_with(cx, |s, _| s.settings_from).expect("settings read");
        let answer = Arc::new(std::sync::Mutex::new(None));
        let put = answer.clone();
        let album = self.album;
        self.state.update(cx, |s, cx| {
            s.link(from, Source::Album(album), String::new(), cx, move |r, _| *put.lock().unwrap() = Some(r))
        });
        work(cx);
        let r = answer.lock().unwrap().take().expect("the link answered");
        r
    }
}

// ── The module ────────────────────────────────────────────────────────────────

/// More ⋯ → Modules → EO1 frame lists the three actions, and the module has a Preferences
/// tab; its settings share the backend's `eo1.*` keys.
#[gpui_kit::test]
fn the_module_contributes_its_actions_and_a_preferences_tab(cx: &mut TestAppContext) {
    let rig = Rig::new("eo1-module", 0, cx);
    let app = &rig.app;
    cx.update(|cx| ModuleRegistry::enable(&app.wired.modules, EO1_ID, cx));
    cx.run_until_parked();
    let groups = app.wired.modules.read_with(cx, |r, _| r.action_groups());
    let group = groups.iter().find(|g| g.module_id.as_ref() == EO1_ID).expect("an EO1 action group");
    assert_eq!(
        group.actions.iter().map(|a| (a.id.to_string(), a.label.to_string())).collect::<Vec<_>>(),
        [
            (LINK_ACTION.to_string(), "Link album to EO1…".to_string()),
            (SYNC_ACTION.to_string(), "Sync EO1 albums now".to_string()),
            (SEND_ACTION.to_string(), "Send selection to EO1…".to_string()),
        ]
    );
    let panels = app.wired.modules.read_with(cx, |r, _| r.settings_panels(EO1_ID));
    assert_eq!(panels.iter().map(|p| p.id.to_string()).collect::<Vec<_>>(), ["eo1-settings"]);
    assert!(crate::modules::registry::BACKEND_NAMESPACES.contains(&EO1_ID));
    assert!(crate::modules::compiled_features().iter().any(|f| f.as_ref() == "eo1"));
}

// ── Sync now ──────────────────────────────────────────────────────────────────

/// Link writes the album once; Sync now with nothing changed writes nothing; both put the
/// summary on the status line, and the preferences list shows the last sync.
#[gpui_kit::test]
fn link_syncs_once_and_sync_now_reports_its_summary_on_the_status_line(cx: &mut TestAppContext) {
    let rig = Rig::new("eo1-link", 2, cx);
    assert_eq!(rig.link(cx).as_deref(), Ok("Christmas"));
    assert_eq!(rig.files("Christmas").len(), 2, "{:?}", rig.files("Christmas"));
    assert_eq!(rig.status(cx), "EO1: Christmas — 2 written");
    rig.state.read_with(cx, |s, _| {
        assert!(!s.busy());
        assert_eq!(s.links.len(), 1);
        assert_eq!(s.links[0].link.last_result, "EO1: Christmas — 2 written");
        assert!(s.links[0].link.last_sync_at.is_some());
    });

    rig.state.update(cx, |s, cx| s.sync_all(cx));
    assert!(rig.state.read_with(cx, |s, _| s.busy()));
    work(cx);
    assert_eq!(rig.status(cx), "EO1: Christmas — up to date");
    assert_eq!(rig.renders.load(Ordering::SeqCst), 2, "nothing re-rendered");
    let _ = &rig.ids;
}

/// The running job's progress reaches the status line; another job's does not.
#[gpui_kit::test]
fn only_the_running_jobs_progress_reaches_the_status_line(cx: &mut TestAppContext) {
    let rig = Rig::new("eo1-progress", 1, cx);
    rig.link(cx).unwrap();
    rig.state.update(cx, |s, cx| s.sync_all(cx));
    assert_eq!(step(cx), 1, "the claim");
    let job = rig.state.read_with(cx, |s, _| s.running.as_ref().and_then(|r| r.job)).expect("claimed");
    rig.app.state.send(CoreEvent::Eo1Progress(Eo1Progress { done: 1, total: 9, job: job + 100, album: "Other".into() }));
    cx.run_until_parked();
    assert_eq!(rig.status(cx), "EO1: preparing…");
    rig.app.state.send(CoreEvent::Eo1Progress(Eo1Progress { done: 1, total: 9, job, album: "Christmas".into() }));
    cx.run_until_parked();
    assert_eq!(rig.status(cx), "EO1: Christmas — 1/9…");
    work(cx);
    assert_eq!(rig.status(cx), "EO1: Christmas — up to date");
}

/// Cancel before the claim lands: the claimed job is dropped unrun.
#[gpui_kit::test]
fn cancel_before_the_claim_lands_writes_nothing(cx: &mut TestAppContext) {
    let rig = Rig::new("eo1-cancel", 2, cx);
    let from = rig.state.read_with(cx, |s, _| s.settings_from).unwrap();
    let album = rig.album;
    // Link without its follow-up sync running: create the link in core directly.
    chairphoto_core::app::eo1::link_album(&rig.app.state, from, Source::Album(album), "").unwrap();
    rig.state.update(cx, |s, cx| s.sync_all(cx));
    rig.state.update(cx, |s, cx| s.cancel(cx));
    work(cx);
    assert!(rig.files("Christmas").is_empty(), "{:?}", rig.files("Christmas"));
    assert_eq!(rig.renders.load(Ordering::SeqCst), 0);
    assert_eq!(rig.status(cx), format!("EO1: {SYNC_CANCELLED}"));
    assert!(!rig.state.read_with(cx, |s, _| s.busy()));
}

/// A second Sync while one runs is refused, not queued.
#[gpui_kit::test]
fn a_second_sync_while_one_runs_is_refused(cx: &mut TestAppContext) {
    let rig = Rig::new("eo1-twice", 1, cx);
    rig.link(cx).unwrap();
    rig.state.update(cx, |s, cx| s.sync_all(cx));
    let attempt = rig.state.read_with(cx, |s, _| s.running.as_ref().unwrap().attempt);
    rig.state.update(cx, |s, cx| s.sync_all(cx));
    assert_eq!(rig.status(cx), "An EO1 sync is already running.");
    assert_eq!(rig.state.read_with(cx, |s, _| s.running.as_ref().unwrap().attempt), attempt);
    work(cx);
}

// ── Send selection ────────────────────────────────────────────────────────────

/// Send selection writes the selected photos to the chosen EO1 album, unlinked: a later
/// sync of the links leaves them.
#[gpui_kit::test]
fn send_selection_writes_the_selection_unlinked(cx: &mut TestAppContext) {
    let rig = Rig::new("eo1-send", 2, cx);
    let view: Entity<SendDialog> = cx
        .update_window(rig.app.window(), |_, window, cx| {
            let view = cx.new(|cx| SendDialog::new(rig.state.clone(), window, cx));
            crate::modules::dialog::open("Send selection to EO1", 520., true, view.clone(), window, cx);
            view
        })
        .unwrap();
    work(cx);
    view.read_with(cx, |d, _| assert_eq!(d.snapshot.photos.len(), 2));
    let name: Entity<InputState> = view.read_with(cx, |d, _| d.name.clone());
    cx.update_window(rig.app.window(), |_, window, cx| {
        name.update(cx, |i, cx| i.set_value("Frame picks", window, cx));
        view.update(cx, |d, cx| d.submit(window, cx));
    })
    .unwrap();
    work(cx);
    assert_eq!(rig.files("Frame picks").len(), 2);
    assert_eq!(rig.status(cx), "EO1: Frame picks — 2 written");
    let unlinked: i64 = rig.app.state.catalog.lock().unwrap().as_ref().unwrap().conn()
        .query_row("SELECT COUNT(*) FROM eo1__files WHERE link_id IS NULL", [], |r| r.get(0))
        .unwrap();
    assert_eq!(unlinked, 2);
}

// ── Preferences ───────────────────────────────────────────────────────────────

/// Save validates, then stores into the catalog the settings came from.
#[gpui_kit::test]
fn save_validates_and_stores_the_settings(cx: &mut TestAppContext) {
    let rig = Rig::new("eo1-save", 0, cx);
    let folder = rig.folder.to_string_lossy().into_owned();
    let refused = rig.state.update(cx, |s, cx| s.save_settings(&folder, "", 1920, "79", cx));
    assert!(refused.unwrap_err().contains("80 to 95"));
    let refused = rig.state.update(cx, |s, cx| s.save_settings(&folder, "nas:8090", 1920, "85", cx));
    assert!(refused.unwrap_err().contains("http://"));
    rig.state.update(cx, |s, cx| s.save_settings(&folder, "http://192.168.1.13:8090/", 1920, "85", cx)).unwrap();
    work(cx);
    rig.state.read_with(cx, |s, _| {
        let st = s.settings.as_ref().unwrap();
        assert_eq!((st.server.as_deref(), st.long_edge, st.quality), (Some("http://192.168.1.13:8090"), 1920, 85));
    });
    assert_eq!(rig.status(cx), "EO1 settings saved");
}

/// Unlink asks delete-or-keep; Keep leaves the files on the share and the link gone.
#[gpui_kit::test]
fn unlink_keeps_or_deletes_the_files(cx: &mut TestAppContext) {
    let rig = Rig::new("eo1-unlink", 2, cx);
    rig.link(cx).unwrap();
    let link = rig.state.read_with(cx, |s, _| s.links[0].link.id);
    rig.state.update(cx, |s, cx| s.unlink(link, false, cx));
    work(cx);
    assert_eq!(rig.files("Christmas").len(), 2);
    assert_eq!(rig.status(cx), "EO1: unlinked, 2 files kept");
    assert!(rig.state.read_with(cx, |s, _| s.links.is_empty()));

    // Linked again (the kept files are unowned and at the same names: skipped, not
    // replaced), then unlinked deleting: only the new link's records go, so nothing.
    rig.link(cx).unwrap();
    let link = rig.state.read_with(cx, |s, _| s.links[0].link.id);
    rig.state.update(cx, |s, cx| s.unlink(link, true, cx));
    work(cx);
    assert_eq!(rig.status(cx), "EO1: unlinked, 0 files deleted");
    assert_eq!(rig.files("Christmas").len(), 2, "files it does not own are never deleted");
}

// ── Catalog switch ────────────────────────────────────────────────────────────

/// A switch to a catalog with colliding ids before `catalog:switched` reaches the UI: Sync,
/// Send, Save and Unlink are bound to the old catalog's identity and fail closed in core —
/// nothing is written to the share and the new catalog's settings are untouched. Once
/// delivered, the module forgets the old catalog's settings and links.
#[gpui_kit::test]
fn a_catalog_switch_fails_every_write_closed_with_and_without_delivery(cx: &mut TestAppContext) {
    let rig = Rig::new("eo1-switch", 2, cx);
    rig.link(cx).unwrap();
    let before = rig.files("Christmas");
    let link = rig.state.read_with(cx, |s, _| s.links[0].link.id);
    let (other, other_ids) = colliding_catalog(&rig.dir, "other", 2);
    assert_eq!(other_ids, rig.ids, "the ids collide");
    let album = other.create_album("Christmas").unwrap();
    other.add_photos_to_album(album, &other_ids).unwrap();
    let other_share = rig.dir.0.join("other-share");
    std::fs::create_dir_all(&other_share).unwrap();
    other.set_setting(KEY_FOLDER, &other_share.to_string_lossy()).unwrap();
    // The colliding catalog has a link with the same id, too.
    core_switch(&rig.app, other);
    let other_identity = chairphoto_core::app::catalog_identity(&rig.app.state).unwrap();
    let other_link = chairphoto_core::app::eo1::link_album(&rig.app.state, other_identity, Source::Album(album), "").unwrap().0;
    assert_eq!(other_link, link, "the link ids collide");

    // Not delivered: the state still holds the old catalog's identity.
    rig.state.update(cx, |s, cx| s.sync_all(cx));
    work(cx);
    assert!(rig.status(cx).contains("catalog"), "{}", rig.status(cx));
    let folder = rig.folder.to_string_lossy().into_owned();
    rig.state.update(cx, |s, cx| s.save_settings(&folder, "", 1920, "85", cx)).unwrap();
    work(cx);
    assert!(rig.status(cx).starts_with("EO1: could not save"), "{}", rig.status(cx));
    rig.state.update(cx, |s, cx| s.unlink(link, true, cx));
    work(cx);
    assert!(rig.status(cx).starts_with("EO1: could not unlink"), "{}", rig.status(cx));
    let from = rig.state.read_with(cx, |s, _| s.settings_from).unwrap();
    rig.state.update(cx, |s, cx| s.send(from, rig.ids.clone(), "Sent".into(), cx));
    work(cx);
    assert!(std::fs::read_dir(&other_share).unwrap().next().is_none(), "nothing reached the new catalog's share");
    assert_eq!(rig.files("Christmas"), before);
    assert!(rig.files("Sent").is_empty());
    rig.app.state.catalog.lock().unwrap().as_ref().unwrap().conn()
        .query_row("SELECT COUNT(*) FROM eo1__links", [], |r| r.get::<_, i64>(0))
        .map(|n| assert_eq!(n, 1, "the new catalog's link survived"))
        .unwrap();
    let stored = chairphoto_core::app::eo1::read_settings(rig.app.state.catalog.lock().unwrap().as_ref().unwrap()).unwrap();
    assert_eq!(stored.long_edge, 3840, "the new catalog's settings were not overwritten");

    // Delivered: the old catalog's settings and links are dropped and the new ones read.
    deliver_switch(&rig.app, cx);
    rig.state.read_with(cx, |s, _| {
        assert!(s.settings.is_none() && s.settings_from.is_none() && s.links.is_empty());
    });
    work(cx);
    rig.state.read_with(cx, |s, _| {
        assert_eq!(s.settings_from, Some(other_identity));
        assert_eq!(s.settings.as_ref().unwrap().folder.as_deref(), Some(other_share.as_path()));
    });
}

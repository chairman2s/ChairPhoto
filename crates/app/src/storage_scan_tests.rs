//! Headless tests of the import dialog's card scan (#272): the phase it shows, Cancel, and a
//! newer scan superseding an older one. Scan work runs on `Runner::manual` (see
//! `storage_tests`), so each test decides when the worker runs.

use super::storage_tests::{card, dialog, photo_count, switch_catalog_now, work};
use super::*;
use crate::storage::open::StorageDialog;
use chairphoto_core::app::CardScanProgress;
use chairphoto_core::scanner::CARD_SCAN_CANCELLED;
use std::sync::atomic::Ordering;

fn progress(app: &App, job: u64, phase: &str, done: usize, total: usize, cx: &mut TestAppContext) {
    app.state.send(CoreEvent::CardScanProgress(CardScanProgress { job, phase: phase.into(), done, total }));
    cx.run_until_parked();
}

fn open_panel(app: &App, cx: &mut TestAppContext) -> Entity<crate::storage::import_panel::ImportPanel> {
    click_menu_row(app, "import-menu", 0, "Import from card…", cx);
    let StorageDialog::ImportCard(panel) = dialog(app, cx) else { panic!("the import panel") };
    work(cx); // last source + library root
    panel
}

fn bench_line(app: &App, cx: &mut TestAppContext) -> Option<String> {
    app.wired.shell.read_with(cx, |s, _| s.jobs.bench_progress().map(|p| p.label))
}

/// The dialog shows the scan's phase and counts under the source field, the bench mirrors
/// them, a straggler of another job moves neither, and Cancel replaces the old disabled
/// "Scanning…": it ends the scan, trips the core's flag (the exiftool work stops), clears the
/// bench, and the worker's late result never shows.
#[gpui_kit::test]
fn the_dialog_shows_the_scans_phase_and_cancel_ends_it(cx: &mut TestAppContext) {
    let dir = TempDir::new("scan-progress");
    let app = start(cx);
    open_catalog(&app, &dir, cx);
    let source = card(&dir, 3).to_string_lossy().to_string();
    let panel = open_panel(&app, cx);

    panel.update(cx, |p, cx| p.scan(Some(source.clone()), cx));
    let job = panel.read_with(cx, |p, _| p.scan_job()).expect("the scan claimed a job");
    panel.read_with(cx, |p, _| {
        assert!(p.scanning);
        assert_eq!(p.scan_status().as_deref(), Some("Finding photos…"));
    });
    assert_eq!(app.wired.shell.read_with(cx, |s, _| s.jobs.card_scan_job), Some(job), "the bench follows the job");

    progress(&app, job, "finding", 1234, 0, cx);
    assert_eq!(panel.read_with(cx, |p, _| p.scan_status()).as_deref(), Some("Finding photos… 1,234 found"));
    progress(&app, job, "metadata", 120, 3497, cx);
    assert_eq!(panel.read_with(cx, |p, _| p.scan_status()).as_deref(), Some("Reading metadata 120 / 3,497"));
    assert_eq!(bench_line(&app, cx).as_deref(), Some("Reading metadata 120 / 3,497"));
    progress(&app, job, "checking", 0, 0, cx);
    assert_eq!(panel.read_with(cx, |p, _| p.scan_status()).as_deref(), Some("Checking against your library…"));

    // Another job's progress moves neither the dialog nor the bench.
    progress(&app, job + 50, "metadata", 7, 9, cx);
    assert_eq!(panel.read_with(cx, |p, _| p.scan_status()).as_deref(), Some("Checking against your library…"));
    assert_eq!(bench_line(&app, cx).as_deref(), Some("Checking against your library…"));

    // Cancel is on screen where "Scanning…" was, and ends the scan.
    let flag = app.state.jobs.card_scan.installed().unwrap();
    assert!(!flag.load(Ordering::Relaxed));
    click(&app, "import-scan-cancel", cx);
    assert!(flag.load(Ordering::Relaxed), "the core's flag is tripped: the exiftool work stops");
    panel.read_with(cx, |p, _| {
        assert!(!p.scanning);
        assert_eq!(p.scan_status(), None);
    });
    assert_eq!(app.wired.shell.read_with(cx, |s, _| s.jobs.card_scan_job), None);
    assert_eq!(bench_line(&app, cx), None, "the bench cleared");
    progress(&app, job, "metadata", 200, 3497, cx);
    assert_eq!(bench_line(&app, cx), None, "a straggler of the cancelled scan put the bench back");

    // The queued worker finds its claim tripped, and what it returns is not shown.
    work(cx);
    panel.read_with(cx, |p, _| {
        assert!(p.cards.is_none(), "a cancelled scan lists nothing");
        assert!(p.error.is_none(), "and says nothing: the user cancelled it");
        assert!(!p.scanning);
    });
}

/// A newer scan supersedes the older one: the older claim is tripped, the older worker stops
/// without a listing, and only the newer scan's result shows.
#[gpui_kit::test]
fn a_newer_scan_supersedes_the_older_and_only_its_result_shows(cx: &mut TestAppContext) {
    let dir = TempDir::new("scan-newer");
    let app = start(cx);
    open_catalog(&app, &dir, cx);
    let source = card(&dir, 3).to_string_lossy().to_string();
    let panel = open_panel(&app, cx);

    panel.update(cx, |p, cx| p.scan(Some(source.clone()), cx));
    let older = panel.read_with(cx, |p, _| p.scan_claim()).unwrap();
    panel.update(cx, |p, cx| p.scan(Some(source.clone()), cx));
    let newer = panel.read_with(cx, |p, _| p.scan_claim()).unwrap();
    assert!(older.abort.load(Ordering::Relaxed), "starting the newer scan tripped the older");
    assert!(!newer.abort.load(Ordering::Relaxed));
    assert!(newer.job > older.job);

    // The older job's progress is a straggler.
    progress(&app, older.job, "metadata", 1, 3, cx);
    assert_eq!(panel.read_with(cx, |p, _| p.scan_status()).as_deref(), Some("Finding photos…"));
    assert_eq!(bench_line(&app, cx).as_deref(), Some("Finding photos…"));

    // The older worker finds its claim tripped and returns no listing; the newer lists the card.
    let older_result =
        chairphoto_core::app::scans::list_card_photos_claimed(&app.state, &older, std::path::Path::new(&source));
    assert_eq!(older_result.unwrap_err(), CARD_SCAN_CANCELLED, "the superseded scan returns no listing");
    work(cx);
    panel.read_with(cx, |p, _| {
        assert_eq!(p.cards.as_ref().map(Vec::len), Some(3), "the newer scan's result");
        assert!(!p.scanning && p.error.is_none());
    });
    assert_eq!(bench_line(&app, cx), None);
}

// --- a listing belongs to the catalog it was made against (#272 review M2) ---------------

/// A card of two photos listed in a fresh panel, both selected.
fn listed_panel(
    app: &App,
    dir: &TempDir,
    cx: &mut TestAppContext,
) -> Entity<crate::storage::import_panel::ImportPanel> {
    let source = card(dir, 2).to_string_lossy().to_string();
    let panel = open_panel(app, cx);
    panel.update(cx, |p, cx| p.scan(Some(source), cx));
    work(cx);
    panel.read_with(cx, |p, _| {
        assert_eq!(p.cards.as_ref().map(Vec::len), Some(2));
        assert_eq!(p.selected.len(), 2);
    });
    panel
}

/// **Forced interleaving, `catalog:switched` delivered.** The catalog is switched after the
/// card was listed: the listing's flags are the left catalog's, so the dialog drops the
/// listing and the selection, and Import hands nothing off.
#[gpui_kit::test]
fn a_switch_drops_the_listing_and_nothing_is_imported_into_the_new_catalog(cx: &mut TestAppContext) {
    let dir = TempDir::new("scan-switch");
    let app = start(cx);
    open_catalog(&app, &dir, cx);
    let panel = listed_panel(&app, &dir, cx);

    switch_catalog_now(&app, &dir, cx); // delivers catalog:switched
    panel.read_with(cx, |p, _| {
        assert!(p.cards.is_none() && p.selected.is_empty(), "the left catalog's listing is gone");
    });
    panel.update(cx, |p, cx| p.run(cx));
    work(cx);
    app.wired.storage.read_with(cx, |s, _| assert!(s.import.is_none(), "no import was started"));
    assert_eq!(photo_count(&app), 0, "nothing landed in the new catalog");
}

/// **Forced interleaving, `catalog:switched` not yet delivered** (the swap publishes the new
/// catalog before the event reaches the UI). The listing is still on screen, but Import checks
/// the catalog it was listed against and fails closed: no import, the listing dropped, the
/// message says why.
#[gpui_kit::test]
fn an_import_from_a_listing_of_another_catalog_fails_closed_before_the_switch_arrives(cx: &mut TestAppContext) {
    let dir = TempDir::new("scan-swap");
    let app = start(cx);
    open_catalog(&app, &dir, cx);
    let panel = listed_panel(&app, &dir, cx);

    let root = dir.0.join("other-root");
    std::fs::create_dir_all(&root).unwrap();
    let other = Catalog::open(&dir.0.join("other.chairphoto"), &root).unwrap();
    *app.state.catalog.lock().unwrap() = Some(other);

    panel.update(cx, |p, cx| p.run(cx));
    work(cx);
    panel.read_with(cx, |p, _| {
        assert!(p.error.as_deref().is_some_and(|e| e.starts_with(chairphoto_core::app::CATALOG_CHANGED)), "{:?}", p.error);
        assert!(p.cards.is_none() && p.selected.is_empty());
    });
    app.wired.storage.read_with(cx, |s, _| assert!(s.import.is_none(), "no import was started"));
    assert_eq!(photo_count(&app), 0, "nothing landed in the new catalog");
    assert_eq!(app.wired.shell.read_with(cx, |s, _| s.jobs.import_job), None);
}

/// A scan the panel drops by any route trips its own claim, so the core stops reading: here a
/// switch with the scan still running.
#[gpui_kit::test]
fn a_switch_during_a_scan_trips_its_claim(cx: &mut TestAppContext) {
    let dir = TempDir::new("scan-switch-running");
    let app = start(cx);
    open_catalog(&app, &dir, cx);
    let source = card(&dir, 2).to_string_lossy().to_string();
    let panel = open_panel(&app, cx);
    panel.update(cx, |p, cx| p.scan(Some(source), cx));
    let claim = panel.read_with(cx, |p, _| p.scan_claim()).unwrap();
    app.wired.storage.update(cx, |s, cx| s.on_core_event(&CoreEvent::CatalogSwitched("other".into()), cx));
    assert!(claim.abort.load(Ordering::Relaxed), "the dialog tripped the scan it dropped");
    panel.read_with(cx, |p, _| assert!(!p.scanning && p.scan_status().is_none()));
}

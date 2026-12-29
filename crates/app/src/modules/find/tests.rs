//! Headless tests of the module through `run`'s real wiring: `/` from the Library, the taps,
//! the keys, opening what was found, and a catalog switch in the middle of all of it. The
//! arithmetic runs on the test's own [`Runner`], a step at a time.

use super::{Finder, Loading, FIND_ID, FIND_VIEW_ID};
use crate::modules::ModuleRegistry;
use crate::shell::state::Surface;
use crate::storage::Runner;
use crate::tests::{click, colliding_catalog, core_switch, deliver_switch, open_catalog_with_photos, press, start, status, App, TempDir};
use chairphoto_core::catalog::Catalog;
use chairphoto_core::find::search::Chance;
use chairphoto_core::plugins::smarttags::store::{embedding_to_blob, ensure_schema, upsert_embedding};
use chairphoto_model::find::{Mark, FEW, MANY};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, SharedString, TestAppContext};

/// Vectors for photos `ids`, in groups of ten that look alike, taken a day apart per group.
fn give_vectors(catalog: &Catalog, ids: &[i64]) {
    ensure_schema(catalog.conn()).unwrap();
    let mut chance = Chance::new(4);
    let mut middle = [0f32; 16];
    for (i, &id) in ids.iter().enumerate() {
        if i % 10 == 0 {
            middle.iter_mut().for_each(|m| *m = chance.unit() as f32 - 0.5);
        }
        let vector: Vec<f32> = middle.iter().map(|m| m + 0.2 * (chance.unit() as f32 - 0.5)).collect();
        upsert_embedding(catalog.conn(), id, &embedding_to_blob(&vector)).unwrap();
        let taken = format!("20{:02}-{:02}-{:02}T10:00:00", 10 + i / 30, i / 10 % 12 + 1, i / 10 % 28 + 1);
        catalog.conn().execute("UPDATE photos SET capture_time = ?1 WHERE id = ?2", (&taken, id)).unwrap();
    }
}


/// The app over a catalog of `n` photos, the first `with` of them with vectors, the module on.
fn app(dir: &TempDir, n: usize, with: usize, cx: &mut TestAppContext) -> (App, Vec<i64>) {
    let app = start(cx);
    let ids = open_catalog_with_photos(&app, dir, n, cx);
    if with > 0 {
        give_vectors(app.state.catalog.lock().unwrap().as_ref().unwrap(), &ids[..with]);
    }
    settle(cx);
    cx.update(|cx| ModuleRegistry::enable(&app.wired.modules, FIND_ID, cx));
    settle(cx);
    (app, ids)
}

/// Run the queued work, and what it leads to, until there is none.
fn settle(cx: &mut TestAppContext) {
    loop {
        cx.run_until_parked();
        if cx.update(|cx| Runner::get(cx)).run_pending() == 0 {
            break;
        }
    }
}

fn finder(app: &App, cx: &mut TestAppContext) -> Entity<Finder> {
    let view = cx
        .update_window(app.window(), |_, window, cx| {
            let registry = app.wired.modules.clone();
            ModuleRegistry::main_view(&registry, FIND_VIEW_ID, window, cx).expect("the module is on")
        })
        .unwrap();
    let view = view.view.downcast::<super::view::FindView>().expect("a FindView");
    view.read_with(cx, |v, _| v.finder().clone())
}

/// Press `/` and let the first photos come.
fn open(app: &App, cx: &mut TestAppContext) -> Entity<Finder> {
    press(app, "/", cx);
    settle(cx);
    finder(app, cx)
}

fn key(app: &App, key: &str, cx: &mut TestAppContext) {
    press(app, key, cx);
    settle(cx);
}

fn surface(app: &App, cx: &mut TestAppContext) -> Surface {
    app.wired.shell.read_with(cx, |s, _| s.surface.clone())
}

fn has(app: &App, id: impl Into<SharedString>, cx: &mut TestAppContext) -> bool {
    let id = id.into();
    cx.update_window(app.window(), |_, window, cx| {
        window.render_frame(cx);
        window.try_find(id).is_some()
    })
    .unwrap()
}

fn shown(finder: &Entity<Finder>, cx: &mut TestAppContext) -> Vec<usize> {
    finder.read_with(cx, |f, _| f.session().unwrap().now().unwrap().round.shown.clone())
}

fn marks(finder: &Entity<Finder>, cx: &mut TestAppContext) -> Vec<(usize, Mark)> {
    finder.read_with(cx, |f, _| f.session().unwrap().now().unwrap().marks.iter().map(|(&t, &m)| (t, m)).collect())
}

fn steps(finder: &Entity<Finder>, cx: &mut TestAppContext) -> usize {
    finder.read_with(cx, |f, _| f.session().unwrap().trail().len())
}

// --- a search ----------------------------------------------------------------------------------

#[gpui_kit::test]
fn a_whole_search_by_keyboard(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-keys");
    let (app, ids) = app(&dir, 310, 300, cx);
    let finder = open(&app, cx);
    assert_eq!(surface(&app, cx), Surface::Module(FIND_VIEW_ID.into()));
    assert_eq!(shown(&finder, cx).len(), MANY);
    assert!(has(&app, "find-without", cx), "ten photos have no vector, and the view says so");

    key(&app, "enter", cx);
    assert_eq!(steps(&finder, cx), 1, "nothing is marked: Enter does nothing");
    key(&app, "right", cx);
    key(&app, "down", cx);
    key(&app, "space", cx);
    key(&app, "left", cx);
    key(&app, "x", cx);
    assert_eq!(marks(&finder, cx), [(6, Mark::Wrong), (7, Mark::Closer)]);
    key(&app, "enter", cx);
    assert_eq!(steps(&finder, cx), 2);
    key(&app, "n", cx);
    assert_eq!(steps(&finder, cx), 3);
    key(&app, "backspace", cx);
    key(&app, "backspace", cx);
    assert_eq!(steps(&finder, cx), 1);
    assert_eq!(marks(&finder, cx).len(), 2, "the marks are as they were");

    key(&app, "f", cx);
    assert!(has(&app, "find-found", cx));
    let row = finder.read_with(cx, |f, _| f.session().unwrap().found().unwrap());
    key(&app, "enter", cx);
    assert_eq!(surface(&app, cx), Surface::Library);
    let (active, loupe) = app.wired.shell.read_with(cx, |s, _| (s.library.selection().active_id, s.loupe_open));
    assert_eq!((active, loupe), (Some(ids[row]), true), "the photo is open in the loupe");
}

#[gpui_kit::test]
fn a_search_by_mouse(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-mouse");
    let (app, _) = app(&dir, 300, 300, cx);
    let finder = open(&app, cx);
    click(&app, "find-size-12", cx);
    settle(cx);
    assert_eq!(shown(&finder, cx).len(), FEW);
    click(&app, "find-tile-4", cx);
    settle(cx);
    click(&app, "find-tile-5", cx);
    settle(cx);
    click(&app, "find-tile-5", cx);
    settle(cx);
    assert_eq!(marks(&finder, cx), [(4, Mark::Closer)]);
    click(&app, "find-next", cx);
    settle(cx);
    assert_eq!(steps(&finder, cx), 2);
    click(&app, "find-round-0", cx);
    settle(cx);
    assert_eq!(steps(&finder, cx), 1);
    click(&app, "find-year-2013", cx);
    settle(cx);
    let left = finder.read_with(cx, |f, _| f.session().unwrap().now().unwrap().round.outlook.possible.len());
    assert!((1..=30).contains(&left), "only 2013: {left}");
    click(&app, "find-said-0", cx);
    settle(cx);
    assert!(finder.read_with(cx, |f, _| f.session().unwrap().conditions().is_empty()), "taken back");
}

#[gpui_kit::test]
fn leaving_and_coming_back_goes_on_with_the_search(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-return");
    let (app, _) = app(&dir, 100, 100, cx);
    let finder = open(&app, cx);
    key(&app, "space", cx);
    key(&app, "enter", cx);
    let before = shown(&finder, cx);
    key(&app, "escape", cx);
    assert_eq!(surface(&app, cx), Surface::Library);
    key(&app, "home", cx);
    assert!(app.wired.shell.read_with(cx, |s, _| s.library.selection().active_id.is_some()), "the grid has its keys back");
    key(&app, "/", cx);
    assert_eq!((steps(&finder, cx), shown(&finder, cx)), (2, before));
    key(&app, "space", cx);
    assert_eq!(marks(&finder, cx).len(), 1, "and the keys work at once");
}

#[gpui_kit::test]
fn what_is_in_play_goes_to_the_grid_and_a_chip_takes_it_away(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-grid");
    let (app, ids) = app(&dir, 300, 300, cx);
    let finder = open(&app, cx);
    click(&app, "find-year-2010", cx);
    settle(cx);
    click(&app, "find-show-all", cx);
    settle(cx);
    assert_eq!(surface(&app, cx), Surface::Library);
    let rows = |cx: &mut TestAppContext| app.wired.shell.read_with(cx, |s, _| s.library.photos().iter().map(|p| p.id).collect::<Vec<_>>());
    assert_eq!(rows(cx), ids[..30], "2010, by date");
    click(&app, "chip-only", cx);
    settle(cx);
    assert_eq!(rows(cx).len(), 300);
    // The day of a found photo: a group of ten.
    key(&app, "/", cx);
    key(&app, "f", cx);
    let row = finder.read_with(cx, |f, _| f.session().unwrap().found().unwrap());
    click(&app, "find-day", cx);
    settle(cx);
    assert_eq!(rows(cx), ids[row / 10 * 10..row / 10 * 10 + 10]);
}

/// The list of found photos is a filter among the others: the search box narrows it, marks are
/// set and undone on it, and each chip takes its own off.
#[gpui_kit::test]
fn the_list_of_found_photos_goes_with_search_and_undo(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-combined");
    let (app, ids) = app(&dir, 300, 300, cx);
    let rows = |cx: &mut TestAppContext| app.wired.shell.read_with(cx, |s, _| s.library.photos().iter().map(|p| p.id).collect::<Vec<_>>());
    let search = |cx: &mut TestAppContext| app.wired.shell.read_with(cx, |s, _| s.library.scope().search.clone());
    let write = |text: &str, cx: &mut TestAppContext| {
        press(&app, "ctrl-f", cx);
        text.chars().for_each(|c| press(&app, &c.to_string(), cx));
        cx.executor().advance_clock(crate::shell::find::SEARCH_DEBOUNCE);
        settle(cx);
    };
    // A slash is a slash in the search box.
    write("p1/2", cx);
    assert_eq!((search(cx).as_str(), surface(&app, cx)), ("p1/2", Surface::Library));

    // The list is handed over whole: what was searched for before goes.
    key(&app, "enter", cx);
    open(&app, cx);
    click(&app, "find-year-2010", cx);
    settle(cx);
    click(&app, "find-show-all", cx);
    settle(cx);
    assert_eq!(rows(cx), ids[..30]);
    let typed = app.wired.root.clone().unwrap().read_with(cx, |r, cx| r.find.input.read(cx).value().to_string());
    assert_eq!((search(cx), typed), (String::new(), String::new()));

    // Searching within it, and marking what that finds.
    write("p12.", cx);
    assert_eq!(rows(cx), [ids[12]]);
    key(&app, "enter", cx);
    key(&app, "home", cx);
    key(&app, "3", cx);
    let rating = |id: i64| app.state.catalog.lock().unwrap().as_ref().unwrap().get_photo(id).unwrap().rating;
    assert_eq!(rating(ids[12]), 3);
    key(&app, "ctrl-z", cx);
    assert_eq!((rating(ids[12]), rows(cx)), (0, vec![ids[12]]), "undone, and the list and the search stay");
    click(&app, "chip-search", cx);
    settle(cx);
    assert_eq!(rows(cx), ids[..30], "the list is still there");
    click(&app, "chip-only", cx);
    settle(cx);
    assert_eq!(rows(cx).len(), 300);
}

// --- nothing to search ---------------------------------------------------------------------------

#[gpui_kit::test]
fn without_vectors_it_says_what_to_turn_on(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-none");
    let (app, _) = app(&dir, 5, 0, cx);
    let finder = open(&app, cx);
    assert!(has(&app, "find-none-ready", cx));
    assert!(finder.read_with(cx, |f, _| f.session().is_none()));
    // The index ran meanwhile.
    let ids: Vec<i64> = (1..=5).collect();
    give_vectors(app.state.catalog.lock().unwrap().as_ref().unwrap(), &ids);
    click(&app, "find-retry", cx);
    settle(cx);
    assert_eq!(shown(&finder, cx).len(), 5);
}

#[gpui_kit::test]
fn the_view_is_there_before_the_photos_are_read(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-loading");
    let (app, _) = app(&dir, 30, 30, cx);
    press(&app, "/", cx);
    assert!(has(&app, "find-loading", cx), "nothing has been read yet");
    key(&app, "space", cx);
    let finder = finder(&app, cx);
    assert_eq!(shown(&finder, cx).len(), MANY);
}

#[gpui_kit::test]
fn with_the_module_off_the_key_says_so(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-off");
    let app = start(cx);
    open_catalog_with_photos(&app, &dir, 2, cx);
    settle(cx);
    press(&app, "/", cx);
    assert_eq!(surface(&app, cx), Surface::Library);
    assert!(status(&app, cx).contains("Preferences → Modules"), "{}", status(&app, cx));
}

#[gpui_kit::test]
fn turning_the_module_off_ends_a_load(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-unload");
    let (app, _) = app(&dir, 30, 30, cx);
    press(&app, "/", cx);
    let finder = finder(&app, cx);
    cx.update(|cx| ModuleRegistry::disable(&app.wired.modules, FIND_ID, cx));
    settle(cx);
    assert_eq!(surface(&app, cx), Surface::Library);
    assert!(finder.read_with(cx, |f, _| f.session().is_none() && f.library().is_none() && f.loading == Loading::No));
}

// --- the catalog moves on during a search ------------------------------------------------------------

fn sql(app: &App, text: &str) {
    app.state.catalog.lock().unwrap().as_ref().unwrap().conn().execute_batch(text).unwrap();
}

/// The day is the catalog's, not the search's: photos Smart Tagging has not looked at are on it.
#[gpui_kit::test]
fn the_whole_day_has_the_photos_without_a_vector_too(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-day");
    let (app, ids) = app(&dir, 330, 300, cx);
    for group in 0..30 {
        let (alike, without) = (ids[group * 10], ids[300 + group]);
        sql(&app, &format!("UPDATE photos SET capture_time = (SELECT substr(capture_time, 1, 11) || '23:59:59' FROM photos WHERE id = {alike}) WHERE id = {without}"));
    }
    let finder = open(&app, cx);
    key(&app, "f", cx);
    let group = finder.read_with(cx, |f, _| f.session().unwrap().found().unwrap()) / 10;
    click(&app, "find-day", cx);
    settle(cx);
    let rows: Vec<i64> = app.wired.shell.read_with(cx, |s, _| s.library.photos().iter().map(|p| p.id).collect());
    let day: Vec<i64> = ids[group * 10..group * 10 + 10].iter().copied().chain([ids[300 + group]]).collect();
    assert_eq!(rows, day);
}

#[gpui_kit::test]
fn a_photo_trashed_since_it_was_found_is_refused_aloud(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-trashed");
    let (app, ids) = app(&dir, 100, 100, cx);
    let finder = open(&app, cx);
    key(&app, "f", cx);
    let id = ids[finder.read_with(cx, |f, _| f.session().unwrap().found().unwrap())];
    sql(&app, &format!("UPDATE photos SET trashed_at = 1 WHERE id = {id}"));
    key(&app, "enter", cx);
    assert_eq!(surface(&app, cx), Surface::Module(FIND_VIEW_ID.into()), "the search stays");
    assert!(status(&app, cx).contains("trash"), "{}", status(&app, cx));
    // Taken out of the trash later: no loupe springs open.
    sql(&app, &format!("UPDATE photos SET trashed_at = NULL WHERE id = {id}"));
    key(&app, "escape", cx);
    app.wired.shell.update(cx, |s, cx| s.refresh_rows(cx));
    settle(cx);
    assert!(!app.wired.shell.read_with(cx, |s, _| s.loupe_open));
}

/// Changing the library folder opens the same catalog anew: another identity, and no
/// `catalog:switched`.
#[gpui_kit::test]
fn a_changed_library_folder_starts_a_search_that_works(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-reroot");
    let (app, _) = app(&dir, 100, 100, cx);
    let now = |app: &App| chairphoto_core::app::catalog_identity(&app.state).unwrap();
    let reroot = |to: &str| chairphoto_core::app::catalogs::reroot_open_catalog_as(&app.state, now(&app), dir.0.join(to)).unwrap();
    let finder = open(&app, cx);

    // While the Library is up.
    key(&app, "escape", cx);
    reroot("one");
    key(&app, "/", cx);
    assert_eq!(finder.read_with(cx, |f, _| f.catalog()), Some(now(&app)), "coming back");
    assert_eq!(shown(&finder, cx).len(), MANY);

    // Under the view, with nobody telling: the refused action finds out.
    reroot("two");
    key(&app, "f", cx);
    assert!(status(&app, cx).contains("opened again"), "{}", status(&app, cx));
    assert_eq!(finder.read_with(cx, |f, _| f.catalog()), Some(now(&app)), "a refused action");
    key(&app, "f", cx);
    key(&app, "enter", cx);
    assert!(app.wired.shell.read_with(cx, |s, _| s.loupe_open), "and the photo opens");

    // Under the view, and Preferences tells the app.
    key(&app, "/", cx);
    reroot("three");
    app.wired.model.update(cx, |m, cx| m.refresh(cx));
    settle(cx);
    assert_eq!(finder.read_with(cx, |f, _| f.catalog()), Some(now(&app)), "told of a change");
}

// --- a catalog switch ------------------------------------------------------------------------------

/// Another catalog with the same ids is open, and nobody has told the view: what it shows
/// must not lead to the other catalog's photos.
#[gpui_kit::test]
fn a_switch_not_yet_announced_opens_nothing(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-switch");
    let (app, _) = app(&dir, 100, 100, cx);
    let finder = open(&app, cx);
    key(&app, "f", cx);
    let was = finder.read_with(cx, |f, _| f.catalog());
    let (other, ids) = colliding_catalog(&dir, "other", 100);
    give_vectors(&other, &ids);
    core_switch(&app, other);

    click(&app, "find-day", cx);
    settle(cx);
    assert_eq!(surface(&app, cx), Surface::Module(FIND_VIEW_ID.into()), "no grid of the other catalog's photos");
    assert_eq!(app.wired.shell.read_with(cx, |s, _| s.library.scope().only.clone()), None);
    assert!(finder.read_with(cx, |f, _| f.found().is_none()));
    assert!(status(&app, cx).contains("a new search"), "{}", status(&app, cx));
    assert_ne!(finder.read_with(cx, |f, _| f.catalog()), was, "of the catalog that is open");

    deliver_switch(&app, cx);
    settle(cx);
    assert!(finder.read_with(cx, |f, _| f.session().is_none() && f.library().is_none()));
    // The other catalog has a set of enabled modules of its own.
    cx.update(|cx| ModuleRegistry::enable(&app.wired.modules, FIND_ID, cx));
    settle(cx);
    let finder = open(&app, cx);
    let (now, open) = (finder.read_with(cx, |f, _| f.catalog()), chairphoto_core::app::with_catalog_identified(&app.state, |_| Ok(())).unwrap().0);
    assert_eq!(now, Some(open), "a new search is the new catalog's");
}

/// The switch happens while the library loads and while photos are being worked out: neither
/// lands afterwards.
#[gpui_kit::test]
fn nothing_started_before_a_switch_lands_after_it(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-late");
    let (app, _) = app(&dir, 100, 100, cx);
    press(&app, "/", cx);
    let finder = finder(&app, cx);
    let (other, ids) = colliding_catalog(&dir, "other", 100);
    give_vectors(&other, &ids);
    core_switch(&app, other);
    deliver_switch(&app, cx);
    settle(cx);
    assert!(finder.read_with(cx, |f, _| f.session().is_none() && f.library().is_none()), "the load");

    cx.update(|cx| ModuleRegistry::enable(&app.wired.modules, FIND_ID, cx));
    settle(cx);
    let finder = open(&app, cx);
    press(&app, "space", cx);
    press(&app, "enter", cx);
    let (third, _) = colliding_catalog(&dir, "third", 100);
    core_switch(&app, third);
    deliver_switch(&app, cx);
    settle(cx);
    assert!(finder.read_with(cx, |f, _| f.session().is_none()), "the next photos");
}

/// A photo that was found before the switch: Enter afterwards, unannounced, must not select
/// the other catalog's photo of the same id.
#[gpui_kit::test]
fn a_photo_found_before_an_unannounced_switch_is_not_opened_as_another(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-stale-open");
    let (app, _) = app(&dir, 50, 50, cx);
    open(&app, cx);
    key(&app, "f", cx);
    let (other, _) = colliding_catalog(&dir, "other", 50);
    core_switch(&app, other);
    key(&app, "enter", cx);
    let shown = app.wired.shell.read_with(cx, |s, _| s.library.selection().active.map(|p| p.path.clone()));
    assert!(!shown.is_some_and(|p| p.contains("other")), "the other catalog's photo was opened as the one found");
}

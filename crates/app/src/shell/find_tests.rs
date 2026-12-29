//! Headless tests of finding photos: the search box, stars, dates, their chips and the empty
//! grid, through the real wiring.

use crate::shell::find::SEARCH_DEBOUNCE;
use crate::tests::{click, colliding_catalog, core_switch, deliver_switch, open_catalog_with_photos, press, start, status, App, TempDir};
use chairphoto_core::catalog::CullingFilter;
use gpui_kit::component::input::InputState;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext};

fn search_input(app: &App, cx: &mut TestAppContext) -> Entity<InputState> {
    app.wired.root.clone().unwrap().read_with(cx, |r, _| r.find.input.clone())
}

/// Ctrl+F, then the text key by key.
fn type_search(app: &App, text: &str, cx: &mut TestAppContext) {
    press(app, "ctrl-f", cx);
    for c in text.chars() {
        press(app, &c.to_string(), cx);
    }
}

fn pause(cx: &mut TestAppContext) {
    cx.executor().advance_clock(SEARCH_DEBOUNCE);
    cx.run_until_parked();
}

fn rows(app: &App, cx: &mut TestAppContext) -> Vec<i64> {
    app.wired.shell.read_with(cx, |s, _| s.library.photos().iter().map(|p| p.id).collect())
}

fn text_of(app: &App, id: &'static str, cx: &mut TestAppContext) -> Option<String> {
    cx.update_window(app.window(), |_, window, cx| {
        window.render_frame(cx);
        window.try_find(id).map(|e| e.label().unwrap_or_default().to_string())
    })
    .unwrap()
}

#[gpui_kit::test]
fn typing_in_the_box_finds_photos_and_its_keys_mark_nothing(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-type");
    let app = start(cx);
    let ids = open_catalog_with_photos(&app, &dir, 3, cx);
    app.wired.shell.update(cx, |s, cx| s.select_with(cx, |l| l.select_single(ids[0])));
    type_search(&app, "p1", cx);
    assert_eq!(rows(&app, cx), ids, "not while typing");
    pause(cx);
    assert_eq!(rows(&app, cx), [ids[1]]);
    let first = app.state.catalog.lock().unwrap().as_ref().unwrap().get_photo(ids[0]).unwrap();
    assert_eq!((first.rating, first.pick_state), (0, chairphoto_core::catalog::PickState::None), "p and 1 were typed");

    // Enter gives the grid its keys back; the chip and the box go together.
    press(&app, "enter", cx);
    press(&app, "home", cx);
    press(&app, "3", cx);
    assert_eq!(app.state.catalog.lock().unwrap().as_ref().unwrap().get_photo(ids[1]).unwrap().rating, 3);
    click(&app, "chip-search", cx);
    assert_eq!(rows(&app, cx), ids);
    assert_eq!(search_input(&app, cx).read_with(cx, |i, _| i.value().to_string()), "");

    // Escape empties the box at once.
    type_search(&app, "p2", cx);
    pause(cx);
    assert_eq!(rows(&app, cx), [ids[2]]);
    press(&app, "escape", cx);
    assert_eq!(rows(&app, cx), ids);
}

#[gpui_kit::test]
fn an_empty_result_says_what_was_searched_for(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-empty");
    let app = start(cx);
    open_catalog_with_photos(&app, &dir, 2, cx);
    click(&app, "filter-Picks", cx);
    type_search(&app, "owl", cx);
    pause(cx);
    let said = text_of(&app, "grid-empty", cx).unwrap();
    assert!(said.starts_with("No photos match Search: owl · Picks."), "{said}");
}

/// The search has been asked for and its photos are not here yet: the photos on screen are the
/// old ones, so neither a mark nor a cull session acts on them.
#[gpui_kit::test]
fn nothing_acts_on_the_photos_before_a_search(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-stale");
    let app = start(cx);
    let ids = open_catalog_with_photos(&app, &dir, 3, cx);
    let ratings = |app: &App| {
        let g = app.state.catalog.lock().unwrap();
        ids.iter().map(|&i| g.as_ref().unwrap().get_photo(i).unwrap().rating).collect::<Vec<_>>()
    };
    app.wired.shell.update(cx, |s, cx| s.select_with(cx, |l| l.select_all()));
    // Each key's own effects run; nothing in the background does.
    let at_once = |keys: &[&str], cx: &mut TestAppContext| {
        for key in keys {
            cx.update_window(app.window(), |_, window, cx| {
                window.render_frame(cx);
                window.press(key, cx);
            })
            .unwrap();
        }
    };
    type_search(&app, "p1", cx);
    at_once(&["enter", "4"], cx);
    assert_eq!(status(&app, cx), "Still finding photos. Try again when they are shown.");
    cx.run_until_parked();
    assert_eq!((rows(&app, cx), ratings(&app)), (vec![ids[1]], vec![0, 0, 0]));

    click(&app, "chip-search", cx);
    type_search(&app, "p2", cx);
    at_once(&["enter"], cx);
    cx.update_window(app.window(), |_, window, cx| window.dispatch_action(Box::new(crate::shell::actions::StartCullSession), cx)).unwrap();
    cx.run_until_parked();
    assert!(app.wired.root.clone().unwrap().read_with(cx, |r, _| r.cull().is_none()), "no session over the old photos");

    // They are here: both work.
    app.wired.shell.update(cx, |s, cx| s.select_with(cx, |l| l.select_all()));
    press(&app, "3", cx);
    assert_eq!(ratings(&app), [0, 0, 3]);
}

/// Stars and dates come from the filter menu; all of them combine, each with its own chip.
#[gpui_kit::test]
fn stars_dates_and_words_combine_and_each_chip_takes_its_own_off(cx: &mut TestAppContext) {
    let dir = TempDir::new("find-combine");
    let app = start(cx);
    let ids = open_catalog_with_photos(&app, &dir, 4, cx);
    for (i, &id) in ids.iter().enumerate() {
        app.state.catalog.lock().unwrap().as_ref().unwrap().set_culling(id, Some(i as i64), None, None).unwrap();
    }
    app.wired.shell.update(cx, |s, cx| s.update_scope(cx, |l| l.set_min_rating(2)));
    cx.run_until_parked();
    assert_eq!(rows(&app, cx), ids[2..]);
    type_search(&app, "p3", cx);
    pause(cx);
    assert_eq!(rows(&app, cx), ids[3..]);

    // The dates' dialog: focused, wrong dates said, the right ones applied by Enter.
    let root = app.wired.root.clone().unwrap();
    cx.update_window(app.window(), |_, window, cx| root.update(cx, |r, cx| r.open_date_filter(window, cx))).unwrap();
    cx.run_until_parked();
    for c in "2199-02-30".chars() {
        press(&app, &c.to_string(), cx);
    }
    press(&app, "enter", cx);
    assert!(text_of(&app, "date-error", cx).is_some(), "30 February");
    assert_eq!(app.wired.shell.read_with(cx, |s, _| s.library.scope().dates.clone()), (None, None));
    press(&app, "backspace", cx);
    press(&app, "backspace", cx);
    press(&app, "1", cx);
    press(&app, "enter", cx);
    let from = app.wired.shell.read_with(cx, |s, _| s.library.scope().dates.clone());
    assert_eq!(from, (Some("2199-02-01".into()), None), "a one-digit day is padded");
    assert_eq!(rows(&app, cx), [] as [i64; 0]);

    click(&app, "chip-dates", cx);
    assert_eq!(rows(&app, cx), ids[3..]);
    click(&app, "chip-search", cx);
    assert_eq!(rows(&app, cx), ids[2..]);
    click(&app, "chip-stars", cx);
    assert_eq!(rows(&app, cx), ids);
    assert_eq!(app.wired.shell.read_with(cx, |s, _| s.library.scope().filter), CullingFilter::All);
}

/// A switch forgets the search, typed or run: the new catalog opens on all its photos.
#[gpui_kit::test]
fn a_catalog_switch_empties_the_box(cx: &mut TestAppContext) {
    for searched in [true, false] {
        let dir = TempDir::new("find-switch");
        let app = start(cx);
        open_catalog_with_photos(&app, &dir, 3, cx);
        let (b, _) = colliding_catalog(&dir, "b", 3);
        type_search(&app, "p1", cx);
        if searched {
            pause(cx);
        }
        core_switch(&app, b);
        deliver_switch(&app, cx);
        pause(cx);
        assert_eq!(search_input(&app, cx).read_with(cx, |i, _| i.value().to_string()), "", "searched: {searched}");
        assert_eq!(rows(&app, cx).len(), 3);
    }
}

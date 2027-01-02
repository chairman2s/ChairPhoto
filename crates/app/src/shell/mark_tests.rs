//! Headless tests of the bench's "Marking …" line and of undoing marks, wherever photos are
//! culled, through the real wiring (`start` → `wire` → the main window).

use crate::loupe::cull::CullView;
use crate::shell::actions::StartCullSession;
use crate::shell::mark_history::Direction;
use crate::shell::state::{Mark, StageView};
use crate::tests::{click, colliding_catalog, core_switch, deliver_switch, open_catalog_with_photos, press, start, status, App, TempDir};
use chairphoto_core::catalog::PickState;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext};

fn with_photos(n: usize, tag: &str, cx: &mut TestAppContext) -> (App, TempDir, Vec<i64>) {
    let dir = TempDir::new(tag);
    let app = start(cx);
    let ids = open_catalog_with_photos(&app, &dir, n, cx);
    (app, dir, ids)
}

/// Write straight to the catalog, as something other than the marks' queue would.
fn set(app: &App, id: i64, rating: i64) {
    app.state.catalog.lock().unwrap().as_ref().unwrap().set_culling(id, Some(rating), None, None).unwrap();
}

fn refresh(app: &App, cx: &mut TestAppContext) {
    app.wired.shell.update(cx, |s, cx| s.refresh_rows(cx));
    cx.run_until_parked();
}

fn marks(app: &App, id: i64) -> (i64, PickState, String) {
    let g = app.state.catalog.lock().unwrap();
    let p = g.as_ref().unwrap().get_photo(id).unwrap();
    (p.rating, p.pick_state, p.label)
}

fn ratings(app: &App, ids: &[i64]) -> Vec<i64> {
    ids.iter().map(|&i| marks(app, i).0).collect()
}

fn picks(app: &App, ids: &[i64]) -> Vec<PickState> {
    ids.iter().map(|&i| marks(app, i).1).collect()
}

fn select(app: &App, ids: &[i64], cx: &mut TestAppContext) {
    app.wired.shell.update(cx, |s, cx| {
        s.select_with(cx, |l| {
            l.select_single(ids[0]);
            for &id in &ids[1..] {
                l.select(id, chairphoto_model::library::session::SelectMods::CTRL);
            }
        })
    });
    cx.run_until_parked();
}

fn label(app: &App, id: &'static str, cx: &mut TestAppContext) -> Option<String> {
    cx.update_window(app.window(), |_, window, cx| {
        window.render_frame(cx);
        window.try_find(id).and_then(|e| e.label().map(str::to_string))
    })
    .unwrap()
}

fn cull(app: &App, cx: &mut TestAppContext) -> Entity<CullView> {
    cx.update_window(app.window(), |_, window, cx| window.dispatch_action(Box::new(StartCullSession), cx)).unwrap();
    cx.run_until_parked();
    app.wired.root.clone().unwrap().read_with(cx, |r, _| r.cull().cloned()).expect("the session opened")
}

// --- picks made ahead -----------------------------------------------------------------------

/// A pick waits to be developed ahead, in the catalog it was read from; taken back with a mark
/// or with undo it does not, and stars make no pick.
#[cfg(all(feature = "raw", feature = "edit"))]
#[gpui_kit::test]
fn picks_wait_to_be_developed_ahead(cx: &mut TestAppContext) {
    use std::time::Duration;
    let (app, _dir, ids) = with_photos(3, "marks-picks-ahead", cx);
    app.state.jobs.picks_queue.hold(Duration::from_secs(600));
    let from = app.wired.shell.read_with(cx, |s, _| s.rows_from()).unwrap();
    let waiting = |app: &App| -> Vec<i64> {
        app.state.jobs.picks_queue.waiting().into_iter().map(|(catalog, id)| {
            assert_eq!(catalog, from);
            id
        }).collect()
    };
    select(&app, &ids[..2], cx);
    press(&app, "3", cx);
    assert!(waiting(&app).is_empty(), "stars are no pick");
    press(&app, "p", cx);
    assert_eq!(picks(&app, &ids), [PickState::Pick, PickState::Pick, PickState::None]);
    let mut both = waiting(&app);
    both.sort();
    assert_eq!(both, &ids[..2]);
    app.wired.shell.update(cx, |s, cx| s.undo_marks(Direction::Undo, true, cx));
    cx.run_until_parked();
    assert!(waiting(&app).is_empty(), "undone");
    app.wired.shell.update(cx, |s, cx| s.undo_marks(Direction::Redo, true, cx));
    cx.run_until_parked();
    assert_eq!(waiting(&app).len(), 2, "and redone");
}

/// A key, a click and a drag each stop what is made ahead, whoever handles them; moving the
/// pointer does not.
#[cfg(all(feature = "raw", feature = "edit"))]
#[gpui_kit::test]
fn whatever_the_person_does_stops_what_is_made_ahead(cx: &mut TestAppContext) {
    use gpui_kit::{point, px, InputEvent as _, Modifiers, MouseButton, MouseMoveEvent};
    use std::sync::atomic::Ordering;
    let (app, _dir, ids) = with_photos(2, "marks-stop-ahead", cx);
    app.state.jobs.picks_queue.hold(std::time::Duration::from_secs(600));
    select(&app, &ids[..1], cx);
    press(&app, "p", cx);
    let made = |app: &App| app.state.jobs.picks.install_fresh().unwrap();
    let stop = made(&app);
    press(&app, "right", cx);
    assert!(stop.load(Ordering::Relaxed), "a key that an action takes");
    let stop = made(&app);
    let moved = |pressed_button, cx: &mut TestAppContext| {
        cx.update_window(app.window(), |_, window, cx| {
            window.render_frame(cx);
            let e = MouseMoveEvent { position: point(px(300.), px(300.)), pressed_button, modifiers: Modifiers::default() };
            window.dispatch_event(e.to_platform_input(), cx);
        })
        .unwrap();
    };
    moved(None, cx);
    assert!(!stop.load(Ordering::Relaxed), "only the pointer");
    moved(Some(MouseButton::Left), cx);
    assert!(stop.load(Ordering::Relaxed), "a drag");
    let stop = made(&app);
    click(&app, "bench-mark-name", cx);
    assert!(stop.load(Ordering::Relaxed), "a click");
}

// --- what will be marked ------------------------------------------------------------------

#[gpui_kit::test]
fn the_bench_says_how_many_photos_a_mark_lands_on(cx: &mut TestAppContext) {
    let (app, _dir, ids) = with_photos(5, "marks-bar", cx);
    select(&app, &ids[1..2], cx);
    assert_eq!(label(&app, "bench-mark-name", cx).as_deref(), Some("p1.ARW"));
    press(&app, "ctrl-a", cx);
    assert_eq!(label(&app, "bench-mark-name", cx).as_deref(), Some("5 photos"));
    // Compare marks its focused pane alone, and names it.
    press(&app, "c", cx);
    assert_eq!(app.wired.shell.read_with(cx, |s, _| s.stage_view()), StageView::Compare);
    assert_eq!(app.wired.shell.read_with(cx, |s, _| s.marking().unwrap().count), 1);
}

/// With several selected, a control is on only where they all agree: the active photo's 4
/// stars must not turn a click on ★4 into "clear all".
#[gpui_kit::test]
fn a_bench_control_toggles_what_the_whole_selection_shares(cx: &mut TestAppContext) {
    let (app, _dir, ids) = with_photos(3, "marks-shared", cx);
    set(&app, ids[0], 4);
    refresh(&app, cx);
    select(&app, &[ids[2], ids[1], ids[0]], cx);
    click(&app, "bench-star-4", cx);
    assert_eq!(ratings(&app, &ids), [4, 4, 4]);
    assert_eq!(status(&app, cx), "Marked 2 photos. Ctrl+Z to undo.");
    click(&app, "bench-star-4", cx);
    assert_eq!(ratings(&app, &ids), [0, 0, 0], "now they all have it, a click clears");
}

/// The photos whose stars `press` changed, against what the bench said before it.
fn assert_marks_what_it_names(app: &App, ids: &[i64], cx: &mut TestAppContext) {
    let named = label(app, "bench-mark-name", cx).expect("the bench names what it marks");
    let shown = app.wired.shell.read_with(cx, |s, _| s.loupe_target().map(|p| p.id));
    let before = ratings(app, ids);
    app.wired.shell.update(cx, |s, cx| s.apply_mark(Mark::Rating(5), false, cx));
    cx.run_until_parked();
    let written: Vec<i64> =
        ids.iter().zip(before).filter(|(&id, was)| marks(app, id).0 != *was).map(|(&id, _)| id).collect();
    match written[..] {
        [one] => {
            assert_eq!(named, format!("p{}.ARW", ids.iter().position(|&i| i == one).unwrap()));
            assert_eq!(shown, Some(one), "the loupe and the inspector show it too");
        }
        _ => assert_eq!(named, format!("{} photos", written.len())),
    }
}

/// The fault: Ctrl-click A, C, then C again named C and marked A.
#[gpui_kit::test]
fn the_photo_named_is_the_photo_marked(cx: &mut TestAppContext) {
    use chairphoto_model::library::session::SelectMods;
    let (app, _dir, ids) = with_photos(6, "marks-named", cx);
    let ctrl = |n: usize, cx: &mut TestAppContext| {
        app.wired.shell.update(cx, |s, cx| s.select_with(cx, |l| l.select(ids[n], SelectMods::CTRL)));
        cx.run_until_parked();
    };
    select(&app, &ids[..1], cx);
    ctrl(2, cx);
    ctrl(2, cx);
    assert_marks_what_it_names(&app, &ids, cx);
    // Three, and the first let go again.
    for n in [1, 3, 0] {
        ctrl(n, cx);
    }
    assert_marks_what_it_names(&app, &ids, cx);
    // A photo of the selection leaves the view: what is left is named.
    select(&app, &ids[4..], cx);
    set(&app, ids[5], 1);
    app.wired.shell.update(cx, |s, cx| s.update_scope(cx, |l| l.set_filter(chairphoto_core::catalog::CullingFilter::Unrated)));
    cx.run_until_parked();
    assert_marks_what_it_names(&app, &ids, cx);
}

// --- undo ---------------------------------------------------------------------------------

/// The fault: `0` after Ctrl+A wiped every rating, with no way back.
#[gpui_kit::test]
fn one_undo_gives_every_photo_its_own_rating_back(cx: &mut TestAppContext) {
    let (app, _dir, ids) = with_photos(5, "marks-undo", cx);
    for (i, &id) in ids.iter().enumerate().skip(1) {
        set(&app, id, i as i64);
    }
    refresh(&app, cx);
    select(&app, &ids[..1], cx);
    press(&app, "ctrl-a", cx);
    press(&app, "0", cx);
    assert_eq!(ratings(&app, &ids), [0; 5]);
    press(&app, "ctrl-z", cx);
    assert_eq!(ratings(&app, &ids), [0, 1, 2, 3, 4]);
    assert_eq!(status(&app, cx), "Undid stars on 4 photos.");
    let shown: Vec<i64> = app.wired.shell.read_with(cx, |s, _| s.library.photos().iter().map(|p| p.rating).collect());
    assert_eq!(shown, [0, 1, 2, 3, 4], "the grid shows them");
    press(&app, "ctrl-z", cx);
    assert_eq!(status(&app, cx), "Nothing to undo.");
    press(&app, "ctrl-shift-z", cx);
    assert_eq!(ratings(&app, &ids), [0; 5]);
    assert_eq!(status(&app, cx), "Redid stars on 4 photos.");
    press(&app, "ctrl-z", cx);
    assert_eq!(ratings(&app, &ids), [0, 1, 2, 3, 4], "and back again");
    // A new mark ends the redo.
    press(&app, "p", cx);
    press(&app, "ctrl-shift-z", cx);
    assert_eq!(status(&app, cx), "Nothing to redo.");
    assert_eq!(ratings(&app, &ids), [0, 1, 2, 3, 4]);
}

/// Stars, a pick and a label from the grid, the loupe and the inspector's path are one
/// history, newest first; a mark that changed nothing is no step.
#[gpui_kit::test]
fn each_action_is_one_step_wherever_it_was_made(cx: &mut TestAppContext) {
    let (app, _dir, ids) = with_photos(3, "marks-steps", cx);
    select(&app, &ids[..1], cx);
    press(&app, "3", cx); // photo 0, steps on to 1
    press(&app, "enter", cx);
    assert_eq!(app.wired.shell.read_with(cx, |s, _| s.stage_view()), StageView::Loupe);
    press(&app, "x", cx); // photo 1, steps on to 2
    press(&app, "u", cx); // photo 2 has no flag: nothing changes
    let from = app.wired.shell.read_with(cx, |s, _| s.rows_from().unwrap());
    app.wired.shell.update(cx, |s, cx| s.apply_mark_to(Mark::Label("Red".into()), vec![ids[2]], from, cx));
    cx.run_until_parked();
    assert_eq!(marks(&app, ids[2]).2, "Red");
    press(&app, "ctrl-z", cx);
    assert_eq!(marks(&app, ids[2]).2, "");
    assert_eq!(status(&app, cx), "Undid colour label on p2.ARW.");
    press(&app, "ctrl-z", cx);
    assert_eq!(marks(&app, ids[1]).1, PickState::None);
    assert_eq!(status(&app, cx), "Undid reject on p1.ARW.");
    press(&app, "ctrl-z", cx);
    assert_eq!(marks(&app, ids[0]).0, 0);
}

/// Keys pressed faster than the writes land: each undo waits for the marks before it.
#[gpui_kit::test]
fn an_undo_waits_for_the_marks_made_before_it(cx: &mut TestAppContext) {
    let (app, _dir, ids) = with_photos(2, "marks-queue", cx);
    select(&app, &ids, cx);
    app.wired.shell.update(cx, |s, cx| {
        s.apply_mark(Mark::Rating(2), false, cx);
        s.apply_mark(Mark::Rating(5), false, cx);
        s.undo_marks(Direction::Undo, true, cx);
    });
    cx.run_until_parked();
    assert_eq!(ratings(&app, &ids), [2, 2]);
}

#[gpui_kit::test]
fn an_undo_keeps_a_value_changed_since(cx: &mut TestAppContext) {
    let (app, _dir, ids) = with_photos(3, "marks-since", cx);
    select(&app, &ids, cx);
    press(&app, "4", cx);
    set(&app, ids[1], 1);
    press(&app, "ctrl-z", cx);
    assert_eq!(ratings(&app, &ids), [0, 1, 0]);
    assert_eq!(status(&app, cx), "Undid stars on 2 photos. 1 photo changed since and kept.");
    press(&app, "ctrl-shift-z", cx);
    assert_eq!(ratings(&app, &ids), [4, 1, 4], "nor does the redo touch it");
}

/// Another catalog with the same ids is open, its `catalog:switched` delivered or not.
fn undo_across_a_switch(delivered: bool, cx: &mut TestAppContext) {
    let (app, dir, ids) = with_photos(2, "marks-switch", cx);
    select(&app, &ids, cx);
    press(&app, "5", cx);
    let (b, b_ids) = colliding_catalog(&dir, "b", 2);
    assert_eq!(b_ids, ids);
    for &id in &b_ids {
        b.set_culling(id, Some(5), None, None).unwrap();
    }
    core_switch(&app, b);
    if delivered {
        deliver_switch(&app, cx);
    }
    press(&app, "ctrl-z", cx);
    assert_eq!(ratings(&app, &b_ids), [5, 5], "the other catalog's photos are untouched");
    let want = if delivered {
        "Nothing to undo.".to_string()
    } else {
        format!("Could not undo: {}", chairphoto_core::app::CATALOG_CHANGED)
    };
    assert_eq!(status(&app, cx), want);
}

#[gpui_kit::test]
fn an_undo_never_reaches_the_new_catalog_before_the_switch_event(cx: &mut TestAppContext) {
    undo_across_a_switch(false, cx);
}

#[gpui_kit::test]
fn an_undo_never_reaches_the_new_catalog_after_the_switch_event(cx: &mut TestAppContext) {
    undo_across_a_switch(true, cx);
}

/// A duel verdict is one step, both photos of it, and the duel is back on that pair.
#[gpui_kit::test]
fn undoing_a_duel_verdict_returns_to_the_pair(cx: &mut TestAppContext) {
    let (app, _dir, ids) = with_photos(3, "marks-duel", cx);
    select(&app, &ids, cx);
    press(&app, "c", cx);
    let round = |cx: &mut TestAppContext| app.wired.shell.read_with(cx, |s, _| s.compare().unwrap().batch());
    press(&app, "right", cx);
    press(&app, "left", cx); // the last round: one rejected, one picked
    use PickState::{None as Unset, Pick, Reject};
    assert_eq!(picks(&app, &ids), [Reject, Pick, Reject]);
    press(&app, "ctrl-z", cx);
    assert_eq!(picks(&app, &ids), [Reject, Unset, Unset]);
    assert_eq!(status(&app, cx), "Undid reject and pick on 2 photos.");
    assert_eq!(round(cx), vec![ids[1], ids[2]], "that round again");
    press(&app, "ctrl-z", cx);
    assert_eq!((picks(&app, &ids), round(cx)), (vec![Unset; 3], vec![ids[0], ids[1]]));
    press(&app, "ctrl-shift-z", cx);
    assert_eq!((picks(&app, &ids), round(cx)), (vec![Reject, Unset, Unset], vec![ids[1], ids[2]]));
    // The other way this time.
    press(&app, "right", cx);
    assert_eq!(picks(&app, &ids), [Reject, Reject, Pick]);
}

/// A verdict that changed no mark (the loser was rejected already) still steps the duel back.
#[gpui_kit::test]
fn undoing_a_verdict_that_changed_nothing_returns_to_the_pair(cx: &mut TestAppContext) {
    let (app, _dir, ids) = with_photos(3, "marks-duel-same", cx);
    select(&app, &ids[..1], cx);
    press(&app, "x", cx);
    select(&app, &ids, cx);
    press(&app, "c", cx);
    press(&app, "right", cx);
    press(&app, "ctrl-z", cx);
    assert_eq!(app.wired.shell.read_with(cx, |s, _| s.compare().unwrap().batch()), vec![ids[0], ids[1]]);
    assert_eq!(marks(&app, ids[0]).1, PickState::Reject, "the mark from before Compare stays");
    // With Compare closed that verdict means nothing, and undo goes on to the mark itself.
    press(&app, "right", cx);
    press(&app, "escape", cx);
    press(&app, "ctrl-z", cx);
    assert_eq!(marks(&app, ids[0]).1, PickState::None);
}

/// In the cull session an undo comes back to its photo, and the session's own account follows.
#[gpui_kit::test]
fn undoing_in_a_cull_session_returns_to_the_photo(cx: &mut TestAppContext) {
    let (app, _dir, ids) = with_photos(4, "marks-cull", cx);
    set(&app, ids[0], 2);
    refresh(&app, cx);
    let view = cull(&app, cx);
    press(&app, "5", cx);
    press(&app, "x", cx);
    let now = |cx: &mut TestAppContext| view.read_with(cx, |v, _| (v.state.at().unwrap(), v.state.shown().unwrap()));
    press(&app, "ctrl-z", cx);
    assert_eq!(now(cx), (1, (0, PickState::None, String::new())));
    assert_eq!(label(&app, "cull-undone", cx).as_deref(), Some("Undid reject on p1.ARW."));
    press(&app, "ctrl-z", cx);
    assert_eq!(now(cx), (0, (2, PickState::None, String::new())));
    assert_eq!(marks(&app, ids[0]).0, 2);
    let stats = view.read_with(cx, |v, _| v.state.stats(std::time::Duration::ZERO));
    assert_eq!((stats.decided, stats.rejected, stats.rated), (0, 0, 0));
    press(&app, "ctrl-shift-z", cx);
    assert_eq!(now(cx).1 .0, 5);
    assert_eq!(marks(&app, ids[0]).0, 5);
    press(&app, "right", cx);
    assert_eq!(label(&app, "cull-undone", cx), None, "the line goes with the next move");
}

/// Run the storage runner's queued jobs (a caption's save is one).
fn work(cx: &mut TestAppContext) {
    cx.run_until_parked();
    while cx.update(|cx| crate::storage::Runner::get(cx).run_pending()) > 0 {
        cx.run_until_parked();
    }
}

/// Keys pressed one after another with nothing between them: no write has landed yet.
fn press_at_once(app: &App, keys: &[&str], cx: &mut TestAppContext) {
    cx.update_window(app.window(), |_, window, cx| {
        window.render_frame(cx);
        for key in keys {
            window.press(key, cx);
        }
    })
    .unwrap();
    cx.run_until_parked();
}

/// The fault: a key pressed right after Ctrl+Z marked the photo the session was on, not the
/// one the undo returns to.
#[gpui_kit::test]
fn a_key_right_after_an_undo_in_a_cull_session_means_the_photo_it_returns_to(cx: &mut TestAppContext) {
    let (app, _dir, ids) = with_photos(5, "marks-cull-fast", cx);
    let view = cull(&app, cx);
    let at = |cx: &mut TestAppContext| view.read_with(cx, |v, _| v.state.at().unwrap());
    press(&app, "3", cx);
    press(&app, "right", cx);
    press_at_once(&app, &["ctrl-z", "5"], cx);
    assert_eq!((ratings(&app, &ids), at(cx)), (vec![5, 0, 0, 0, 0], 1));
    press(&app, "right", cx);
    // A step, two decisions, another undo and the end are held in their order as well.
    press_at_once(&app, &["ctrl-z", "right", "4", "2", "ctrl-z", "1", "escape"], cx);
    assert_eq!(ratings(&app, &ids), [0, 4, 1, 0, 0]);
    let summary = view.read_with(cx, |v, _| v.state.summary.clone()).expect("the session ended");
    assert_eq!(summary.decided, 2);
}

/// Taking back a mark on one photo goes back to it, in the grid and the loupe, so that the
/// next key means it.
#[gpui_kit::test]
fn undoing_one_photos_mark_goes_back_to_it(cx: &mut TestAppContext) {
    let (app, _dir, ids) = with_photos(5, "marks-back", cx);
    let active = |cx: &mut TestAppContext| app.wired.shell.read_with(cx, |s, _| s.library.selection().active_id);
    for loupe in [false, true] {
        select(&app, &ids[..1], cx);
        app.wired.shell.update(cx, |s, cx| s.set_loupe(loupe, cx));
        cx.run_until_parked();
        press(&app, "3", cx);
        press(&app, "right", cx);
        assert_eq!(active(cx), Some(ids[2]));
        press(&app, "ctrl-z", cx);
        assert_eq!((active(cx), ratings(&app, &ids)), (Some(ids[0]), vec![0; 5]), "loupe: {loupe}");
        // At once: each held key means the photo that is active when its turn comes.
        press(&app, "3", cx);
        press(&app, "right", cx);
        press_at_once(&app, &["ctrl-z", "5", "4", "right", "2"], cx);
        assert_eq!((ratings(&app, &ids), active(cx)), (vec![5, 4, 0, 2, 0], Some(ids[4])), "loupe: {loupe}");
        for _ in 0..3 {
            press(&app, "ctrl-z", cx);
        }
        assert_eq!(ratings(&app, &ids), [0; 5]);
    }
}

/// The marked photo had left the view: it is back in it, and active, before the next key counts.
#[gpui_kit::test]
fn undoing_a_mark_goes_back_to_a_photo_the_view_had_dropped(cx: &mut TestAppContext) {
    let (app, _dir, ids) = with_photos(4, "marks-back-filter", cx);
    app.wired.shell.update(cx, |s, cx| s.update_scope(cx, |l| l.set_filter(chairphoto_core::catalog::CullingFilter::Unrated)));
    cx.run_until_parked();
    select(&app, &ids[1..2], cx);
    press(&app, "3", cx);
    press(&app, "right", cx);
    press_at_once(&app, &["ctrl-z", "p"], cx);
    assert_eq!(ratings(&app, &ids), [0; 4]);
    assert_eq!(picks(&app, &ids), [PickState::None, PickState::Pick, PickState::None, PickState::None]);
}

/// A photo chosen by hand while the undo is under way is the one the next key means.
#[gpui_kit::test]
fn a_photo_chosen_during_an_undo_stays_chosen(cx: &mut TestAppContext) {
    let (app, _dir, ids) = with_photos(4, "marks-back-click", cx);
    select(&app, &ids[..1], cx);
    press(&app, "3", cx);
    app.wired.shell.update(cx, |s, cx| {
        s.undo_marks(Direction::Undo, true, cx);
        s.select_with(cx, |l| l.select_single(ids[3]));
        s.apply_mark(Mark::Rating(2), true, cx);
    });
    cx.run_until_parked();
    assert_eq!(ratings(&app, &ids), [0, 0, 0, 2]);
}

/// The fault: Ctrl+Z after moving a photo to the trash took an older mark back, unseen. The
/// first one says that it cannot help and changes nothing; the next goes on.
#[gpui_kit::test]
fn undo_stops_at_an_action_it_cannot_take_back(cx: &mut TestAppContext) {
    let (app, dir, ids) = with_photos(6, "marks-other", cx);
    // A caption is only saved for a photo whose file is there.
    std::fs::create_dir_all(dir.0.join("photos/2026")).unwrap();
    std::fs::write(dir.0.join("photos/2026/p1.ARW"), b"raw").unwrap();
    let from = app.wired.shell.read_with(cx, |s, _| s.rows_from().unwrap());
    let root = app.wired.root.clone().unwrap();
    app.state.catalog.lock().unwrap().as_ref().unwrap().set_stack_parent(ids[5], ids[0]).unwrap();
    let tag = app.state.catalog.lock().unwrap().as_ref().unwrap().create_tag("Birds").unwrap();
    app.wired.model.update(cx, |m, cx| m.refresh(cx));
    cx.run_until_parked();
    let inspector = root.read_with(cx, |r, _| r.inspector.clone());
    inspector.update(cx, |i, cx| i.toggle_section(crate::inspector::Section::Iptc, cx));
    type Act = Box<dyn Fn(&mut TestAppContext)>;
    let acts: Vec<(Act, &str)> = vec![
        (Box::new({ let (root, id) = (root.clone(), ids[4]); move |cx| root.update(cx, |r, cx| r.trash_photos(vec![id], from, cx)) }), "Trash"),
        (Box::new({ let (tags, id) = (app.wired.tags.clone(), ids[1]); move |cx| tags.update(cx, |t, cx| { t.clipboard = vec![tag]; t.paste(vec![id], cx); t.paste(vec![id], cx) }) }), "Tags"),
        (Box::new({ let (i, child) = (inspector.clone(), ids[5]); move |cx| i.update(cx, |i, cx| i.unstack(child, cx)) }), "Stacks"),
        (Box::new({ let i = inspector.clone(); move |cx| i.update(cx, |i, cx| i.save_iptc(cx)) }), "Captions"),
    ];
    for (act, what) in acts {
        select(&app, &ids[..1], cx);
        press(&app, "4", cx);
        work(cx); // the caption's fields are read
        act(cx);
        work(cx);
        press(&app, "ctrl-z", cx);
        assert_eq!(marks(&app, ids[0]).0, 4, "{what}: the older mark stays");
        let said = status(&app, cx);
        assert!(said.contains(what) && said.contains("undo"), "{what}: {said}");
        press(&app, "ctrl-z", cx);
        assert_eq!(marks(&app, ids[0]).0, 0, "{what}: the second goes on");
    }
    // A mark made after such an action is taken back first.
    app.wired.tags.update(cx, |t, cx| t.paste(vec![ids[1]], cx));
    cx.run_until_parked();
    select(&app, &ids[1..2], cx);
    press(&app, "2", cx);
    press(&app, "ctrl-z", cx);
    assert_eq!(marks(&app, ids[1]).0, 0);
}

/// Over the Darkroom, Ctrl+Z is the edit's: no mark moves.
#[cfg(feature = "edit")]
#[gpui_kit::test]
fn ctrl_z_in_the_darkroom_leaves_the_marks(cx: &mut TestAppContext) {
    let (app, _dir, ids) = with_photos(2, "marks-develop", cx);
    select(&app, &ids[..1], cx);
    press(&app, "4", cx);
    app.wired.shell.update(cx, |s, cx| s.open_develop(cx));
    cx.run_until_parked();
    press(&app, "ctrl-z", cx);
    assert_eq!(marks(&app, ids[0]).0, 4);
    app.wired.shell.update(cx, |s, cx| s.show_library(cx));
    cx.run_until_parked();
    press(&app, "ctrl-z", cx);
    assert_eq!(marks(&app, ids[0]).0, 0, "back in the Library it is the mark's again");
}

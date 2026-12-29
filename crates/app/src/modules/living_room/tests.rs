//! Headless tests of the Living-room review module, against core's real server on loopback:
//! the action opens the console and says what is open before Start; Start opens the room on
//! the worker; a guest who joins over HTTP shows in it and can be removed; End closes the
//! address and brings up the suggestions; Apply writes what was accepted and nothing else;
//! the review outlives the dialog but not the module or the catalog — a catalog switch with
//! and without `catalog:switched` delivered.

use super::view::Console;
use super::{Backend, ReviewHost, LIVING_ROOM_ACTION, LIVING_ROOM_ID};
use crate::modules::dialog::DialogHost;
use crate::modules::ModuleRegistry;
use crate::storage::Runner;
use crate::tests::{colliding_catalog, core_switch, deliver_switch, start, App, TempDir};
use chairphoto_core::app::{CoreEvent, EventSink as _, CATALOG_CHANGED};
use chairphoto_core::catalog::Catalog;
use chairphoto_core::review::net::{Lan, Network};
use chairphoto_core::review::state::Remote;
use chairphoto_model::review::Verdict;
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Open a catalog in `dir` with `n` photos, select them all, and read the Library's rows.
fn catalog_with_photos(app: &App, dir: &TempDir, n: usize, cx: &mut TestAppContext) -> Vec<i64> {
    let db = dir.0.join("photos.chairphoto");
    let root = dir.0.join("photos");
    std::fs::create_dir_all(root.join("2026")).unwrap();
    let catalog = Catalog::open(&db, &root).unwrap();
    let ids = (0..n)
        .map(|i| {
            let p = root.join(format!("2026/p{i}.jpg"));
            std::fs::write(&p, format!("jpeg {i}")).unwrap();
            catalog.upsert_photo(&p, None, 0, 6).unwrap().id
        })
        .collect();
    *app.state.catalog.lock().unwrap() = Some(catalog);
    app.state.send(CoreEvent::CatalogSwitched(db.to_string_lossy().to_string()));
    cx.run_until_parked();
    work(cx);
    app.wired.shell.update(cx, |s, cx| {
        s.library.select_all();
        cx.notify();
    });
    ids
}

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

/// Copies from a grey picture, on loopback: no decoder, no real network.
fn backend() -> Backend {
    Backend {
        render: Arc::new(|_| Ok(image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(60, 40, image::Rgb([90, 90, 90]))))),
        networks: Arc::new(|| vec![Network { lan: Lan::loopback(), interface: "lo".into(), default_route: true, made_up: false }]),
    }
}

struct Rig {
    review: Entity<ReviewHost>,
    console: Entity<Console>,
}

/// The module's owner entity and a console over the selection, with [`backend`].
fn open(app: &App, cx: &mut TestAppContext) -> Rig {
    let review = cx.update(|cx| {
        let host = DialogHost::new(&app.wired.model, &app.wired.shell, None, cx);
        cx.new(|cx| ReviewHost::new(host, backend(), cx))
    });
    let console = console(app, &review, cx);
    Rig { review, console }
}

fn console(app: &App, review: &Entity<ReviewHost>, cx: &mut TestAppContext) -> Entity<Console> {
    let console = cx
        .update_window(app.window(), |_, window, cx| {
            let host = DialogHost::new(&app.wired.model, &app.wired.shell, None, cx);
            super::open(host, backend(), review.clone(), window, cx)
        })
        .unwrap();
    cx.run_until_parked();
    work(cx);
    console
}

fn present(app: &App, id: impl Into<gpui_kit::ElementId>, cx: &mut TestAppContext) -> bool {
    let id = id.into();
    cx.update_window(app.window(), |_, window, cx| {
        window.render_frame(cx);
        window.try_find(id).is_some()
    })
    .unwrap()
}

fn click(app: &App, id: impl Into<gpui_kit::ElementId>, cx: &mut TestAppContext) {
    let id = id.into();
    cx.update_window(app.window(), |_, window, cx| {
        window.render_frame(cx);
        window.click(id, cx);
    })
    .unwrap();
    cx.run_until_parked();
}

fn has_dialog(app: &App, cx: &mut TestAppContext) -> bool {
    cx.update_window(app.window(), |_, window, cx| window.has_active_dialog(cx)).unwrap()
}

/// Wait for something core does on its own threads (the copies, the record).
fn wait(cx: &mut TestAppContext, mut done: impl FnMut(&mut TestAppContext) -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !done(cx) {
        assert!(Instant::now() < until, "waited ten seconds");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// How many handles on the core state there are before a review: [`finish`] waits for that.
struct Before(usize);

/// Start the review from the console and wait for its copies.
#[must_use = "end the test with `finish`"]
fn start_review(app: &App, rig: &Rig, cx: &mut TestAppContext) -> Before {
    let before = Before(Arc::strong_count(&app.state.catalog));
    click(app, "living-room-start", cx);
    assert!(rig.review.read_with(cx, |r, _| r.starting && r.open.is_none()), "queued, not opened on the UI thread");
    assert_eq!(work(cx), 1, "the start");
    assert!(rig.review.read_with(cx, |r, _| !r.starting && r.open.is_some()), "{:?}", rig.review.read_with(cx, |r, _| r.error.clone()));
    wait(cx, |cx| rig.review.read_with(cx, |r, _| r.open.as_ref().is_some_and(|o| o.running.room.look().settled() == o.running.room.look().len())));
    look(rig, cx);
    before
}

/// End of a test that started a review: close it, and wait until core's threads have let
/// go of it. The review's record keeps a handle on the core state, which holds the event
/// channel the app's router waits on; a test that returns while a server is still winding
/// down fails GPUI's leak check for the `AppModel` that router holds.
fn finish(app: &App, rig: &Rig, before: Before, cx: &mut TestAppContext) {
    rig.review.update(cx, |r, cx| r.shut(cx));
    cx.run_until_parked();
    work(cx);
    wait(cx, |_| Arc::strong_count(&app.state.catalog) <= before.0);
}

fn look(rig: &Rig, cx: &mut TestAppContext) {
    rig.review.update(cx, |r, cx| {
        r.look_now(cx);
    });
    cx.run_until_parked();
}

/// The guests' address of the open review.
fn address(rig: &Rig, cx: &mut TestAppContext) -> String {
    rig.review.read_with(cx, |r, _| r.open.as_ref().expect("a review is open").guest_address.clone())
}

/// A request as a phone makes it; `None` when the address says nothing or refuses.
fn http(address: &str, method: &str, path: &str, body: &str) -> Option<(u16, serde_json::Value)> {
    let rest = address.strip_prefix("http://")?;
    let (host, base) = rest.split_once('/')?;
    let mut stream = TcpStream::connect(host).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let _ = stream.write_all(format!("{method} /{base}{path} HTTP/1.1\r\nHost: {host}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    let split = answer.windows(4).position(|w| w == b"\r\n\r\n")?;
    let status = String::from_utf8_lossy(&answer[..split]).split(' ').nth(1)?.parse().ok()?;
    Some((status, serde_json::from_slice(&answer[split + 4..]).unwrap_or(serde_json::Value::Null)))
}

fn join(address: &str, name: &str) -> String {
    let (status, told) = http(address, "POST", "join", &serde_json::json!({ "name": name }).to_string()).expect("the review answers");
    assert_eq!(status, 200);
    told["key"].as_str().unwrap().to_string()
}

fn act(address: &str, body: serde_json::Value) -> Option<u16> {
    http(address, "POST", "act", &body.to_string()).map(|(status, _)| status)
}

/// End the review from the room and bring up what it offers.
fn end_review(app: &App, rig: &Rig, cx: &mut TestAppContext) {
    click(app, "living-room-end", cx);
    wait(cx, |cx| {
        look(rig, cx);
        rig.review.read_with(cx, |r, _| r.open.is_none())
    });
    work(cx);
}

fn tags_of(app: &App, photo: i64) -> Vec<String> {
    let guard = app.state.catalog.lock().unwrap();
    guard.as_ref().unwrap().get_photo_tags(photo).unwrap().into_iter().map(|t| t.full_path).collect()
}

fn rating_of(app: &App, photo: i64) -> i64 {
    app.state.catalog.lock().unwrap().as_ref().unwrap().get_photo(photo).unwrap().rating
}

// ── The form ──────────────────────────────────────────────────────────────────

/// More ⋯ → Modules → "Living-room review" opens the console over the selection. Enabling
/// the module and opening the console start nothing.
#[gpui_kit::test]
fn the_action_opens_the_console_and_nothing_listens_yet(cx: &mut TestAppContext) {
    let dir = TempDir::new("living-room-action");
    let app = start(cx);
    catalog_with_photos(&app, &dir, 3, cx);
    cx.update(|cx| ModuleRegistry::enable(&app.wired.modules, LIVING_ROOM_ID, cx));
    cx.run_until_parked();
    let groups = app.wired.modules.read_with(cx, |r, _| r.action_groups());
    let group = groups.iter().find(|g| g.module_id.as_ref() == LIVING_ROOM_ID).expect("a Living-room action group");
    assert_eq!(group.actions.iter().map(|a| a.label.to_string()).collect::<Vec<_>>(), ["Living-room review"]);
    cx.update_window(app.window(), |_, window, cx| ModuleRegistry::activate(&app.wired.modules, LIVING_ROOM_ID, LIVING_ROOM_ACTION, window, cx)).unwrap();
    cx.run_until_parked();
    work(cx);
    assert!(has_dialog(&app, cx));
    assert!(present(&app, "living-room-form", cx) && present(&app, "living-room-photos", cx));
    assert!(!present(&app, "living-room-room", cx));
    // No review was claimed: core's review job is as it was.
    let guard = app.state.catalog.lock().unwrap();
    let sessions: i64 = guard.as_ref().unwrap().conn().query_row("SELECT COUNT(*) FROM sqlite_master WHERE name = 'review__sessions'", [], |r| r.get(0)).unwrap();
    drop(guard);
    // Reading the past reviews made the tables; no session is in them.
    if sessions == 1 {
        let guard = app.state.catalog.lock().unwrap();
        let open: i64 = guard.as_ref().unwrap().conn().query_row("SELECT COUNT(*) FROM review__sessions", [], |r| r.get(0)).unwrap();
        assert_eq!(open, 0);
    }
}

/// Before Start the form says what is open to whom; without a selection or a home network
/// Start is off and says why.
#[gpui_kit::test]
fn the_form_says_what_is_open_before_start(cx: &mut TestAppContext) {
    let dir = TempDir::new("living-room-form");
    let app = start(cx);
    let ids = catalog_with_photos(&app, &dir, 2, cx);
    let rig = open(&app, cx);
    assert!(present(&app, "living-room-notice", cx));
    rig.console.read_with(cx, |c, _| {
        assert_eq!(c.blocked(), None);
        assert_eq!(c.networks.as_ref().map(Vec::len), Some(1));
        assert_eq!(c.networks.as_ref().unwrap()[0].label(), "lo \u{b7} 127.0.0.1 (this computer's network)");
        assert_eq!(c.form.photos_line(2), "2 photos will be shown.");
        assert!(c.form.allowed.favourite && c.form.allowed.stars && c.form.allowed.tags && c.form.allowed.people);
    });
    // Each thing guests may do can be switched off.
    for (id, read) in [
        ("living-room-allow-favourite", (|c: &Console| c.form.allowed.favourite) as fn(&Console) -> bool),
        ("living-room-allow-stars", |c| c.form.allowed.stars),
        ("living-room-allow-tags", |c| c.form.allowed.tags),
        ("living-room-allow-people", |c| c.form.allowed.people),
    ] {
        click(&app, id, cx);
        assert!(!rig.console.read_with(cx, |c, _| read(c)), "{id}");
    }
    click(&app, "living-room-minutes", cx);
    assert_eq!(rig.console.read_with(cx, |c, _| c.form.minutes), 240);

    // Nothing selected: Start is off and says why.
    cx.update_window(app.window(), |_, window, cx| window.close_dialog(cx)).unwrap();
    cx.run_until_parked();
    app.wired.shell.update(cx, |s, cx| s.clear_selection(cx));
    let _ = ids;
    let empty = console(&app, &rig.review, cx);
    assert_eq!(empty.read_with(cx, |c, _| c.blocked()).as_deref(), Some("Select the photos to review first."));
    assert!(present(&app, "living-room-blocked", cx));
    click(&app, "living-room-start", cx);
    assert!(!rig.review.read_with(cx, |r, _| r.busy()));
    assert_eq!(work(cx), 0);
}

// ── The room ──────────────────────────────────────────────────────────────────

#[gpui_kit::test]
fn start_opens_the_room_and_a_guest_who_joins_shows_in_it_and_can_be_removed(cx: &mut TestAppContext) {
    let dir = TempDir::new("living-room-room");
    let app = start(cx);
    catalog_with_photos(&app, &dir, 3, cx);
    let rig = open(&app, cx);
    let before = start_review(&app, &rig, cx);
    for id in ["living-room-room", "living-room-qr", "living-room-guest-address", "living-room-tv-address", "living-room-nobody", "living-room-end"] {
        assert!(present(&app, id, cx), "{id}");
    }
    assert!(!present(&app, "living-room-form", cx));
    let address = address(&rig, cx);
    assert!(address.starts_with("http://127.0.0.1:"), "{address}");

    let anna = join(&address, "Anna");
    let tom = join(&address, "<b>Tom</b>");
    assert_eq!(act(&address, serde_json::json!({ "key": anna, "do": "pick", "photo": 1, "on": true })), Some(200));
    look(&rig, cx);
    assert!(present(&app, ("living-room-guest", 1usize), cx) && present(&app, ("living-room-guest", 2usize), cx));
    assert!(!present(&app, "living-room-nobody", cx));
    rig.review.read_with(cx, |r, _| {
        let seen = &r.open.as_ref().unwrap().seen;
        assert_eq!(seen.guests().iter().map(|g| g.name.as_str()).collect::<Vec<_>>(), ["Anna", "<b>Tom</b>"], "a name is text, whatever it says");
        assert_eq!(seen.picked_by(1), [1]);
    });

    // The TV's remote.
    click(&app, "living-room-remote-begin", cx);
    click(&app, "living-room-remote-next", cx);
    rig.review.read_with(cx, |r, _| assert_eq!(r.open.as_ref().unwrap().seen.tv_photo(), 1));

    // A device that shows the TV's page is not a guest: the room says that it looks, and
    // a new TV address ends it.
    assert!(present(&app, "living-room-remove-note", cx));
    let tv = rig.review.read_with(cx, |r, _| r.open.as_ref().unwrap().tv_address.clone());
    assert!(rig.review.read_with(cx, |r, _| r.open.as_ref().unwrap().screens.is_empty()));
    assert_eq!(http(&format!("{tv}/"), "GET", "state?since=0", "").map(|(status, _)| status), Some(200));
    look(&rig, cx);
    assert_eq!(rig.review.read_with(cx, |r, _| r.open.as_ref().unwrap().screens.len()), 1);
    assert!(present(&app, "living-room-screens", cx));
    click(&app, "living-room-new-tv-address", cx);
    rig.review.read_with(cx, |r, _| {
        let open = r.open.as_ref().unwrap();
        assert!(open.screens.is_empty());
        assert_ne!(open.tv_address, tv);
    });
    assert_eq!(http(&format!("{tv}/"), "GET", "state?since=0", "").map(|(status, _)| status), Some(404), "the old address shows nothing more");

    // Remove Tom: his row goes, his key gets nothing more, Anna's still does.
    click(&app, "living-room-remove-2", cx);
    assert!(!present(&app, ("living-room-guest", 2usize), cx) && present(&app, ("living-room-guest", 1usize), cx));
    assert_eq!(act(&address, serde_json::json!({ "key": tom, "do": "pick", "photo": 0, "on": true })), Some(403));
    assert_eq!(act(&address, serde_json::json!({ "key": anna, "do": "pick", "photo": 0, "on": true })), Some(200));
    finish(&app, &rig, before, cx);
}

#[gpui_kit::test]
fn the_review_outlives_the_dialog_and_ends_with_the_module(cx: &mut TestAppContext) {
    let dir = TempDir::new("living-room-outlives");
    let app = start(cx);
    catalog_with_photos(&app, &dir, 2, cx);
    let rig = open(&app, cx);
    let before = start_review(&app, &rig, cx);
    let address = address(&rig, cx);
    cx.update_window(app.window(), |_, window, cx| window.close_dialog(cx)).unwrap();
    cx.run_until_parked();
    assert!(!has_dialog(&app, cx));
    let anna = join(&address, "Anna");
    // Opened again, the console shows the room, not the form.
    let again = console(&app, &rig.review, cx);
    look(&rig, cx);
    assert!(present(&app, "living-room-room", cx) && present(&app, ("living-room-guest", 1usize), cx));
    // A second start while one is open does nothing.
    again.update(cx, |c, cx| c.start(cx));
    assert_eq!(work(cx), 0);

    // The module is turned off (`on_unload`): the address answers nothing at once.
    rig.review.update(cx, |r, cx| r.shut(cx));
    assert_eq!(act(&address, serde_json::json!({ "key": anna, "do": "pick", "photo": 0, "on": true })), None);
    assert!(rig.review.read_with(cx, |r, _| r.open.is_none() && !r.busy()));
    drop(again);
    cx.update_window(app.window(), |_, window, cx| window.close_dialog(cx)).unwrap();
    cx.run_until_parked();
    finish(&app, &rig, before, cx);
}

/// Unloading while the start is still queued: the review that then opens is closed, not
/// left listening with no owner.
#[gpui_kit::test]
fn a_start_that_lands_after_the_module_was_turned_off_is_closed(cx: &mut TestAppContext) {
    let dir = TempDir::new("living-room-late");
    let app = start(cx);
    catalog_with_photos(&app, &dir, 1, cx);
    let rig = open(&app, cx);
    let before = Before(Arc::strong_count(&app.state.catalog));
    click(&app, "living-room-start", cx);
    rig.review.update(cx, |r, cx| r.shut(cx));
    assert_eq!(work(cx), 1, "the start ran");
    assert!(rig.review.read_with(cx, |r, _| r.open.is_none() && !r.starting));
    // The session it opened is on record as ended, and its job's flag is set.
    wait(cx, |_| {
        let guard = app.state.catalog.lock().unwrap();
        let open: i64 = guard.as_ref().unwrap().conn().query_row("SELECT COUNT(*) FROM review__sessions WHERE ended_at IS NULL", [], |r| r.get(0)).unwrap();
        open == 0
    });
    finish(&app, &rig, before, cx);
}

// ── The end and the suggestions ───────────────────────────────────────────────

/// What was accepted is not a mark: the first Ctrl+Z after it says so and touches nothing, the
/// next one takes the owner's own mark back.
#[gpui_kit::test]
fn accepting_suggestions_stops_the_next_undo(cx: &mut TestAppContext) {
    use crate::shell::{mark_history::Direction, state::Mark};
    let dir = TempDir::new("living-room-undo");
    let app = start(cx);
    let ids = catalog_with_photos(&app, &dir, 2, cx);
    app.wired.shell.update(cx, |s, cx| {
        s.library.select_single(ids[1]);
        s.apply_mark(Mark::Rating(3), false, cx);
        s.library.select_all();
        cx.notify();
    });
    work(cx);
    assert_eq!(rating_of(&app, ids[1]), 3);

    let rig = open(&app, cx);
    let before = start_review(&app, &rig, cx);
    let address = address(&rig, cx);
    let anna = join(&address, "Anna");
    assert_eq!(act(&address, serde_json::json!({ "key": anna, "do": "stars", "photo": 0, "stars": 5 })), Some(200));
    end_review(&app, &rig, cx);
    click(&app, "living-room-rating-accept-0", cx);
    click(&app, "living-room-apply", cx);
    work(cx);
    assert_eq!((rating_of(&app, ids[0]), rating_of(&app, ids[1])), (5, 3));

    let undo = |cx: &mut TestAppContext| {
        app.wired.shell.update(cx, |s, cx| s.undo_marks(Direction::Undo, true, cx));
        work(cx);
        app.wired.model.read_with(cx, |m, _| m.status.to_string())
    };
    assert_eq!(undo(cx), "What guests suggested can't be undone here.");
    assert_eq!((rating_of(&app, ids[0]), rating_of(&app, ids[1])), (5, 3));
    undo(cx);
    assert_eq!((rating_of(&app, ids[0]), rating_of(&app, ids[1])), (5, 0));
    finish(&app, &rig, before, cx);
}

#[gpui_kit::test]
fn ending_brings_up_the_suggestions_and_apply_writes_only_what_was_accepted(cx: &mut TestAppContext) {
    let dir = TempDir::new("living-room-apply");
    let app = start(cx);
    let ids = catalog_with_photos(&app, &dir, 3, cx);
    let rig = open(&app, cx);
    let before = start_review(&app, &rig, cx);
    let address = address(&rig, cx);
    let (anna, tom) = (join(&address, "Anna"), join(&address, "Tom"));
    for body in [
        serde_json::json!({ "key": anna, "do": "pick", "photo": 0, "on": true }),
        serde_json::json!({ "key": tom, "do": "pick", "photo": 0, "on": true }),
        serde_json::json!({ "key": tom, "do": "pick", "photo": 2, "on": true }),
        serde_json::json!({ "key": anna, "do": "stars", "photo": 0, "stars": 5 }),
        serde_json::json!({ "key": tom, "do": "stars", "photo": 0, "stars": 4 }),
        serde_json::json!({ "key": anna, "do": "tag", "photo": 0, "text": "Lametta", "on": true }),
        serde_json::json!({ "key": tom, "do": "tag", "photo": 1, "text": "Blurry", "on": true }),
    ] {
        assert_eq!(act(&address, body.clone()), Some(200), "{body}");
    }
    end_review(&app, &rig, cx);
    assert_eq!(act(&address, serde_json::json!({ "key": anna, "do": "pick", "photo": 1, "on": true })), None, "the address answers nothing after the end");
    assert_eq!(rig.review.read_with(cx, |r, _| r.finished.as_ref().map(|f| f.why.clone())).as_deref(), Some("You ended it."));

    // The suggestions come up by themselves; nothing is in the catalog yet.
    assert!(present(&app, "living-room-suggestions", cx) && present(&app, "living-room-sheet", cx));
    for id in [("living-room-tag", 0usize), ("living-room-tag", 1), ("living-room-rating", 0)] {
        assert!(present(&app, id, cx), "{id:?}");
    }
    assert_eq!((tags_of(&app, ids[0]), tags_of(&app, ids[1]), rating_of(&app, ids[0])), (vec![], vec![], 0));
    rig.console.read_with(cx, |c, _| assert_eq!(c.sheet.as_ref().unwrap().choices.apply_label(), None, "nothing decided, nothing to apply"));

    // Accept the tag on the first photo, drop the other, take the average, make the album
    // of what both picked.
    click(&app, "living-room-tag-accept-0", cx);
    click(&app, "living-room-tag-drop-1", cx);
    click(&app, "living-room-rating-accept-0", cx);
    click(&app, "living-room-album", cx);
    click(&app, "living-room-album-least", cx);
    rig.console.read_with(cx, |c, _| {
        let choices = &c.sheet.as_ref().unwrap().choices;
        assert_eq!((choices.tags.clone(), choices.ratings.clone(), choices.album, choices.at_least), (vec![Verdict::Accept, Verdict::Drop], vec![(5, Verdict::Accept)], true, 2));
        assert_eq!(choices.apply_label().as_deref(), Some("Apply: 1 tag, 1 rating, an album of 1; drop 1"));
    });
    click(&app, "living-room-apply", cx);
    assert!(rig.console.read_with(cx, |c, _| c.busy), "queued, not written on the UI thread");
    assert_eq!((tags_of(&app, ids[0]), rating_of(&app, ids[0])), (vec![], 0));
    work(cx);
    rig.console.read_with(cx, |c, _| {
        assert!(!c.busy);
        assert_eq!(c.error, None);
        let settled = c.settled.as_ref().unwrap();
        assert_eq!((settled.accepted, settled.dropped, settled.problems.clone()), (3, 1, vec![]));
        assert!(c.sheet.as_ref().unwrap().offer.proposals.tags.is_empty(), "decided is no longer offered");
    });
    assert_eq!((tags_of(&app, ids[0]), tags_of(&app, ids[1]), rating_of(&app, ids[0])), (vec!["Lametta".to_string()], vec![], 5));
    let guard = app.state.catalog.lock().unwrap();
    let albums = guard.as_ref().unwrap().list_albums().unwrap();
    assert_eq!(albums.iter().map(|a| (a.name.as_str(), a.photo_count)).collect::<Vec<_>>(), [("Photos: picks", 1)]);
    drop(guard);
    assert!(present(&app, "living-room-settled", cx));

    // Back at the form the review is among the earlier ones, with nothing left to decide.
    click(&app, "living-room-back", cx);
    assert!(present(&app, "living-room-form", cx));
    let past = rig.console.read_with(cx, |c, _| c.past.clone());
    assert_eq!((past.len(), past[0].guests, past[0].undecided), (1, 2, 0));
    let session = past[0].id;
    assert!(!present(&app, ("living-room-past", session as usize), cx), "one click away, not under the form");
    click(&app, "living-room-earlier", cx);
    assert!(present(&app, ("living-room-past", session as usize), cx) && !present(&app, "living-room-start", cx));
    click(&app, "living-room-earlier", cx);
    assert!(present(&app, "living-room-start", cx));
    click(&app, "living-room-earlier", cx);
    // Its record can be deleted; what was accepted stays.
    click(&app, gpui_kit::ElementId::from(gpui_kit::SharedString::from(format!("living-room-past-delete-{session}"))), cx);
    work(cx);
    assert!(rig.console.read_with(cx, |c, _| c.past.is_empty()));
    assert!(present(&app, "living-room-start", cx), "with none left the form is back");
    assert_eq!(tags_of(&app, ids[0]), ["Lametta"]);
    finish(&app, &rig, before, cx);
}

/// A photo the owner rated keeps its rating: its row cannot be accepted.
#[gpui_kit::test]
fn a_photo_the_owner_rated_cannot_take_a_guests_rating(cx: &mut TestAppContext) {
    let dir = TempDir::new("living-room-owner-rating");
    let app = start(cx);
    let ids = catalog_with_photos(&app, &dir, 1, cx);
    app.state.catalog.lock().unwrap().as_ref().unwrap().set_culling(ids[0], Some(2), None, None).unwrap();
    let rig = open(&app, cx);
    let before = start_review(&app, &rig, cx);
    let address = address(&rig, cx);
    let anna = join(&address, "Anna");
    assert_eq!(act(&address, serde_json::json!({ "key": anna, "do": "stars", "photo": 0, "stars": 5 })), Some(200));
    end_review(&app, &rig, cx);
    assert!(present(&app, ("living-room-rating", 0usize), cx));
    click(&app, "living-room-rating-accept-0", cx);
    click(&app, "living-room-accept-rest", cx);
    rig.console.read_with(cx, |c, _| {
        let choices = &c.sheet.as_ref().unwrap().choices;
        assert_eq!(choices.ratings[0].1, Verdict::Later, "not by its chip and not by Accept the rest");
        assert_eq!(choices.apply_label(), None);
    });
    assert_eq!(rating_of(&app, ids[0]), 2);
    finish(&app, &rig, before, cx);
}

// ── One review, one catalog ───────────────────────────────────────────────────

#[gpui_kit::test]
fn a_catalog_switch_ends_the_review_before_and_after_the_ui_hears_of_it(cx: &mut TestAppContext) {
    let dir = TempDir::new("living-room-switch");
    let app = start(cx);
    let ids = catalog_with_photos(&app, &dir, 2, cx);
    let rig = open(&app, cx);
    let before = start_review(&app, &rig, cx);
    let address = address(&rig, cx);
    let anna = join(&address, "Anna");
    assert_eq!(act(&address, serde_json::json!({ "key": anna, "do": "tag", "photo": 0, "text": "Lametta", "on": true })), Some(200));

    // Another catalog with the same photo ids is open; `catalog:switched` has not arrived.
    let (other, other_ids) = colliding_catalog(&dir, "other", 2);
    assert_eq!(other_ids, ids);
    core_switch(&app, other);
    assert_eq!(act(&address, serde_json::json!({ "key": anna, "do": "pick", "photo": 0, "on": true })), None, "no answer from the moment of the switch");
    // The UI still shows the room; looking at it finds the review ended.
    wait(cx, |cx| {
        look(&rig, cx);
        rig.review.read_with(cx, |r, _| r.open.is_none())
    });
    let finished = rig.review.read_with(cx, |r, _| r.finished.clone()).unwrap();
    assert_eq!(finished.why, "The catalog was closed, or another review was started.");
    work(cx);
    // Whatever the console asks of the old catalog fails closed; the new one gets nothing.
    rig.console.update(cx, |c, cx| c.show(finished.session, cx));
    work(cx);
    assert_eq!(rig.console.read_with(cx, |c, _| (c.sheet.is_some(), c.error.clone())), (false, Some(CATALOG_CHANGED.to_string())));
    rig.console.update(cx, |c, cx| c.start(cx));
    work(cx);
    assert_eq!(rig.review.read_with(cx, |r, _| (r.open.is_some(), r.error.clone())), (false, Some(CATALOG_CHANGED.to_string())), "the selection was the old catalog's");
    assert_eq!(tags_of(&app, other_ids[0]), Vec::<String>::new());
    let guard = app.state.catalog.lock().unwrap();
    let tables: i64 = guard.as_ref().unwrap().conn().query_row("SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'review%'", [], |r| r.get(0)).unwrap();
    drop(guard);
    assert_eq!(tables, 0, "nothing of the review reached the new catalog");

    // The event arrives: the dialog closes, and the owner forgets the old catalog's review.
    deliver_switch(&app, cx);
    assert!(!has_dialog(&app, cx));
    assert!(rig.review.read_with(cx, |r, _| r.open.is_none() && r.finished.is_none() && r.error.is_none()));
    finish(&app, &rig, before, cx);
}

/// The switch is announced while the room is open and nobody has looked since.
#[gpui_kit::test]
fn the_switch_event_drops_an_open_review(cx: &mut TestAppContext) {
    let dir = TempDir::new("living-room-switched");
    let app = start(cx);
    catalog_with_photos(&app, &dir, 1, cx);
    let rig = open(&app, cx);
    let before = start_review(&app, &rig, cx);
    let address = address(&rig, cx);
    let (other, _) = colliding_catalog(&dir, "other", 1);
    core_switch(&app, other);
    deliver_switch(&app, cx);
    assert!(rig.review.read_with(cx, |r, _| r.open.is_none() && r.finished.is_none()));
    assert!(!has_dialog(&app, cx));
    assert_eq!(http(&address, "GET", "", ""), None);
    // In the new catalog a review can be started again.
    work(cx);
    app.wired.shell.update(cx, |s, cx| {
        s.library.select_all();
        cx.notify();
    });
    let again = Rig { review: rig.review.clone(), console: console(&app, &rig.review, cx) };
    let _second = start_review(&app, &again, cx);
    assert!(present(&app, "living-room-room", cx));
    again.review.update(cx, |r, cx| r.remote(Remote::Begin, cx));
    assert_eq!(again.review.read_with(cx, |r, _| r.open.as_ref().map(|o| o.seen.phase())), Some(chairphoto_core::review::state::Phase::Showing));
    drop(again);
    cx.update_window(app.window(), |_, window, cx| window.close_dialog(cx)).unwrap();
    cx.run_until_parked();
    finish(&app, &rig, before, cx);
}

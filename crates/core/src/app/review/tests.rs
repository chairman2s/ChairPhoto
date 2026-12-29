//! A review against a real catalog and over real HTTP on loopback: what guests are told,
//! what is kept of what they enter, what the owner's decisions do, and what a catalog
//! switch does to a review.

use super::*;
use crate::test_support::TestTmpDir;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

struct Rig {
    state: AppState,
    dir: TestTmpDir,
    renders: Arc<AtomicUsize>,
}

fn open_catalog(dir: &TestTmpDir, name: &str) -> Catalog {
    std::fs::create_dir_all(dir.join(name)).unwrap();
    Catalog::open(&dir.join(format!("{name}.chairphoto")), &dir.join(name)).unwrap()
}

fn wait_for(mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < until, "waited ten seconds");
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl Rig {
    fn new(tag: &str) -> Rig {
        let dir = TestTmpDir::new(&format!("review-app-{tag}"));
        let state = AppState::default();
        *state.catalog.lock().unwrap() = Some(open_catalog(&dir, "photos"));
        Rig { state, dir, renders: Arc::default() }
    }

    fn id(&self) -> CatalogIdentity {
        super::super::catalog_identity(&self.state).unwrap()
    }

    fn with<T>(&self, f: impl FnOnce(&Catalog) -> T) -> T {
        f(self.state.catalog.lock().unwrap().as_ref().unwrap())
    }

    fn photo(&self, name: &str) -> i64 {
        let path = self.dir.join("photos").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"x").unwrap();
        self.with(|c| c.upsert_photo(&path, None, 0, 1).unwrap().id)
    }

    fn tag(&self, photo: i64, path: &str) -> i64 {
        self.with(|c| {
            let tag = c.create_tag(path).unwrap();
            c.assign_tag(photo, tag).unwrap();
            tag
        })
    }

    fn tags_of(&self, photo: i64) -> Vec<String> {
        let mut tags: Vec<String> = self.with(|c| c.get_photo_tags(photo).unwrap()).into_iter().map(|t| t.full_path).collect();
        tags.sort();
        tags
    }

    fn rating(&self, photo: i64) -> i64 {
        self.with(|c| c.get_photo(photo).unwrap().rating)
    }

    /// A grey picture the size of a 3:2 photo; counts its calls.
    fn renderer(&self) -> CopyRenderer {
        let renders = self.renders.clone();
        Arc::new(move |_| {
            renders.fetch_add(1, Ordering::SeqCst);
            Ok(DynamicImage::ImageRgb8(image::RgbImage::from_pixel(300, 200, image::Rgb([90, 90, 90]))))
        })
    }

    fn plan(&self, photos: &[i64]) -> Start {
        Start {
            photo_ids: photos.to_vec(),
            title: "Christmas".into(),
            allowed: Allowed::ALL,
            tv_mode: TvMode::Owner,
            open_for: Duration::from_secs(600),
            file_names: false,
            lan: Lan::loopback(),
        }
    }

    /// A running review of `photos`, its copies made.
    fn start(&self, photos: &[i64]) -> Guests {
        self.start_as(self.plan(photos))
    }

    fn start_as(&self, start: Start) -> Guests {
        let running = super::start(&self.state, self.id(), start, self.renderer()).unwrap();
        wait_for(|| running.room.look().settled() == running.room.look().len());
        Guests { running }
    }
}

/// A running review, and its guests' side of it.
struct Guests {
    running: Running,
}

impl Guests {
    fn base(&self) -> (u16, String) {
        let address = self.running.room.guest_address();
        let rest = address.strip_prefix("http://127.0.0.1:").unwrap();
        let (port, path) = rest.split_once('/').unwrap();
        (port.parse().unwrap(), format!("/{path}"))
    }

    fn send(&self, method: &str, path: &str, body: &str) -> Option<(u16, Vec<u8>)> {
        let (port, base) = self.base();
        let mut stream = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)), Duration::from_secs(5)).ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(40))).unwrap();
        let _ = stream.write_all(format!("{method} {base}{path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
        let split = answer.windows(4).position(|w| w == b"\r\n\r\n")?;
        let status = String::from_utf8_lossy(&answer[..split]).split(' ').nth(1)?.parse().ok()?;
        Some((status, answer[split + 4..].to_vec()))
    }

    fn join(&self, name: &str) -> String {
        let (status, body) = self.send("POST", "join", &json!({ "name": name }).to_string()).unwrap();
        assert_eq!(status, 200);
        serde_json::from_slice::<Value>(&body).unwrap()["key"].as_str().unwrap().to_string()
    }

    fn act(&self, body: Value) -> Option<u16> {
        self.send("POST", "act", &body.to_string()).map(|(status, _)| status)
    }

    fn did(&self, body: Value) {
        assert_eq!(self.act(body.clone()), Some(200), "{body}");
    }

    fn state(&self, key: &str) -> (Value, String) {
        let (status, body) = self.send("GET", &format!("state?key={key}&since=0&have=0"), "").unwrap();
        assert_eq!(status, 200);
        (serde_json::from_slice(&body).unwrap(), String::from_utf8(body).unwrap())
    }

    /// End it as the owner does, and wait until the record is complete: reading what a
    /// review offers before that misses what was entered last.
    fn end(self) -> i64 {
        let session = self.running.session;
        self.running.room.close(Ended::Owner);
        wait_for(|| self.running.room.is_gone() && self.running.room.is_recorded());
        session
    }
}

fn count(c: &Catalog, sql: &str) -> i64 {
    c.conn().query_row(sql, [], |r| r.get(0)).unwrap()
}

/// What a row of `review__sessions` says of its end, once it has one.
fn ended_why(rig: &Rig, session: i64) -> Option<String> {
    rig.with(|c| store::session(c.conn(), session).unwrap().unwrap().ended_why)
}

// ── What guests are told ──────────────────────────────────────────────────────

#[test]
fn guests_are_told_a_photos_place_and_its_plain_tags_and_nothing_else() {
    let rig = Rig::new("told");
    let photo = rig.photo("2026/Hytta/DSC_0412.jpg");
    rig.tag(photo, "Winter|Snow");
    let secret = rig.tag(photo, "Health|Clinic");
    rig.with(|c| {
        c.set_tag_private(secret, true, false).unwrap();
        c.set_culling(photo, Some(4), None, None).unwrap();
    });
    let uuid = rig.with(|c| c.get_photo(photo).unwrap().uuid);
    let guests = rig.start(&[photo]);
    let key = guests.join("Anna");
    let (view, text) = guests.state(&key);
    assert_eq!(view["photos"], json!([{ "i": 0, "state": 1, "w": 300, "h": 200, "tags": ["Snow"], "faces": [] }]));
    assert_eq!(view["chips"], json!(["Snow"]));
    for never in [uuid.as_str(), "DSC_0412", "Hytta", "2026", "Clinic", "Health", "Winter", "review-app"] {
        assert!(!text.contains(never), "the phone was told {never}: {text}");
    }
    // The copy is a new JPEG made of pixels: no metadata block of any kind.
    let (status, jpeg) = guests.send("GET", &format!("photo/0?key={key}"), "").unwrap();
    assert_eq!(status, 200);
    assert_eq!(image::load_from_memory(&jpeg).unwrap().width(), 300);
    for marker in [&b"Exif"[..], b"http://ns.adobe.com", b"ICC_PROFILE", b"Photoshop"] {
        assert!(!jpeg.windows(marker.len()).any(|w| w == marker));
    }
    assert_eq!(rig.renders.load(Ordering::SeqCst), 1);
}

#[test]
fn the_file_name_is_told_only_when_the_owner_allows_it_and_never_the_folder() {
    let rig = Rig::new("names");
    let photo = rig.photo("2026/Hytta/DSC_0412.jpg");
    let guests = rig.start_as(Start { file_names: true, ..rig.plan(&[photo]) });
    let (view, text) = guests.state(&guests.join("Anna"));
    assert_eq!(view["photos"][0]["label"], json!("DSC_0412.jpg"));
    assert!(!text.contains("Hytta") && !text.contains("2026/"), "{text}");
}

#[test]
fn a_photo_no_copy_can_be_made_of_is_skipped() {
    let rig = Rig::new("skipped");
    let (a, film, b) = (rig.photo("a.jpg"), rig.photo("film.mp4"), rig.photo("b.jpg"));
    let renders = rig.renders.clone();
    let failing: CopyRenderer = Arc::new(move |item| {
        renders.fetch_add(1, Ordering::SeqCst);
        if item.original.to_string_lossy().ends_with("b.jpg") {
            return Err("the original is offline".into());
        }
        Ok(DynamicImage::new_rgb8(30, 20))
    });
    let running = super::start(&rig.state, rig.id(), rig.plan(&[a, film, b, a, 9999 - 9000]), failing);
    // A photo that is not in the catalog fails the start, before anything is opened.
    assert!(running.is_err());
    assert_eq!(rig.with(|c| store::sessions(c.conn()).unwrap().len()), 0);
    let renders = rig.renders.clone();
    let failing: CopyRenderer = Arc::new(move |item| {
        renders.fetch_add(1, Ordering::SeqCst);
        if item.original.to_string_lossy().ends_with("b.jpg") {
            return Err("the original is offline".into());
        }
        Ok(DynamicImage::new_rgb8(30, 20))
    });
    let running = super::start(&rig.state, rig.id(), rig.plan(&[a, film, b, a]), failing).unwrap();
    wait_for(|| running.room.look().settled() == 3);
    let guests = Guests { running };
    let (view, _) = guests.state(&guests.join("Anna"));
    let states: Vec<(u64, u64)> = view["photos"].as_array().unwrap().iter().map(|p| (p["i"].as_u64().unwrap(), p["state"].as_u64().unwrap())).collect();
    assert_eq!((view["total"].as_u64(), states), (Some(3), vec![(0, 1), (1, 2), (2, 2)]), "a photo asked for twice is in once; the film and the offline one are told as missing");
    let key = guests.join("Tom");
    assert_eq!(guests.send("GET", &format!("photo/0?key={key}"), "").unwrap().0, 200);
    assert_eq!(guests.send("GET", &format!("photo/1?key={key}"), "").unwrap().0, 404);
    assert_eq!(rig.renders.load(Ordering::SeqCst), 2, "the film was never rendered");
}

#[test]
fn starting_needs_photos_and_a_failed_start_ends_no_running_review() {
    let rig = Rig::new("none");
    let photo = rig.photo("a.jpg");
    let guests = rig.start(&[photo]);
    assert_eq!(super::start(&rig.state, rig.id(), rig.plan(&[]), rig.renderer()).err().unwrap(), "Select the photos to review first.");
    assert!(super::start(&rig.state, rig.id(), rig.plan(&[424242]), rig.renderer()).is_err());
    assert_eq!(guests.running.room.ended(), None);
    assert_eq!(guests.send("GET", "", "").unwrap().0, 200);
}

// ── What is kept of what guests enter ─────────────────────────────────────────

#[test]
fn what_guests_enter_is_recorded_with_who_and_reaches_nothing_of_the_catalogs_own() {
    let rig = Rig::new("kept");
    let (a, b) = (rig.photo("a.jpg"), rig.photo("b.jpg"));
    rig.tag(a, "Snow");
    let guests = rig.start(&[a, b]);
    let (anna, tom) = (guests.join("Anna"), guests.join("Tom"));
    guests.did(json!({ "key": anna, "do": "pick", "photo": 1, "on": true }));
    guests.did(json!({ "key": tom, "do": "pick", "photo": 1, "on": true }));
    guests.did(json!({ "key": anna, "do": "stars", "photo": 1, "stars": 5 }));
    guests.did(json!({ "key": tom, "do": "stars", "photo": 1, "stars": 2 }));
    guests.did(json!({ "key": tom, "do": "tag", "photo": 1, "text": "snow", "on": true }));
    guests.did(json!({ "key": tom, "do": "tag", "photo": 0, "text": "Robert'); DROP TABLE photos;--", "on": true }));
    let session = guests.end();

    assert_eq!((rig.tags_of(a), rig.tags_of(b), rig.rating(b)), (vec!["Snow".to_string()], vec![], 0));
    assert_eq!(rig.with(|c| c.list_albums().unwrap().len()), 0);
    assert_eq!(rig.with(|c| count(c, "SELECT COUNT(*) FROM photos")), 2, "a tag is text, whatever it says");
    assert_eq!(ended_why(&rig, session).as_deref(), Some("You ended it."));

    let offered = offer(&rig.state, rig.id(), session).unwrap();
    assert_eq!(offered.guests, [(1, "Anna".to_string()), (2, "Tom".to_string())]);
    assert_eq!(offered.photos, [OfferPhoto { photo_id: Some(a), name: "a.jpg".into() }, OfferPhoto { photo_id: Some(b), name: "b.jpg".into() }]);
    let p = &offered.proposals;
    assert_eq!(p.tags.iter().map(|t| (t.photo, t.text.as_str(), t.by.clone())).collect::<Vec<_>>(), [(0, "Robert'); DROP TABLE photos;--", vec![2]), (1, "Snow", vec![2])]);
    assert_eq!((p.ratings.len(), p.ratings[0].photo, p.ratings[0].by.clone(), p.ratings[0].rounded), (1, 1, vec![(1, 5), (2, 2)], 4));
    assert_eq!(p.picks.iter().map(|k| (k.photo, k.by.clone())).collect::<Vec<_>>(), [(1, vec![1, 2])]);
    let listed = past(&rig.state, rig.id()).unwrap();
    assert_eq!((listed.len(), listed[0].id, listed[0].guests, listed[0].photos, listed[0].undecided), (1, session, 2, 2, 3));
    assert!(listed[0].ended_at.is_some());
}

// ── The owner's decisions ─────────────────────────────────────────────────────

#[test]
fn an_accepted_tag_goes_onto_the_photo_and_a_dropped_one_is_gone() {
    let rig = Rig::new("tags");
    let (a, b) = (rig.photo("a.jpg"), rig.photo("b.jpg"));
    rig.tag(a, "Winter|Snow");
    let guests = rig.start(&[a, b]);
    let anna = guests.join("Anna");
    guests.did(json!({ "key": anna, "do": "tag", "photo": 1, "text": "snow", "on": true }));
    guests.did(json!({ "key": anna, "do": "tag", "photo": 1, "text": "Lametta", "on": true }));
    guests.did(json!({ "key": anna, "do": "tag", "photo": 0, "text": "Blurry", "on": true }));
    let session = guests.end();
    let decisions = [
        Decision::Tag { photo: 1, text: "snow".into(), accept: true },
        Decision::Tag { photo: 1, text: "Lametta".into(), accept: true },
        Decision::Tag { photo: 0, text: "Blurry".into(), accept: false },
        Decision::Tag { photo: 0, text: "Lametta".into(), accept: true },
    ];
    let done = settle(&rig.state, rig.id(), session, &decisions).unwrap();
    assert_eq!((done.accepted, done.dropped), (2, 1));
    assert_eq!(done.problems, ["Nobody suggested the tag \u{201C}Lametta\u{201D} for a.jpg."]);
    assert_eq!(rig.tags_of(b), ["Lametta", "Winter/Snow"], "the tag of that name there already was, and a new one at the top");
    assert_eq!(rig.tags_of(a), ["Winter/Snow"]);
    assert!(offer(&rig.state, rig.id(), session).unwrap().proposals.tags.is_empty(), "decided is decided");
    let again = settle(&rig.state, rig.id(), session, &decisions[..1]).unwrap();
    assert_eq!((again.accepted, again.problems.len()), (0, 1), "and cannot be accepted twice");
}

#[test]
fn a_suggested_tag_never_becomes_an_automatic_tag() {
    let rig = Rig::new("auto");
    let photo = rig.photo("a.jpg");
    let auto = rig.with(|c| c.list_tags_with_counts().unwrap().into_iter().find(|t| t.tag.auto_rule.is_some()).map(|t| t.tag));
    let Some(auto) = auto else {
        eprintln!("SKIPPED: a_suggested_tag_never_becomes_an_automatic_tag — this catalog has no automatic tags");
        return;
    };
    let guests = rig.start(&[photo]);
    let anna = guests.join("Anna");
    guests.did(json!({ "key": anna, "do": "tag", "photo": 0, "text": auto.name, "on": true }));
    let session = guests.end();
    let done = settle(&rig.state, rig.id(), session, &[Decision::Tag { photo: 0, text: auto.name.clone(), accept: true }]).unwrap();
    assert_eq!(done.accepted, 1, "{:?}", done.problems);
    let tags = rig.with(|c| c.get_photo_tags(photo).unwrap());
    assert!(tags.iter().all(|t| t.id != auto.id && t.auto_rule.is_none()), "{tags:?}");
}

#[test]
fn a_rating_goes_only_onto_a_photo_the_owner_has_not_rated() {
    let rig = Rig::new("stars");
    let (a, b, c3) = (rig.photo("a.jpg"), rig.photo("b.jpg"), rig.photo("c.jpg"));
    rig.with(|c| c.set_culling(a, Some(2), None, None).unwrap());
    let guests = rig.start(&[a, b, c3]);
    let (anna, tom) = (guests.join("Anna"), guests.join("Tom"));
    for photo in 0..3 {
        guests.did(json!({ "key": anna, "do": "stars", "photo": photo, "stars": 5 }));
        guests.did(json!({ "key": tom, "do": "stars", "photo": photo, "stars": 2 }));
    }
    let session = guests.end();
    // The owner rates the third after the review, before deciding.
    rig.with(|c| c.set_culling(c3, Some(1), None, None).unwrap());
    let done = settle(
        &rig.state,
        rig.id(),
        session,
        &[
            Decision::Rating { photo: 0, stars: Some(5) },
            Decision::Rating { photo: 1, stars: Some(3) },
            Decision::Rating { photo: 1, stars: Some(4) },
            Decision::Rating { photo: 2, stars: Some(4) },
        ],
    )
    .unwrap();
    assert_eq!((rig.rating(a), rig.rating(b), rig.rating(c3)), (2, 4, 1), "{done:?}");
    assert_eq!(done.accepted, 1);
    assert_eq!(done.problems, [
        "a.jpg has your own rating; it stays.",
        "b.jpg: 3 stars is neither the average nor what one guest gave.",
        "c.jpg has your own rating; it stays.",
    ]);
    let done = settle(&rig.state, rig.id(), session, &[Decision::Rating { photo: 1, stars: Some(5) }]).unwrap();
    assert_eq!((done.accepted, rig.rating(b)), (0, 4), "decided once: {:?}", done.problems);
}

#[test]
fn the_picks_become_an_album() {
    let rig = Rig::new("album");
    let ids: Vec<i64> = (0..3).map(|i| rig.photo(&format!("{i}.jpg"))).collect();
    let guests = rig.start(&ids);
    let (anna, tom) = (guests.join("Anna"), guests.join("Tom"));
    guests.did(json!({ "key": anna, "do": "pick", "photo": 2, "on": true }));
    guests.did(json!({ "key": tom, "do": "pick", "photo": 2, "on": true }));
    guests.did(json!({ "key": tom, "do": "pick", "photo": 0, "on": true }));
    let session = guests.end();
    let album = |name: &str, at_least| Decision::Album { name: name.into(), at_least };
    let done = settle(&rig.state, rig.id(), session, &[album("Christmas picks", 1), album("Both", 2), album("Nobody", 3), album("  ", 1)]).unwrap();
    assert_eq!(done.accepted, 2, "{done:?}");
    assert_eq!(done.problems, ["No photo was picked by that many guests.", "The album needs a name."]);
    let albums = rig.with(|c| c.list_albums().unwrap());
    let size = |name: &str| albums.iter().find(|a| a.name == name).map(|a| a.photo_count);
    assert_eq!((albums.len(), size("Christmas picks"), size("Both")), (2, Some(2), Some(1)));
}

#[cfg(feature = "faces")]
mod people {
    use super::*;
    use crate::plugins::faces::store as faces;

    fn face(rig: &Rig, photo: i64, bbox: &str) -> i64 {
        rig.with(|c| {
            faces::ensure_schema(c.conn()).unwrap();
            faces::insert_face(c.conn(), photo, bbox, "[]", 0.9, None, "test", 1).unwrap()
        })
    }

    fn person_of(rig: &Rig, photo: i64, face: i64) -> Option<String> {
        rig.with(|c| crate::app::faces::faces_for_photo(c, photo).unwrap()).into_iter().find(|f| f.id == face).and_then(|f| f.person_name)
    }

    #[test]
    fn faces_are_shown_only_when_the_faces_module_is_on() {
        let rig = Rig::new("faces-off");
        let photo = rig.photo("a.jpg");
        face(&rig, photo, "[0.5,0.25,0.25,0.5]");
        let guests = rig.start(&[photo]);
        assert!(!guests.running.people);
        let anna = guests.join("Anna");
        assert_eq!(guests.state(&anna).0["photos"][0]["faces"], json!([]));
        assert_eq!(guests.act(json!({ "key": anna, "do": "name", "photo": 0, "face": 1, "name": "Jonas" })), Some(403));
    }

    #[test]
    fn a_name_reaches_a_face_only_when_the_owner_accepts_it() {
        let rig = Rig::new("faces");
        let photo = rig.photo("a.jpg");
        rig.with(|c| c.set_setting("modules.enabled", "ai,faces").unwrap());
        let (left, right) = (face(&rig, photo, "[0.125,0.25,0.25,0.5]"), face(&rig, photo, "[0.625,0.25,0.25,0.5]"));
        let known = rig.with(|c| c.create_tag("People|Oma Else").unwrap());
        rig.with(|c| crate::app::faces::assign(c, right, known).unwrap());
        let guests = rig.start(&[photo]);
        assert!(guests.running.people);
        let (anna, tom) = (guests.join("Anna"), guests.join("Tom"));
        let (view, _) = guests.state(&anna);
        assert_eq!(view["photos"][0]["faces"], json!([
            { "id": left, "rect": [0.125, 0.25, 0.25, 0.5] },
            { "id": right, "rect": [0.625, 0.25, 0.25, 0.5], "name": "Oma Else" },
        ]));
        assert_eq!(view["photos"][0]["tags"], json!([]), "a person is told through the face, not as a tag");
        guests.did(json!({ "key": anna, "do": "name", "photo": 0, "face": left, "name": "Jonas" }));
        guests.did(json!({ "key": tom, "do": "name", "photo": 0, "face": left, "name": "Jonathan" }));
        guests.did(json!({ "key": tom, "do": "name", "photo": 0, "face": right, "name": "oma else" }));
        let session = guests.end();
        assert_eq!(person_of(&rig, photo, left), None, "nothing yet");

        let offered = offer(&rig.state, rig.id(), session).unwrap().proposals.names;
        assert_eq!(offered.iter().map(|n| (n.face, n.name.as_str())).collect::<Vec<_>>(), [(left, "Jonas"), (left, "Jonathan")], "who it already is, is not a suggestion");
        let done = settle(
            &rig.state,
            rig.id(),
            session,
            &[
                Decision::Name { photo: 0, face: right, name: "Jonas".into(), accept: true },
                Decision::Name { photo: 0, face: left, name: "Jonas".into(), accept: true },
                Decision::Name { photo: 0, face: left, name: "Jonathan".into(), accept: true },
            ],
        )
        .unwrap();
        assert_eq!(done.accepted, 1, "{:?}", done.problems);
        assert_eq!(done.problems.len(), 2, "not the other face, and not a second name for this one: {:?}", done.problems);
        assert_eq!((person_of(&rig, photo, left).as_deref(), person_of(&rig, photo, right).as_deref()), (Some("Jonas"), Some("Oma Else")));
        assert!(rig.tags_of(photo).iter().any(|t| t.ends_with("/Jonas")), "{:?}", rig.tags_of(photo));
        assert!(offer(&rig.state, rig.id(), session).unwrap().proposals.names.is_empty());
    }

    /// A person under a private tag is not named to guests: the padlock on a tag (or on
    /// People as a whole) says the name stays on this computer.
    #[test]
    fn a_person_whose_tag_is_private_is_not_named_to_guests() {
        let rig = Rig::new("faces-private");
        let photo = rig.photo("a.jpg");
        rig.with(|c| c.set_setting("modules.enabled", "faces").unwrap());
        let faces: Vec<i64> = ["[0.1,0.25,0.2,0.5]", "[0.4,0.25,0.2,0.5]", "[0.7,0.25,0.2,0.5]"].iter().map(|bbox| face(&rig, photo, bbox)).collect();
        let (open_tag, own, under) = rig.with(|c| {
            let tags = (c.create_tag("People|Oma Else").unwrap(), c.create_tag("People|Herr Geheim").unwrap(), c.create_tag("People|Clients|Frau Akte").unwrap());
            c.set_tag_private(tags.1, true, false).unwrap();
            // Only the parent carries the flag; the name under it never got its own.
            let clients = c.find_tag_id_by_path("People|Clients").unwrap().unwrap();
            c.set_tag_private(clients, true, false).unwrap();
            c.conn().execute("UPDATE tags SET private = 0 WHERE id = ?1", [tags.2]).unwrap();
            tags
        });
        for (face, tag) in faces.iter().zip([open_tag, own, under]) {
            rig.with(|c| crate::app::faces::assign(c, *face, tag).unwrap());
        }
        let guests = rig.start(&[photo]);
        let anna = guests.join("Anna");
        let (view, text) = guests.state(&anna);
        let names: Vec<Option<&str>> = view["photos"][0]["faces"].as_array().unwrap().iter().map(|f| f["name"].as_str()).collect();
        assert_eq!(names, [Some("Oma Else"), None, None], "the boxes are there to tap; the private names are not told");
        assert!(!text.contains("Geheim") && !text.contains("Akte") && !text.contains("Clients"), "{text}");
        // Not on the TV either.
        guests.running.room.remote(crate::review::state::Remote::Begin);
        let tv = serde_json::to_string(&guests.running.room.look().tv()).unwrap();
        assert!(tv.contains("Oma Else") || !tv.contains("name"), "{tv}");
        assert!(!tv.contains("Geheim") && !tv.contains("Akte"), "{tv}");
    }

    #[test]
    fn a_name_never_reaches_another_face_that_got_the_same_id() {
        let rig = Rig::new("face-id");
        let photo = rig.photo("a.jpg");
        rig.with(|c| c.set_setting("modules.enabled", "faces").unwrap());
        let was = face(&rig, photo, "[0.125,0.25,0.25,0.5]");
        let guests = rig.start(&[photo]);
        let anna = guests.join("Anna");
        guests.did(json!({ "key": anna, "do": "name", "photo": 0, "face": was, "name": "Jonas" }));
        let session = guests.end();
        // Another face has the id now, as after a restore from an older backup or a merge.
        rig.with(|c| c.conn().execute("DELETE FROM faces__faces WHERE id = ?1", [was]).unwrap());
        let is = face(&rig, photo, "[0.5,0.5,0.125,0.125]");
        rig.with(|c| c.conn().execute("UPDATE faces__faces SET id = ?1 WHERE id = ?2", [was, is]).unwrap());
        let is = was;
        assert!(offer(&rig.state, rig.id(), session).unwrap().proposals.names.is_empty());
        let done = settle(&rig.state, rig.id(), session, &[Decision::Name { photo: 0, face: was, name: "Jonas".into(), accept: true }]).unwrap();
        assert_eq!((done.accepted, done.problems.len()), (0, 1));
        assert_eq!(person_of(&rig, photo, is), None);
    }
}

/// Guests who suggest as much as the limits let them must not stall the app afterwards:
/// reading the earlier reviews, the offer and applying every decision hold the catalog
/// lock, and stay short.
#[test]
fn a_flood_of_suggestions_is_read_and_settled_quickly() {
    use crate::review::rules::{MAX_GUESTS, TAGS_PER_GUEST, TAGS_PER_PHOTO, TAGS_PER_REVIEW};
    let rig = Rig::new("flood");
    let photos: Vec<i64> = (0..10).map(|i| rig.photo(&format!("p{i}.jpg"))).collect();
    let guests = rig.start(&photos);
    let session = guests.running.session;
    // Straight into the record, as the server writes it: every guest the room holds gives
    // as many tags as one guest may, of as many different ones as a review takes.
    assert!(TAGS_PER_GUEST <= TAGS_PER_PHOTO * photos.len());
    let mut rows = 0;
    rig.with(|c| {
        for guest in 1..=MAX_GUESTS as u32 {
            store::record(c.conn(), session, &Change::Joined { guest, name: format!("G{guest}"), at: 1 }).unwrap();
            for n in 0..TAGS_PER_GUEST {
                let text = format!("made up {}", (guest as usize * 7 + n * 13) % TAGS_PER_REVIEW);
                store::record(c.conn(), session, &Change::Tag { guest, photo: n % photos.len(), text, on: true, at: 2 }).unwrap();
                store::record(c.conn(), session, &Change::Stars { guest, photo: n % photos.len(), stars: 1 + (n % 5) as u8, at: 2 }).unwrap();
                rows += 1;
            }
        }
    });
    let session = guests.end();

    let began = Instant::now();
    let earlier = past(&rig.state, rig.id()).unwrap();
    let offered = offer(&rig.state, rig.id(), session).unwrap().proposals;
    let read = began.elapsed();
    assert!(offered.tags.len() > rows / 2, "{} suggestions of {rows} rows", offered.tags.len());
    assert_eq!(earlier[0].undecided, offered.tags.len() + offered.ratings.len());

    let mut decisions: Vec<Decision> = offered.tags.iter().enumerate().map(|(i, t)| Decision::Tag { photo: t.photo, text: t.text.clone(), accept: i % 2 == 0 }).collect();
    decisions.extend(offered.ratings.iter().map(|r| Decision::Rating { photo: r.photo, stars: Some(r.rounded) }));
    let began = Instant::now();
    let done = settle(&rig.state, rig.id(), session, &decisions).unwrap();
    let settled = began.elapsed();
    assert_eq!((done.accepted + done.dropped, done.problems), (decisions.len(), vec![]));
    assert!(offer(&rig.state, rig.id(), session).unwrap().proposals.tags.is_empty());
    eprintln!("flood: {} suggestions read in {read:?}, {} decisions settled in {settled:?}", offered.tags.len(), decisions.len());
    // Very generous: a debug build, on a machine that runs every other test beside it (the
    // settling took 14 s once in the full suite, before it was one transaction). What
    // this catches is work that grows with the square of the list, which takes minutes.
    assert!(read < Duration::from_secs(5), "reading took {read:?}");
    assert!(settled < Duration::from_secs(30), "settling took {settled:?}");
}

#[test]
fn a_review_does_not_start_on_a_network_the_computer_is_not_on() {
    let rig = Rig::new("network-gone");
    let photo = rig.photo("a.jpg");
    // What the form held when the Wi-Fi was left, or anything else that is not a network
    // of this computer now.
    let gone = Lan { address: Ipv4Addr::new(192, 168, 250, 250), mask: Ipv4Addr::new(255, 255, 255, 0) };
    if net::has_address(gone.address) != Some(false) {
        eprintln!("SKIPPED: a_review_does_not_start_on_a_network_the_computer_is_not_on — this computer has 192.168.250.250, or cannot list its addresses");
        return;
    }
    let refused = super::start(&rig.state, rig.id(), Start { lan: gone, ..rig.plan(&[photo]) }, rig.renderer()).err().unwrap();
    assert!(refused.contains("no longer on the network"), "{refused}");
    assert_eq!(rig.with(|c| count(c, "SELECT COUNT(*) FROM sqlite_master WHERE name = 'review__sessions'")), 0, "refused before anything was opened");
    let public = Lan { address: Ipv4Addr::new(0, 0, 0, 0), mask: Ipv4Addr::new(0, 0, 0, 0) };
    assert!(super::start(&rig.state, rig.id(), Start { lan: public, ..rig.plan(&[photo]) }, rig.renderer()).is_err(), "never every address");
}

#[test]
fn nothing_is_offered_for_a_photo_that_left_the_catalog_and_a_record_can_be_deleted() {
    let rig = Rig::new("left");
    let (a, b) = (rig.photo("a.jpg"), rig.photo("b.jpg"));
    let guests = rig.start(&[a, b]);
    let anna = guests.join("Anna");
    for photo in 0..2 {
        guests.did(json!({ "key": anna, "do": "pick", "photo": photo, "on": true }));
        guests.did(json!({ "key": anna, "do": "tag", "photo": photo, "text": "Lametta", "on": true }));
    }
    let session = guests.end();
    rig.with(|c| c.remove_photo(a).unwrap());
    // Another photo takes the id: the record is by UUID, so it gets nothing.
    let other = rig.photo("other.jpg");
    let offered = offer(&rig.state, rig.id(), session).unwrap();
    assert_eq!(offered.photos[0], OfferPhoto { photo_id: None, name: String::new() });
    assert_eq!(offered.proposals.tags.iter().map(|t| t.photo).collect::<Vec<_>>(), [1]);
    assert_eq!(offered.proposals.picks.iter().map(|p| p.photo).collect::<Vec<_>>(), [1]);
    let done = settle(&rig.state, rig.id(), session, &[Decision::Tag { photo: 0, text: "Lametta".into(), accept: true }]).unwrap();
    assert_eq!((done.accepted, done.problems.len()), (0, 1));
    assert_eq!(rig.tags_of(other), Vec::<String>::new());

    discard(&rig.state, rig.id(), session).unwrap();
    assert!(past(&rig.state, rig.id()).unwrap().is_empty());
    assert!(offer(&rig.state, rig.id(), session).is_err());
    for table in ["sessions", "photos", "faces", "guests", "picks", "stars", "tags", "names", "decisions"] {
        assert_eq!(rig.with(|c| count(c, &format!("SELECT COUNT(*) FROM review__{table}"))), 0, "{table}");
    }
}

// ── One review, one catalog ───────────────────────────────────────────────────

#[test]
fn a_newer_review_ends_the_one_before() {
    let rig = Rig::new("newer");
    let photo = rig.photo("a.jpg");
    let first = rig.start(&[photo]);
    let anna = first.join("Anna");
    let second = rig.start(&[photo]);
    wait_for(|| first.running.room.is_gone());
    assert_eq!(first.running.room.ended(), Some(Ended::Catalog));
    assert_eq!(first.act(json!({ "key": anna, "do": "pick", "photo": 0, "on": true })), None);
    assert_eq!(second.send("GET", "", "").unwrap().0, 200);
    assert_ne!(first.running.job, second.running.job);
    assert!(ended_why(&rig, first.running.session).is_some());
    assert_eq!(ended_why(&rig, second.running.session), None);
}

/// A catalog whose photos have the same ids as the rig's, in another order.
fn colliding(rig: &Rig) -> (Catalog, Vec<i64>) {
    let other = open_catalog(&rig.dir, "other");
    let ids = ["x.jpg", "y.jpg"]
        .map(|name| {
            let path = rig.dir.join("other").join(name);
            std::fs::write(&path, b"x").unwrap();
            other.upsert_photo(&path, None, 0, 1).unwrap().id
        })
        .to_vec();
    (other, ids)
}

#[test]
fn a_catalog_switch_ends_the_review_and_nothing_lands_in_the_other_catalog() {
    let rig = Rig::new("switch");
    let (a, b) = (rig.photo("a.jpg"), rig.photo("b.jpg"));
    let guests = rig.start(&[a, b]);
    let old = rig.id();
    let session = guests.running.session;
    let anna = guests.join("Anna");
    guests.did(json!({ "key": anna, "do": "pick", "photo": 0, "on": true }));
    guests.did(json!({ "key": anna, "do": "tag", "photo": 0, "text": "Lametta", "on": true }));
    wait_for(|| rig.with(|c| count(c, "SELECT COUNT(*) FROM review__picks")) == 1);

    // The switch, as `switch_catalog` does it. No `catalog:switched` is delivered to
    // anything here: the review ends on the job's flag alone.
    let (other, ids) = colliding(&rig);
    assert_eq!(ids, [a, b], "the same ids");
    super::super::detach_catalog_and_trip_jobs(&rig.state).unwrap();
    assert_eq!(guests.act(json!({ "key": anna, "do": "pick", "photo": 1, "on": true })), None, "not answered from the moment of the switch");
    assert_eq!(guests.send("GET", &format!("photo/0?key={anna}"), ""), None);
    super::super::publish_catalog_and_reset_jobs(&rig.state, other).unwrap();
    wait_for(|| guests.running.room.is_gone());
    assert_eq!(guests.running.room.ended(), Some(Ended::Catalog));
    assert_eq!(guests.send("GET", "", ""), None);

    // The new catalog has nothing of it, and the old identity writes nowhere.
    let has_tables = rig.with(|c| count(c, "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'review\\_\\_%' ESCAPE '\\'"));
    assert_eq!(has_tables, 0);
    assert!(settle(&rig.state, old, session, &[Decision::Tag { photo: 0, text: "Lametta".into(), accept: true }]).is_err());
    assert!(offer(&rig.state, old, session).is_err());
    assert_eq!(rig.tags_of(a), Vec::<String>::new());
    assert!(offer(&rig.state, rig.id(), session).is_err(), "the new catalog has no such review");
}

#[test]
fn an_entry_that_arrives_across_a_switch_is_refused_and_ends_the_review() {
    let rig = Rig::new("across");
    let photo = rig.photo("a.jpg");
    let guests = rig.start(&[photo]);
    let anna = guests.join("Anna");
    wait_for(|| rig.with(|c| count(c, "SELECT COUNT(*) FROM review__guests")) == 1);
    // Another catalog is published without the review's job being tripped: what must hold
    // even then is that the record's writes name their catalog.
    let (other, _) = colliding(&rig);
    store::ensure_schema(other.conn()).unwrap();
    *rig.state.catalog.lock().unwrap() = Some(other);
    let _ = guests.act(json!({ "key": anna, "do": "pick", "photo": 0, "on": true }));
    wait_for(|| guests.running.room.is_gone());
    assert!(matches!(guests.running.room.ended(), Some(Ended::Record(_))), "{:?}", guests.running.room.ended());
    for table in ["sessions", "guests", "picks"] {
        assert_eq!(rig.with(|c| count(c, &format!("SELECT COUNT(*) FROM review__{table}"))), 0, "{table}");
    }
}

#[test]
fn a_review_the_app_never_saw_end_is_closed_when_the_next_one_starts() {
    let rig = Rig::new("stale");
    let photo = rig.photo("a.jpg");
    let stale = rig.with(|c| {
        store::ensure_schema(c.conn()).unwrap();
        store::open_session(c.conn(), "Before the crash", Allowed::ALL, &[], 5).unwrap()
    });
    let guests = rig.start(&[photo]);
    assert_eq!(ended_why(&rig, stale).as_deref(), Some("Another review was started, or the app was closed."));
    assert_eq!(ended_why(&rig, guests.running.session), None);
}

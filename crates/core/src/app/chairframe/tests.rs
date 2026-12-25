//! Publishing to ChairFrame: against the loopback mock server (`chairframe::test_server`),
//! and against [`Odd`] for what a real connection does badly.

use super::*;
use crate::chairframe::test_server::{TestServer, KEY as TEST_KEY};
use crate::test_support::TestTmpDir;
use std::sync::atomic::AtomicUsize;
use std::sync::Mutex;

struct Rig {
    state: AppState,
    dir: TestTmpDir,
    server: TestServer,
    renders: Arc<AtomicUsize>,
    /// What every photo renders as.
    size: (u32, u32),
    seen: Arc<Seen>,
}

#[derive(Default)]
struct Seen(Mutex<Vec<(usize, usize)>>);
impl EventSink for Seen {
    fn send(&self, event: CoreEvent) {
        if let CoreEvent::ChairframeProgress(p) = event {
            self.0.lock().unwrap().push((p.done, p.total));
        }
    }
}

fn cut(text: &str) -> Cut {
    Some(text.parse().unwrap())
}

impl Rig {
    /// An open catalog set up for a mock server that has the album Cabin.
    fn new(tag: &str) -> Rig {
        let dir = TestTmpDir::new(&format!("chairframe-app-{tag}"));
        std::fs::create_dir_all(dir.join("photos")).unwrap();
        let state = AppState::default();
        let seen = Arc::new(Seen::default());
        state.set_events(seen.clone());
        *state.catalog.lock().unwrap() = Some(Catalog::open(&dir.join("c.chairphoto"), &dir.join("photos")).unwrap());
        let server = TestServer::start();
        let rig = Rig { state, dir, server, renders: Arc::default(), size: (600, 400), seen };
        rig.set(|s| *s = Settings { address: rig.server.address(), key: TEST_KEY.into(), ..Settings::default() });
        create_album(&rig.state, rig.id(), &over_the_network(), "Cabin").unwrap();
        rig
    }

    fn id(&self) -> CatalogIdentity {
        super::super::catalog_identity(&self.state).unwrap()
    }

    fn with<T>(&self, f: impl FnOnce(&Catalog) -> T) -> T {
        f(self.state.catalog.lock().unwrap().as_ref().unwrap())
    }

    fn set(&self, change: impl FnOnce(&mut Settings)) {
        let mut settings = read_settings(&self.state, self.id()).unwrap();
        change(&mut settings);
        save_settings(&self.state, self.id(), &settings).unwrap();
    }

    fn photo(&self, name: &str) -> i64 {
        let path = self.dir.join("photos").join(name);
        std::fs::write(&path, b"x").unwrap();
        self.with(|c| c.upsert_photo(&path, None, 0, 1).unwrap().id)
    }

    /// Left to right black to white, top to bottom without and with blue.
    fn frames(&self) -> FrameRenderer {
        let (renders, (w, h)) = (self.renders.clone(), self.size);
        Arc::new(move |_| {
            renders.fetch_add(1, Ordering::SeqCst);
            let pixel = |x: u32, y: u32| image::Rgb([(x * 255 / w) as u8, (x * 255 / w) as u8, (y * 255 / h) as u8]);
            Ok(DynamicImage::ImageRgb8(image::RgbImage::from_fn(w, h, pixel)))
        })
    }

    fn claim(&self, photos: &[SendPhoto]) -> Result<SendJob, String> {
        claim_send(&self.state, self.id(), "Cabin", &[cut("9x16")], photos)
    }

    fn send(&self, photos: &[SendPhoto]) -> Outcome {
        self.claim(photos).unwrap().run(&over_the_network(), &self.frames())
    }

    fn file(&self, name: &str) -> Vec<u8> {
        self.server.file("Cabin", name).unwrap_or_else(|| panic!("no {name}"))
    }

    fn sent(&self, photo: i64) -> Vec<String> {
        self.with(|c| store::sent(c.conn(), photo).unwrap()).into_iter().map(|s| s.name).collect()
    }
}

fn whole(photo_id: i64, title: &str) -> SendPhoto {
    SendPhoto { photo_id, version: None, title: title.into(), cuts: vec![None], again: vec![], drawn: vec![] }
}

fn all_sent(photos: usize, files: usize) -> Outcome {
    Outcome { album: "Cabin".into(), photos, files, problems: vec![], stopped: None }
}

/// The mean brightness of a sent file, 0–255.
fn brightness(jpeg: &[u8]) -> f64 {
    let seen = image::load_from_memory(jpeg).unwrap().to_rgb8();
    seen.pixels().map(|p| f64::from(p.0[0])).sum::<f64>() / f64::from(seen.width() * seen.height())
}

// ── Settings ──────────────────────────────────────────────────────────────────

#[test]
fn the_settings_are_kept_and_the_key_is_never_printed() {
    let rig = Rig::new("settings");
    let fresh = Settings::default();
    assert!(fresh.gps && fresh.place && !fresh.people && fresh.long_edge == 3840);
    let want = Settings { address: "http://frames:8090".into(), key: "hush".into(), long_edge: 1920, gps: false, place: false, people: true };
    rig.set(|s| *s = Settings { address: " http://frames:8090 ".into(), ..want.clone() });
    assert_eq!(read_settings(&rig.state, rig.id()).unwrap(), want);
    assert!(!format!("{want:?}").contains("hush"));
    let bad = Settings { address: "frames:8090".into(), ..want.clone() };
    assert!(save_settings(&rig.state, rig.id(), &bad).unwrap_err().contains("address"));
    assert_eq!(read_settings(&rig.state, rig.id()).unwrap(), want, "and nothing was changed");
    rig.set(|s| s.address = String::new());
    assert!(look(&rig.state, rig.id(), &over_the_network()).unwrap_err().contains("Set the ChairFrame server's address"));
}

#[test]
fn the_server_is_asked_what_it_has() {
    let rig = Rig::new("look");
    let house = look(&rig.state, rig.id(), &over_the_network()).unwrap();
    assert_eq!((house.albums, house.frames[0].name.as_str()), (vec!["Cabin".to_string()], "EO1"));
    assert!(house.features.shape);
}

// ── The form's start ──────────────────────────────────────────────────────────

#[test]
fn the_form_opens_with_the_grids_version_and_what_was_sent() {
    let rig = Rig::new("open");
    let (a, b) = (rig.photo("a.jpg"), rig.photo("b.jpg"));
    let mono = rig.with(|c| c.create_version(a, "Mono").unwrap());
    let photos = [SendPhoto { version: Some(mono), cuts: vec![cut("9x16"), None], ..whole(a, "Sunset") }];
    claim_send(&rig.state, rig.id(), "Cabin", &[None, cut("3x4")], &photos).unwrap().run(&over_the_network(), &rig.frames());
    let open = open(&rig.state, rig.id(), &[b, a]).unwrap();
    assert_eq!((open.last_album.as_deref(), open.last_cuts), (Some("Cabin"), vec![None, cut("3x4")]));
    let [b, a] = &open.photos[..] else { panic!() };
    assert_eq!((b.name.as_str(), b.title.as_str(), b.sent.len()), ("b.jpg", "b", 0));
    assert_eq!((a.title.as_str(), a.sent.len(), a.versions.len()), ("Sunset", 2, 1), "the title it went out with");
    assert_eq!(a.version, rig.with(|c| c.cover_of(a.id).unwrap()).map(|v| v.0));
}

#[test]
fn the_stage_shows_the_drawn_crop_or_a_default() {
    let mut rig = Rig::new("picture");
    rig.size = (2400, 1600);
    let photo = rig.photo("a.jpg");
    let (tall, wide): (Shape, Shape) = ("9x16".parse().unwrap(), "16x10".parse().unwrap());
    let rect = CropRect { x: 0.0, y: 0.0, w: 0.375, h: 1.0 };
    rig.with(|c| store::set_crop(c.conn(), photo, None, tall, DrawnCrop { rect, rotation: 0 }).unwrap());
    let seen = picture(&rig.state, rig.id(), photo, None, &[tall, wide], &rig.frames()).unwrap();
    assert_eq!((seen.size, seen.image.dimensions()), ((2400, 1600), (1200, 800)));
    assert_eq!(seen.crops, [(tall, rect, true), (wide, crop::default_crop(1.5, wide.aspect(), None), false)]);
}

// ── Sending ───────────────────────────────────────────────────────────────────

#[test]
fn each_shape_becomes_a_file_from_one_render() {
    let rig = Rig::new("send");
    let (a, b) = (rig.photo("a.jpg"), rig.photo("b.jpg"));
    let photos = [
        SendPhoto { cuts: vec![cut("9x16"), cut("16x10"), None], ..whole(a, "Jul") },
        SendPhoto { cuts: vec![], ..whole(b, "Not this one") },
        whole(b, " "),
    ];
    assert_eq!(rig.send(&photos), all_sent(2, 4));
    assert_eq!(rig.renders.load(Ordering::SeqCst), 2);
    let size = |name: &str| image::load_from_memory(&rig.file(name)).unwrap().dimensions();
    assert_eq!([size("Jul (9x16).jpg"), size("Jul (16x10).jpg"), size("Jul.jpg")], [(225, 400), (600, 375), (600, 400)]);
    assert_eq!(rig.sent(b), ["b.jpg"], "without a title: the original's name");
    let sent = rig.with(|c| store::sent(c.conn(), a).unwrap()).into_iter().find(|s| s.cut == cut("9x16")).unwrap();
    let there = photos_in(&rig.state, rig.id(), &over_the_network(), "Cabin").unwrap();
    assert_eq!(standing(&sent, &rig.server.address(), &there), Some(Standing::There));
    let file = there.iter().find(|p| p.name == sent.name).unwrap();
    assert_eq!((file.shape.as_deref(), file.own_title.as_deref()), (Some("9x16"), Some("Jul")));
    let progress = rig.seen.0.lock().unwrap().clone();
    assert_eq!((progress.first(), progress.last()), (Some(&(0, 4)), Some(&(4, 4))));
}

/// One photo can have a portrait crop and a landscape crop, and they are kept.
#[test]
fn each_shape_has_its_own_crop_and_it_is_kept() {
    let rig = Rig::new("crops");
    let photo = rig.photo("a.jpg");
    let (tall, square_ish): (Shape, Shape) = ("9x16".parse().unwrap(), "3x4".parse().unwrap());
    let at = |shape: Shape, x: f64| {
        let rect = crop::default_crop(1.5, shape.aspect(), Some((x, 0.5)));
        (shape, DrawnCrop { rect, rotation: 0 })
    };
    let both = vec![Some(tall), Some(square_ish)];
    rig.send(&[SendPhoto { cuts: both.clone(), drawn: vec![at(tall, 0.0), at(square_ish, 1.0)], ..whole(photo, "Jul") }]);
    let look = || (brightness(&rig.file("Jul (9x16).jpg")), brightness(&rig.file("Jul (3x4).jpg")));
    let (dark, light) = look();
    assert!(dark < 70.0 && light > 180.0, "{dark} {light}");
    // Nothing drawn this time: the same crops again.
    assert_eq!(rig.send(&[SendPhoto { cuts: both, ..whole(photo, "Jul") }]), all_sent(1, 2));
    assert_eq!(look(), (dark, light));
}

#[test]
fn a_crop_follows_the_photo_when_it_is_turned() {
    let rig = Rig::new("turned");
    let photo = rig.photo("a.jpg");
    let tall: Shape = "9x16".parse().unwrap();
    let rect = crop::default_crop(1.5, tall.aspect(), Some((0.0, 0.5)));
    let send = |drawn| {
        rig.send(&[SendPhoto { cuts: vec![Some(tall)], drawn, ..whole(photo, "Jul") }]);
        brightness(&rig.file("Jul (9x16).jpg"))
    };
    assert!(send(vec![(tall, DrawnCrop { rect, rotation: 0 })]) < 70.0);
    rig.with(|c| c.rotate_photo(photo, 180).unwrap());
    // The fake render does not turn, so the left of the photo is now at the bright right.
    assert!(send(vec![]) > 180.0);
}

#[cfg(feature = "faces")]
#[test]
fn a_crop_nobody_drew_centres_on_the_faces() {
    use crate::plugins::faces::store as faces;
    let rig = Rig::new("faces");
    let photo = rig.photo("a.jpg");
    rig.with(|c| {
        faces::ensure_schema(c.conn()).unwrap();
        let tag = c.create_tag("People|Kari").unwrap();
        let face = faces::insert_face(c.conn(), photo, "[0.9,0.4,0.1,0.1]", "[]", 0.9, None, "test", 1).unwrap();
        c.conn().execute("UPDATE faces__faces SET person_tag_id = ?1, state = 'confirmed' WHERE id = ?2", [tag, face]).unwrap();
    });
    let send = || {
        rig.send(&[SendPhoto { cuts: vec![cut("9x16")], ..whole(photo, "Jul") }]);
        brightness(&rig.file("Jul (9x16).jpg"))
    };
    assert!((90.0..165.0).contains(&send()), "Faces is off: the middle");
    rig.with(|c| c.set_setting("modules.enabled", "ai,faces").unwrap());
    assert!(send() > 180.0);
    rig.with(|c| c.rotate_photo(photo, 180).unwrap());
    assert!(send() < 70.0, "turned with the photo");
}

#[test]
fn sending_again_replaces_the_file_under_its_old_name() {
    let mut rig = Rig::new("again");
    let (a, b) = (rig.photo("a.jpg"), rig.photo("b.jpg"));
    rig.send(&[whole(a, "Jul")]);
    let first = rig.file("Jul.jpg");
    rig.size = (300, 200);
    assert_eq!(rig.send(&[whole(a, "Nyttår"), whole(b, "jul")]), all_sent(2, 2));
    assert_ne!(rig.file("Jul.jpg"), first);
    assert_eq!((rig.sent(a), rig.sent(b)), (vec!["Jul.jpg".to_string()], vec!["jul 2.jpg".to_string()]));
    let there = photos_in(&rig.state, rig.id(), &over_the_network(), "Cabin").unwrap();
    assert_eq!(there.iter().find(|p| p.name == "Jul.jpg").unwrap().own_title.as_deref(), Some("Nyttår"));
}

#[test]
fn a_file_changed_on_the_server_is_left_alone_and_a_deleted_one_is_sent_anew() {
    let rig = Rig::new("changed");
    let photo = rig.photo("a.jpg");
    rig.send(&[whole(photo, "Jul")]);
    let client = Client::new(&rig.server.address(), TEST_KEY).unwrap();
    client.put_photo("Cabin", "Jul.jpg", b"someone else's".to_vec(), None, None).unwrap();
    let out = rig.send(&[whole(photo, "Jul")]);
    assert_eq!((out.files, out.photos, out.stopped), (0, 0, None));
    assert_eq!(out.problems, ["a.jpg, whole photo: \"Jul.jpg\" was changed on the server, so it was left alone"]);
    assert_eq!(rig.file("Jul.jpg"), b"someone else's");
    client.delete_photo("Cabin", "Jul.jpg").unwrap();
    let out = rig.send(&[whole(photo, "Jul")]);
    assert_eq!((out.files, &out.problems[..]), (0, &["a.jpg, whole photo: \"Jul.jpg\" was deleted on the server, so it was not sent again".to_string()][..]));
    let seen = SendPhoto { again: vec![None], ..whole(photo, "Jul") };
    assert_eq!(rig.send(&[seen]), all_sent(1, 1), "the user saw that, and ticked it again");
}

/// Rendering takes a while: what counts is what the server has when the file is sent.
#[test]
fn a_change_on_the_server_during_the_send_is_seen() {
    let rig = Rig::new("meanwhile");
    let (a, b) = (rig.photo("a.jpg"), rig.photo("b.jpg"));
    rig.send(&[whole(a, "Jul")]);
    let (address, frames) = (rig.server.address(), rig.frames());
    let meddles: FrameRenderer = Arc::new(move |item| {
        let client = Client::new(&address, TEST_KEY).unwrap();
        for name in ["Jul.jpg", "New.jpg"] {
            client.put_photo("Cabin", name, b"someone else's".to_vec(), None, None).unwrap();
        }
        frames(item)
    });
    let out = rig.claim(&[whole(a, "Jul"), whole(b, "New")]).unwrap().run(&over_the_network(), &meddles);
    assert_eq!((out.files, out.problems.len()), (1, 1));
    assert_eq!((rig.file("Jul.jpg"), rig.file("New.jpg")), (b"someone else's".to_vec(), b"someone else's".to_vec()));
    assert_eq!(rig.sent(b), ["New 2.jpg"]);
}

#[test]
fn what_cannot_be_sent_is_reported_and_the_rest_goes() {
    let mut rig = Rig::new("problems");
    rig.size = (400, 400);
    let (a, b, gone, film) = (rig.photo("a.jpg"), rig.photo("b.jpg"), rig.photo("gone.jpg"), rig.photo("film.mp4"));
    let others = rig.with(|c| c.create_version(b, "Mono").unwrap());
    std::fs::remove_file(rig.dir.join("photos/gone.jpg")).unwrap();
    let photos = [
        SendPhoto { version: Some(others), drawn: vec![("9x16".parse().unwrap(), DrawnCrop { rect: CropRect { x: 0.0, y: 0.0, w: 0.5, h: 0.9 }, rotation: 0 })], ..whole(a, "") },
        whole(gone, ""),
        whole(film, ""),
        SendPhoto { cuts: vec![None, cut("9x16")], ..whole(b, "") },
    ];
    let out = rig.send(&photos);
    assert_eq!((out.photos, out.files, &out.stopped), (1, 1, &None));
    assert_eq!(out.problems[..3], ["a.jpg: this version no longer exists", "gone.jpg: the original is offline", "film.mp4: a video cannot be sent"]);
    assert_eq!(out.problems[3], format!("b.jpg, whole photo: {}", render::SQUARE));
    assert_eq!(rig.sent(b), ["b (9x16).jpg"]);
    let strays: i64 = rig.with(|c| c.conn().query_row("SELECT COUNT(*) FROM chairframe__crops", [], |r| r.get(0)).unwrap());
    assert_eq!(strays, 0, "no crop of a version that is not the photo's");
}

#[test]
fn a_refused_file_does_not_stop_the_others_but_a_wrong_key_does() {
    let rig = Rig::new("refused");
    let photo = rig.photo("a.jpg");
    let wrong = |s: &mut Settings| s.key = "wrong".into();
    rig.set(wrong);
    let drawn = vec![("9x16".parse().unwrap(), DrawnCrop { rect: CropRect { x: 0.0, y: 0.0, w: 0.375, h: 1.0 }, rotation: 0 })];
    let out = rig.send(&[SendPhoto { drawn, ..whole(photo, "") }]);
    assert!(out.stopped.unwrap().contains("did not accept the key"));
    assert_eq!(rig.renders.load(Ordering::SeqCst), 0, "asked before the slow part");
    let kept = rig.with(|c| store::crop(c.conn(), photo, None, "9x16".parse().unwrap()).unwrap());
    assert!(kept.is_some(), "the crops drawn are kept");

    let refuses_whole = odd(&rig, |o| o.refuse_whole = true);
    rig.set(|s| s.key = TEST_KEY.into());
    let photos = [SendPhoto { cuts: vec![None, cut("9x16")], ..whole(photo, "") }];
    let out = rig.claim(&photos).unwrap().run(&refuses_whole, &rig.frames());
    assert_eq!(out.problems, ["a.jpg, whole photo: the server refused it: not this one"]);
    assert_eq!((out.files, out.stopped), (1, None));
}

#[test]
fn a_send_needs_an_album_a_shape_and_its_own_catalog() {
    let rig = Rig::new("needs");
    let photo = rig.photo("a.jpg");
    let claim = |album: &str, p: SendPhoto| claim_send(&rig.state, rig.id(), album, &[], &[p]).err().unwrap();
    assert_eq!(claim(" ", whole(photo, "")), "Pick an album first.");
    assert_eq!(claim("Cabin", SendPhoto { cuts: vec![], ..whole(photo, "") }), "Tick at least one shape.");
    let before = rig.id();
    let other = Catalog::open(&rig.dir.join("other.chairphoto"), &rig.dir.join("photos")).unwrap();
    *rig.state.catalog.lock().unwrap() = Some(other);
    assert_eq!(claim_send(&rig.state, before, "Cabin", &[], &[whole(photo, "")]).err().unwrap(), CATALOG_CHANGED);
    assert_eq!(picture(&rig.state, before, photo, None, &[], &rig.frames()).err().unwrap(), CATALOG_CHANGED);
    assert_eq!(open(&rig.state, before, &[photo]).err().unwrap(), CATALOG_CHANGED);
}

// ── Stopping ──────────────────────────────────────────────────────────────────

#[test]
fn cancel_stops_before_the_next_file_and_stops_only_its_own_send() {
    let rig = Rig::new("cancel");
    let photo = rig.photo("a.jpg");
    let photos = [SendPhoto { cuts: vec![None, cut("9x16")], ..whole(photo, "") }];
    let (job, other) = (rig.claim(&photos).unwrap(), rig.claim(&photos).unwrap());
    let own = job.abort_handle();
    let cancels = odd(&rig, |o| o.after_put = Some(Arc::new(move || own.store(true, Ordering::SeqCst))));
    let out = job.run(&cancels, &rig.frames());
    assert_eq!((out.files, out.stopped.as_deref()), (1, Some(SEND_CANCELLED)));
    assert_eq!(rig.sent(photo), ["a.jpg"], "what arrived is recorded");
    assert_eq!(other.run(&over_the_network(), &rig.frames()), all_sent(1, 2));
}

#[test]
fn a_switch_during_an_upload_does_not_make_the_file_a_strangers() {
    let rig = Rig::new("switch-put");
    let photo = rig.photo("a.jpg");
    rig.send(&[whole(photo, "Jul")]);
    let (state, path, root) = (rig.state.clone(), rig.dir.join("other.chairphoto"), rig.dir.join("photos"));
    let old = Arc::new(Mutex::new(None));
    let kept = old.clone();
    let switches = odd(&rig, |o| {
        o.after_put = Some(Arc::new(move || {
            let mut open = state.catalog.lock().unwrap();
            *kept.lock().unwrap() = open.replace(Catalog::open(&path, &root).unwrap());
        }))
    });
    let mut bigger = rig;
    bigger.size = (300, 200);
    let out = bigger.claim(&[whole(photo, "Jul")]).unwrap().run(&switches, &bigger.frames());
    assert_eq!((out.files, out.stopped.as_deref()), (1, Some(CATALOG_CHANGED)));
    *bigger.state.catalog.lock().unwrap() = old.lock().unwrap().take();
    bigger.size = (600, 400);
    assert_eq!(bigger.send(&[whole(photo, "Jul")]), all_sent(1, 1), "replaced, not taken for someone else's");
    assert_eq!(bigger.sent(photo), ["Jul.jpg"]);
}

#[test]
fn a_version_deleted_during_its_upload_does_not_stop_the_rest() {
    let rig = Rig::new("version-put");
    let (a, b) = (rig.photo("a.jpg"), rig.photo("b.jpg"));
    let mono = rig.with(|c| c.create_version(a, "Mono").unwrap());
    let state = rig.state.clone();
    let deletes = odd(&rig, |o| {
        o.after_put = Some(Arc::new(move || {
            let _ = state.catalog.lock().unwrap().as_ref().unwrap().delete_version(mono);
        }))
    });
    let photos = [SendPhoto { version: Some(mono), cuts: vec![None, cut("9x16")], ..whole(a, "") }, whole(b, "")];
    let out = rig.claim(&photos).unwrap().run(&deletes, &rig.frames());
    assert_eq!((out.files, out.stopped), (2, None));
    assert_eq!(out.problems, ["a.jpg, 9:16: it was deleted from the catalog"]);
    let sent = rig.with(|c| store::sent(c.conn(), a).unwrap());
    assert_eq!((sent[0].version_name.as_deref(), sent[0].sending.as_ref(), sent[0].sha256.is_empty()), (Some("Mono"), None, false));
}

/// Two sends that ran side by side would pick the same free name.
#[test]
fn sends_take_turns() {
    let rig = Rig::new("turns");
    let (a, b) = (rig.photo("a.jpg"), rig.photo("b.jpg"));
    let (first, second) = (rig.claim(&[whole(a, "Jul")]).unwrap(), rig.claim(&[whole(b, "Jul")]).unwrap());
    let second = Mutex::new(Some((second, rig.frames())));
    let started = Arc::new(Mutex::new(None));
    let (frames, thread, renders) = (rig.frames(), started.clone(), rig.renders.clone());
    let starts_the_other: FrameRenderer = Arc::new(move |item| {
        let (job, its_frames) = second.lock().unwrap().take().unwrap();
        *thread.lock().unwrap() = Some(std::thread::spawn(move || job.run(&over_the_network(), &its_frames)));
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert_eq!(renders.load(Ordering::SeqCst), 0, "the other one waits");
        frames(item)
    });
    assert_eq!(first.run(&over_the_network(), &starts_the_other), all_sent(1, 1));
    let thread = started.lock().unwrap().take().unwrap();
    assert_eq!(thread.join().unwrap(), all_sent(1, 1));
    assert_eq!((rig.sent(a), rig.sent(b)), (vec!["Jul.jpg".to_string()], vec!["Jul 2.jpg".to_string()]));
}

#[test]
fn a_catalog_switch_stops_the_send() {
    let rig = Rig::new("switch");
    let photo = rig.photo("a.jpg");
    let job = rig.claim(&[whole(photo, "")]).unwrap();
    super::super::detach_catalog_and_trip_jobs(&rig.state).unwrap();
    let other = Catalog::open(&rig.dir.join("other.chairphoto"), &rig.dir.join("photos")).unwrap();
    super::super::publish_catalog_and_reset_jobs(&rig.state, other).unwrap();
    let asked = rig.server.requests();
    assert_eq!(job.run(&over_the_network(), &rig.frames()).stopped.as_deref(), Some(CATALOG_CHANGED));
    assert_eq!(rig.server.requests(), asked, "nothing was sent or asked");
}

// ── A connection that breaks, and an older server ─────────────────────────────

/// The mock server, answering some calls differently.
#[derive(Clone, Default)]
struct Odd {
    refuse_whole: bool,
    /// The answer to an upload is lost; the file arrived or not.
    lose_answer: Option<bool>,
    old: bool,
    reject: bool,
    /// Runs when the album is looked at.
    on_look: Option<Arc<dyn Fn() + Send + Sync>>,
    /// How many times `photos` still answers.
    looks: Option<Arc<AtomicUsize>>,
    after_put: Option<Arc<dyn Fn() + Send + Sync>>,
}

struct OddServer(Client, Odd);

fn odd(_: &Rig, change: impl FnOnce(&mut Odd)) -> Connect {
    let mut how = Odd::default();
    change(&mut how);
    Arc::new(move |address, key| Ok(Box::new(OddServer(Client::new(address, key)?, how.clone()))))
}

impl Server for OddServer {
    fn features(&self) -> Result<Features, Error> {
        if self.1.old { Ok(Features::default()) } else { self.0.features() }
    }
    fn devices(&self) -> Result<Vec<Device>, Error> {
        self.0.devices()
    }
    fn albums(&self) -> Result<Vec<String>, Error> {
        self.0.albums()
    }
    fn create_album(&self, name: &str) -> Result<String, Error> {
        self.0.create_album(name)
    }
    fn photos(&self, album: &str) -> Result<Vec<Photo>, Error> {
        self.1.on_look.iter().for_each(|f| f());
        if let Some(left) = &self.1.looks {
            if left.load(Ordering::SeqCst) == 0 {
                return Err(Error::Unreachable("gone".into()));
            }
            left.fetch_sub(1, Ordering::SeqCst);
        }
        self.0.photos(album)
    }
    fn put_photo(&self, album: &str, name: &str, jpeg: Vec<u8>, shape: Option<Shape>, title: Option<&str>) -> Result<Photo, Error> {
        if self.1.refuse_whole && shape.is_none() {
            return Err(Error::Refused("not this one".into()));
        }
        let lost = || Err(Error::Unreachable("it took too long".into()));
        if self.1.lose_answer == Some(false) {
            return lost();
        }
        let mut answer = self.0.put_photo(album, name, jpeg, shape, title);
        if let (true, Ok(photo)) = (self.1.reject, &mut answer) {
            (photo.status, photo.detail) = ("rejected".into(), Some("not a picture".into()));
        }
        self.1.after_put.iter().for_each(|f| f());
        if self.1.lose_answer.is_some() { lost() } else { answer }
    }
    fn delete_photo(&self, album: &str, name: &str) -> Result<bool, Error> {
        self.0.delete_photo(album, name)
    }
}

#[test]
fn a_file_whose_answer_was_lost_counts_when_it_arrived() {
    let rig = Rig::new("lost");
    let photo = rig.photo("a.jpg");
    let run = |arrived| rig.claim(&[whole(photo, "")]).unwrap().run(&odd(&rig, |o| o.lose_answer = Some(arrived)), &rig.frames());
    let out = run(false);
    assert_eq!((out.files, out.stopped.as_deref()), (0, Some("The ChairFrame server does not answer: it took too long")));
    assert_eq!(run(true), all_sent(1, 1));
    assert_eq!(rig.sent(photo), ["a.jpg"], "under the name it was first tried with");
}

/// A replacement that never arrived is not mistaken for the file it was to replace.
#[test]
fn a_replacement_that_did_not_arrive_is_not_called_sent() {
    let mut rig = Rig::new("lost-replacement");
    let photo = rig.photo("a.jpg");
    rig.send(&[whole(photo, "")]);
    rig.size = (300, 200);
    let out = rig.claim(&[whole(photo, "")]).unwrap().run(&odd(&rig, |o| o.lose_answer = Some(false)), &rig.frames());
    assert_eq!((out.files, out.stopped.is_some()), (0, true));
    assert_eq!(rig.send(&[whole(photo, "")]), all_sent(1, 1), "and the old one is still ours to replace");
}

/// The file arrived, but the connection was gone before anyone could tell.
#[test]
fn a_file_that_arrived_unnoticed_is_replaced_the_next_time() {
    let mut rig = Rig::new("unnoticed");
    let photo = rig.photo("a.jpg");
    let photos = [whole(photo, "Jul")];
    for size in [(600, 400), (300, 200)] {
        rig.size = size;
        let breaks = odd(&rig, |o| (o.lose_answer, o.looks) = (Some(true), Some(Arc::new(AtomicUsize::new(2)))));
        let out = rig.claim(&photos).unwrap().run(&breaks, &rig.frames());
        assert_eq!((out.files, out.stopped.is_some()), (0, true));
    }
    rig.size = (450, 300);
    assert_eq!(rig.send(&photos), all_sent(1, 1));
    let there = photos_in(&rig.state, rig.id(), &over_the_network(), "Cabin").unwrap();
    assert_eq!(there.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["Jul.jpg"], "no second one beside it");
}

#[test]
fn a_file_the_server_cannot_show_is_a_problem_and_not_a_sent_one() {
    let rig = Rig::new("rejected");
    let photo = rig.photo("a.jpg");
    let out = rig.claim(&[whole(photo, "")]).unwrap().run(&odd(&rig, |o| o.reject = true), &rig.frames());
    assert_eq!((out.photos, out.files, out.stopped), (0, 0, None));
    assert_eq!(out.problems, ["a.jpg, whole photo: the server cannot show it: not a picture"]);
}

#[test]
fn an_older_server_is_not_told_shapes_or_titles() {
    let rig = Rig::new("old");
    let photo = rig.photo("a.jpg");
    rig.claim(&[SendPhoto { cuts: vec![cut("9x16")], ..whole(photo, "Jul") }]).unwrap().run(&odd(&rig, |o| o.old = true), &rig.frames());
    let there = photos_in(&rig.state, rig.id(), &over_the_network(), "Cabin").unwrap();
    assert_eq!((there[0].name.as_str(), &there[0].shape, &there[0].own_title), ("Jul (9x16).jpg", &None, &None));
}

// ── What the file says ────────────────────────────────────────────────────────

fn says(jpeg: &[u8], text: &str) -> bool {
    String::from_utf8_lossy(jpeg).contains(text)
}

fn has_position(jpeg: &[u8]) -> bool {
    let exif = exif::Reader::new().read_from_container(&mut std::io::Cursor::new(jpeg)).unwrap();
    exif.get_field(exif::Tag::GPSLatitude, exif::In::PRIMARY).is_some()
}

#[test]
fn the_position_and_the_place_go_along_unless_turned_off_and_people_only_when_asked() {
    let rig = Rig::new("meta");
    let photo = rig.photo("a.jpg");
    rig.with(|c| {
        let sql = "UPDATE photos SET gps_latitude = 59.9, gps_longitude = 10.7, iptc_city = 'Larvik', iptc_country = 'Norge' WHERE id = ?1";
        c.conn().execute(sql, [photo]).unwrap();
    });
    #[cfg(feature = "faces")]
    rig.with(|c| {
        use crate::plugins::faces::store as faces;
        faces::ensure_schema(c.conn()).unwrap();
        for (name, state) in [("Kari", "confirmed"), ("Guess", "suggested"), ("Nobody", "ignored")] {
            let tag = c.create_tag(&format!("People|{name}")).unwrap();
            let face = faces::insert_face(c.conn(), photo, "[0.1,0.1,0.2,0.2]", "[]", 0.9, None, "test", 1).unwrap();
            c.conn().execute("UPDATE faces__faces SET person_tag_id = ?1, state = ?2 WHERE id = ?3", rusqlite::params![tag, state, face]).unwrap();
        }
    });
    rig.send(&[whole(photo, "Jul")]);
    let file = rig.file("Jul.jpg");
    assert!(has_position(&file) && says(&file, "Larvik") && says(&file, "Norge") && !says(&file, "Kari"));

    rig.set(|s| (s.gps, s.place, s.people) = (false, false, true));
    rig.send(&[whole(photo, "Jul")]);
    let file = rig.file("Jul.jpg");
    assert!(!has_position(&file) && !says(&file, "Larvik") && !says(&file, "Norge"));
    assert_eq!(says(&file, "Kari"), cfg!(feature = "faces"));
    assert!(!says(&file, "Guess") && !says(&file, "Nobody"), "only confirmed names");
}

// ── Where a photo is ──────────────────────────────────────────────────────────

impl Rig {
    fn client(&self) -> Client {
        Client::new(&self.server.address(), TEST_KEY).unwrap()
    }

    /// The versions the catalog says were published to ChairFrame, and what the filter finds.
    fn publications(&self, photo: i64) -> (Vec<Option<String>>, bool) {
        self.with(|c| {
            let mut names: Vec<_> = c.list_publications(photo).unwrap().into_iter().filter(|p| p.platform == PLATFORM).map(|p| p.version_name).collect();
            names.sort();
            (names, c.published_platforms().unwrap().iter().any(|p| p == PLATFORM))
        })
    }

    /// The records of the photo's files in this album.
    fn ids(&self, photo: i64, album: &str) -> Vec<i64> {
        self.with(|c| store::sent(c.conn(), photo).unwrap()).into_iter().filter(|s| s.album == album).map(|s| s.id).collect()
    }

    fn remove(&self, photo: i64, album: &str) -> Result<Removed, String> {
        remove(&self.state, self.id(), &over_the_network(), &self.ids(photo, album))
    }

    fn files(&self) -> Vec<String> {
        self.client().photos("Cabin").unwrap().into_iter().map(|p| p.name).collect()
    }

    fn published(&self, photo: i64) -> Published {
        published(&self.state, self.id(), photo).unwrap()
    }
}

fn removed(files: usize) -> Removed {
    Removed { files, ..Default::default() }
}

#[test]
fn a_photo_is_published_while_any_of_its_files_is_left() {
    let rig = Rig::new("published");
    let photo = rig.photo("a.jpg");
    let mono = rig.with(|c| c.create_version(photo, "Mono").unwrap());
    create_album(&rig.state, rig.id(), &over_the_network(), "Home").unwrap();
    let both = [SendPhoto { cuts: vec![cut("9x16"), None], ..whole(photo, "Jul") }, SendPhoto { version: Some(mono), ..whole(photo, "Mono") }];
    rig.send(&both);
    claim_send(&rig.state, rig.id(), "Home", &[], &[whole(photo, "Jul")]).unwrap().run(&over_the_network(), &rig.frames());
    assert_eq!(rig.publications(photo), (vec![None, Some("Mono".into())], true));
    let p = rig.published(photo);
    let mut names: Vec<_> = p.albums.iter().map(|a| (a.album.as_str(), a.versions.len(), a.ids.len())).collect();
    names.sort();
    assert_eq!((names, p.marks.len()), (vec![("Cabin", 2, 3), ("Home", 1, 1)], 0));

    assert_eq!(rig.remove(photo, "Cabin").unwrap(), removed(3));
    assert!(rig.client().photos("Cabin").unwrap().is_empty());
    assert_eq!(rig.client().photos("Home").unwrap().len(), 1, "another album's files stay");
    assert_eq!(rig.publications(photo), (vec![None], true), "the original is in Home still");
    assert_eq!(rig.remove(photo, "Home").unwrap().files, 1);
    assert_eq!(rig.publications(photo), (vec![], false));
    assert!(rig.published(photo).albums.is_empty() && rig.published(photo).marks.is_empty());
}

#[test]
fn removing_leaves_what_someone_else_made_of_a_file() {
    let rig = Rig::new("remove-changed");
    let (photo, other) = (rig.photo("a.jpg"), rig.photo("b.jpg"));
    rig.send(&[SendPhoto { cuts: vec![cut("9x16"), cut("16x10"), None], ..whole(photo, "Jul") }, whole(other, "Aug")]);
    let client = rig.client();
    let theirs = rig.file("Aug.jpg");
    client.put_photo("Cabin", "Jul.jpg", theirs.clone(), None, None).unwrap();
    client.delete_photo("Cabin", "Jul (9x16).jpg").unwrap();
    let out = rig.remove(photo, "Cabin").unwrap();
    assert_eq!(out, Removed { files: 1, gone: 1, left: vec!["Jul.jpg".into()], ..removed(0) });
    assert_eq!(rig.file("Jul.jpg"), theirs);
    assert_eq!(rig.file("Aug.jpg"), theirs, "nor is another photo's file touched");
    assert_eq!((rig.publications(photo).0.len(), rig.publications(other).0.len()), (0, 1));
}

#[test]
fn an_album_deleted_on_the_server_can_be_removed_here() {
    let rig = Rig::new("remove-album");
    let photo = rig.photo("a.jpg");
    rig.send(&[whole(photo, "Jul")]);
    let ids = rig.ids(photo, "Cabin");
    let gone = |listed: bool| -> Connect {
        let address = rig.server.address();
        Arc::new(move |_, _| Ok(Box::new(NoAlbum(Client::new(&address, TEST_KEY)?, listed))))
    };
    // A server that has the album but not the call: nothing is known to be gone.
    assert!(remove(&rig.state, rig.id(), &gone(true), &ids).unwrap_err().contains("did not find it"));
    assert_eq!(rig.sent(photo), ["Jul.jpg"]);
    assert_eq!(remove(&rig.state, rig.id(), &gone(false), &ids).unwrap(), Removed { gone: 1, ..removed(0) });
    assert!(rig.sent(photo).is_empty() && rig.publications(photo).0.is_empty());
}

/// Answers 404 for an album's photos.
struct NoAlbum(Client, bool);

impl Server for NoAlbum {
    fn features(&self) -> Result<Features, Error> {
        self.0.features()
    }
    fn devices(&self) -> Result<Vec<Device>, Error> {
        self.0.devices()
    }
    fn albums(&self) -> Result<Vec<String>, Error> {
        if self.1 { self.0.albums() } else { Ok(vec!["Other".into()]) }
    }
    fn create_album(&self, name: &str) -> Result<String, Error> {
        self.0.create_album(name)
    }
    fn photos(&self, _: &str) -> Result<Vec<Photo>, Error> {
        Err(Error::NotFound("no such album".into()))
    }
    fn put_photo(&self, album: &str, name: &str, jpeg: Vec<u8>, shape: Option<Shape>, title: Option<&str>) -> Result<Photo, Error> {
        self.0.put_photo(album, name, jpeg, shape, title)
    }
    fn delete_photo(&self, _: &str, _: &str) -> Result<bool, Error> {
        panic!("nothing is there to delete")
    }
}

#[test]
fn without_the_server_or_during_a_send_nothing_is_removed() {
    let rig = Rig::new("remove-down");
    let photo = rig.photo("a.jpg");
    rig.send(&[whole(photo, "Jul")]);
    let ids = rig.ids(photo, "Cabin");
    let down: Connect = Arc::new(|_, _| Ok(Box::new(Client::new("http://127.0.0.1:1", TEST_KEY)?)));
    assert!(remove(&rig.state, rig.id(), &down, &ids).unwrap_err().contains("does not answer"));
    // From inside a send's render, so that the send is surely under way.
    let (state, id, frames, files) = (rig.state.clone(), rig.id(), rig.frames(), ids.clone());
    let tries: FrameRenderer = Arc::new(move |item| {
        let refused = remove(&state, id, &over_the_network(), &files).unwrap_err();
        assert!(refused.contains("busy sending"), "{refused}");
        frames(item)
    });
    assert_eq!(rig.claim(&[whole(photo, "Jul")]).unwrap().run(&over_the_network(), &tries), all_sent(1, 1));
    assert_eq!((rig.sent(photo).len(), rig.publications(photo).0.len()), (1, 1));
}

/// The switch lands while the server is asked: the answer is for a catalog that is closed.
#[test]
fn a_catalog_switch_stops_a_removal() {
    let rig = Rig::new("remove-switch");
    let photo = rig.photo("a.jpg");
    rig.send(&[whole(photo, "Jul")]);
    let (read, state, ids) = (rig.id(), rig.state.clone(), rig.ids(photo, "Cabin"));
    let (path, root) = (rig.dir.join("other.chairphoto"), rig.dir.join("photos"));
    let old = Arc::new(Mutex::new(None));
    let (kept, address) = (old.clone(), rig.server.address());
    let switches: Connect = Arc::new(move |_, _| {
        // After the settings were read, before the files are.
        let mut open = state.catalog.lock().unwrap();
        if kept.lock().unwrap().is_none() {
            let other = Catalog::open(&path, &root).unwrap();
            *kept.lock().unwrap() = open.replace(other);
        }
        Ok(Box::new(Client::new(&address, TEST_KEY)?))
    });
    assert_eq!(remove(&rig.state, read, &switches, &ids).unwrap_err(), CATALOG_CHANGED);
    assert_eq!(rig.client().photos("Cabin").unwrap().len(), 1);
    *rig.state.catalog.lock().unwrap() = old.lock().unwrap().take();
    assert_eq!(rig.sent(photo), ["Jul.jpg"]);
}

#[test]
fn a_file_that_may_have_arrived_is_listed_but_not_published() {
    let rig = Rig::new("unpublished");
    let photo = rig.photo("a.jpg");
    let send = |odds: Connect| rig.claim(&[whole(photo, "Jul")]).unwrap().run(&odds, &rig.frames());
    let now = || {
        let files: Vec<_> = rig.published(photo).albums.into_iter().flat_map(|a| a.versions).flat_map(|v| v.files).map(|f| f.1).collect();
        (files, rig.publications(photo).0.len())
    };
    // The server said no: surely not there.
    send(odd(&rig, |o| o.refuse_whole = true));
    assert_eq!(now(), (vec![], 0));
    // It arrived, and nobody could tell.
    send(odd(&rig, |o| (o.lose_answer, o.looks) = (Some(true), Some(Arc::new(AtomicUsize::new(2))))));
    assert_eq!((now(), rig.files()), ((vec![Arrival::Unsure], 0), vec!["Jul.jpg".into()]));
    assert_eq!(rig.remove(photo, "Cabin").unwrap(), removed(1), "so it can be taken away");
    assert!(rig.files().is_empty());

    // It arrived unnoticed, and what is to replace it is refused: the first one is there.
    send(odd(&rig, |o| (o.lose_answer, o.looks) = (Some(true), Some(Arc::new(AtomicUsize::new(2))))));
    send(odd(&rig, |o| o.refuse_whole = true));
    assert_eq!(now(), (vec![Arrival::Shown], 1));

    // What replaces it cannot be shown; then the answer to another try is lost.
    send(odd(&rig, |o| o.reject = true));
    assert_eq!(now(), (vec![Arrival::Rejected], 0));
    assert_eq!(rig.send(&[whole(photo, "Jul")]), all_sent(1, 1), "and it is still ours to replace");
    assert_eq!((now(), rig.files().len()), ((vec![Arrival::Shown], 1), 1));
}

/// The same photo sent to two servers makes the same file on both: neither is taken for the
/// other's.
#[test]
fn a_file_on_another_server_is_neither_forgotten_nor_mistaken() {
    let rig = Rig::new("two-servers");
    let photo = rig.photo("a.jpg");
    rig.send(&[whole(photo, "Jul")]);
    let (first, second) = (rig.server.address(), TestServer::start());
    let elsewhere = Removed { elsewhere: 1, ..removed(0) };
    rig.set(|s| s.address = second.address());
    assert_eq!(rig.remove(photo, "Cabin").unwrap(), elsewhere);
    create_album(&rig.state, rig.id(), &over_the_network(), "Cabin").unwrap();
    // Another version with the very same pixels and title, and then the original.
    let copy = rig.with(|c| c.create_version(photo, "Copy").unwrap());
    rig.send(&[SendPhoto { version: Some(copy), ..whole(photo, "Jul") }]);
    assert_eq!(second.file("Cabin", "Jul.jpg"), Some(rig.file("Jul.jpg")));
    rig.send(&[whole(photo, "Jul")]);
    let on = |server: &str| {
        let sent = rig.with(|c| store::sent(c.conn(), photo).unwrap());
        let mut names: Vec<_> = sent.into_iter().filter(|s| s.server == server).map(|s| (s.name, s.version_name)).collect();
        names.sort();
        names
    };
    let copys = ("Jul.jpg".to_string(), Some("Copy".to_string()));
    assert_eq!((on(&first), on(&second.address())), (vec![("Jul.jpg".into(), None)], vec![("Jul 2.jpg".into(), None), copys]));

    let ids: Vec<i64> = rig.published(photo).albums.into_iter().find(|a| a.elsewhere.is_some()).unwrap().ids;
    let remove_those = || remove(&rig.state, rig.id(), &over_the_network(), &ids).unwrap();
    assert_eq!(remove_those(), elsewhere);
    assert!(second.file("Cabin", "Jul.jpg").is_some() && rig.server.file("Cabin", "Jul.jpg").is_some());
    rig.set(|s| s.address = first.clone());
    assert_eq!(remove_those(), removed(1));
    assert!(second.file("Cabin", "Jul.jpg").is_some() && rig.server.file("Cabin", "Jul.jpg").is_none());
}

#[test]
fn a_server_that_moved_keeps_its_files() {
    let rig = Rig::new("moved");
    let photo = rig.photo("a.jpg");
    rig.send(&[whole(photo, "Jul"), whole(rig.photo("b.jpg"), "Aug")]);
    let old = rig.server.address();
    rig.set(|s| s.address = format!("{}/", old.replace("127.0.0.1", "localhost")));
    let new = old.replace("127.0.0.1", "localhost");
    let left = || leftovers(&rig.state, rig.id()).unwrap();
    assert_eq!(left().elsewhere, [(old.clone(), 2)]);
    assert!(server_moved(&rig.state, rig.id(), &old, "http://somewhere").is_err());
    assert_eq!(left().elsewhere, [(old.clone(), 2)]);
    assert_eq!(server_moved(&rig.state, rig.id(), &old, &new), Ok(0));
    assert!(left().elsewhere.is_empty());
    assert_eq!(rig.published(photo).albums[0].elsewhere, None);
    assert_eq!(rig.send(&[whole(photo, "Jul")]), all_sent(1, 1));
    assert_eq!(rig.files().len(), 2, "replaced");
    // A file deleted there is not sent again unasked.
    rig.client().delete_photo("Cabin", "Jul.jpg").unwrap();
    assert_eq!(rig.send(&[whole(photo, "Jul")]).files, 0);
    forget(&rig.state, rig.id(), &rig.ids(photo, "Cabin")).unwrap();
    assert!(rig.publications(photo).0.is_empty());
}

/// Sent again before the user said that the server moved: there are two files, and either can
/// be deleted without the other being forgotten.
#[test]
fn a_second_file_from_before_the_move_does_not_hide_the_first() {
    let rig = Rig::new("moved-late");
    let photo = rig.photo("a.jpg");
    let old = rig.server.address();
    let new = old.replace("127.0.0.1", "localhost");
    rig.send(&[whole(photo, "Jul")]);
    rig.set(|s| s.address = new.clone());
    rig.send(&[whole(photo, "Jul")]);
    assert_eq!(rig.files().len(), 2);
    server_moved(&rig.state, rig.id(), &old, &new).unwrap();
    rig.client().delete_photo("Cabin", "Jul 2.jpg").unwrap();
    assert_eq!(rig.send(&[SendPhoto { again: vec![None], ..whole(photo, "Jul") }]), all_sent(1, 1));
    assert_eq!(rig.files(), ["Jul.jpg"], "replaced");
    assert_eq!(rig.remove(photo, "Cabin").unwrap(), Removed { gone: 1, ..removed(1) });
    assert!(rig.files().is_empty());
}

/// The same, with the first file changed on the server: it is still there, so it says no more
/// than that, and neither record is dropped.
#[test]
fn a_changed_file_is_not_forgotten_with_a_deleted_one() {
    let rig = Rig::new("moved-changed");
    let photo = rig.photo("a.jpg");
    let old = rig.server.address();
    let new = old.replace("127.0.0.1", "localhost");
    rig.send(&[whole(photo, "Jul")]);
    rig.set(|s| s.address = new.clone());
    rig.send(&[whole(photo, "Jul")]);
    server_moved(&rig.state, rig.id(), &old, &new).unwrap();
    rig.client().delete_photo("Cabin", "Jul 2.jpg").unwrap();
    rig.client().put_photo("Cabin", "Jul.jpg", b"someone else's".to_vec(), None, None).unwrap();
    let out = rig.send(&[SendPhoto { again: vec![None], ..whole(photo, "Jul") }]);
    assert_eq!(out.problems, ["a.jpg, whole photo: \"Jul.jpg\" was changed on the server, so it was left alone"]);
    assert_eq!((rig.sent(photo).len(), rig.file("Jul.jpg")), (2, b"someone else's".to_vec()));
}

#[test]
fn an_address_is_the_same_however_it_was_typed() {
    let server = |a: &str| Settings { address: a.into(), ..Default::default() }.server();
    assert_eq!(server(" HTTP://Frames:8090/ "), "http://frames:8090");
    assert_eq!(server("http://Frames/House/"), "http://frames/House");
    assert_eq!(server(""), "");
}

#[test]
fn files_of_a_photo_that_left_the_catalog_can_be_removed_or_found_again() {
    let rig = Rig::new("strays");
    let (a, b) = (rig.photo("a.jpg"), rig.photo("b.jpg"));
    rig.send(&[whole(a, "Jul"), whole(b, "Aug")]);
    let uuid: String = rig.with(|c| c.conn().query_row("SELECT uuid FROM photos WHERE id = ?1", [a], |r| r.get(0)).unwrap());
    rig.with(|c| (c.remove_photo(a).unwrap(), c.remove_photo(b).unwrap()));
    let names = || leftovers(&rig.state, rig.id()).unwrap().strays.into_iter().map(|s| s.name).collect::<Vec<_>>();
    assert_eq!(names(), ["Aug.jpg", "Jul.jpg"]);

    // Imported again, with the identity its sidecar kept.
    let again = rig.photo("a.jpg");
    rig.with(|c| c.conn().execute("UPDATE photos SET uuid = ?1 WHERE id = ?2", rusqlite::params![uuid, again]).unwrap());
    assert_eq!(rig.published(again).albums[0].ids.len(), 1);
    assert_eq!((rig.publications(again), names()), ((vec![None], true), vec!["Aug.jpg".to_string()]));
    assert_eq!(rig.send(&[whole(again, "Jul")]), all_sent(1, 1));
    assert_eq!(rig.files().len(), 2, "replaced, with no second one beside it");

    let ids: Vec<i64> = leftovers(&rig.state, rig.id()).unwrap().strays.iter().map(|s| s.id).collect();
    assert_eq!(remove(&rig.state, rig.id(), &over_the_network(), &ids).unwrap(), removed(1));
    assert_eq!((names(), rig.files()), (vec![], vec!["Jul.jpg".into()]));
}

#[test]
fn a_photo_removed_during_its_upload_does_not_stop_the_rest() {
    let rig = Rig::new("photo-put");
    let (a, b) = (rig.photo("a.jpg"), rig.photo("b.jpg"));
    let state = rig.state.clone();
    let removes = odd(&rig, |o| {
        o.after_put = Some(Arc::new(move || {
            let _ = state.catalog.lock().unwrap().as_ref().unwrap().remove_photo(a);
        }))
    });
    let out = rig.claim(&[whole(a, ""), whole(b, "")]).unwrap().run(&removes, &rig.frames());
    assert_eq!(out, all_sent(2, 2));
    assert_eq!(leftovers(&rig.state, rig.id()).unwrap().strays.len(), 1);
}

#[test]
fn a_photo_whose_id_was_used_again_is_not_taken_for_it() {
    let rig = Rig::new("photo-id");
    let a = rig.photo("a.jpg");
    let path = rig.dir.join("photos/new.jpg");
    std::fs::write(&path, b"x").unwrap();
    let (state, frames) = (rig.state.clone(), rig.frames());
    let swaps: FrameRenderer = Arc::new(move |item| {
        let open = state.catalog.lock().unwrap();
        let c = open.as_ref().unwrap();
        c.remove_photo(a).unwrap();
        assert_eq!(c.upsert_photo(&path, None, 0, 1).unwrap().id, a);
        drop(open);
        frames(item)
    });
    let out = rig.claim(&[whole(a, "")]).unwrap().run(&over_the_network(), &swaps);
    assert_eq!((out.files, out.problems.len(), rig.files().len()), (0, 1, 0));
}

/// SQLite gives a deleted version's id to the next one, of whatever photo.
#[test]
fn a_version_whose_id_was_used_again_is_not_taken_for_it() {
    let rig = Rig::new("version-id");
    let (a, b) = (rig.photo("a.jpg"), rig.photo("b.jpg"));
    let mono = rig.with(|c| c.create_version(a, "Mono").unwrap());
    let (state, frames) = (rig.state.clone(), rig.frames());
    let swaps: FrameRenderer = Arc::new(move |item| {
        let open = state.catalog.lock().unwrap();
        let c = open.as_ref().unwrap();
        c.delete_version(mono).unwrap();
        assert_eq!(c.create_version(b, "Other").unwrap(), mono);
        drop(open);
        frames(item)
    });
    let out = rig.claim(&[SendPhoto { version: Some(mono), ..whole(a, "") }]).unwrap().run(&over_the_network(), &swaps);
    assert_eq!((out.files, &out.problems[..]), (0, &["a.jpg, whole photo: it was deleted from the catalog".to_string()][..]));
    assert!(rig.files().is_empty() && rig.publications(a).0.is_empty());
}

/// The first file is deleted, then another catalog opens: the second stays, and is recorded.
#[test]
fn a_switch_between_two_deletes_keeps_the_rest() {
    let rig = Rig::new("remove-between");
    let photo = rig.photo("a.jpg");
    rig.send(&[SendPhoto { cuts: vec![cut("9x16"), None], ..whole(photo, "Jul") }]);
    let (ids, read, state) = (rig.ids(photo, "Cabin"), rig.id(), rig.state.clone());
    let (path, root) = (rig.dir.join("other.chairphoto"), rig.dir.join("photos"));
    let old = Arc::new(Mutex::new(None));
    let kept = old.clone();
    // On the second look at the album.
    let looks = Arc::new(AtomicUsize::new(0));
    let switches = odd(&rig, |o| {
        o.on_look = Some(Arc::new(move || {
            if looks.fetch_add(1, Ordering::SeqCst) == 1 {
                *kept.lock().unwrap() = state.catalog.lock().unwrap().replace(Catalog::open(&path, &root).unwrap());
            }
        }))
    });
    let out = remove(&rig.state, read, &switches, &ids).unwrap();
    assert_eq!((out.files, out.stopped.as_deref()), (1, Some(CATALOG_CHANGED)));
    assert_eq!(rig.files().len(), 1);
    *rig.state.catalog.lock().unwrap() = old.lock().unwrap().take();
    assert_eq!(rig.remove(photo, "Cabin").unwrap(), removed(1));
}

#[test]
fn a_deleted_versions_files_keep_its_name_and_can_be_removed() {
    let rig = Rig::new("orphans");
    let photo = rig.photo("a.jpg");
    let mono = rig.with(|c| c.create_version(photo, "Mono").unwrap());
    rig.send(&[SendPhoto { version: Some(mono), ..whole(photo, "Jul") }]);
    rig.with(|c| c.rename_version(mono, "Silver").unwrap());
    rig.send(&[SendPhoto { version: Some(mono), cuts: vec![cut("9x16")], ..whole(photo, "Jul") }]);
    rig.with(|c| c.delete_version(mono).unwrap());
    let p = rig.published(photo);
    let versions: Vec<_> = p.albums[0].versions.iter().map(|v| (v.name.as_deref(), v.files.len())).collect();
    assert_eq!((versions, p.marks.len()), (vec![(Some("Silver"), 2)], 0));
    assert_eq!(rig.remove(photo, "Cabin").unwrap(), removed(2));
    assert!(rig.publications(photo).0.is_empty());
}

#[test]
fn a_mark_made_by_hand_is_shown_as_one() {
    let rig = Rig::new("marks");
    let photo = rig.photo("a.jpg");
    rig.with(|c| c.record_publication(photo, None, PLATFORM, None).unwrap());
    rig.with(|c| c.record_publication(photo, None, "flickr", None).unwrap());
    let p = rig.published(photo);
    assert_eq!((p.albums.len(), p.marks.len()), (0, 1));
}

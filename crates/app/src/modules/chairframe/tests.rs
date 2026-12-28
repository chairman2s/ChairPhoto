//! Headless tests of the ChairFrame module: the publish form, the sender and the preferences.
//! The server is [`House`], in memory, behind core's `Server`; no test uses the network
//! (core's own tests drive the real client against a loopback server). The renders are plain
//! pictures, so no test needs a decoder.

use super::form::SendForm;
use super::published::PublishedPanel;
use super::settings::ChairframeSettings;
use super::{Backend, ChairframeModule, Sender, CHAIRFRAME_ID};
use crate::modules::dialog::{self, DialogHost};
use crate::modules::panel::open_publish_dialog;
use crate::modules::tests::settle_dialog;
use crate::modules::{Module, ModuleHost, ModuleRegistry, RestoredCatalog};
use crate::storage::Runner;
use crate::tests::{colliding_catalog, core_switch, deliver_switch, start, App, TempDir};
use chairphoto_core::app::chairframe::{read_settings, save_settings, Server, Settings};
use chairphoto_core::app::{catalog_identity, CoreEvent, EventSink as _};
use chairphoto_core::catalog::Catalog;
use chairphoto_core::chairframe::client::{Device, Error, Features, Photo};
use chairphoto_core::chairframe::shape::{Cut, Shape};
use chairphoto_core::chairframe::store;
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

// ── The house ─────────────────────────────────────────────────────────────────

/// The server's side: a portrait EO1 and a landscape Exibel, and its albums' files.
#[derive(Default)]
struct House {
    albums: Vec<String>,
    /// (album, file)
    files: Vec<(String, Photo)>,
    down: bool,
    /// Frames that are no longer in the house.
    unplugged: Vec<String>,
    /// Every (address, key) connected to.
    connected: Vec<(String, String)>,
    /// The size of every file sent, in order.
    sizes: Vec<(u32, u32)>,
}

struct Door(Arc<Mutex<House>>);

impl Door {
    fn open(&self) -> Result<std::sync::MutexGuard<'_, House>, Error> {
        let house = self.0.lock().unwrap();
        if house.down { Err(Error::Unreachable("no route".into())) } else { Ok(house) }
    }
}

impl Server for Door {
    fn features(&self) -> Result<Features, Error> {
        self.open().map(|_| Features { sizes: true, shape: true, title: true })
    }
    fn devices(&self) -> Result<Vec<Device>, Error> {
        let frame = |name: &str, size, portrait| Device { id: name.into(), name: name.into(), size: Some(size), portrait: Some(portrait), eink: false };
        self.open().map(|h| {
            let mut frames = vec![frame("EO1", (1080, 1920), true), frame("Exibel", (1280, 800), false)];
            frames.retain(|f| !h.unplugged.contains(&f.name));
            frames
        })
    }
    fn albums(&self) -> Result<Vec<String>, Error> {
        self.open().map(|h| h.albums.clone())
    }
    fn create_album(&self, name: &str) -> Result<String, Error> {
        self.open()?.albums.push(name.into());
        Ok(name.into())
    }
    fn photos(&self, album: &str) -> Result<Vec<Photo>, Error> {
        self.open().map(|h| h.files.iter().filter(|(a, _)| a == album).map(|(_, p)| p.clone()).collect())
    }
    fn put_photo(&self, album: &str, name: &str, jpeg: Vec<u8>, shape: Option<Shape>, title: Option<&str>) -> Result<Photo, Error> {
        let mut house = self.open()?;
        let seen = image::load_from_memory(&jpeg).unwrap();
        house.sizes.push((seen.width(), seen.height()));
        let photo = Photo {
            album: album.into(),
            name: name.into(),
            sha256: format!("{}-{}", jpeg.len(), house.sizes.len()),
            status: "waiting".into(),
            detail: None,
            shape: shape.map(|s| s.to_string()),
            own_title: title.map(Into::into),
            frames: vec![],
            unchanged: false,
        };
        house.files.retain(|(a, p)| (a.as_str(), p.name.as_str()) != (album, name));
        house.files.push((album.into(), photo.clone()));
        Ok(photo)
    }
    fn delete_photo(&self, album: &str, name: &str) -> Result<bool, Error> {
        let mut house = self.open()?;
        let before = house.files.len();
        house.files.retain(|(a, p)| (a.as_str(), p.name.as_str()) != (album, name));
        Ok(house.files.len() < before)
    }
}

// ── Fixtures ──────────────────────────────────────────────────────────────────

fn cut(text: &str) -> Cut {
    Some(text.parse().unwrap())
}

fn work(cx: &mut TestAppContext) {
    cx.run_until_parked();
    while step(cx) > 0 {}
}

fn step(cx: &mut TestAppContext) -> usize {
    let ran = cx.update(|cx| Runner::get(cx).run_pending());
    cx.run_until_parked();
    ran
}

struct Rig {
    app: App,
    dir: TempDir,
    ids: Vec<i64>,
    house: Arc<Mutex<House>>,
    backend: Backend,
    sender: Entity<Sender>,
}

impl Rig {
    /// `n` photos, all selected, in a catalog set up for a server with the albums Cabin and
    /// Home. Every photo renders 1500×1000.
    fn new(tag: &str, n: usize, cx: &mut TestAppContext) -> Rig {
        let dir = TempDir::new(tag);
        let app = start(cx);
        let (db, root) = (dir.0.join("photos.chairphoto"), dir.0.join("photos"));
        std::fs::create_dir_all(&root).unwrap();
        let catalog = Catalog::open(&db, &root).unwrap();
        let ids = (0..n)
            .map(|i| {
                let p = root.join(format!("p{i}.jpg"));
                std::fs::write(&p, "x").unwrap();
                catalog.upsert_photo(&p, None, 0, 1).unwrap().id
            })
            .collect();
        *app.state.catalog.lock().unwrap() = Some(catalog);
        let settings = Settings { address: "http://house:8090".into(), key: "k".into(), ..Settings::default() };
        save_settings(&app.state, catalog_identity(&app.state).unwrap(), &settings).unwrap();
        app.state.send(CoreEvent::CatalogSwitched(db.to_string_lossy().to_string()));
        work(cx);
        app.wired.shell.update(cx, |s, cx| {
            s.library.select_all();
            cx.notify();
        });
        let house = Arc::new(Mutex::new(House { albums: vec!["Cabin".into(), "Home".into()], ..House::default() }));
        let backend = backend(&house);
        let (model, shell, b) = (app.wired.model.clone(), app.wired.shell.clone(), backend.clone());
        let sender = cx.new(|cx| Sender::new(DialogHost::new(&model, &shell, None, cx), b, cx));
        Rig { app, dir, ids, house, backend, sender }
    }

    /// The form in a dialog, with everything it asked for at the start answered.
    fn form(&self, cx: &mut TestAppContext) -> Entity<SendForm> {
        let form = self.form_unanswered(cx);
        work(cx);
        form
    }

    fn form_unanswered(&self, cx: &mut TestAppContext) -> Entity<SendForm> {
        let form = cx
            .update_window(self.app.window(), |_, window, cx| {
                let host = DialogHost::new(&self.app.wired.model, &self.app.wired.shell, None, cx);
                let form = cx.new(|cx| SendForm::new(host, self.backend.clone(), self.sender.clone(), window, cx));
                dialog::open("Publish", 920., true, form.clone(), window, cx);
                form
            })
            .unwrap();
        self.dialog_at_rest(cx);
        form
    }

    /// Draw a dialog just opened, which starts its entrance, and wait until it stands still: a
    /// click while it slides can land beside its target.
    fn dialog_at_rest(&self, cx: &mut TestAppContext) {
        cx.update_window(self.app.window(), |_, window, cx| window.render_frame(cx)).unwrap();
        settle_dialog(cx);
    }

    fn click(&self, id: &str, cx: &mut TestAppContext) {
        let id = id.to_string();
        cx.update_window(self.app.window(), |_, window, cx| {
            window.render_frame(cx);
            window.click(gpui_kit::SharedString::from(id), cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    fn shows(&self, id: &str, cx: &mut TestAppContext) -> bool {
        let id = id.to_string();
        cx.update_window(self.app.window(), |_, window, cx| {
            window.render_frame(cx);
            window.try_find(gpui_kit::SharedString::from(id)).is_some()
        })
        .unwrap()
    }

    fn status(&self, cx: &mut TestAppContext) -> String {
        self.app.wired.model.read_with(cx, |m, _| m.status.to_string())
    }

    fn files(&self) -> Vec<(String, String)> {
        self.house.lock().unwrap().files.iter().map(|(a, p)| (a.clone(), p.name.clone())).collect()
    }

    fn has_dialog(&self, cx: &mut TestAppContext) -> bool {
        cx.update_window(self.app.window(), |_, window, cx| window.has_active_dialog(cx)).unwrap()
    }
}

fn backend(house: &Arc<Mutex<House>>) -> Backend {
    let house = house.clone();
    Backend {
        connect: Arc::new(move |address, key| {
            house.lock().unwrap().connected.push((address.into(), key.into()));
            if address.is_empty() {
                return Err(Error::Address);
            }
            Ok(Box::new(Door(house.clone())))
        }),
        frames: Arc::new(|_| Ok(image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(1500, 1000, image::Rgb([90, 120, 200]))))),
    }
}

// ── The form ──────────────────────────────────────────────────────────────────

#[gpui_kit::test]
fn the_form_offers_the_frames_shapes_and_sends_nothing_by_itself(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-open", 1, cx);
    let form = rig.form(cx);
    form.read_with(cx, |f, cx| {
        assert_eq!(f.cuts, [cut("9x16"), cut("16x10"), cut("16x9"), None]);
        assert_eq!((f.shown(), &f.album, f.photos[0].title.as_str()), (None, &None, "p0"));
        assert!(f.photos[0].pick.is_none() && f.photos[0].view.is_some());
        assert!(!f.can_send(cx));
    });
    assert!(!rig.shows("chairframe-crop", cx), "nothing is chosen, so no crop shows");
    rig.click("chairframe-cut-9x16", cx);
    assert!(rig.shows("chairframe-crop", cx));
    rig.click("chairframe-cut-whole", cx);
    assert!(!rig.shows("chairframe-crop", cx), "the whole photo has no crop");
    rig.click("chairframe-send", cx);
    work(cx);
    assert!(rig.files().is_empty());
}

/// 16:9 can be cut though no frame has that shape, and each frame says what it plays.
#[gpui_kit::test]
fn a_landscape_shape_no_frame_has_can_be_sent(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-landscape", 1, cx);
    rig.house.lock().unwrap().unplugged.push("Exibel".into());
    let form = rig.form(cx);
    form.read_with(cx, |f, _| assert_eq!(f.cuts, [cut("9x16"), cut("16x9"), cut("16x10"), None]));
    assert!(rig.shows("chairframe-frame-0", cx) && !rig.shows("chairframe-frame-1", cx));
    form.update(cx, |f, cx| f.pick_album("Cabin".into(), cx));
    work(cx);
    rig.click("chairframe-cut-16x9", cx);
    rig.click("chairframe-send", cx);
    work(cx);
    assert_eq!(rig.files(), [("Cabin".to_string(), "p0 (16x9).jpg".to_string())]);
    assert_eq!(rig.house.lock().unwrap().sizes, [(1500, 844)]);
}

/// One shape at a time: what the stage shows is what is sent. The other is a second send, and
/// both stay in the album.
#[gpui_kit::test]
fn one_photo_gets_a_portrait_and_then_a_landscape_crop(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-send", 1, cx);
    let form = rig.form(cx);
    form.update(cx, |f, cx| f.pick_album("Cabin".into(), cx));
    work(cx);
    rig.click("chairframe-cut-16x10", cx);
    rig.click("chairframe-cut-9x16", cx);
    form.read_with(cx, |f, _| assert_eq!((f.shown(), f.photos[0].ready()), (cut("9x16"), Some(cut("9x16"))), "not both"));
    form.update(cx, |f, cx| f.drag_by(-9999., 0., cx));
    rig.click("chairframe-send", cx);
    assert!(rig.shows("chairframe-cancel", cx));
    work(cx);
    assert_eq!(rig.files(), [("Cabin".to_string(), "p0 (9x16).jpg".to_string())]);
    assert_eq!(rig.status(cx), "Sent 1 file of 1 photo to Cabin.");
    rig.click("chairframe-cut-16x10", cx);
    rig.click("chairframe-zoom-in", cx);
    assert!(!rig.shows("chairframe-twice", cx), "no frame plays both");
    rig.click("chairframe-send", cx);
    work(cx);
    assert_eq!(rig.files(), [("Cabin".into(), "p0 (9x16).jpg".into()), ("Cabin".to_string(), "p0 (16x10).jpg".to_string())]);
    assert_eq!(rig.house.lock().unwrap().sizes, [(563, 1000), (1363, 852)], "the second is zoomed in");
    rig.click("chairframe-cut-whole", cx);
    assert!(rig.shows("chairframe-twice", cx), "Exibel would show the landscape photo and its 16:10");
    let (tall, wide) = {
        let catalog = rig.app.state.catalog.lock().unwrap();
        let crop = |c: Cut| store::crop(catalog.as_ref().unwrap().conn(), rig.ids[0], None, c.unwrap()).unwrap().unwrap().rect;
        (crop(cut("9x16")), crop(cut("16x10")))
    };
    assert!(tall.x == 0.0 && wide.w < 1.0, "each is kept as it was drawn");

    // The next time, it opens on that album with the last shape and the crops.
    let again = rig.form(cx);
    again.read_with(cx, |f, cx| {
        assert_eq!((f.album.as_deref(), f.photos[0].pick), (Some("Cabin"), Some(cut("16x10"))));
        assert_eq!(f.photos[0].view.as_ref().unwrap().boxes[0].rect, tall);
        assert!(f.can_send(cx));
    });
}

#[gpui_kit::test]
fn each_photo_has_its_own_title_and_shapes(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-several", 3, cx);
    let form = rig.form(cx);
    form.update(cx, |f, cx| f.pick_album("Home".into(), cx));
    work(cx);
    rig.click("chairframe-cut-9x16", cx);
    rig.click("chairframe-next", cx);
    work(cx);
    form.read_with(cx, |f, _| assert_eq!((f.at, f.photos[1].pick, f.photos[1].view.is_some()), (1, None, true)));
    let first = form.read_with(cx, |f, _| f.photos[0].title.clone());
    cx.update_window(rig.app.window(), |_, window, cx| {
        window.render_frame(cx);
        // Typed: unlike `set_value`, it says that the text changed.
        form.update(cx, |f, cx| f.title.update(cx, |i, cx| {
            i.set_value("", window, cx);
            i.insert("Fjord", window, cx);
        }));
    })
    .unwrap();
    cx.run_until_parked();
    rig.click("chairframe-cut-whole", cx);
    form.read_with(cx, |f, _| {
        assert_eq!((f.photos[0].title.as_str(), f.photos[1].title.as_str()), (first.as_str(), "Fjord"));
        assert_eq!(f.ready_photos(), 2, "nothing is chosen for the third");
    });
    form.read_with(cx, |f, _| assert_eq!(f.summary(), "1 as 9:16, 1 as Whole photo"));
    rig.click("chairframe-previous", cx);
    form.read_with(cx, |f, cx| assert_eq!(f.title.read(cx).value().to_string(), first));
    rig.click("chairframe-send", cx);
    work(cx);
    let names: Vec<String> = rig.files().into_iter().map(|(_, n)| n).collect();
    assert_eq!(names, [format!("{first} (9x16).jpg"), "Fjord.jpg".into()]);
}

#[gpui_kit::test]
fn one_of_several_photos_can_be_left_out(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-skip", 2, cx);
    let form = rig.form(cx);
    form.update(cx, |f, cx| f.pick_album("Home".into(), cx));
    work(cx);
    rig.click("chairframe-cut-9x16", cx);
    rig.click("chairframe-next", cx);
    rig.click("chairframe-cut-9x16", cx);
    rig.click("chairframe-cut-none", cx);
    form.read_with(cx, |f, _| assert_eq!(f.ready_photos(), 1));
    rig.click("chairframe-send", cx);
    work(cx);
    assert_eq!(rig.files().len(), 1);
}

#[gpui_kit::test]
fn a_file_deleted_on_the_server_is_not_chosen_again(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-deleted", 1, cx);
    let form = rig.form(cx);
    form.update(cx, |f, cx| {
        f.pick_album("Cabin".into(), cx);
        f.choose(Some(cut("9x16")), cx);
    });
    work(cx);
    rig.click("chairframe-send", cx);
    work(cx);
    rig.house.lock().unwrap().files.clear();
    let form = rig.form(cx);
    form.read_with(cx, |f, cx| {
        assert_eq!((f.album.as_deref(), f.photos[0].pick), (Some("Cabin"), None));
        assert!(!f.can_send(cx));
    });
    // Chosen last time, so a photo that was not sent there starts with it.
    form.update(cx, |f, cx| f.pick_album("Home".into(), cx));
    work(cx);
    form.read_with(cx, |f, _| assert_eq!(f.photos[0].pick, Some(cut("9x16"))));
}

#[gpui_kit::test]
fn without_the_server_nothing_can_be_sent_until_it_answers(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-down", 1, cx);
    rig.house.lock().unwrap().down = true;
    let form = rig.form(cx);
    form.read_with(cx, |f, cx| {
        assert!(f.error.as_ref().unwrap().contains("does not answer") && !f.can_send(cx));
        assert!(f.photos[0].view.is_some(), "the photo shows all the same");
    });
    rig.house.lock().unwrap().down = false;
    rig.click("chairframe-try-again", cx);
    work(cx);
    form.read_with(cx, |f, _| {
        assert_eq!((&f.error, f.cuts.len()), (&None, 4));
        assert_eq!(f.photos[0].view.as_ref().unwrap().boxes.len(), 3, "with the crops of its shapes");
    });
}

#[gpui_kit::test]
fn a_new_album_is_made_and_chosen(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-album", 1, cx);
    let form = rig.form(cx);
    rig.click("chairframe-new-album", cx);
    cx.update_window(rig.app.window(), |_, window, cx| {
        window.render_frame(cx);
        form.update(cx, |f, cx| f.new_album.update(cx, |i, cx| i.set_value(" Jul ", window, cx)));
    })
    .unwrap();
    rig.click("chairframe-create-album", cx);
    work(cx);
    assert_eq!(rig.house.lock().unwrap().albums, ["Cabin", "Home", "Jul"]);
    form.read_with(cx, |f, _| assert_eq!(f.album.as_deref(), Some("Jul")));
}

/// Answers can overtake each other: the album chosen last is the one that counts.
#[gpui_kit::test]
fn an_older_albums_answer_is_dropped(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-overtaken", 1, cx);
    let form = rig.form(cx);
    form.update(cx, |f, cx| {
        f.pick_album("Cabin".into(), cx);
        f.choose(Some(cut("9x16")), cx);
    });
    let slow = cx.update(|cx| Runner::get(cx).hold_pending());
    form.update(cx, |f, cx| f.pick_album("Home".into(), cx));
    let quick = cx.update(|cx| Runner::get(cx).hold_pending());
    cx.update(|cx| Runner::get(cx).release(slow));
    work(cx);
    form.read_with(cx, |f, cx| assert!(!f.can_send(cx), "Cabin's answer says nothing about Home"));
    cx.update(|cx| Runner::get(cx).release(quick));
    work(cx);
    form.read_with(cx, |f, cx| assert!(f.can_send(cx)));
}

/// The crops are the version's own; a picture of the version chosen before is not shown.
#[gpui_kit::test]
fn another_version_has_its_own_picture_and_crops(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-version", 1, cx);
    let mono = rig.app.state.catalog.lock().unwrap().as_ref().unwrap().create_version(rig.ids[0], "Mono").unwrap();
    let form = rig.form_unanswered(cx);
    work(cx);
    form.update(cx, |f, cx| {
        f.pick_version(None, cx);
        f.pick_version(Some(mono), cx);
    });
    work(cx);
    form.update(cx, |f, cx| {
        f.choose(Some(cut("9x16")), cx);
        f.drag_by(-9999., 0., cx);
    });
    let x = |cx: &mut TestAppContext| form.read_with(cx, |f, _| f.photos[0].view.as_ref().unwrap().boxes[0].rect.x);
    assert_eq!(x(cx), 0.0);
    form.update(cx, |f, cx| f.pick_version(None, cx));
    work(cx);
    assert!(x(cx) > 0.2, "the original's is the default");
    form.update(cx, |f, cx| f.pick_version(Some(mono), cx));
    work(cx);
    assert_eq!(x(cx), 0.0, "drawn before, and not lost");
}

#[gpui_kit::test]
fn from_the_grid_a_photo_goes_out_as_the_grid_shows_it(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-cover", 1, cx);
    let id = rig.ids[0];
    let mono = {
        let catalog = rig.app.state.catalog.lock().unwrap();
        let c = catalog.as_ref().unwrap();
        let mono = c.create_version(id, "Mono").unwrap();
        c.conn().execute("INSERT OR REPLACE INTO photo_cover (photo_id, version_id, rev) VALUES (?1, ?2, 1)", [id, mono]).unwrap();
        c.get_version(mono).unwrap().unwrap()
    };
    let shell = rig.app.wired.shell.clone();
    let version = |cx: &mut TestAppContext| rig.form(cx).read_with(cx, |f, _| f.photos[0].version);
    assert_eq!(version(cx), Some(mono.id));
    shell.update(cx, |s, _| s.loupe_open = true);
    assert_eq!(version(cx), None, "the loupe shows the original");
    shell.update(cx, |s, cx| s.set_active_version(Some(mono.clone()), cx));
    assert_eq!(version(cx), Some(mono.id));
}

/// It was chosen in another album, or before the file was deleted: neither says that the
/// user wants it back.
#[gpui_kit::test]
fn a_deleted_file_is_to_be_chosen_again(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-again", 1, cx);
    let form = start_a_send(&rig, cx);
    work(cx);
    assert_eq!(rig.files().len(), 1);
    rig.house.lock().unwrap().files.clear();
    // The form still thinks that it is there.
    rig.click("chairframe-send", cx);
    work(cx);
    assert!(rig.files().is_empty());
    assert!(rig.status(cx).contains("was deleted on the server"), "{}", rig.status(cx));
    form.read_with(cx, |f, _| assert!(f.photos[0].pick.is_none(), "read again after the send"));
    form.update(cx, |f, cx| {
        f.pick_album("Home".into(), cx);
        f.choose(Some(cut("9x16")), cx);
    });
    work(cx);
    form.update(cx, |f, cx| f.pick_album("Cabin".into(), cx));
    work(cx);
    form.read_with(cx, |f, _| assert!(f.photos[0].pick.is_none(), "chosen for Home"));
    rig.click("chairframe-cut-9x16", cx);
    rig.click("chairframe-send", cx);
    work(cx);
    assert_eq!(rig.files().len(), 1);
}

#[gpui_kit::test]
fn one_picture_is_rendered_at_a_time(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-pile", 9, cx);
    let form = rig.form(cx);
    for _ in 0..7 {
        rig.click("chairframe-next", cx);
    }
    let waiting = cx.update(|cx| Runner::get(cx).hold_pending());
    assert_eq!(waiting.len(), 1);
    cx.update(|cx| Runner::get(cx).release(waiting));
    work(cx);
    form.read_with(cx, |f, _| {
        let shown: Vec<usize> = (0..9).filter(|&i| f.photos[i].view.is_some()).collect();
        assert_eq!((f.at, shown), (7, vec![7, 8]), "the ones far away were let go or never kept");
    });
}

#[gpui_kit::test]
fn try_again_reads_the_photos_too(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-reread", 1, cx);
    let form = rig.form_unanswered(cx);
    let catalog = rig.app.state.catalog.lock().unwrap().take();
    work(cx);
    form.read_with(cx, |f, _| assert!(f.error.is_some() && f.photos.is_empty()));
    *rig.app.state.catalog.lock().unwrap() = catalog;
    rig.click("chairframe-try-again", cx);
    work(cx);
    form.read_with(cx, |f, _| assert!(f.error.is_none() && f.photos[0].view.is_some() && f.cuts.len() == 4));
}

#[gpui_kit::test]
fn a_square_photo_is_not_sent_whole(cx: &mut TestAppContext) {
    let mut rig = Rig::new("cf-square", 1, cx);
    rig.backend.frames = Arc::new(|_| Ok(image::DynamicImage::new_rgb8(900, 900)));
    let form = rig.form(cx);
    form.update(cx, |f, cx| {
        f.pick_album("Cabin".into(), cx);
        f.choose(Some(None), cx);
    });
    work(cx);
    form.read_with(cx, |f, cx| assert!(f.photos[0].ready().is_none() && !f.can_send(cx)));
    rig.click("chairframe-cut-9x16", cx);
    rig.click("chairframe-cut-whole", cx);
    form.read_with(cx, |f, cx| assert!(f.photos[0].ready() == Some(cut("9x16")) && f.can_send(cx), "its row does nothing"));
}

#[gpui_kit::test]
fn only_this_sends_progress_is_shown(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-progress", 1, cx);
    start_a_send(&rig, cx);
    let stranger = CoreEvent::ChairframeProgress(chairphoto_core::app::ChairframeProgress { done: 5, total: 9, job: 9999 });
    rig.app.state.send(stranger);
    cx.run_until_parked();
    assert!(!rig.status(cx).contains("of 9"));
    rig.sender.read_with(cx, |s, _| assert_eq!(s.progress(), None));
}

// ── A send, the dialog and the catalog ────────────────────────────────────────

fn start_a_send(rig: &Rig, cx: &mut TestAppContext) -> Entity<SendForm> {
    let form = rig.form(cx);
    form.update(cx, |f, cx| {
        f.pick_album("Cabin".into(), cx);
        f.choose(Some(cut("9x16")), cx);
    });
    work(cx);
    rig.click("chairframe-send", cx);
    form
}

#[gpui_kit::test]
fn cancel_before_the_send_runs_sends_nothing(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-cancel", 1, cx);
    let form = start_a_send(&rig, cx);
    rig.click("chairframe-cancel", cx);
    work(cx);
    assert!(rig.files().is_empty());
    assert_eq!(rig.status(cx), "Nothing was sent to Cabin. Stopped: Cancelled");
    form.read_with(cx, |f, cx| assert!(f.can_send(cx), "and it can be sent again"));
}

#[gpui_kit::test]
fn a_send_goes_on_when_the_form_closes_and_says_so(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-closed", 1, cx);
    let form = start_a_send(&rig, cx);
    drop(form);
    cx.update_window(rig.app.window(), |_, window, cx| window.close_dialog(cx)).unwrap();
    cx.run_until_parked();
    assert!(!rig.has_dialog(cx));
    work(cx);
    assert_eq!(rig.files().len(), 1);
    assert_eq!(rig.status(cx), "Sent 1 file of 1 photo to Cabin.");
}

/// The other catalog has photos with the same ids, and `catalog:switched` has not arrived.
#[gpui_kit::test]
fn after_a_switch_nothing_of_the_old_form_is_sent_or_kept(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-switch", 1, cx);
    start_a_send(&rig, cx);
    let (other, ids) = colliding_catalog(&rig.dir, "other", 1);
    assert_eq!(ids, rig.ids);
    core_switch(&rig.app, other);
    work(cx);
    assert!(rig.files().is_empty());
    assert!(rig.status(cx).starts_with("Nothing was sent to Cabin. Stopped: "), "{}", rig.status(cx));
    {
        let catalog = rig.app.state.catalog.lock().unwrap();
        assert!(store::sent(catalog.as_ref().unwrap().conn(), ids[0]).unwrap().is_empty());
        assert_eq!(catalog.as_ref().unwrap().get_setting("chairframe.last_album").unwrap(), None);
    }
    assert!(rig.has_dialog(cx));
    deliver_switch(&rig.app, cx);
    assert!(!rig.has_dialog(cx), "the form closes on the switch");
}

// ── The module and its preferences ────────────────────────────────────────────

#[gpui_kit::test]
fn it_is_a_wide_publish_target_built_only_when_it_is_chosen(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-target", 1, cx);
    let modules: Vec<Rc<dyn Module>> = vec![Rc::new(ChairframeModule { backend: rig.backend.clone() })];
    let (model, shell) = (rig.app.wired.model.clone(), rig.app.wired.shell.clone());
    let registry = cx.update(|cx| ModuleRegistry::install_with(modules, vec!["chairframe".into()], &model, &shell, cx));
    model.update(cx, |m, cx| m.refresh(cx));
    work(cx);
    assert!(rig.house.lock().unwrap().connected.is_empty(), "nothing is asked while it is off");
    cx.update(|cx| ModuleRegistry::enable(&registry, CHAIRFRAME_ID, cx));
    work(cx);
    assert!(rig.house.lock().unwrap().connected.is_empty(), "nor before the form is opened");
    let dialog = cx.update_window(rig.app.window(), |_, window, cx| open_publish_dialog(&registry, window, cx)).unwrap();
    dialog.read_with(cx, |d, _| assert_eq!((d.width(), d.selected_target().unwrap().as_ref()), (920., CHAIRFRAME_ID)));
    assert!(rig.shows("chairframe-form", cx));
    work(cx);
    assert_eq!(rig.house.lock().unwrap().connected[0], ("http://house:8090".into(), "k".into()));
}

#[gpui_kit::test]
fn turning_the_module_off_cancels_its_send(cx: &mut TestAppContext) {
    use crate::modules::ModuleInstance as _;
    let rig = Rig::new("cf-off", 1, cx);
    start_a_send(&rig, cx);
    let (model, shell) = (rig.app.wired.model.clone(), rig.app.wired.shell.clone());
    let host = ModuleHost::new(ChairframeModule::default().meta(), rig.app.state.clone(), RestoredCatalog::default(), model, shell);
    let mut instance = super::Instance { host, backend: rig.backend.clone(), sender: rig.sender.clone() };
    cx.update(|cx| instance.on_unload(cx));
    work(cx);
    assert!(rig.files().is_empty());
}

fn preferences(rig: &Rig, cx: &mut TestAppContext) -> Entity<ChairframeSettings> {
    let restored = RestoredCatalog::default();
    restored.set(catalog_identity(&rig.app.state).ok());
    let (model, shell) = (rig.app.wired.model.clone(), rig.app.wired.shell.clone());
    let host = ModuleHost::new(ChairframeModule::default().meta(), rig.app.state.clone(), restored, model, shell);
    let connect = rig.backend.connect.clone();
    let view = cx
        .update_window(rig.app.window(), |_, window, cx| {
            let view = cx.new(|cx| ChairframeSettings::new(&host, connect, window, cx));
            dialog::open("Preferences", 700., true, view.clone(), window, cx);
            view
        })
        .unwrap();
    rig.dialog_at_rest(cx);
    view
}

#[gpui_kit::test]
fn the_preferences_are_saved_and_the_server_asked(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-settings", 1, cx);
    let view = preferences(&rig, cx);
    view.update(cx, |v, cx| v.save(cx));
    view.read_with(cx, |v, _| assert!(v.status.contains("still loading"), "no blank fields over the stored key"));
    work(cx);
    rig.click("chairframe-gps", cx);
    rig.click("chairframe-place", cx);
    rig.click("chairframe-people", cx);
    rig.click("chairframe-edge-1920", cx);
    rig.click("chairframe-save", cx);
    work(cx);
    view.read_with(cx, |v, _| assert_eq!(v.status, "Saved. The server answers: 2 frames, 2 albums."));
    let kept = read_settings(&rig.app.state, catalog_identity(&rig.app.state).unwrap()).unwrap();
    let want = Settings { address: "http://house:8090".into(), key: "k".into(), long_edge: 1920, gps: false, place: false, people: true };
    assert_eq!(kept, want);
}

/// They hold what may be sent about people: what the tab shows is what is kept.
#[gpui_kit::test]
fn a_second_save_waits_for_the_first(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-settings-twice", 1, cx);
    let view = preferences(&rig, cx);
    work(cx);
    view.update(cx, |v, cx| {
        v.shown.people = true;
        v.save(cx);
        v.shown.people = false;
        v.save(cx);
    });
    assert_eq!(cx.update(|cx| Runner::get(cx).hold_pending()).len(), 1);
}

#[gpui_kit::test]
fn a_late_answer_does_not_fill_in_another_catalogs_preferences(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-settings-late", 1, cx);
    let view = preferences(&rig, cx);
    assert_eq!(step(cx), 2); // read, before the switch: the settings and the files left behind
    work(cx);
    view.update(cx, |v, cx| v.save(cx));
    assert_eq!(cx.update(|cx| Runner::get(cx).run_pending()), 1); // done, and not landed
    let (other, _) = colliding_catalog(&rig.dir, "other", 1);
    core_switch(&rig.app, other);
    deliver_switch(&rig.app, cx);
    work(cx);
    view.read_with(cx, |v, _| assert_eq!((v.status.as_str(), v.shown.address.as_str()), ("", "")));
}

#[gpui_kit::test]
fn the_preferences_of_one_catalog_are_never_saved_to_another(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-settings-switch", 1, cx);
    let view = preferences(&rig, cx);
    work(cx);
    let (other, _) = colliding_catalog(&rig.dir, "other", 1);
    core_switch(&rig.app, other);
    view.update(cx, |v, cx| v.save(cx));
    work(cx);
    view.read_with(cx, |v, _| assert!(v.status.contains("catalog"), "{}", v.status));
    let stored = |rig: &Rig| read_settings(&rig.app.state, catalog_identity(&rig.app.state).unwrap()).unwrap();
    assert_eq!(stored(&rig), Settings::default());
    deliver_switch(&rig.app, cx);
    work(cx);
    view.read_with(cx, |v, _| {
        assert_eq!((v.shown.clone(), v.loaded), (Settings::default(), Some(catalog_identity(&rig.app.state).unwrap())));
    });
}

// ── Where a photo is ──────────────────────────────────────────────────────────

/// The inspector's block on the publish tab, as the window shows it: the module is enabled
/// in the app's own registry.
fn publish_tab(rig: &Rig, cx: &mut TestAppContext) -> Entity<PublishedPanel> {
    rig.app.wired.shell.update(cx, |s, cx| s.set_inspector_tab(crate::shell::state::InspectorTab::Publish, cx));
    let (model, shell, connect, sender) = (rig.app.wired.model.clone(), rig.app.wired.shell.clone(), rig.backend.connect.clone(), rig.sender.clone());
    let panel = cx
        .update_window(rig.app.window(), |_, window, cx| {
            let host = DialogHost::new(&model, &shell, None, cx);
            let panel = cx.new(|cx| PublishedPanel::new(host, connect, sender, cx));
            dialog::open("Published", 400., true, panel.clone(), window, cx);
            panel
        })
        .unwrap();
    rig.dialog_at_rest(cx);
    work(cx);
    panel
}

fn send_both_shapes(rig: &Rig, cx: &mut TestAppContext) {
    let form = rig.form(cx);
    form.update(cx, |f, cx| f.pick_album("Cabin".into(), cx));
    work(cx);
    for shape in ["chairframe-cut-9x16", "chairframe-cut-16x10"] {
        rig.click(shape, cx);
        rig.click("chairframe-send", cx);
        work(cx);
    }
    cx.update_window(rig.app.window(), |_, window, cx| window.close_all_dialogs(cx)).unwrap();
    assert_eq!(rig.files().len(), 2);
}

#[gpui_kit::test]
fn removing_asks_first_and_then_deletes_the_albums_files(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-remove", 1, cx);
    send_both_shapes(&rig, cx);
    let panel = publish_tab(&rig, cx);
    assert!(rig.shows("chairframe-album-0", cx));
    rig.click("chairframe-remove-0", cx);
    work(cx);
    assert_eq!(rig.files().len(), 2, "one press only asks");
    rig.click("chairframe-remove-no-0", cx);
    rig.click("chairframe-remove-0", cx);
    rig.click("chairframe-remove-yes-0", cx);
    work(cx);
    assert!(rig.files().is_empty());
    assert_eq!(rig.status(cx), "ChairFrame: Removed 2 files from Cabin.");
    panel.read_with(cx, |p, _| assert!(p.published.as_ref().unwrap().albums.is_empty() && !p.removing));
}

#[gpui_kit::test]
fn a_removal_without_the_server_says_why_and_keeps_the_record(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-remove-down", 1, cx);
    send_both_shapes(&rig, cx);
    let panel = publish_tab(&rig, cx);
    rig.house.lock().unwrap().down = true;
    rig.click("chairframe-remove-0", cx);
    rig.click("chairframe-remove-yes-0", cx);
    work(cx);
    panel.read_with(cx, |p, _| {
        assert!(p.note.as_ref().unwrap().contains("does not answer"));
        assert_eq!(p.published.as_ref().unwrap().albums[0].ids.len(), 2);
    });
}

#[gpui_kit::test]
fn a_shape_whose_frame_is_gone_is_marked(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-unplugged", 1, cx);
    send_both_shapes(&rig, cx);
    rig.house.lock().unwrap().unplugged.push("Exibel".into());
    let panel = publish_tab(&rig, cx);
    let line = panel.read_with(cx, |p, _| {
        let a = &p.published.as_ref().unwrap().albums[0];
        p.version_line(p.shown.unwrap(), a, &a.versions[0])
    });
    assert!(line.starts_with("Original · 9:16, 16:10 (no frame of this shape now) · "), "{line}");
}

/// Two catalogs whose photos have the same ids: what is listed, and what a press removes,
/// belongs to the one the photo was read from.
#[gpui_kit::test]
fn a_switch_empties_the_list_and_stops_a_removal(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-remove-switch", 1, cx);
    send_both_shapes(&rig, cx);
    let panel = publish_tab(&rig, cx);
    rig.click("chairframe-remove-0", cx);
    let (other, _) = colliding_catalog(&rig.dir, "other", 1);
    core_switch(&rig.app, other);
    rig.click("chairframe-remove-yes-0", cx);
    work(cx);
    assert_eq!(rig.files().len(), 2, "the switch had not reached the window yet");
    deliver_switch(&rig.app, cx);
    work(cx);
    panel.read_with(cx, |p, _| assert!(p.published.as_ref().is_none_or(|p| p.albums.is_empty()) && p.asking.is_none()));
}

#[gpui_kit::test]
fn the_server_is_not_asked_about_a_photo_that_was_never_sent(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-unsent", 1, cx);
    publish_tab(&rig, cx);
    assert!(rig.house.lock().unwrap().connected.is_empty());
}

#[gpui_kit::test]
fn the_form_says_when_another_version_is_in_the_album(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-other-version", 1, cx);
    send_both_shapes(&rig, cx);
    let mono = rig.app.state.catalog.lock().unwrap().as_ref().unwrap().create_version(rig.ids[0], "Mono").unwrap();
    // The new version is what the grid shows, so the form starts on it.
    let form = rig.form(cx);
    form.read_with(cx, |f, _| assert_eq!(f.photos[0].version, Some(mono)));
    assert!(rig.shows("chairframe-other-version", cx));
    form.update(cx, |f, cx| f.pick_version(None, cx));
    work(cx);
    assert!(!rig.shows("chairframe-other-version", cx), "the original is the one that is there");
}

/// Where the module is on, its publications are listed in its own block, not twice.
#[gpui_kit::test]
fn the_inspector_leaves_its_publications_to_the_module(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-inspector", 1, cx);
    let id = {
        let catalog = rig.app.state.catalog.lock().unwrap();
        let c = catalog.as_ref().unwrap();
        c.record_publication(rig.ids[0], None, "flickr", None).unwrap();
        c.record_publication(rig.ids[0], None, CHAIRFRAME_ID, None).unwrap()
    };
    let flickr = format!("publication-{}", id - 1);
    rig.app.wired.shell.update(cx, |s, cx| s.set_inspector_tab(crate::shell::state::InspectorTab::Publish, cx));
    work(cx);
    assert!(rig.shows(&format!("publication-{id}"), cx) && rig.shows(&flickr, cx));
    cx.update(|cx| ModuleRegistry::enable(&rig.app.wired.modules, CHAIRFRAME_ID, cx));
    work(cx);
    assert!(rig.shows(&flickr, cx) && !rig.shows(&format!("publication-{id}"), cx));
    assert!(rig.shows("chairframe-published", cx));
    work(cx);
    assert!(rig.shows(&format!("chairframe-unmark-{id}"), cx));
}

/// A mark made, or a version renamed, while the tab is open.
#[gpui_kit::test]
fn the_list_follows_the_catalog(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-follow", 1, cx);
    let panel = publish_tab(&rig, cx);
    rig.app.state.catalog.lock().unwrap().as_ref().unwrap().record_publication(rig.ids[0], None, CHAIRFRAME_ID, None).unwrap();
    rig.app.wired.model.update(cx, |m, cx| m.refresh(cx));
    work(cx);
    panel.read_with(cx, |p, _| assert_eq!(p.published.as_ref().unwrap().marks.len(), 1));
    send_both_shapes(&rig, cx);
    panel.read_with(cx, |p, _| assert_eq!(p.published.as_ref().unwrap().albums.len(), 1, "and a send"));
}

#[gpui_kit::test]
fn nothing_is_asked_while_the_inspector_is_hidden(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-hidden", 1, cx);
    send_both_shapes(&rig, cx);
    rig.app.wired.shell.update(cx, |s, cx| s.hide_panel(crate::shell::state::Side::Right, cx));
    rig.house.lock().unwrap().connected.clear();
    let panel = publish_tab(&rig, cx);
    panel.read_with(cx, |p, _| assert!(p.published.is_none()));
    assert!(rig.house.lock().unwrap().connected.is_empty());
    rig.app.wired.shell.update(cx, |s, cx| s.toggle_panel(crate::shell::state::Side::Right, cx));
    work(cx);
    panel.read_with(cx, |p, _| assert!(p.published.is_some()));
    assert_eq!(rig.house.lock().unwrap().connected.len(), 1);
    // Read again, the answer about the frames is still fresh.
    rig.app.wired.model.update(cx, |m, cx| m.refresh(cx));
    work(cx);
    assert_eq!(rig.house.lock().unwrap().connected.len(), 1);
}

/// An answer about one photo that lands while another is shown.
#[gpui_kit::test]
fn a_photos_list_and_question_go_with_it(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-next-photo", 2, cx);
    let show = |i: usize, cx: &mut TestAppContext| {
        let id = rig.ids[i];
        rig.app.wired.shell.update(cx, |s, cx| s.select_with(cx, |l| l.select(id, Default::default())));
        cx.run_until_parked();
    };
    show(0, cx);
    send_both_shapes(&rig, cx);
    let panel = publish_tab(&rig, cx);
    rig.click("chairframe-remove-0", cx);
    // Read for the first, landing after the second is shown and read.
    rig.app.wired.model.update(cx, |m, cx| m.refresh(cx));
    cx.run_until_parked();
    let first = cx.update(|cx| Runner::get(cx).hold_pending());
    show(1, cx);
    work(cx);
    cx.update(|cx| Runner::get(cx).release(first));
    work(cx);
    panel.read_with(cx, |p, _| assert!(p.published.as_ref().unwrap().albums.is_empty() && p.asking.is_none()));
}

#[gpui_kit::test]
fn files_sent_to_another_address_can_be_forgotten(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-elsewhere", 1, cx);
    send_both_shapes(&rig, cx);
    let kept = std::mem::take(&mut rig.house.lock().unwrap().files);
    let from = catalog_identity(&rig.app.state).unwrap();
    let settings = read_settings(&rig.app.state, from).unwrap();
    save_settings(&rig.app.state, from, &Settings { address: "http://new:8090".into(), ..settings }).unwrap();
    let panel = publish_tab(&rig, cx);
    rig.click("chairframe-remove-0", cx);
    rig.click("chairframe-remove-yes-0", cx);
    work(cx);
    panel.read_with(cx, |p, _| {
        assert!(p.note.as_ref().unwrap().contains("another address"), "{:?}", p.note);
        assert_eq!(p.published.as_ref().unwrap().albums.len(), 1);
    });
    rig.click("chairframe-remove-0", cx);
    rig.click("chairframe-forget-0", cx);
    work(cx);
    panel.read_with(cx, |p, _| assert!(p.published.as_ref().unwrap().albums.is_empty()));
    assert_eq!(kept.len(), 2);
}

#[gpui_kit::test]
fn the_preferences_take_down_files_of_photos_that_are_gone(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-strays", 1, cx);
    send_both_shapes(&rig, cx);
    let view = preferences(&rig, cx);
    work(cx);
    assert!(!rig.shows("chairframe-strays", cx));
    rig.app.state.catalog.lock().unwrap().as_ref().unwrap().remove_photo(rig.ids[0]).unwrap();
    rig.app.wired.model.update(cx, |m, cx| m.refresh(cx));
    work(cx);
    rig.click("chairframe-strays-remove", cx);
    assert_eq!(rig.files().len(), 2, "one press only asks");
    rig.click("chairframe-strays-yes", cx);
    work(cx);
    assert!(rig.files().is_empty());
    view.read_with(cx, |v, _| {
        assert!(v.left.strays.is_empty());
        assert_eq!(v.strays_note.as_deref(), Some("Removed 2 files from the frames."));
    });
}

/// An album made while another one was chosen meanwhile, and what an earlier send did.
#[gpui_kit::test]
fn the_form_keeps_the_album_chosen_last_and_no_old_result(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-late-album", 1, cx);
    send_both_shapes(&rig, cx);
    rig.sender.read_with(cx, |s, _| assert!(s.last.is_some()));
    let form = rig.form(cx);
    rig.sender.read_with(cx, |s, _| assert!(s.last.is_none()));
    rig.click("chairframe-new-album", cx);
    cx.update_window(rig.app.window(), |_, window, cx| {
        form.update(cx, |f, cx| f.new_album.update(cx, |i, cx| i.set_value("Attic", window, cx)))
    })
    .unwrap();
    form.update(cx, |f, cx| {
        f.create_album(cx);
        f.pick_album("Home".into(), cx);
    });
    work(cx);
    form.read_with(cx, |f, _| assert_eq!(f.album.as_deref(), Some("Home")));
    assert!(rig.house.lock().unwrap().albums.contains(&"Attic".to_string()));
}

#[gpui_kit::test]
fn the_preferences_ask_whether_the_server_moved(cx: &mut TestAppContext) {
    let rig = Rig::new("cf-moved", 1, cx);
    send_both_shapes(&rig, cx);
    let view = preferences(&rig, cx);
    work(cx);
    assert!(!rig.shows("chairframe-elsewhere", cx));
    cx.update_window(rig.app.window(), |_, window, cx| {
        view.update(cx, |v, cx| v.address.update(cx, |i, cx| i.set_value("http://moved:8090/", window, cx)))
    })
    .unwrap();
    view.update(cx, |v, cx| v.save(cx));
    work(cx);
    let form = rig.form(cx);
    form.update(cx, |f, cx| f.pick_album("Cabin".into(), cx));
    work(cx);
    assert!(rig.shows("chairframe-sent-elsewhere", cx), "the form warns of a second file");
    cx.update_window(rig.app.window(), |_, window, cx| window.close_all_dialogs(cx)).unwrap();
    let view = preferences(&rig, cx);
    work(cx);
    rig.click("chairframe-moved-0", cx);
    assert!(rig.shows("chairframe-elsewhere", cx), "one press only asks");
    view.read_with(cx, |v, _| assert_eq!(v.left.elsewhere.len(), 1));
    rig.click("chairframe-moved-yes-0", cx);
    work(cx);
    assert!(!rig.shows("chairframe-elsewhere", cx));
    let panel = publish_tab(&rig, cx);
    panel.read_with(cx, |p, _| assert_eq!(p.published.as_ref().unwrap().albums[0].elsewhere, None));
}

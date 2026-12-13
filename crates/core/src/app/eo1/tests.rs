//! The EO1 sync against a temp folder: the spec's acceptance checks 1–5 (docs/eo1.md), the
//! offline stop, the rescan call, and the catalog-identity rule.

use super::*;
use crate::catalog::Catalog;
use crate::eo1::render::tests::inspect;
use crate::test_support::TestTmpDir;
use exif::experimental::Writer as ExifWriter;
use exif::{Field, In, Tag, Value};
use std::collections::BTreeMap;

// ── Fixtures ──────────────────────────────────────────────────────────────────

/// A JPEG `w`×`h` whose top half is red and bottom half blue (so orientation is visible),
/// with an EXIF block carrying `orientation` and, with `gps`, a GPS position.
fn jpeg(w: u32, h: u32, orientation: u16, gps: bool) -> Vec<u8> {
    let img = image::RgbImage::from_fn(w, h, |_, y| if y < h / 2 { image::Rgb([220, 20, 20]) } else { image::Rgb([20, 20, 220]) });
    let mut plain = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img).write_to(&mut plain, image::ImageFormat::Jpeg).unwrap();
    let plain = plain.into_inner();
    let mut fields = vec![Field { tag: Tag::Orientation, ifd_num: In::PRIMARY, value: Value::Short(vec![orientation]) }];
    if gps {
        fields.push(Field { tag: Tag::GPSLatitudeRef, ifd_num: In::PRIMARY, value: Value::Ascii(vec![b"N".to_vec()]) });
        fields.push(Field {
            tag: Tag::GPSLatitude,
            ifd_num: In::PRIMARY,
            value: Value::Rational(vec![(59, 1).into(), (54, 1).into(), (0, 1).into()]),
        });
    }
    let mut writer = ExifWriter::new();
    for f in &fields {
        writer.push_field(f);
    }
    let mut tiff = std::io::Cursor::new(Vec::new());
    writer.write(&mut tiff, false).unwrap();
    let tiff = tiff.into_inner();
    let mut out = plain[..2].to_vec();
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&((tiff.len() + 8) as u16).to_be_bytes());
    out.extend_from_slice(b"Exif\0\0");
    out.extend_from_slice(&tiff);
    out.extend_from_slice(&plain[2..]);
    out
}

struct Rig {
    dir: TestTmpDir,
    state: AppState,
    root: PathBuf,
    folder: PathBuf,
    progress: Arc<Progress>,
}

#[derive(Default)]
struct Progress(Mutex<Vec<(usize, usize, u64)>>);
impl EventSink for Progress {
    fn send(&self, event: CoreEvent) {
        if let CoreEvent::Eo1Progress(p) = event {
            self.0.lock().unwrap().push((p.done, p.total, p.job));
        }
    }
}

impl Rig {
    fn new(tag: &str) -> Rig {
        let dir = TestTmpDir::new(tag);
        let root = dir.join("library");
        let folder = dir.join("eo1-share");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        let state = AppState::default();
        let progress = Arc::new(Progress::default());
        state.set_events(progress.clone());
        let c = Catalog::open(&dir.join("c.chairphoto"), &root).unwrap();
        *state.catalog.lock().unwrap() = Some(c);
        // The user chose the EO1 folder in Preferences: it is this catalog's share now.
        let identity = super::super::catalog_identity(&state).unwrap();
        assert!(confirm_folder(&state, identity, &folder, false).unwrap().created);
        Rig { dir, state, root, folder, progress }
    }

    fn with<T>(&self, f: impl FnOnce(&Catalog) -> T) -> T {
        f(self.state.catalog.lock().unwrap().as_ref().unwrap())
    }

    fn identity(&self) -> CatalogIdentity {
        super::super::catalog_identity(&self.state).unwrap()
    }

    /// A photo from `bytes`, captured on Christmas Eve.
    fn photo(&self, name: &str, bytes: &[u8]) -> i64 {
        let p = self.root.join(name);
        std::fs::write(&p, bytes).unwrap();
        self.with(|c| {
            let id = c.upsert_photo(&p, None, 0, bytes.len() as i64).unwrap().id;
            c.conn().execute("UPDATE photos SET capture_time = '2024-12-24 18:30:00' WHERE id = ?1", [id]).unwrap();
            id
        })
    }

    /// An album holding `ids`, linked to an EO1 album of its own name.
    fn linked_album(&self, name: &str, ids: &[i64]) -> (i64, i64) {
        let album = self.with(|c| {
            let a = c.create_album(name).unwrap();
            c.add_photos_to_album(a, ids).unwrap();
            a
        });
        let (link, _) = link_album(&self.state, self.identity(), Source::Album(album), "").unwrap();
        (album, link)
    }

    fn sync(&self) -> SyncOutcome {
        self.sync_with(&no_part_hook())
    }

    fn sync_with(&self, on_part: &PartHook) -> SyncOutcome {
        let job = claim_sync(&self.state, None, None).unwrap();
        job.run_with(&show_off_frame(), on_part, &|_| panic!("no server address is set")).unwrap()
    }

    /// The album folder's files: name → bytes.
    fn files(&self, album: &str) -> BTreeMap<String, Vec<u8>> {
        let Ok(dir) = std::fs::read_dir(self.folder.join(album)) else { return BTreeMap::new() };
        dir.map(|e| e.unwrap())
            .map(|e| (e.file_name().to_string_lossy().into_owned(), std::fs::read(e.path()).unwrap()))
            .collect()
    }

    fn modified(&self, album: &str, name: &str) -> std::time::SystemTime {
        std::fs::metadata(self.folder.join(album).join(name)).unwrap().modified().unwrap()
    }
}

fn counts(outcome: &SyncOutcome) -> &Counts {
    assert_eq!(outcome.albums.len(), 1, "{outcome:?}");
    &outcome.albums[0].counts
}

// ── Acceptance check 1 ────────────────────────────────────────────────────────

/// Every file written is a JPEG whose height / width is 16 / 9 (±1 px), EXIF Orientation 1,
/// sRGB, and carries no GPS — including one from an original stored sideways (Orientation 6)
/// with a GPS position, which comes out upright.
#[test]
fn every_file_written_is_an_upright_9_16_srgb_jpeg_without_gps() {
    let rig = Rig::new("eo1-format");
    let ids = [
        rig.photo("tall.jpg", &jpeg(900, 1600, 1, false)),
        rig.photo("two-three.jpg", &jpeg(1000, 1500, 1, true)),
        // Stored 1600×900 (red over blue), shown turned a quarter clockwise: a 900×1600
        // portrait, red on the right.
        rig.photo("sideways.jpg", &jpeg(1600, 900, 6, true)),
    ];
    rig.linked_album("Jul", &ids);
    let outcome = rig.sync();
    assert_eq!(counts(&outcome).written, 3, "{outcome:?}");
    let files = rig.files("Jul");
    assert_eq!(files.len(), 3, "{:?}", files.keys());
    for (name, bytes) in &files {
        assert!(name.ends_with(".jpg"), "{name}");
        let seen = inspect(bytes);
        assert!(seen.height > seen.width, "{name}: portrait {seen:?}");
        assert!((seen.width as f64 * 16.0 / 9.0 - seen.height as f64).abs() <= 1.0, "{name}: 9:16 {seen:?}");
        assert_eq!(seen.orientation, Some(1), "{name}");
        assert!(seen.icc_is_srgb, "{name}: sRGB ICC");
        assert!(!seen.has_gps, "{name}: GPS stripped");
        assert_eq!(seen.date.as_deref(), Some("2024-12-24 18:30:00"), "{name}: capture date kept");
    }
    let sideways = files.iter().find(|(n, _)| n.contains("sideways")).unwrap().1;
    let img = image::load_from_memory(sideways).unwrap().to_rgb8();
    let (w, h) = img.dimensions();
    let left = img.get_pixel(w / 8, h / 2).0;
    let right = img.get_pixel(w * 7 / 8, h / 2).0;
    // Orientation 6 turns the stored image a quarter clockwise: its top (red) ends up right.
    assert!(right[0] > 150 && right[2] < 100, "upright: red on the right, got {right:?}");
    assert!(left[2] > 150 && left[0] < 100, "upright: blue on the left, got {left:?}");
}

// ── Acceptance check 2 ────────────────────────────────────────────────────────

/// A landscape photo is not written until its crop is confirmed; a square one likewise.
#[test]
fn landscape_and_square_photos_wait_for_a_confirmed_crop() {
    let rig = Rig::new("eo1-needs-look");
    let wide = rig.photo("wide.jpg", &jpeg(1200, 800, 1, false));
    let square = rig.photo("square.jpg", &jpeg(1000, 1000, 1, false));
    rig.linked_album("Jul", &[wide, square]);
    let outcome = rig.sync();
    let c = counts(&outcome);
    assert_eq!((c.written, c.need_crop), (0, 2), "{outcome:?}");
    assert!(rig.files("Jul").is_empty(), "nothing written");
    assert!(outcome.albums[0].line().ends_with("2 need a crop"), "{}", outcome.albums[0].line());

    // A second sync knows without rendering again.
    let again = rig.sync();
    assert_eq!(counts(&again).need_crop, 2);

    let rect = crop::default_crop(1.5, None);
    set_crop(&rig.state, rig.identity(), wide, 0, 0, rect).unwrap();
    let confirmed = rig.sync();
    let c = counts(&confirmed);
    assert_eq!((c.written, c.need_crop), (1, 1), "{confirmed:?}");
    let files = rig.files("Jul");
    assert_eq!(files.len(), 1);
    let (name, bytes) = files.iter().next().unwrap();
    assert!(name.contains("wide"), "{name}");
    let seen = inspect(bytes);
    assert_eq!((seen.width, seen.height), (450, 800), "a 9:16 slice of the height");
}

// ── Acceptance check 3 ────────────────────────────────────────────────────────

/// Re-syncing an unchanged album writes nothing; changing an edit, a crop or the cover
/// version rewrites only that photo's file, under the same name.
#[test]
fn a_resync_writes_nothing_and_a_change_rewrites_only_that_file_under_its_name() {
    let rig = Rig::new("eo1-resync");
    let edited = rig.photo("edited.jpg", &jpeg(900, 1600, 1, false));
    let cropped = rig.photo("cropped.jpg", &jpeg(1000, 1500, 1, false));
    let still = rig.photo("still.jpg", &jpeg(900, 1600, 1, false));
    let version = rig.with(|c| c.create_version_with(edited, "Edit", r#"{"tone":{"ev":0.0}}"#, crate::catalog::NewVersion::Change).unwrap());
    rig.linked_album("Jul", &[edited, cropped, still]);
    assert_eq!(counts(&rig.sync()).written, 3);
    let before = rig.files("Jul");
    let names: Vec<String> = before.keys().cloned().collect();
    let uuid = rig.with(|c| c.get_photo(edited).unwrap().uuid);
    assert!(names.iter().any(|n| n.ends_with(&format!("[{uuid}].jpg"))), "the photo's UUID names it: {names:?}");
    let stamps: Vec<_> = names.iter().map(|n| rig.modified("Jul", n)).collect();

    let again = rig.sync();
    let c = counts(&again);
    assert_eq!((c.written, c.unchanged), (0, 3), "{again:?}");
    assert_eq!(rig.files("Jul"), before, "nothing rewritten");
    assert_eq!(names.iter().map(|n| rig.modified("Jul", n)).collect::<Vec<_>>(), stamps);

    rig.with(|c| c.set_version_edit(version, r#"{"tone":{"ev":1.0}}"#).unwrap());
    set_crop(&rig.state, rig.identity(), cropped, 0, 0, crate::eo1::crop::CropRect { x: 0.0, y: 0.0, w: 0.5625 / (1000.0 / 1500.0) * 0.6, h: 0.6 })
        .unwrap();
    let changed = rig.sync();
    assert_eq!(counts(&changed).written, 2, "{changed:?}");
    let after = rig.files("Jul");
    assert_eq!(after.keys().collect::<Vec<_>>(), before.keys().collect::<Vec<_>>(), "the same names");
    for name in &names {
        let rewritten = after[name] != before[name];
        let expected = !name.contains("still");
        assert_eq!(rewritten, expected, "{name}");
    }

    // Another version becomes the cover: rewritten, under the same name.
    let v2 = rig.with(|c| c.create_version_with(edited, "Edit 2", r#"{"tone":{"ev":-1.0}}"#, crate::catalog::NewVersion::Change).unwrap());
    assert_eq!(rig.with(|c| c.cover_of(edited).unwrap().map(|(v, _, _)| v)), Some(v2));
    let covered = rig.sync();
    assert_eq!((counts(&covered).written, counts(&covered).removed), (1, 0), "{covered:?}");
    let last = rig.files("Jul");
    assert_eq!(last.keys().collect::<Vec<_>>(), before.keys().collect::<Vec<_>>(), "the same names");
}

// ── Acceptance check 4 ────────────────────────────────────────────────────────

/// Removing a photo from a linked album deletes its file; a file put in the folder by hand,
/// or sent with Send selection, survives.
#[test]
fn removing_a_photo_deletes_its_file_but_hand_placed_and_sent_files_survive() {
    let rig = Rig::new("eo1-remove");
    let leaving = rig.photo("leaving.jpg", &jpeg(900, 1600, 1, false));
    let staying = rig.photo("staying.jpg", &jpeg(900, 1600, 1, false));
    let sent = rig.photo("sent.jpg", &jpeg(900, 1600, 1, false));
    let (album, _) = rig.linked_album("Jul", &[leaving, staying]);
    assert_eq!(counts(&rig.sync()).written, 2);
    std::fs::write(rig.folder.join("Jul").join("hand.jpg"), b"put here by hand").unwrap();
    let send = claim_sync(&rig.state, Some(rig.identity()), Some(vec![Target::Send { eo1_album: "Jul".into(), photo_ids: vec![sent] }])).unwrap();
    let sent_out = send.run_with(&show_off_frame(), &no_part_hook(), &|_| Ok(())).unwrap();
    assert_eq!(counts(&sent_out).written, 1);

    rig.with(|c| c.remove_photos_from_album(album, &[leaving]).unwrap());
    let outcome = rig.sync();
    let c = counts(&outcome);
    assert_eq!((c.removed, c.written), (1, 0), "{outcome:?}");
    let names: Vec<String> = rig.files("Jul").into_keys().collect();
    assert!(!names.iter().any(|n| n.contains("leaving")), "{names:?}");
    assert!(names.iter().any(|n| n.contains("staying")), "{names:?}");
    assert!(names.iter().any(|n| n.contains("sent")), "a sent file survives: {names:?}");
    assert!(names.contains(&"hand.jpg".to_string()), "a hand-placed file survives: {names:?}");
    assert_eq!(std::fs::read(rig.folder.join("Jul").join("hand.jpg")).unwrap(), b"put here by hand");
}

/// A photo sent to the EO1 album its link writes to becomes the Send's: removing it from the
/// album later leaves its file, whether the Send rewrote it or found it unchanged. Review
/// L3 (the store test alone covered the takeover).
#[test]
fn a_sent_photo_that_was_in_a_link_survives_its_removal_from_the_album() {
    let rig = Rig::new("eo1-send-takeover");
    let changed = rig.photo("changed.jpg", &jpeg(900, 1600, 1, false));
    let same = rig.photo("same.jpg", &jpeg(900, 1600, 1, false));
    let (album, _) = rig.linked_album("Jul", &[changed, same]);
    assert_eq!(counts(&rig.sync()).written, 2);
    rig.with(|c| {
        let mut f = c.get_iptc(changed).unwrap_or_default();
        f.description = "new caption".into();
        c.set_iptc(changed, &f).unwrap();
    });
    let send = claim_sync(&rig.state, Some(rig.identity()), Some(vec![Target::Send { eo1_album: "Jul".into(), photo_ids: vec![changed, same] }])).unwrap();
    let sent = send.run_with(&show_off_frame(), &no_part_hook(), &|_| Ok(())).unwrap();
    assert_eq!((counts(&sent).written, counts(&sent).unchanged), (1, 1), "{sent:?}");

    rig.with(|c| c.remove_photos_from_album(album, &[changed, same]).unwrap());
    let out = rig.sync();
    assert_eq!(counts(&out).removed, 0, "{out:?}");
    assert_eq!(rig.files("Jul").len(), 2, "the sent files survive");
}

/// A sync claimed while a Send is between its last abort check and its record write reads
/// the link's record before the Send takes it over: its delete re-checks the record and
/// leaves the file the Send now owns. Review L3 (probe P9).
#[test]
fn a_sync_claimed_during_a_send_leaves_the_file_the_send_took_over() {
    let rig = Rig::new("eo1-send-race");
    let p = rig.photo("p.jpg", &jpeg(900, 1600, 1, false));
    let (album, _) = rig.linked_album("Jul", &[p]);
    assert_eq!(counts(&rig.sync()).written, 1);
    rig.with(|c| c.remove_photos_from_album(album, &[p]).unwrap());
    // A changed caption, so the Send rewrites rather than finding the file unchanged.
    rig.with(|c| {
        let mut f = c.get_iptc(p).unwrap_or_default();
        f.description = "new caption".into();
        c.set_iptc(p, &f).unwrap();
    });
    let send = claim_sync(&rig.state, Some(rig.identity()), Some(vec![Target::Send { eo1_album: "Jul".into(), photo_ids: vec![p] }])).unwrap();
    let slot: Arc<Mutex<Option<Eo1Job>>> = Arc::new(Mutex::new(None));
    let (state, s2) = (rig.state.clone(), slot.clone());
    // The sync is claimed at the Send's `.part` write: after its abort check, before its
    // record write.
    let hook: PartHook = Arc::new(move |_| {
        let mut s = s2.lock().unwrap();
        if s.is_none() {
            *s = Some(claim_sync(&state, None, None).unwrap());
        }
        Ok(())
    });
    let sent = send.run_with(&show_off_frame(), &hook, &|_| Ok(())).unwrap();
    assert_eq!(counts(&sent).written, 1, "{sent:?}");
    let sync = slot.lock().unwrap().take().unwrap();
    let out = sync.run_with(&show_off_frame(), &no_part_hook(), &|_| Ok(())).unwrap();
    assert_eq!(counts(&out).removed, 0, "{out:?}");
    assert_eq!(rig.files("Jul").len(), 1, "the sent file was deleted by the sync");
}

/// A file of the very name a photo would get, put there by hand, is left alone.
#[test]
fn a_hand_placed_file_under_a_photos_name_is_skipped_not_replaced() {
    let rig = Rig::new("eo1-taken");
    let id = rig.photo("taken.jpg", &jpeg(900, 1600, 1, false));
    rig.linked_album("Jul", &[id]);
    let uuid = rig.with(|c| c.get_photo(id).unwrap().uuid);
    let name = format!("2024-12-24 taken [{uuid}].jpg");
    std::fs::create_dir_all(rig.folder.join("Jul")).unwrap();
    std::fs::write(rig.folder.join("Jul").join(&name), b"mine").unwrap();
    let c = rig.sync();
    assert_eq!((counts(&c).written, counts(&c).skipped), (0, 1), "{c:?}");
    assert_eq!(std::fs::read(rig.folder.join("Jul").join(&name)).unwrap(), b"mine");
}

// ── Acceptance check 5 ────────────────────────────────────────────────────────

/// A sync stopped half-way — the share failing while the third file is written — leaves
/// only `.part` leftovers and whole JPEGs, and the next sync finishes it.
#[test]
fn a_sync_stopped_halfway_leaves_part_files_and_whole_jpegs_and_the_next_finishes_it() {
    let rig = Rig::new("eo1-halfway");
    let ids: Vec<i64> = (0..4).map(|i| rig.photo(&format!("p{i}.jpg"), &jpeg(900, 1600, 1, false))).collect();
    rig.linked_album("Jul", &ids);
    let parts = Arc::new(Mutex::new(0usize));
    let seen = parts.clone();
    let failing: PartHook = Arc::new(move |_| {
        let mut n = seen.lock().unwrap();
        *n += 1;
        if *n == 3 {
            Err("the share went away".into())
        } else {
            Ok(())
        }
    });
    let stopped = rig.sync_with(&failing);
    assert!(stopped.stopped.as_deref().is_some_and(|s| s.contains("the share went away")), "{stopped:?}");
    assert_eq!(counts(&stopped).written, 2);
    let files = rig.files("Jul");
    let (part, whole): (Vec<_>, Vec<_>) = files.iter().partition(|(n, _)| n.ends_with(".part"));
    assert_eq!(part.len(), 1, "{:?}", files.keys());
    assert_eq!(whole.len(), 2, "{:?}", files.keys());
    for (name, bytes) in whole {
        assert!(name.ends_with(".jpg"));
        inspect(bytes); // a whole JPEG
    }

    let finished = rig.sync();
    let c = counts(&finished);
    assert_eq!((c.written, c.unchanged), (2, 2), "{finished:?}");
    let files = rig.files("Jul");
    assert_eq!(files.len(), 4, "{:?}", files.keys());
    assert!(files.keys().all(|n| n.ends_with(".jpg")), "no leftovers: {:?}", files.keys());
}

/// Cancel half-way, with the third file renamed into place but not yet recorded as
/// finished: the run stops there, and the next one writes that file again.
#[test]
fn a_cancel_halfway_stops_before_the_next_photo_and_the_next_sync_finishes_it() {
    let rig = Rig::new("eo1-cancel");
    let ids: Vec<i64> = (0..4).map(|i| rig.photo(&format!("p{i}.jpg"), &jpeg(900, 1600, 1, false))).collect();
    rig.linked_album("Jul", &ids);
    let job = claim_sync(&rig.state, None, None).unwrap();
    let abort = job.abort_handle();
    let job_id = job.job;
    let count = Arc::new(Mutex::new(0usize));
    let seen = count.clone();
    let cancel_at_second: PartHook = Arc::new(move |_| {
        let mut n = seen.lock().unwrap();
        *n += 1;
        if *n == 2 {
            abort.store(true, Ordering::Relaxed);
        }
        Ok(())
    });
    let outcome = job.run_with(&show_off_frame(), &cancel_at_second, &|_| panic!("no server")).unwrap();
    assert_eq!(outcome.stopped.as_deref(), Some(SYNC_CANCELLED), "{outcome:?}");
    assert!(rig.progress.0.lock().unwrap().iter().all(|(_, total, job)| *total == 4 && *job == job_id));
    let files = rig.files("Jul");
    assert!(files.len() <= 2 && files.keys().all(|n| n.ends_with(".jpg") || n.ends_with(".part")), "{:?}", files.keys());
    let finished = rig.sync();
    assert_eq!(rig.files("Jul").len(), 4, "{finished:?}");
    assert!(rig.files("Jul").keys().all(|n| n.ends_with(".jpg")));
}

// ── The Set EO1 crop modal ────────────────────────────────────────────────────

/// The modal lists the selection, then the linked albums' photos a sync found needing a
/// look; a confirmed crop drops a photo from "needs a look" and the next sync sends it.
#[test]
fn the_crop_modal_lists_the_selection_and_the_photos_that_need_a_look() {
    let rig = Rig::new("eo1-crop-list");
    let tall = rig.photo("tall.jpg", &jpeg(900, 1600, 1, false));
    let wide = rig.photo("wide.jpg", &jpeg(1200, 800, 1, false));
    let loose = rig.photo("loose.jpg", &jpeg(1000, 1000, 1, false));
    rig.linked_album("Jul", &[tall, wide]);
    // Before any sync nothing is known to need a look.
    let before = crop_candidates(&rig.state, rig.identity(), &[loose]).unwrap();
    assert_eq!(before.iter().map(|c| (c.photo_id, c.needs_look)).collect::<Vec<_>>(), [(loose, false)]);
    rig.sync();
    let listed = crop_candidates(&rig.state, rig.identity(), &[loose, wide]).unwrap();
    assert_eq!(
        listed.iter().map(|c| (c.photo_id, c.name.as_str(), c.needs_look, c.confirmed)).collect::<Vec<_>>(),
        [(loose, "loose.jpg", false, false), (wide, "wide.jpg", true, false)],
        "the selection first, a photo listed once, and the tall one needs no look"
    );
    set_crop(&rig.state, rig.identity(), wide, 0, 0, crop::default_crop(1.5, None)).unwrap();
    let after = crop_candidates(&rig.state, rig.identity(), &[]).unwrap();
    assert!(after.is_empty(), "{after:?}");
    assert_eq!(counts(&rig.sync()).written, 1);
}

/// The preview is the sync's own render, downscaled; it opens on the default crop (or the
/// confirmed one) and records the frame, so a sync knows the shape without rendering.
#[test]
fn the_crop_preview_renders_the_version_and_remembers_its_shape() {
    let rig = Rig::new("eo1-crop-preview");
    let wide = rig.photo("wide.jpg", &jpeg(2400, 1600, 1, false));
    let preview = crop_preview(&rig.state, rig.identity(), wide, &show_off_frame()).unwrap();
    assert_eq!((preview.photo_id, preview.version_key, preview.confirmed), (wide, 0, false));
    assert!((preview.aspect - 1.5).abs() < 1e-6, "{}", preview.aspect);
    assert!(preview.image.width() <= PREVIEW_EDGE && preview.image.height() <= PREVIEW_EDGE);
    assert_eq!(preview.rect, crop::default_crop(1.5, None));
    // The frame is known now: linked and synced, it needs a crop without being rendered.
    rig.linked_album("Jul", &[wide]);
    let job = claim_sync(&rig.state, None, None).unwrap();
    let never: FrameRenderer = Arc::new(|_| panic!("rendered again"));
    let outcome = job.run_with(&never, &no_part_hook(), &|_| Ok(())).unwrap();
    assert_eq!(counts(&outcome).need_crop, 1);
    // Confirmed, the preview opens on it.
    let rect = CropRect { x: 0.1, y: 0.0, w: crop::default_crop(1.5, None).w, h: 1.0 };
    set_crop(&rig.state, rig.identity(), wide, 0, 0, rect).unwrap();
    let again = crop_preview(&rig.state, rig.identity(), wide, &show_off_frame()).unwrap();
    assert!(again.confirmed);
    assert!((again.rect.x - 0.1).abs() < 1e-9, "{:?}", again.rect);
}

/// After a switch to a catalog with colliding ids, the modal's reads and its Confirm fail
/// closed.
#[test]
fn the_crop_modal_fails_closed_after_a_switch() {
    let rig = Rig::new("eo1-crop-switch");
    let wide = rig.photo("wide.jpg", &jpeg(1200, 800, 1, false));
    let old = rig.identity();
    let other = Catalog::open(&rig.dir.join("other.chairphoto"), &rig.root).unwrap();
    let other_id = other.upsert_photo(&rig.root.join("other.jpg"), None, 0, 1).unwrap().id;
    assert_eq!(other_id, wide, "the ids collide");
    super::super::detach_catalog_and_trip_jobs(&rig.state).unwrap();
    super::super::publish_catalog_and_reset_jobs(&rig.state, other).unwrap();
    assert_eq!(crop_candidates(&rig.state, old, &[wide]).unwrap_err(), CATALOG_CHANGED);
    assert_eq!(crop_preview(&rig.state, old, wide, &show_off_frame()).err().as_deref(), Some(CATALOG_CHANGED));
    assert_eq!(set_crop(&rig.state, old, wide, 0, 0, crop::default_crop(1.5, None)).unwrap_err(), CATALOG_CHANGED);
    let stored = rig.with(|c| store::crop(c.conn(), wide, 0).unwrap());
    assert_eq!(stored, None, "nothing written to the new catalog");
}

// ── Membership ────────────────────────────────────────────────────────────────

/// A photo still in the album is still a member while it is flagged missing (its folder
/// being rescanned, its volume unmounted) or stacked under another photo: its file and
/// record stay. Only leaving the album (or the trash) removes it. Review M1 (probe P1).
#[test]
fn a_missing_or_stacked_member_keeps_its_file_and_record() {
    let rig = Rig::new("eo1-members");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    let b = rig.photo("b.jpg", &jpeg(900, 1600, 1, false));
    let c = rig.photo("c.jpg", &jpeg(900, 1600, 1, false));
    let (album, _) = rig.linked_album("Jul", &[a, b, c]);
    assert_eq!(counts(&rig.sync()).written, 3);
    let before = rig.files("Jul");
    // As Catalog::mark_folder_scan_started does to every photo of a folder being rescanned,
    // and as stacking a JPEG under its RAW does.
    rig.with(|cat| {
        cat.conn().execute("UPDATE photos SET missing = 1 WHERE id = ?1", [a]).unwrap();
        cat.conn().execute("UPDATE photos SET stack_parent_id = ?1 WHERE id = ?2", [c, b]).unwrap();
    });
    let out = rig.sync();
    assert_eq!((counts(&out).removed, counts(&out).written), (0, 0), "{out:?}");
    assert_eq!(rig.files("Jul"), before);
    assert_eq!(rig.with(|cat| store::record_count(cat.conn()).unwrap()), 3);

    // Leaving the album still removes it.
    rig.with(|cat| cat.remove_photos_from_album(album, &[b]).unwrap());
    assert_eq!(counts(&rig.sync()).removed, 1);
}

/// A smart album is the rule as the library shows it: a stacked child (a camera JPEG under
/// its RAW) is not listed apart from its master there, so it does not go to the frame twice.
/// An explicit album keeps a stacked child the user added (above). Review M1' (probe N1).
#[test]
fn a_smart_album_leaves_out_stacked_children_as_the_library_does() {
    let rig = Rig::new("eo1-smart-stacked");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    let b = rig.photo("b.jpg", &jpeg(900, 1600, 1, false));
    rig.with(|c| c.conn().execute("UPDATE photos SET stack_parent_id = ?1 WHERE id = ?2", [a, b]).unwrap());
    let smart = rig.with(|c| {
        c.create_smart_album("Xmas", r#"{"match":"all","conditions":[{"field":"capture_time","op":"between","value":["2024-12-01","2024-12-31"]}]}"#)
            .unwrap()
    });
    let listed = rig.with(|c| c.list_photos(&crate::catalog::PhotoQuery { smart_album_id: Some(smart), ..Default::default() }).unwrap().len());
    assert_eq!(listed, 1);
    link_album(&rig.state, rig.identity(), Source::SmartAlbum(smart), "Xmas").unwrap();
    rig.sync();
    let names: Vec<String> = rig.files("Xmas").into_keys().collect();
    assert_eq!(names.len(), 1, "the frame holds a photo the smart album does not show: {names:?}");
}

/// A member whose name changes (here its title) keeps its old file until the new one is
/// written: while its original is unreachable, the frame keeps showing it under the old
/// name. Once reachable, the new file is written and the old one removed. Review L1
/// (probe P2).
#[test]
fn a_renamed_member_keeps_its_old_file_until_the_new_one_is_written() {
    let rig = Rig::new("eo1-rename-offline");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    rig.linked_album("Jul", &[a]);
    assert_eq!(counts(&rig.sync()).written, 1);
    let before = rig.files("Jul");
    rig.with(|c| {
        let mut f = c.get_iptc(a).unwrap_or_default();
        f.title = "Renamed".into();
        c.set_iptc(a, &f).unwrap();
    });
    std::fs::rename(rig.root.join("a.jpg"), rig.root.join("a.jpg.away")).unwrap();
    let out = rig.sync();
    assert_eq!((counts(&out).removed, counts(&out).written), (0, 0), "{out:?}");
    assert_eq!(rig.files("Jul"), before, "the photo left the frame while still in the album");
    assert_eq!(rig.with(|c| store::record_count(c.conn()).unwrap()), 1);

    std::fs::rename(rig.root.join("a.jpg.away"), rig.root.join("a.jpg")).unwrap();
    let out = rig.sync();
    assert_eq!((counts(&out).removed, counts(&out).written), (1, 1), "{out:?}");
    let names: Vec<String> = rig.files("Jul").into_keys().collect();
    assert_eq!(names.len(), 1);
    assert!(names[0].contains("Renamed"), "{names:?}");
}

/// The same for a smart album: a missing photo the rule still matches keeps its file.
#[test]
fn a_missing_smart_album_member_keeps_its_file() {
    let rig = Rig::new("eo1-smart-members");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    let b = rig.photo("b.jpg", &jpeg(900, 1600, 1, false));
    let smart = rig.with(|c| c.create_smart_album("Everything", r#"{"match":"all","conditions":[]}"#).unwrap());
    link_album(&rig.state, rig.identity(), Source::SmartAlbum(smart), "All").unwrap();
    assert_eq!(counts(&rig.sync()).written, 2);
    rig.with(|c| c.conn().execute("UPDATE photos SET missing = 1 WHERE id = ?1", [a]).unwrap());
    let out = rig.sync();
    assert_eq!(counts(&out).removed, 0, "{out:?}");
    assert_eq!(rig.files("All").len(), 2);
    let _ = b;
}

// ── Two catalogs, one share ───────────────────────────────────────────────────

/// The laptop's and the desktop's catalogs hold the same photo (the same UUID) under
/// different row ids. Both link an album to the same EO1 album: the second sync names the
/// photo's file as the first did, finds it unrecorded and skips it, so the frame shows the
/// photo once and nothing is deleted.
#[test]
fn a_second_catalog_with_the_same_photo_writes_no_duplicate() {
    let rig = Rig::new("eo1-two-catalogs");
    let p = rig.photo("p.jpg", &jpeg(900, 1600, 1, false));
    rig.linked_album("Jul", &[p]);
    assert_eq!(counts(&rig.sync()).written, 1);
    let first = rig.files("Jul");
    let uuid: String = rig.with(|c| c.get_photo(p).unwrap().uuid);

    let other = Catalog::open(&rig.dir.join("desktop.chairphoto"), &rig.root).unwrap();
    // Another photo first, so the shared photo's row id differs from the laptop's.
    let filler = rig.root.join("filler.jpg");
    std::fs::write(&filler, jpeg(900, 1600, 1, false)).unwrap();
    other.upsert_photo(&filler, None, 0, 1).unwrap();
    let q = other.upsert_photo(&rig.root.join("p.jpg"), None, 0, 1).unwrap().id;
    assert_ne!(q, p);
    other.conn().execute("UPDATE photos SET uuid = ?1, capture_time = '2024-12-24 18:30:00' WHERE id = ?2", rusqlite::params![uuid, q]).unwrap();
    super::super::detach_catalog_and_trip_jobs(&rig.state).unwrap();
    super::super::publish_catalog_and_reset_jobs(&rig.state, other).unwrap();
    join_share(&rig);
    rig.linked_album("Jul", &[q]);
    let out = rig.sync();
    let c = counts(&out);
    assert_eq!((c.written, c.removed, c.skipped), (0, 0, 1), "{out:?}");
    assert_eq!(rig.files("Jul"), first, "no second file on the frame");
}

// ── The share offline ─────────────────────────────────────────────────────────

/// With the EO1 folder gone (an unmounted share), the run stops before writing anything and
/// the record is untouched; an empty folder where files were written before counts as gone.
#[test]
fn an_offline_share_stops_the_sync_before_anything_is_written() {
    let rig = Rig::new("eo1-offline");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    let (album, _) = rig.linked_album("Jul", &[a]);
    assert_eq!(counts(&rig.sync()).written, 1);
    let records = rig.with(|c| store::record_count(c.conn()).unwrap());

    std::fs::remove_dir_all(&rig.folder).unwrap();
    rig.with(|c| c.remove_photos_from_album(album, &[a]).unwrap());
    let job = claim_sync(&rig.state, None, None).unwrap();
    let err = job.run_with(&show_off_frame(), &no_part_hook(), &|_| panic!("no server")).unwrap_err();
    assert_eq!(err, FOLDER_OFFLINE);
    assert!(!rig.folder.exists(), "nothing was created");
    assert_eq!(rig.with(|c| store::record_count(c.conn()).unwrap()), records, "the record is untouched");

    // The mount point is back but empty (the share is not mounted): it has no marker.
    std::fs::create_dir_all(&rig.folder).unwrap();
    let job = claim_sync(&rig.state, None, None).unwrap();
    let err = job.run_with(&show_off_frame(), &no_part_hook(), &|_| panic!("no server")).unwrap_err();
    assert_eq!(err, NO_MARKER);
    assert!(err.contains("mounted"), "{err}");
    assert_eq!(std::fs::read_dir(&rig.folder).unwrap().count(), 0);
}

/// The share drops mid-run, leaving an empty, writable mount point: the run stops instead
/// of reading "not found" as "deleted" or re-creating the album folder on the mount point,
/// so no record of a file still on the share is dropped. Review M2 (probe P4). With
/// `then_write`, a photo still to be written follows the drop; without, the deletes do.
fn share_drops_mid_run(tag: &str, then_write: bool) {
    let rig = Rig::new(tag);
    let keep = rig.photo("keep.jpg", &jpeg(900, 1600, 1, false));
    let leaving = rig.photo("leaving.jpg", &jpeg(900, 1600, 1, false));
    let fresh = rig.photo("fresh.jpg", &jpeg(900, 1600, 1, false));
    let late = rig.photo("late.jpg", &jpeg(900, 1600, 1, false));
    let (album, _) = rig.linked_album("Jul", &[keep, leaving]);
    assert_eq!(counts(&rig.sync()).written, 2);
    rig.with(|c| {
        c.remove_photos_from_album(album, &[leaving]).unwrap();
        c.add_photos_to_album(album, &[fresh]).unwrap();
        if then_write {
            c.add_photos_to_album(album, &[late]).unwrap();
        }
    });
    let folder = rig.folder.clone();
    let away = rig.dir.join("share-unmounted");
    let dropped = Mutex::new(false);
    let drop_share: FrameRenderer = Arc::new(move |item| {
        let mut d = dropped.lock().unwrap();
        if !*d {
            // The mount goes away: the share's content is elsewhere, the mount point empty.
            *d = true;
            std::fs::rename(&folder, &away).unwrap();
            std::fs::create_dir_all(&folder).unwrap();
            return Err("I/O error".into());
        }
        show_off_frame()(item)
    });
    let job = claim_sync(&rig.state, None, None).unwrap();
    let out = job.run_with(&drop_share, &no_part_hook(), &|_| Ok(())).unwrap();
    assert_eq!(out.stopped.as_deref(), Some(SHARE_GONE), "{out:?}");
    assert_eq!(counts(&out).removed, 0, "{out:?}");
    assert_eq!(rig.with(|c| store::record_count(c.conn()).unwrap()), 2, "a record was dropped while its file is on the share");
    assert_eq!(std::fs::read_dir(&rig.folder).unwrap().count(), 0, "nothing was created on the empty mount point");
    assert_eq!(std::fs::read_dir(rig.dir.join("share-unmounted").join("Jul")).unwrap().count(), 2);
}

#[test]
fn a_share_dropping_before_the_deletes_stops_the_run_and_keeps_the_records() {
    share_drops_mid_run("eo1-drop-delete", false);
}

#[test]
fn a_share_dropping_before_a_write_stops_the_run_and_creates_nothing() {
    share_drops_mid_run("eo1-drop-write", true);
}

/// The very first run (no records yet) loses its share before it has written anything: the
/// empty mount point left behind is not the folder the run started on, so no album folder or
/// file lands there. Review L2' (probe N4).
#[test]
fn a_first_run_losing_its_share_writes_nothing_onto_the_mount_point() {
    let rig = Rig::new("eo1-first-drop");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    let b = rig.photo("b.jpg", &jpeg(900, 1600, 1, false));
    rig.linked_album("Jul", &[a, b]);
    let folder = rig.folder.clone();
    let away = rig.dir.join("share-unmounted");
    let dropped = Mutex::new(false);
    let drop_share: FrameRenderer = Arc::new(move |item| {
        let mut d = dropped.lock().unwrap();
        if !*d {
            *d = true;
            std::fs::rename(&folder, &away).unwrap();
            std::fs::create_dir_all(&folder).unwrap();
            return Err("I/O error".into());
        }
        show_off_frame()(item)
    });
    let job = claim_sync(&rig.state, None, None).unwrap();
    let out = job.run_with(&drop_share, &no_part_hook(), &|_| Ok(())).unwrap();
    assert_eq!(out.stopped.as_deref(), Some(SHARE_GONE), "{out:?}");
    assert_eq!(std::fs::read_dir(&rig.folder).unwrap().count(), 0, "wrote onto the empty mount point");
    assert_eq!(rig.with(|c| store::record_count(c.conn()).unwrap()), 0);
}

/// A first run whose share stays put writes every album, each into a folder of its own
/// (the re-check before creating the second album folder passes).
#[test]
fn a_first_run_creates_each_album_folder() {
    let rig = Rig::new("eo1-first-run");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    let b = rig.photo("b.jpg", &jpeg(900, 1600, 1, false));
    rig.linked_album("Jul", &[a]);
    rig.linked_album("Aug", &[b]);
    let out = rig.sync();
    assert_eq!(out.albums.iter().map(|a| a.counts.written).sum::<usize>(), 2, "{out:?}");
    assert_eq!((rig.files("Jul").len(), rig.files("Aug").len()), (1, 1));
}

/// A delete-only pass over an album folder that is not there (removed by hand) creates no
/// folder and keeps the records: "not found" means deleted only inside a readable album
/// folder. Unlink follows the same rule.
#[test]
fn a_missing_album_folder_keeps_its_records_and_is_not_created() {
    let rig = Rig::new("eo1-no-album-dir");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    let b = rig.photo("b.jpg", &jpeg(900, 1600, 1, false));
    let (album, _) = rig.linked_album("Jul", &[a]);
    let (_, other) = rig.linked_album("Aug", &[b]);
    assert_eq!(rig.sync().albums.iter().map(|a| a.counts.written).sum::<usize>(), 2);
    std::fs::remove_dir_all(rig.folder.join("Jul")).unwrap();
    rig.with(|c| c.remove_photos_from_album(album, &[a]).unwrap());
    let out = rig.sync();
    assert!(out.stopped.is_none(), "{out:?}");
    assert_eq!(out.albums[0].counts.removed, 0, "{out:?}");
    assert!(!rig.folder.join("Jul").exists(), "a delete-only pass created the album folder");
    assert_eq!(rig.with(|c| store::record_count(c.conn()).unwrap()), 2);

    std::fs::remove_dir_all(rig.folder.join("Aug")).unwrap();
    std::fs::write(rig.folder.join("keeps-the-share-non-empty.txt"), b"x").unwrap();
    let done = unlink(&rig.state, rig.identity(), other, true).unwrap();
    assert_eq!((done.deleted, done.kept), (0, 1));
    assert_eq!(rig.with(|c| store::record_count(c.conn()).unwrap()), 2, "Unlink kept the record of a file it could not see");
}

// ── The share marker ──────────────────────────────────────────────────────────

/// Unmount the share: its content moves elsewhere and an empty mount point is left at the
/// EO1 folder's path. Returns where the share's content went.
fn unmount(rig: &Rig) -> PathBuf {
    let away = rig.dir.join("share-unmounted");
    std::fs::rename(&rig.folder, &away).unwrap();
    std::fs::create_dir_all(&rig.folder).unwrap();
    away
}

/// The very first sync (no records anywhere) with the share already unmounted: the empty
/// mount point is writable and holds nothing, yet nothing is written onto it, because it
/// has no marker.
#[test]
fn a_first_sync_with_the_share_already_down_writes_nothing_onto_the_mount_point() {
    let rig = Rig::new("eo1-first-down");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    rig.linked_album("Jul", &[a]);
    unmount(&rig);
    let job = claim_sync(&rig.state, None, None).unwrap();
    let r = job.run_with(&show_off_frame(), &no_part_hook(), &|_| panic!("no server"));
    assert!(r.is_err(), "the run went ahead on the empty mount point: {r:?}");
    let on_mount: Vec<_> = std::fs::read_dir(&rig.folder).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(on_mount.is_empty(), "wrote onto the mount point: {on_mount:?}");
    assert_eq!(rig.with(|c| store::record_count(c.conn()).unwrap()), 0);
}

/// With files written to one share, the EO1 folder pointed at a new, empty share and
/// confirmed (what Preferences → Save of a new folder does): the next sync writes there.
/// Review L2 (probe P3).
#[test]
fn a_new_empty_share_once_confirmed_is_synced() {
    let rig = Rig::new("eo1-new-share");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    rig.linked_album("Jul", &[a]);
    assert_eq!(counts(&rig.sync()).written, 1);
    let fresh = rig.dir.join("new-share");
    std::fs::create_dir_all(&fresh).unwrap();
    assert!(confirm_folder(&rig.state, rig.identity(), &fresh, false).unwrap().created);
    let out = rig.sync();
    assert_eq!(counts(&out).written, 1, "{out:?}");
    assert_eq!(std::fs::read_dir(fresh.join("Jul")).unwrap().count(), 1);
}

/// Records belong to the share they were written to. The EO1 folder moves to a new share
/// while a photo leaves the album: the sync there leaves the old share's record of it alone
/// (no file of it on the new share to delete). Back on the old share, that record is still
/// the catalog's, and its file is deleted there.
#[test]
fn a_shares_records_wait_for_it_while_the_folder_points_elsewhere() {
    let rig = Rig::new("eo1-two-shares");
    let leaving = rig.photo("leaving.jpg", &jpeg(900, 1600, 1, false));
    let staying = rig.photo("staying.jpg", &jpeg(900, 1600, 1, false));
    let (album, _) = rig.linked_album("Jul", &[leaving, staying]);
    assert_eq!(counts(&rig.sync()).written, 2);
    let fresh = rig.dir.join("new-share");
    std::fs::create_dir_all(&fresh).unwrap();
    confirm_folder(&rig.state, rig.identity(), &fresh, false).unwrap();
    rig.with(|c| c.remove_photos_from_album(album, &[leaving]).unwrap());
    let there = rig.sync();
    assert_eq!((counts(&there).written, counts(&there).removed), (1, 0), "{there:?}");

    assert!(!confirm_folder(&rig.state, rig.identity(), &rig.folder, false).unwrap().created, "back to the old share");
    let back = rig.sync();
    assert_eq!((counts(&back).removed, counts(&back).unchanged), (1, 1), "{back:?}");
    let names: Vec<String> = rig.files("Jul").into_keys().collect();
    assert!(names.len() == 1 && names[0].contains("staying"), "{names:?}");
}

/// A catalog that wrote files before markers existed: Use this folder on the folder it wrote
/// to makes those records the share's, so its files are still updated and removed.
#[test]
fn records_from_before_the_marker_become_the_confirmed_shares() {
    let rig = Rig::new("eo1-legacy");
    let leaving = rig.photo("leaving.jpg", &jpeg(900, 1600, 1, false));
    let staying = rig.photo("staying.jpg", &jpeg(900, 1600, 1, false));
    let (album, _) = rig.linked_album("Jul", &[leaving, staying]);
    assert_eq!(counts(&rig.sync()).written, 2);
    // As before markers: no share confirmed, records naming none, no marker on the share.
    rig.with(|c| {
        c.set_setting(KEY_SHARE, "").unwrap();
        c.conn().execute("UPDATE eo1__files SET share = ''", []).unwrap();
    });
    std::fs::remove_file(rig.folder.join(crate::eo1::share::MARKER)).unwrap();
    assert!(confirm_folder(&rig.state, rig.identity(), &rig.folder, false).unwrap().created);
    rig.with(|c| c.remove_photos_from_album(album, &[leaving]).unwrap());
    let out = rig.sync();
    assert_eq!((counts(&out).removed, counts(&out).unchanged), (1, 1), "{out:?}");
}

/// A folder set without being confirmed (a catalog from before the marker) is refused at
/// the claim and named in the preferences; a marker naming another share stops the run.
/// Confirming the folder answers both.
#[test]
fn an_unconfirmed_folder_or_another_share_is_refused_until_confirmed() {
    let rig = Rig::new("eo1-unconfirmed");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    rig.linked_album("Jul", &[a]);
    rig.with(|c| c.set_setting(KEY_SHARE, "").unwrap());
    assert_eq!(claim_sync(&rig.state, None, None).err().as_deref(), Some(NOT_CONFIRMED));
    let settings = rig.with(|c| read_settings(c).unwrap());
    assert_eq!(share_problem(&settings), Some(ShareRefused::NotConfirmed));
    assert!(ShareRefused::NotConfirmed.confirmable());

    assert!(!confirm_folder(&rig.state, rig.identity(), &rig.folder, false).unwrap().created, "the marker was there: adopted");
    // Another share's marker at the same path (a different share mounted there).
    let other = rig.dir.join("other-share");
    std::fs::create_dir_all(&other).unwrap();
    crate::eo1::share::confirm(&other, "another-catalog", None).unwrap();
    std::fs::rename(other.join(crate::eo1::share::MARKER), rig.folder.join(crate::eo1::share::MARKER)).unwrap();
    let job = claim_sync(&rig.state, None, None).unwrap();
    assert_eq!(job.run_with(&show_off_frame(), &no_part_hook(), &|_| panic!("no server")).unwrap_err(), OTHER_SHARE);
    assert!(rig.files("Jul").is_empty());

    confirm_folder(&rig.state, rig.identity(), &rig.folder, false).unwrap();
    assert_eq!(counts(&rig.sync()).written, 1);
}

// ── Confirming the folder ─────────────────────────────────────────────────────

/// A catalog whose `eo1__files` predates shares, whose first EO1 call is Use this folder:
/// the table is brought up to date before the confirmation's own transaction, so the
/// records are adopted. Review L-1 (probe M1).
#[test]
fn confirming_on_a_catalog_from_before_shares_migrates_and_adopts() {
    let dir = TestTmpDir::new("eo1-confirm-old-schema");
    let root = dir.join("library");
    let folder = dir.join("eo1-share");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&folder).unwrap();
    let state = AppState::default();
    let c = Catalog::open(&dir.join("c.chairphoto"), &root).unwrap();
    c.conn()
        .execute_batch(
            "CREATE TABLE eo1__links (id INTEGER PRIMARY KEY AUTOINCREMENT, source_kind TEXT NOT NULL, source_id INTEGER NOT NULL,
                eo1_album TEXT NOT NULL, last_sync_at INTEGER, last_result TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL,
                UNIQUE (source_kind, source_id));
             CREATE TABLE eo1__files (id INTEGER PRIMARY KEY AUTOINCREMENT, eo1_album TEXT NOT NULL, file_name TEXT NOT NULL,
                photo_id INTEGER NOT NULL, version_key INTEGER NOT NULL, crop TEXT NOT NULL, inputs_hash TEXT NOT NULL,
                link_id INTEGER REFERENCES eo1__links(id) ON DELETE SET NULL, written_at INTEGER NOT NULL, UNIQUE (eo1_album, file_name));
             INSERT INTO eo1__files (eo1_album, file_name, photo_id, version_key, crop, inputs_hash, written_at)
                VALUES ('Jul', 'a.jpg', 1, 0, '{}', 'h1', 11);",
        )
        .unwrap();
    c.set_setting(KEY_FOLDER, &folder.to_string_lossy()).unwrap();
    std::fs::create_dir_all(folder.join("Jul")).unwrap();
    std::fs::write(folder.join("Jul").join("a.jpg"), b"x").unwrap();
    *state.catalog.lock().unwrap() = Some(c);
    let identity = super::super::catalog_identity(&state).unwrap();
    let confirmed = confirm_folder(&state, identity, &folder, false).unwrap();
    let shares: Vec<String> = super::super::with_catalog(&state, |c| {
        Ok(c.conn().prepare("SELECT share FROM eo1__files")?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    })
    .unwrap();
    assert_eq!(shares, [confirmed.share], "the old record is the confirmed share's");
}

/// When the catalog-side step of a confirmation fails, the marker it created on the share
/// is taken back: nothing names a share the catalog never stored. Review L-1.
#[test]
fn a_confirmation_the_catalog_refuses_leaves_no_marker() {
    let rig = Rig::new("eo1-confirm-refused");
    let fresh = rig.dir.join("new-share");
    std::fs::create_dir_all(&fresh).unwrap();
    rig.with(|c| {
        c.conn()
            .execute_batch(
                "CREATE TRIGGER refuse_share BEFORE INSERT ON settings WHEN NEW.key = 'eo1.share'
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap()
    });
    let r = confirm_folder(&rig.state, rig.identity(), &fresh, false);
    assert!(r.is_err(), "{r:?}");
    assert!(!fresh.join(crate::eo1::share::MARKER).exists(), "a marker is left for a share the catalog never stored");
    assert_eq!(rig.with(|c| read_settings(c).unwrap()).folder.as_deref(), Some(rig.folder.as_path()), "the folder is unchanged");
}

/// The marker was lost (deleted by hand, or a NAS migration that skipped dotfiles) and the
/// user clicks Use this folder: the marker comes back with the share id the catalog has,
/// so its files there are still its own, updated and removed. Review M-1 (probe M3).
#[test]
fn a_lost_marker_comes_back_with_the_same_share_id() {
    let rig = Rig::new("eo1-lost-marker");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    let b = rig.photo("b.jpg", &jpeg(900, 1600, 1, false));
    let (album, _) = rig.linked_album("Jul", &[a, b]);
    assert_eq!(counts(&rig.sync()).written, 2);
    let share = rig.with(|c| read_settings(c).unwrap()).share.unwrap();
    std::fs::remove_file(rig.folder.join(crate::eo1::share::MARKER)).unwrap();
    let again = confirm_folder(&rig.state, rig.identity(), &rig.folder, false).unwrap();
    assert_eq!(again.share, share, "a new share id strands the catalog's files");
    rig.with(|c| {
        let mut f = c.get_iptc(a).unwrap_or_default();
        f.description = "new caption".into();
        c.set_iptc(a, &f).unwrap();
        c.remove_photos_from_album(album, &[b]).unwrap();
    });
    let out = rig.sync();
    assert_eq!((counts(&out).written, counts(&out).removed), (1, 1), "{out:?}");
}

/// The share is down (an empty mount point) and the user clicks Use this folder for a
/// catalog that has files there: refused, with nothing written onto the mount point, since
/// an empty folder where this catalog wrote files is most likely an unmounted share.
#[test]
fn use_this_folder_on_an_empty_mount_point_with_records_is_refused() {
    let rig = Rig::new("eo1-confirm-empty");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    rig.linked_album("Jul", &[a]);
    assert_eq!(counts(&rig.sync()).written, 1);
    unmount(&rig);
    let r = confirm_folder(&rig.state, rig.identity(), &rig.folder, false);
    assert!(r.is_err(), "{r:?}");
    assert_eq!(std::fs::read_dir(&rig.folder).unwrap().count(), 0, "a marker on the mount point");
}

/// Upgrade with the share unmounted: a catalog from before markers, its share down. Use
/// this folder on the empty mount point is refused; once the share is back, Use this folder
/// adopts the old records onto it and the catalog's file there is updated. Review M-1
/// (probe M4).
#[test]
fn an_upgrade_with_the_share_down_keeps_the_records_for_the_real_share() {
    let rig = Rig::new("eo1-upgrade-down");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    rig.linked_album("Jul", &[a]);
    assert_eq!(counts(&rig.sync()).written, 1);
    rig.with(|c| {
        c.set_setting(KEY_SHARE, "").unwrap();
        c.conn().execute("UPDATE eo1__files SET share = ''", []).unwrap();
    });
    std::fs::remove_file(rig.folder.join(crate::eo1::share::MARKER)).unwrap();
    let away = unmount(&rig);
    let r = confirm_folder(&rig.state, rig.identity(), &rig.folder, false);
    assert!(r.is_err(), "the empty mount point was taken for the share: {r:?}");
    assert_eq!(std::fs::read_dir(&rig.folder).unwrap().count(), 0);

    std::fs::remove_dir_all(&rig.folder).unwrap();
    std::fs::rename(&away, &rig.folder).unwrap();
    confirm_folder(&rig.state, rig.identity(), &rig.folder, false).unwrap();
    rig.with(|c| {
        let mut f = c.get_iptc(a).unwrap_or_default();
        f.description = "new caption".into();
        c.set_iptc(a, &f).unwrap();
    });
    let out = rig.sync();
    assert_eq!((counts(&out).written, counts(&out).skipped), (1, 0), "{out:?}");
}

/// Probe M4 as the reviewer ran it, with the user forcing Use this folder anyway on the
/// empty mount point (the records follow the share id minted there, and a sync writes
/// there). After remount the real share has no marker; Use this folder recreates it with
/// that same id, so the old records match the real share and its file is updated.
#[test]
fn forcing_the_mount_point_then_remounting_keeps_the_records_matching() {
    let rig = Rig::new("eo1-upgrade-forced");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    rig.linked_album("Jul", &[a]);
    assert_eq!(counts(&rig.sync()).written, 1);
    rig.with(|c| {
        c.set_setting(KEY_SHARE, "").unwrap();
        c.conn().execute("UPDATE eo1__files SET share = ''", []).unwrap();
    });
    std::fs::remove_file(rig.folder.join(crate::eo1::share::MARKER)).unwrap();
    let away = unmount(&rig);
    let forced = confirm_folder(&rig.state, rig.identity(), &rig.folder, true).unwrap();
    assert_eq!(counts(&rig.sync()).written, 1, "written onto the mount point, as the user forced");

    std::fs::remove_dir_all(&rig.folder).unwrap();
    std::fs::rename(&away, &rig.folder).unwrap();
    let settings = rig.with(|c| read_settings(c).unwrap());
    assert_eq!(share_problem(&settings), Some(ShareRefused::NoMarker));
    let again = confirm_folder(&rig.state, rig.identity(), &rig.folder, false).unwrap();
    assert_eq!(again.share, forced.share);
    rig.with(|c| {
        let mut f = c.get_iptc(a).unwrap_or_default();
        f.description = "new caption".into();
        c.set_iptc(a, &f).unwrap();
    });
    let out = rig.sync();
    assert_eq!((counts(&out).written, counts(&out).skipped), (1, 0), "{out:?}");
}

/// A marker that cannot be read stops the run, and the answer says how to get past it.
/// Review L-3.
#[test]
fn an_unreadable_marker_stops_the_run_and_says_how_to_recover() {
    let rig = Rig::new("eo1-unreadable-marker");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    rig.linked_album("Jul", &[a]);
    std::fs::write(rig.folder.join(crate::eo1::share::MARKER), b"").unwrap();
    let job = claim_sync(&rig.state, None, None).unwrap();
    let err = job.run_with(&show_off_frame(), &no_part_hook(), &|_| panic!("no server")).unwrap_err();
    assert!(err.starts_with(MARKER_UNREADABLE) && err.contains("delete the hidden .chairphoto-eo1 file"), "{err}");
    assert!(rig.files("Jul").is_empty());
}

// ── Two catalogs, one share: whose file is it ─────────────────────────────────

/// The open catalog (another than the rig's first) joins the share the rig's folder holds
/// (Preferences → EO1 folder, Save).
fn join_share(rig: &Rig) {
    let joined = confirm_folder(&rig.state, rig.identity(), &rig.folder, false).unwrap();
    assert!(!joined.created, "the share already had its marker");
}

/// Catalog A (the rig's) wrote the photo's file; the file vanished from the share (deleted
/// on the server's page, or by hand); catalog B, holding the same photo (the same UUID, so
/// the same name), wrote it again under its own record. Then A is open again. Returns the
/// rig, A's photo, album and link. Review L1' (probes N2a–c).
fn rewritten_by_another_catalog(tag: &str) -> (Rig, i64, i64, i64) {
    let rig = Rig::new(tag);
    let p = rig.photo("p.jpg", &jpeg(900, 1600, 1, false));
    let (album_a, link_a) = rig.linked_album("Jul", &[p]);
    assert_eq!(counts(&rig.sync()).written, 1);
    let uuid: String = rig.with(|c| c.get_photo(p).unwrap().uuid);
    for e in std::fs::read_dir(rig.folder.join("Jul")).unwrap() {
        std::fs::remove_file(e.unwrap().path()).unwrap();
    }
    let a_path = rig.dir.join("c.chairphoto");
    let b = Catalog::open(&rig.dir.join("desktop.chairphoto"), &rig.root).unwrap();
    let filler = rig.root.join("filler.jpg");
    std::fs::write(&filler, jpeg(900, 1600, 1, false)).unwrap();
    b.upsert_photo(&filler, None, 0, 1).unwrap();
    let q = b.upsert_photo(&rig.root.join("p.jpg"), None, 0, 1).unwrap().id;
    b.conn().execute("UPDATE photos SET uuid = ?1, capture_time = '2024-12-24 18:30:00' WHERE id = ?2", rusqlite::params![uuid, q]).unwrap();
    super::super::detach_catalog_and_trip_jobs(&rig.state).unwrap();
    super::super::publish_catalog_and_reset_jobs(&rig.state, b).unwrap();
    join_share(&rig);
    rig.linked_album("Jul", &[q]);
    assert_eq!(counts(&rig.sync()).written, 1, "B writes the file");
    let a = Catalog::open(&a_path, &rig.root).unwrap();
    super::super::detach_catalog_and_trip_jobs(&rig.state).unwrap();
    super::super::publish_catalog_and_reset_jobs(&rig.state, a).unwrap();
    (rig, p, album_a, link_a)
}

/// A's photo leaves A's album: A's record of the file is stale (the file is B's write), so
/// A's sync leaves the file.
#[test]
fn a_stale_record_does_not_delete_the_file_another_catalog_wrote() {
    let (rig, p, album, _) = rewritten_by_another_catalog("eo1-n2a");
    let before = rig.files("Jul");
    rig.with(|c| c.remove_photos_from_album(album, &[p]).unwrap());
    let out = rig.sync();
    assert_eq!(counts(&out).removed, 0, "{out:?}");
    assert_eq!(rig.files("Jul"), before, "A deleted the file catalog B wrote");
    assert_eq!(rig.with(|c| store::record_count(c.conn()).unwrap()), 0, "A's stale record is dropped");
}

/// A's Unlink with Delete files leaves the file B wrote.
#[test]
fn unlink_does_not_delete_the_file_another_catalog_wrote() {
    let (rig, _, _, link) = rewritten_by_another_catalog("eo1-n2b");
    let before = rig.files("Jul");
    let done = unlink(&rig.state, rig.identity(), link, true).unwrap();
    assert_eq!(done.deleted, 0, "{done:?}");
    assert_eq!(rig.files("Jul"), before, "A's Unlink deleted the file catalog B wrote");
}

/// A's caption change does not overwrite the file B wrote.
#[test]
fn a_changed_photo_does_not_overwrite_the_file_another_catalog_wrote() {
    let (rig, p, _, _) = rewritten_by_another_catalog("eo1-n2c");
    let before = rig.files("Jul");
    rig.with(|c| {
        let mut f = c.get_iptc(p).unwrap_or_default();
        f.description = "A's caption".into();
        c.set_iptc(p, &f).unwrap();
    });
    let out = rig.sync();
    assert_eq!(counts(&out).written, 0, "{out:?}");
    assert_eq!(rig.files("Jul"), before, "A overwrote the file catalog B wrote");
    // A's record is dropped: the name is B's file now, skipped like any unrecorded one.
    let again = rig.sync();
    assert_eq!((counts(&again).written, counts(&again).skipped), (0, 1), "{again:?}");
    assert_eq!(rig.files("Jul"), before);
}

// ── The rescan call ───────────────────────────────────────────────────────────

/// With a server address set, a run that wrote something asks that server to rescan, once;
/// without one there is no network call at all (the other tests' rescan panics).
#[test]
fn a_server_address_gets_one_rescan_after_a_run_that_changed_something() {
    let rig = Rig::new("eo1-rescan");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    rig.linked_album("Jul", &[a]);
    rig.with(|c| c.set_setting(KEY_SERVER, "http://192.0.2.1:8090").unwrap());
    let calls = Mutex::new(Vec::new());
    let rescan = |server: &str| {
        calls.lock().unwrap().push(server.to_string());
        Ok(())
    };
    let job = claim_sync(&rig.state, None, None).unwrap();
    let out = job.run_with(&show_off_frame(), &no_part_hook(), &rescan).unwrap();
    assert_eq!(out.rescan, Some(Ok(())));
    assert_eq!(*calls.lock().unwrap(), ["http://192.0.2.1:8090"]);
    let job = claim_sync(&rig.state, None, None).unwrap();
    let out = job.run_with(&show_off_frame(), &no_part_hook(), &rescan).unwrap();
    assert_eq!(out.rescan, None, "nothing changed: no call");
    assert_eq!(calls.lock().unwrap().len(), 1);
}

/// The real rescan request, against a loopback stub: a POST to `/api/ui/rescan` with no body.
#[test]
fn the_rescan_is_a_bodyless_post_to_the_servers_rescan_path() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).unwrap();
        stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}").unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    });
    crate::eo1::rescan::request_rescan(&format!("http://127.0.0.1:{port}/")).unwrap();
    let request = server.join().unwrap();
    assert!(request.starts_with("POST /api/ui/rescan HTTP/1.1\r\n"), "{request}");
    assert!(!request.to_ascii_lowercase().contains("content-length: ") || request.to_ascii_lowercase().contains("content-length: 0"), "{request}");
}

// ── Unlink ────────────────────────────────────────────────────────────────────

/// Unlink with delete removes exactly the link's files; with keep, the files stay and no
/// later sync of a new link to that album deletes them.
#[test]
fn unlink_deletes_only_the_links_files_or_keeps_them_unowned() {
    let rig = Rig::new("eo1-unlink");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    let b = rig.photo("b.jpg", &jpeg(900, 1600, 1, false));
    let (_, jul) = rig.linked_album("Jul", &[a]);
    let (_, sommer) = rig.linked_album("Sommer", &[b]);
    rig.sync();
    std::fs::write(rig.folder.join("Jul").join("hand.jpg"), b"x").unwrap();

    let gone = unlink(&rig.state, rig.identity(), jul, true).unwrap();
    assert_eq!(gone, Unlinked { deleted: 1, kept: 0 });
    assert_eq!(rig.files("Jul").into_keys().collect::<Vec<_>>(), ["hand.jpg"]);

    let kept = unlink(&rig.state, rig.identity(), sommer, false).unwrap();
    assert_eq!(kept, Unlinked { deleted: 0, kept: 1 });
    assert_eq!(rig.files("Sommer").len(), 1);
    // Linking another album to the same EO1 album and syncing it leaves the kept file.
    let other = rig.with(|c| c.create_album("Sommer").unwrap());
    link_album(&rig.state, rig.identity(), Source::Album(other), "Sommer").unwrap();
    rig.sync();
    assert_eq!(rig.files("Sommer").len(), 1, "the kept file belongs to no link");
    assert_eq!(list_links(&rig.state, rig.identity()).unwrap().len(), 1);
}

// ── Catalog identity ──────────────────────────────────────────────────────────

/// A catalog with the same ids opened in place of the one read: a claim bound to the old one
/// fails closed, and a run claimed before the swap records nothing into the new one.
#[test]
fn a_catalog_switch_fails_the_claim_and_the_runs_record_writes_closed() {
    let rig = Rig::new("eo1-switch");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    let b = rig.photo("b.jpg", &jpeg(900, 1600, 1, false));
    rig.linked_album("Jul", &[a, b]);
    let old = rig.identity();
    let job = claim_sync(&rig.state, Some(old), None).unwrap();

    // The replacement: the same photo ids and link id, another catalog.
    let other_root = rig.dir.join("other");
    std::fs::create_dir_all(&other_root).unwrap();
    let other = Catalog::open(&rig.dir.join("other.chairphoto"), &other_root).unwrap();
    for name in ["a.jpg", "b.jpg"] {
        let p = other_root.join(name);
        std::fs::write(&p, jpeg(900, 1600, 1, false)).unwrap();
        other.upsert_photo(&p, None, 0, 1).unwrap();
    }
    let swap = Mutex::new(Some(other));
    let state = rig.state.clone();
    let swap_on_first: PartHook = Arc::new(move |_| {
        if let Some(c) = swap.lock().unwrap().take() {
            *state.catalog.lock().unwrap() = Some(c);
        }
        Ok(())
    });
    let outcome = job.run_with(&show_off_frame(), &swap_on_first, &|_| panic!("no server")).unwrap();
    assert!(outcome.stopped.as_deref().is_some_and(|s| s.contains(CATALOG_CHANGED)), "{outcome:?}");
    assert_eq!(rig.with(|c| store::record_count(c.conn()).unwrap()), 0, "nothing recorded in the new catalog");
    assert_eq!(
        claim_sync(&rig.state, Some(old), None).err().as_deref(),
        Some(CATALOG_CHANGED),
        "a claim bound to the old catalog fails closed"
    );
    assert_eq!(set_crop(&rig.state, old, a, 0, 0, crop::default_crop(1.0, None)).unwrap_err(), CATALOG_CHANGED);
}

/// An Unlink bound to the old catalog fails closed without tripping the new catalog's sync
/// on its way.
#[test]
fn an_unlink_bound_to_the_old_catalog_leaves_the_new_catalogs_sync_running() {
    let rig = Rig::new("eo1-unlink-switch");
    let a = rig.photo("a.jpg", &jpeg(900, 1600, 1, false));
    let (_, link) = rig.linked_album("Jul", &[a]);
    let old = rig.identity();
    let other = Catalog::open(&rig.dir.join("other.chairphoto"), &rig.root).unwrap();
    super::super::detach_catalog_and_trip_jobs(&rig.state).unwrap();
    super::super::publish_catalog_and_reset_jobs(&rig.state, other).unwrap();
    join_share(&rig);
    let a2 = rig.photo("a2.jpg", &jpeg(900, 1600, 1, false));
    let (_, link2) = rig.linked_album("Jul", &[a2]);
    assert_eq!(link2, link, "the link ids collide");
    let running = claim_sync(&rig.state, Some(rig.identity()), None).unwrap();
    assert_eq!(unlink(&rig.state, old, link, true).unwrap_err(), CATALOG_CHANGED);
    assert!(!running.abort_handle().load(Ordering::Relaxed), "the new catalog's sync was tripped");
}

// ── The user's rotation ───────────────────────────────────────────────────────

/// The colour at the middle of the left, right, top and bottom eighths of a written file.
fn sides(bytes: &[u8]) -> [[u8; 3]; 4] {
    let img = image::load_from_memory(bytes).unwrap().to_rgb8();
    let (w, h) = img.dimensions();
    [img.get_pixel(w / 8, h / 2).0, img.get_pixel(w * 7 / 8, h / 2).0, img.get_pixel(w / 2, h / 8).0, img.get_pixel(w / 2, h * 7 / 8).0]
}

fn is_red(p: [u8; 3]) -> bool {
    p[0] > 150 && p[2] < 100
}

fn is_blue(p: [u8; 3]) -> bool {
    p[2] > 150 && p[0] < 100
}

/// Review M3 (probe P6): a photo stored landscape that the user turned to portrait
/// (`photos.user_rotation`, clockwise, as the loupe draws it) is a portrait: written without
/// waiting for a crop, the right way round — even after a sync remembered it as landscape.
#[test]
fn a_photo_the_user_turned_upright_is_written_upright() {
    // (rotation, the stored top (red) lands on the right?) — clockwise: 90 puts it right.
    for (degrees, red_right) in [(90, true), (270, false)] {
        let rig = Rig::new("eo1-user-rotation");
        let a = rig.photo("turned.jpg", &jpeg(1600, 900, 1, false));
        rig.linked_album("Jul", &[a]);
        assert_eq!(counts(&rig.sync()).need_crop, 1, "{degrees}°: landscape before the turn");
        rig.with(|c| c.set_photo_rotation(a, degrees).unwrap());
        let out = rig.sync();
        let c = counts(&out);
        assert_eq!((c.written, c.need_crop), (1, 0), "{degrees}°: {out:?}");
        let files = rig.files("Jul");
        let bytes = files.values().next().unwrap();
        let seen = inspect(bytes);
        assert!((seen.width as f64 * 16.0 / 9.0 - seen.height as f64).abs() <= 1.0, "{degrees}°: 9:16 {seen:?}");
        assert_eq!(seen.orientation, Some(1), "{degrees}°");
        let [left, right, ..] = sides(bytes);
        let (red, blue) = if red_right { (right, left) } else { (left, right) };
        assert!(is_red(red) && is_blue(blue), "{degrees}°: left {left:?}, right {right:?}");
    }
}

/// The Set EO1 crop modal shows a turned photo the way the sync renders it: upright.
#[test]
fn the_crop_preview_of_a_turned_photo_is_upright() {
    let rig = Rig::new("eo1-user-rotation-preview");
    let a = rig.photo("turned.jpg", &jpeg(1600, 900, 1, false));
    rig.with(|c| c.set_photo_rotation(a, 90).unwrap());
    let preview = crop_preview(&rig.state, rig.identity(), a, &show_off_frame()).unwrap();
    assert!((preview.aspect - 900.0 / 1600.0).abs() < 1e-6, "{}", preview.aspect);
    let img = preview.image.to_rgb8();
    let (w, h) = img.dimensions();
    let (left, right) = (img.get_pixel(w / 8, h / 2).0, img.get_pixel(w * 7 / 8, h / 2).0);
    assert!(is_red(right) && is_blue(left), "left {left:?}, right {right:?}");
}

/// A rotation change alone rewrites the photo's file once, under the same name; a resync
/// after it writes nothing.
#[test]
fn a_rotation_change_rewrites_the_file_once_under_its_name() {
    let rig = Rig::new("eo1-user-rotation-rewrite");
    let a = rig.photo("tall.jpg", &jpeg(900, 1600, 1, false));
    rig.linked_album("Jul", &[a]);
    assert_eq!(counts(&rig.sync()).written, 1);
    let before = rig.files("Jul");
    let [.., top, bottom] = sides(before.values().next().unwrap());
    assert!(is_red(top) && is_blue(bottom), "unturned: red on top, got {top:?} / {bottom:?}");

    rig.with(|c| c.set_photo_rotation(a, 180).unwrap());
    let turned = rig.sync();
    let c = counts(&turned);
    assert_eq!((c.written, c.removed), (1, 0), "{turned:?}");
    let after = rig.files("Jul");
    assert_eq!(after.keys().collect::<Vec<_>>(), before.keys().collect::<Vec<_>>(), "the same name");
    let [.., top, bottom] = sides(after.values().next().unwrap());
    assert!(is_blue(top) && is_red(bottom), "turned 180°: red at the bottom, got {top:?} / {bottom:?}");

    let again = rig.sync();
    let c = counts(&again);
    assert_eq!((c.written, c.unchanged), (0, 1), "{again:?}");
    assert_eq!(rig.files("Jul"), after, "nothing rewritten");
}

/// Review L2: before 6bb3a472 an edited version of a JPEG with an EXIF Orientation rendered
/// in its stored frame, sideways, and that size was remembered (`eo1__frames`, under the
/// edit's hash). The render format names the frame too, so a size remembered by an older
/// render is not trusted: the photo is rendered again, found portrait, and written upright.
#[test]
fn a_frame_size_remembered_by_an_older_render_is_not_trusted() {
    let edit = r#"{"tone":{"ev":0.0}}"#;
    // The keys an older render filed the stored frame's size under: what eo1-render-1 wrote
    // (the edit's hash alone), and today's shape under eo1-render-1, which only the format
    // in the key tells from the current one.
    let older = [("eo1-render-1 as written", sha_hex(&[edit])), ("eo1-render-1, today's shape", edit_hash("eo1-render-1", edit, 0))];
    assert_ne!(RENDER_FORMAT, "eo1-render-1");
    for (label, key) in older {
        let rig = Rig::new("eo1-render-format");
        let a = rig.photo("sideways.jpg", &jpeg(1600, 900, 6, false));
        rig.with(|c| {
            c.create_version_with(a, "Edit", edit, crate::catalog::NewVersion::Change).unwrap();
            store::set_frame(c.conn(), a, chosen_version(c, a).unwrap().version_key, &key, (1600, 900)).unwrap();
        });
        rig.linked_album("Jul", &[a]);
        let out = rig.sync();
        let c = counts(&out);
        assert_eq!((c.written, c.need_crop), (1, 0), "{label}: {out:?}");
        let files = rig.files("Jul");
        let [left, right, ..] = sides(files.values().next().unwrap());
        assert!(is_red(right) && is_blue(left), "{label}: upright, red on the right, got {left:?} / {right:?}");
    }
}

/// A 1600×900 JPEG whose stored left fifth is red and the rest blue.
fn red_fifth_jpeg() -> Vec<u8> {
    let img = image::RgbImage::from_fn(1600, 900, |x, _| if x < 320 { image::Rgb([220, 20, 20]) } else { image::Rgb([20, 20, 220]) });
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img).write_to(&mut out, image::ImageFormat::Jpeg).unwrap();
    out.into_inner()
}

/// The colour at the centre of a written file.
fn centre(bytes: &[u8]) -> [u8; 3] {
    let img = image::load_from_memory(bytes).unwrap().to_rgb8();
    img.get_pixel(img.width() / 2, img.height() / 2).0
}

/// Review M1 (probe R1): a crop confirmed on the red fifth keeps showing the red after the
/// user turns the photo 180° (the rectangle turns with the frame). At 90° or 270° the
/// turned rectangle is landscape, which a 9:16 crop cannot show: the photo needs a crop
/// again, and the file already on the share stays as it is — never silently another part
/// of the picture. A crop confirmed on the turned frame is sent.
#[test]
fn a_confirmed_crop_turns_with_the_photo_or_asks_again() {
    for degrees in [90, 180, 270] {
        let rig = Rig::new("eo1-crop-turn");
        let a = rig.photo("fifth.jpg", &red_fifth_jpeg());
        let aspect = 1600.0 / 900.0;
        let on_red = crop::fit(CropRect { x: 0.0, y: 0.0, w: 0.3, h: 1.0 }, aspect);
        set_crop(&rig.state, rig.identity(), a, 0, 0, on_red).unwrap();
        rig.linked_album("Jul", &[a]);
        assert_eq!(counts(&rig.sync()).written, 1);
        let before = rig.files("Jul");
        assert!(is_red(centre(before.values().next().unwrap())), "{degrees}°: the confirmed crop shows red");

        rig.with(|c| c.set_photo_rotation(a, degrees).unwrap());
        let out = rig.sync();
        let c = counts(&out);
        let after = rig.files("Jul");
        assert_eq!(after.keys().collect::<Vec<_>>(), before.keys().collect::<Vec<_>>(), "{degrees}°: the same name");
        let bytes = after.values().next().unwrap();
        assert!(is_red(centre(bytes)), "{degrees}°: still the red the user chose, got {:?}", centre(bytes));
        if degrees == 180 {
            assert_eq!((c.written, c.need_crop), (1, 0), "{degrees}°: {out:?}");
            assert_ne!(after, before, "{degrees}°: rewritten, turned");
        } else {
            assert_eq!((c.written, c.need_crop), (0, 1), "{degrees}°: {out:?}");
            assert_eq!(after, before, "{degrees}°: the old file stays");
            let listed = crop_candidates(&rig.state, rig.identity(), &[]).unwrap();
            assert!(listed.iter().any(|l| l.photo_id == a && l.needs_look && !l.confirmed), "{degrees}°: listed: {listed:?}");
            let preview = crop_preview(&rig.state, rig.identity(), a, &show_off_frame()).unwrap();
            assert!(!preview.confirmed, "{degrees}°: the modal opens unconfirmed");
            // Confirmed again on the turned frame, where the red fifth now runs along one
            // edge: a small crop in that edge's corner, off both axes' centres. Stored with the
            // turned frame's rotation, it is sent as drawn (red); filed under any other
            // rotation, the sync would carry it to another corner (blue).
            let red_edge_dy = if degrees == 90 { -1.0 } else { 1.0 }; // 90: top; 270: bottom
            let small = crop::zoom(preview.rect, preview.aspect, 4.0);
            let corner = crop::pan(small, preview.aspect, 1.0, red_edge_dy);
            assert!(corner.x + corner.w > 0.999 && corner.h < 0.4, "{degrees}°: a small right-hand corner crop: {corner:?}");
            set_crop(&rig.state, rig.identity(), a, 0, preview.rotation, corner).unwrap();
            let stored = rig.with(|c| store::crop(c.conn(), a, 0).unwrap()).unwrap();
            assert_eq!(stored.rotation, degrees, "{degrees}°: stored with the frame it was drawn on");
            let again = rig.sync();
            assert_eq!((counts(&again).written, counts(&again).need_crop), (1, 0), "{degrees}°: {again:?}");
            let sent = rig.files("Jul");
            assert!(is_red(centre(sent.values().next().unwrap())), "{degrees}°: the corner as drawn, got {:?}", centre(sent.values().next().unwrap()));
            assert_eq!(counts(&rig.sync()).unchanged, 1, "{degrees}°: then unchanged");
        }
    }
}

/// Re-review Low 1: a crop is drawn on the preview's frame, so it is bound to the rotation
/// the preview was rendered at. Turned while the modal is open (the pop-out loupe's rotate
/// chips are outside the main window's dialog), Confirm fails closed and stores nothing,
/// rather than file the old frame's rectangle under the new rotation; a preview of the
/// turned photo confirms.
#[test]
fn a_crop_drawn_before_a_turn_is_refused() {
    let rig = Rig::new("eo1-crop-turned-while-open");
    let a = rig.photo("fifth.jpg", &red_fifth_jpeg());
    let preview = crop_preview(&rig.state, rig.identity(), a, &show_off_frame()).unwrap();
    assert_eq!(preview.rotation, 0);
    let on_red = crop::fit(CropRect { x: 0.0, y: 0.0, w: 0.3, h: 1.0 }, preview.aspect);
    rig.with(|c| c.set_photo_rotation(a, 90).unwrap());
    assert_eq!(set_crop(&rig.state, rig.identity(), a, 0, preview.rotation, on_red).unwrap_err(), CROP_TURNED);
    assert_eq!(rig.with(|c| store::crop(c.conn(), a, 0).unwrap()), None, "nothing stored");

    let turned = crop_preview(&rig.state, rig.identity(), a, &show_off_frame()).unwrap();
    assert_eq!(turned.rotation, 90);
    set_crop(&rig.state, rig.identity(), a, 0, turned.rotation, turned.rect).unwrap();
    let stored = rig.with(|c| store::crop(c.conn(), a, 0).unwrap()).unwrap();
    assert_eq!((stored.rect, stored.rotation), (turned.rect, 90));
}

// ── Faces ─────────────────────────────────────────────────────────────────────

/// The default crop centres on tagged faces when the Faces module is on, and is centred when
/// it is off (spec decision 2).
#[cfg(feature = "faces")]
#[test]
fn the_default_crop_centres_on_tagged_faces_only_with_the_faces_module_on() {
    let rig = Rig::new("eo1-faces");
    let id = rig.photo("group.jpg", &jpeg(1000, 1500, 1, false));
    let plan = |rig: &Rig| rig.with(|c| plan_photo(c, id, "Jul", &read_settings(c).unwrap(), faces_enabled(c)).unwrap().crop);
    rig.with(|c| {
        crate::plugins::faces::store::ensure_schema(c.conn()).unwrap();
        let tag = c.create_tag("Kari").unwrap();
        c.conn()
            .execute(
                "INSERT INTO faces__faces (photo_id, bbox, landmarks, detect_confidence, person_tag_id, state, created_at)
                 VALUES (?1, '[0.7,0.2,0.1,0.1]', '[]', 0.9, ?2, 'confirmed', 0)",
                [id, tag],
            )
            .unwrap();
    });
    assert_eq!(plan(&rig), CropPlan::Default { faces: None }, "Faces disabled: centred");
    rig.with(|c| c.set_setting("modules.enabled", "faces").unwrap());
    match plan(&rig) {
        CropPlan::Default { faces: Some((x, y)) } => assert!((x - 0.75).abs() < 1e-9 && (y - 0.25).abs() < 1e-9),
        other => panic!("{other:?}"),
    }
    // Turned a quarter clockwise by the user, the frame turns and the faces with it: the
    // stored box's centre (0.75, 0.25) lands at (1 − 0.25, 0.75).
    rig.with(|c| c.set_photo_rotation(id, 90).unwrap());
    match plan(&rig) {
        CropPlan::Default { faces: Some((x, y)) } => assert!((x - 0.75).abs() < 1e-9 && (y - 0.75).abs() < 1e-9, "({x}, {y})"),
        other => panic!("{other:?}"),
    }
}

/// A confirmed crop the user's turn made the wrong shape reopens the modal on the default
/// the sync would use for an unconfirmed photo: centred on the tagged faces (turned with the
/// frame), not plainly centred.
#[cfg(feature = "faces")]
#[test]
fn a_turned_crop_that_no_longer_holds_reopens_on_the_faces() {
    let rig = Rig::new("eo1-faces-turned-crop");
    // 4:3, so the turned frame (3:4) is wider than 9:16 and the default's place shows.
    let id = rig.photo("group.jpg", &jpeg(1200, 900, 1, false));
    rig.with(|c| {
        crate::plugins::faces::store::ensure_schema(c.conn()).unwrap();
        let tag = c.create_tag("Kari").unwrap();
        c.conn()
            .execute(
                "INSERT INTO faces__faces (photo_id, bbox, landmarks, detect_confidence, person_tag_id, state, created_at)
                 VALUES (?1, '[0.7,0.2,0.1,0.1]', '[]', 0.9, ?2, 'confirmed', 0)",
                [id, tag],
            )
            .unwrap();
        c.set_setting("modules.enabled", "faces").unwrap();
    });
    set_crop(&rig.state, rig.identity(), id, 0, 0, crop::default_crop(1200.0 / 900.0, None)).unwrap();
    rig.with(|c| c.set_photo_rotation(id, 90).unwrap());
    let preview = crop_preview(&rig.state, rig.identity(), id, &show_off_frame()).unwrap();
    assert!((preview.aspect - 0.75).abs() < 1e-9, "{}", preview.aspect);
    assert!(!preview.confirmed, "the turned crop does not hold");
    // The face's centre (0.75, 0.25) turned a quarter clockwise: (0.75, 0.75).
    let on_faces = crop::default_crop(0.75, Some((0.75, 0.75)));
    assert_ne!(on_faces, crop::default_crop(0.75, None), "the fixture tells the two apart");
    assert_eq!(preview.rect, on_faces);
}

//! The import dialog's card scan (#272): the light listing agrees with the full-read one it
//! replaced, and a scan stops when its flag is set.

use super::*;
use same_photo::test_files::{exiftool_available, stamped_jpeg};
use std::sync::atomic::AtomicUsize;

/// `list_card_photos` as it was before #272 — every tag of every file (`extract_batch`, AF
/// pass included), the stamps for the duplicate check read again — kept as the reference the
/// light listing must agree with.
fn full_read_listing(source: &Path, dest_base: &Path, catalog: Option<&Catalog>) -> Vec<CardPhoto> {
    let sources: Vec<PathBuf> = WalkDir::new(source)
        .into_iter()
        .filter_entry(|e| !is_hidden(e.path()))
        .filter_map(|e| e.ok())
        .map(|e| e.path().to_path_buf())
        .filter(|p| p.is_file() && is_supported_image(p))
        .collect();
    let meta = extract_batch(&sources);
    let planned = plan_card(&sources, &|src| meta.get(src).and_then(|m| m.promoted.capture_time.clone()), dest_base);
    let duplicates =
        already_imported(&sources, planned.iter().map(|p| &p.candidates), &HashMap::new(), &AtomicBool::new(false))
            .unwrap_or_default();
    let mut names = catalog.map(free_name::CatalogNames::new);
    let mut out: Vec<CardPhoto> = sources
        .iter()
        .zip(planned)
        .enumerate()
        .map(|(i, (src, CardPlan { dir, capture, size, .. }))| {
            let duplicate = duplicates.get(i).is_some_and(|found| !found.is_empty());
            let offloaded = !duplicate
                && names.as_mut().zip(src.file_name()).is_some_and(|(names, file)| {
                    let stamp = meta.get(src).map(|m| {
                        same_photo::stamp_from_metadata(
                            m.entries.iter().map(|e| (e.key.as_str(), e.group_name.as_str(), e.value.as_str())),
                        )
                    });
                    let arriving = free_name::Arriving::Capture(stamp.unwrap_or_default());
                    names.kept_elsewhere(&dir.join(file), &arriving).is_some()
                });
            CardPhoto {
                path: src.to_string_lossy().into_owned(),
                name: src.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default(),
                size: size as i64,
                capture_time: capture,
                is_duplicate: duplicate || offloaded,
                offloaded,
            }
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn json(list: &[CardPhoto]) -> String {
    serde_json::to_string_pretty(list).unwrap()
}

fn rig(tag: &str) -> (Catalog, crate::test_support::TestTmpDir, PathBuf, PathBuf) {
    let dir = crate::test_support::TestTmpDir::new(&format!("cardscan-272-{tag}"));
    let root = dir.join("photos");
    std::fs::create_dir_all(&root).unwrap();
    let catalog = Catalog::open(&dir.join("test.chairphoto"), &root).unwrap();
    let card = dir.join("card");
    (catalog, dir, root, card)
}

// --- the light listing agrees with the full read (#272) ---------------------------------

/// A card holding every kind of file the listing decides on — a new photo, one already in the
/// library, one that differs from the library's only in the sub-second, one that differs only
/// in the serial, an offloaded one, the same photo met twice on the card, a photo with no
/// capture time and bytes exiftool cannot read — is listed identically (dates, duplicate and
/// offloaded flags, sizes, paths) by the light listing and the full-read one.
#[test]
fn the_light_listing_equals_the_full_read_listing() {
    if !exiftool_available("the_light_listing_equals_the_full_read_listing") {
        return;
    }
    let (catalog, dir, root, card) = rig("equal");
    // What the library holds before the card is listed.
    let earlier = dir.join("earlier");
    stamped_jpeg(&earlier.join("SAME.jpg"), "2026:06:28 12:00:00", "123", "4711");
    stamped_jpeg(&earlier.join("SUBSEC.jpg"), "2026:06:28 12:00:00", "123", "4711");
    stamped_jpeg(&earlier.join("SERIAL.jpg"), "2026:06:28 12:00:00", "123", "4711");
    stamped_jpeg(&earlier.join("GONE.jpg"), "2026:06:29 08:30:00", "7", "4711");
    ingest_from_card(&catalog, &earlier, &root, None).unwrap();
    // GONE.jpg is offloaded: its local location rows and its file are gone.
    let gone = root.join("2026/06/29/GONE.jpg");
    let id: i64 = catalog.conn().query_row("SELECT id FROM photos WHERE path LIKE '%GONE.jpg'", [], |r| r.get(0)).unwrap();
    let nas = catalog.add_volume("NAS", &dir.join("nas-unmounted"), crate::catalog::VolumeKind::Backup).unwrap();
    catalog.add_location(id, nas, "2026/06/29/GONE.jpg", crate::catalog::LocationRole::Backup).unwrap();
    catalog
        .conn()
        .execute("UPDATE photo_locations SET verified_hash = 'abc' WHERE photo_id = ?1 AND volume_id = ?2", [id, nas])
        .unwrap();
    catalog
        .conn()
        .execute(
            "DELETE FROM photo_locations WHERE photo_id = ?1 AND volume_id IN (SELECT id FROM volumes WHERE kind = 'local')",
            [id],
        )
        .unwrap();
    std::fs::remove_file(&gone).unwrap();
    std::fs::remove_file(crate::xmp::sidecar_path(&gone)).unwrap();

    stamped_jpeg(&card.join("DCIM/NEW.jpg"), "2026:07:01 09:00:00", "5", "4711");
    stamped_jpeg(&card.join("DCIM/SAME.jpg"), "2026:06:28 12:00:00", "123", "4711");
    stamped_jpeg(&card.join("DCIM/SUBSEC.jpg"), "2026:06:28 12:00:00", "456", "4711");
    stamped_jpeg(&card.join("DCIM/SERIAL.jpg"), "2026:06:28 12:00:00", "123", "4712");
    stamped_jpeg(&card.join("DCIM/GONE.jpg"), "2026:06:29 08:30:00", "7", "4711");
    stamped_jpeg(&card.join("A/TWICE.jpg"), "2026:07:02 10:00:00", "9", "4711");
    stamped_jpeg(&card.join("B/TWICE.jpg"), "2026:07:02 10:00:00", "9", "4711");
    std::fs::write(card.join("DCIM/JUNK.jpg"), b"\xff\xd8not an image").unwrap();
    std::fs::write(card.join("DCIM/NOTIME.jpg"), b"\xff\xd8no capture time").unwrap();

    let old = full_read_listing(&card, &root, Some(&catalog));
    let new = list_card_photos(&card, &root, Some(&catalog)).unwrap();
    assert_eq!(json(&new), json(&old));

    // The scenario decides something: the flags are not all the same.
    let flag = |name: &str, dir: &str| {
        let p = new.iter().find(|p| p.name == name && p.path.contains(dir)).unwrap();
        (p.is_duplicate, p.offloaded)
    };
    assert_eq!(flag("NEW.jpg", "DCIM"), (false, false));
    assert_eq!(flag("SAME.jpg", "DCIM"), (true, false), "already in the library");
    assert_eq!(flag("SUBSEC.jpg", "DCIM"), (false, false), "another sub-second");
    assert_eq!(flag("SERIAL.jpg", "DCIM"), (false, false), "another body");
    assert_eq!(flag("GONE.jpg", "DCIM"), (true, true), "offloaded");
    let twice: Vec<bool> = new.iter().filter(|p| p.name == "TWICE.jpg").map(|p| p.is_duplicate).collect();
    assert_eq!(twice.iter().filter(|d| **d).count(), 1, "the photo met twice: one is copied, one skipped: {twice:?}");
    let new_photo = new.iter().find(|p| p.name == "NEW.jpg").unwrap();
    assert_eq!(new_photo.capture_time.as_deref(), Some("2026-07-01T09:00:00"));
}

/// The same, with no catalog (the listing's other call) and a card of only new photos.
#[test]
fn the_light_listing_equals_the_full_read_listing_without_a_catalog() {
    if !exiftool_available("the_light_listing_equals_the_full_read_listing_without_a_catalog") {
        return;
    }
    let (_catalog, _dir, root, card) = rig("equal-nocat");
    for i in 0..7 {
        stamped_jpeg(&card.join(format!("IMG_{i}.jpg")), &format!("2026:07:0{} 09:00:00", i + 1), "1", "4711");
    }
    assert_eq!(json(&list_card_photos(&card, &root, None).unwrap()), json(&full_read_listing(&card, &root, None)));
}

/// The scan names its phases and counts: finding (the count grows), then metadata (every
/// chunk lands), then checking.
#[test]
fn a_listing_reports_finding_then_metadata_then_checking() {
    if !exiftool_available("a_listing_reports_finding_then_metadata_then_checking") {
        return;
    }
    let (_catalog, _dir, root, card) = rig("phases");
    for i in 0..3 {
        stamped_jpeg(&card.join(format!("IMG_{i}.jpg")), "2026:07:01 09:00:00", &i.to_string(), "4711");
    }
    let seen = std::sync::Mutex::new(Vec::new());
    list_card_photos_abortable(&card, &root, None, &AtomicBool::new(false), &|phase, done, total| {
        seen.lock().unwrap().push((phase, done, total));
    })
    .unwrap();
    let seen = seen.into_inner().unwrap();
    assert_eq!(seen.first(), Some(&(CardScanPhase::Finding, 0, 0)));
    assert!(seen.contains(&(CardScanPhase::Finding, 3, 0)), "{seen:?}");
    assert!(seen.contains(&(CardScanPhase::Metadata, 3, 3)), "{seen:?}");
    assert_eq!(seen.last(), Some(&(CardScanPhase::Checking, 0, 0)));
    let order: Vec<_> = seen.iter().map(|(p, _, _)| *p).collect();
    assert!(order.windows(2).all(|w| (w[0] as u8) <= (w[1] as u8)), "phases never go back: {seen:?}");
}

// --- cancel (#272) ------------------------------------------------------------------------

/// A flag set before the scan starts: nothing is read, no chunk is started.
#[test]
fn a_tripped_scan_starts_no_chunk() {
    let (_catalog, _dir, root, card) = rig("tripped");
    std::fs::create_dir_all(&card).unwrap();
    std::fs::write(card.join("IMG.jpg"), b"\xff\xd8x").unwrap();
    let phases = AtomicUsize::new(0);
    let err = list_card_photos_abortable(&card, &root, None, &AtomicBool::new(true), &|_, _, _| {
        phases.fetch_add(1, Ordering::SeqCst);
    })
    .unwrap_err();
    assert_eq!(err, CARD_SCAN_CANCELLED);
    assert_eq!(phases.load(Ordering::SeqCst), 0, "not even the first phase was announced");
}

/// **Forced interleaving.** The flag is set as the first chunk lands (100 files, two chunks
/// at one reader): the scan stops with the cancel error and starts no second chunk.
#[test]
fn a_scan_cancelled_after_a_chunk_starts_no_further_chunk() {
    if !exiftool_available("a_scan_cancelled_after_a_chunk_starts_no_further_chunk") {
        return;
    }
    let (_catalog, _dir, _root, card) = rig("midway");
    std::fs::create_dir_all(&card).unwrap();
    let total = crate::metadata::light::LIGHT_BATCH * 3;
    for i in 0..total {
        std::fs::write(card.join(format!("IMG_{i:04}.jpg")), b"\xff\xd8x").unwrap();
    }
    let paths: Vec<PathBuf> = (0..total).map(|i| card.join(format!("IMG_{i:04}.jpg"))).collect();
    let abort = AtomicBool::new(false);
    let landed = AtomicUsize::new(0);
    let read = crate::metadata::light::read_card_files(&paths, 1, &abort, &|_, _| {
        landed.fetch_add(1, Ordering::SeqCst);
        abort.store(true, Ordering::SeqCst);
    });
    assert!(read.is_none(), "a stopped read delivers nothing");
    assert_eq!(landed.load(Ordering::SeqCst), 1, "one chunk landed, no second was started");
}

/// The running exiftool is killed, not waited for: a stand-in that sleeps for a minute is
/// gone within a second of the flag.
#[test]
fn a_running_child_is_killed_when_the_flag_is_set() {
    let abort = AtomicBool::new(false);
    let started = std::time::Instant::now();
    let outcome = std::thread::scope(|s| {
        let run = s.spawn(|| {
            let mut cmd = std::process::Command::new("sleep");
            cmd.arg("60");
            matches!(crate::metadata::light::run_killable(&mut cmd, &abort), crate::metadata::light::Ran::Aborted)
        });
        std::thread::sleep(std::time::Duration::from_millis(150));
        abort.store(true, Ordering::SeqCst);
        run.join().unwrap()
    });
    assert!(outcome, "reported as aborted");
    assert!(started.elapsed() < std::time::Duration::from_secs(5), "{:?}", started.elapsed());
}

// --- the duplicate check reuses the stamps (#272) -----------------------------------------

/// A card file whose stamp is known is not read again: files that do not exist, with known
/// stamps, are decided by those stamps; without them they have no capture time to compare.
#[test]
fn the_duplicate_check_uses_the_known_stamps_without_reading() {
    let stamp = same_photo::CaptureStamp {
        time: Some("2026:06:28 12:00:00".into()),
        subsec: Some("123".into()),
        ..Default::default()
    };
    let (arriving, same, other) = (PathBuf::from("/nowhere/a.jpg"), PathBuf::from("/nowhere/b.jpg"), PathBuf::from("/nowhere/c.jpg"));
    let arrivals = [same_photo::Arrival { file: arriving.clone(), candidates: vec![same.clone(), other.clone()] }];
    let mut known = HashMap::new();
    known.insert(arriving, stamp.clone());
    known.insert(same.clone(), stamp.clone());
    known.insert(other, same_photo::CaptureStamp { subsec: Some("456".into()), ..stamp });
    let found = same_photo::find_already_imported_known(&arrivals, &known, &AtomicBool::new(false)).unwrap();
    assert_eq!(found, vec![vec![same]], "decided by the known stamps");
}

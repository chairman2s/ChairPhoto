//! Engine 3's finished pictures, kept in memory for a while after they were loaded: a photo that
//! was just left, looked at in the Library, or picked and made ahead opens without reading,
//! sharpening and turning it again.
//!
//! What is kept is keyed as the cache on disk is, by the file as it is now and the settings, so
//! it is that file's picture whichever catalog or claim asks. It has no token: nobody reaches it
//! but through `engine3::load`, which hands out a copy that shares the pixels. So a picture that
//! is also resident takes its memory once.
//!
//! Bounded by what the computer can spare ([`limit`]), least recently used first out. While
//! anything is kept, a thread looks every few seconds: it drops what nobody used for [`KEEP`],
//! and the oldest when other programs need the memory. A catalog switch drops everything.
//!
//! Lock order: the shelf's lock is a leaf.

use super::cache::CacheKey;
use crate::develop_source::RawSettings;
use crate::plugins::edit::WorkingImage;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long a picture stays after its last use.
const KEEP: Duration = Duration::from_secs(15 * 60);
const LOOK_AGAIN: Duration = Duration::from_secs(5);
/// Ten photos of 67 megapixels.
const MOST: u64 = 8 << 30;
/// Where the system does not say what is free: one such photo.
const UNKNOWN: u64 = 1 << 30;

struct Kept {
    file: CacheKey,
    settings: RawSettings,
    on_card: bool,
    image: WorkingImage,
    used: Instant,
}

/// Least recently used first.
struct Shelf {
    kept: Vec<Kept>,
    /// Whether the thread that looks after it runs.
    watched: bool,
}

static SHELF: Mutex<Shelf> = Mutex::new(Shelf { kept: Vec::new(), watched: false });

fn shelf() -> MutexGuard<'static, Shelf> {
    SHELF.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shelf {
    fn bytes(&self) -> u64 {
        self.kept.iter().map(|k| k.image.bytes() as u64).sum()
    }

    /// Take out the least recently used until `more` bytes fit under `limit`. Who drops them
    /// gives the memory back, which takes a while: not under the lock.
    fn make_room(&mut self, more: u64, limit: u64) -> Vec<Kept> {
        let mut total = self.bytes() + more;
        let mut out = 0;
        while out < self.kept.len() && total > limit {
            total -= self.kept[out].image.bytes() as u64;
            out += 1;
        }
        self.kept.drain(..out).collect()
    }
}

/// How much may be kept: a quarter of what is free, counting `held`, what is kept already, as free.
fn limit(free: Option<u64>, held: u64) -> u64 {
    free.map_or(UNKNOWN, |free| ((free + held) / 4).min(MOST))
}

fn limit_now(held: u64) -> u64 {
    limit(super::burst::available(), held)
}

/// The kept picture of `file` with exactly these settings.
pub(super) fn find(file: &CacheKey, settings: &RawSettings, on_card: bool) -> Option<WorkingImage> {
    let mut s = shelf();
    let at = s.kept.iter().position(|k| k.on_card == on_card && &k.file == file && &k.settings == settings)?;
    let mut k = s.kept.remove(at);
    k.used = Instant::now();
    let image = k.image.clone();
    s.kept.push(k);
    Some(image)
}

/// Keep `image`, as it came from the cache or the engine: what its caller adds (the camera's
/// look) is not part of it.
pub(super) fn keep(file: &CacheKey, settings: &RawSettings, on_card: bool, image: &WorkingImage) {
    #[cfg(test)]
    if !tests::may_keep(file) {
        return;
    }
    let bytes = image.bytes() as u64;
    let mut s = shelf();
    let limit = limit_now(s.bytes());
    if bytes > limit {
        return;
    }
    let same = s.kept.iter().position(|k| k.on_card == on_card && &k.file == file && &k.settings == settings).map(|at| s.kept.remove(at));
    let out = s.make_room(bytes, limit);
    s.kept.push(Kept { file: file.clone(), settings: settings.clone(), on_card, image: image.clone(), used: Instant::now() });
    let watch = !std::mem::replace(&mut s.watched, true);
    drop(s);
    drop((same, out));
    if watch && std::thread::Builder::new().name("develop-kept".into()).spawn(look_after).is_err() {
        // Nobody would ever let go of it.
        let mut s = shelf();
        s.watched = false;
        let all = std::mem::take(&mut s.kept);
        drop(s);
        drop(all);
    }
}

/// Whether `bytes` more fit without anything else having to go.
pub(super) fn has_room(bytes: u64) -> bool {
    let held = shelf().bytes();
    held.saturating_add(bytes) <= limit_now(held)
}

fn look_after() {
    loop {
        std::thread::sleep(LOOK_AGAIN);
        let mut s = shelf();
        let limit = limit_now(s.bytes());
        let mut out = s.make_room(0, limit);
        out.extend(s.kept.extract_if(.., |k| k.used.elapsed() > KEEP));
        // Under the lock `keep` takes: the next picture starts another thread.
        let done = s.kept.is_empty();
        s.watched = !done;
        drop(s);
        drop(out);
        if done {
            return;
        }
    }
}

/// Drop everything.
pub(crate) fn clear() {
    let all = std::mem::take(&mut shelf().kept);
    drop(all);
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::develop_source::Sharpen;
    use crate::test_support::TestTmpDir;
    use std::path::{Path, PathBuf};

    /// Tests load pictures side by side and expect them from the disk. Only files under a
    /// directory named here are kept.
    static KEPT_IN: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub(in crate::develop) fn allow(dir: &Path) {
        KEPT_IN.lock().unwrap().push(dir.to_path_buf());
    }

    pub(super) fn may_keep(file: &CacheKey) -> bool {
        KEPT_IN.lock().unwrap().iter().any(|dir| file.is_under(dir))
    }

    /// A picture of `mb` megabytes, a little more with its clip map.
    fn picture(mb: u32, value: f32) -> WorkingImage {
        let mut image = crate::develop::test_image(1, 1).clone_for_test();
        image.area = std::sync::Arc::new(::image::Rgb32FImage::from_pixel(512, mb * 512 / 3, ::image::Rgb([value; 3])));
        image
    }

    fn key(dir: &Path, name: &str) -> CacheKey {
        std::fs::write(dir.join(name), name).unwrap();
        CacheKey::for_file(&dir.join(name)).unwrap()
    }

    #[test]
    fn a_quarter_of_what_is_free_is_kept_and_no_more_than_ten_large_photos() {
        assert_eq!(limit(Some(16 << 30), 0), 4 << 30);
        assert_eq!(limit(Some(12 << 30), 4 << 30), 4 << 30, "what is kept does not count against itself");
        assert_eq!(limit(Some(200 << 30), 0), MOST);
        assert_eq!(limit(Some(0), 0), 0);
        assert_eq!(limit(None, 0), UNKNOWN);
    }

    #[test]
    fn the_least_recently_used_goes_first() {
        let dir = TestTmpDir::new("kept-lru");
        let mut s = Shelf { kept: Vec::new(), watched: true };
        let settings = super::super::engine3::new_settings();
        let files = ["a", "b", "c"].map(|name| key(&dir, name));
        for file in files.clone() {
            s.kept.push(Kept { file, settings: settings.clone(), on_card: false, image: picture(3, 0.5), used: Instant::now() });
        }
        let one = s.kept[0].image.bytes() as u64;
        assert!(s.make_room(0, one * 3).is_empty(), "all fit");
        let out = s.make_room(one, one * 3);
        assert!(out.len() == 1 && out[0].file == files[0]);
        assert_eq!(s.make_room(one, 0).len(), 2, "no room at all");
        assert!(s.make_room(one, 0).is_empty(), "and nothing left");
    }

    /// Only the same file with the same settings, made by the same hands, is it.
    #[test]
    fn a_kept_picture_is_found_for_what_it_is_and_nothing_else() {
        let dir = TestTmpDir::new("kept-find");
        allow(&dir);
        let (file, other) = (key(&dir, "a"), key(&dir, "b"));
        let settings = super::super::engine3::new_settings();
        let image = picture(3, 0.25);
        keep(&file, &settings, false, &image);
        let found = find(&file, &settings, false).expect("kept");
        assert!(std::sync::Arc::ptr_eq(&found.area, &image.area), "the pixels are shared");
        assert!(find(&other, &settings, false).is_none(), "another file");
        assert!(find(&file, &settings, true).is_none(), "a graphics card's");
        let softer = RawSettings { sharpen: Some(Sharpen { amount: 10, ..Sharpen::AUTOMATIC }), ..settings.clone() };
        assert!(find(&file, &softer, false).is_none(), "another sharpening");
        std::fs::write(dir.join("a"), "changed on disk").unwrap();
        assert!(find(&CacheKey::for_file(&dir.join("a")).unwrap(), &settings, false).is_none(), "the file is another now");
    }
}

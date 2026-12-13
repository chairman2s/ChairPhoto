//! The share marker: the hidden file `.chairphoto-eo1` at the EO1 folder's root that says
//! "this is the share" (docs/eo1.md "The share marker").
//!
//! A sync writes only into a folder whose marker names the share its catalog confirmed. The
//! empty mount point an unmounted share leaves behind has no marker, nor has a new, empty
//! share until the user confirms it in Preferences: so neither is written to by mistake,
//! and neither is refused for good.
//!
//! The marker holds the share's own id (a UUID v4 minted when the marker is created) and the
//! identities (`settings.catalog_uuid`) of the catalogs that confirmed it, for whoever reads
//! the share; no decision reads that list. No photo data, no path. eo1bian-server shows
//! folders as albums and hides names starting with `.`, so it never shows the marker.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::Path;

/// The marker's file name, at the EO1 folder's root.
pub const MARKER: &str = ".chairphoto-eo1";

/// How to get past a marker that cannot be read: it is never replaced automatically, since
/// it may be another ChairPhoto's half-way through, or not ChairPhoto's at all.
pub const UNREADABLE_RECOVERY: &str = "If no other ChairPhoto is setting this folder up right now, delete the hidden \
     .chairphoto-eo1 file from the EO1 folder, then click Use this folder in Preferences → EO1 frame.";

/// The marker's format version.
const FORMAT: u32 = 1;

/// What the marker holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marker {
    /// The format version ([`FORMAT`]).
    pub chairphoto_eo1: u32,
    /// The share's id: a lowercase UUID v4, minted with the marker and never changed.
    pub share: String,
    /// The catalogs (`settings.catalog_uuid`) that confirmed this share, oldest first.
    #[serde(default)]
    pub catalogs: Vec<String>,
}

/// The marker as found in a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// No marker: an empty mount point, or a share no catalog has confirmed yet.
    Missing,
    /// A marker that cannot be read or is not one of ours.
    Unreadable(String),
    Marker(Marker),
}

/// Read the marker in `folder`. Blocking (reads the share).
pub fn read(folder: &Path) -> Found {
    let bytes = match std::fs::read(folder.join(MARKER)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Found::Missing,
        Err(e) => return Found::Unreadable(e.to_string()),
    };
    match serde_json::from_slice::<Marker>(&bytes) {
        Ok(m) if m.chairphoto_eo1 >= 1 && uuid::Uuid::parse_str(&m.share).is_ok() => Found::Marker(m),
        Ok(_) => Found::Unreadable("not a ChairPhoto EO1 marker".into()),
        Err(e) => Found::Unreadable(e.to_string()),
    }
}

/// Confirm `folder` as a share for catalog `catalog` (its `catalog_uuid`): adopt the marker
/// already there, adding the catalog to it, or create one. A created marker gets `reuse` as
/// its share id when given (the catalog re-confirming the folder whose marker was lost, so
/// its records there stay its own), else a new one. Returns the marker and whether it was
/// created. A marker that cannot be read is never replaced. Blocking (writes the share).
pub fn confirm(folder: &Path, catalog: &str, reuse: Option<&str>) -> Result<(Marker, bool), String> {
    confirm_with(folder, catalog, reuse, &|| Ok(()))
}

/// [`confirm`], calling `writing` while a new marker's bytes are being written (a test stops
/// there, or reads the folder there).
fn confirm_with(folder: &Path, catalog: &str, reuse: Option<&str>, writing: &dyn Fn() -> std::io::Result<()>) -> Result<(Marker, bool), String> {
    for _ in 0..2 {
        match read(folder) {
            Found::Marker(mut m) => {
                if !m.catalogs.iter().any(|c| c == catalog) {
                    m.catalogs.push(catalog.to_string());
                    replace(folder, &m).map_err(|e| format!("couldn't update the EO1 folder's marker: {e}"))?;
                }
                return Ok((m, false));
            }
            Found::Unreadable(e) => {
                return Err(format!(
                    "The EO1 folder's marker ({MARKER}) can't be read ({e}); nothing was changed. {UNREADABLE_RECOVERY}"
                ))
            }
            Found::Missing => {
                let share = reuse.map(str::to_string).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                let m = Marker { chairphoto_eo1: FORMAT, share, catalogs: vec![catalog.to_string()] };
                match create(folder, &m, writing) {
                    Ok(()) => return Ok((m, true)),
                    // Another catalog created it meanwhile: adopt that one.
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(format!("couldn't write the EO1 folder's marker: {e}")),
                }
            }
        }
    }
    Err(format!("The EO1 folder's marker ({MARKER}) changed while it was read; try again."))
}

/// Remove the marker `m` that a confirmation just created, when the catalog then refused to
/// store its share: only if the folder's marker is still that one. Best effort.
pub fn take_back(folder: &Path, m: &Marker) {
    if read(folder) == Found::Marker(m.clone()) {
        let _ = std::fs::remove_file(folder.join(MARKER));
    }
}

fn body(m: &Marker) -> Vec<u8> {
    let mut bytes = serde_json::to_vec_pretty(m).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

/// Create the marker, failing if one is there (two catalogs creating at once: one wins).
/// Written whole aside first, then put in place, so no one ever reads a half-written
/// marker, and a stop part-way leaves none (only a hidden `.part`, removed when it can be).
fn create(folder: &Path, m: &Marker, writing: &dyn Fn() -> std::io::Result<()>) -> std::io::Result<()> {
    let part = folder.join(format!("{MARKER}.{}.part", uuid::Uuid::new_v4().simple()));
    let made = (|| {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&part)?;
        writing()?;
        f.write_all(&body(m))?;
        f.sync_all()?;
        drop(f);
        publish(&part, &folder.join(MARKER))
    })();
    let _ = std::fs::remove_file(&part);
    made
}

/// Put the whole file `part` at `target` unless something is there already. A hard link
/// does both at once (it refuses an existing name). Where the share has no hard links (some
/// SMB mounts), a rename after checking that the name is free: a marker created by another
/// catalog in between is the one gap, and the adopt loop in [`confirm_with`] reads whichever
/// won.
fn publish(part: &Path, target: &Path) -> std::io::Result<()> {
    match std::fs::hard_link(part, target) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(e),
        Err(_) => {
            if target.symlink_metadata().is_ok() {
                return Err(std::io::ErrorKind::AlreadyExists.into());
            }
            std::fs::rename(part, target)
        }
    }
}

/// Replace the marker whole (written aside, then renamed over it).
fn replace(folder: &Path, m: &Marker) -> std::io::Result<()> {
    let part = folder.join(format!("{MARKER}.{}.part", uuid::Uuid::new_v4().simple()));
    let mut f = std::fs::File::create(&part)?;
    f.write_all(&body(m))?;
    f.sync_all()?;
    std::fs::rename(&part, folder.join(MARKER)).inspect_err(|_| {
        let _ = std::fs::remove_file(&part);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTmpDir;

    #[test]
    fn confirming_creates_a_marker_once_and_later_catalogs_join_it() {
        let dir = TestTmpDir::new("eo1-marker");
        assert_eq!(read(&dir), Found::Missing);
        let (first, created) = confirm(&dir, "cat-a", None).unwrap();
        assert!(created);
        assert!(uuid::Uuid::parse_str(&first.share).is_ok());
        let (again, created) = confirm(&dir, "cat-a", None).unwrap();
        assert_eq!((again.clone(), created), (first.clone(), false), "the same catalog again: unchanged");
        let (joined, created) = confirm(&dir, "cat-b", Some("ignored: a marker is there")).unwrap();
        assert!(!created);
        assert_eq!(joined.share, first.share, "the share keeps its id");
        assert_eq!(joined.catalogs, ["cat-a", "cat-b"]);
        assert_eq!(read(&dir), Found::Marker(joined));
        let leftovers: Vec<_> = std::fs::read_dir(&*dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(leftovers, [std::ffi::OsString::from(MARKER)]);
    }

    /// While a new marker is being written, the folder shows no marker (never a half-written
    /// one), and a confirmation that stops there leaves none: the next one succeeds.
    /// Review L-3.
    #[test]
    fn a_marker_appears_whole_or_not_at_all() {
        let dir = TestTmpDir::new("eo1-marker-atomic");
        let seen = std::sync::Mutex::new(None);
        let (m, created) = confirm_with(&dir, "cat-a", None, &|| {
            *seen.lock().unwrap() = Some(read(&dir));
            Ok(())
        })
        .unwrap();
        assert!(created);
        assert_eq!(seen.lock().unwrap().take(), Some(Found::Missing), "a half-written marker was visible");
        assert_eq!(read(&dir), Found::Marker(m));

        let stopped = TestTmpDir::new("eo1-marker-stopped");
        let r = confirm_with(&stopped, "cat-a", None, &|| Err(std::io::Error::other("the share went away")));
        assert!(r.is_err());
        assert_eq!(read(&stopped), Found::Missing, "a stop while writing left a marker behind");
        assert_eq!(std::fs::read_dir(&*stopped).unwrap().count(), 0, "a leftover .part");
        assert!(confirm(&stopped, "cat-a", None).unwrap().1);
    }

    #[test]
    fn an_unreadable_marker_is_never_replaced() {
        let dir = TestTmpDir::new("eo1-marker-bad");
        std::fs::write(dir.join(MARKER), b"not json").unwrap();
        assert!(matches!(read(&dir), Found::Unreadable(_)));
        let err = confirm(&dir, "cat-a", None).unwrap_err();
        assert!(err.contains("delete the hidden .chairphoto-eo1 file"), "{err}");
        assert_eq!(std::fs::read(dir.join(MARKER)).unwrap(), b"not json");
    }
}

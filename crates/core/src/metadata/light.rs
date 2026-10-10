//! The light metadata read of the import dialog's card scan (#272).
//!
//! The scan needs, per file, only what places it in the date tree and what tells two captures
//! apart: the capture time, its sub-second and the camera's serial (the
//! [`CaptureStamp`] of #246). [`super::extract_batch`] reads every tag, and the AF-point pass
//! reads every RAW a second time; on a card copy on a spinning USB drive that was minutes of
//! reading for three fields. This module reads those fields in one targeted exiftool pass per
//! chunk and nothing else. The import itself (`scanner::copy_from_card`) still reads full
//! metadata, which it indexes.
//!
//! The pass is cancellable: it checks the abort flag between chunks and kills the exiftool
//! process it is running ([`run_killable`]).

use super::{normalize_datetime, value_to_string};
use crate::scanner::same_photo::{self, CaptureStamp};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

/// Files per exiftool process of the light read. Smaller than [`super::BATCH_SIZE`]: the
/// reads are tiny, so the spawn is cheap, and a chunk is the unit of progress and of Cancel.
pub const LIGHT_BATCH: usize = 50;

/// The reader count a scan runs with when it knows nothing of the drive: as
/// [`super::extract_batch`], the cores, at most eight.
pub fn default_readers() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8)
}

/// What the card scan keeps of a file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CardRead {
    /// The capture time as [`super::extract_batch`] promotes it (`PhotoMetadata::promoted`):
    /// the date-tree folder and the listing's date.
    pub capture_time: Option<String>,
    /// The capture stamp of the same fields, by the rule the catalog's stored metadata is
    /// stamped with ([`same_photo::stamp_from_metadata`]).
    pub stamp: CaptureStamp,
}

/// How a killable exiftool run ended.
pub enum Ran {
    /// It ran to its end; this is its stdout (whatever its exit status).
    Done(Vec<u8>),
    /// It could not be started.
    Failed,
    /// The abort flag was set: the process was killed and reaped.
    Aborted,
}

/// Run `cmd` (stdin and stderr discarded) and collect its stdout, killing the process once
/// `abort` is set. The flag is polled every few milliseconds while it runs, so a Cancel
/// stops reading a spinning disk at once instead of after the chunk.
pub fn run_killable(cmd: &mut Command, abort: &AtomicBool) -> Ran {
    use std::io::Read;
    if abort.load(Ordering::Relaxed) {
        return Ran::Aborted;
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else { return Ran::Failed };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Ran::Failed;
    };
    std::thread::scope(|scope| {
        let reader = scope.spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            buf
        });
        loop {
            if abort.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Ran::Aborted;
            }
            if reader.is_finished() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let buf = reader.join().unwrap_or_default();
        let _ = child.wait();
        Ran::Done(buf)
    })
}

/// The tags the light read asks for — the union of what `parse_object` promotes into
/// `capture_time` and what [`same_photo::stamp_from_metadata`] reads. No `-fast2`: the serial
/// of a RAW lives in its MakerNotes (as in the duplicate check's own read).
const TAGS: &[&str] = &[
    "-DateTimeOriginal",
    "-CreateDate",
    "-DateTimeDigitized",
    "-SubSecTimeOriginal",
    "-SerialNumber",
    "-InternalSerialNumber",
];

fn parse(obj: &serde_json::Map<String, serde_json::Value>) -> Option<(PathBuf, CardRead)> {
    let path = PathBuf::from(obj.get("SourceFile")?.as_str()?);
    let mut fields: HashMap<&str, String> = HashMap::new();
    let mut entries: Vec<(&str, &str, String)> = Vec::new();
    for (key, value) in obj {
        if key == "SourceFile" {
            continue;
        }
        let Some(text) = value_to_string(value) else { continue };
        let (group, tag) = key.split_once(':').unwrap_or(("Other", key.as_str()));
        entries.push((tag, group, text.clone()));
        fields.insert(key.as_str(), text);
    }
    let capture_time = ["EXIF:DateTimeOriginal", "EXIF:CreateDate", "EXIF:DateTimeDigitized"]
        .iter()
        .find_map(|k| fields.get(k))
        .and_then(|v| normalize_datetime(v));
    let stamp = same_photo::stamp_from_metadata(entries.iter().map(|(k, g, v)| (*k, *g, v.as_str())));
    Some((path, CardRead { capture_time, stamp }))
}

/// Read the [`CardRead`] of each of `paths`: one exiftool per [`LIGHT_BATCH`] files, across
/// `workers` threads (the caller picks few for a spinning or USB disk). `progress(done,
/// total)` is called as each chunk lands, with the files read so far. A file exiftool cannot
/// read is absent. `None` once `abort` is set: no chunk is started after it, and the one
/// running is killed.
pub fn read_card_files(
    paths: &[PathBuf],
    workers: usize,
    abort: &AtomicBool,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Option<HashMap<PathBuf, CardRead>> {
    let chunks: Vec<&[PathBuf]> = paths.chunks(LIGHT_BATCH).collect();
    let total = paths.len();
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let out = Mutex::new(HashMap::new());
    let work = || loop {
        if abort.load(Ordering::Relaxed) {
            return;
        }
        let Some(chunk) = chunks.get(next.fetch_add(1, Ordering::Relaxed)) else { return };
        let mut cmd = Command::new("exiftool");
        cmd.args(["-j", "-G"]).args(TAGS).arg("--").args(*chunk);
        match run_killable(&mut cmd, abort) {
            Ran::Aborted => return,
            Ran::Failed => {}
            Ran::Done(stdout) => {
                if let Ok(serde_json::Value::Array(objects)) = serde_json::from_slice(&stdout) {
                    let mut out = out.lock().unwrap();
                    out.extend(objects.iter().filter_map(|v| v.as_object()).filter_map(parse));
                }
            }
        }
        let now = done.fetch_add(chunk.len(), Ordering::Relaxed) + chunk.len();
        progress(now, total);
    };
    let workers = workers.clamp(1, chunks.len().max(1));
    if workers == 1 {
        work();
    } else {
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(work);
            }
        });
    }
    if abort.load(Ordering::Relaxed) {
        return None;
    }
    Some(out.into_inner().unwrap())
}

//! A living-room review on this computer alone, for trying the phone and TV pages in a
//! browser and for the pages' end-to-end test (docs/living-room-review.md, "Trying it").
//!
//! ```bash
//! cargo run -p chairphoto-core --features test-hooks --example review_room -- <scratch dir> <photo>...
//! ```
//!
//! It makes a catalog in the scratch directory, copies the photos into it, starts a review
//! of them on 127.0.0.1 and prints the two addresses. Then it reads the owner's part from
//! standard input, one command a line: `begin`, `next`, `previous`, `show <n>`, `results`,
//! `photos`, `remove <guest>`, `faces <photo> <x> <y> <w> <h>` (before `start`), `start`,
//! `end`, `offer`. Loopback only: `Lan::loopback` exists in test builds alone.

use chairphoto_core::app::{self, review, AppState};
use chairphoto_core::catalog::Catalog;
use chairphoto_core::review::net::Lan;
use chairphoto_core::review::server::Ended;
use chairphoto_core::review::state::{Allowed, Remote, TvMode};
use std::io::BufRead;
use std::path::PathBuf;
use std::time::Duration;

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let scratch = PathBuf::from(args.next().ok_or("usage: review_room <scratch dir> <photo>...")?);
    let root = scratch.join("photos");
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let catalog = Catalog::open(&scratch.join("room.chairphoto"), &root).map_err(|e| e.to_string())?;
    let mut ids = Vec::new();
    for photo in args {
        let from = PathBuf::from(&photo);
        let to = root.join(from.file_name().ok_or("a photo needs a file name")?);
        std::fs::copy(&from, &to).map_err(|e| format!("{photo}: {e}"))?;
        ids.push(catalog.upsert_photo(&to, None, 0, 1).map_err(|e| e.to_string())?.id);
    }
    #[cfg(feature = "faces")]
    chairphoto_core::plugins::faces::store::ensure_schema(catalog.conn()).map_err(|e| e.to_string())?;
    catalog.set_setting("modules.enabled", "faces").map_err(|e| e.to_string())?;
    let state = AppState::default();
    *state.catalog.lock().map_err(|e| e.to_string())? = Some(catalog);
    let identity = app::catalog_identity(&state)?;
    let with = |f: &dyn Fn(&Catalog) -> Result<(), String>| f(state.catalog.lock().unwrap().as_ref().unwrap());

    let mut running: Option<review::Running> = None;
    let mut session = 0;
    println!("READY {}", ids.len());
    for line in std::io::stdin().lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        let words: Vec<&str> = line.split_whitespace().collect();
        let number = |at: usize| words.get(at).and_then(|w| w.parse::<f64>().ok());
        let room = running.as_ref().map(|r| &r.room);
        match (words.first().copied().unwrap_or(""), room) {
            ("tag", _) => {
                let (Some(photo), Some(tag)) = (number(1), words.get(2)) else { continue };
                with(&|c| {
                    let id = c.create_tag(tag).or_else(|_| c.find_tag_id_by_path(tag).map(|t| t.unwrap_or(0))).map_err(|e| e.to_string())?;
                    c.assign_tag(ids[photo as usize], id).map_err(|e| e.to_string())
                })?;
            }
            ("stars", _) => {
                let (Some(photo), Some(stars)) = (number(1), number(2)) else { continue };
                with(&|c| c.set_culling(ids[photo as usize], Some(stars as i64), None, None).map(|_| ()).map_err(|e| e.to_string()))?;
            }
            #[cfg(feature = "faces")]
            ("faces", _) => {
                let (Some(photo), Some(x), Some(y), Some(w), Some(h)) = (number(1), number(2), number(3), number(4), number(5)) else { continue };
                with(&|c| {
                    let bbox = format!("[{x},{y},{w},{h}]");
                    chairphoto_core::plugins::faces::store::insert_face(c.conn(), ids[photo as usize], &bbox, "[]", 0.9, None, "example", 1).map(|_| ()).map_err(|e| e.to_string())
                })?;
            }
            ("start", None) => {
                let start = review::Start {
                    photo_ids: ids.clone(),
                    title: words[1..].join(" "),
                    allowed: Allowed::ALL,
                    tv_mode: TvMode::Owner,
                    open_for: Duration::from_secs(2 * 3600),
                    file_names: false,
                    lan: Lan::loopback(),
                };
                let started = review::start(&state, identity, start, review::current_look())?;
                session = started.session;
                println!("GUEST {}", started.room.guest_address());
                println!("TV {}", started.room.tv_address());
                running = Some(started);
            }
            ("begin", Some(room)) => room.remote(Remote::Begin),
            ("next", Some(room)) => room.remote(Remote::Next),
            ("previous", Some(room)) => room.remote(Remote::Previous),
            ("results", Some(room)) => room.remote(Remote::Results),
            ("photos", Some(room)) => room.remote(Remote::Photos),
            ("show", Some(room)) => room.remote(Remote::Show(number(1).unwrap_or(0.0) as usize)),
            ("remove", Some(room)) => println!("REMOVED {:?}", room.remove(number(1).unwrap_or(0.0) as u32)),
            ("copies", Some(room)) => println!("COPIES {} {}", room.look().settled(), room.look().len()),
            ("end", Some(room)) => {
                room.close(Ended::Owner);
                while !(room.is_gone() && room.is_recorded()) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                running = None;
                println!("ENDED");
            }
            ("offer", None) => {
                let offered = review::offer(&state, identity, session)?;
                println!("OFFER {:?}", offered.proposals);
            }
            ("quit", _) => break,
            _ => println!("? {line}"),
        }
    }
    Ok(())
}

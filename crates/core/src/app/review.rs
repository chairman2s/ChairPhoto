//! Living-room review: what the module's start form, room and list of suggestions run
//! (docs/living-room-review.md). The pieces are in [`crate::review`]; this ties them to the
//! open catalog.
//!
//! - [`networks`]: the home networks a review can open on.
//! - [`start`]: one review of chosen photos. It reads what guests may know of each photo,
//!   opens the session's record, claims the review job and opens the server; the copies are
//!   made after it returns, in the photos' order.
//! - [`Running`]: the open review. Dropping it ends the review.
//! - [`past`], [`offer`], [`settle`], [`discard`]: afterwards, what guests suggested, and the
//!   owner accepting or dropping each suggestion.
//!
//! **Privacy** (AGENTS.md "Privacy and originals"). Starting a review is the opt-in, each
//! time: nothing listens before [`start`] or after the review ends. Guests are told a
//! photo's place in the review, the size of its copy, the tags on it that are neither
//! private nor automatic nor a person's, the boxes and confirmed names of its faces when
//! naming is allowed, and its file name (never the folder) when the owner allowed that.
//! Never an id, a UUID, a path, a position, a date, the owner's rating, or anything from the
//! file's metadata: a copy is encoded from pixels alone ([`crate::review::copies`]).
//!
//! **Nothing a guest enters reaches the catalog's own data here.** It is recorded in the
//! `review__*` tables with who entered it. Only [`settle`] writes tags, face names, ratings
//! and albums, each through the catalog's own path for it (`assign_tag`,
//! `app::faces::assign`, `set_culling`, `add_photos_to_album`), and only for what the
//! session's record really holds: a decision for something nobody suggested is refused.
//!
//! **Jobs and locks.** A review belongs to the catalog it was started in. [`start`] claims
//! `JobRegistry::review` under the catalog lock (catalog → the review abort); a newer review
//! or a catalog switch trips it, and the server then answers nothing more. Every write goes
//! through `with_catalog_as`: after a switch a guest's entry is refused and the review ends
//! rather than land in another catalog. Everything here is **blocking**: call it on a worker.

use super::{with_catalog_as, AppState, CatalogIdentity};
use crate::catalog::{Catalog, CatalogError};
use crate::export::ResolvedItem;
use crate::review::net::{self, Lan};
use crate::review::rules::{same_label, MAX_PHOTOS};
use crate::review::server::{self, Ended, Recorder, Room, Setup};
use crate::review::state::{self, Allowed, Change, Decision, FaceIn, PhotoIn, Proposals, RecordPhoto, Review, TvMode};
use crate::review::store::{self, FaceAt, Kind};
use image::DynamicImage;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
mod tests;

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// The home networks a review can open on; empty when the computer is on none.
pub fn networks() -> Vec<Lan> {
    net::home_networks()
}

/// Renders a photo's version, upright and with its edits.
pub type CopyRenderer = Arc<dyn Fn(&ResolvedItem) -> Result<DynamicImage, String> + Send + Sync>;

/// The production [`CopyRenderer`]: the photo's current look, as every export renders it.
pub fn current_look() -> CopyRenderer {
    Arc::new(crate::export::render_export_image)
}

/// What the owner chose in the start form.
#[derive(Debug, Clone, PartialEq)]
pub struct Start {
    /// In the order they are shown; at most [`MAX_PHOTOS`] are taken.
    pub photo_ids: Vec<i64>,
    pub title: String,
    pub allowed: Allowed,
    pub tv_mode: TvMode,
    /// It closes by itself after this.
    pub open_for: Duration,
    /// Guests may read each photo's file name.
    pub file_names: bool,
    pub lan: Lan,
}

/// An open review. Dropping it ends the review.
pub struct Running {
    pub room: Room,
    /// Its row in `review__sessions`.
    pub session: i64,
    pub job: u64,
    /// The catalog it belongs to.
    pub catalog: CatalogIdentity,
    /// Whether guests can name people: off when it was not asked for, or the Faces module
    /// is not there.
    pub people: bool,
}

struct Planned {
    input: PhotoIn,
    faces: Vec<FaceAt>,
    /// `None`: no copy can be made (a video, or the original is offline).
    item: Option<ResolvedItem>,
}

struct CatalogRecord {
    state: AppState,
    catalog: CatalogIdentity,
    session: i64,
}

impl Recorder for CatalogRecord {
    fn record(&self, change: &Change) -> Result<(), String> {
        with_catalog_as(&self.state, self.catalog, |c| Ok(store::record(c.conn(), self.session, change)?))
    }

    fn ended(&self, why: &Ended) {
        // After a catalog switch there is no catalog to write it to: the session's row then
        // says so the next time a review is started there (`store::open_session`).
        let _ = with_catalog_as(&self.state, self.catalog, |c| Ok(store::end_session(c.conn(), self.session, &why.words(), now())?));
    }
}

/// Start a review of `start.photo_ids`. Blocking; the copies are made on a worker after it
/// returns ([`Review::settled`] counts them).
pub fn start(state: &AppState, expected: CatalogIdentity, start: Start, render: CopyRenderer) -> Result<Running, String> {
    let mut ids: Vec<i64> = Vec::new();
    for id in &start.photo_ids {
        if !ids.contains(id) && ids.len() < MAX_PHOTOS {
            ids.push(*id);
        }
    }
    if ids.is_empty() {
        return Err("Select the photos to review first.".into());
    }
    let title = start.title.trim().to_string();
    let (planned, allowed, session, (stop, job)) = with_catalog_as(state, expected, |c| {
        store::ensure_schema(c.conn())?;
        let allowed = Allowed { people: start.allowed.people && faces_enabled(c), ..start.allowed };
        let mut planned = Vec::with_capacity(ids.len());
        for &id in &ids {
            planned.push(plan(c, id, allowed.people, start.file_names)?);
        }
        let rows: Vec<(String, Vec<FaceAt>)> = planned.iter().map(|p| (p.input.uuid.clone(), p.faces.clone())).collect();
        let session = store::open_session(c.conn(), &title, allowed, &rows, now())?;
        // Last, so that a failure above ends no review that is running.
        let claimed = state.jobs.review.install_fresh_numbered().map_err(CatalogError::Validation)?;
        Ok((planned, allowed, session, claimed))
    })?;
    let recorder = Arc::new(CatalogRecord { state: state.clone(), catalog: expected, session });
    let review = Review::new(&title, allowed, start.tv_mode, planned.iter().map(|p| p.input.clone()).collect());
    let setup = Setup { lan: start.lan, review, open_for: start.open_for, recorder: recorder.clone(), stop };
    let room = match server::open(setup) {
        Ok(room) => room,
        Err(e) => {
            let why = format!("The review could not open on {}: {e}", start.lan.address);
            let _ = with_catalog_as(state, expected, |c| Ok(store::end_session(c.conn(), session, &why, now())?));
            return Err(why);
        }
    };
    let sink = room.copy_sink();
    super::spawn_blocking(move || {
        for photo in planned {
            if sink.is_closed() {
                return;
            }
            let copy = photo.item.and_then(|item| render(&item).ok()).and_then(|picture| crate::review::copies::encode(&picture).ok());
            sink.put(copy);
        }
    });
    Ok(Running { room, session, job, catalog: expected, people: allowed.people })
}

/// Whether the Faces module is there and enabled in this catalog.
fn faces_enabled(catalog: &Catalog) -> bool {
    cfg!(feature = "faces") && catalog.get_setting("modules.enabled").ok().flatten().is_some_and(|v| v.split(',').any(|id| id.trim() == "faces"))
}

fn file_name(path: &str) -> String {
    Path::new(path).file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

/// What guests may know of a photo, and what its copy is made from.
fn plan(c: &Catalog, photo_id: i64, people: bool, file_names: bool) -> crate::catalog::Result<Planned> {
    let photo = c.get_photo(photo_id)?;
    let item = if crate::scanner::is_video(Path::new(&photo.path)) {
        None
    } else {
        // The photo's Library face: the version the grid and the loupe show.
        let version = c.cover_of(photo_id)?.map(|(id, _, _)| id);
        crate::export::resolve_originals(c, &[photo_id], &[], version).items.into_iter().next()
    };
    let faces = if people { faces_of(c, photo_id, item.as_ref()) } else { Vec::new() };
    let input = PhotoIn {
        uuid: photo.uuid.clone(),
        label: file_names.then(|| file_name(&photo.path)).filter(|n| !n.is_empty()),
        tags: guest_tags(c, photo_id)?,
        faces: faces.iter().map(|(_, told)| told.clone()).collect(),
        owner_stars: photo.rating.clamp(0, 5) as u8,
    };
    Ok(Planned { input, faces: faces.into_iter().map(|(at, _)| at).collect(), item })
}

/// The tags on a photo that guests may see: not a private one (or one under a private
/// one), not an automatic one, and not a person: who is in a photo is told through its
/// faces, and only when naming is allowed.
fn guest_tags(c: &Catalog, photo_id: i64) -> crate::catalog::Result<Vec<String>> {
    let private = c.private_subtree_tag_ids()?;
    let people = people_root(c);
    let mut out: Vec<String> = Vec::new();
    for tag in c.get_photo_tags(photo_id)? {
        let person = people.as_deref().is_some_and(|root| tag.full_path == root || tag.full_path.starts_with(&format!("{root}/")));
        if tag.private || private.contains(&tag.id) || tag.auto_rule.is_some() || person {
            continue;
        }
        if let Some(label) = crate::review::rules::clean_label(&tag.name) {
            if !out.iter().any(|t| same_label(t, &label)) {
                out.push(label);
            }
        }
    }
    Ok(out)
}

#[cfg(feature = "faces")]
fn people_root(c: &Catalog) -> Option<String> {
    super::faces::people_tags(c).ok().map(|p| p.root).filter(|r| !r.is_empty())
}

#[cfg(not(feature = "faces"))]
fn people_root(_: &Catalog) -> Option<String> {
    None
}

/// A photo's faces: each as the catalog has it (for the record) and as guests are told it,
/// on the copy. A face the version's crop cut away, or one on a version that straightens or
/// corrects perspective (where a box cannot be followed), is left out; so is an ignored one.
#[cfg(feature = "faces")]
fn faces_of(c: &Catalog, photo_id: i64, item: Option<&ResolvedItem>) -> Vec<(FaceAt, FaceIn)> {
    use crate::chairframe::crop::{through_version_crop, turned_rect, CropRect};
    let Some(item) = item else { return Vec::new() };
    let mut out = Vec::new();
    for face in super::faces::faces_for_photo(c, photo_id).unwrap_or_default() {
        if face.state == "ignored" || out.len() >= 40 {
            continue;
        }
        let (x, y, w, h) = (f64::from(face.bbox.x), f64::from(face.bbox.y), f64::from(face.bbox.w), f64::from(face.bbox.h));
        if ![x, y, w, h].iter().all(|v| v.is_finite()) || w <= 0.0 || h <= 0.0 {
            continue;
        }
        let edit = item.edit_json.as_deref();
        let (Some(a), Some(b)) = (through_version_crop((x, y), edit), through_version_crop((x + w, y + h), edit)) else { continue };
        let on_copy = turned_rect(CropRect { x: a.0, y: a.1, w: b.0 - a.0, h: b.1 - a.1 }, item.rotation);
        let rect = [on_copy.x, on_copy.y, on_copy.w, on_copy.h].map(|v| v.clamp(0.0, 1.0) as f32);
        let name = (face.state == "confirmed").then_some(face.person_name).flatten().and_then(|n| crate::review::rules::clean_label(&n));
        out.push((FaceAt { face: face.id, rect: [x, y, w, h] }, FaceIn { face: face.id, rect, name }));
    }
    out
}

#[cfg(not(feature = "faces"))]
fn faces_of(_: &Catalog, _: i64, _: Option<&ResolvedItem>) -> Vec<(FaceAt, FaceIn)> {
    Vec::new()
}

// ── Afterwards ────────────────────────────────────────────────────────────────

/// A review in the catalog's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Past {
    pub id: i64,
    pub title: String,
    /// Seconds since the epoch.
    pub started_at: i64,
    /// `None`: it is running, or the app never saw it end.
    pub ended_at: Option<i64>,
    pub ended_why: Option<String>,
    pub guests: usize,
    pub photos: usize,
    /// Suggestions the owner has not decided: tags, names and ratings.
    pub undecided: usize,
}

/// Every review on record in this catalog, the newest first.
pub fn past(state: &AppState, expected: CatalogIdentity) -> Result<Vec<Past>, String> {
    with_catalog_as(state, expected, |c| {
        store::ensure_schema(c.conn())?;
        let mut out = Vec::new();
        for row in store::sessions(c.conn())? {
            let offered = offer_in(c, row.id)?.proposals;
            out.push(Past {
                id: row.id,
                title: row.title,
                started_at: row.started_at,
                ended_at: row.ended_at,
                ended_why: row.ended_why,
                guests: row.guests,
                photos: row.photos,
                undecided: offered.tags.len() + offered.names.len() + offered.ratings.iter().filter(|r| r.open()).count(),
            });
        }
        Ok(out)
    })
}

/// A photo of a past review, as the catalog has it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferPhoto {
    /// `None`: it is no longer in the catalog; nothing is offered for it.
    pub photo_id: Option<i64>,
    /// Its file name, for the owner.
    pub name: String,
}

/// What a review offers the owner: the suggestions not yet decided.
#[derive(Debug, Clone, PartialEq)]
pub struct Offer {
    pub session: i64,
    pub title: String,
    /// The guests who were not removed: number and name.
    pub guests: Vec<(u32, String)>,
    /// One per place in the review.
    pub photos: Vec<OfferPhoto>,
    pub proposals: Proposals,
}

/// What review `session` offers, with the identity of the catalog it was read from.
pub fn offer(state: &AppState, expected: CatalogIdentity, session: i64) -> Result<Offer, String> {
    with_catalog_as(state, expected, |c| {
        store::ensure_schema(c.conn())?;
        offer_in(c, session)
    })
}

fn offer_in(c: &Catalog, session: i64) -> crate::catalog::Result<Offer> {
    let conn = c.conn();
    let row = store::session(conn, session)?.ok_or_else(|| CatalogError::NotFound(format!("review {session}")))?;
    let mut photos = Vec::new();
    let mut as_now = Vec::new();
    for (place, uuid) in store::photos(conn, session)?.iter().enumerate() {
        match c.get_photo_by_uuid(uuid) {
            Ok(photo) => {
                let tags = c.get_photo_tags(photo.id)?.into_iter().map(|t| t.name).collect();
                let faces = faces_now(c, photo.id, &store::faces(conn, session, place)?);
                as_now.push(RecordPhoto { tags, faces, owner_stars: photo.rating.clamp(0, 5) as u8 });
                photos.push(OfferPhoto { photo_id: Some(photo.id), name: file_name(&photo.path) });
            }
            Err(_) => {
                as_now.push(RecordPhoto::default());
                photos.push(OfferPhoto { photo_id: None, name: String::new() });
            }
        }
    }
    let record = store::entered(conn, session, as_now)?;
    let mut proposals = state::proposals(&record);
    let there = |place: usize| photos.get(place).is_some_and(|p| p.photo_id.is_some());
    let open = |kind, place: usize, key: &str| store::decided(conn, session, kind, place, key).map(|d| d.is_none());
    let mut keep = Vec::new();
    for t in std::mem::take(&mut proposals.tags) {
        if there(t.photo) && open(Kind::Tag, t.photo, &store::tag_key(&t.text))? {
            keep.push(t);
        }
    }
    proposals.tags = keep;
    let mut keep = Vec::new();
    for n in std::mem::take(&mut proposals.names) {
        if there(n.photo) && open(Kind::Name, n.photo, &store::name_key(n.face, &n.name))? {
            keep.push(n);
        }
    }
    proposals.names = keep;
    let mut keep = Vec::new();
    for r in std::mem::take(&mut proposals.ratings) {
        if there(r.photo) && open(Kind::Rating, r.photo, "")? {
            keep.push(r);
        }
    }
    proposals.ratings = keep;
    proposals.picks.retain(|p| there(p.photo));
    Ok(Offer { session, title: row.title, guests: store::guests(conn, session)?, photos, proposals })
}

/// The faces a photo had at the review that it still has, with who each is now. A face is
/// the same when it has the id and the box it had then: SQLite gives an id to another row
/// once its own is deleted, and a name must never reach a face nobody looked at.
#[cfg(feature = "faces")]
fn faces_now(c: &Catalog, photo_id: i64, then: &[FaceAt]) -> Vec<(i64, Option<String>)> {
    let now = super::faces::faces_for_photo(c, photo_id).unwrap_or_default();
    let mut out = Vec::new();
    for was in then {
        let Some(face) = now.iter().find(|f| f.id == was.face) else { continue };
        let is = [face.bbox.x, face.bbox.y, face.bbox.w, face.bbox.h].map(f64::from);
        if is.iter().zip(&was.rect).all(|(a, b)| (a - b).abs() < 1e-4) {
            out.push((face.id, (face.state == "confirmed").then(|| face.person_name.clone()).flatten()));
        }
    }
    out
}

#[cfg(not(feature = "faces"))]
fn faces_now(_: &Catalog, _: i64, _: &[FaceAt]) -> Vec<(i64, Option<String>)> {
    Vec::new()
}

/// What [`settle`] did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Settled {
    /// Tags, names, ratings and albums that are in the catalog now.
    pub accepted: usize,
    pub dropped: usize,
    /// What was not done and why, one line each. Those stay offered.
    pub problems: Vec<String>,
}

/// Carry out the owner's decisions on review `session`, under one catalog lock. Each
/// accepted suggestion goes through the catalog's own path for it; one that fails, or that
/// the review does not offer, is reported and changes nothing.
pub fn settle(state: &AppState, expected: CatalogIdentity, session: i64, decisions: &[Decision]) -> Result<Settled, String> {
    with_catalog_as(state, expected, |c| {
        store::ensure_schema(c.conn())?;
        let mut out = Settled::default();
        for decision in decisions {
            // Read afresh for each: an accepted name changes what the next one may be.
            let offered = offer_in(c, session)?;
            match apply(c, &offered, decision) {
                Ok(true) => out.accepted += 1,
                Ok(false) => out.dropped += 1,
                Err(why) => out.problems.push(why),
            }
        }
        Ok(out)
    })
}

/// `Ok(true)`: accepted and in the catalog. `Ok(false)`: dropped. `Err`: why not.
fn apply(c: &Catalog, offered: &Offer, decision: &Decision) -> Result<bool, String> {
    let conn = c.conn();
    let session = offered.session;
    let words = |e: CatalogError| e.to_string();
    let sql = |e: rusqlite::Error| e.to_string();
    let photo_id = |place: usize| offered.photos.get(place).and_then(|p| p.photo_id).ok_or_else(|| "That photo is no longer in the catalog.".to_string());
    let name_of = |place: usize| offered.photos.get(place).map(|p| p.name.clone()).unwrap_or_default();
    match decision {
        Decision::Tag { photo, text, accept } => {
            let offer = offered.proposals.tags.iter().find(|t| t.photo == *photo && same_label(&t.text, text));
            let offer = offer.ok_or_else(|| format!("Nobody suggested the tag \u{201C}{text}\u{201D} for {}.", name_of(*photo)))?;
            if *accept {
                let tag = tag_for(c, &offer.text).map_err(words)?;
                c.assign_tag(photo_id(*photo)?, tag).map_err(|e| format!("\u{201C}{}\u{201D} on {}: {e}", offer.text, name_of(*photo)))?;
            }
            store::decide(conn, session, Kind::Tag, *photo, &store::tag_key(&offer.text), *accept, now()).map_err(sql)?;
            Ok(*accept)
        }
        Decision::Name { photo, face, name, accept } => {
            let offer = offered.proposals.names.iter().find(|n| n.photo == *photo && n.face == *face && same_label(&n.name, name));
            let offer = offer.ok_or_else(|| format!("Nobody suggested the name \u{201C}{name}\u{201D} for that face on {}.", name_of(*photo)))?;
            if *accept {
                photo_id(*photo)?;
                name_face(c, *face, &offer.name).map_err(|e| format!("{} on {}: {e}", offer.name, name_of(*photo)))?;
                // The face is that person now: its other names are not offered any more.
                for other in offered.proposals.names.iter().filter(|n| n.photo == *photo && n.face == *face && !same_label(&n.name, name)) {
                    store::decide(conn, session, Kind::Name, *photo, &store::name_key(*face, &other.name), false, now()).map_err(sql)?;
                }
            }
            store::decide(conn, session, Kind::Name, *photo, &store::name_key(*face, &offer.name), *accept, now()).map_err(sql)?;
            Ok(*accept)
        }
        Decision::Rating { photo, stars } => {
            let offer = offered.proposals.ratings.iter().find(|r| r.photo == *photo).ok_or_else(|| format!("Nobody rated {}.", name_of(*photo)))?;
            if let Some(stars) = stars {
                if !offer.offers(*stars) {
                    return Err(format!("{}: {stars} stars is neither the average nor what one guest gave.", name_of(*photo)));
                }
                // The owner's own rating is never replaced: read now, under this lock.
                let id = photo_id(*photo)?;
                if c.get_photo(id).map_err(words)?.rating != 0 {
                    return Err(format!("{} has your own rating; it stays.", name_of(*photo)));
                }
                c.set_culling(id, Some(i64::from(*stars)), None, None).map_err(words)?;
            }
            store::decide(conn, session, Kind::Rating, *photo, "", stars.is_some(), now()).map_err(sql)?;
            Ok(stars.is_some())
        }
        Decision::Album { name, at_least } => {
            let name = crate::review::rules::clean_label(name).ok_or("The album needs a name.")?;
            let ids: Vec<i64> = offered.proposals.picked_by_at_least(*at_least).into_iter().filter_map(|place| photo_id(place).ok()).collect();
            if ids.is_empty() {
                return Err("No photo was picked by that many guests.".into());
            }
            let album = c.create_album(&name).map_err(words)?;
            c.add_photos_to_album(album, &ids).map_err(words)?;
            store::decide(conn, session, Kind::Album, 0, &store::tag_key(&name), true, now()).map_err(sql)?;
            Ok(true)
        }
    }
}

/// The tag a suggested label becomes: the one of that name there already is (not an
/// automatic one; of several the highest in the tree, a private one last), or a new one at
/// the top of the tree.
fn tag_for(c: &Catalog, label: &str) -> crate::catalog::Result<i64> {
    let known = c.list_tags_with_counts()?;
    let fits = known.iter().map(|t| &t.tag).filter(|t| t.auto_rule.is_none() && same_label(&t.name, label));
    match fits.min_by_key(|t| (t.private, t.full_path.matches('/').count(), t.id)) {
        Some(tag) => Ok(tag.id),
        None => c.create_tag(label),
    }
}

/// Say a face is the person `name`: the person of that name there already is, or a new one
/// under the people root. Through `app::faces::assign`, which confirms the face, tags the
/// photo and writes its regions.
#[cfg(feature = "faces")]
fn name_face(c: &Catalog, face: i64, name: &str) -> crate::catalog::Result<()> {
    let people = super::faces::people_tags(c)?;
    match people.tags.iter().find(|t| t.full_path != people.root && same_label(&t.name, name)) {
        Some(person) => super::faces::assign(c, face, person.id),
        None => super::faces::assign_new_person(c, face, &super::faces::person_path(&people.root, name)).map(|_| ()),
    }
}

#[cfg(not(feature = "faces"))]
fn name_face(_: &Catalog, _: i64, _: &str) -> crate::catalog::Result<()> {
    Err(CatalogError::Validation("this build has no face tagging".into()))
}

/// Delete a past review's record: everything guests entered in it, and what was decided.
/// What was accepted from it stays in the catalog.
pub fn discard(state: &AppState, expected: CatalogIdentity, session: i64) -> Result<(), String> {
    with_catalog_as(state, expected, |c| {
        store::ensure_schema(c.conn())?;
        Ok(store::discard(c.conn(), session)?)
    })
}

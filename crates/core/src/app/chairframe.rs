//! Publishing photos to ChairFrame-Server, for the house's photo frames: what the module's
//! Publish form and preferences run (docs/plans/chairframe.md). The pieces are in
//! [`crate::chairframe`]; this ties them to the open catalog.
//!
//! - [`read_settings`] / [`save_settings`]: the catalog's `chairframe.*` settings.
//! - [`look`], [`create_album`], [`photos_in`]: what the server has, asked afresh each time.
//! - [`open`]: what the form starts from, for each photo: versions, title, what was sent.
//! - [`picture`]: a photo's version for the crop stage, with its crop for each shape.
//! - [`claim_send`] then [`SendJob::run`]: one cancellable job that renders every photo once,
//!   makes one JPEG per shape, sends it, and records it: each file in `chairframe__sent`, and
//!   the photo's version once in the catalog's `publications`, which the Library filters on.
//! - [`published`], [`remove`]: where a photo is, and taking it out of an album again.
//!
//! **Sending never overwrites what someone else changed.** A file ChairPhoto sent before is
//! replaced only while the server still has the bytes it sent ([`Standing::There`]), asked right
//! before each upload and each delete. (The API has neither a conditional `PUT` nor a conditional
//! `DELETE`, so a change within that moment is lost.) One that
//! was changed there is left alone and reported. One that was deleted there is sent as a new
//! file only when the user, who saw that it was deleted, ticked its shape again
//! ([`SendPhoto::again`]). Every upload is recorded before it starts, so a file whose arrival
//! was never confirmed is still known as ChairPhoto's own.
//!
//! **Privacy** (AGENTS.md "Privacy and originals"). Setting the server's address is the opt-in.
//! A photo leaves only in [`SendJob::run`], to that address. Never log the settings: they hold
//! the key.
//!
//! Everything here is **blocking** (catalog lock, network, renders): call it on a worker. The
//! network is never waited for with the catalog lock held.

use super::{AppState, CatalogIdentity, CoreEvent, EventSink, CATALOG_CHANGED};
use crate::catalog::{Catalog, PhotoVersion, Publication};
use crate::chairframe::client::{Client, Device, Error, Features, Photo};
use crate::chairframe::crop::{self, CropRect, DrawnCrop};
use crate::chairframe::render::{self, Meta, Place};
use crate::chairframe::shape::{Cut, Shape};
use crate::chairframe::store::{self, NewFile, Sent};
use crate::chairframe::naming;
use crate::export::ResolvedItem;
use image::{DynamicImage, GenericImageView};
use rusqlite::OptionalExtension as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, MutexGuard, TryLockError};

#[cfg(test)]
mod tests;

// ── Settings ──────────────────────────────────────────────────────────────────

const ADDRESS: &str = "chairframe.address";
const KEY: &str = "chairframe.key";
const LONG_EDGE: &str = "chairframe.long_edge";
const GPS: &str = "chairframe.include_gps";
const PLACE: &str = "chairframe.include_place";
const PEOPLE: &str = "chairframe.include_people";
const LAST_ALBUM: &str = "chairframe.last_album";
const LAST_SHAPES: &str = "chairframe.last_shapes";

/// The long edges offered; the first is the default.
pub const LONG_EDGES: [u32; 2] = [3840, 1920];

/// The module's preferences.
#[derive(Clone, PartialEq, Eq)]
pub struct Settings {
    pub address: String,
    /// The server's `NOTIFY_KEY`: a secret.
    pub key: String,
    pub long_edge: u32,
    pub gps: bool,
    pub place: bool,
    pub people: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { address: String::new(), key: String::new(), long_edge: LONG_EDGES[0], gps: true, place: false, people: false }
    }
}

/// Without the key.
impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Settings { address, key, long_edge, gps, place, people } = self;
        let key = if key.is_empty() { "none" } else { "set" };
        write!(f, "Settings {{ address: {address:?}, key: {key}, long_edge: {long_edge}, gps: {gps}, place: {place}, people: {people} }}")
    }
}

impl Settings {
    /// The address, the same however it was typed: what a sent file is recorded with.
    pub fn server(&self) -> String {
        let address = self.address.trim().trim_end_matches('/');
        // Only the scheme and the host are the same in either case.
        let host = address.find("://").map_or(0, |i| i + 3);
        let path = address[host..].find('/').map_or(address.len(), |i| host + i);
        format!("{}{}", address[..path].to_lowercase(), &address[path..])
    }
}

fn settings_of(c: &Catalog) -> crate::catalog::Result<Settings> {
    let text = |key| -> crate::catalog::Result<String> { Ok(c.get_setting(key)?.unwrap_or_default().trim().to_string()) };
    let on = |key, default: bool| -> crate::catalog::Result<bool> {
        Ok(match text(key)?.as_str() {
            "1" => true,
            "0" => false,
            _ => default,
        })
    };
    let normal = Settings::default();
    Ok(Settings {
        address: text(ADDRESS)?,
        key: text(KEY)?,
        long_edge: text(LONG_EDGE)?.parse().ok().filter(|e| LONG_EDGES.contains(e)).unwrap_or(normal.long_edge),
        gps: on(GPS, normal.gps)?,
        place: on(PLACE, normal.place)?,
        people: on(PEOPLE, normal.people)?,
    })
}

pub fn read_settings(state: &AppState, expected: CatalogIdentity) -> Result<Settings, String> {
    super::with_catalog_as(state, expected, settings_of)
}

/// Keep the preferences, all or none. An address that cannot be one is refused; an empty one
/// turns publishing off.
pub fn save_settings(state: &AppState, expected: CatalogIdentity, settings: &Settings) -> Result<(), String> {
    let (address, key) = (settings.address.trim(), settings.key.trim());
    if !address.is_empty() {
        Client::new(address, key).map_err(|e| e.to_string())?;
    }
    let flag = |on: bool| if on { "1" } else { "0" };
    let edge = settings.long_edge.to_string();
    super::with_catalog_as(state, expected, |c| {
        c.set_settings(&[
            (ADDRESS, address),
            (KEY, key),
            (LONG_EDGE, &edge),
            (GPS, flag(settings.gps)),
            (PLACE, flag(settings.place)),
            (PEOPLE, flag(settings.people)),
        ])
    })
}

// ── The server ────────────────────────────────────────────────────────────────

/// What this needs of the server. [`Client`] is the real one; tests answer for it.
pub trait Server: Send + Sync {
    fn features(&self) -> Result<Features, Error>;
    fn devices(&self) -> Result<Vec<Device>, Error>;
    fn albums(&self) -> Result<Vec<String>, Error>;
    fn create_album(&self, name: &str) -> Result<String, Error>;
    fn photos(&self, album: &str) -> Result<Vec<Photo>, Error>;
    fn put_photo(&self, album: &str, name: &str, jpeg: Vec<u8>, shape: Option<Shape>, title: Option<&str>) -> Result<Photo, Error>;
    fn delete_photo(&self, album: &str, name: &str) -> Result<bool, Error>;
}

impl Server for Client {
    fn features(&self) -> Result<Features, Error> {
        Client::features(self)
    }
    fn devices(&self) -> Result<Vec<Device>, Error> {
        Client::devices(self)
    }
    fn albums(&self) -> Result<Vec<String>, Error> {
        Client::albums(self)
    }
    fn create_album(&self, name: &str) -> Result<String, Error> {
        Client::create_album(self, name)
    }
    fn photos(&self, album: &str) -> Result<Vec<Photo>, Error> {
        Client::photos(self, album)
    }
    fn put_photo(&self, album: &str, name: &str, jpeg: Vec<u8>, shape: Option<Shape>, title: Option<&str>) -> Result<Photo, Error> {
        Client::put_photo(self, album, name, jpeg, shape, title)
    }
    fn delete_photo(&self, album: &str, name: &str) -> Result<bool, Error> {
        Client::delete_photo(self, album, name)
    }
}

/// Connects to the address with the key.
pub type Connect = Arc<dyn Fn(&str, &str) -> Result<Box<dyn Server>, Error> + Send + Sync>;

/// The production [`Connect`].
pub fn over_the_network() -> Connect {
    Arc::new(|address, key| Ok(Box::new(Client::new(address, key)?)))
}

/// Renders a photo's version, upright and with its edits.
pub type FrameRenderer = Arc<dyn Fn(&ResolvedItem) -> Result<DynamicImage, String> + Send + Sync>;

/// The production [`FrameRenderer`]: `export::render_export_image`, the pixels every JPEG
/// export is made from, turned by the user rotation.
pub fn show_off_frame() -> FrameRenderer {
    Arc::new(crate::export::render_export_image)
}

/// What the server has.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct House {
    pub features: Features,
    pub frames: Vec<Device>,
    pub albums: Vec<String>,
}

fn connected(state: &AppState, expected: CatalogIdentity, connect: &Connect) -> Result<Box<dyn Server>, String> {
    let settings = read_settings(state, expected)?;
    connect(&settings.address, &settings.key).map_err(|e| e.to_string())
}

/// Ask the server for its frames and albums.
pub fn look(state: &AppState, expected: CatalogIdentity, connect: &Connect) -> Result<House, String> {
    let server = connected(state, expected, connect)?;
    let ask = || Ok(House { features: server.features()?, frames: server.devices()?, albums: server.albums()? });
    ask().map_err(|e: Error| e.to_string())
}

/// The house's frames.
pub fn frames(state: &AppState, expected: CatalogIdentity, connect: &Connect) -> Result<Vec<Device>, String> {
    connected(state, expected, connect)?.devices().map_err(|e| e.to_string())
}

/// Make an album; answers the name the server gave it.
pub fn create_album(state: &AppState, expected: CatalogIdentity, connect: &Connect, name: &str) -> Result<String, String> {
    connected(state, expected, connect)?.create_album(name.trim()).map_err(|e| e.to_string())
}

/// What was sent to `album` and is there now.
pub fn photos_in(state: &AppState, expected: CatalogIdentity, connect: &Connect, album: &str) -> Result<Vec<Photo>, String> {
    connected(state, expected, connect)?.photos(album).map_err(|e| e.to_string())
}

/// How a file that ChairPhoto sent stands on the server now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// As it was sent.
    There,
    /// Another file has its name now.
    Changed,
    /// Deleted there.
    Gone,
}

/// How `sent` stands among the files its album holds on `server`. `None`: it never arrived
/// there. One that was sent to another address says nothing about this one, not even when
/// this server has the very same file: a photo sent to two servers makes two of those. Only
/// the user knows that a server moved ([`server_moved`]).
pub fn standing(sent: &Sent, server: &str, there: &[Photo]) -> Option<Standing> {
    if sent.server != server {
        return None;
    }
    match there.iter().find(|p| p.name == sent.name) {
        Some(p) if p.sha256 == sent.sha256 || Some(&p.sha256) == sent.sending.as_ref() => Some(Standing::There),
        _ if sent.sha256.is_empty() => None,
        Some(_) => Some(Standing::Changed),
        None => Some(Standing::Gone),
    }
}

/// The file that was sent of this version and cut to this album, and how it stands. `sent`:
/// everything sent of the photo.
pub fn find<'a>(
    sent: &'a [Sent],
    server: &str,
    album: &str,
    version: Option<i64>,
    cut: Cut,
    there: &[Photo],
) -> Option<(&'a Sent, Standing)> {
    let same = |s: &&Sent| s.album == album && s.cut == cut && s.is_of(version);
    // After a server moved there can be two. One whose file is there comes first, the newest of
    // them: otherwise its file would be taken for gone along with the other's.
    let rank = |now: Standing| match now {
        Standing::There => 0,
        Standing::Changed => 1,
        Standing::Gone => 2,
    };
    sent.iter().filter(same).filter_map(|s| standing(s, server, there).map(|now| (s, now))).min_by_key(|(_, now)| rank(*now))
}

// ── What the form opens with ──────────────────────────────────────────────────

/// The form's start: the album and shapes sent to last, and the photos.
#[derive(Debug, Clone, Default)]
pub struct Opening {
    pub last_album: Option<String>,
    pub last_cuts: Vec<Cut>,
    /// The long edge files are scaled down to.
    pub long_edge: u32,
    /// The server's address, as [`standing`] wants it.
    pub server: String,
    pub photos: Vec<OpenPhoto>,
}

#[derive(Debug, Clone)]
pub struct OpenPhoto {
    pub id: i64,
    /// The original's file name.
    pub name: String,
    /// The title it was sent with last, else its IPTC title, else its file name's stem.
    pub title: String,
    pub versions: Vec<PhotoVersion>,
    /// The version that stands for the photo in the grid; `None` = the original.
    pub version: Option<i64>,
    /// Everything sent of it, newest first.
    pub sent: Vec<Sent>,
}

fn file_name(path: &str) -> String {
    Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn default_title(c: &Catalog, photo_id: i64, path: &str) -> crate::catalog::Result<String> {
    let stem = Path::new(path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(naming::title(&c.get_iptc(photo_id)?.title, &stem))
}

const WHOLE: &str = "whole";

fn cuts_from(text: &str) -> Vec<Cut> {
    let cut = |t: &str| if t == WHOLE { Some(None) } else { t.parse().ok().map(Some) };
    text.split(',').filter_map(|t| cut(t.trim())).collect()
}

fn cuts_text(cuts: &[Cut]) -> String {
    let text = |cut: &Cut| cut.map_or_else(|| WHOLE.to_string(), |s| s.to_string());
    cuts.iter().map(text).collect::<Vec<_>>().join(",")
}

/// Read what the form starts from, for the photos in this order.
pub fn open(state: &AppState, expected: CatalogIdentity, photo_ids: &[i64]) -> Result<Opening, String> {
    super::with_catalog_as(state, expected, |c| {
        relink(c)?;
        let settings = settings_of(c)?;
        let mut photos = Vec::with_capacity(photo_ids.len());
        for &id in photo_ids {
            let path = c.get_photo(id)?.path;
            let sent = store::sent(c.conn(), id)?;
            let title = match sent.first() {
                Some(last) => last.title.clone(),
                None => default_title(c, id, &path)?,
            };
            photos.push(OpenPhoto {
                id,
                name: file_name(&path),
                title,
                versions: c.list_versions(id)?,
                version: c.cover_of(id)?.map(|(version, _, _)| version),
                sent,
            });
        }
        Ok(Opening {
            last_album: c.get_setting(LAST_ALBUM)?.filter(|a| !a.is_empty()),
            last_cuts: cuts_from(&c.get_setting(LAST_SHAPES)?.unwrap_or_default()),
            long_edge: settings.long_edge,
            server: settings.server(),
            photos,
        })
    })
}

// ── The crops of a photo ──────────────────────────────────────────────────────

/// Where a photo's crops come from: the ones drawn, else centred on its faces.
#[derive(Debug, Clone, Default)]
struct Crops {
    drawn: Vec<(Shape, DrawnCrop)>,
    faces: Option<(f64, f64)>,
    rotation: i64,
}

impl Crops {
    fn read(c: &Catalog, photo_id: i64, version: Option<i64>, item: &ResolvedItem, shapes: &[Shape]) -> crate::catalog::Result<Crops> {
        let rotation = item.rotation.rem_euclid(360);
        let boxes = if faces_enabled(c) { tagged_faces(c, photo_id) } else { Vec::new() };
        let faces = crop::faces_centre(&boxes)
            .and_then(|centre| crop::through_version_crop(centre, item.edit_json.as_deref()))
            .map(|centre| crop::turned(centre, rotation));
        let mut drawn = Vec::new();
        for &shape in shapes {
            drawn.extend(store::crop(c.conn(), photo_id, version, shape)?.map(|d| (shape, d)));
        }
        Ok(Crops { drawn, faces, rotation })
    }

    /// The crop to `shape` on a picture of this aspect, and whether someone drew it.
    fn rect(&self, shape: Shape, aspect: f64) -> (CropRect, bool) {
        let ratio = shape.aspect();
        let drawn = self.drawn.iter().find(|(s, _)| *s == shape).and_then(|(_, d)| d.on(aspect, ratio, self.rotation));
        match drawn {
            Some(rect) => (rect, true),
            None => (crop::default_crop(aspect, ratio, self.faces), false),
        }
    }
}

/// Whether the Faces module is enabled in this catalog: centring on faces is optional.
pub(super) fn faces_enabled(catalog: &Catalog) -> bool {
    cfg!(feature = "faces")
        && catalog
            .get_setting("modules.enabled")
            .ok()
            .flatten()
            .is_some_and(|v| v.split(',').any(|id| id.trim() == "faces"))
}

#[cfg(feature = "faces")]
pub(super) fn tagged_faces(catalog: &Catalog, photo_id: i64) -> Vec<(f64, f64, f64, f64)> {
    crate::plugins::faces::store::tagged_face_boxes(catalog.conn(), photo_id).unwrap_or_default()
}

#[cfg(not(feature = "faces"))]
pub(super) fn tagged_faces(_: &Catalog, _: i64) -> Vec<(f64, f64, f64, f64)> {
    Vec::new()
}

/// The names of the people a photo's faces were confirmed as, never a suggestion.
#[cfg(feature = "faces")]
fn people(catalog: &Catalog, photo_id: i64) -> crate::catalog::Result<Vec<String>> {
    Ok(crate::plugins::faces::store::confirmed_people(catalog.conn(), photo_id)?)
}

#[cfg(not(feature = "faces"))]
fn people(_: &Catalog, _: i64) -> crate::catalog::Result<Vec<String>> {
    Ok(Vec::new())
}

/// The photo's file and version, or in words why there is none to send.
fn item_of(c: &Catalog, photo_id: i64, version: Option<i64>, path: &str) -> crate::catalog::Result<Result<ResolvedItem, String>> {
    if crate::scanner::is_video(Path::new(path)) {
        return Ok(Err("a video cannot be sent".into()));
    }
    if let Some(id) = version {
        // The export would quietly take the original for a version it cannot find.
        if c.get_version(id)?.is_none_or(|v| v.photo_id != photo_id) {
            return Ok(Err("this version no longer exists".into()));
        }
    }
    let resolved = crate::export::resolve_originals(c, &[photo_id], &[], version);
    Ok(resolved.items.into_iter().next().ok_or_else(|| "the original is offline".into()))
}

/// The stage's picture: long edge at most this.
pub const PREVIEW_EDGE: u32 = 1200;

/// A photo's version for the crop stage.
pub struct Picture {
    /// At most [`PREVIEW_EDGE`] on its long edge.
    pub image: DynamicImage,
    /// The version's own size in pixels.
    pub size: (u32, u32),
    /// The photo's user rotation it was rendered at: a crop drawn on it is a [`DrawnCrop`] with this.
    pub rotation: i64,
    /// The crop for each shape asked for, and whether someone drew it.
    pub crops: Vec<(Shape, CropRect, bool)>,
}

/// Render a photo's version for the stage, with its crop to each of `shapes`.
pub fn picture(
    state: &AppState,
    expected: CatalogIdentity,
    photo_id: i64,
    version: Option<i64>,
    shapes: &[Shape],
    render: &FrameRenderer,
) -> Result<Picture, String> {
    let read = super::with_catalog_as(state, expected, |c| {
        let path = c.get_photo(photo_id)?.path;
        Ok(match item_of(c, photo_id, version, &path)? {
            Ok(item) => {
                let crops = Crops::read(c, photo_id, version, &item, shapes)?;
                Ok((item, crops))
            }
            Err(why) => Err(format!("{}: {why}.", file_name(&path))),
        })
    })?;
    let (item, crops) = read?;
    let full = render(&item)?;
    let (w, h) = full.dimensions();
    if w == 0 || h == 0 {
        return Err("The photo rendered empty.".into());
    }
    let aspect = f64::from(w) / f64::from(h);
    let rects = shapes.iter().map(|&s| (s, crops.rect(s, aspect))).map(|(s, (rect, drawn))| (s, rect, drawn)).collect();
    let image = if w.max(h) > PREVIEW_EDGE { full.thumbnail(PREVIEW_EDGE, PREVIEW_EDGE) } else { full };
    Ok(Picture { image, size: (w, h), rotation: crops.rotation, crops: rects })
}

// ── Sending ───────────────────────────────────────────────────────────────────

/// What the form asks to send of one photo.
#[derive(Debug, Clone, PartialEq)]
pub struct SendPhoto {
    pub photo_id: i64,
    /// `None` = the original.
    pub version: Option<i64>,
    pub title: String,
    pub cuts: Vec<Cut>,
    /// Those of `cuts` whose file the user saw was deleted on the server, and wants again.
    pub again: Vec<Cut>,
    /// The crops drawn in the form: kept in the catalog, whether or not the sending works.
    pub drawn: Vec<(Shape, DrawnCrop)>,
}

struct Planned {
    name: String,
    photo_id: i64,
    version: Option<i64>,
    /// The photo's UUID, and when the version was made: their ids can be given to others.
    uuid: String,
    made: Option<i64>,
    cuts: Vec<Cut>,
    again: Vec<Cut>,
    /// `Err`: why it cannot be sent.
    ready: Result<(ResolvedItem, Crops, Meta), String>,
}

/// A claimed send, not yet running. Dropping it sends nothing.
pub struct SendJob {
    state: AppState,
    read: CatalogIdentity,
    settings: Settings,
    album: String,
    photos: Vec<Planned>,
    own: Arc<AtomicBool>,
    switched: Arc<AtomicBool>,
    /// Every `chairframe:progress` it sends carries this.
    pub job: u64,
}

/// What a send did. It is the whole answer: files that arrived stay on the server also when
/// it `stopped` before the end.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    pub album: String,
    /// Photos with at least one file sent.
    pub photos: usize,
    pub files: usize,
    /// What was not sent and why, one line each.
    pub problems: Vec<String>,
    /// Why it ended before the last file.
    pub stopped: Option<String>,
}

pub const SEND_CANCELLED: &str = "Cancelled";

/// Claim a send of `photos` to `album`, read under one catalog lock (catalog → the ChairFrame
/// abort, joined). The crops drawn, the album and `ticked` (the shapes to start the next photo
/// with) are kept in the same lock hold.
pub fn claim_send(
    state: &AppState,
    expected: CatalogIdentity,
    album: &str,
    ticked: &[Cut],
    photos: &[SendPhoto],
) -> Result<SendJob, String> {
    let album = album.trim();
    if album.is_empty() {
        return Err("Pick an album first.".into());
    }
    if photos.iter().all(|p| p.cuts.is_empty()) {
        return Err("Tick at least one shape.".into());
    }
    let (settings, planned, (switched, job)) = super::with_catalog_as(state, expected, |c| {
        store::ensure_schema(c.conn())?;
        let settings = settings_of(c)?;
        let tx = c.conn().unchecked_transaction()?;
        for p in photos {
            // A version of another photo, or one that is gone, has no crops to keep.
            let own = match p.version {
                Some(id) => c.get_version(id)?.is_some_and(|v| v.photo_id == p.photo_id),
                None => true,
            };
            for &(shape, crop) in p.drawn.iter().filter(|_| own) {
                store::set_crop(&tx, p.photo_id, p.version, shape, crop)?;
            }
        }
        c.set_setting(LAST_ALBUM, album)?;
        c.set_setting(LAST_SHAPES, &cuts_text(ticked))?;
        tx.commit()?;
        let mut planned = Vec::new();
        for p in photos.iter().filter(|p| !p.cuts.is_empty()) {
            planned.push(plan(c, &settings, p)?);
        }
        let joined = state.jobs.chairframe.join_numbered().map_err(crate::catalog::CatalogError::Validation)?;
        Ok((settings, planned, joined))
    })?;
    Ok(SendJob {
        state: state.clone(),
        read: expected,
        settings,
        album: album.into(),
        photos: planned,
        own: Arc::default(),
        switched,
        job,
    })
}

fn plan(c: &Catalog, settings: &Settings, p: &SendPhoto) -> crate::catalog::Result<Planned> {
    let photo = c.get_photo(p.photo_id)?;
    let ready = match item_of(c, p.photo_id, p.version, &photo.path)? {
        Err(why) => Err(why),
        Ok(item) => {
            let shapes: Vec<Shape> = p.cuts.iter().flatten().copied().collect();
            let crops = Crops::read(c, p.photo_id, p.version, &item, &shapes)?;
            let title = match p.title.trim() {
                "" => default_title(c, p.photo_id, &photo.path)?,
                typed => naming::title(typed, ""),
            };
            let meta = Meta {
                title,
                capture_time: photo.capture_time.clone(),
                gps: if settings.gps { position(c, p.photo_id)? } else { None },
                place: match settings.place {
                    true => Place { city: item.iptc.city.clone(), country: item.iptc.country.clone() },
                    false => Place::default(),
                },
                people: if settings.people { people(c, p.photo_id)? } else { Vec::new() },
            };
            Ok((item, crops, meta))
        }
    };
    let made = p.version.map_or(Ok(None), |id| version_made(c, p.photo_id, id))?;
    Ok(Planned { name: file_name(&photo.path), photo_id: p.photo_id, version: p.version, uuid: photo.uuid.clone(), made, cuts: p.cuts.clone(), again: p.again.clone(), ready })
}

/// When this version of this photo was made, `None` when there is none.
fn version_made(c: &Catalog, photo_id: i64, version: i64) -> crate::catalog::Result<Option<i64>> {
    let sql = "SELECT created_at FROM photo_versions WHERE id = ?1 AND photo_id = ?2";
    Ok(c.conn().query_row(sql, [version, photo_id], |r| r.get(0)).optional()?)
}

impl Planned {
    /// Whether the photo and its version are still in the catalog.
    fn exists(&self, c: &Catalog) -> crate::catalog::Result<bool> {
        let uuid: Option<String> = c.conn().query_row("SELECT uuid FROM photos WHERE id = ?1", [self.photo_id], |r| r.get(0)).optional()?;
        let version = match self.version {
            Some(id) => self.made.is_some() && version_made(c, self.photo_id, id)? == self.made,
            None => true,
        };
        Ok(version && uuid.as_ref() == Some(&self.uuid))
    }
}

fn position(c: &Catalog, photo_id: i64) -> crate::catalog::Result<Option<(f64, f64)>> {
    let (lat, lng): (Option<f64>, Option<f64>) =
        c.conn().query_row("SELECT gps_latitude, gps_longitude FROM photos WHERE id = ?1", [photo_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(lat.zip(lng))
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

impl SendJob {
    /// This send's own cancel flag: tripping it stops this send and no other. The file being
    /// sent is finished first.
    pub fn abort_handle(&self) -> Arc<AtomicBool> {
        self.own.clone()
    }

    /// How many files it will send.
    pub fn files(&self) -> usize {
        self.photos.iter().map(|p| p.cuts.len()).sum()
    }

    fn stop(&self) -> Option<String> {
        if self.switched.load(Ordering::Relaxed) {
            return Some(CATALOG_CHANGED.into());
        }
        self.own.load(Ordering::Relaxed).then(|| SEND_CANCELLED.into())
    }

    /// Render and send everything.
    pub fn run(self, connect: &Connect, render: &FrameRenderer) -> Outcome {
        let mut out = Outcome { album: self.album.clone(), ..Default::default() };
        // A panic in another send left nothing half-made: the lock guards no data.
        let _turn = self.state.jobs.chairframe_turn.lock().unwrap_or_else(|e| e.into_inner());
        out.stopped = self.send_all(connect, render, &mut out).err();
        out
    }

    /// `Err`: why it stopped before the end.
    fn send_all(&self, connect: &Connect, render: &FrameRenderer, out: &mut Outcome) -> Result<(), String> {
        if let Some(why) = self.stop() {
            return Err(why);
        }
        let words = |e: Error| e.to_string();
        let server = connect(&self.settings.address, &self.settings.key).map_err(words)?;
        let features = server.features().map_err(words)?;
        // Before the slow part: a wrong key or a missing album.
        server.photos(&self.album).map_err(words)?;
        let total = self.files();
        let mut done = 0;
        for photo in &self.photos {
            self.progress(done, total);
            if let Some(why) = self.stop() {
                return Err(why);
            }
            let rendered = photo.ready.as_ref().map_err(Clone::clone).and_then(|(item, crops, meta)| {
                let (picture, tally) = super::exports::collect_parity(|| render(item));
                super::exports::record_parity_tally(&self.state, Some(self.read), tally);
                let picture = picture?;
                if picture.width() == 0 || picture.height() == 0 {
                    return Err("it rendered empty".into());
                }
                Ok((picture, crops, meta))
            });
            let (picture, crops, meta) = match rendered {
                Ok(rendered) => rendered,
                Err(why) => {
                    out.problems.push(format!("{}: {why}", photo.name));
                    done += photo.cuts.len();
                    continue;
                }
            };
            let aspect = f64::from(picture.width()) / f64::from(picture.height());
            let mut sent = 0;
            for &cut in &photo.cuts {
                self.progress(done, total);
                if let Some(why) = self.stop() {
                    return Err(why);
                }
                done += 1;
                let problem = |why: String| format!("{}, {}: {why}", photo.name, cut.map_or_else(|| "whole photo".into(), Shape::label));
                let crop = cut.map(|shape| (shape, crops.rect(shape, aspect).0));
                let file = match render::encode(&picture, crop, self.settings.long_edge, meta) {
                    Ok(file) => file,
                    Err(why) => {
                        out.problems.push(problem(why));
                        continue;
                    }
                };
                // Asked now, not when the send began: rendering takes a while, and others use
                // the album too.
                let there = server.photos(&self.album).map_err(words)?;
                if let Some(why) = self.stop() {
                    return Err(why);
                }
                let sending = sha256(&file.bytes);
                let (id, name) = match self.record(photo, cut, &meta.title, &sending, &there)? {
                    Ok(recorded) => recorded,
                    Err(why) => {
                        out.problems.push(problem(why));
                        continue;
                    }
                };
                let answer = match self.put(server.as_ref(), features, &name, file.bytes, cut, &meta.title) {
                    Ok(answer) => answer,
                    Err(e) => {
                        // After any other answer it may be there.
                        if !matches!(e, Error::Unreachable(_) | Error::Unexpected(_)) {
                            super::with_catalog_as(&self.state, self.read, |c| Ok(store::record_unsent(c.conn(), id)?))?;
                        }
                        if let Error::Refused(why) = e {
                            out.problems.push(problem(format!("the server refused it: {why}")));
                            continue;
                        }
                        return Err(e.to_string());
                    }
                };
                let shown = answer.status != "rejected";
                if shown {
                    out.files += 1;
                    if sent == 0 {
                        out.photos += 1;
                    }
                    sent += 1;
                } else {
                    let why = answer.detail.unwrap_or_else(|| "no reason given".into());
                    out.problems.push(problem(format!("the server cannot show it: {why}")));
                }
                // When the catalog was switched meanwhile, the record made above still tells.
                super::with_catalog_as(&self.state, self.read, |c| {
                    let tx = c.conn().unchecked_transaction()?;
                    store::record_arrived(&tx, id, &answer.name, &meta.title, &answer.sha256, shown)?;
                    publish(c, id)?;
                    Ok(tx.commit()?)
                })?;
            }
        }
        self.progress(total, total);
        Ok(())
    }

    /// Record that a file is about to be sent: its record's id, and the name to send it under.
    /// The inner `Err`: why it must not be sent. Everything it depends on in the catalog is
    /// read in the same lock hold.
    #[allow(clippy::type_complexity)]
    fn record(&self, photo: &Planned, cut: Cut, title: &str, sending: &str, there: &[Photo]) -> Result<Result<(i64, String), String>, String> {
        let server = self.settings.server();
        super::with_catalog_as(&self.state, self.read, |c| {
            if !photo.exists(c)? {
                return Ok(Err("it was deleted from the catalog".into()));
            }
            let sent = store::sent(c.conn(), photo.photo_id)?;
            let tx = c.conn().unchecked_transaction()?;
            let found = find(&sent, &server, &self.album, photo.version, cut, there);
            let recorded = match found {
                Some((s, Standing::Changed)) => return Ok(Err(format!("\"{}\" was changed on the server, so it was left alone", s.name))),
                Some((s, Standing::Gone)) if !photo.again.contains(&cut) => {
                    return Ok(Err(format!("\"{}\" was deleted on the server, so it was not sent again", s.name)));
                }
                Some((s, Standing::There)) => {
                    let Some(on_it) = there.iter().find(|p| p.name == s.name) else { return Ok(Err("it is gone".into())) };
                    if !s.shown && on_it.status != "rejected" {
                        // An upload whose end was not seen: it did arrive.
                        store::record_arrived(&tx, s.id, &s.name, &s.title, &on_it.sha256, true)?;
                        publish(c, s.id)?;
                    }
                    store::record_replacing(&tx, s.id, &on_it.sha256, sending)?;
                    (s.id, s.name.clone())
                }
                Some((_, Standing::Gone)) | None => {
                    // None of its files is there ([`find`] puts those first): the user wants it
                    // anew, or it never arrived.
                    for old in sent.iter().filter(|s| s.server == server && s.album == self.album && s.cut == cut && s.is_of(photo.version)) {
                        drop_record(c, old)?;
                    }
                    let taken = |n: &str| there.iter().any(|p| p.name.to_lowercase() == n.to_lowercase());
                    let name = naming::file_name(title, cut, taken);
                    free(c, &server, &self.album, &name)?;
                    let (photo_id, version_id) = (photo.photo_id, photo.version);
                    let new = NewFile { server: &server, album: &self.album, name: &name, photo_id, version_id, cut, title };
                    (store::record_new(&tx, &new, sending)?, name)
                }
            };
            tx.commit()?;
            Ok(Ok(recorded))
        })
    }

    /// Send one file. When the connection broke, the file may still have arrived: look before
    /// calling it unsent.
    fn put(&self, server: &dyn Server, can: Features, name: &str, jpeg: Vec<u8>, cut: Cut, title: &str) -> Result<Photo, Error> {
        let sha256 = sha256(&jpeg);
        let shape = cut.filter(|_| can.shape);
        match server.put_photo(&self.album, name, jpeg, shape, can.title.then_some(title)) {
            Err(Error::Unreachable(why)) => {
                let arrived = server.photos(&self.album).ok().and_then(|p| p.into_iter().find(|p| p.name == name && p.sha256 == sha256));
                arrived.ok_or(Error::Unreachable(why))
            }
            answer => answer,
        }
    }

    fn progress(&self, done: usize, total: usize) {
        self.state.send(CoreEvent::ChairframeProgress(super::ChairframeProgress { done, total, job: self.job }));
    }
}

// ── Where a photo is ──────────────────────────────────────────────────────────

/// The module's publication marker (docs/publications.md).
pub const PLATFORM: &str = "chairframe";

/// Drop the records under this name in this album, whose files are gone: the name is free.
fn free(c: &Catalog, server: &str, album: &str, name: &str) -> crate::catalog::Result<()> {
    let sql = "SELECT id FROM chairframe__sent WHERE server = ?1 AND album = ?2 AND name = ?3";
    let id: Option<i64> = c.conn().query_row(sql, [server, album, name], |r| r.get(0)).optional()?;
    match id.map(|id| store::sent_by_id(c.conn(), id)).transpose()?.flatten() {
        Some(old) => drop_record(c, &old),
        None => Ok(()),
    }
}

/// Make the catalog's publication of the version that file `id` was made from, or, when the
/// file cannot be shown, take the file out of it.
fn publish(c: &Catalog, id: i64) -> crate::catalog::Result<()> {
    let Some(file) = store::sent_by_id(c.conn(), id)? else { return Ok(()) };
    let publication = match (file.shown, file.photo_id) {
        (true, Some(photo)) => Some(c.record_publication_at(photo, file.version_id, file.version_name.as_deref(), PLATFORM, file.sent_at)?),
        _ => None,
    };
    store::set_publication(c.conn(), id, publication)?;
    if publication.is_none() {
        unpublish_if_unused(c, file.publication_id)?;
    }
    Ok(())
}

fn drop_record(c: &Catalog, file: &Sent) -> crate::catalog::Result<()> {
    store::forget(c.conn(), file.id)?;
    unpublish_if_unused(c, file.publication_id)
}

/// Delete the publication when no file belongs to it any more.
fn unpublish_if_unused(c: &Catalog, publication: Option<i64>) -> crate::catalog::Result<()> {
    let Some(id) = publication else { return Ok(()) };
    let used = "SELECT 1 FROM chairframe__sent WHERE publication_id = ?1";
    if c.conn().query_row(used, [id], |_| Ok(())).optional()?.is_none() {
        c.delete_publication(id)?;
    }
    Ok(())
}

/// Give photos that were removed and imported again their files back, with the publications.
fn relink(c: &Catalog) -> crate::catalog::Result<()> {
    let tx = c.conn().unchecked_transaction()?;
    for file in store::relink(&tx)? {
        publish(c, file.id)?;
    }
    Ok(tx.commit()?)
}

/// What is known of a file that was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrival {
    /// It is in the album, as far as ChairPhoto knows.
    Shown,
    /// The upload's end was never seen: it may be there.
    Unsure,
    /// It is there, and the server cannot show it.
    Rejected,
}

/// A photo's files in one album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InAlbum {
    /// The server's address when they were sent, if that is not the one in Preferences now.
    pub elsewhere: Option<String>,
    pub album: String,
    /// The newest first.
    pub versions: Vec<InVersion>,
    /// Their records, for [`remove`] and [`forget`].
    pub ids: Vec<i64>,
}

/// One version's files in an album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InVersion {
    /// `None` = the original.
    pub name: Option<String>,
    pub files: Vec<(Cut, Arrival)>,
    /// When the last of them was sent, in Unix seconds.
    pub sent_at: i64,
}

/// Where a photo was sent, as ChairPhoto recorded it. The server is not asked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Published {
    /// The address in Preferences.
    pub server: String,
    /// The album sent to last comes first.
    pub albums: Vec<InAlbum>,
    /// "Mark as published" with this platform, by hand: there is no file behind it.
    pub marks: Vec<Publication>,
}

pub fn published(state: &AppState, expected: CatalogIdentity, photo_id: i64) -> Result<Published, String> {
    super::with_catalog_as(state, expected, |c| {
        relink(c)?;
        let server = settings_of(c)?.server();
        let sent = store::sent(c.conn(), photo_id)?;
        let mut marks = c.list_publications(photo_id)?;
        marks.retain(|p| p.platform == PLATFORM && !sent.iter().any(|s| s.publication_id == Some(p.id)));
        let mut albums: Vec<InAlbum> = Vec::new();
        for s in sent {
            let elsewhere = (s.server != server).then_some(s.server);
            let at = albums.iter().position(|a| a.album == s.album && a.elsewhere == elsewhere).unwrap_or_else(|| {
                albums.push(InAlbum { elsewhere, album: s.album, versions: Vec::new(), ids: Vec::new() });
                albums.len() - 1
            });
            albums[at].ids.push(s.id);
            let arrival = match (s.shown, &s.sending) {
                (true, _) => Arrival::Shown,
                (false, Some(_)) => Arrival::Unsure,
                (false, None) => Arrival::Rejected,
            };
            let versions = &mut albums[at].versions;
            match versions.iter_mut().find(|v| v.name == s.version_name) {
                Some(v) => v.files.push((s.cut, arrival)),
                None => versions.push(InVersion { name: s.version_name, files: vec![(s.cut, arrival)], sent_at: s.sent_at }),
            }
        }
        Ok(Published { server, albums, marks })
    })
}

/// The files that no photo's inspector can take off the frames.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Leftovers {
    /// Files of photos that are no longer in the catalog: they play on.
    pub strays: Vec<Sent>,
    /// The other addresses files were sent to, and how many to each. Empty while no address
    /// is set.
    pub elsewhere: Vec<(String, usize)>,
}

pub fn leftovers(state: &AppState, expected: CatalogIdentity) -> Result<Leftovers, String> {
    super::with_catalog_as(state, expected, |c| {
        relink(c)?;
        let server = settings_of(c)?.server();
        let mut elsewhere = store::servers(c.conn())?;
        elsewhere.retain(|(s, _)| *s != server && !server.is_empty());
        Ok(Leftovers { strays: store::strays(c.conn())?, elsewhere })
    })
}

/// The user says that the server that was at the address `from` is the one at `to`, the
/// address in Preferences: the files sent there are on this one. Answers how many records
/// stay behind, because a file of the same name was sent to this address since.
pub fn server_moved(state: &AppState, expected: CatalogIdentity, from: &str, to: &str) -> Result<usize, String> {
    let _turn = turn(state)?;
    super::with_catalog_as(state, expected, |c| {
        // The question named this address; it may have been changed since.
        if to.is_empty() || settings_of(c)?.server() != to {
            return Err(crate::catalog::CatalogError::Validation("The address in Preferences is another one now.".into()));
        }
        Ok(store::move_server(c.conn(), from, to)?)
    })
}

/// What a [`remove`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Removed {
    /// Files deleted on the server.
    pub files: usize,
    /// Files that were deleted there already, or never arrived.
    pub gone: usize,
    /// The names of files someone changed on the server: they stay there, and ChairPhoto no
    /// longer counts them as its own.
    pub left: Vec<String>,
    /// Files that were sent to another address. They may still play there, so they stay
    /// recorded; [`forget`] drops them.
    pub elsewhere: usize,
    /// Why it ended before the last file. The rest is still recorded.
    pub stopped: Option<String>,
}

/// The turn to change what was sent, or why not now: a send may be replacing these very files.
fn turn(state: &AppState) -> Result<MutexGuard<'_, ()>, String> {
    match state.jobs.chairframe_turn.try_lock() {
        Ok(turn) => Ok(turn),
        Err(TryLockError::Poisoned(e)) => Ok(e.into_inner()),
        Err(TryLockError::WouldBlock) => Err("ChairFrame is busy sending or removing photos. Try again when that is done.".into()),
    }
}

/// Delete files that were sent (by their records' ids) on the server, and their records. A
/// file that was changed on the server is left there. `Err`: nothing was done.
pub fn remove(state: &AppState, expected: CatalogIdentity, connect: &Connect, files: &[i64]) -> Result<Removed, String> {
    let _turn = turn(state)?;
    let settings = read_settings(state, expected)?;
    let server = connect(&settings.address, &settings.key).map_err(|e| e.to_string())?;
    let mut out = Removed::default();
    for &id in files {
        if let Err(why) = remove_one(state, expected, server.as_ref(), &settings.server(), id, &mut out) {
            if out == Removed::default() {
                return Err(why);
            }
            out.stopped = Some(why);
            break;
        }
    }
    Ok(out)
}

fn remove_one(state: &AppState, expected: CatalogIdentity, server: &dyn Server, address: &str, id: i64, out: &mut Removed) -> Result<(), String> {
    let words = |e: Error| e.to_string();
    let read = || super::with_catalog_as(state, expected, |c| Ok(store::sent_by_id(c.conn(), id)?));
    let Some(file) = read()? else { return Ok(()) };
    if file.server != address {
        out.elsewhere += 1;
        return Ok(());
    }
    // Asked right before each delete, as before each upload.
    let there = still_there(server, &file.album).map_err(words)?;
    // The user may be looking at another catalog by now: delete nothing more for this one.
    read()?;
    match standing(&file, address, &there) {
        Some(Standing::There) => match server.delete_photo(&file.album, &file.name).map_err(words)? {
            true => out.files += 1,
            false => out.gone += 1,
        },
        Some(Standing::Changed) => out.left.push(file.name.clone()),
        Some(Standing::Gone) | None => out.gone += 1,
    }
    drop_records(state, expected, &[id])
}

/// Drop the records of files, wherever the files are now.
pub fn forget(state: &AppState, expected: CatalogIdentity, files: &[i64]) -> Result<(), String> {
    let _turn = turn(state)?;
    drop_records(state, expected, files)
}

fn drop_records(state: &AppState, expected: CatalogIdentity, files: &[i64]) -> Result<(), String> {
    super::with_catalog_as(state, expected, |c| {
        let tx = c.conn().unchecked_transaction()?;
        for &id in files {
            if let Some(file) = store::sent_by_id(&tx, id)? {
                drop_record(c, &file)?;
            }
        }
        Ok(tx.commit()?)
    })
}

/// What the album holds; nothing when it was deleted.
fn still_there(server: &dyn Server, album: &str) -> Result<Vec<Photo>, Error> {
    match server.photos(album) {
        // A server without this call answers the same: ask for its albums.
        Err(Error::NotFound(why)) => match server.albums()?.iter().any(|a| a.to_lowercase() == album.to_lowercase()) {
            true => Err(Error::NotFound(why)),
            false => Ok(Vec::new()),
        },
        answer => answer,
    }
}

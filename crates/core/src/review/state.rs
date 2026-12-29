//! A review's state, with no I/O: who is in the room, what each guest picked, rated,
//! suggested and named, what the phones and the TV are told, the order of the results, and
//! what the owner is offered to accept afterwards.
//!
//! Everything a guest does arrives as an [`Action`] and is kept with the guest's number. The
//! state never holds a photo's id, path or pixels: a photo is its place in the review, and its
//! UUID only for the record that outlives the evening.
//!
//! Two counters say what changed. [`Review::version`] moves with everything (the TV and the
//! owner's room wait on it). [`Review::shared`] moves only with what every phone shows — the
//! phase, the TV's photo, a new copy, a new tag to tap — so that one guest's swipe does not
//! wake every other phone.

use super::rules::{self, same_label};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// What guests may do in a review. The owner chooses it at the start; it does not change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allowed {
    pub favourite: bool,
    pub stars: bool,
    pub tags: bool,
    pub people: bool,
}

impl Allowed {
    pub const ALL: Allowed = Allowed { favourite: true, stars: true, tags: true, people: true };

    /// As the session's row keeps it: the names of what is allowed, comma-separated.
    pub fn to_text(self) -> String {
        let parts = [(self.favourite, "favourite"), (self.stars, "stars"), (self.tags, "tags"), (self.people, "people")];
        parts.iter().filter(|(on, _)| *on).map(|(_, name)| *name).collect::<Vec<_>>().join(",")
    }

    pub fn from_text(text: &str) -> Allowed {
        let has = |name| text.split(',').any(|part| part.trim() == name);
        Allowed { favourite: has("favourite"), stars: has("stars"), tags: has("tags"), people: has("people") }
    }
}

/// Which photo the TV shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TvMode {
    /// The one the owner chose on the PC.
    #[default]
    Owner,
    /// The one most guests are looking at; the owner's choice until someone looks.
    Follow,
}

/// A face on a photo's copy, as the review was started with it.
#[derive(Debug, Clone, PartialEq)]
pub struct FaceIn {
    /// The catalog's face id. It names the face inside this review only.
    pub face: i64,
    /// `x`, `y`, `w`, `h` on the copy, each 0 to 1.
    pub rect: [f32; 4],
    /// Who the catalog says it is, when confirmed.
    pub name: Option<String>,
}

/// A photo as the review is started with it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PhotoIn {
    pub uuid: String,
    /// What guests may read about it besides the picture (a file name), when the owner
    /// allowed any.
    pub label: Option<String>,
    /// The tags on it that guests may see.
    pub tags: Vec<String>,
    pub faces: Vec<FaceIn>,
    /// The owner's own rating, 0 for none. Guests are not told.
    pub owner_stars: u8,
}

/// Where a photo's copy is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Copy {
    /// Not made yet.
    Waiting,
    /// Made, this wide and high.
    Ready(u32, u32),
    /// It could not be made (the original is offline, or it is a video): it is skipped.
    Missing,
}

#[derive(Debug, Clone, PartialEq)]
struct Photo {
    of: PhotoIn,
    copy: Copy,
}

/// Someone who joined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guest {
    /// 1 for the first to join; never given to another.
    pub number: u32,
    pub name: String,
    /// Seconds since the epoch.
    pub joined: i64,
    /// The photo they are looking at.
    pub at: Option<usize>,
    /// When they last did anything.
    pub seen: i64,
    /// The owner removed them: what they entered is gone, and they cannot enter more.
    pub removed: bool,
}

/// What the TV is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The QR code, large, and who joined.
    Lobby,
    /// The photos, one at a time.
    Showing,
    /// The results, most chosen first.
    Results,
}

impl Phase {
    fn word(self) -> &'static str {
        match self {
            Phase::Lobby => "lobby",
            Phase::Showing => "showing",
            Phase::Results => "results",
        }
    }
}

/// What a guest does.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Looking at this photo now.
    Look { photo: usize },
    Pick { photo: usize, on: bool },
    /// 1 to 5, or 0 to take the rating back.
    Stars { photo: usize, stars: u8 },
    /// Suggest a tag (`on`) or take the suggestion back.
    Tag { photo: usize, text: String, on: bool },
    /// Say who a face is; an empty name takes it back.
    Name { photo: usize, face: i64, name: String },
}

/// What the owner does to the TV.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remote {
    /// From the QR code to the photos.
    Begin,
    Next,
    Previous,
    Show(usize),
    /// The results round.
    Results,
    /// Back from the results to the photos.
    Photos,
}

/// Why something was not done. [`Refusal::words`] is what the guest reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NotAllowed,
    NoSuchPhoto,
    NoSuchFace,
    NoSuchGuest,
    Removed,
    Full,
    BadText,
    BadStars,
    TooMany,
    AlreadyThere,
}

impl Refusal {
    pub fn words(self) -> &'static str {
        match self {
            Refusal::NotAllowed => "That is switched off for this review.",
            Refusal::NoSuchPhoto => "That photo is not in this review.",
            Refusal::NoSuchFace => "That face is not on this photo.",
            Refusal::NoSuchGuest => "Join the review first.",
            Refusal::Removed => "You were removed from this review.",
            Refusal::Full => "The room is full.",
            Refusal::BadText => "Use a shorter text, on one line.",
            Refusal::BadStars => "Stars go from 1 to 5.",
            Refusal::TooMany => "That is enough for now.",
            Refusal::AlreadyThere => "The photo has that tag already.",
        }
    }
}

/// What changed, for the record in the catalog (`review::store`). Texts are the cleaned ones.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Joined { guest: u32, name: String, at: i64 },
    Removed { guest: u32 },
    Pick { guest: u32, photo: usize, on: bool, at: i64 },
    Stars { guest: u32, photo: usize, stars: u8, at: i64 },
    Tag { guest: u32, photo: usize, text: String, on: bool, at: i64 },
    Name { guest: u32, photo: usize, face: i64, name: Option<String>, at: i64 },
}

/// One review.
#[derive(Debug, Clone, PartialEq)]
pub struct Review {
    pub title: String,
    pub allowed: Allowed,
    pub tv_mode: TvMode,
    photos: Vec<Photo>,
    /// How many copies, from the first, are made or known missing.
    settled: usize,
    guests: Vec<Guest>,
    picks: BTreeSet<(u32, usize)>,
    stars: BTreeMap<(u32, usize), u8>,
    /// Guest, photo, the label in lower case → the label as first written.
    tags: BTreeMap<(u32, usize, String), String>,
    names: BTreeMap<(u32, usize, i64), String>,
    /// Every tag there is to tap, as first written: those on the photos, then those suggested.
    chips: Vec<String>,
    /// How many of them are on the photos.
    own_chips: usize,
    phase: Phase,
    /// The owner's choice for the TV.
    chosen: usize,
    /// The place in the results the TV shows large; `None` for the overview.
    rank: Option<usize>,
    version: u64,
    shared: u64,
}

impl Review {
    /// A review of `photos`, of which at most [`rules::MAX_PHOTOS`] are taken.
    pub fn new(title: &str, allowed: Allowed, tv_mode: TvMode, photos: Vec<PhotoIn>) -> Review {
        let photos: Vec<Photo> = photos.into_iter().take(rules::MAX_PHOTOS).map(|of| Photo { of, copy: Copy::Waiting }).collect();
        let mut chips: Vec<String> = Vec::new();
        for tag in photos.iter().flat_map(|p| &p.of.tags) {
            if !chips.iter().any(|c| same_label(c, tag)) {
                chips.push(tag.clone());
            }
        }
        chips.sort_by_key(|c| c.to_lowercase());
        Review {
            title: title.to_string(),
            allowed,
            tv_mode,
            photos,
            settled: 0,
            guests: Vec::new(),
            picks: BTreeSet::new(),
            stars: BTreeMap::new(),
            tags: BTreeMap::new(),
            names: BTreeMap::new(),
            own_chips: chips.len(),
            chips,
            phase: Phase::Lobby,
            chosen: 0,
            rank: None,
            version: 1,
            shared: 1,
        }
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn shared(&self) -> u64 {
        self.shared
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn len(&self) -> usize {
        self.photos.len()
    }

    pub fn is_empty(&self) -> bool {
        self.photos.is_empty()
    }

    pub fn settled(&self) -> usize {
        self.settled
    }

    pub fn guests(&self) -> &[Guest] {
        &self.guests
    }

    pub fn uuid(&self, photo: usize) -> Option<&str> {
        self.photos.get(photo).map(|p| p.of.uuid.as_str())
    }

    pub fn copy(&self, photo: usize) -> Option<Copy> {
        self.photos.get(photo).map(|p| p.copy)
    }

    fn touch(&mut self, shared: bool) {
        self.version += 1;
        if shared {
            self.shared += 1;
        }
    }

    /// The next copy is made (or cannot be): copies settle in the photos' order, so the ones
    /// a phone has are always the first so many.
    pub fn settle_next(&mut self, copy: Copy) {
        if let Some(photo) = self.photos.get_mut(self.settled) {
            photo.copy = copy;
            self.settled += 1;
            self.touch(true);
        }
    }

    // ── Guests ────────────────────────────────────────────────────────────────

    /// Someone joins under `name`; their number. A name already in the room gets a number
    /// after it, so two people are never one line on the TV.
    pub fn join(&mut self, name: &str, now: i64) -> Result<(u32, Change), Refusal> {
        let name = rules::clean_name(name).ok_or(Refusal::BadText)?;
        // Only who is in the room counts. A removed guest keeps their number and frees
        // their place: whoever fills the room with made-up names cannot close it for good.
        // (The list still grows only as fast as the owner removes, one click each.)
        if self.present_count() >= rules::MAX_GUESTS {
            return Err(Refusal::Full);
        }
        let taken = |n: &str| self.guests.iter().any(|g| !g.removed && same_label(&g.name, n));
        let mut shown = name.clone();
        let mut count = 2;
        while taken(&shown) {
            shown = format!("{name} ({count})");
            count += 1;
        }
        let number = self.guests.len() as u32 + 1;
        self.guests.push(Guest { number, name: shown.clone(), joined: now, at: None, seen: now, removed: false });
        self.touch(false);
        Ok((number, Change::Joined { guest: number, name: shown, at: now }))
    }

    fn present(&self, guest: u32) -> Result<usize, Refusal> {
        let index = (guest as usize).checked_sub(1).filter(|&i| i < self.guests.len()).ok_or(Refusal::NoSuchGuest)?;
        if self.guests[index].removed {
            return Err(Refusal::Removed);
        }
        Ok(index)
    }

    /// Whether `guest` joined and was not removed.
    pub fn is_present(&self, guest: u32) -> bool {
        self.present(guest).is_ok()
    }

    /// The owner removes a guest: everything they entered goes with them.
    pub fn remove(&mut self, guest: u32) -> Result<Change, Refusal> {
        let index = self.present(guest)?;
        self.guests[index].removed = true;
        self.guests[index].at = None;
        self.picks.retain(|(g, _)| *g != guest);
        self.stars.retain(|(g, _), _| *g != guest);
        self.tags.retain(|(g, _, _), _| *g != guest);
        self.names.retain(|(g, _, _), _| *g != guest);
        self.rebuild_chips();
        self.touch(true);
        Ok(Change::Removed { guest })
    }

    fn rebuild_chips(&mut self) {
        let mut chips: Vec<String> = Vec::new();
        let on_photos = self.photos.iter().flat_map(|p| p.of.tags.iter());
        for tag in on_photos.chain(self.tags.values()) {
            if !chips.iter().any(|c| same_label(c, tag)) {
                chips.push(tag.clone());
            }
        }
        chips.sort_by_key(|c| c.to_lowercase());
        self.chips = chips;
    }

    fn present_count(&self) -> usize {
        self.guests.iter().filter(|g| !g.removed).count()
    }

    // ── What guests do ────────────────────────────────────────────────────────

    /// A guest's action. `Ok(None)`: done, and nothing to record (a look, or what was so
    /// already).
    pub fn act(&mut self, guest: u32, action: Action, now: i64) -> Result<Option<Change>, Refusal> {
        let index = self.present(guest)?;
        let photo = match &action {
            Action::Look { photo } | Action::Pick { photo, .. } | Action::Stars { photo, .. } | Action::Tag { photo, .. } | Action::Name { photo, .. } => *photo,
        };
        // Only a photo a guest can have seen: one whose copy is there.
        if !self.photos.get(photo).is_some_and(|p| matches!(p.copy, Copy::Ready(..))) {
            return Err(Refusal::NoSuchPhoto);
        }
        self.guests[index].seen = now;
        match action {
            Action::Look { photo } => {
                if self.guests[index].at != Some(photo) {
                    let before = self.tv_photo();
                    self.guests[index].at = Some(photo);
                    let moved = self.tv_photo() != before;
                    self.touch(moved);
                }
                Ok(None)
            }
            Action::Pick { photo, on } => {
                self.may(self.allowed.favourite)?;
                let changed = if on { self.picks.insert((guest, photo)) } else { self.picks.remove(&(guest, photo)) };
                Ok(self.changed(changed, false, Change::Pick { guest, photo, on, at: now }))
            }
            Action::Stars { photo, stars } => {
                self.may(self.allowed.stars)?;
                if stars > 5 {
                    return Err(Refusal::BadStars);
                }
                let before = self.stars.get(&(guest, photo)).copied().unwrap_or(0);
                match stars {
                    0 => self.stars.remove(&(guest, photo)),
                    s => self.stars.insert((guest, photo), s),
                };
                Ok(self.changed(before != stars, false, Change::Stars { guest, photo, stars, at: now }))
            }
            Action::Tag { photo, text, on } => {
                self.may(self.allowed.tags)?;
                let text = rules::clean_label(&text).ok_or(Refusal::BadText)?;
                let key = (guest, photo, text.to_lowercase());
                if !on {
                    let gone = self.tags.remove(&key);
                    if gone.is_some() {
                        self.rebuild_chips();
                    }
                    let text = gone.clone().unwrap_or(text);
                    return Ok(self.changed(gone.is_some(), true, Change::Tag { guest, photo, text, on, at: now }));
                }
                if self.photos[photo].of.tags.iter().any(|t| same_label(t, &text)) {
                    return Err(Refusal::AlreadyThere);
                }
                if self.tags.contains_key(&key) {
                    return Ok(None);
                }
                let own = self.tags.keys().filter(|(g, _, _)| *g == guest);
                let (here, all) = own.fold((0, 0), |(here, all), (_, p, _)| (here + usize::from(*p == photo), all + 1));
                if here >= rules::TAGS_PER_PHOTO || all >= rules::TAGS_PER_GUEST {
                    return Err(Refusal::TooMany);
                }
                // One spelling for everyone: the first one written.
                let text = match self.chips.iter().find(|c| same_label(c, &text)) {
                    Some(known) => known.clone(),
                    None => {
                        // A new one, and the review takes only so many: every phone is told
                        // the whole list, and the owner has to read it afterwards.
                        if self.chips.len() >= self.own_chips + rules::TAGS_PER_REVIEW {
                            return Err(Refusal::TooMany);
                        }
                        self.chips.push(text.clone());
                        self.chips.sort_by_key(|c| c.to_lowercase());
                        text
                    }
                };
                self.tags.insert(key, text.clone());
                Ok(self.changed(true, true, Change::Tag { guest, photo, text, on, at: now }))
            }
            Action::Name { photo, face, name } => {
                self.may(self.allowed.people)?;
                if !self.photos[photo].of.faces.iter().any(|f| f.face == face) {
                    return Err(Refusal::NoSuchFace);
                }
                let key = (guest, photo, face);
                if name.trim().is_empty() {
                    let gone = self.names.remove(&key).is_some();
                    return Ok(self.changed(gone, false, Change::Name { guest, photo, face, name: None, at: now }));
                }
                let name = rules::clean_label(&name).ok_or(Refusal::BadText)?;
                // The spelling of someone already named in this review, when it is them.
                let known = self.photos.iter().flat_map(|p| p.of.faces.iter().filter_map(|f| f.name.as_ref())).chain(self.names.values());
                let name = known.into_iter().find(|n| same_label(n, &name)).cloned().unwrap_or(name);
                let same = self.names.get(&key) == Some(&name);
                self.names.insert(key, name.clone());
                Ok(self.changed(!same, false, Change::Name { guest, photo, face, name: Some(name), at: now }))
            }
        }
    }

    fn may(&self, allowed: bool) -> Result<(), Refusal> {
        allowed.then_some(()).ok_or(Refusal::NotAllowed)
    }

    fn changed(&mut self, changed: bool, shared: bool, change: Change) -> Option<Change> {
        changed.then(|| {
            self.touch(shared);
            change
        })
    }

    // ── The TV ────────────────────────────────────────────────────────────────

    /// The owner's remote. Moving past either end stays there.
    pub fn remote(&mut self, remote: Remote) {
        let last = self.photos.len().saturating_sub(1);
        let before = (self.phase, self.chosen, self.rank);
        match (self.phase, remote) {
            (_, Remote::Begin) | (_, Remote::Photos) => {
                self.phase = Phase::Showing;
                self.rank = None;
            }
            (_, Remote::Results) => {
                self.phase = Phase::Results;
                self.rank = None;
            }
            (_, Remote::Show(photo)) => {
                self.phase = Phase::Showing;
                self.chosen = photo.min(last);
            }
            (Phase::Results, Remote::Next) => {
                // Through the places, as far as there are results.
                let places = self.results().len();
                self.rank = places.checked_sub(1).map(|end| self.rank.map_or(0, |r| (r + 1).min(end)));
            }
            (Phase::Results, Remote::Previous) => self.rank = self.rank.and_then(|r| r.checked_sub(1)),
            (Phase::Lobby, Remote::Next) => self.phase = Phase::Showing,
            (Phase::Lobby, Remote::Previous) => {}
            (Phase::Showing, Remote::Next) => self.chosen = (self.tv_photo() + 1).min(last),
            (Phase::Showing, Remote::Previous) => self.chosen = self.tv_photo().saturating_sub(1),
        }
        if before != (self.phase, self.chosen, self.rank) {
            self.touch(true);
        }
    }

    /// The photo on the TV while it shows photos.
    pub fn tv_photo(&self) -> usize {
        if self.tv_mode == TvMode::Owner {
            return self.chosen;
        }
        let mut at: BTreeMap<usize, usize> = BTreeMap::new();
        for photo in self.guests.iter().filter(|g| !g.removed).filter_map(|g| g.at) {
            *at.entry(photo).or_default() += 1;
        }
        // Most guests; of equals, the earliest photo.
        at.into_iter().max_by_key(|&(photo, count)| (count, std::cmp::Reverse(photo))).map_or(self.chosen, |(photo, _)| photo)
    }

    /// The guests who picked `photo`, in the order they joined.
    pub fn picked_by(&self, photo: usize) -> Vec<u32> {
        self.picks.iter().filter(|(_, p)| *p == photo).map(|(g, _)| *g).collect()
    }

    /// The stars `photo` got: each guest's, in the order they joined.
    pub fn stars_of(&self, photo: usize) -> Vec<(u32, u8)> {
        self.stars.iter().filter(|((_, p), _)| *p == photo).map(|((g, _), s)| (*g, *s)).collect()
    }

    /// The mean of the stars `photo` got, `None` for none.
    pub fn average(&self, photo: usize) -> Option<f32> {
        let stars = self.stars_of(photo);
        (!stars.is_empty()).then(|| stars.iter().map(|(_, s)| f32::from(*s)).sum::<f32>() / stars.len() as f32)
    }

    /// The average the TV may show for `photo`: only once everyone in the room has rated it,
    /// or in the results, so that nobody rates after the others.
    pub fn tv_average(&self, photo: usize) -> Option<f32> {
        let everyone = self.present_count() > 0 && self.stars_of(photo).len() >= self.present_count();
        (self.allowed.stars && (everyone || self.phase == Phase::Results)).then(|| self.average(photo)).flatten()
    }

    /// The tags suggested for `photo`, each with who suggested it, most suggested first.
    pub fn suggested(&self, photo: usize) -> Vec<(String, Vec<u32>)> {
        let mut out: Vec<(String, Vec<u32>)> = Vec::new();
        for ((guest, p, _), text) in &self.tags {
            if *p != photo {
                continue;
            }
            match out.iter_mut().find(|(t, _)| same_label(t, text)) {
                Some((_, by)) => by.push(*guest),
                None => out.push((text.clone(), vec![*guest])),
            }
        }
        out.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
        out
    }

    /// The names given to faces on `photo`: face, name, who said it.
    pub fn named(&self, photo: usize) -> Vec<(i64, String, Vec<u32>)> {
        let mut out: Vec<(i64, String, Vec<u32>)> = Vec::new();
        for ((guest, p, face), name) in &self.names {
            if *p != photo {
                continue;
            }
            match out.iter_mut().find(|(f, n, _)| f == face && same_label(n, name)) {
                Some((_, _, by)) => by.push(*guest),
                None => out.push((*face, name.clone(), vec![*guest])),
            }
        }
        out
    }

    /// The results: the photos with a copy that somebody picked or rated, most chosen first;
    /// of equals the better rated; of those the earlier.
    pub fn results(&self) -> Vec<ResultRow> {
        let mut rows: Vec<ResultRow> = (0..self.photos.len())
            .filter(|&i| matches!(self.photos[i].copy, Copy::Ready(..)))
            .map(|i| ResultRow { photo: i, by: self.picked_by(i), average: self.average(i).filter(|_| self.allowed.stars) })
            .filter(|row| !row.by.is_empty() || row.average.is_some())
            .collect();
        rows.sort_by(|a, b| {
            let stars = |r: &ResultRow| r.average.unwrap_or(0.0);
            b.by.len().cmp(&a.by.len()).then(stars(b).total_cmp(&stars(a))).then(a.photo.cmp(&b.photo))
        });
        rows
    }

    // ── What the screens are told ─────────────────────────────────────────────

    fn tell(&self, i: usize) -> PhotoTold {
        let photo = &self.photos[i];
        let (state, w, h) = match photo.copy {
            Copy::Waiting => (0, 0, 0),
            Copy::Ready(w, h) => (1, w, h),
            Copy::Missing => (2, 0, 0),
        };
        let faces = photo.of.faces.iter().filter(|_| self.allowed.people);
        PhotoTold {
            i,
            state,
            w,
            h,
            label: photo.of.label.clone(),
            tags: photo.of.tags.clone(),
            faces: faces.map(|f| FaceTold { id: f.face, rect: f.rect, name: f.name.clone() }).collect(),
        }
    }

    /// What `guest`'s phone is told. `have` is how many photos it already knows: only the
    /// ones settled since are sent.
    pub fn phone(&self, guest: u32, have: usize) -> Result<PhoneView, Refusal> {
        let index = self.present(guest)?;
        let mine = |photo: usize| Mine {
            i: photo,
            pick: self.picks.contains(&(guest, photo)),
            stars: self.stars.get(&(guest, photo)).copied().unwrap_or(0),
            tags: self.tags.iter().filter(|((g, p, _), _)| *g == guest && *p == photo).map(|(_, t)| t.clone()).collect(),
            names: self.names.iter().filter(|((g, p, _), _)| *g == guest && *p == photo).map(|((_, _, f), n)| (*f, n.clone())).collect(),
        };
        let touched: BTreeSet<usize> = (self.picks.iter().filter(|(g, _)| *g == guest).map(|(_, p)| *p))
            .chain(self.stars.keys().filter(|(g, _)| *g == guest).map(|(_, p)| *p))
            .chain(self.tags.keys().filter(|(g, _, _)| *g == guest).map(|(_, p, _)| *p))
            .chain(self.names.keys().filter(|(g, _, _)| *g == guest).map(|(_, p, _)| *p))
            .collect();
        Ok(PhoneView {
            shared: self.shared,
            phase: self.phase.word(),
            title: self.title.clone(),
            you: self.guests[index].name.clone(),
            number: guest,
            allowed: self.allowed,
            total: self.photos.len(),
            settled: self.settled,
            tv: (self.phase == Phase::Showing).then(|| self.tv_photo()),
            chips: if self.allowed.tags { self.chips.clone() } else { Vec::new() },
            photos: (have.min(self.settled)..self.settled).map(|i| self.tell(i)).collect(),
            mine: touched.into_iter().map(mine).collect(),
            results: if self.phase == Phase::Results { self.results().into_iter().map(|r| self.told(r)).collect() } else { Vec::new() },
        })
    }

    fn told(&self, row: ResultRow) -> ResultTold {
        ResultTold { i: row.photo, by: row.by, average: row.average }
    }

    /// What the TV is told.
    pub fn tv(&self) -> TvView {
        let now = match self.phase {
            Phase::Lobby => None,
            Phase::Showing => Some(self.tv_photo()),
            Phase::Results => self.rank.and_then(|r| self.results().get(r).map(|row| row.photo)),
        };
        let now = now.filter(|&i| i < self.photos.len()).map(|i| {
            let faces: Vec<NameTold> = self
                .named(i)
                .into_iter()
                .filter_map(|(face, name, by)| {
                    let rect = self.photos[i].of.faces.iter().find(|f| f.face == face)?.rect;
                    Some(NameTold { rect, name, by })
                })
                .collect();
            TvPhoto {
                photo: self.tell(i),
                picked: self.picked_by(i),
                suggested: self.suggested(i).into_iter().map(|(text, by)| TagTold { text, by }).collect(),
                names: if self.allowed.people { faces } else { Vec::new() },
                average: self.tv_average(i),
                rated: self.stars_of(i).len(),
            }
        });
        TvView {
            version: self.version,
            phase: self.phase.word(),
            title: self.title.clone(),
            allowed: self.allowed,
            guests: self.guests.iter().filter(|g| !g.removed).map(|g| GuestTold { n: g.number, name: g.name.clone() }).collect(),
            total: self.photos.len(),
            settled: self.settled,
            now,
            rank: self.rank,
            results: if self.phase == Phase::Results { self.results().into_iter().map(|r| self.told(r)).collect() } else { Vec::new() },
        }
    }

    // ── The record ────────────────────────────────────────────────────────────

    /// Everything guests entered, as [`proposals`] reads it.
    pub fn record(&self) -> Record {
        Record {
            photos: self
                .photos
                .iter()
                .map(|p| RecordPhoto {
                    tags: p.of.tags.clone(),
                    faces: p.of.faces.iter().map(|f| (f.face, f.name.clone())).collect(),
                    owner_stars: p.of.owner_stars,
                })
                .collect(),
            picks: self.picks.iter().copied().collect(),
            stars: self.stars.iter().map(|((g, p), s)| (*g, *p, *s)).collect(),
            tags: self.tags.iter().map(|((g, p, _), t)| (*g, *p, t.clone())).collect(),
            names: self.names.iter().map(|((g, p, f), n)| (*g, *p, *f, n.clone())).collect(),
        }
    }
}

// ── Told to the screens (JSON) ────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FaceTold {
    pub id: i64,
    pub rect: [f32; 4],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PhotoTold {
    pub i: usize,
    /// 0 waiting, 1 ready, 2 missing.
    pub state: u8,
    pub w: u32,
    pub h: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub tags: Vec<String>,
    pub faces: Vec<FaceTold>,
}

/// What one guest entered for one photo.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Mine {
    pub i: usize,
    pub pick: bool,
    pub stars: u8,
    pub tags: Vec<String>,
    /// Face → the name this guest gave it.
    pub names: Vec<(i64, String)>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResultTold {
    pub i: usize,
    pub by: Vec<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub average: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PhoneView {
    pub shared: u64,
    pub phase: &'static str,
    pub title: String,
    pub you: String,
    pub number: u32,
    pub allowed: Allowed,
    pub total: usize,
    pub settled: usize,
    /// The photo on the TV, while it shows photos.
    pub tv: Option<usize>,
    pub chips: Vec<String>,
    /// The photos settled since the ones the phone has.
    pub photos: Vec<PhotoTold>,
    pub mine: Vec<Mine>,
    pub results: Vec<ResultTold>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GuestTold {
    pub n: u32,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TagTold {
    pub text: String,
    pub by: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NameTold {
    pub rect: [f32; 4],
    pub name: String,
    pub by: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TvPhoto {
    pub photo: PhotoTold,
    pub picked: Vec<u32>,
    pub suggested: Vec<TagTold>,
    pub names: Vec<NameTold>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub average: Option<f32>,
    pub rated: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TvView {
    pub version: u64,
    pub phase: &'static str,
    pub title: String,
    pub allowed: Allowed,
    pub guests: Vec<GuestTold>,
    pub total: usize,
    pub settled: usize,
    pub now: Option<TvPhoto>,
    /// In the results: the place shown large, `None` for the overview.
    pub rank: Option<usize>,
    pub results: Vec<ResultTold>,
}

/// One line of the results.
#[derive(Debug, Clone, PartialEq)]
pub struct ResultRow {
    pub photo: usize,
    pub by: Vec<u32>,
    pub average: Option<f32>,
}

// ── After the review: what the owner is offered ───────────────────────────────

/// A photo as [`proposals`] needs it: what it has now.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RecordPhoto {
    pub tags: Vec<String>,
    /// Face → who the catalog says it is.
    pub faces: Vec<(i64, Option<String>)>,
    pub owner_stars: u8,
}

/// Everything guests entered in a review, with the photos as they are now. Photos are places
/// in the review; guests are numbers.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Record {
    pub photos: Vec<RecordPhoto>,
    pub picks: Vec<(u32, usize)>,
    pub stars: Vec<(u32, usize, u8)>,
    pub tags: Vec<(u32, usize, String)>,
    pub names: Vec<(u32, usize, i64, String)>,
}

/// A tag to add to a photo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagProposal {
    pub photo: usize,
    pub text: String,
    pub by: Vec<u32>,
}

/// A name for a face.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameProposal {
    pub photo: usize,
    pub face: i64,
    pub name: String,
    pub by: Vec<u32>,
    /// Who the catalog says it is now.
    pub current: Option<String>,
}

/// The stars a photo got.
#[derive(Debug, Clone, PartialEq)]
pub struct RatingProposal {
    pub photo: usize,
    /// Each guest's stars.
    pub by: Vec<(u32, u8)>,
    pub average: f32,
    /// The average as stars: rounded to the nearest, a half up.
    pub rounded: u8,
    /// The owner's own rating, 0 for none. A photo the owner rated keeps that rating:
    /// [`RatingProposal::open`] is false for it.
    pub owner: u8,
}

impl RatingProposal {
    /// Whether the photo can take a rating from the review: only one the owner has not rated.
    pub fn open(&self) -> bool {
        self.owner == 0
    }

    /// Whether `stars` is one this review can give the photo: the average, or what one guest
    /// gave.
    pub fn offers(&self, stars: u8) -> bool {
        stars == self.rounded || self.by.iter().any(|(_, s)| *s == stars)
    }
}

/// Who picked a photo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickTally {
    pub photo: usize,
    pub by: Vec<u32>,
}

/// What the owner is offered after a review. Nothing here is in the catalog's own data yet.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Proposals {
    pub tags: Vec<TagProposal>,
    pub names: Vec<NameProposal>,
    pub ratings: Vec<RatingProposal>,
    /// The photos someone picked, most chosen first.
    pub picks: Vec<PickTally>,
}

impl Proposals {
    pub fn is_empty(&self) -> bool {
        self.tags.is_empty() && self.names.is_empty() && self.ratings.is_empty() && self.picks.is_empty()
    }

    /// The photos picked by at least `guests` guests, most chosen first.
    pub fn picked_by_at_least(&self, guests: usize) -> Vec<usize> {
        self.picks.iter().filter(|p| p.by.len() >= guests.max(1)).map(|p| p.photo).collect()
    }
}

/// What the owner decided about one thing offered. `app::review::settle` carries each out,
/// and only what a review really offers: a decision for something nobody suggested is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Add the tag to the photo, or drop the suggestion.
    Tag { photo: usize, text: String, accept: bool },
    /// Say the face is this person, or drop the suggestion.
    Name { photo: usize, face: i64, name: String, accept: bool },
    /// Give the photo these stars (the average, or one guest's), or `None` to drop them.
    Rating { photo: usize, stars: Option<u8> },
    /// Make an album of the photos picked by at least so many guests.
    Album { name: String, at_least: usize },
}

/// The mean as stars, a half up, never below 1.
pub fn rounded_stars(average: f32) -> u8 {
    (average + 0.5).floor().clamp(1.0, 5.0) as u8
}

/// What to offer the owner from `record`. A tag the photo has, and a name the face has, are
/// not offered again.
pub fn proposals(record: &Record) -> Proposals {
    use std::collections::HashMap;
    let mut out = Proposals::default();
    let photo = |i: usize| record.photos.get(i);
    // Each "is it there already" below is looked up, not searched: a record can hold as
    // much as the limits let every guest enter.
    let mut at: HashMap<(usize, String), usize> = HashMap::new();
    for (guest, i, text) in &record.tags {
        let Some(p) = photo(*i) else { continue };
        if p.tags.iter().any(|t| same_label(t, text)) {
            continue;
        }
        match at.get(&(*i, text.to_lowercase())) {
            Some(&n) => out.tags[n].by.push(*guest),
            None => {
                at.insert((*i, text.to_lowercase()), out.tags.len());
                out.tags.push(TagProposal { photo: *i, text: text.clone(), by: vec![*guest] });
            }
        }
    }
    out.tags.sort_by(|a, b| a.photo.cmp(&b.photo).then(b.by.len().cmp(&a.by.len())).then_with(|| a.text.to_lowercase().cmp(&b.text.to_lowercase())));
    let mut named: HashMap<(usize, i64, String), usize> = HashMap::new();
    for (guest, i, face, name) in &record.names {
        let Some(current) = photo(*i).and_then(|p| p.faces.iter().find(|(f, _)| f == face)).map(|(_, n)| n.clone()) else { continue };
        if current.as_deref().is_some_and(|c| same_label(c, name)) {
            continue;
        }
        match named.get(&(*i, *face, name.to_lowercase())) {
            Some(&n) => out.names[n].by.push(*guest),
            None => {
                named.insert((*i, *face, name.to_lowercase()), out.names.len());
                out.names.push(NameProposal { photo: *i, face: *face, name: name.clone(), by: vec![*guest], current });
            }
        }
    }
    out.names.sort_by(|a, b| (a.photo, a.face).cmp(&(b.photo, b.face)).then(b.by.len().cmp(&a.by.len())));
    let mut rated: HashMap<usize, usize> = HashMap::new();
    for (guest, i, stars) in &record.stars {
        let Some(p) = photo(*i) else { continue };
        if !(1..=5).contains(stars) {
            continue;
        }
        match rated.get(i) {
            Some(&n) => out.ratings[n].by.push((*guest, *stars)),
            None => {
                rated.insert(*i, out.ratings.len());
                out.ratings.push(RatingProposal { photo: *i, by: vec![(*guest, *stars)], average: 0.0, rounded: 0, owner: p.owner_stars });
            }
        }
    }
    for r in &mut out.ratings {
        r.average = r.by.iter().map(|(_, s)| f32::from(*s)).sum::<f32>() / r.by.len() as f32;
        r.rounded = rounded_stars(r.average);
    }
    out.ratings.sort_by_key(|r| r.photo);
    let mut picked: HashMap<usize, usize> = HashMap::new();
    for (guest, i) in &record.picks {
        if photo(*i).is_none() {
            continue;
        }
        match picked.get(i) {
            Some(&n) => out.picks[n].by.push(*guest),
            None => {
                picked.insert(*i, out.picks.len());
                out.picks.push(PickTally { photo: *i, by: vec![*guest] });
            }
        }
    }
    out.picks.sort_by(|a, b| b.by.len().cmp(&a.by.len()).then(a.photo.cmp(&b.photo)));
    out
}

#[cfg(test)]
mod tests;

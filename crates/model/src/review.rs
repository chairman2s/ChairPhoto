//! Living-room review, the owner's side with no I/O (docs/living-room-review.md): the form a
//! review is started with, what the room shows while it runs, and the list of suggestions
//! the owner accepts or drops afterwards. The review's own state and rules are core's
//! (`chairphoto_core::review::state`), shared with the server, so the room shows what the
//! phones and the TV were told.

use chairphoto_core::review::rules::MAX_PHOTOS;
use chairphoto_core::review::state::{Allowed, Decision, Phase, Proposals, RatingProposal, Review, TvMode};

// ── Starting ──────────────────────────────────────────────────────────────────

/// How long a review may stay open, in minutes; the second is the default.
pub const MINUTES: [u32; 4] = [30, 120, 240, 480];

/// What the owner chooses before a review starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartForm {
    pub title: String,
    pub allowed: Allowed,
    pub tv_mode: TvMode,
    pub minutes: u32,
    /// Guests may read each photo's file name (never its folder).
    pub file_names: bool,
}

impl Default for StartForm {
    fn default() -> Self {
        StartForm { title: String::new(), allowed: Allowed::ALL, tv_mode: TvMode::Owner, minutes: MINUTES[1], file_names: false }
    }
}

impl StartForm {
    /// The next of [`MINUTES`], around.
    pub fn next_minutes(&mut self) {
        let at = MINUTES.iter().position(|m| *m == self.minutes).unwrap_or(0);
        self.minutes = MINUTES[(at + 1) % MINUTES.len()];
    }

    /// "2 hours", "30 minutes".
    pub fn minutes_label(&self) -> String {
        duration_words(u64::from(self.minutes) * 60)
    }

    /// What the form says about the photos chosen: how many are shown.
    pub fn photos_line(&self, chosen: usize) -> String {
        match chosen {
            0 => "Select the photos to review first.".into(),
            1 => "1 photo will be shown.".into(),
            n if n > MAX_PHOTOS => format!("Only the first {MAX_PHOTOS} of {n} photos will be shown: their copies are kept in memory."),
            n => format!("{n} photos will be shown."),
        }
    }

    /// Why Start is off, if it is.
    pub fn blocked(&self, chosen: usize, networks: usize) -> Option<String> {
        if chosen == 0 {
            return Some("Select the photos to review first.".into());
        }
        if networks == 0 {
            return Some("This computer is on no home network (Wi-Fi or cable) that phones could reach it on.".into());
        }
        None
    }

    /// The title a review gets when none was typed.
    pub fn title_or(&self, fallback: &str) -> String {
        match self.title.trim() {
            "" => fallback.to_string(),
            typed => typed.to_string(),
        }
    }
}

/// What the owner is told before starting: what is open to whom, plainly. One line each.
pub fn start_notice(network: &str) -> Vec<String> {
    vec![
        format!("For the length of the review, ChairPhoto answers devices on {network} and no others. Nothing is sent to the internet."),
        "Anyone on that network who has the address (the QR code) can join as a guest: there is no password. You see who joined and can remove a guest.".into(),
        "Any device that is given the TV's address can show what the TV shows, without joining: the photos, the picks, the names and the QR code. You see how many screens do, and can give the TV a new address.".into(),
        "The connection is plain HTTP: someone else on your Wi-Fi who listens to it can see the copies and what guests enter.".into(),
        "Guests get screen-size copies made for the review, never the originals, and no folder, place or camera data. People are named to them only where naming is switched on, and never those under a private tag.".into(),
        "Nothing guests enter changes your catalog until you accept it afterwards.".into(),
    ]
}

/// A length of time in words: "2 hours", "1 h 42 min", "5 minutes", "under a minute".
pub fn duration_words(seconds: u64) -> String {
    let minutes = seconds / 60;
    match (minutes / 60, minutes % 60) {
        (0, 0) => "under a minute".into(),
        (0, 1) => "1 minute".into(),
        (0, m) => format!("{m} minutes"),
        (1, 0) => "1 hour".into(),
        (h, 0) => format!("{h} hours"),
        (h, m) => format!("{h} h {m} min"),
    }
}

// ── The room ──────────────────────────────────────────────────────────────────

/// A guest's line in the room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestLine {
    pub number: u32,
    pub name: String,
    /// "looking at photo 14" or "has not looked yet".
    pub doing: String,
    pub picks: usize,
}

/// Photos chosen by the same number of guests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tier {
    /// "All 5 chose", "3 chose", "Nobody yet".
    pub heading: String,
    /// The photos' places, in the review's order.
    pub photos: Vec<usize>,
}

/// What the room shows of a review, at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Room {
    /// "Review is open · 5 in the room".
    pub headline: String,
    /// What the TV is doing: "The TV shows the QR code", "The TV shows photo 3 of 86".
    pub tv: String,
    /// "12 of 86 copies made" while they are being made.
    pub copies: Option<String>,
    pub guests: Vec<GuestLine>,
    /// Most chosen first; the last is "Nobody yet". Empty tiers are left out.
    pub tiers: Vec<Tier>,
}

pub fn room(review: &Review) -> Room {
    let present: Vec<_> = review.guests().iter().filter(|g| !g.removed).collect();
    let total = review.len();
    let picks: Vec<Vec<u32>> = (0..total).map(|i| review.picked_by(i)).collect();
    let guests = present
        .iter()
        .map(|g| GuestLine {
            number: g.number,
            name: g.name.clone(),
            doing: g.at.map_or("has not looked yet".into(), |at| format!("looking at photo {}", at + 1)),
            picks: picks.iter().filter(|by| by.contains(&g.number)).count(),
        })
        .collect();
    let mut tiers = Vec::new();
    for count in (0..=present.len().max(picks.iter().map(Vec::len).max().unwrap_or(0))).rev() {
        let photos: Vec<usize> = (0..total).filter(|&i| picks[i].len() == count).collect();
        if photos.is_empty() {
            continue;
        }
        let heading = match count {
            0 => "Nobody yet".to_string(),
            n if n == present.len() && n > 1 => format!("All {n} chose"),
            1 => "One chose".to_string(),
            n => format!("{n} chose"),
        };
        tiers.push(Tier { heading, photos });
    }
    let tv = match review.phase() {
        Phase::Lobby => "The TV shows the QR code.".to_string(),
        Phase::Showing => format!("The TV shows photo {} of {total}.", review.tv_photo() + 1),
        Phase::Results => "The TV shows the results.".to_string(),
    };
    Room {
        headline: format!("Review is open · {} in the room", present.len()),
        tv,
        copies: (review.settled() < total).then(|| format!("{} of {total} copies made", review.settled())),
        guests,
        tiers,
    }
}

// ── Afterwards: what to accept ────────────────────────────────────────────────

/// What the owner does with one suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Verdict {
    /// Leave it for later.
    #[default]
    Later,
    Accept,
    Drop,
}

/// The owner's verdicts on a review's proposals, row for row.
#[derive(Debug, Clone, PartialEq)]
pub struct Choices {
    pub offered: Proposals,
    /// One per `offered.tags`.
    pub tags: Vec<Verdict>,
    /// One per `offered.names`.
    pub names: Vec<Verdict>,
    /// One per `offered.ratings`: the stars to give, with the verdict.
    pub ratings: Vec<(u8, Verdict)>,
    /// Make an album of the picks.
    pub album: bool,
    pub album_name: String,
    /// Picked by at least so many guests.
    pub at_least: usize,
}

impl Choices {
    /// Nothing decided yet. A rating starts at the group's average.
    pub fn new(offered: Proposals, title: &str) -> Choices {
        Choices {
            tags: vec![Verdict::Later; offered.tags.len()],
            names: vec![Verdict::Later; offered.names.len()],
            ratings: offered.ratings.iter().map(|r| (r.rounded, Verdict::Later)).collect(),
            album: false,
            album_name: format!("{title}: picks"),
            at_least: 1,
            offered,
        }
    }

    pub fn set_tag(&mut self, row: usize, verdict: Verdict) {
        if let Some(v) = self.tags.get_mut(row) {
            *v = verdict;
        }
    }

    /// A face is one person: accepting a name sets the face's other names to drop.
    pub fn set_name(&mut self, row: usize, verdict: Verdict) {
        let Some(chosen) = self.offered.names.get(row) else { return };
        let (photo, face) = (chosen.photo, chosen.face);
        if verdict == Verdict::Accept {
            for (i, other) in self.offered.names.iter().enumerate() {
                if i != row && other.photo == photo && other.face == face {
                    self.names[i] = Verdict::Drop;
                }
            }
        }
        self.names[row] = verdict;
    }

    /// A photo the owner rated keeps its rating: accepting is refused for it.
    pub fn set_rating(&mut self, row: usize, verdict: Verdict) {
        let Some(offer) = self.offered.ratings.get(row) else { return };
        if verdict == Verdict::Accept && !offer.open() {
            return;
        }
        self.ratings[row].1 = verdict;
    }

    /// The next of the stars this review can give the photo: the average, then each guest's.
    pub fn next_stars(&mut self, row: usize) {
        let Some(offer) = self.offered.ratings.get(row) else { return };
        let options = star_options(offer);
        let at = options.iter().position(|s| *s == self.ratings[row].0).unwrap_or(0);
        self.ratings[row].0 = options[(at + 1) % options.len()];
    }

    /// Accept every row still left for later, where that is possible: every tag, every name
    /// that is the only one for its face, every rating of a photo the owner has not rated.
    pub fn accept_rest(&mut self) {
        for v in self.tags.iter_mut().filter(|v| **v == Verdict::Later) {
            *v = Verdict::Accept;
        }
        for i in 0..self.names.len() {
            let n = &self.offered.names[i];
            let alone = self.offered.names.iter().filter(|o| o.photo == n.photo && o.face == n.face).count() == 1;
            if self.names[i] == Verdict::Later && alone {
                self.names[i] = Verdict::Accept;
            }
        }
        for (i, r) in self.offered.ratings.iter().enumerate() {
            if self.ratings[i].1 == Verdict::Later && r.open() {
                self.ratings[i].1 = Verdict::Accept;
            }
        }
    }

    /// Drop every row still left for later.
    pub fn drop_rest(&mut self) {
        let later = self.tags.iter_mut().chain(self.names.iter_mut()).chain(self.ratings.iter_mut().map(|(_, v)| v));
        for v in later.filter(|v| **v == Verdict::Later) {
            *v = Verdict::Drop;
        }
    }

    /// The photos the album would hold.
    pub fn album_photos(&self) -> Vec<usize> {
        self.offered.picked_by_at_least(self.at_least)
    }

    /// The most guests that picked one photo: the highest `at_least` that still gives an album.
    pub fn most_picks(&self) -> usize {
        self.offered.picks.iter().map(|p| p.by.len()).max().unwrap_or(0)
    }

    /// One more guest needed, around from the most back to one.
    pub fn next_at_least(&mut self) {
        self.at_least = if self.at_least >= self.most_picks().max(1) { 1 } else { self.at_least + 1 };
    }

    /// What Apply would do, in the order of the list. Rows left for later are not in it.
    pub fn decisions(&self) -> Vec<Decision> {
        let mut out = Vec::new();
        for (t, v) in self.offered.tags.iter().zip(&self.tags) {
            if *v != Verdict::Later {
                out.push(Decision::Tag { photo: t.photo, text: t.text.clone(), accept: *v == Verdict::Accept });
            }
        }
        for (n, v) in self.offered.names.iter().zip(&self.names) {
            if *v != Verdict::Later {
                out.push(Decision::Name { photo: n.photo, face: n.face, name: n.name.clone(), accept: *v == Verdict::Accept });
            }
        }
        for (r, (stars, v)) in self.offered.ratings.iter().zip(&self.ratings) {
            match v {
                Verdict::Later => {}
                Verdict::Accept => out.push(Decision::Rating { photo: r.photo, stars: Some(*stars) }),
                Verdict::Drop => out.push(Decision::Rating { photo: r.photo, stars: None }),
            }
        }
        let name = self.album_name.trim();
        if self.album && !name.is_empty() && !self.album_photos().is_empty() {
            out.push(Decision::Album { name: name.to_string(), at_least: self.at_least });
        }
        out
    }

    /// "Apply: 4 tags, 1 name, 2 ratings, an album of 7", or why there is nothing to apply.
    pub fn apply_label(&self) -> Option<String> {
        let accepted = |vs: &mut dyn Iterator<Item = Verdict>| vs.filter(|v| *v == Verdict::Accept).count();
        let dropped = self.decisions().iter().filter(|d| matches!(d, Decision::Tag { accept: false, .. } | Decision::Name { accept: false, .. } | Decision::Rating { stars: None, .. })).count();
        let mut parts = Vec::new();
        let mut count = |n: usize, one: &str, many: &str| {
            if n > 0 {
                parts.push(format!("{n} {}", if n == 1 { one } else { many }));
            }
        };
        count(accepted(&mut self.tags.iter().copied()), "tag", "tags");
        count(accepted(&mut self.names.iter().copied()), "name", "names");
        count(accepted(&mut self.ratings.iter().map(|(_, v)| *v)), "rating", "ratings");
        if self.decisions().iter().any(|d| matches!(d, Decision::Album { .. })) {
            parts.push(format!("an album of {}", self.album_photos().len()));
        }
        match (parts.is_empty(), dropped) {
            (true, 0) => None,
            (true, n) => Some(format!("Drop {n}")),
            (false, 0) => Some(format!("Apply: {}", parts.join(", "))),
            (false, n) => Some(format!("Apply: {}; drop {n}", parts.join(", "))),
        }
    }
}

/// The stars a review can give a photo: the average first, then what guests gave, each once.
pub fn star_options(offer: &RatingProposal) -> Vec<u8> {
    let mut out = vec![offer.rounded];
    for (_, stars) in &offer.by {
        if !out.contains(stars) {
            out.push(*stars);
        }
    }
    out
}

/// Stars as text: "★★★☆☆".
pub fn stars_text(stars: u8) -> String {
    let stars = usize::from(stars.min(5));
    format!("{}{}", "★".repeat(stars), "☆".repeat(5 - stars))
}

/// The names of the guests with these numbers: "Anna, Tom". A number nobody has (a guest
/// who was removed) is left out.
pub fn by_names(by: &[u32], guests: &[(u32, String)]) -> String {
    let names: Vec<&str> = by.iter().filter_map(|n| guests.iter().find(|(g, _)| g == n).map(|(_, name)| name.as_str())).collect();
    names.join(", ")
}

/// A rating's line: "★★★★☆ from Anna 5, Tom 4 (average 4.5)", and for a photo the owner
/// rated what stays.
pub fn rating_line(offer: &RatingProposal, guests: &[(u32, String)]) -> String {
    let each: Vec<String> = offer.by.iter().map(|(g, s)| format!("{} {s}", by_names(&[*g], guests))).collect();
    let said = format!("{} (average {:.1})", each.join(", "), offer.average);
    match offer.owner {
        0 => said,
        own => format!("{said}. You rated it {}; that stays.", stars_text(own)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chairphoto_core::review::state::{proposals, Action, Copy, FaceIn, PhotoIn, Remote};

    fn photo(uuid: &str) -> PhotoIn {
        PhotoIn { uuid: uuid.into(), ..Default::default() }
    }

    /// Four photos; the second has two faces and the owner's 3 stars. Anna, Tom and Mila
    /// are in the room.
    fn evening() -> Review {
        let mut second = photo("b");
        second.faces = vec![FaceIn { face: 7, rect: [0.1; 4], name: None }, FaceIn { face: 8, rect: [0.5; 4], name: None }];
        second.owner_stars = 3;
        let mut r = Review::new("Christmas", Allowed::ALL, TvMode::Owner, vec![photo("a"), second, photo("c"), photo("d")]);
        for _ in 0..3 {
            r.settle_next(Copy::Ready(1920, 1280));
        }
        for name in ["Anna", "Tom", "Mila"] {
            r.join(name, 1).unwrap();
        }
        let acts = [
            (1, Action::Pick { photo: 0, on: true }),
            (2, Action::Pick { photo: 0, on: true }),
            (3, Action::Pick { photo: 0, on: true }),
            (1, Action::Pick { photo: 2, on: true }),
            (1, Action::Look { photo: 2 }),
            (1, Action::Tag { photo: 0, text: "Lametta".into(), on: true }),
            (2, Action::Tag { photo: 0, text: "lametta".into(), on: true }),
            (3, Action::Tag { photo: 2, text: "Snow".into(), on: true }),
            (1, Action::Name { photo: 1, face: 7, name: "Jonas".into() }),
            (2, Action::Name { photo: 1, face: 7, name: "Lea".into() }),
            (3, Action::Name { photo: 1, face: 8, name: "Oma Ruth".into() }),
            (1, Action::Stars { photo: 0, stars: 5 }),
            (2, Action::Stars { photo: 0, stars: 2 }),
            (3, Action::Stars { photo: 1, stars: 5 }),
        ];
        for (guest, action) in acts {
            r.act(guest, action, 2).unwrap();
        }
        r
    }

    fn guests() -> Vec<(u32, String)> {
        vec![(1, "Anna".into()), (2, "Tom".into()), (3, "Mila".into())]
    }

    // ── Starting ──────────────────────────────────────────────────────────────

    #[test]
    fn the_form_starts_with_everything_allowed_for_two_hours_and_no_file_names() {
        let form = StartForm::default();
        assert_eq!((form.allowed, form.minutes, form.file_names, form.tv_mode), (Allowed::ALL, 120, false, TvMode::Owner));
        assert_eq!(form.minutes_label(), "2 hours");
        assert_eq!(form.title_or("27 December"), "27 December");
        assert_eq!(StartForm { title: "  Skiing ".into(), ..form }.title_or("x"), "Skiing");
    }

    #[test]
    fn the_time_limit_goes_around_its_choices() {
        let mut form = StartForm::default();
        let mut seen = vec![form.minutes_label()];
        for _ in 0..4 {
            form.next_minutes();
            seen.push(form.minutes_label());
        }
        assert_eq!(seen, ["2 hours", "4 hours", "8 hours", "30 minutes", "2 hours"]);
    }

    #[test]
    fn the_form_says_how_many_photos_are_shown_and_why_it_cannot_start() {
        let form = StartForm::default();
        assert_eq!(form.photos_line(1), "1 photo will be shown.");
        assert_eq!(form.photos_line(86), "86 photos will be shown.");
        assert!(form.photos_line(MAX_PHOTOS + 12).starts_with("Only the first 300 of 312"));
        assert_eq!(form.blocked(86, 1), None);
        assert!(form.blocked(0, 1).unwrap().contains("Select"));
        assert!(form.blocked(86, 0).unwrap().contains("no home network"));
    }

    #[test]
    fn the_notice_says_what_is_not_protected() {
        let notice = start_notice("192.168.178.x").join(" ");
        for said in ["192.168.178.x", "no password", "plain HTTP", "remove a guest", "never the originals", "until you accept", "the TV's address", "without joining", "private tag"] {
            assert!(notice.contains(said), "{said}");
        }
    }

    #[test]
    fn durations_read_like_a_person_says_them() {
        assert_eq!([0, 59, 60, 300, 3600, 6120, 7200].map(duration_words), ["under a minute", "under a minute", "1 minute", "5 minutes", "1 hour", "1 h 42 min", "2 hours"]);
    }

    // ── The room ──────────────────────────────────────────────────────────────

    #[test]
    fn the_room_lists_guests_and_photos_by_how_many_chose_them() {
        let r = evening();
        let room = room(&r);
        assert_eq!(room.headline, "Review is open · 3 in the room");
        assert_eq!(room.tv, "The TV shows the QR code.");
        assert_eq!(room.copies.as_deref(), Some("3 of 4 copies made"));
        assert_eq!(room.guests[0], GuestLine { number: 1, name: "Anna".into(), doing: "looking at photo 3".into(), picks: 2 });
        assert_eq!(room.guests[1].doing, "has not looked yet");
        assert_eq!(room.tiers, [
            Tier { heading: "All 3 chose".into(), photos: vec![0] },
            Tier { heading: "One chose".into(), photos: vec![2] },
            Tier { heading: "Nobody yet".into(), photos: vec![1, 3] },
        ]);
    }

    #[test]
    fn the_room_follows_the_tv_and_leaves_removed_guests_out() {
        let mut r = evening();
        r.settle_next(Copy::Missing);
        r.remote(Remote::Show(2));
        r.remove(2).unwrap();
        let shown = room(&r);
        assert_eq!(shown.tv, "The TV shows photo 3 of 4.");
        assert_eq!(shown.copies, None);
        assert_eq!(shown.guests.iter().map(|g| g.number).collect::<Vec<_>>(), [1, 3]);
        assert_eq!(shown.tiers[0], Tier { heading: "All 2 chose".into(), photos: vec![0] });
        r.remote(Remote::Results);
        assert_eq!(room(&r).tv, "The TV shows the results.");
    }

    #[test]
    fn an_empty_room_is_one_tier() {
        let r = Review::new("x", Allowed::ALL, TvMode::Owner, vec![photo("a"), photo("b")]);
        let shown = room(&r);
        assert_eq!(shown.headline, "Review is open · 0 in the room");
        assert_eq!(shown.tiers, [Tier { heading: "Nobody yet".into(), photos: vec![0, 1] }]);
    }

    // ── Afterwards ────────────────────────────────────────────────────────────

    fn choices() -> Choices {
        Choices::new(proposals(&evening().record()), "Christmas")
    }

    #[test]
    fn nothing_is_decided_until_the_owner_decides() {
        let c = choices();
        assert_eq!((c.offered.tags.len(), c.offered.names.len(), c.offered.ratings.len()), (2, 3, 2));
        assert_eq!(c.decisions(), []);
        assert_eq!(c.apply_label(), None);
        assert_eq!(c.album_name, "Christmas: picks");
    }

    #[test]
    fn accepted_and_dropped_rows_become_decisions_and_the_rest_waits() {
        let mut c = choices();
        c.set_tag(0, Verdict::Accept);
        c.set_tag(1, Verdict::Drop);
        c.set_tag(99, Verdict::Accept);
        assert_eq!(c.decisions(), [
            Decision::Tag { photo: 0, text: "Lametta".into(), accept: true },
            Decision::Tag { photo: 2, text: "Snow".into(), accept: false },
        ]);
        assert_eq!(c.apply_label().as_deref(), Some("Apply: 1 tag; drop 1"));
    }

    #[test]
    fn a_face_gets_one_name() {
        let mut c = choices();
        assert_eq!(c.offered.names.iter().map(|n| (n.face, n.name.as_str())).collect::<Vec<_>>(), [(7, "Jonas"), (7, "Lea"), (8, "Oma Ruth")]);
        c.set_name(1, Verdict::Accept);
        assert_eq!(c.names, [Verdict::Drop, Verdict::Accept, Verdict::Later], "accepting Lea drops Jonas for that face");
        c.set_name(0, Verdict::Accept);
        assert_eq!(c.names, [Verdict::Accept, Verdict::Drop, Verdict::Later]);
    }

    #[test]
    fn a_photo_the_owner_rated_keeps_its_rating() {
        let mut c = choices();
        assert_eq!(c.offered.ratings.iter().map(|r| (r.photo, r.owner)).collect::<Vec<_>>(), [(0, 0), (1, 3)]);
        c.set_rating(1, Verdict::Accept);
        assert_eq!(c.ratings[1].1, Verdict::Later, "refused");
        c.set_rating(1, Verdict::Drop);
        c.set_rating(0, Verdict::Accept);
        assert_eq!(c.decisions(), [Decision::Rating { photo: 0, stars: Some(4) }, Decision::Rating { photo: 1, stars: None }]);
        assert!(rating_line(&c.offered.ratings[1], &guests()).ends_with("You rated it ★★★☆☆; that stays."));
        assert_eq!(rating_line(&c.offered.ratings[0], &guests()), "Anna 5, Tom 2 (average 3.5)");
    }

    #[test]
    fn the_stars_to_give_are_the_average_or_one_guests() {
        let mut c = choices();
        assert_eq!(star_options(&c.offered.ratings[0]), [4, 5, 2], "average 3.5 rounds to 4; Anna gave 5, Tom 2");
        c.next_stars(0);
        assert_eq!(c.ratings[0].0, 5);
        c.next_stars(0);
        c.next_stars(0);
        assert_eq!(c.ratings[0].0, 4);
        c.set_rating(0, Verdict::Accept);
        c.next_stars(0);
        assert_eq!(c.decisions(), [Decision::Rating { photo: 0, stars: Some(5) }]);
        for stars in star_options(&c.offered.ratings[0]) {
            assert!(c.offered.ratings[0].offers(stars));
        }
    }

    #[test]
    fn accepting_the_rest_leaves_what_needs_a_choice() {
        let mut c = choices();
        c.set_tag(1, Verdict::Drop);
        c.accept_rest();
        assert_eq!(c.tags, [Verdict::Accept, Verdict::Drop], "what was decided stays");
        assert_eq!(c.names, [Verdict::Later, Verdict::Later, Verdict::Accept], "two names for one face: the owner chooses");
        assert_eq!(c.ratings.iter().map(|(_, v)| *v).collect::<Vec<_>>(), [Verdict::Accept, Verdict::Later], "the owner's own rating stays");
        assert_eq!(c.apply_label().as_deref(), Some("Apply: 1 tag, 1 name, 1 rating; drop 1"));
        c.drop_rest();
        assert!(!c.tags.iter().chain(&c.names).any(|v| *v == Verdict::Later));
        assert_eq!(c.ratings[1].1, Verdict::Drop);
    }

    #[test]
    fn the_album_holds_the_photos_enough_guests_picked() {
        let mut c = choices();
        assert_eq!((c.most_picks(), c.album_photos()), (3, vec![0, 2]));
        c.album = true;
        assert_eq!(c.decisions(), [Decision::Album { name: "Christmas: picks".into(), at_least: 1 }]);
        assert_eq!(c.apply_label().as_deref(), Some("Apply: an album of 2"));
        c.next_at_least();
        c.next_at_least();
        assert_eq!((c.at_least, c.album_photos()), (3, vec![0]));
        c.next_at_least();
        assert_eq!(c.at_least, 1, "around");
        c.album_name = "  ".into();
        assert_eq!(c.decisions(), [], "an album needs a name");
    }

    #[test]
    fn nothing_picked_is_no_album() {
        let mut c = Choices::new(Proposals::default(), "x");
        c.album = true;
        c.next_at_least();
        assert_eq!((c.at_least, c.decisions().len(), c.apply_label()), (1, 0, None));
    }

    #[test]
    fn words_for_who_and_how_many_stars() {
        assert_eq!(by_names(&[1, 3], &guests()), "Anna, Mila");
        assert_eq!(by_names(&[9], &guests()), "", "a removed guest has no name here");
        assert_eq!([0, 3, 5, 9].map(stars_text), ["☆☆☆☆☆", "★★★☆☆", "★★★★★", "★★★★★"]);
    }
}

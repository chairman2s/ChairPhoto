//! What the tapped photos have in common, in plain words, read from the catalog: who is in
//! them, when and where they were taken, their tags and the camera.
//!
//! A fact is never guessed from the look of a picture. It is offered only when most taps carry
//! it and it says something: what is true of half the library is no news. A fact changes the
//! search only once the person says it is so ([`Condition`]); the measurement in
//! `docs/find-by-pointing.md` found nothing to gain from using it before that.

use std::collections::HashMap;

/// The day a photo was taken, on the camera's own clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Day {
    pub year: i16,
    pub month: u8,
    pub day: u8,
}

impl Day {
    /// From the catalog's `capture_time` ("2019-08-17T20:41:03"). `None` for anything else,
    /// and for the zero date a camera with no clock set writes.
    pub fn parse(time: &str) -> Option<Day> {
        let part = |range: std::ops::Range<usize>| time.get(range)?.parse::<u16>().ok();
        let (year, month, day) = (part(0..4)?, part(5..7)?, part(8..10)?);
        let real = (1800..=9999).contains(&year) && (1..=12).contains(&month) && (1..=31).contains(&day);
        real.then_some(Day { year: year as i16, month: month as u8, day: day as u8 })
    }
}

/// A tag as the search knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagName {
    pub id: i64,
    pub name: String,
    /// The tag names a person: faces were matched to it.
    pub person: bool,
}

/// What the catalog knows about one photo.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Detail {
    pub taken: Option<Day>,
    /// Latitude and longitude, in degrees.
    pub spot: Option<(f32, f32)>,
    /// The town written into the photo's own fields.
    pub town: Option<u32>,
    pub camera: Option<u32>,
    /// Places in [`Details::tags`]; the tags above a tag are in the list too.
    pub tags: Vec<u32>,
}

/// What the catalog knows about every photo of the search, by row.
#[derive(Debug, Default)]
pub struct Details {
    pub photos: Vec<Detail>,
    pub tags: Vec<TagName>,
    pub towns: Vec<String>,
    pub cameras: Vec<String>,
}

/// Something that is true of a photo or not.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Fact {
    /// A place in [`Details::tags`].
    Tag(u32),
    Day(Day),
    /// First and last year, both included.
    Years(i16, i16),
    /// First and last month, both included; November to February is `(11, 2)`.
    Months(u8, u8),
    Town(u32),
    /// Within [`NEAR_KM`] of here.
    Near(f32, f32),
    Camera(u32),
}

/// How far from the taps' middle a photo still counts as taken there.
pub const NEAR_KM: f32 = 20.0;

/// A fact the person has spoken about: `so` = it must hold; not `so` = it must not.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Condition {
    pub fact: Fact,
    pub so: bool,
}

/// A fact most taps carry: `with` of the `of` taps that could tell.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shared {
    pub fact: Fact,
    pub with: usize,
    pub of: usize,
}

/// The share of the taps a fact must hold for.
const MOST: f32 = 0.7;
/// A fact is news when it is at least this many times rarer in the library than in the taps.
const NEWS: f32 = 2.5;
/// The most facts of tags and people offered at once.
const TAG_FACTS: usize = 4;

impl Details {
    /// Whether `fact` holds for the photo at `row`; `None` when the catalog cannot tell (no
    /// date, no position).
    pub fn holds(&self, fact: &Fact, row: usize) -> Option<bool> {
        let photo = self.photos.get(row)?;
        match *fact {
            Fact::Tag(tag) => Some(photo.tags.contains(&tag)),
            Fact::Day(day) => photo.taken.map(|t| t == day),
            Fact::Years(first, last) => photo.taken.map(|t| (first..=last).contains(&t.year)),
            Fact::Months(first, last) => photo.taken.map(|t| within_months(first, last, t.month)),
            Fact::Town(town) => photo.town.map(|t| t == town),
            Fact::Near(lat, lon) => photo.spot.map(|s| km_between(s, (lat, lon)) <= NEAR_KM),
            Fact::Camera(camera) => photo.camera.map(|c| c == camera),
        }
    }

    /// Whether the photo at `row` agrees with everything the person said. A photo the catalog
    /// cannot tell about agrees with no "it is so" and with every "it is not".
    pub fn allows(&self, conditions: &[Condition], row: usize) -> bool {
        conditions.iter().all(|c| self.holds(&c.fact, row).unwrap_or(false) == c.so)
    }

    /// What most of `taps` have in common, people first, then time, place, tags and camera.
    pub fn shared(&self, taps: &[usize]) -> Vec<Shared> {
        let mut found = Vec::new();
        if taps.is_empty() {
            return found;
        }
        let days: Vec<Day> = taps.iter().filter_map(|&t| self.photos[t].taken).collect();
        let enough = |with: usize, of: usize| of * 2 > taps.len() && with as f32 >= MOST * of as f32;

        found.extend(self.shared_tags(taps));
        if let Some((day, with)) = commonest(days.iter().copied()).filter(|&(_, n)| n > 1 && enough(n, days.len())) {
            found.push(Shared { fact: Fact::Day(day), with, of: days.len() });
        }
        if let Some((first, last, with)) = months_around(&days).filter(|m| enough(m.2, days.len())) {
            found.push(Shared { fact: Fact::Months(first, last), with, of: days.len() });
        }
        if let Some((first, last, with)) = self.years_around(&days).filter(|y| enough(y.2, days.len())) {
            found.push(Shared { fact: Fact::Years(first, last), with, of: days.len() });
        }
        let towns: Vec<u32> = taps.iter().filter_map(|&t| self.photos[t].town).collect();
        let town = commonest(towns.iter().copied()).filter(|&(_, n)| enough(n, towns.len()));
        let spots: Vec<(f32, f32)> = taps.iter().filter_map(|&t| self.photos[t].spot).collect();
        if let Some((town, with)) = town {
            found.push(Shared { fact: Fact::Town(town), with, of: towns.len() });
        } else if let Some((spot, with)) = middle(&spots).filter(|m| enough(m.1, spots.len())) {
            found.push(Shared { fact: Fact::Near(spot.0, spot.1), with, of: spots.len() });
        }
        let cameras: Vec<u32> = taps.iter().filter_map(|&t| self.photos[t].camera).collect();
        if let Some((camera, with)) = commonest(cameras.iter().copied()).filter(|&(_, n)| enough(n, cameras.len())) {
            found.push(Shared { fact: Fact::Camera(camera), with, of: cameras.len() });
        }
        found.retain(|s| matches!(s.fact, Fact::Tag(_)) || self.is_news(s));
        found.sort_by_key(|s| match s.fact {
            Fact::Tag(t) if self.tags[t as usize].person => 0,
            Fact::Day(_) => 1,
            Fact::Months(..) => 2,
            Fact::Years(..) => 3,
            Fact::Town(_) | Fact::Near(..) => 4,
            Fact::Tag(_) => 5,
            Fact::Camera(_) => 6,
        });
        found
    }

    /// The people, tags and towns worth asking about among `possible`, with how many carry
    /// each: people first, then those that split them best. One on nearly none or nearly all
    /// of them would settle nothing.
    pub fn telling_facts(&self, possible: &[u32], most: usize) -> Vec<(Fact, usize)> {
        let (mut tags, mut towns) = (vec![0usize; self.tags.len()], vec![0usize; self.towns.len()]);
        for photo in possible.iter().map(|&row| &self.photos[row as usize]) {
            photo.tags.iter().for_each(|&t| tags[t as usize] += 1);
            photo.town.iter().for_each(|&t| towns[t as usize] += 1);
        }
        let all = possible.len();
        let tags = (0u32..).zip(tags).map(|(t, n)| (Fact::Tag(t), n));
        let towns = (0u32..).zip(towns).map(|(t, n)| (Fact::Town(t), n));
        let mut facts: Vec<(Fact, usize)> =
            tags.chain(towns).filter(|&(_, n)| n >= 3 && n * 100 >= all && n * 10 <= all * 7).collect();
        let person = |f: &(Fact, usize)| matches!(f.0, Fact::Tag(t) if self.tags[t as usize].person);
        // Stable: equally good ones keep the catalog's order.
        facts.sort_by_key(|f| (!person(f), (2 * f.1).abs_diff(all)));
        let facts = self.apart(facts, possible, 2 * most, |f| f.0);
        // Half the places at most go to people, so that a library full of faces still asks
        // about places and things.
        let people = facts.iter().filter(|f| person(f)).count();
        let others = (facts.len() - people).min(most / 2);
        let keep = people.min(most - others);
        facts.into_iter().enumerate().filter(|&(i, _)| i < keep || i >= people).map(|f| f.1).take(most).collect()
    }

    /// The first `most` of `facts` that are not the same thing said twice: one whose photos are
    /// mostly those of an earlier one ("road", "route", "highway") is left out. Judged on some
    /// thousand of `rows`.
    fn apart<T>(&self, facts: Vec<T>, rows: &[u32], most: usize, fact: impl Fn(&T) -> Fact) -> Vec<T> {
        const LOOKED_AT: usize = 2000;
        const TRIED: usize = 60;
        let rows: Vec<usize> = rows.iter().step_by(rows.len().div_ceil(LOOKED_AT).max(1)).map(|&r| r as usize).collect();
        let mut kept: Vec<(T, Vec<bool>)> = Vec::new();
        for f in facts.into_iter().take(TRIED) {
            let on: Vec<bool> = rows.iter().map(|&r| self.holds(&fact(&f), r) == Some(true)).collect();
            let same = |other: &[bool]| {
                let count = |both: fn(bool, bool) -> bool| on.iter().zip(other).filter(|&(&a, &b)| both(a, b)).count();
                let (and, or) = (count(|a, b| a && b), count(|a, b| a || b));
                or > 0 && and * 5 >= or * 3
            };
            if !kept.iter().any(|(_, other)| same(other)) {
                kept.push((f, on));
            }
            if kept.len() == most {
                break;
            }
        }
        kept.into_iter().map(|k| k.0).collect()
    }

    /// Rare enough in the library to tell something: one pass over it per fact.
    fn is_news(&self, shared: &Shared) -> bool {
        let known = (0..self.photos.len()).filter_map(|row| self.holds(&shared.fact, row));
        let (with, of) = known.fold((0usize, 0usize), |(w, n), yes| (w + yes as usize, n + 1));
        NEWS * with as f32 / of.max(1) as f32 <= shared.with as f32 / shared.of as f32
    }

    fn shared_tags(&self, taps: &[usize]) -> Vec<Shared> {
        let mut counts: HashMap<u32, usize> = HashMap::new();
        for &t in taps {
            for &tag in &self.photos[t].tags {
                *counts.entry(tag).or_default() += 1;
            }
        }
        let most: Vec<(u32, usize)> = counts.into_iter().filter(|&(_, n)| n as f32 >= MOST * taps.len() as f32).collect();
        let mut library = vec![0usize; most.len()];
        for photo in &self.photos {
            for (n, (tag, _)) in library.iter_mut().zip(&most) {
                *n += photo.tags.contains(tag) as usize;
            }
        }
        let mut news: Vec<(f32, u32, usize)> = most
            .iter()
            .zip(&library)
            .map(|(&(tag, with), &all)| ((with as f32 / taps.len() as f32) / (all.max(1) as f32 / self.photos.len() as f32), tag, with))
            .filter(|n| n.0 >= NEWS)
            .collect();
        let person = |tag: u32| self.tags[tag as usize].person;
        news.sort_by(|a, b| person(b.1).cmp(&person(a.1)).then(b.2.cmp(&a.2)).then(b.0.total_cmp(&a.0)).then(a.1.cmp(&b.1)));
        let everywhere: Vec<u32> = (0..self.photos.len() as u32).collect();
        let news = self.apart(news, &everywhere, TAG_FACTS, |n| Fact::Tag(n.1));
        news.into_iter().map(|(_, tag, with)| Shared { fact: Fact::Tag(tag), with, of: taps.len() }).collect()
    }

    /// The shortest run of years that holds most of `days`, padded by nothing: what the taps
    /// say, not what they suggest.
    fn years_around(&self, days: &[Day]) -> Option<(i16, i16, usize)> {
        let mut years: Vec<i16> = days.iter().map(|d| d.year).collect();
        years.sort_unstable();
        let need = ((MOST * years.len() as f32).ceil() as usize).max(1);
        let first = (0..=years.len().checked_sub(need)?).min_by_key(|&i| years[i + need - 1] - years[i])?;
        let (from, to) = (years[first], years[first + need - 1]);
        Some((from, to, years.iter().filter(|y| (from..=to).contains(y)).count()))
    }

    /// The fact in words: "Mila", "17 August 2019", "June to September", "2018 to 2020".
    pub fn words(&self, fact: &Fact) -> String {
        match *fact {
            Fact::Tag(t) => self.tags[t as usize].name.clone(),
            Fact::Day(d) => format!("{} {} {}", d.day, month_name(d.month), d.year),
            Fact::Years(a, b) if a == b => a.to_string(),
            Fact::Years(a, b) => format!("{a} to {b}"),
            Fact::Months(a, b) if a == b => month_name(a).into(),
            Fact::Months(a, b) => format!("{} to {}", month_name(a), month_name(b)),
            Fact::Town(t) => self.towns[t as usize].clone(),
            Fact::Near(..) => format!("Within {NEAR_KM} km of these"),
            Fact::Camera(c) => self.cameras[c as usize].clone(),
        }
    }
}

pub fn month_name(month: u8) -> &'static str {
    const NAMES: [&str; 12] = [
        "January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November",
        "December",
    ];
    NAMES[(month.clamp(1, 12) - 1) as usize]
}

fn within_months(first: u8, last: u8, month: u8) -> bool {
    if first <= last {
        (first..=last).contains(&month)
    } else {
        month >= first || month <= last
    }
}

/// The shortest run of months, around the turn of the year if need be, that holds most of
/// `days`; at most five months long, since half a year is no season.
fn months_around(days: &[Day]) -> Option<(u8, u8, usize)> {
    let need = ((MOST * days.len() as f32).ceil() as usize).max(1);
    (0..5u8)
        .flat_map(|longer| (1..=12u8).map(move |first| (first, (first - 1 + longer) % 12 + 1)))
        .map(|(first, last)| (first, last, days.iter().filter(|d| within_months(first, last, d.month)).count()))
        .find(|&(_, _, n)| n >= need && n > 0)
}

/// The spot with the most of `spots` near it.
fn middle(spots: &[(f32, f32)]) -> Option<((f32, f32), usize)> {
    let near = |s: (f32, f32)| spots.iter().filter(|&&o| km_between(s, o) <= NEAR_KM).count();
    let mut best: Option<((f32, f32), usize)> = None;
    for &s in spots {
        let n = near(s);
        if best.map_or(true, |b| n > b.1) {
            best = Some((s, n));
        }
    }
    best
}

fn commonest<T: Copy + Ord + std::hash::Hash>(items: impl Iterator<Item = T>) -> Option<(T, usize)> {
    let mut counts: HashMap<T, usize> = HashMap::new();
    items.for_each(|i| *counts.entry(i).or_default() += 1);
    counts.into_iter().max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
}

/// Great-circle distance.
fn km_between(a: (f32, f32), b: (f32, f32)) -> f32 {
    let (lat_a, lat_b) = (a.0.to_radians(), b.0.to_radians());
    let (dy, dx) = ((lat_b - lat_a) / 2.0, (b.1 - a.1).to_radians() / 2.0);
    let h = dy.sin().powi(2) + lat_a.cos() * lat_b.cos() * dx.sin().powi(2);
    2.0 * 6371.0 * h.clamp(0.0, 1.0).sqrt().asin()
}

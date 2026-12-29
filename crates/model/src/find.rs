//! One "Find by pointing" search as the person sees it (docs/find-by-pointing.md): the trail
//! of rounds, what is tapped and crossed out, and what they said about the photo.
//!
//! The arithmetic runs elsewhere. Every change that needs some returns a [`Job`]; the caller
//! runs it on a worker and hands the [`Done`] back to [`Session::land`], which takes only the
//! newest: an answer overtaken by another tap, a step back or a new search changes nothing.
//!
//! Photos are rows of the [`Pool`] the search began on, never photo ids. A session lives and
//! dies with its pool.

use chairphoto_core::find::facts::{Condition, Details, Fact, Shared};
use chairphoto_core::find::rounds::{Answer, Outlook, Pool, Round, Start, Terms};
use chairphoto_core::find::search::SHOWN;
use std::collections::BTreeMap;

/// The two sizes of a round.
pub const FEW: usize = SHOWN;
pub const MANY: usize = 2 * SHOWN;

/// The taps the common facts are read from: the last ones, since the first round's are only
/// roughly like the photo.
const RECENT_TAPS: usize = 6;
/// The most photos marked closer, and the most crossed out, at a time: what was measured, and
/// more of them say little that the first ones did not.
pub const MOST_MARKS: usize = 3;
/// The most facts asked about at once.
const ASKED: usize = 6;

/// What the person said about one photo on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    Closer,
    /// The wrong kind of picture.
    Wrong,
}

/// One round of the trail.
#[derive(Clone)]
pub struct Step {
    pub round: Round,
    /// By place in `round.shown`.
    pub marks: BTreeMap<usize, Mark>,
    /// Answered with "none of these is close".
    pub none: bool,
}

impl Step {
    fn rows(&self, mark: Mark) -> Vec<usize> {
        self.marks.iter().filter(|m| *m.1 == mark).map(|m| self.round.shown[*m.0]).collect()
    }
}

#[derive(Clone)]
enum Task {
    First(Start),
    Next(Round, Answer),
    Again(Round),
    Look(Round),
}

/// Arithmetic for a worker.
pub struct Job {
    token: u64,
    task: Task,
    terms: Terms,
    taps: Vec<usize>,
}

/// What came of a [`Job`].
pub struct Done {
    token: u64,
    news: News,
    left: Left,
    shared: Vec<Shared>,
    /// Facts worth asking about, with how many possible photos carry each.
    ask: Vec<(Fact, usize)>,
}

enum News {
    /// Another round; `again`: in the place of the one on screen.
    Dealt { round: Round, again: bool },
    /// The round on screen stays and this is what is still possible. `None`: there is none.
    Same(Option<Outlook>),
}

/// Whether there is something left to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Left {
    Some,
    /// Every photo that agrees with what was said has been on screen.
    Seen,
    /// No photo agrees with everything that was said.
    NoneFits,
}

impl Job {
    /// Some tens of milliseconds on every core: never on the UI thread.
    pub fn run(self, pool: &Pool) -> Done {
        let conditions = &self.terms.conditions;
        let (round, again, now) = match &self.task {
            Task::First(start) => (pool.first(*start, &self.terms), false, None),
            Task::Next(now, answer) => (pool.next(now, answer, &self.terms), false, Some(now)),
            Task::Again(now) => (pool.again(now, &self.terms), true, Some(now)),
            Task::Look(now) => (None, false, Some(now)),
        };
        let news = match round {
            Some(round) => News::Dealt { round, again },
            None => News::Same(now.map(|now| pool.outlook(now, conditions))),
        };
        let possible = match &news {
            News::Dealt { round, .. } => &round.outlook.possible[..],
            News::Same(outlook) => outlook.as_ref().map_or(&[][..], |o| &o.possible[..]),
        };
        let more = !possible.is_empty() && (matches!(self.task, Task::Look(_)) || matches!(news, News::Dealt { .. }));
        let left = match more {
            true => Left::Some,
            false if pool.any_fits(conditions) => Left::Seen,
            false => Left::NoneFits,
        };
        let ask = pool.details.telling_facts(possible, ASKED);
        Done { token: self.token, news, left, shared: pool.shared(&self.taps), ask }
    }
}

/// A search under way.
#[derive(Clone)]
pub struct Session {
    trail: Vec<Step>,
    conditions: Vec<Condition>,
    shared: Vec<Shared>,
    ask: Vec<(Fact, usize)>,
    tiles: usize,
    seed: u64,
    token: u64,
    /// The new round that is being worked out.
    dealing: Option<Task>,
    left: Left,
    found: Option<usize>,
}

impl Session {
    /// A search from `start`, and the job for its first round. `seed` picks among equally
    /// good first rounds: another one shows other photos.
    pub fn begin(start: Start, tiles: usize, conditions: Vec<Condition>, seed: u64) -> (Session, Job) {
        let mut session = Session {
            trail: vec![],
            conditions,
            shared: vec![],
            ask: vec![],
            tiles,
            seed,
            token: 0,
            dealing: None,
            left: Left::Some,
            found: None,
        };
        let job = session.job(Task::First(start));
        (session, job)
    }

    fn job(&mut self, task: Task) -> Job {
        self.token += 1;
        // Each round its own seed, the same one when it is worked out again: what is said and
        // taken back leaves the photos that were there.
        let place = self.trail.len() - matches!(task, Task::Again(_)) as usize;
        let seed = self.seed.wrapping_add(place as u64);
        self.dealing = (!matches!(task, Task::Look(_))).then(|| task.clone());
        let terms = Terms { conditions: self.conditions.clone(), tiles: self.tiles, seed };
        Job { token: self.token, task, terms, taps: self.recent_taps() }
    }

    fn recent_taps(&self) -> Vec<usize> {
        let mut taps: Vec<usize> = self.trail.iter().flat_map(|s| s.rows(Mark::Closer)).collect();
        taps.drain(..taps.len().saturating_sub(RECENT_TAPS));
        taps
    }

    /// Take in what a job found; `false` when something newer has been asked since.
    pub fn land(&mut self, done: Done) -> bool {
        if done.token != self.token {
            return false;
        }
        self.dealing = None;
        self.left = done.left;
        self.shared = done.shared;
        self.ask = done.ask;
        match done.news {
            News::Dealt { round, again } => {
                if again {
                    self.trail.pop();
                }
                self.trail.push(Step { round, marks: BTreeMap::new(), none: false });
            }
            News::Same(outlook) => {
                if let (Some(now), Some(outlook)) = (self.trail.last_mut(), outlook) {
                    now.round.outlook = outlook;
                    // Nothing came after it, so it is not answered yet.
                    now.none = false;
                }
            }
        }
        true
    }

    // --- what is on screen ---------------------------------------------------------------

    pub fn trail(&self) -> &[Step] {
        &self.trail
    }

    /// The round on screen; `None` until the first one lands.
    pub fn now(&self) -> Option<&Step> {
        self.trail.last()
    }

    pub fn dealing(&self) -> bool {
        self.dealing.is_some()
    }

    pub fn left(&self) -> Left {
        self.left
    }

    pub fn tiles(&self) -> usize {
        self.tiles
    }

    pub fn conditions(&self) -> &[Condition] {
        &self.conditions
    }

    /// The facts most taps carry that the person has not spoken about.
    pub fn open_facts(&self) -> impl Iterator<Item = &Shared> {
        self.shared.iter().filter(|s| !self.conditions.iter().any(|c| c.fact == s.fact))
    }

    /// Facts worth asking about, but for those already said or offered by the taps.
    pub fn questions(&self) -> impl Iterator<Item = (Fact, usize)> + '_ {
        let said = |f: &Fact| self.conditions.iter().any(|c| c.fact == *f) || self.shared.iter().any(|s| s.fact == *f);
        self.ask.iter().copied().filter(move |q| !said(&q.0))
    }

    /// The photo the person recognised, as a row.
    pub fn found(&self) -> Option<usize> {
        self.found
    }

    /// Whether as many photos carry `mark` as may.
    pub fn is_full(&self, mark: Mark) -> bool {
        self.now().is_some_and(|s| s.marks.values().filter(|m| **m == mark).count() >= MOST_MARKS)
    }

    /// Whether there are photos to show after the round on screen.
    pub fn can_say_none(&self) -> bool {
        self.dealing.is_none() && self.left == Left::Some && self.now().is_some()
    }

    /// Whether the round on screen can be answered with what is marked on it.
    pub fn can_go_on(&self) -> bool {
        self.can_say_none() && self.now().is_some_and(|s| !s.marks.is_empty())
    }

    pub fn taps(&self) -> usize {
        self.trail.iter().map(|s| s.marks.len()).sum()
    }

    // --- what the person does ------------------------------------------------------------

    /// Mark the photo in place `tile`, or take the same mark off again. Nothing happens when
    /// [`MOST_MARKS`] others carry that mark.
    pub fn mark(&mut self, tile: usize, mark: Mark) -> Option<Job> {
        if self.dealing.is_some() || self.left == Left::NoneFits {
            return None;
        }
        let full = self.is_full(mark);
        let step = self.trail.last_mut().filter(|s| tile < s.round.shown.len())?;
        if step.marks.get(&tile) == Some(&mark) {
            step.marks.remove(&tile);
        } else if full {
            return None;
        } else {
            step.marks.insert(tile, mark);
        }
        self.found = None;
        Some(self.look())
    }

    fn look(&mut self) -> Job {
        let round = self.trail.last().expect("a round is on screen").round.clone();
        self.job(Task::Look(round))
    }

    /// The next round, closer to the photos marked closer. `None` with nothing marked: what
    /// that means is [`Session::none_close`]'s to say.
    pub fn go_on(&mut self) -> Option<Job> {
        if !self.can_go_on() {
            return None;
        }
        self.answer()
    }

    /// The next round after "none of these is close"; marks of the wrong kind still count.
    pub fn none_close(&mut self) -> Option<Job> {
        if !self.can_say_none() {
            return None;
        }
        let step = self.trail.last_mut()?;
        step.none = true;
        step.marks.retain(|_, m| *m == Mark::Wrong);
        self.answer()
    }

    fn answer(&mut self) -> Option<Job> {
        let step = self.trail.last()?;
        let answer = Answer { closer: step.rows(Mark::Closer), wrong: step.rows(Mark::Wrong), none: step.none };
        let round = step.round.clone();
        self.found = None;
        Some(self.job(Task::Next(round, answer)))
    }

    /// Back to round `at` of the trail, its marks as they were, to answer it differently.
    pub fn step_back_to(&mut self, at: usize) -> Option<Job> {
        if at + 1 >= self.trail.len() {
            return None;
        }
        self.trail.truncate(at + 1);
        self.trail[at].none = false;
        self.found = None;
        Some(self.look())
    }

    pub fn step_back(&mut self) -> Option<Job> {
        self.step_back_to(self.trail.len().checked_sub(2)?)
    }

    /// Say that `fact` is so, or not so. Saying the same again takes it back.
    pub fn say(&mut self, fact: Fact, so: bool) -> Option<Job> {
        let said = Condition { fact, so };
        if self.conditions.contains(&said) {
            return self.forget(&fact);
        }
        // One span of years and one of months: a new one replaces the old.
        let same_kind = |c: &Condition| match (c.fact, fact) {
            (Fact::Years(..), Fact::Years(..)) | (Fact::Months(..), Fact::Months(..)) => c.so && so,
            _ => false,
        };
        self.conditions.retain(|c| c.fact != fact && !same_kind(c));
        self.conditions.push(said);
        self.said()
    }

    /// Take back what was said about `fact`.
    pub fn forget(&mut self, fact: &Fact) -> Option<Job> {
        self.conditions.retain(|c| c.fact != *fact);
        self.said()
    }

    /// A round on its way is worked out anew, from the same answer. Else, with nothing marked
    /// yet, the round on screen is dealt again to fit; with marks it stays, and the next one
    /// fits.
    fn said(&mut self) -> Option<Job> {
        if let Some(task) = self.dealing.clone() {
            return Some(self.job(task));
        }
        let step = self.trail.last()?;
        let round = step.round.clone();
        let task = if step.marks.is_empty() { Task::Again(round) } else { Task::Look(round) };
        Some(self.job(task))
    }

    /// The photo was taken in `year`: see [`stretch`] for how two clicks give a span.
    pub fn pick_year(&mut self, year: i16) -> Option<Job> {
        let now = self.conditions.iter().find_map(|c| match c.fact {
            Fact::Years(a, b) if c.so => Some((a, b)),
            _ => None,
        });
        match (now, stretch(now, year)) {
            (Some((a, b)), None) => self.forget(&Fact::Years(a, b)),
            (_, Some((a, b))) => self.say(Fact::Years(a, b), true),
            (None, None) => None,
        }
    }

    /// The photo was taken in `month` (1 to 12), of whatever year.
    pub fn pick_month(&mut self, month: u8) -> Option<Job> {
        let now = self.conditions.iter().find_map(|c| match c.fact {
            Fact::Months(a, b) if c.so => Some((a, b)),
            _ => None,
        });
        match (now, stretch_months(now, month)) {
            (Some((a, b)), None) => self.forget(&Fact::Months(a, b)),
            (_, Some((a, b))) => self.say(Fact::Months(a, b), true),
            (None, None) => None,
        }
    }

    /// Show `tiles` photos a round. The round on screen changes at once unless it is marked.
    pub fn set_tiles(&mut self, tiles: usize) -> Option<Job> {
        if tiles == self.tiles {
            return None;
        }
        self.tiles = tiles;
        self.said()
    }

    /// That is the one.
    pub fn found_at(&mut self, tile: usize) -> bool {
        let row = self.now().filter(|_| self.dealing.is_none()).and_then(|s| s.round.shown.get(tile).copied());
        self.found = row.or(self.found);
        row.is_some()
    }

    /// It cannot be opened after all.
    pub fn not_found(&mut self) {
        self.found = None;
    }
}

/// A span after a click on `at`: the first click takes that one, a click outside stretches
/// the span to it, one inside narrows it to that one, and one on the only one clears it.
fn stretch(now: Option<(i16, i16)>, at: i16) -> Option<(i16, i16)> {
    match now {
        None => Some((at, at)),
        Some((a, b)) if a == b && a == at => None,
        Some((a, b)) if at < a => Some((at, b)),
        Some((a, b)) if at > b => Some((a, at)),
        Some(_) => Some((at, at)),
    }
}

/// The same around the turn of the year, stretching the shorter way.
fn stretch_months(now: Option<(u8, u8)>, at: u8) -> Option<(u8, u8)> {
    let ahead = |from: u8, to: u8| (to + 12 - from) % 12;
    match now {
        None => Some((at, at)),
        Some((a, b)) if a == b && a == at => None,
        Some((a, b)) if ahead(a, at) <= ahead(a, b) => Some((at, at)),
        Some((a, b)) if ahead(b, at) <= ahead(at, a) => Some((a, at)),
        Some((_, b)) => Some((at, b)),
    }
}

// --- words -----------------------------------------------------------------------------------

/// 167745 → "167,745".
pub fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// "1 photo", "2,310 photos".
pub fn photos(n: usize) -> String {
    format!("{} {}", grouped(n), if n == 1 { "photo" } else { "photos" })
}

/// Where a common fact was read, for the line under it.
pub fn source(shared: &Shared, details: &Details) -> String {
    let taps = if shared.of == 1 { "tap".to_string() } else { format!("{} taps", shared.of) };
    let from = match shared.fact {
        Fact::Tag(t) if details.tags[t as usize].person => "Matched face or person tag",
        Fact::Tag(_) => "Tag",
        Fact::Day(_) | Fact::Months(..) | Fact::Years(..) => "Capture date",
        Fact::Town(_) => "Town",
        Fact::Near(..) => "GPS",
        Fact::Camera(_) => "Camera",
    };
    if shared.of == 1 {
        format!("{from} of your {taps}")
    } else {
        format!("{from}, {} of {taps}", shared.with)
    }
}

/// "Found after 7 taps."
pub fn found_line(session: &Session) -> String {
    match session.taps() {
        0 => "Found.".into(),
        1 => "Found after 1 tap.".into(),
        n => format!("Found after {n} taps."),
    }
}

/// Why there are no photos to point at: `session` found none, or there is none for want of
/// photos with a vector.
pub fn nothing_line(session: Option<&Session>, details: &Details, without: usize) -> String {
    match session {
        None if without == 0 => "The Library has no photos to show yet.".into(),
        None => format!("Smart Tagging has not looked at the {} here yet.", photos(without)),
        Some(s) if s.conditions.is_empty() => "The photo you start from is the only one Smart Tagging has looked at.".into(),
        Some(s) => {
            let said: Vec<String> = s.conditions.iter().map(|c| format!("“{}”", details.words(&c.fact))).collect();
            format!("Smart Tagging has not looked at any photo with {} yet.", said.join(" and "))
        }
    }
}

/// What to say about the photos that cannot be found this way; `None` when there are none.
pub fn without_line(without: usize) -> Option<String> {
    (without > 0).then(|| {
        format!(
            "{} cannot come up here: Smart Tagging has not looked at {} yet.",
            photos(without),
            if without == 1 { "it" } else { "them" }
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chairphoto_core::find::facts::{Day, Detail, TagName};
    use chairphoto_core::find::search::{Chance, Tuning};
    use chairphoto_core::find::vectors::Vectors;

    /// 300 photos, 2001 to 2010, in groups of ten that look alike; every fourth is of Mila.
    fn pool() -> Pool {
        let mut chance = Chance::new(3);
        let mut vectors = Vectors::new(vec![0.0; 16], 300);
        let mut middle = vec![0f32; 16];
        let mut details = Details { tags: vec![TagName { id: 1, name: "Mila".into(), person: true }], ..Default::default() };
        for i in 0..300 {
            if i % 10 == 0 {
                middle.iter_mut().for_each(|m| *m = chance.unit() as f32 - 0.5);
            }
            let vector: Vec<f32> = middle.iter().map(|m| m + 0.2 * (chance.unit() as f32 - 0.5)).collect();
            vectors.push(&vector);
            let taken = Some(Day { year: 2001 + i as i16 / 30, month: (i % 12) as u8 + 1, day: 1 });
            details.photos.push(Detail { taken, tags: if i % 4 == 0 { vec![0] } else { vec![] }, ..Default::default() });
        }
        Pool { ids: (1..=300).collect(), vectors, details, tuning: Tuning { sample: 60, candidates: 40, ..Default::default() } }
    }

    fn begin(pool: &Pool) -> Session {
        let (mut session, job) = Session::begin(Start::Anywhere, FEW, vec![], 1);
        assert!(session.dealing() && session.now().is_none());
        assert!(session.land(job.run(pool)));
        session
    }

    fn run(session: &mut Session, pool: &Pool, job: Option<Job>) {
        assert!(session.land(job.expect("a job").run(pool)));
    }

    #[test]
    fn a_round_is_marked_and_answered() {
        let pool = pool();
        let mut s = begin(&pool);
        assert_eq!(s.now().unwrap().round.shown.len(), 12);
        assert!(s.go_on().is_none(), "nothing is marked");
        let job = s.mark(0, Mark::Closer);
        run(&mut s, &pool, job);
        let job = s.mark(3, Mark::Wrong);
        run(&mut s, &pool, job);
        let job = s.mark(3, Mark::Wrong);
        run(&mut s, &pool, job);
        assert_eq!(s.taps(), 1, "the same mark again takes it off");
        let job = s.mark(0, Mark::Wrong);
        run(&mut s, &pool, job);
        assert_eq!(s.now().unwrap().marks[&0], Mark::Wrong, "another mark replaces it");
        assert!(s.mark(12, Mark::Closer).is_none(), "there are twelve");
        let before = s.now().unwrap().round.outlook.possible.len();
        let job = s.go_on();
        assert!(s.dealing());
        assert!(s.mark(1, Mark::Closer).is_none(), "the round on screen is on its way out");
        run(&mut s, &pool, job);
        assert_eq!(s.trail().len(), 2);
        assert!(s.now().unwrap().marks.is_empty());
        assert!(s.now().unwrap().round.outlook.possible.len() < before);
    }

    #[test]
    fn three_of_a_kind_are_enough() {
        let pool = pool();
        let mut s = begin(&pool);
        for (mark, tiles) in [(Mark::Closer, 0..3), (Mark::Wrong, 3..6)] {
            for tile in tiles {
                let job = s.mark(tile, mark);
                run(&mut s, &pool, job);
            }
            assert!(s.is_full(mark));
            assert!(s.mark(9, mark).is_none());
        }
        assert_eq!(s.taps(), 6);
        let job = s.mark(0, Mark::Closer);
        run(&mut s, &pool, job);
        let job = s.mark(9, Mark::Closer);
        run(&mut s, &pool, job);
        assert_eq!(s.now().unwrap().marks[&9], Mark::Closer, "one off, another on");
    }

    #[test]
    fn only_the_newest_answer_lands() {
        let pool = pool();
        let mut s = begin(&pool);
        let look = s.mark(0, Mark::Closer).unwrap().run(&pool);
        let next = s.go_on().unwrap().run(&pool);
        assert!(!s.land(look), "overtaken by the next round");
        assert!(s.dealing(), "and that is still awaited");
        assert!(s.land(next));
        let job = s.mark(0, Mark::Closer);
        run(&mut s, &pool, job);
        let next = s.go_on().unwrap().run(&pool);
        let back = s.step_back().unwrap().run(&pool);
        assert!(!s.land(next), "the person stepped back meanwhile");
        assert!(s.land(back));
        assert_eq!(s.trail().len(), 1);
        assert!(!s.dealing());
    }

    #[test]
    fn stepping_back_keeps_the_marks_of_that_round() {
        let pool = pool();
        let mut s = begin(&pool);
        let first = s.now().unwrap().round.shown.clone();
        for tile in [2, 5] {
            let job = s.mark(tile, Mark::Closer);
            run(&mut s, &pool, job);
            let job = s.go_on();
            run(&mut s, &pool, job);
        }
        let second = s.trail()[1].round.shown.clone();
        assert!(s.step_back_to(2).is_none(), "that is where one is");
        let job = s.step_back_to(0);
        run(&mut s, &pool, job);
        assert_eq!(s.now().unwrap().round.shown, first);
        assert_eq!(s.now().unwrap().marks.keys().collect::<Vec<_>>(), [&2]);
        assert!(s.step_back().is_none());
        let job = s.go_on();
        run(&mut s, &pool, job);
        assert_eq!(s.now().unwrap().round.shown, second, "the same answer, the same round");
    }

    #[test]
    fn none_is_close_goes_on_without_a_tap() {
        let pool = pool();
        let mut s = begin(&pool);
        let job = s.mark(4, Mark::Closer);
        run(&mut s, &pool, job);
        let job = s.none_close();
        run(&mut s, &pool, job);
        assert_eq!(s.trail().len(), 2);
        assert!(s.trail()[0].none && s.trail()[0].marks.is_empty(), "none means none");
    }

    #[test]
    fn what_is_said_deals_an_unmarked_round_again_and_keeps_a_marked_one() {
        let pool = pool();
        let mut s = begin(&pool);
        let mila = Fact::Tag(0);
        assert_eq!(s.questions().collect::<Vec<_>>(), [(mila, 75)]);
        let job = s.say(mila, true);
        run(&mut s, &pool, job);
        assert_eq!(s.trail().len(), 1);
        assert!(s.now().unwrap().round.shown.iter().all(|r| r % 4 == 0));
        assert_eq!(s.now().unwrap().round.outlook.possible.len(), 75);
        assert_eq!(s.questions().count(), 0, "said already");
        let job = s.mark(0, Mark::Closer);
        run(&mut s, &pool, job);
        let shown = s.now().unwrap().round.shown.clone();
        let job = s.say(mila, false);
        run(&mut s, &pool, job);
        assert_eq!(s.now().unwrap().round.shown, shown, "marked: it stays");
        assert_eq!(s.conditions(), [Condition { fact: mila, so: false }], "the other way round now");
        let job = s.say(mila, false);
        run(&mut s, &pool, job);
        assert!(s.conditions().is_empty(), "saying it again takes it back");
    }

    #[test]
    fn what_cannot_be_is_said_and_taken_back() {
        let pool = pool();
        let mut s = begin(&pool);
        for fact in [Fact::Years(2001, 2001), Fact::Day(Day { year: 2010, month: 1, day: 1 })] {
            let job = s.say(fact, true);
            run(&mut s, &pool, job);
        }
        assert_eq!(s.left(), Left::NoneFits);
        assert_eq!(s.trail().len(), 1, "the round on screen stays");
        let job = s.forget(&Fact::Years(2001, 2001));
        run(&mut s, &pool, job);
        assert_eq!(s.left(), Left::Some);
    }

    #[test]
    fn clicks_on_the_charts_make_a_span() {
        let pool = pool();
        let mut s = begin(&pool);
        let years = |s: &mut Session, year: i16| {
            let job = s.pick_year(year);
            run(s, &pool, job);
            s.conditions().iter().map(|c| c.fact).collect::<Vec<_>>()
        };
        assert_eq!(years(&mut s, 2004), [Fact::Years(2004, 2004)]);
        assert_eq!(years(&mut s, 2007), [Fact::Years(2004, 2007)]);
        assert_eq!(years(&mut s, 2002), [Fact::Years(2002, 2007)]);
        assert_eq!(years(&mut s, 2005), [Fact::Years(2005, 2005)]);
        assert_eq!(years(&mut s, 2005), []);
        assert_eq!(stretch_months(Some((11, 12)), 2), Some((11, 2)), "over New Year");
        assert_eq!(stretch_months(Some((11, 2)), 9), Some((9, 2)));
        assert_eq!(stretch_months(Some((11, 2)), 1), Some((1, 1)));
        assert_eq!(stretch_months(Some((1, 1)), 1), None);
    }

    #[test]
    fn what_is_said_while_photos_are_on_their_way_keeps_the_answer() {
        let pool = pool();
        let (mut s, first) = Session::begin(Start::Anywhere, FEW, vec![], 1);
        let job = s.pick_year(2003);
        assert!(!s.land(first.run(&pool)), "dealt again");
        run(&mut s, &pool, job);
        assert!(s.now().unwrap().round.shown.iter().all(|r| (60..90).contains(r)), "the first photos fit");
        let job = s.pick_year(2003);
        run(&mut s, &pool, job);

        let job = s.mark(0, Mark::Closer);
        run(&mut s, &pool, job);
        s.go_on().unwrap();
        s.set_tiles(MANY).unwrap();
        s.pick_year(2005).unwrap();
        let job = s.pick_month(3);
        assert!(s.dealing());
        run(&mut s, &pool, job);
        assert_eq!(s.trail().len(), 2, "the answer went through");
        let allowed = |r: &usize| (120..150).contains(r) && r % 12 == 2;
        assert!(s.now().unwrap().round.shown.iter().all(allowed), "{:?}", s.now().unwrap().round.shown);
    }

    #[test]
    fn nothing_is_in_play_when_nothing_fits() {
        let pool = pool();
        let mut s = begin(&pool);
        let left = |s: &Session| s.now().unwrap().round.outlook.possible.len();
        let job = s.pick_year(2001);
        run(&mut s, &pool, job);
        assert_eq!(left(&s), 30);
        let job = s.say(Fact::Day(Day { year: 2010, month: 1, day: 1 }), true);
        run(&mut s, &pool, job);
        assert_eq!(s.left(), Left::NoneFits);
        assert_eq!(left(&s), 0);
        let outlook = &s.now().unwrap().round.outlook;
        assert!(outlook.years.iter().all(|y| y.2 == 0) && outlook.months.iter().all(|m| m.1 == 0));
        let job = s.pick_year(2001);
        run(&mut s, &pool, job);
        assert!(s.left() == Left::Some && left(&s) > 0);
    }

    #[test]
    fn when_all_have_been_seen_one_can_still_mark_and_open() {
        let mut pool = pool();
        let mut vectors = Vectors::new(vec![0.0; 16], 20);
        let mut chance = Chance::new(9);
        (0..20).for_each(|_| assert!(vectors.push(&(0..16).map(|_| chance.unit() as f32 - 0.5).collect::<Vec<_>>())));
        pool.vectors = vectors;
        pool.details.photos.truncate(20);
        pool.ids.truncate(20);
        let (mut s, job) = Session::begin(Start::Anywhere, MANY, vec![], 1);
        s.land(job.run(&pool));
        assert_eq!(s.now().unwrap().round.shown.len(), 20);
        let job = s.mark(3, Mark::Closer);
        run(&mut s, &pool, job);
        let job = s.go_on();
        run(&mut s, &pool, job);
        assert_eq!(s.trail().len(), 1);
        assert_eq!(s.left(), Left::Seen, "everything said fits; there are no more photos");
        assert!(!s.can_go_on() && s.none_close().is_none());
        assert_eq!(s.now().unwrap().round.outlook.possible.len(), 20, "one of these it is");
        let job = s.mark(4, Mark::Closer);
        run(&mut s, &pool, job);
        assert!(s.can_go_on(), "with something new to say");
        assert!(s.found_at(4));
    }

    #[test]
    fn taking_it_back_brings_the_same_photos_back() {
        let pool = pool();
        let mut s = begin(&pool);
        for round in 0..2 {
            let before = s.now().unwrap().round.shown.clone();
            for _ in 0..2 {
                let job = s.pick_year(2004);
                run(&mut s, &pool, job);
            }
            assert_eq!(s.now().unwrap().round.shown, before, "round {round}");
            let job = s.mark(0, Mark::Closer);
            run(&mut s, &pool, job);
            let job = s.go_on();
            run(&mut s, &pool, job);
        }
    }

    #[test]
    fn none_is_close_counts_beside_a_cross() {
        let pool = pool();
        let after = |none: bool| {
            let mut s = begin(&pool);
            let job = s.mark(0, Mark::Wrong);
            run(&mut s, &pool, job);
            let job = if none { s.none_close() } else { s.go_on() };
            run(&mut s, &pool, job);
            s.now().unwrap().round.outlook.possible.clone()
        };
        assert_ne!(after(true), after(false));
    }

    #[test]
    fn more_photos_a_round() {
        let pool = pool();
        let mut s = begin(&pool);
        let job = s.set_tiles(MANY);
        run(&mut s, &pool, job);
        assert_eq!((s.trail().len(), s.now().unwrap().round.shown.len()), (1, 24));
        assert!(s.set_tiles(MANY).is_none());
    }

    #[test]
    fn finding_it_says_how_long_it_took() {
        let pool = pool();
        let mut s = begin(&pool);
        let job = s.mark(0, Mark::Closer);
        run(&mut s, &pool, job);
        let job = s.go_on();
        run(&mut s, &pool, job);
        assert!(!s.found_at(30));
        assert!(s.found_at(6));
        assert_eq!(s.found(), Some(s.now().unwrap().round.shown[6]));
        assert_eq!(found_line(&s), "Found after 1 tap.");
        let job = s.step_back();
        run(&mut s, &pool, job);
        assert_eq!(s.found(), None);
    }

    #[test]
    fn why_there_is_nothing_to_point_at() {
        let pool = pool();
        let details = &pool.details;
        let never = Condition { fact: Fact::Tag(0), so: true };
        let (mut s, job) = Session::begin(Start::Anywhere, MANY, vec![never, Condition { so: false, ..never }], 1);
        s.land(job.run(&pool));
        assert!(s.now().is_none() && s.left() == Left::NoneFits);
        assert_eq!(nothing_line(Some(&s), details, 5), "Smart Tagging has not looked at any photo with “Mila” and “Mila” yet.");
        let one = Pool { ids: vec![1], vectors: { let mut v = Vectors::new(vec![1.0], 1); assert!(v.push(&[1.0])); v }, details: Details { photos: vec![Detail::default()], ..Default::default() }, tuning: Tuning::default() };
        let (mut s, job) = Session::begin(Start::Like(0), MANY, vec![], 1);
        s.land(job.run(&one));
        assert_eq!((s.now().is_none(), s.left()), (true, Left::Seen));
        assert!(nothing_line(Some(&s), details, 0).contains("the only one"));
        assert!(nothing_line(None, details, 2).contains("the 2 photos"));
        assert!(nothing_line(None, details, 0).contains("no photos"));
    }

    #[test]
    fn numbers_and_sources_in_words() {
        assert_eq!(photos(1), "1 photo");
        assert_eq!(photos(167_745), "167,745 photos");
        assert_eq!(without_line(0), None);
        assert_eq!(without_line(1200).unwrap(), "1,200 photos cannot come up here: Smart Tagging has not looked at them yet.");
        let details = pool().details;
        let shared = Shared { fact: Fact::Tag(0), with: 2, of: 3 };
        assert_eq!(source(&shared, &details), "Matched face or person tag, 2 of 3 taps");
        assert_eq!(source(&Shared { with: 1, of: 1, ..shared }, &details), "Matched face or person tag of your tap");
    }
}

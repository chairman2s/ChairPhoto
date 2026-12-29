//! The rounds of one search over a loaded [`Pool`]: what to show, what is still possible and
//! what the taps share. Everything is computed from values handed in; nothing is remembered
//! here, so stepping back to a round is asking from that round again.

use super::facts::{Condition, Details, Fact, Shared};
use super::search::{Belief, Chance, Odds, Tuning, POSSIBLE};
use super::vectors::Vectors;
use std::sync::Arc;

/// Every photo that can be found by pointing, by row.
pub struct Pool {
    /// The catalog's photo ids; they mean something only in the catalog they were read from.
    pub ids: Vec<i64>,
    pub vectors: Vectors,
    pub details: Details,
    pub tuning: Tuning,
}

/// What a round is dealt under.
#[derive(Debug, Clone, PartialEq)]
pub struct Terms {
    /// What the person said about the photo.
    pub conditions: Vec<Condition>,
    /// How many photos to show, [`MOST_SHOWN`](super::search::MOST_SHOWN) at most.
    pub tiles: usize,
    pub seed: u64,
}

/// Where a search starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// From nothing: any photo.
    Anywhere,
    /// From the photo at this row, which is like the one meant.
    Like(usize),
}

/// What the person said about one round, as rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Answer {
    pub closer: Vec<usize>,
    pub wrong: Vec<usize>,
}

/// One round: what it shows and what was believed when it was dealt.
#[derive(Clone)]
pub struct Round {
    belief: Arc<Belief>,
    /// Rows, best first in no strict sense; fewer than a full round when few are left.
    pub shown: Vec<usize>,
    pub outlook: Outlook,
}

/// Which photos are still possible.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outlook {
    /// Rows, the likeliest first.
    pub possible: Vec<u32>,
    /// `(year, photos, still possible)`, every year from the first to the last.
    pub years: Vec<(i16, usize, usize)>,
    /// `(photos, still possible)` for January to December.
    pub months: [(usize, usize); 12],
}

impl Pool {
    /// The first round. `None` when no photo has a vector, or the conditions leave none.
    pub fn first(&self, start: Start, terms: &Terms) -> Option<Round> {
        let mut belief = match start {
            Start::Like(row) if row < self.vectors.len() => Belief::like(&self.vectors, row, &self.tuning),
            _ => Belief::even(self.vectors.len()),
        };
        if let Start::Like(row) = start {
            // The photo one starts from is at hand; it is not the one looked for.
            belief.rule_out(row);
        }
        self.deal(Arc::new(belief), terms)
    }

    /// The round after `round`, answered with `answer`. `None` when nothing is left.
    pub fn next(&self, round: &Round, answer: &Answer, terms: &Terms) -> Option<Round> {
        let mut belief = (*round.belief).clone();
        belief.answer(&self.vectors, &round.shown, &answer.closer, &answer.wrong, &self.tuning);
        self.deal(Arc::new(belief), terms)
    }

    /// `round` dealt again under other conditions, nothing answered.
    pub fn again(&self, round: &Round, terms: &Terms) -> Option<Round> {
        self.deal(round.belief.clone(), terms)
    }

    fn odds(&self, belief: &Belief, conditions: &[Condition]) -> Odds {
        belief.odds(|row| conditions.is_empty() || self.details.allows(conditions, row))
    }

    fn deal(&self, belief: Arc<Belief>, terms: &Terms) -> Option<Round> {
        let odds = self.odds(&belief, &terms.conditions);
        let tuning = Tuning { tiles: terms.tiles, ..self.tuning.clone() };
        let shown = odds.next(&self.vectors, &tuning, &mut Chance::new(terms.seed));
        (!shown.is_empty()).then(|| Round { shown, outlook: self.outlook_of(&odds), belief })
    }

    /// What is still possible in `round` under other conditions than it was dealt with.
    pub fn outlook(&self, round: &Round, conditions: &[Condition]) -> Outlook {
        self.outlook_of(&self.odds(&round.belief, conditions))
    }

    fn outlook_of(&self, odds: &Odds) -> Outlook {
        // Before anything is said every photo is as likely as the next: all are possible,
        // not nineteen in twenty.
        let possible = if odds.is_level() { odds.holding(1.0) } else { odds.holding(POSSIBLE) };
        let taken = |row: usize| self.details.photos[row].taken;
        let all = || (0..self.details.photos.len()).filter_map(taken);
        let (first, last) = all().fold((i16::MAX, i16::MIN), |(a, b), d| (a.min(d.year), b.max(d.year)));
        let mut years: Vec<(i16, usize, usize)> = (first..=last).map(|y| (y, 0, 0)).collect();
        let mut months = [(0, 0); 12];
        for day in all() {
            years[(day.year - first) as usize].1 += 1;
            months[day.month as usize - 1].0 += 1;
        }
        for day in possible.iter().filter_map(|&row| taken(row as usize)) {
            years[(day.year - first) as usize].2 += 1;
            months[day.month as usize - 1].1 += 1;
        }
        Outlook { possible, years, months }
    }

    /// What most of `taps` have in common.
    pub fn shared(&self, taps: &[usize]) -> Vec<Shared> {
        self.details.shared(taps)
    }

    /// The other photos of the day the photo at `row` was taken, itself included; only itself
    /// when its day is not known.
    pub fn same_day(&self, row: usize) -> Vec<i64> {
        match self.details.photos[row].taken {
            None => vec![self.ids[row]],
            Some(day) => {
                (0..self.ids.len()).filter(|&r| self.details.holds(&Fact::Day(day), r) == Some(true)).map(|r| self.ids[r]).collect()
            }
        }
    }
}

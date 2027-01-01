//! Where the time of one picture goes: the processor's steps, what it waited for, and the card's
//! own clock for its programs. Kept for whoever tries out a card (`raw_gpu` in the core).

use std::time::{Duration, Instant};

/// What the processor does for the card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Asking for memory on the card.
    Room,
    /// Copying numbers there, in the main memory.
    There,
    /// Taking numbers that came back, in the main memory; what is made of them on the way too.
    Back,
    /// Writing down what the card shall do.
    Write,
    /// Waiting for the card.
    Wait,
}

pub const KINDS: [(Kind, &str); 5] = [
    (Kind::Room, "asking for memory on the card"),
    (Kind::There, "copying to the card"),
    (Kind::Back, "taking what came back"),
    (Kind::Write, "writing down the card's work"),
    (Kind::Wait, "waiting for the card"),
];

/// A stretch of time, counted from the picture's begin.
#[derive(Clone, Debug, PartialEq)]
pub struct Stretch {
    pub what: String,
    pub from: Duration,
    pub to: Duration,
}

/// Where the time of a picture went.
#[derive(Clone, Debug, Default)]
pub struct Look {
    begun: Option<Instant>,
    /// The card's clock at its first watched run.
    clock: Option<u64>,
    /// By [`KINDS`]: how long, and how often.
    pub spent: [(Duration, usize); KINDS.len()],
    /// The processor's own steps. They may lie side by side.
    pub steps: Vec<Stretch>,
    /// Pieces of work handed over, and runs of programs in them.
    pub pieces: usize,
    pub runs: usize,
    /// By the card's clock, where it is watched ([`super::Gpu::watch`]): each run of a program and
    /// each copy between two runs. Counted from the first of them.
    pub card: Vec<Stretch>,
}

impl Look {
    pub(super) fn begin(&mut self) {
        *self = Look { begun: Some(Instant::now()), ..Default::default() };
    }

    /// Where this picture's time began by the card's clock, which now shows `ticks`.
    pub(super) fn clock(&mut self, ticks: u64) -> u64 {
        *self.clock.get_or_insert(ticks)
    }

    pub(super) fn spend(&mut self, kind: Kind, took: Duration) {
        let of = &mut self.spent[KINDS.iter().position(|k| k.0 == kind).unwrap_or(0)];
        of.0 += took;
        of.1 += 1;
    }

    pub(super) fn step(&mut self, what: &str, since: Instant, took: Duration) {
        let from = self.begun.map_or(Duration::ZERO, |b| since.saturating_duration_since(b));
        self.steps.push(Stretch { what: what.into(), from, to: from + took });
    }

    /// Each program's time on the card and its runs, the longest first.
    pub fn programs(&self) -> Vec<(String, Duration, usize)> {
        let mut all: Vec<(String, Duration, usize)> = Vec::new();
        for s in &self.card {
            let took = s.to.saturating_sub(s.from);
            match all.iter_mut().find(|p| p.0 == s.what) {
                Some(p) => (p.1, p.2) = (p.1 + took, p.2 + 1),
                None => all.push((s.what.clone(), took, 1)),
            }
        }
        all.sort_by_key(|p| std::cmp::Reverse(p.1));
        all
    }

    /// The card's time from its first run to its last, how much of it it stood idle, and the
    /// longest times it did, each with the programs before and after.
    pub fn gaps(&self) -> (Duration, Duration, Vec<Stretch>) {
        let mut runs: Vec<&Stretch> = self.card.iter().collect();
        runs.sort_by_key(|s| s.from);
        let Some(first) = runs.first() else { return Default::default() };
        let (begin, mut end, mut idle, mut last) = (first.from, first.from, Duration::ZERO, *first);
        let mut gaps = Vec::new();
        for s in runs {
            if s.from > end {
                idle += s.from - end;
                gaps.push(Stretch { what: format!("{} … {}", last.what, s.what), from: end, to: s.from });
            }
            if s.to >= end {
                (end, last) = (s.to, s);
            }
        }
        gaps.sort_by_key(|g| std::cmp::Reverse(g.to - g.from));
        gaps.truncate(8);
        (end - begin, idle, gaps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gaps_are_what_no_run_covers() {
        let ms = Duration::from_millis;
        let run = |what: &str, from, to| Stretch { what: what.into(), from: ms(from), to: ms(to) };
        let look = Look { card: vec![run("a", 5, 10), run("b", 8, 20), run("a", 12, 15), run("c", 30, 31)], ..Default::default() };
        assert_eq!(look.gaps(), (ms(26), ms(10), vec![run("b … c", 20, 30)]));
        assert_eq!(look.programs(), [("b".into(), ms(12), 1), ("a".into(), ms(8), 2), ("c".into(), ms(1), 1)]);
        assert_eq!(Look::default().gaps(), Default::default());
    }
}

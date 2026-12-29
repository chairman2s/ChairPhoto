//! How many rounds "find by pointing" needs until the photo is on screen, measured with a
//! simulated person on real picture vectors (`docs/find-by-pointing.md`, "Measured").
//!
//! ```text
//! cargo run --release -p chairphoto-core --example find_rounds -- <folder> [key=value …]
//! ```
//!
//! `<folder>` holds one row per photo in the same order: `vectors.f16` (what the search sees),
//! `eyes.f16` (what the simulated person judges likeness by: another model, so the person does
//! not see with the search's own eyes) and, for `knows=…`, `details.tsv` (day, latitude,
//! longitude, comma-separated tags). Numbers are little-endian half floats. Keys, with their
//! defaults:
//!
//! - `method=search`; `likeliest` shows the likeliest instead of the most telling; or the baselines `random` and `alike` (the unseen photos most like the
//!   last tap) and `alike-all` (most like all taps so far)
//! - `targets=200` photos to look for, `seed=1`, `cap=100` rounds, `photos=` how many to use
//! - `taps=1` how many of the closest the person taps, `crosses=0` how many of the farthest
//!   they mark, `clumsy=0` the share of rounds where they tap the 2nd to 4th closest instead
//! - `eyes=own` judges by the search's own vectors
//! - `knows=years`, `months`, `place` or `tags`: the person locks an offered fact of that kind
//!   when it is true of their photo
//! - `says=years`, `months`, `place` or `tag`: the person says so much before the first round:
//!   the year give or take two, the month give or take one, within 20 km of the spot, or one of
//!   the photo's tags that at least twenty photos carry
//! - `tiles=`, `sharp=`, `slip=`, `echo=`, `close=`, `found=`, `sample=`, `candidates=`: [`Tuning`]

use chairphoto_core::find::rounds::Answer;
use chairphoto_core::find::facts::{Condition, Day, Detail, Details, Fact, TagName};
use chairphoto_core::find::search::{Belief, Chance, Tuning};
use chairphoto_core::find::vectors::Vectors;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((folder, keys)) = args.split_first() else {
        eprintln!("usage: find_rounds <folder> [key=value …]  (see the top of find_rounds.rs)");
        std::process::exit(2);
    };
    let keys: HashMap<&str, &str> = keys.iter().filter_map(|a| a.split_once('=')).collect();
    let number = |key: &str, default: f64| keys.get(key).map_or(default, |v| v.parse().expect(key));
    let word = |key: &str, default: &'static str| keys.get(key).copied().unwrap_or(default).to_string();

    let folder = PathBuf::from(folder);
    let photos = number("photos", 1e9) as usize;
    let vectors = read_vectors(&folder.join("vectors.f16"), 512, photos);
    let eyes = read_vectors(&folder.join("eyes.f16"), 384, vectors.len());
    let vectors = if eyes.len() < vectors.len() { read_vectors(&folder.join("vectors.f16"), 512, eyes.len()) } else { vectors };
    let knows = word("knows", "nothing");
    let says = word("says", "nothing");
    let details = if knows == "nothing" && says == "nothing" { Details::default() } else { read_details(&folder.join("details.tsv"), vectors.len()) };

    let defaults = Tuning::default();
    let tuning = Tuning {
        tiles: number("tiles", defaults.tiles as f64) as usize,
        sharp: number("sharp", defaults.sharp as f64) as f32,
        slip: number("slip", defaults.slip as f64) as f32,
        echo: number("echo", defaults.echo as f64) as f32,
        close: number("close", defaults.close as f64) as f32,
        found: number("found", defaults.found as f64) as f32,
        sample: number("sample", defaults.sample as f64) as usize,
        candidates: number("candidates", defaults.candidates as f64) as usize,
    };
    let person = Person {
        eyes: if word("eyes", "other") == "own" { &vectors } else { &eyes },
        taps: number("taps", 1.0) as usize,
        crosses: number("crosses", 0.0) as usize,
        clumsy: number("clumsy", 0.0),
        knows,
        says,
    };
    let method = word("method", "search");
    let (targets, cap) = (number("targets", 200.0) as usize, number("cap", 100.0) as usize);
    let mut run = Run { vectors: &vectors, details: &details, tuning, likeliest: method == "likeliest", cap, times: vec![], held: (0, 0), possible: vec![] };
    let mut chance = Chance::new(number("seed", 1.0) as u64);
    let mut rounds: Vec<usize> = (0..targets)
        .map(|_| {
            let target = chance.below(vectors.len());
            match method.as_str() {
                "search" | "likeliest" => run.search(&person, target, &mut chance),
                _ => run.baseline(&method, &person, target, &mut chance),
            }
        })
        .collect();

    rounds.sort_unstable();
    run.times.sort_unstable();
    let at = |share: f64| rounds[((rounds.len() as f64 * share) as usize).min(rounds.len() - 1)];
    let within = |n: usize| 100.0 * rounds.iter().filter(|&&r| r <= n).count() as f64 / rounds.len() as f64;
    let time = |share: f64| run.times.get((run.times.len() as f64 * share) as usize).copied().unwrap_or_default();
    println!(
        "{} photos, {} | median {} p90 {} | within 5: {:.0}% 10: {:.0}% 20: {:.0}% | not in {cap}: {} | target among the possible: {:.0}% | round {:?}, p95 {:?}",
        vectors.len(),
        args[1..].join(" "),
        at(0.5),
        at(0.9),
        within(5),
        within(10),
        within(20),
        rounds.iter().filter(|&&r| r > cap).count(),
        100.0 * run.held.0 as f64 / run.held.1.max(1) as f64,
        time(0.5),
        time(0.95),
    );
    let medians: Vec<usize> = run.possible.iter_mut().take(12).map(|p| { p.sort_unstable(); p[p.len() / 2] }).collect();
    println!("    still possible after each round, median: {medians:?}");
}

/// A simulated person: looks at the twelve, taps the ones most like the photo in mind.
struct Person<'a> {
    eyes: &'a Vectors,
    taps: usize,
    crosses: usize,
    clumsy: f64,
    knows: String,
    says: String,
}

impl Person<'_> {
    /// `(closer, wrong kind)` for one round.
    fn looks(&self, target: usize, shown: &[usize], chance: &mut Chance) -> (Vec<usize>, Vec<usize>) {
        let mut by_eye: Vec<(f32, usize)> = shown.iter().map(|&s| (self.eyes.alike(target, s), s)).collect();
        by_eye.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut order: Vec<usize> = by_eye.into_iter().map(|e| e.1).collect();
        if chance.unit() < self.clumsy && order.len() > 3 {
            let slip = 1 + chance.below(3);
            order.swap(0, slip);
        }
        let taps = self.taps.min(order.len());
        let crosses = self.crosses.min(order.len() - taps);
        (order[..taps].to_vec(), order[order.len() - crosses..].to_vec())
    }

    fn is_sure_of(&self, fact: &Fact) -> bool {
        matches!(
            (self.knows.as_str(), fact),
            ("years", Fact::Years(..)) | ("months", Fact::Months(..)) | ("place", Fact::Near(..)) | ("tags", Fact::Tag(_))
        )
    }
}

struct Run<'a> {
    vectors: &'a Vectors,
    details: &'a Details,
    tuning: Tuning,
    likeliest: bool,
    cap: usize,
    times: Vec<std::time::Duration>,
    held: (usize, usize),
    possible: Vec<Vec<usize>>,
}

impl Run<'_> {
    /// Rounds until `target` is shown; more than the cap when it is not within it.
    fn search(&mut self, person: &Person, target: usize, chance: &mut Chance) -> usize {
        let mut belief = Belief::even(self.vectors.len());
        let mut conditions = self.said(&person.says, target, chance);
        let allowed = |row: usize| conditions.is_empty() || self.details.allows(&conditions, row);
        let mut shown = belief.odds(allowed).next(self.vectors, &self.tuning, chance);
        let mut taps: Vec<usize> = vec![];
        for round in 1..=self.cap {
            if shown.contains(&target) {
                return round;
            }
            let (closer, wrong) = person.looks(target, &shown, chance);
            let started = Instant::now();
            let answer = Answer { closer, wrong, none: false };
            belief.answer(self.vectors, &shown, &answer, &self.tuning);
            if !self.details.photos.is_empty() {
                taps.extend(&answer.closer);
                let recent = &taps[taps.len().saturating_sub(6)..];
                if recent.len() > 1 {
                    let true_ones = self.details.shared(recent).into_iter().map(|s| s.fact);
                    let sure = true_ones.filter(|f| person.is_sure_of(f) && self.details.holds(f, target) == Some(true));
                    conditions.extend(sure.map(|fact| Condition { fact, so: true }));
                }
            }
            let odds = belief.odds(|row| conditions.is_empty() || self.details.allows(&conditions, row));
            let possible = odds.holding(chairphoto_core::find::search::POSSIBLE);
            shown = match self.likeliest {
                true => odds.likeliest(self.tuning.tiles),
                false => odds.next(self.vectors, &self.tuning, chance),
            };
            self.times.push(started.elapsed());
            self.held.0 += possible.contains(&(target as u32)) as usize;
            self.held.1 += 1;
            self.possible.resize(self.possible.len().max(round), vec![]);
            self.possible[round - 1].push(possible.len());
        }
        self.cap + 1
    }

    /// What the person says before the first round, when the catalog knows it of their photo.
    fn said(&self, says: &str, target: usize, chance: &mut Chance) -> Vec<Condition> {
        let Some(photo) = self.details.photos.get(target) else { return vec![] };
        let fact = match says {
            "years" => photo.taken.map(|d| Fact::Years(d.year - 2, d.year + 2)),
            "months" => photo.taken.map(|d| Fact::Months((d.month + 10) % 12 + 1, d.month % 12 + 1)),
            "place" => photo.spot.map(|(lat, lon)| Fact::Near(lat, lon)),
            "tag" => {
                let carried = |tag: &u32| self.details.photos.iter().filter(|p| p.tags.contains(tag)).count() >= 20;
                let tags: Vec<u32> = photo.tags.iter().copied().filter(carried).collect();
                (!tags.is_empty()).then(|| Fact::Tag(tags[chance.below(tags.len())]))
            }
            _ => None,
        };
        fact.map(|fact| Condition { fact, so: true }).into_iter().collect()
    }

    /// What there was before: twelve at random, or "more like these".
    fn baseline(&mut self, method: &str, person: &Person, target: usize, chance: &mut Chance) -> usize {
        let n = self.vectors.len();
        let mut seen = vec![false; n];
        let mut alike = vec![0f32; n];
        let mut shown: Vec<usize> = (0..self.tuning.tiles).map(|_| chance.below(n)).collect();
        for round in 1..=self.cap {
            if shown.contains(&target) {
                return round;
            }
            shown.iter().for_each(|&s| seen[s] = true);
            if method == "random" {
                shown = (0..self.tuning.tiles).map(|_| chance.below(n)).collect();
                continue;
            }
            let (closer, _) = person.looks(target, &shown, chance);
            if method == "alike" {
                alike.fill(0.0);
            }
            self.vectors.for_each(&closer, &mut alike, |_, a, sum| *sum += a.iter().sum::<f32>());
            let mut rows: Vec<usize> = (0..n).filter(|&i| !seen[i]).collect();
            rows.select_nth_unstable_by(self.tuning.tiles, |&a, &b| alike[b].total_cmp(&alike[a]));
            rows.truncate(self.tuning.tiles);
            shown = rows;
        }
        self.cap + 1
    }
}

fn read_vectors(path: &Path, length: usize, most: usize) -> Vectors {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let rows: Vec<&[u8]> = bytes.chunks_exact(length * 2).take(most).collect();
    let row = |i: usize| -> Vec<f32> { rows[i].chunks_exact(2).map(|b| half(u16::from_le_bytes([b[0], b[1]]))).collect() };
    let every = (rows.len() / 8192).max(1);
    let mean = Vectors::mean_of(length, (0..rows.len()).step_by(every).map(row));
    let mut vectors = Vectors::new(mean, rows.len());
    for i in 0..rows.len() {
        assert!(vectors.push(&row(i)), "row {i} of {} is no vector", path.display());
    }
    vectors
}

fn half(bits: u16) -> f32 {
    let (power, rest) = ((bits >> 10 & 31) as i32, (bits & 1023) as f32);
    let size = if power == 0 { rest * 2f32.powi(-24) } else { (1.0 + rest / 1024.0) * 2f32.powi(power - 15) };
    if bits >> 15 == 1 { -size } else { size }
}

fn read_details(path: &Path, photos: usize) -> Details {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut details = Details::default();
    let mut places: HashMap<String, u32> = HashMap::new();
    for line in text.lines().take(photos) {
        let mut part = line.split('\t');
        let mut next = || part.next().unwrap_or_default();
        let (taken, lat, lon, tags) = (Day::parse(next()), next().parse(), next().parse(), next());
        let tags = tags.split(',').filter(|t| !t.is_empty()).map(|t| {
            *places.entry(t.to_string()).or_insert_with(|| {
                details.tags.push(TagName { id: details.tags.len() as i64, name: t.to_string(), person: false });
                details.tags.len() as u32 - 1
            })
        });
        let tags = tags.collect();
        details.photos.push(Detail { taken, spot: lat.ok().zip(lon.ok()), tags, ..Default::default() });
    }
    details
}

//! Tests of the search logic on made-up vectors: groups of alike pictures, as a library is.
//! How well it does on real ones is measured by `examples/find_rounds.rs`, not asserted here.

use super::facts::{Condition, Day, Detail, Details, Fact, TagName};
use super::rounds::{Answer, Pool, Round, Start, Terms};
use super::search::{Belief, Chance, Tuning, SHOWN};
use super::vectors::Vectors;

const LENGTH: usize = 48;

fn direction(chance: &mut Chance) -> Vec<f32> {
    (0..LENGTH).map(|_| (0..4).map(|_| chance.unit() as f32 - 0.5).sum()).collect()
}

/// `groups` groups of `each` pictures, photo ids 1001, 1002, …; group `g` was taken in the
/// year 2000 + g % 20.
fn pool(groups: usize, each: usize) -> Pool {
    let mut chance = Chance::new(7);
    let mut vectors = Vectors::new(vec![0.0; LENGTH], groups * each);
    let mut details = Details { tags: vec![TagName { id: 5, name: "Mila".into(), person: true }], ..Default::default() };
    for g in 0..groups {
        let middle = direction(&mut chance);
        for _ in 0..each {
            let off = direction(&mut chance);
            let vector: Vec<f32> = middle.iter().zip(&off).map(|(m, o)| m + 0.6 * o).collect();
            assert!(vectors.push(&vector));
            let taken = Some(Day { year: 2000 + (g % 20) as i16, month: (g % 12) as u8 + 1, day: 3 });
            details.photos.push(Detail { taken, tags: if g == 0 { vec![0] } else { vec![] }, ..Default::default() });
        }
    }
    let ids = (0..vectors.len() as i64).map(|i| 1001 + i).collect();
    Pool { ids, vectors, details, tuning: Tuning { sample: 150, candidates: 80, ..Default::default() } }
}

fn terms(conditions: &[Condition], seed: u64) -> Terms {
    Terms { conditions: conditions.to_vec(), tiles: SHOWN, seed }
}

/// The two of `shown` most like `target`.
fn closest(pool: &Pool, target: usize, shown: &[usize]) -> Vec<usize> {
    let mut by: Vec<usize> = shown.to_vec();
    by.sort_by(|&a, &b| pool.vectors.alike(target, b).total_cmp(&pool.vectors.alike(target, a)));
    by.truncate(2);
    by
}

/// Rounds until `target` is shown to someone who taps the two closest.
fn rounds_to(pool: &Pool, target: usize) -> usize {
    let mut round = pool.first(Start::Anywhere, &terms(&[], target as u64)).unwrap();
    for n in 1..60 {
        if round.shown.contains(&target) {
            return n;
        }
        let answer = Answer { closer: closest(pool, target, &round.shown), ..Default::default() };
        round = pool.next(&round, &answer, &terms(&[], n as u64)).expect("the target is still possible");
    }
    panic!("{target} was not found");
}

// --- vectors ---------------------------------------------------------------------------------

#[test]
fn a_byte_a_number_keeps_the_likeness() {
    let mut chance = Chance::new(3);
    let plain: Vec<Vec<f32>> = (0..40).map(|_| direction(&mut chance)).collect();
    let mut vectors = Vectors::new(vec![0.0; LENGTH], 40);
    assert!(plain.iter().all(|v| vectors.push(v)));
    let norm = |v: &[f32]| v.iter().map(|x| x * x).sum::<f32>().sqrt();
    for (a, x) in plain.iter().enumerate() {
        assert!((vectors.alike(a, a) - 1.0).abs() < 0.01);
        for (b, y) in plain.iter().enumerate() {
            let exact = x.iter().zip(y).map(|(p, q)| p * q).sum::<f32>() / norm(x) / norm(y);
            assert!((vectors.alike(a, b) - exact).abs() < 0.01, "{a} {b}");
        }
    }
}

#[test]
fn one_pass_over_all_says_the_same_as_two_at_a_time() {
    // Lengths and counts that do not come out even in the sixteens and fours it works in.
    for length in [3, 16, 37, 48] {
        let mut chance = Chance::new(5);
        let mut vectors = Vectors::new(vec![0.0; length], 60);
        for _ in 0..60 {
            vectors.push(&(0..length).map(|_| chance.unit() as f32 - 0.5).collect::<Vec<_>>());
        }
        let to = [7, 0, 31, 59, 12, 7];
        let mut seen = vec![vec![]; 60];
        vectors.for_each(&to, &mut seen, |_, alike, out| *out = alike.to_vec());
        for (i, alike) in seen.iter().enumerate() {
            let pairs: Vec<f32> = to.iter().map(|&t| vectors.alike(i, t)).collect();
            assert!(alike.iter().zip(&pairs).all(|(a, b)| (a - b).abs() < 1e-5), "{length} {i}: {alike:?} {pairs:?}");
        }
    }
}

#[test]
fn what_is_no_vector_is_not_added() {
    let mut vectors = Vectors::new(vec![0.5; 3], 4);
    assert!(!vectors.push(&[1.0, 2.0]), "another model's length");
    assert!(!vectors.push(&[1.0, f32::NAN, 0.0]));
    assert!(!vectors.push(&[0.0; 3]), "nothing was seen in it");
    assert!(vectors.is_empty());
    assert!(vectors.push(&[1.0, 0.0, 0.0]));
    assert!(vectors.push(&[0.5; 3]), "exactly the middle, as a library's only photo is");
    assert_eq!((vectors.len(), vectors.alike(0, 1)), (2, 0.0));
}

#[test]
fn the_middle_leaves_out_what_does_not_fit() {
    let sample = [vec![1.0, 3.0], vec![9.0], vec![f32::NAN, 0.0], vec![3.0, 5.0]];
    assert_eq!(Vectors::mean_of(2, sample.into_iter()), vec![2.0, 4.0]);
    assert_eq!(Vectors::mean_of(2, std::iter::empty()), vec![0.0, 0.0]);
}

// --- the search ------------------------------------------------------------------------------

#[test]
fn a_photo_is_found_in_a_few_rounds() {
    let pool = pool(100, 20);
    let mut rounds: Vec<usize> = (0..15).map(|i| rounds_to(&pool, i * 131 + 5)).collect();
    rounds.sort_unstable();
    assert!(rounds[7] <= 6 && rounds[14] <= 14, "of 2,000 photos: {rounds:?}");
}

#[test]
fn a_round_shows_different_photos_never_one_seen_before() {
    let pool = pool(20, 10);
    let mut seen = std::collections::HashSet::new();
    let mut round = pool.first(Start::Anywhere, &terms(&[], 1)).unwrap();
    loop {
        assert!(round.shown.iter().all(|&r| seen.insert(r)), "shown twice");
        let answer = Answer { closer: vec![round.shown[0]], ..Default::default() };
        let Some(next) = pool.next(&round, &answer, &terms(&[], 1)) else { break };
        assert!(round.shown.len() == SHOWN, "a short round only at the very end");
        round = next;
    }
    assert_eq!(seen.len(), 200, "going on long enough shows every photo");
}

#[test]
fn one_wrong_tap_does_not_lose_the_photo() {
    let pool = pool(100, 20);
    for target in [40, 1234, 1900] {
        let mut round = pool.first(Start::Anywhere, &terms(&[], 5)).unwrap();
        let mut found = false;
        for n in 0..25 {
            if round.shown.contains(&target) {
                found = true;
                break;
            }
            let near = closest(&pool, target, &round.shown);
            // The first tap is on whatever is farthest.
            let far = *round.shown.iter().min_by(|&&a, &&b| pool.vectors.alike(target, a).total_cmp(&pool.vectors.alike(target, b))).unwrap();
            let closer = if n == 0 { vec![far] } else { near };
            round = pool.next(&round, &Answer { closer, ..Default::default() }, &terms(&[], n)).unwrap();
        }
        assert!(found, "{target}");
    }
}

#[test]
fn each_answer_moves_the_odds_the_right_way() {
    let pool = pool(60, 10);
    let shown: Vec<usize> = (0..12).map(|g| g * 50).collect();
    let odds = |closer: &[usize], wrong: &[usize]| {
        let mut belief = Belief::even(pool.vectors.len());
        let answer = Answer { closer: closer.to_vec(), wrong: wrong.to_vec(), none: false };
        belief.answer(&pool.vectors, &shown, &answer, &pool.tuning);
        let possible = belief.odds(|_| true).holding(1.0);
        move |row: usize| possible.iter().position(|&r| r as usize == row)
    };
    // Row 1 is of the group of row 0, row 51 of that of row 50.
    let tapped = odds(&[0], &[]);
    assert!(tapped(1) < tapped(51), "closer to the tapped one");
    let crossed = odds(&[], &[0]);
    assert!(crossed(1) > crossed(51), "away from the wrong kind");
    let none = odds(&[], &[]);
    // Group 7 has no photo on screen.
    assert!(none(71) < none(1), "none is close: rather something that is not on screen");
    assert_eq!(tapped(0), None, "looked at and passed over");
}

#[test]
fn the_same_answers_show_the_same_photos() {
    let pool = pool(50, 10);
    let run = || {
        let first = pool.first(Start::Anywhere, &terms(&[], 9)).unwrap();
        let answer = Answer { closer: first.shown[..2].to_vec(), wrong: vec![first.shown[5]], none: false };
        pool.next(&first, &answer, &terms(&[], 10)).unwrap().shown
    };
    assert_eq!(run(), run());
}

#[test]
fn starting_from_a_photo_shows_its_like_and_not_itself() {
    let pool = pool(60, 20);
    let round = pool.first(Start::Like(45), &terms(&[], 1)).unwrap();
    assert!(!round.shown.contains(&45));
    assert!(round.shown.iter().any(|&r| r / 20 == 2), "its own group is among them: {:?}", round.shown);
}

#[test]
fn an_empty_pool_has_no_round() {
    let pool = Pool { ids: vec![], vectors: Vectors::new(vec![0.0; 4], 0), details: Details::default(), tuning: Tuning::default() };
    assert!(pool.first(Start::Anywhere, &terms(&[], 1)).is_none());
    assert!(pool.first(Start::Like(3), &terms(&[], 1)).is_none());
}

// --- what is still possible, and what the person says ----------------------------------------

#[test]
fn before_the_first_tap_every_photo_is_possible() {
    let pool = pool(40, 10);
    let first = pool.first(Start::Anywhere, &terms(&[], 1)).unwrap();
    assert_eq!(first.outlook.possible.len(), 400);
    assert_eq!(first.outlook.years.len(), 20);
    assert!(first.outlook.years.iter().all(|y| y.1 == 20 && y.2 == 20));
    assert_eq!(first.outlook.months.iter().map(|m| m.1).sum::<usize>(), 400);
    let next = pool.next(&first, &Answer { closer: vec![first.shown[0]], ..Default::default() }, &terms(&[], 2)).unwrap();
    assert!(next.outlook.possible.len() < 300, "{}", next.outlook.possible.len());
}

#[test]
fn a_condition_holds_from_the_next_look_on_and_can_be_taken_back() {
    let pool = pool(40, 10);
    let when = Condition { fact: Fact::Years(2003, 2004), so: true };
    let first = pool.first(Start::Anywhere, &terms(&[], 1)).unwrap();
    let narrowed = pool.outlook(&first, &[when]);
    assert_eq!(narrowed.possible.len(), 40);
    let year_of = |r: usize| pool.details.photos[r].taken.unwrap().year;
    let answer = Answer { closer: vec![first.shown[0]], ..Default::default() };
    let held = pool.next(&first, &answer, &terms(&[when], 2)).unwrap();
    assert!(held.shown.iter().all(|&r| (2003..=2004).contains(&year_of(r))));
    let not = pool.next(&first, &answer, &terms(&[Condition { so: false, ..when }], 2)).unwrap();
    assert!(not.shown.iter().all(|&r| !(2003..=2004).contains(&year_of(r))));
    assert_eq!(pool.outlook(&first, &[]), first.outlook);
    let never = [when, Condition { fact: Fact::Years(2010, 2011), so: true }];
    assert!(pool.next(&first, &answer, &terms(&never, 2)).is_none(), "nothing agrees with both");
}

#[test]
fn a_round_dealt_again_keeps_to_the_new_conditions() {
    let pool = pool(40, 10);
    let when = Condition { fact: Fact::Months(1, 2), so: true };
    let first = pool.first(Start::Anywhere, &terms(&[], 1)).unwrap();
    let again = pool.again(&first, &terms(&[when], 1)).unwrap();
    assert!(again.shown.iter().all(|&r| pool.details.holds(&when.fact, r) == Some(true)));
    assert_eq!(again.outlook, pool.outlook(&first, &[when]));
}

#[test]
fn stepping_back_is_asking_from_that_round_again() {
    let pool = pool(40, 10);
    let first = pool.first(Start::Anywhere, &terms(&[], 1)).unwrap();
    let go = |round: &Round, tap: usize| pool.next(round, &Answer { closer: vec![round.shown[tap]], ..Default::default() }, &terms(&[], 3)).unwrap();
    let one_way = go(&first, 0);
    let _on = go(&one_way, 1);
    let other_way = go(&first, 7);
    assert_ne!(one_way.shown, other_way.shown);
    assert_eq!(go(&first, 0).shown, one_way.shown, "the first round is as it was");
}

/// A camera that lost its clock writes 1904, or 2098.
#[test]
fn a_wrong_date_adds_one_year_not_a_century() {
    let mut pool = pool(40, 10);
    for (row, year) in [(0, 1904), (1, 9999)] {
        pool.details.photos[row].taken = Some(Day { year, month: 1, day: 1 });
    }
    let years = pool.first(Start::Anywhere, &terms(&[], 1)).unwrap().outlook.years;
    assert_eq!(years.len(), 22);
    assert_eq!((years[0], years[1].0, years[21]), ((1904, 1, 1), 2000, (9999, 1, 1)));
}

// --- facts -----------------------------------------------------------------------------------

fn photo(taken: &str, spot: Option<(f32, f32)>, tags: &[u32]) -> Detail {
    Detail { taken: Day::parse(taken), spot, tags: tags.to_vec(), ..Default::default() }
}

/// Four photos worth tapping, then a hundred others.
fn catalog() -> Details {
    let mut photos = vec![
        photo("2018-08-02T10:00:00", Some((47.66, 9.36)), &[0, 1]),
        photo("2019-06-17T20:41:03", Some((47.67, 9.37)), &[0]),
        photo("2020-09-01T09:00:00", Some((47.65, 9.40)), &[0, 2]),
        photo("", None, &[2]),
    ];
    for i in 0..100 {
        let taken = format!("{}-{:02}-10T12:00:00", 2004 + i % 20, i % 12 + 1);
        photos.push(photo(&taken, Some((52.0 + i as f32 * 0.1, 13.0)), if i % 2 == 0 { &[1] } else { &[] }));
    }
    let tag = |id, name: &str, person| TagName { id, name: name.into(), person };
    Details { photos, tags: vec![tag(9, "Mila", true), tag(4, "Outdoors", false), tag(6, "Lake", false)], ..Default::default() }
}

fn said(details: &Details, taps: &[usize]) -> Vec<String> {
    details.shared(taps).iter().map(|s| details.words(&s.fact)).collect()
}

#[test]
fn shared_facts_come_from_the_catalog_in_words() {
    let details = catalog();
    assert_eq!(said(&details, &[0, 1, 2]), ["Mila", "June to September", "2018 to 2020", "Within 20 km of these"]);
    assert!(said(&details, &[]).is_empty());
}

#[test]
fn what_half_the_library_shares_is_no_fact() {
    let details = catalog();
    let shared = details.shared(&[4, 6]);
    assert!(!shared.iter().any(|s| s.fact == Fact::Tag(1)), "Outdoors is on every other photo: {shared:?}");
}

#[test]
fn a_fact_says_how_many_taps_carry_it() {
    let shared = catalog().shared(&[0, 1, 2, 3]);
    let mila = shared.iter().find(|s| s.fact == Fact::Tag(0)).expect("three of four");
    assert_eq!((mila.with, mila.of), (3, 4));
    let years = shared.iter().find(|s| matches!(s.fact, Fact::Years(..))).unwrap();
    assert_eq!((years.with, years.of), (3, 3), "the photo without a date cannot tell");
}

#[test]
fn it_asks_about_people_and_about_what_splits_the_rest() {
    let details = catalog();
    let all: Vec<u32> = (0..details.photos.len() as u32).collect();
    // Mila is on three of 104, Outdoors on 51, Lake on two.
    assert_eq!(details.telling_facts(&all, 6), [(Fact::Tag(0), 3), (Fact::Tag(1), 51)]);
    assert!(details.telling_facts(&all[..3], 6).is_empty(), "Mila is on all of these: nothing to ask");
    assert!(details.telling_facts(&[], 6).is_empty());
    let mut details = details;
    details.towns = vec!["Hagnau".into()];
    details.photos[..40].iter_mut().for_each(|p| p.town = Some(0));
    assert!(details.telling_facts(&all, 6).contains(&(Fact::Town(0), 40)), "towns too");
}

#[test]
fn the_same_thing_is_not_asked_twice() {
    let mut details = catalog();
    // "Outside" is on the photos of "Outdoors" but two.
    details.tags.push(TagName { id: 7, name: "Outside".into(), person: false });
    for i in 4..100 {
        if details.photos[i].tags.contains(&1) {
            details.photos[i].tags.push(3);
        }
    }
    let all: Vec<u32> = (0..details.photos.len() as u32).collect();
    assert_eq!(details.telling_facts(&all, 6), [(Fact::Tag(0), 3), (Fact::Tag(1), 51)]);
}

#[test]
fn months_run_around_new_year() {
    let mut details = catalog();
    for (i, taken) in ["2018-12-20T10:00:00", "2019-01-03T10:00:00", "2020-02-01T10:00:00"].iter().enumerate() {
        details.photos[i] = photo(taken, None, &[]);
    }
    assert!(said(&details, &[0, 1, 2]).contains(&"December to February".to_string()));
    let winter = Fact::Months(12, 2);
    assert_eq!(details.holds(&winter, 1), Some(true));
    assert_eq!(details.holds(&Fact::Months(6, 9), 1), Some(false));
    assert_eq!(details.holds(&winter, 3), None, "no date");
}

#[test]
fn what_the_catalog_cannot_tell_is_no_yes() {
    let details = catalog();
    let when = |so| [Condition { fact: Fact::Years(2018, 2020), so }];
    assert!(!details.allows(&when(true), 3), "it must be so, and nobody knows");
    assert!(details.allows(&when(false), 3), "it must not, and nothing says it is");
}

#[test]
fn a_day_is_read_as_the_catalog_writes_it() {
    assert_eq!(Day::parse("2019-08-17T20:41:03"), Some(Day { year: 2019, month: 8, day: 17 }));
    for no in ["", "0000-00-00T00:00:00", "2019-13-01T00:00:00", "2019", "août 2019 12"] {
        assert_eq!(Day::parse(no), None, "{no}");
    }
}

//! The words typed in the search box, as a filter over photos.
//!
//! Every word must be found, each in any of: the file's name (not its folders), its IPTC title,
//! headline and description, its city, state and country, or a tag's path. A tag's path holds
//! its parents' names, so "birds" also finds what is tagged `Animals/Birds/Owl`. A word is found
//! anywhere inside another one, whatever its case.
//!
//! An accent counts however it is stored: a Mac writes "å" in a file name as two characters, an
//! "a" and a ring, where nearly everything else writes one. Each word is looked for both ways.
//!
//! This is a scan, on purpose: a word inside a word is something no index of SQLite's answers,
//! and the scan is fast enough (`docs/marking-and-finding.md` has the measurement).

use rusqlite::ToSql;

/// The most words one search looks for; a pasted page is not a search.
const MAX_WORDS: usize = 16;

const TEXT_COLUMNS: [&str; 6] =
    ["iptc_title", "iptc_headline", "iptc_description", "iptc_city", "iptc_state", "iptc_country"];

/// The words of `text`, each once, in lower case, their accents as one character.
fn words(text: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let one = icu_normalizer::ComposingNormalizerBorrowed::new_nfc();
    for word in text.split_whitespace().map(|w| one.normalize(&w.to_lowercase()).into_owned()) {
        if !words.contains(&word) {
            words.push(word);
        }
    }
    words.truncate(MAX_WORDS);
    words
}

/// `word` as it may be stored: as it is, and with its accents as characters of their own when it
/// has any.
fn spellings(word: String) -> Vec<String> {
    let apart = icu_normalizer::DecomposingNormalizerBorrowed::new_nfd().normalize(&word).into_owned();
    if apart == word {
        vec![word]
    } else {
        vec![word, apart]
    }
}

/// A word as SQLite patterns: a `LIKE`, and a `GLOB` where that one is not enough.
///
/// `LIKE` ignores case for A–Z only, so "ålesund" would miss "Ålesund". A word with other
/// letters has any character in their place in the `LIKE`, and the `GLOB`, which is slow, then
/// looks at what is left with both cases of each letter named.
struct Word {
    like: String,
    glob: Option<String>,
}

impl Word {
    /// `word` is in lower case.
    fn new(word: &str) -> Self {
        let mut like = String::from("%");
        let mut glob = String::from("*");
        for c in word.chars() {
            match c {
                '%' | '_' | '\\' => like.extend(['\\', c]),
                c if c.is_ascii() => like.push(c),
                _ => like.push('_'),
            }
            let upper: Vec<char> = c.to_uppercase().collect();
            match upper[..] {
                [u] if u != c => glob.extend(['[', c, u, ']']),
                _ if matches!(c, '*' | '?' | '[') => glob.extend(['[', c, ']']),
                _ => glob.push(c),
            }
        }
        like.push('%');
        glob.push('*');
        Word { like, glob: (!word.is_ascii()).then_some(glob) }
    }

    /// `expr` holds the word.
    fn in_text(&self, expr: &str, binds: &mut Vec<Box<dyn ToSql>>) -> String {
        binds.push(Box::new(self.like.clone()));
        let like = format!("{expr} LIKE ? ESCAPE '\\'");
        let Some(glob) = &self.glob else { return like };
        binds.push(Box::new(glob.clone()));
        format!("({like} AND {expr} GLOB ?)")
    }
}

/// Whether `text` asks for anything.
pub(super) fn is_search(text: &str) -> bool {
    !text.trim().is_empty()
}

/// Restrict `p` to the photos in which every word of `text` is found, of those that `cheap`
/// (predicates on `p`, with their binds) leaves.
///
/// The search is a subquery of its own, so it reads the photos in the order they are stored.
/// Tested inside the list's own statement it ran in the list's order, by date, which fetches
/// every row from somewhere else: five times slower.
pub(super) fn matching(
    text: &str,
    (mut all, cheap_binds): (Vec<String>, Vec<Box<dyn ToSql>>),
    wheres: &mut Vec<String>,
    binds: &mut Vec<Box<dyn ToSql>>,
) {
    binds.extend(cheap_binds);
    for word in words(text) {
        let mut any = Vec::new();
        for word in spellings(word) {
            let pattern = Word::new(&word);
            // The whole path first: cheap, and it rules nearly every row out before the file
            // name is cut from it (`rtrim` takes the trailing characters that are not a slash).
            any.push(format!(
                "({} AND {})",
                pattern.in_text("p.path", binds),
                pattern.in_text("substr(p.path, length(rtrim(p.path, replace(p.path, '/', ''))) + 1)", binds),
            ));
            any.extend(TEXT_COLUMNS.iter().map(|column| pattern.in_text(&format!("p.{column}"), binds)));
            // `full_path_norm` is already lower case, in every script. NOT INDEXED reads the tag
            // links straight through: a word that is in most tags took five times as long by
            // index, and one that is in few loses about 10 ms.
            any.push(
                "p.id IN (SELECT pt.photo_id FROM photo_tags pt NOT INDEXED \
                 WHERE pt.tag_id IN (SELECT id FROM tags WHERE instr(full_path_norm, ?) > 0))"
                    .into(),
            );
            binds.push(Box::new(word));
        }
        all.push(format!("({})", any.join(" OR ")));
    }
    // This `p` is the subquery's own, not the list's.
    wheres.push(format!(
        "p.id IN (SELECT p.id FROM photos_visible p WHERE p.stack_parent_id IS NULL AND {})",
        all.join(" AND ")
    ));
}

#[cfg(test)]
mod tests {
    use crate::catalog::{Catalog, PhotoQuery, PhotoSort};
    use rusqlite::params;

    fn catalog(tag: &str) -> (Catalog, crate::test_support::TestSubPath) {
        let dir = crate::test_support::TestTmpDir::new(&format!("search-{tag}"));
        let root = dir.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        (Catalog::open(&dir.join("test.chairphoto"), &root).unwrap(), dir.into_subpath("photos"))
    }

    fn photo(cat: &Catalog, root: &std::path::Path, path: &str, column: &str, value: &str) -> i64 {
        let id = cat.upsert_photo(&root.join(path), None, 1, 10).unwrap().id;
        cat.conn.execute(&format!("UPDATE photos SET {column} = ?1 WHERE id = ?2"), params![value, id]).unwrap();
        id
    }

    fn find(cat: &Catalog, text: &str) -> Vec<i64> {
        let query = PhotoQuery { search: text.into(), ..Default::default() };
        let mut ids: Vec<i64> = cat.list_photos(&query).unwrap().iter().map(|p| p.id).collect();
        ids.sort_unstable();
        assert_eq!(cat.count_photos(&query).unwrap(), ids.len(), "{text}: the count agrees");
        ids
    }

    #[test]
    fn a_word_is_found_in_the_name_the_text_the_place_and_the_tags() {
        let (cat, root) = catalog("places");
        let name = photo(&cat, &root, "2025/DSC_0042.ARW", "iptc_title", "");
        let title = photo(&cat, &root, "2025/a.arw", "iptc_title", "Morning light");
        let caption = photo(&cat, &root, "2025/b.arw", "iptc_description", "An owl, at last");
        let city = photo(&cat, &root, "2025/c.arw", "iptc_city", "Ålesund");
        let country = photo(&cat, &root, "2025/d.arw", "iptc_country", "Norway");
        let tagged = photo(&cat, &root, "2025/e.arw", "iptc_title", "");
        cat.assign_tag(tagged, cat.create_tag("Animals/Birds/Hønsehauk").unwrap()).unwrap();

        assert_eq!(find(&cat, "dsc_0042"), [name]);
        assert_eq!(find(&cat, "0042.arw"), [name]);
        assert_eq!(find(&cat, "LIGHT"), [title]);
        assert_eq!(find(&cat, "owl"), [caption]);
        assert_eq!(find(&cat, "ålesund"), [city]);
        assert_eq!(find(&cat, "ÅLESUND"), [city]);
        assert_eq!(find(&cat, "norw"), [country]);
        assert_eq!(find(&cat, "birds"), [tagged], "a parent tag");
        assert_eq!(find(&cat, "HØNSE"), [tagged]);
        assert_eq!(find(&cat, "2025"), [] as [i64; 0], "a folder is not the file's name");
        assert_eq!(find(&cat, "  ").len(), 6, "blank finds everything");
    }

    /// A Mac stores "å" in a file name as an "a" and a ring.
    #[test]
    fn an_accent_is_found_however_it_is_stored() {
        let (cat, root) = catalog("accents");
        let mac = photo(&cat, &root, "A\u{30a}lesund.arw", "iptc_title", "");
        let other = photo(&cat, &root, "\u{c5}lesund-2.arw", "iptc_title", "");
        let tagged = photo(&cat, &root, "c.arw", "iptc_title", "");
        cat.assign_tag(tagged, cat.create_tag("Cafe\u{301}").unwrap()).unwrap();
        for typed in ["\u{e5}lesund", "a\u{30a}lesund", "\u{c5}LES"] {
            assert_eq!(find(&cat, typed), [mac, other], "{typed}");
        }
        assert_eq!(find(&cat, "caf\u{e9}"), [tagged]);
    }

    #[test]
    fn every_word_must_be_found_and_signs_are_only_signs() {
        let (cat, root) = catalog("words");
        let both = photo(&cat, &root, "owl_1.arw", "iptc_city", "Bergen");
        let one = photo(&cat, &root, "owl-2.arw", "iptc_city", "Oslo");
        let odd = photo(&cat, &root, "c.arw", "iptc_title", "100% [sic] ø* \\");
        assert_eq!(find(&cat, "bergen owl"), [both]);
        assert_eq!(find(&cat, "owl"), [both, one]);
        assert_eq!(find(&cat, "owl_"), [both], "_ is not any character");
        assert_eq!(find(&cat, "%"), [odd]);
        assert_eq!(find(&cat, "[sic]"), [odd]);
        assert_eq!(find(&cat, "ø*"), [odd]);
        assert_eq!(find(&cat, "ø?"), [] as [i64; 0]);
        assert_eq!(find(&cat, "\\"), [odd]);
        assert_eq!(find(&cat, "' OR 1=1"), [] as [i64; 0]);
        find(&cat, &(0..5_000).map(|i| format!("w{i} ")).collect::<String>());
    }

    #[test]
    fn stars_dates_and_words_combine() {
        let (cat, root) = catalog("combine");
        let mut ids = Vec::new();
        for (i, (time, rating)) in
            [("2025-07-17T12:00:00", 5), ("2025-07-18T12:00:00", 3), ("2025-07-18T23:59:59", 2)].iter().enumerate()
        {
            let id = photo(&cat, &root, &format!("owl{i}.arw"), "capture_time", time);
            cat.conn.execute("UPDATE photos SET rating = ?1 WHERE id = ?2", params![rating, id]).unwrap();
            ids.push(id);
        }
        let day = PhotoQuery {
            date_from: Some("2025-07-18".into()),
            date_to: Some("2025-07-18".into()),
            sort: PhotoSort::Date,
            ..Default::default()
        };
        let list = |q: &PhotoQuery| cat.list_photos(q).unwrap().iter().map(|p| p.id).collect::<Vec<_>>();
        assert_eq!(list(&day), ids[1..]);
        assert_eq!(list(&PhotoQuery { min_rating: 3, ..day.clone() }), [ids[1]]);
        assert_eq!(list(&PhotoQuery { min_rating: 3, ..Default::default() }), ids[..2]);
        assert_eq!(list(&PhotoQuery { search: "owl2".into(), ..day.clone() }), [ids[2]]);
        assert!(cat.list_photos(&PhotoQuery { date_to: Some("soon".into()), ..day }).is_err());
    }

    /// A camera with an unset clock writes zeros: that is no day, and in no range. The last day
    /// there is has a whole day too.
    #[test]
    fn an_unset_clock_is_on_no_day_and_the_last_day_counts() {
        let (cat, root) = catalog("clock");
        photo(&cat, &root, "a.arw", "capture_time", "0000-00-00T00:00:00");
        let real = photo(&cat, &root, "b.arw", "capture_time", "2025-07-18T12:00:00");
        let last = photo(&cat, &root, "c.arw", "capture_time", "9999-12-31T12:00:00");
        photo(&cat, &root, "d.arw", "iptc_title", "no time at all");
        let to = |day: &str| {
            let q = PhotoQuery { date_to: Some(day.into()), sort: PhotoSort::Date, ..Default::default() };
            cat.list_photos(&q).unwrap().iter().map(|p| p.id).collect::<Vec<_>>()
        };
        assert_eq!(to("2025-07-18"), [real]);
        assert_eq!(to("9999-12-31"), [real, last]);
    }

    /// `docs/performance-harness.md`, "Search": a catalog of `CHAIRPHOTO_PERF_PHOTOS` rows
    /// (default 168,000) with text in them, and what each search costs.
    #[test]
    #[ignore = "large synthetic catalog; see docs/performance-harness.md"]
    fn search_at_scale() {
        let photos: i64 = std::env::var("CHAIRPHOTO_PERF_PHOTOS").ok().and_then(|v| v.parse().ok()).unwrap_or(168_000);
        let (cat, _root) = catalog("scale");
        let tags: Vec<i64> =
            (0..2_000).map(|i| cat.create_tag(&format!("Subject {}/Kind {i}", i % 20)).unwrap()).collect();
        let tx = cat.conn.unchecked_transaction().unwrap();
        for i in 1..=photos {
            tx.execute(
                "INSERT INTO photos(id, uuid, path, mtime_ns, size, extension, capture_time, camera_model, lens,
                    rating, iptc_title, iptc_description, iptc_city, iptc_state, iptc_country, iptc_creator,
                    iptc_copyright, metadata_ready, created_at, updated_at)
                 VALUES(?1, ?2, ?3, ?1, 25000000, 'arw', ?4, 'ILCE-7RM6', 'FE 24-70mm F2.8 GM II', ?5, ?6, ?7, ?8,
                    'Region', 'Norway', 'A Photographer', '(c) A Photographer', 1, 0, 0)",
                params![
                    i,
                    uuid::Uuid::new_v4().to_string(),
                    format!("{}/{:02}/{:02}/DSC{i:06}.ARW", 2015 + i % 11, 1 + i % 12, 1 + i % 28),
                    format!("{}-{:02}-{:02}T{:02}:{:02}:00", 2015 + i % 11, 1 + i % 12, 1 + i % 28, i % 24, i % 60),
                    i % 6,
                    if i % 5 == 0 { format!("Title {i}") } else { String::new() },
                    if i % 3 == 0 {
                        format!("A longer description of what is going on in this photo, number {i}, for the caption.")
                    } else {
                        String::new()
                    },
                    ["Bergen", "Oslo", "Ålesund", ""][(i % 4) as usize],
                ],
            )
            .unwrap();
            for k in [i * 7, i * 13 + 1] {
                tx.execute(
                    "INSERT OR IGNORE INTO photo_tags(photo_id, tag_id, created_at) VALUES(?1, ?2, 0)",
                    params![i, tags[(k % 2_000) as usize]],
                )
                .unwrap();
            }
        }
        tx.commit().unwrap();
        cat.optimize();
        let day = |s: &str| Some(s.to_string());
        let cases = [
            ("no filter", PhotoQuery::default()),
            ("nothing found", PhotoQuery { search: "zebra".into(), ..Default::default() }),
            ("one file name", PhotoQuery { search: "dsc016799".into(), ..Default::default() }),
            ("a word in every tag", PhotoQuery { search: "kind 77".into(), ..Default::default() }),
            ("a tag tree of 100", PhotoQuery { search: "subject 7/kind".into(), ..Default::default() }),
            ("not A-Z", PhotoQuery { search: "hønsehauk".into(), ..Default::default() }),
            ("three words", PhotoQuery { search: "bergen caption 1679".into(), ..Default::default() }),
            ("a quarter of all", PhotoQuery { search: "ålesund".into(), ..Default::default() }),
            ("everything", PhotoQuery { search: "arw".into(), ..Default::default() }),
            ("5 stars", PhotoQuery { min_rating: 5, ..Default::default() }),
            ("one month", PhotoQuery { date_from: day("2020-03-01"), date_to: day("2020-03-31"), ..Default::default() }),
            (
                "words, stars, dates",
                PhotoQuery {
                    search: "bergen".into(),
                    min_rating: 4,
                    date_from: day("2020-01-01"),
                    date_to: day("2020-12-31"),
                    ..Default::default()
                },
            ),
        ];
        // This thread's own time on a processor: on a busy machine the elapsed time is mostly
        // waiting for one. Linux only; 0 elsewhere.
        let cpu_ms = || {
            let stat = std::fs::read_to_string("/proc/thread-self/schedstat").unwrap_or_default();
            stat.split(' ').next().and_then(|ns| ns.parse::<f64>().ok()).unwrap_or(0.) / 1e6
        };
        println!("{photos} photos; median of 5, all matching rows read");
        for (name, query) in cases {
            let mut ms: Vec<f64> = Vec::new();
            let mut cpu: Vec<f64> = Vec::new();
            let mut found = 0;
            for _ in 0..5 {
                let (began, cpu_began) = (std::time::Instant::now(), cpu_ms());
                found = cat.list_photos(&query).unwrap().len();
                ms.push(began.elapsed().as_secs_f64() * 1e3);
                cpu.push(cpu_ms() - cpu_began);
            }
            let first = ms[0];
            ms.sort_by(f64::total_cmp);
            cpu.sort_by(f64::total_cmp);
            println!("{name:<22} {found:>7} found  {:>7.1} ms (first {first:.1}), {:>7.1} ms of processor", ms[2], cpu[2]);
        }
    }
}

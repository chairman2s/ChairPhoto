//! What a photo is called on the server: its title, and the name of its file in an album.
//! The rules are the server's own (`uploads.py`: `_checked` and `label`), so what this makes
//! is taken as it is and never tidied into something else.

use super::shape::Shape;
use icu_properties::props::GeneralCategory;
use icu_properties::CodePointMapData;

/// The longest title the server takes, in characters.
const MAX_TITLE: usize = 200;
/// The longest file name it takes, in characters and in bytes.
const MAX_NAME: (usize, usize) = (180, 230);
/// What a file name may not hold; each becomes `-`.
const FORBIDDEN: &[char] = &['/', '\\', ':', '*', '?', '"', '<', '>', '|'];

/// `text` in the form the server keeps: composed (NFC), one space for every run of white
/// space, and without what does not print, which it would refuse.
fn tidy(text: &str) -> String {
    let printing: String =
        text.chars().map(|c| if c.is_whitespace() { ' ' } else { c }).filter(|&c| c == ' ' || prints(c)).collect();
    let composed = icu_normalizer::ComposingNormalizerBorrowed::new_nfc().normalize(&printing).into_owned();
    composed.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `c`, not a space, prints: Python's `isprintable`, which is the server's test. It
/// goes by the Unicode category, so a joined emoji loses its (invisible) joiners.
fn prints(c: char) -> bool {
    use GeneralCategory::*;
    let category = CodePointMapData::<GeneralCategory>::new().get(c);
    !matches!(
        category,
        Control | Format | Surrogate | PrivateUse | Unassigned | LineSeparator | ParagraphSeparator | SpaceSeparator
    )
}

/// The title to send: `title` tidied, else the original's file name without its extension.
pub fn title(title: &str, original_stem: &str) -> String {
    [title, original_stem]
        .into_iter()
        .map(|t| tidy(t).chars().take(MAX_TITLE).collect::<String>().trim_end().to_string())
        .find(|t| !t.is_empty())
        .unwrap_or_else(|| "Photo".into())
}

/// `<title> (9x16).jpg`, or `<title>.jpg` for a whole photo: a name `taken` does not know,
/// numbered when it must be (`Sunset 2 (9x16).jpg`).
pub fn file_name(title: &str, shape: Option<Shape>, taken: impl Fn(&str) -> bool) -> String {
    let safe: String = tidy(title).chars().map(|c| if FORBIDDEN.contains(&c) { '-' } else { c }).collect();
    let safe = safe.trim_start_matches(['.', '~', ' ']);
    let safe = if safe.is_empty() { "Photo" } else { safe };
    let tag = shape.map(|s| format!(" ({s})")).unwrap_or_default();
    (1u32..)
        .map(|n| {
            let end = if n == 1 { format!("{tag}.jpg") } else { format!(" {n}{tag}.jpg") };
            format!("{}{end}", shortened(safe, MAX_NAME.0 - end.len(), MAX_NAME.1 - end.len()))
        })
        .find(|name| !taken(name))
        .expect("some number is free")
}

/// As much of `text` as fits in this many characters and bytes, not ending in a space.
fn shortened(text: &str, chars: usize, bytes: usize) -> &str {
    let end = text.char_indices().map(|(i, c)| i + c.len_utf8()).take(chars).take_while(|&end| end <= bytes).last();
    text[..end.unwrap_or(0)].trim_end()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nine() -> Option<Shape> {
        Shape::new(9, 16)
    }

    #[test]
    fn a_title_is_the_photos_or_its_file_name() {
        assert_eq!(title("  Sol\r\nover\tsjøen ", "DSC1"), "Sol over sjøen");
        assert_eq!(title(" \n", "DSC1"), "DSC1");
        assert_eq!(title("", ""), "Photo");
        assert_eq!(title(&"é".repeat(500), "").chars().count(), 200);
        assert_eq!(title("A\u{30a}re \u{200b}x\u{0}y", ""), "Åre xy", "composed, and only what prints");
        assert_eq!(title("\"Hei\" it's a \\ 雪 🎄", ""), "\"Hei\" it's a \\ 雪 🎄");
    }

    #[test]
    fn a_name_says_its_shape_and_holds_nothing_the_server_refuses() {
        let free = |_: &str| false;
        assert_eq!(file_name("Sunset", nine(), free), "Sunset (9x16).jpg");
        assert_eq!(file_name("Sunset", None, free), "Sunset.jpg");
        assert_eq!(file_name("Jul/Nyttår: \"beste\"?", None, free), "Jul-Nyttår- -beste--.jpg");
        assert_eq!(file_name(".. ~x\ny", nine(), free), "x y (9x16).jpg");
        assert_eq!(file_name("...", None, free), "Photo.jpg");
    }

    #[test]
    fn a_taken_name_is_numbered() {
        let there = ["Sunset (9x16).jpg", "Sunset 2 (9x16).jpg"];
        assert_eq!(file_name("Sunset", nine(), |n| there.contains(&n)), "Sunset 3 (9x16).jpg");
        assert_eq!(file_name("Sunset", None, |n| there.contains(&n)), "Sunset.jpg");
    }

    #[test]
    fn a_long_name_is_cut_and_keeps_its_ending() {
        for text in ["x", "é", "雪", "🎄"] {
            let long = text.repeat(400);
            let first = file_name(&long, nine(), |_| false);
            let second = file_name(&long, nine(), |n| n == first);
            assert!(first.ends_with(" (9x16).jpg") && second.ends_with(" 2 (9x16).jpg"), "{first} {second}");
            for name in [first, second] {
                assert!(name.chars().count() <= 180 && name.len() <= 230, "{}", name.len());
            }
        }
    }
}

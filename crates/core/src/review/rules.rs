//! What a guest may send: lengths, counts and characters. Every text from the network goes
//! through [`clean_name`] or [`clean_label`] before it is kept, shown or compared.
//!
//! A cleaned text is still **untrusted**: it is data for a parameterised SQL statement, text
//! for `textContent` on the pages, and a string for GPUI. It is never a path, never SQL, never
//! HTML. What cleaning guarantees is that it is short, on one line, and has no character that
//! hides or reorders what the owner reads before accepting it.

/// The most photos one review shows: their copies are held in memory.
pub const MAX_PHOTOS: usize = 300;
/// The most guests in the room at once. A guest the owner removed leaves a place free.
pub const MAX_GUESTS: usize = 24;
/// How often one device may join one review (a phone handed around, a page reloaded in a
/// private window).
pub const JOINS_PER_DEVICE: u32 = 6;
/// A guest's name, in characters.
pub const NAME_CHARS: usize = 24;
/// A suggested tag or a person's name, in characters.
pub const LABEL_CHARS: usize = 40;
/// Tags one guest may suggest for one photo.
pub const TAGS_PER_PHOTO: usize = 12;
/// Tags one guest may suggest in a whole review. With [`MAX_GUESTS`] this bounds what the
/// owner is asked to decide afterwards, and what the app reads under the catalog lock.
pub const TAGS_PER_GUEST: usize = 60;
/// Different tags all guests together may suggest in one review, beside those on the photos.
pub const TAGS_PER_REVIEW: usize = 300;
/// What one device may ask of the TV's address in a minute.
pub const TV_PER_MINUTE: u32 = 600;
/// What one guest may send in a minute before the rest is refused.
pub const ACTIONS_PER_MINUTE: u32 = 600;
/// A request's body, in bytes: the longest is a tag of [`LABEL_CHARS`] characters as JSON.
pub const BODY_BYTES: usize = 2 * 1024;
/// A request's first line and headers, in bytes.
pub const HEAD_BYTES: usize = 8 * 1024;
/// Wrong addresses one device may ask for before it is no longer answered in this review.
pub const WRONG_TRIES: u32 = 20;

/// Whether a character is kept. Left out: controls, line and paragraph separators, the
/// characters that reorder text or are invisible (bidirectional marks and overrides, zero
/// width, variation and tag characters), private use, and the non-characters.
fn kept(c: char) -> bool {
    if c.is_control() {
        return false;
    }
    !matches!(
        c as u32,
        0x00AD
            | 0x034F
            | 0x061C
            | 0x115F..=0x1160
            | 0x17B4..=0x17B5
            | 0x180B..=0x180F
            | 0x200B..=0x200F
            | 0x2028..=0x202E
            | 0x2060..=0x206F
            | 0x3164
            | 0xFE00..=0xFE0F
            | 0xFEFF
            | 0xFFA0
            | 0xFFF0..=0xFFFF
            | 0x1D173..=0x1D17A
            | 0xE0000..=0xE0FFF
            | 0xE000..=0xF8FF
            | 0xF0000..=0x10FFFF
    ) && (c as u32) & 0xFFFE != 0xFFFE
}

/// `text` on one line, without what [`kept`] leaves out, with runs of white space as one
/// space. `None` when nothing is left or it is longer than `max` characters: too long is
/// refused, not cut, so nobody is recorded as having said half of what they typed.
fn clean(text: &str, max: usize, also_out: &[char]) -> Option<String> {
    // Before any work proportional to it: four bytes a character at most, and room for the
    // white space that goes.
    if text.len() > max * 16 {
        return None;
    }
    let mut out = String::new();
    let mut gap = false;
    for c in text.chars() {
        if c.is_whitespace() || also_out.contains(&c) {
            gap = true;
        } else if kept(c) {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(c);
        }
    }
    (!out.is_empty() && out.chars().count() <= max).then_some(out)
}

/// A guest's name as it is kept.
pub fn clean_name(text: &str) -> Option<String> {
    clean(text, NAME_CHARS, &[])
}

/// A suggested tag or a person's name as it is kept: one level, so without the tag tree's
/// `/` (and `\`, which some programs read as one), and without a hashtag's `#` in front.
pub fn clean_label(text: &str) -> Option<String> {
    let cleaned = clean(text, LABEL_CHARS, &['/', '\\', '|'])?;
    let bare = cleaned.trim_start_matches('#').trim_start();
    (!bare.is_empty()).then(|| bare.to_string())
}

/// Whether two labels are the same to a reader: letter case aside.
pub fn same_label(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_one_short_line() {
        assert_eq!(clean_name("  Oma \t Ruth\n").as_deref(), Some("Oma Ruth"));
        assert_eq!(clean_name("").as_deref(), None);
        assert_eq!(clean_name(" \n\t ").as_deref(), None);
        assert_eq!(clean_name(&"a".repeat(NAME_CHARS)).map(|n| n.len()), Some(NAME_CHARS));
        assert_eq!(clean_name(&"a".repeat(NAME_CHARS + 1)), None, "too long is refused, not cut");
        assert_eq!(clean_name(&"ä".repeat(NAME_CHARS)).map(|n| n.chars().count()), Some(NAME_CHARS), "characters, not bytes");
        assert_eq!(clean_name(&" ".repeat(1_000_000)), None, "refused before it is read");
    }

    #[test]
    fn what_hides_or_reorders_text_is_left_out() {
        // A right-to-left override would show "gpj.exe" as "exe.jpg" in a list.
        assert_eq!(clean_name("An\u{202E}na").as_deref(), Some("Anna"));
        assert_eq!(clean_name("A\u{200B}n\u{FEFF}n\u{0000}a\u{007F}").as_deref(), Some("Anna"));
        assert_eq!(clean_name("\u{E0041}\u{F0000}\u{FFFF}"), None);
        assert_eq!(clean_name("Zoë 🎄").as_deref(), Some("Zoë 🎄"), "letters and pictures stay");
        assert_eq!(clean_name("<b>Tom</b>").as_deref(), Some("<b>Tom</b>"), "markup is text: the pages and the app never read it as markup");
    }

    #[test]
    fn a_label_is_one_level_of_the_tag_tree() {
        assert_eq!(clean_label("People/Oma Ruth").as_deref(), Some("People Oma Ruth"));
        assert_eq!(clean_label("a\\b|c").as_deref(), Some("a b c"));
        assert_eq!(clean_label("#christmas").as_deref(), Some("christmas"));
        assert_eq!(clean_label("# / "), None);
        assert_eq!(clean_label("///"), None);
        assert_eq!(clean_label(&"x".repeat(LABEL_CHARS + 1)), None);
        assert_eq!(clean_label("'); DROP TABLE photos;--").as_deref(), Some("'); DROP TABLE photos;--"), "SQL is text: it only ever is a parameter");
    }

    #[test]
    fn labels_compare_without_case() {
        assert!(same_label("Christmas", "christmas"));
        assert!(same_label("ÄPFEL", "äpfel"));
        assert!(!same_label("tree", "trees"));
    }
}

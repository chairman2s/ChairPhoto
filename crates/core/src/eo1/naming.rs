//! What the EO1 module calls things on the share: album folders and the files in them. Pure,
//! compiled in every build. See docs/eo1.md ("Delivery and sync").
//!
//! The server shows a file's name, without its extension, as the picture's title, and every
//! folder directly under its library as an album. So names are meant to be read, and they
//! must be safe on an SMB share: the characters Windows forbids (`/ \ : * ? " < > |`) become
//! `-`, control characters go, and a name never starts with `.` (the server skips hidden
//! entries) or `@` (it skips NAS folders like `@eaDir`).

/// The characters a name on the share may not hold, each replaced by `-`.
const FORBIDDEN: &[char] = &['/', '\\', ':', '*', '?', '"', '<', '>', '|'];

/// The longest label (title part of a file name, or an album name), in characters. Keeps a
/// whole file name well under the 255 bytes SMB allows, even in a multi-byte script.
const MAX_LABEL_CHARS: usize = 80;

/// `name` made safe for the share (see the module docs), or `None` when nothing is left.
pub fn sanitize(name: &str) -> Option<String> {
    let replaced: String = name
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !c.is_control())
        .map(|c| if FORBIDDEN.contains(&c) { '-' } else { c })
        .collect();
    let collapsed = replaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_start_matches(['.', '@']).trim();
    let limited: String = trimmed.chars().take(MAX_LABEL_CHARS).collect();
    // A name ending in a dot or space is not reachable on SMB.
    let limited = limited.trim_end_matches(['.', ' ']).to_string();
    (!limited.is_empty()).then_some(limited)
}

/// The EO1 album a ChairPhoto album goes to by default: its name, sanitized.
pub fn default_album_name(album_name: &str) -> String {
    sanitize(album_name).unwrap_or_else(|| "ChairPhoto".to_string())
}

/// The version a record and a crop are kept for: the version id, or 0 for the unedited
/// original. Per catalog, so never part of a file name.
pub fn version_key(version_id: Option<i64>) -> i64 {
    version_id.unwrap_or(0)
}

/// The date part of a file name, `YYYY-MM-DD`, from a capture time as the catalog stores it
/// (`2024-12-24 18:30:00`, `2024-12-24T18:30:00`, or EXIF's `2024:12:24 18:30:00`).
/// `undated` when there is none or it does not read as a date.
pub fn date_part(capture_time: Option<&str>) -> String {
    let Some(t) = capture_time.map(str::trim) else { return "undated".into() };
    let digits: Vec<&str> = t.get(..10).map(|d| d.split(['-', ':']).collect()).unwrap_or_default();
    match digits.as_slice() {
        [y, m, d] if y.len() == 4 && m.len() == 2 && d.len() == 2 && [y, m, d].iter().all(|p| p.chars().all(|c| c.is_ascii_digit())) => {
            format!("{y}-{m}-{d}")
        }
        _ => "undated".into(),
    }
}

/// `<capture date> <title or original name> [<photo uuid>].jpg`. The bracketed UUID keeps
/// the name unique and stable; the rest is what the server page shows.
///
/// The UUID is the photo's identity in every catalog (AGENTS.md "Photo identity"), so two
/// catalogs holding the same photo (a laptop's and a desktop's) name its file alike, and the
/// second finds the first's file instead of putting a duplicate on the frame. Row ids and
/// version ids are per catalog and stay out of the name: a cover-version change rewrites
/// the file under the same name; a title or date change renames it.
pub fn file_name(capture_time: Option<&str>, title: &str, original_stem: &str, photo_uuid: &str) -> String {
    let label = sanitize(title).or_else(|| sanitize(original_stem)).unwrap_or_else(|| "photo".into());
    format!("{} {label} [{}].jpg", date_part(capture_time), photo_uuid.to_lowercase())
}

/// The temporary name a file is written under before it is renamed into place: the server
/// ignores `.part` files, so it never sees half a picture.
pub fn part_name(file_name: &str) -> String {
    format!("{file_name}.part")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbidden_characters_become_dashes_and_hidden_prefixes_go() {
        assert_eq!(sanitize(r#"Jul/Nyttår: "beste" <*?|\>"#).unwrap(), "Jul-Nyttår- -beste- ------");
        assert_eq!(sanitize("..hidden").unwrap(), "hidden");
        assert_eq!(sanitize("@eaDir").unwrap(), "eaDir");
        assert_eq!(sanitize("  two\tspaces\nhere  ").unwrap(), "two spaces here");
        assert_eq!(sanitize("trailing dot."), Some("trailing dot".into()));
        assert_eq!(sanitize(" . "), None);
        assert_eq!(sanitize(&"x".repeat(300)).unwrap().chars().count(), MAX_LABEL_CHARS);
        assert_eq!(default_album_name("///"), "---");
        assert_eq!(default_album_name(""), "ChairPhoto");
    }

    #[test]
    fn file_names_carry_date_title_and_the_photo_uuid() {
        const U: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
        assert_eq!(
            file_name(Some("2024-12-24 18:30:00"), "Julaften", "DSC01234", U),
            "2024-12-24 Julaften [0f8fad5b-d9cb-469f-a165-70867728950e].jpg"
        );
        assert_eq!(file_name(Some("2024:12:24 18:30:00"), "", "DSC01234", U), format!("2024-12-24 DSC01234 [{U}].jpg"));
        assert_eq!(file_name(None, "A/B", "x", U), format!("undated A-B [{U}].jpg"));
        assert_eq!(file_name(Some("garbage"), "", "", &U.to_uppercase()), format!("undated photo [{U}].jpg"), "lowercase");
        assert_eq!(part_name("a.jpg"), "a.jpg.part");
    }
}

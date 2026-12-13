//! The EO1 frame module's UI logic with no I/O (docs/eo1.md): the preferences form's
//! validation, the linked-albums list's "last sync" line, the status line while a sync runs,
//! and the Set EO1 crop modal's frame geometry (drag and zoom over a fixed 9:16 frame).
//! The crop arithmetic itself is core's (`chairphoto_core::eo1::crop`), shared with the sync.

use chairphoto_core::eo1::crop::{self, CropRect};

/// The long edges the preferences offer (core's `app::eo1::LONG_EDGES`, which needs the
/// `eo1` feature; the form is the same either way).
pub const LONG_EDGES: [u32; 2] = [3840, 1920];
/// The JPEG quality range, and the default.
pub const QUALITY_MIN: u8 = 80;
pub const QUALITY_MAX: u8 = 95;

/// The quality field as a quality: a whole number from [`QUALITY_MIN`] to [`QUALITY_MAX`].
pub fn quality(text: &str) -> Result<u8, String> {
    match text.trim().parse::<u8>() {
        Ok(q) if (QUALITY_MIN..=QUALITY_MAX).contains(&q) => Ok(q),
        _ => Err(format!("JPEG quality is a number from {QUALITY_MIN} to {QUALITY_MAX}.")),
    }
}

/// The server field: empty (no rescan call), or an `http://` / `https://` address.
pub fn server(text: &str) -> Result<String, String> {
    let s = text.trim().trim_end_matches('/');
    if s.is_empty() {
        return Ok(String::new());
    }
    let rest = s.strip_prefix("http://").or_else(|| s.strip_prefix("https://"));
    match rest {
        Some(r) if !r.is_empty() && !r.contains(char::is_whitespace) => Ok(s.to_string()),
        _ => Err("The server address starts with http:// (for example http://192.168.1.13:8090).".into()),
    }
}

/// The status line after Save (or Use this folder): `confirmed` = the EO1 folder was
/// confirmed, `Some(true)` marking it (a new share, or the catalog's own share whose marker
/// was lost), `Some(false)` joining the share its marker names.
pub fn saved_line(confirmed: Option<bool>) -> String {
    match confirmed {
        None => "EO1 settings saved".into(),
        Some(true) => "EO1 settings saved; the EO1 folder is marked for syncing".into(),
        Some(false) => "EO1 settings saved; syncing to the share this EO1 folder holds".into(),
    }
}

/// Whether the folder field (`input`) names the saved EO1 folder (`stored`), however it is
/// written (surrounding spaces, a trailing slash). Use this folder confirms the saved folder
/// only; a different one in the field is confirmed by Save.
pub fn same_folder(input: &str, stored: Option<&str>) -> bool {
    let input = input.trim();
    !input.is_empty() && stored.is_some_and(|s| std::path::Path::new(input) == std::path::Path::new(s.trim()))
}

/// "Last sync: 5 min ago — EO1: Jul — 3 written", or "Never synced".
pub fn last_sync_line(now: i64, at: Option<i64>, result: &str) -> String {
    let Some(at) = at else { return "Never synced".into() };
    let ago = (now - at).max(0);
    let when = match ago {
        0..=59 => "just now".to_string(),
        60..=3599 => format!("{} min ago", ago / 60),
        3600..=86_399 => format!("{} h ago", ago / 3600),
        _ => format!("{} days ago", ago / 86_400),
    };
    if result.is_empty() {
        format!("Last sync: {when}")
    } else {
        format!("Last sync: {when} — {result}")
    }
}

/// The status line while a sync runs: "EO1: Jul — 3/12…".
pub fn progress_line(album: &str, done: usize, total: usize) -> String {
    format!("EO1: {album} — {done}/{total}…")
}

/// The crop modal's view of one photo: the frame's aspect and the 9:16 rectangle on it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CropFrame {
    /// The version's frame, width / height.
    pub aspect: f64,
    pub rect: CropRect,
}

impl CropFrame {
    /// Open on `rect` (the confirmed crop) or the default.
    pub fn new(aspect: f64, rect: Option<CropRect>) -> Self {
        let rect = rect.map(|r| crop::fit(r, aspect)).unwrap_or_else(|| crop::default_crop(aspect, None));
        CropFrame { aspect, rect }
    }

    /// Drag the photo by (`dx`, `dy`) on-screen pixels on a stage that shows the frame
    /// `stage_w`×`stage_h` pixels: the rectangle moves the other way over the photo, as a
    /// photo dragged under a fixed frame does.
    pub fn drag(&mut self, dx: f64, dy: f64, stage_w: f64, stage_h: f64) {
        if stage_w > 0.0 && stage_h > 0.0 {
            self.rect = crop::pan(self.rect, self.aspect, -dx / stage_w, -dy / stage_h);
        }
    }

    /// Move the rectangle by (`dx`, `dy`) on-screen pixels (dragging the frame itself).
    pub fn move_frame(&mut self, dx: f64, dy: f64, stage_w: f64, stage_h: f64) {
        if stage_w > 0.0 && stage_h > 0.0 {
            self.rect = crop::pan(self.rect, self.aspect, dx / stage_w, dy / stage_h);
        }
    }

    /// Zoom by `factor` (above 1 = in): a smaller rectangle about its centre.
    pub fn zoom(&mut self, factor: f64) {
        self.rect = crop::zoom(self.rect, self.aspect, factor);
    }

    /// Back to the default (centred, largest).
    pub fn reset(&mut self) {
        self.rect = crop::default_crop(self.aspect, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_form_validates_quality_and_server() {
        assert_eq!(quality(" 90 "), Ok(90));
        assert!(quality("79").is_err() && quality("96").is_err() && quality("x").is_err());
        assert_eq!(server("").as_deref(), Ok(""));
        assert_eq!(server("http://192.168.1.13:8090/").as_deref(), Ok("http://192.168.1.13:8090"));
        assert!(server("192.168.1.13:8090").is_err());
    }

    #[test]
    fn the_last_sync_line_says_when_and_what() {
        assert_eq!(last_sync_line(1000, None, ""), "Never synced");
        assert_eq!(last_sync_line(1000, Some(990), "EO1: Jul — up to date"), "Last sync: just now — EO1: Jul — up to date");
        assert_eq!(last_sync_line(1000 + 300, Some(1000), ""), "Last sync: 5 min ago");
        assert_eq!(last_sync_line(200_000, Some(0), "x"), "Last sync: 2 days ago — x");
        assert_eq!(progress_line("Jul", 3, 12), "EO1: Jul — 3/12…");
        assert_eq!(saved_line(None), "EO1 settings saved");
        assert!(saved_line(Some(true)).contains("marked"));
        assert!(saved_line(Some(false)).contains("holds"));
    }

    #[test]
    fn the_folder_field_matches_the_saved_folder_however_it_is_written() {
        assert!(same_folder(" /mnt/nas/EO1/ ", Some("/mnt/nas/EO1")));
        assert!(!same_folder("/mnt/nas/EO2", Some("/mnt/nas/EO1")));
        assert!(!same_folder("/mnt/nas/EO1", None));
        assert!(!same_folder("", None), "no folder: nothing to use");
    }

    #[test]
    fn dragging_the_photo_moves_the_frame_the_other_way_and_stays_9_16() {
        let mut f = CropFrame::new(1.5, None);
        let start = f.rect;
        f.drag(100.0, 0.0, 1000.0, 1000.0);
        assert!(f.rect.x < start.x, "photo dragged right: the frame shows more of its left");
        f.zoom(2.0);
        assert!((f.rect.w / f.rect.h * 1.5 - 0.5625).abs() < 1e-9);
        f.move_frame(10_000.0, 10_000.0, 1000.0, 1000.0);
        assert!((f.rect.x + f.rect.w - 1.0).abs() < 1e-9 && (f.rect.y + f.rect.h - 1.0).abs() < 1e-9);
        f.reset();
        assert_eq!(f.rect, crop::default_crop(1.5, None));
    }
}

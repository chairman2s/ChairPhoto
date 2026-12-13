//! What one EO1 sync of one album did, and the status line that says so
//! ("EO1: Christmas — 12 written, 3 removed, 2 need a crop"). Pure, compiled in every build.

use serde::Serialize;

/// The counts of one album's sync (or one Send selection).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    /// Files written: new, or rewritten because their inputs changed.
    pub written: usize,
    /// Files deleted because their photo left the album.
    pub removed: usize,
    /// Square or landscape photos left unsent until their crop is confirmed.
    pub need_crop: usize,
    /// Files written smaller than the frame's 1080×1920.
    pub soft: usize,
    /// Photos whose file was already up to date.
    pub unchanged: usize,
    /// Photos not sent: original offline, a video, or a file of that name the module did not
    /// write.
    pub skipped: usize,
    /// Photos whose render or delete failed.
    pub failed: usize,
}

/// The status line for one album: `EO1: <album> — <counts>`. Counts that are zero are left
/// out; a sync that changed nothing says "up to date".
pub fn summary_line(album: &str, c: &Counts) -> String {
    let mut parts = Vec::new();
    let mut push = |n: usize, what: &str| {
        if n > 0 {
            parts.push(format!("{n} {what}"));
        }
    };
    push(c.written, "written");
    push(c.removed, "removed");
    push(c.need_crop, if c.need_crop == 1 { "needs a crop" } else { "need a crop" });
    push(c.soft, "soft on the frame");
    push(c.skipped, "skipped");
    push(c.failed, "failed");
    if parts.is_empty() {
        parts.push("up to date".into());
    }
    format!("EO1: {album} — {}", parts.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_reads_like_the_spec() {
        let c = Counts { written: 12, removed: 3, need_crop: 2, unchanged: 40, ..Counts::default() };
        assert_eq!(summary_line("Christmas", &c), "EO1: Christmas — 12 written, 3 removed, 2 need a crop");
        assert_eq!(summary_line("Jul", &Counts { unchanged: 3, ..Counts::default() }), "EO1: Jul — up to date");
        let one = Counts { need_crop: 1, soft: 1, skipped: 2, failed: 1, ..Counts::default() };
        assert_eq!(summary_line("Jul", &one), "EO1: Jul — 1 needs a crop, 1 soft on the frame, 2 skipped, 1 failed");
    }
}

//! The ChairFrame publish form's logic with no I/O (docs/chairframe.md): the crop box on
//! the stage, which shapes a photo starts with, which frames play a file, and the lines the
//! form shows. The crop arithmetic is core's (`chairphoto_core::chairframe::crop`), shared
//! with the render, so the box shows what is sent.

use chairphoto_core::chairframe::crop::{self, CropRect};
use chairphoto_core::chairframe::shape::{offered, Cut, Shape};

/// A frame, as far as the form cares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub name: String,
    /// The screen in pixels, `None` when the server does not know it.
    pub size: Option<(u32, u32)>,
    /// The orientation set on the server, when one is.
    pub portrait: Option<bool>,
}

impl Frame {
    /// The screen a shape is offered for: none when it contradicts the orientation set on the
    /// server, which then plays no file of that shape there.
    pub fn screen(&self) -> Option<(u32, u32)> {
        self.size.filter(|&(w, h)| self.portrait.is_none_or(|p| p == (h > w)))
    }

    fn hangs_portrait(&self) -> Option<bool> {
        self.portrait.or_else(|| self.size.filter(|(w, h)| w != h).map(|(w, h)| h > w))
    }

    /// Why no shape is offered for it, if none is.
    pub fn trouble(&self) -> Option<String> {
        let name = &self.name;
        match (self.size, self.portrait) {
            (None, _) => Some(format!("{name}: the server does not know the size of its screen yet.")),
            (Some((w, h)), _) if w == h => Some(format!("{name}: its screen is square, which has no shape to crop to.")),
            (Some((w, h)), Some(portrait)) if portrait != (h > w) => {
                let (set, is) = if portrait { ("portrait", "landscape") } else { ("landscape", "portrait") };
                Some(format!("{name} is set to {set} on the server, but its screen is {is} ({w} × {h}). Correct it there first."))
            }
            _ => None,
        }
    }

    /// What it plays, for the user: "EO1 (1080 × 1920) shows 9:16 and whole portrait photos."
    pub fn accepts(&self, cuts: &[Cut]) -> String {
        let whole = self.hangs_portrait().map(|p| if p { "whole portrait photos" } else { "whole landscape photos" });
        if let Some(trouble) = self.trouble() {
            return whole.map_or(trouble.clone(), |w| format!("{trouble} For now it shows only {w}."));
        }
        let (w, h) = self.size.unwrap_or_default();
        let shapes = cuts.iter().flatten().filter(|s| s.plays_on(w, h)).map(|s| s.label());
        let shows: Vec<String> = shapes.chain(whole.map(Into::into)).collect();
        format!("{} ({w} × {h}) shows {}.", self.name, shows.join(" and "))
    }
}

/// The landscape shapes that can always be cut, whatever frames there are (the owner,
/// 2026-12-25).
const ALWAYS: [(u32, u32); 2] = [(16, 9), (16, 10)];

/// The files that can be made: one for each shape of the frames, the [`ALWAYS`] ones, and the
/// whole photo.
pub fn all_cuts(frames: &[Frame]) -> Vec<Cut> {
    let screens: Vec<_> = frames.iter().map(Frame::screen).collect();
    let mut shapes: Vec<Shape> = offered(&screens).into_iter().map(|o| o.shape).collect();
    for shape in ALWAYS.into_iter().filter_map(|(w, h)| Shape::new(w, h)) {
        if !shapes.contains(&shape) {
            shapes.push(shape);
        }
    }
    shapes.into_iter().map(Some).chain([None]).collect()
}

/// How the user reads a cut: "9:16", or "Whole photo".
pub fn cut_label(cut: Cut) -> String {
    cut.map_or_else(|| "Whole photo".into(), Shape::label)
}

/// The names of the frames that play a file of this cut. `photo`: the whole photo's size, once
/// it is known.
pub fn plays_on(cut: Cut, photo: Option<(u32, u32)>, frames: &[Frame]) -> Vec<&str> {
    let plays = |f: &&Frame| match cut {
        Some(shape) => f.screen().is_some_and(|(w, h)| shape.plays_on(w, h)),
        // One sent whole plays wherever the picture hangs the right way.
        None => photo.is_some_and(|(w, h)| w != h && f.hangs_portrait().is_none_or(|p| p == (h > w))),
    };
    frames.iter().filter(plays).map(|f| f.name.as_str()).collect()
}

/// The frames that have to enlarge this crop.
pub fn soft_on<'a>(rect: CropRect, shape: Shape, photo: (u32, u32), long_edge: u32, frames: &'a [Frame]) -> Vec<&'a str> {
    let (_, _, w, h) = crop::pixel_rect(rect, shape.aspect(), photo.0, photo.1);
    let size = crop::output_size(w, h, shape.aspect(), long_edge);
    let soft = |f: &&Frame| f.screen().is_some_and(|(sw, sh)| shape.plays_on(sw, sh) && crop::soft_on(size, (sw, sh)));
    frames.iter().filter(soft).map(|f| f.name.as_str()).collect()
}

/// The one file a photo starts with: the one that is in the album now (`there`), else the one
/// chosen last time. With several there, the last choice wins. One that was sent there but was
/// changed or deleted on the server (`lost`) is not started with: sending it again is for the
/// user to say. `None`: nothing is chosen.
pub fn starting_cut(offered: &[Cut], there: &[Cut], lost: &[Cut], last: &[Cut]) -> Option<Cut> {
    let from = if there.is_empty() { last } else { there };
    let can = |c: &&Cut| from.contains(c) && !lost.contains(c);
    offered.iter().filter(can).find(|c| last.contains(c)).or_else(|| offered.iter().find(can)).copied()
}

/// The frames that would show this photo twice: they play `cut`, and one of the `others` that
/// are in the album already. A server that does not know shapes (`knows_shapes`) plays every
/// file on each frame that hangs its way.
pub fn shown_twice<'a>(cut: Cut, others: &[Cut], photo: Option<(u32, u32)>, frames: &'a [Frame], knows_shapes: bool) -> Vec<&'a str> {
    let plays = |c: Cut| -> Vec<&'a str> {
        match c {
            Some(shape) if !knows_shapes => {
                let hangs = |f: &&Frame| f.hangs_portrait().is_none_or(|p| p == shape.is_portrait());
                frames.iter().filter(hangs).map(|f| f.name.as_str()).collect()
            }
            _ => plays_on(c, photo, frames),
        }
    };
    let other: Vec<&str> = others.iter().filter(|c| **c != cut).flat_map(|c| plays(*c)).collect();
    plays(cut).into_iter().filter(|name| other.contains(name)).collect()
}

/// The size the stage shows a picture of `aspect` at, inside `max`.
pub fn stage_size(aspect: f64, max: (f64, f64)) -> (f64, f64) {
    let w = max.0.min(max.1 * aspect);
    (w, w / aspect)
}

/// The crop box of one shape on the stage.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CropBox {
    /// The picture's width / height.
    pub aspect: f64,
    pub shape: Shape,
    pub rect: CropRect,
}

impl CropBox {
    /// Move it by on-screen pixels on a stage that shows the picture this large.
    pub fn move_by(&mut self, dx: f64, dy: f64, stage: (f64, f64)) {
        if stage.0 > 0.0 && stage.1 > 0.0 {
            self.rect = crop::pan(self.rect, self.aspect, self.shape.aspect(), dx / stage.0, dy / stage.1);
        }
    }

    /// Zoom in (above 1) or out about its centre.
    pub fn zoom(&mut self, factor: f64) {
        self.rect = crop::zoom(self.rect, self.aspect, self.shape.aspect(), factor);
    }

    /// The largest, centred.
    pub fn reset(&mut self) {
        self.rect = crop::default_crop(self.aspect, self.shape.aspect(), None);
    }
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// What a send did, for the status line: "Sent 3 files of 2 photos to Cabin." with what went
/// wrong after it. `files` of `photos` arrived; `problems` files or photos did not.
pub fn outcome_line(album: &str, photos: usize, files: usize, problems: &[String], stopped: Option<&str>) -> String {
    let mut line = match files {
        0 => format!("Nothing was sent to {album}."),
        _ => format!("Sent {} of {} to {album}.", count(files, "file", "files"), count(photos, "photo", "photos")),
    };
    match problems {
        [] => {}
        [one] => line += &format!(" Not sent: {one}"),
        more => line += &format!(" {} were not sent.", count(more.len(), "file", "files")),
    }
    if let Some(why) = stopped {
        line += &format!(" Stopped: {why}");
    }
    line
}

/// What a removal did, for the status line. `gone`: files that were deleted on the server
/// already; `left`: the names of files changed there, which stay; `elsewhere`: files sent to
/// another address, which stay recorded.
pub fn removed_line(album: &str, files: usize, gone: usize, left: &[String], elsewhere: usize, stopped: Option<&str>) -> String {
    let mut line = match (files, gone) {
        (0, 0) => format!("Nothing was removed from {album}."),
        (0, _) => format!("Already gone from {album}."),
        _ => format!("Removed {} from {album}.", count(files, "file", "files")),
    };
    match left {
        [] => {}
        [one] => line += &format!(" \"{one}\" was changed on the server, so it stays there."),
        more => line += &format!(" {} were changed on the server, so they stay there.", count(more.len(), "file", "files")),
    }
    if elsewhere > 0 {
        let files = count(elsewhere, "file was", "files were");
        line += &format!(" {files} sent to another address. If the server moved, say so in Preferences; if it is another one, set its address to remove them, or forget them.");
    }
    if let Some(why) = stopped {
        line += &format!(" Stopped: {why}");
    }
    line
}

/// The shapes of a version's files, for example "9:16, 3:4 (no frame of this shape now)".
/// Without `frames` (the server has not answered) no shape is marked. A file can have
/// something else to say, which goes before that.
pub fn cuts_line(files: &[(Cut, Option<&str>)], frames: Option<&[Frame]>) -> String {
    let unused = |c: Cut| c.is_some() && frames.is_some_and(|f| plays_on(c, None, f).is_empty());
    let mut files = files.to_vec();
    // The whole photo last, as in the form.
    files.sort_by_key(|(c, _)| c.map_or((1, 0), |s| (0, (s.aspect() * 1000.0) as i64)));
    let text = |(c, note): (Cut, Option<&str>)| match note.or(unused(c).then_some("no frame of this shape now")) {
        Some(note) => format!("{} ({note})", cut_label(c)),
        None => cut_label(c),
    };
    files.into_iter().map(text).collect::<Vec<_>>().join(", ")
}

/// "ChairFrame: sending 3 of 12…"
pub fn progress_line(done: usize, total: usize) -> String {
    format!("ChairFrame: sending {} of {total}…", (done + 1).min(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(text: &str) -> Cut {
        Some(text.parse().unwrap())
    }

    fn frame(name: &str, size: (u32, u32), portrait: Option<bool>) -> Frame {
        Frame { name: name.into(), size: Some(size), portrait }
    }

    fn house() -> Vec<Frame> {
        vec![frame("EO1", (1080, 1920), None), frame("Ink", (1200, 1600), Some(true)), frame("Exibel", (1280, 800), Some(false))]
    }

    #[test]
    fn a_file_plays_on_frames_of_its_shape_and_a_whole_photo_by_orientation() {
        let frames = house();
        assert_eq!(plays_on(cut("9x16"), None, &frames), ["EO1"]);
        assert_eq!(plays_on(None, Some((3000, 2000)), &frames), ["Exibel"]);
        assert_eq!(plays_on(None, Some((2000, 3000)), &frames), ["EO1", "Ink"]);
        assert!(plays_on(None, Some((2000, 2000)), &frames).is_empty());
        assert!(plays_on(None, None, &frames).is_empty());
    }

    #[test]
    fn the_landscape_shapes_are_always_there_once() {
        let labels = |frames: &[Frame]| all_cuts(frames).into_iter().map(cut_label).collect::<Vec<_>>();
        assert_eq!(labels(&house()), ["9:16", "3:4", "16:10", "16:9", "Whole photo"], "the frames' own first");
        assert_eq!(labels(&[]), ["16:9", "16:10", "Whole photo"]);
        assert_eq!(labels(&[frame("TV", (1920, 1080), None)]), ["16:9", "16:10", "Whole photo"]);
    }

    #[test]
    fn a_frame_says_what_it_plays() {
        let frames = house();
        let says = |f: &Frame| f.accepts(&all_cuts(&frames));
        assert_eq!(says(&frames[0]), "EO1 (1080 × 1920) shows 9:16 and whole portrait photos.");
        assert_eq!(says(&frames[2]), "Exibel (1280 × 800) shows 16:10 and whole landscape photos.");
        let unknown = Frame { name: "Hall".into(), size: None, portrait: Some(false) };
        assert_eq!(
            says(&unknown),
            "Hall: the server does not know the size of its screen yet. For now it shows only whole landscape photos."
        );
        assert_eq!(says(&Frame { portrait: None, ..unknown }), "Hall: the server does not know the size of its screen yet.");
        let turned = frame("Den", (1080, 1920), Some(false));
        assert!(says(&turned).ends_with("Correct it there first. For now it shows only whole landscape photos."));
    }

    #[test]
    fn a_shape_no_frame_has_any_more_is_marked() {
        let cuts = [(None, None), (cut("3x4"), None), (cut("1x2"), None), (cut("9x16"), None)];
        assert_eq!(cuts_line(&cuts, None), "1:2, 9:16, 3:4, Whole photo");
        assert_eq!(cuts_line(&cuts, Some(&house())), "1:2 (no frame of this shape now), 9:16, 3:4, Whole photo");
        assert_eq!(cuts_line(&[(cut("1x2"), Some("may have arrived"))], Some(&house())), "1:2 (may have arrived)");
    }

    #[test]
    fn a_removal_says_what_it_did() {
        let left = ["a.jpg".to_string(), "b.jpg".to_string()];
        assert_eq!(removed_line("Cabin", 2, 1, &[], 0, None), "Removed 2 files from Cabin.");
        assert_eq!(removed_line("Cabin", 0, 1, &[], 0, None), "Already gone from Cabin.");
        assert_eq!(
            removed_line("Cabin", 1, 0, &left[..1], 0, Some("No answer")),
            "Removed 1 file from Cabin. \"a.jpg\" was changed on the server, so it stays there. Stopped: No answer"
        );
        assert_eq!(removed_line("Cabin", 0, 0, &left, 0, None), "Nothing was removed from Cabin. 2 files were changed on the server, so they stay there.");
    }

    #[test]
    fn a_frame_without_a_shape_says_why() {
        assert!(house().iter().all(|f| f.trouble().is_none()));
        let turned = frame("Hall", (1080, 1920), Some(false));
        assert!(plays_on(cut("9x16"), None, &[turned.clone()]).is_empty());
        assert!(turned.trouble().unwrap().starts_with("Hall is set to landscape on the server, but its screen is portrait (1080 × 1920)"));
        assert!(Frame { size: None, ..turned }.trouble().unwrap().contains("does not know the size"));
    }

    #[test]
    fn a_small_crop_is_soft_on_the_frame_that_enlarges_it() {
        let shape: Shape = "9x16".parse().unwrap();
        let mut b = CropBox { aspect: 1.5, shape, rect: crop::default_crop(1.5, shape.aspect(), None) };
        let soft = |b: &CropBox, edge| soft_on(b.rect, shape, (6000, 4000), edge, &house()).len();
        assert_eq!(soft(&b, 3840), 0);
        b.zoom(4.0);
        assert_eq!(soft(&b, 3840), 1, "1000 pixels tall on 1920");
        b.reset();
        assert_eq!(soft(&b, 1280), 1, "scaled down below the screen");
    }

    #[test]
    fn a_photo_starts_with_what_is_in_the_album_else_the_last_choice() {
        let offered = [cut("9x16"), cut("3x4"), None];
        let start = |there: &[Cut], lost: &[Cut], last: Cut| starting_cut(&offered, there, lost, &[last]);
        assert_eq!(start(&[], &[], None), Some(None), "the whole photo is a choice");
        assert_eq!(start(&[], &[], cut("16x9")), None, "a shape that is not offered any more");
        assert_eq!(start(&[cut("3x4")], &[], None), Some(cut("3x4")));
        assert_eq!(start(&[cut("9x16"), cut("3x4")], &[], cut("3x4")), Some(cut("3x4")), "the last choice of the two");
        assert_eq!(start(&[], &[None], None), None, "deleted on the server: not again by itself");
    }

    #[test]
    fn a_frame_that_would_show_the_photo_twice_is_named() {
        let frames = house();
        let twice = |c: Cut, others: &[Cut], size, knows| shown_twice(c, others, Some(size), &frames, knows);
        assert_eq!(twice(None, &[cut("9x16")], (2000, 3000), true), ["EO1"], "a whole portrait photo and its 9:16");
        assert!(twice(None, &[cut("9x16")], (3000, 2000), true).is_empty());
        assert!(twice(cut("9x16"), &[cut("9x16"), cut("16x10")], (2000, 3000), true).is_empty(), "replaced, not added");
        assert!(twice(cut("9x16"), &[cut("3x4")], (2000, 3000), true).is_empty());
        assert_eq!(twice(cut("9x16"), &[cut("3x4")], (2000, 3000), false), ["EO1", "Ink"], "it plays both on both");
    }

    #[test]
    fn the_box_follows_the_pointer_and_stays_on_the_picture() {
        let shape: Shape = "9x16".parse().unwrap();
        let mut b = CropBox { aspect: 1.5, shape, rect: crop::default_crop(1.5, shape.aspect(), None) };
        let stage = stage_size(1.5, (560.0, 520.0));
        assert_eq!((stage.0, stage.1.round()), (560.0, 373.0));
        let x = b.rect.x;
        b.move_by(56.0, 0.0, stage);
        assert!((b.rect.x - x - 0.1).abs() < 1e-9);
        b.move_by(-9999.0, 0.0, stage);
        assert_eq!(b.rect.x, 0.0);
        b.reset();
        assert!((b.rect.x - x).abs() < 1e-9);
    }

    #[test]
    fn the_lines_say_what_happened() {
        let line = |files, problems: &[&str], stopped| {
            outcome_line("Cabin", 1, files, &problems.iter().map(|p| p.to_string()).collect::<Vec<_>>(), stopped)
        };
        assert_eq!(line(1, &[], None), "Sent 1 file of 1 photo to Cabin.");
        assert_eq!(line(0, &["a.jpg: offline"], None), "Nothing was sent to Cabin. Not sent: a.jpg: offline");
        assert_eq!(line(2, &["a", "b"], Some("Cancelled")), "Sent 2 files of 1 photo to Cabin. 2 files were not sent. Stopped: Cancelled");
        assert_eq!((progress_line(0, 3), progress_line(3, 3)), ("ChairFrame: sending 1 of 3…".into(), "ChairFrame: sending 3 of 3…".into()));
    }
}

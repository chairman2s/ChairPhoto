//! The ChairFrame publish form's logic with no I/O (docs/plans/chairframe.md): the crop box on
//! the stage, which shapes a photo starts with, which frames play a file, and the lines the
//! form shows. The crop arithmetic is core's (`chairphoto_core::chairframe::crop`), shared
//! with the render, so the box shows what is sent.

use chairphoto_core::chairframe::crop::{self, CropRect};
use chairphoto_core::chairframe::shape::{Cut, Shape};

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

/// The shapes a photo starts with: those that are in the album now, else the ones ticked last
/// time. One that was sent there but was changed or deleted on the server (`lost`) starts
/// unticked: sending it again is for the user to say.
pub fn starting_cuts(offered: &[Cut], there: &[Cut], lost: &[Cut], last: &[Cut]) -> Vec<Cut> {
    let from = if there.is_empty() { last } else { there };
    offered.iter().copied().filter(|c| from.contains(c) && !lost.contains(c)).collect()
}

/// On a server that does not know shapes, each frame plays every file of its orientation: two
/// ticked shapes of one orientation would both play on it.
pub fn plays_twice(cuts: &[Cut]) -> bool {
    let portraits = cuts.iter().flatten().filter(|s| s.is_portrait()).count();
    let landscapes = cuts.iter().flatten().filter(|s| !s.is_portrait()).count();
    portraits > 1 || landscapes > 1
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
    fn a_photo_starts_with_what_is_in_the_album_else_the_last_ticks() {
        let offered = [cut("9x16"), cut("3x4"), None];
        let start = |there: &[Cut], lost: &[Cut]| starting_cuts(&offered, there, lost, &[None, cut("9x16"), cut("16x9")]);
        assert_eq!(start(&[], &[]), [cut("9x16"), None], "as offered, without a shape no frame has now");
        assert_eq!(start(&[cut("3x4")], &[]), [cut("3x4")]);
        assert_eq!(start(&[], &[None]), [cut("9x16")], "deleted on the server: not again by itself");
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
        assert!(plays_twice(&[cut("9x16"), cut("3x4")]) && !plays_twice(&[cut("9x16"), cut("16x9"), None]));
    }
}

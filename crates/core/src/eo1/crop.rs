//! The EO1 crop: one 9:16 portrait rectangle per photo version, and the geometry around it.
//! Pure arithmetic, no I/O, compiled in every build: the sync (`app::eo1`), the Set EO1 crop
//! modal (`crates/app/src/modules/eo1/`) and Snapchat's 9:16 pre-flight
//! (`chairphoto_model::publishing`) share it. See docs/eo1.md.
//!
//! **The frame.** A crop is normalized (0–1) against the *frame*: the photo's chosen version
//! as the Show-off export renders it — upright, after the version's own crop. `x`/`w` are
//! fractions of the frame's width, `y`/`h` of its height, so a rectangle is 9:16 in pixels
//! when `w / h × frame aspect = 9 / 16`. Every function that makes or moves a rectangle keeps
//! that true and keeps the rectangle inside the frame.

use serde::{Deserialize, Serialize};

/// Width over height of a 9:16 portrait (1080×1920, 2160×3840).
pub const PORTRAIT_9_16: f64 = 9.0 / 16.0;

/// How close to 9:16 a frame must be to go out with no crop of its own (±1 %).
pub const EO1_TOLERANCE: f64 = 0.01;

/// A frame at least this wide for its height is square or landscape: the server rejects it
/// uncropped, so it waits for someone to confirm a crop ("needs a look").
pub const SQUARE_FROM: f64 = 0.99;

/// The smallest crop, as a fraction of the frame's height: zooming stops here.
pub const MIN_HEIGHT: f64 = 0.05;

/// Whether `aspect` (width / height) is within ±`tolerance` (a fraction of `target`) of
/// `target`. Unknown, non-finite or non-positive aspects are never near anything.
pub fn within_aspect(aspect: f64, target: f64, tolerance: f64) -> bool {
    aspect.is_finite() && aspect > 0.0 && (aspect - target).abs() <= target * tolerance
}

/// What a frame's shape asks of the EO1 crop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Shape {
    /// 9:16 within 1 %: sent whole (trimmed by at most a pixel or two to exactly 9:16).
    NineBySixteen,
    /// Taller than wide but not 9:16: the default crop is a 9:16 slice, sent without asking.
    Portrait,
    /// Square or landscape: not sent until someone confirms a crop.
    NeedsLook,
}

/// The shape of a frame of `aspect` (width / height).
pub fn shape(aspect: f64) -> Shape {
    if within_aspect(aspect, PORTRAIT_9_16, EO1_TOLERANCE) {
        Shape::NineBySixteen
    } else if aspect.is_finite() && aspect > 0.0 && aspect < SQUARE_FROM {
        Shape::Portrait
    } else {
        Shape::NeedsLook
    }
}

/// A normalized rectangle on the frame (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CropRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl CropRect {
    /// The rectangle's centre, normalized.
    pub fn centre(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    /// Whether every field is a finite number and the rectangle has an area.
    pub fn is_valid(&self) -> bool {
        [self.x, self.y, self.w, self.h].iter().all(|v| v.is_finite()) && self.w > 0.0 && self.h > 0.0
    }
}

/// A 9:16 rectangle of normalized height `h` on a frame of `aspect`, centred on `centre` and
/// moved (not shrunk) to lie inside the frame. `h` is first limited to what fits.
fn placed(aspect: f64, h: f64, centre: (f64, f64)) -> CropRect {
    let max_h = largest_height(aspect);
    let h = h.clamp(MIN_HEIGHT.min(max_h), max_h);
    let w = (h * PORTRAIT_9_16 / aspect).min(1.0);
    let x = (centre.0 - w / 2.0).clamp(0.0, 1.0 - w);
    let y = (centre.1 - h / 2.0).clamp(0.0, 1.0 - h);
    CropRect { x, y, w, h }
}

/// The height of the largest 9:16 rectangle a frame of `aspect` holds: the full height when
/// the frame is wider than 9:16, else as much as its width allows.
fn largest_height(aspect: f64) -> f64 {
    if !(aspect.is_finite() && aspect > 0.0) {
        return 1.0;
    }
    if aspect >= PORTRAIT_9_16 {
        1.0
    } else {
        aspect / PORTRAIT_9_16
    }
}

/// The default crop: the largest 9:16 rectangle on the frame, centred on `faces` (the
/// photo's tagged faces, in frame coordinates) when known, else on the frame.
pub fn default_crop(aspect: f64, faces: Option<(f64, f64)>) -> CropRect {
    placed(aspect, 1.0, faces.unwrap_or((0.5, 0.5)))
}

/// `rect` made 9:16 again on a frame of `aspect` (which may have changed since the crop was
/// confirmed: a new version crop), keeping its centre and height where they fit.
pub fn fit(rect: CropRect, aspect: f64) -> CropRect {
    if !rect.is_valid() {
        return default_crop(aspect, None);
    }
    placed(aspect, rect.h, rect.centre())
}

/// `rect` zoomed by `factor` (above 1 = in, a smaller rectangle) about its centre, kept 9:16
/// and inside the frame. Zoom stops at the largest rectangle and at [`MIN_HEIGHT`].
pub fn zoom(rect: CropRect, aspect: f64, factor: f64) -> CropRect {
    if !(factor.is_finite() && factor > 0.0) {
        return fit(rect, aspect);
    }
    placed(aspect, rect.h / factor, rect.centre())
}

/// `rect` moved by (`dx`, `dy`) in normalized frame units, stopping at the frame's edges.
pub fn pan(rect: CropRect, aspect: f64, dx: f64, dy: f64) -> CropRect {
    let (cx, cy) = rect.centre();
    let dx = if dx.is_finite() { dx } else { 0.0 };
    let dy = if dy.is_finite() { dy } else { 0.0 };
    placed(aspect, rect.h, (cx + dx, cy + dy))
}

/// The pixel rectangle (`x`, `y`, `width`, `height`) `rect` covers on a `width`×`height`
/// frame, exactly 9:16 to the pixel: the height is rounded, the width derived from it, and
/// the whole moved inside the frame.
pub fn pixel_rect(rect: CropRect, width: u32, height: u32) -> (u32, u32, u32, u32) {
    let (fw, fh) = (width.max(1) as f64, height.max(1) as f64);
    let mut ch = (rect.h * fh).round().clamp(1.0, fh);
    let mut cw = (ch * PORTRAIT_9_16).round().max(1.0);
    if cw > fw {
        cw = fw;
        ch = (cw / PORTRAIT_9_16).round().clamp(1.0, fh);
    }
    let x = (rect.x * fw).round().clamp(0.0, fw - cw);
    let y = (rect.y * fh).round().clamp(0.0, fh - ch);
    (x as u32, y as u32, cw as u32, ch as u32)
}

/// The output size of a crop `crop_height` pixels tall: its own height, or `long_edge` when
/// that is smaller (never upscaled), and the width that makes it 9:16 (±½ px).
pub fn output_size(crop_height: u32, long_edge: u32) -> (u32, u32) {
    let h = if long_edge == 0 { crop_height } else { crop_height.min(long_edge) }.max(1);
    let w = ((h as f64 * PORTRAIT_9_16).round() as u32).max(1);
    (w, h)
}

/// Below this output height (1920, the frame's own) the frame upscales: "soft on the frame".
pub const FRAME_HEIGHT: u32 = 1920;

/// Where tagged faces centre, from their normalized boxes (`x`, `y`, `w`, `h`): the centre of
/// the box that holds them all, so a crop that can show them all does. `None` for no boxes.
pub fn faces_centre(boxes: &[(f64, f64, f64, f64)]) -> Option<(f64, f64)> {
    let valid: Vec<_> = boxes
        .iter()
        .filter(|(x, y, w, h)| [x, y, w, h].iter().all(|v| v.is_finite()) && *w > 0.0 && *h > 0.0)
        .collect();
    if valid.is_empty() {
        return None;
    }
    let left = valid.iter().map(|b| b.0).fold(f64::INFINITY, f64::min);
    let top = valid.iter().map(|b| b.1).fold(f64::INFINITY, f64::min);
    let right = valid.iter().map(|b| b.0 + b.2).fold(f64::NEG_INFINITY, f64::max);
    let bottom = valid.iter().map(|b| b.1 + b.3).fold(f64::NEG_INFINITY, f64::max);
    Some((((left + right) / 2.0).clamp(0.0, 1.0), ((top + bottom) / 2.0).clamp(0.0, 1.0)))
}

/// A normalized point on a frame, where it lands once the frame is turned `degrees`
/// clockwise (the user rotation, as `thumbnails::rotate_image` turns pixels): at 90, `(x, y)`
/// lands at `(1 − y, x)`. Anything but 90/180/270 (after normalising) is no turn.
pub fn turned(point: (f64, f64), degrees: i64) -> (f64, f64) {
    let (x, y) = point;
    match degrees.rem_euclid(360) {
        90 => (1.0 - y, x),
        180 => (1.0 - x, 1.0 - y),
        270 => (y, 1.0 - x),
        _ => point,
    }
}

/// A rectangle on a frame, where it lands once the frame is turned `degrees` clockwise: the
/// same pixels, as [`turned`] carries each point. At 90 or 270 its width and height swap.
pub fn turned_rect(r: CropRect, degrees: i64) -> CropRect {
    let CropRect { x, y, w, h } = r;
    match degrees.rem_euclid(360) {
        90 => CropRect { x: 1.0 - y - h, y: x, w: h, h: w },
        180 => CropRect { x: 1.0 - x - w, y: 1.0 - y - h, w, h },
        270 => CropRect { x: y, y: 1.0 - x - w, w: h, h: w },
        _ => r,
    }
}

/// A point on the original's display frame (where face boxes live), carried onto the frame
/// of a version whose record is `edit_json`. Only a plain crop is followed: a record that
/// straightens or corrects perspective moves points in ways this does not model, so it
/// answers `None` (the caller centres instead), as it does for a point the crop cut away.
pub fn through_version_crop(point: (f64, f64), edit_json: Option<&str>) -> Option<(f64, f64)> {
    let text = edit_json.map(str::trim).unwrap_or("");
    if text.is_empty() || text == "{}" {
        return Some(point);
    }
    let record: serde_json::Value = serde_json::from_str(text).ok()?;
    if record.get("perspective").is_some_and(|p| !p.is_null()) {
        return None;
    }
    if record.get("straighten").and_then(|s| s.as_f64()).is_some_and(|s| s != 0.0) {
        return None;
    }
    let Some(crop) = record.get("crop").filter(|c| !c.is_null()) else {
        return Some(point);
    };
    let num = |k: &str, default: f64| crop.get(k).and_then(|v| v.as_f64()).unwrap_or(default);
    let (x, y, w, h) = (num("x", 0.0), num("y", 0.0), num("w", 1.0), num("h", 1.0));
    if !(w > 0.0 && h > 0.0) {
        return None;
    }
    let (px, py) = ((point.0 - x) / w, (point.1 - y) / h);
    ((0.0..=1.0).contains(&px) && (0.0..=1.0).contains(&py)).then_some((px, py))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel_aspect(r: CropRect, aspect: f64) -> f64 {
        r.w / r.h * aspect
    }

    fn inside(r: CropRect) -> bool {
        r.x >= -1e-12 && r.y >= -1e-12 && r.x + r.w <= 1.0 + 1e-12 && r.y + r.h <= 1.0 + 1e-12
    }

    #[test]
    fn shapes_follow_the_one_percent_rule_and_square_counts_as_landscape() {
        assert_eq!(shape(9.0 / 16.0), Shape::NineBySixteen);
        assert_eq!(shape(0.5625 * 1.0099), Shape::NineBySixteen);
        assert_eq!(shape(0.5625 * 1.0101), Shape::Portrait, "just past 1 %");
        assert_eq!(shape(2.0 / 3.0), Shape::Portrait);
        assert_eq!(shape(1.0), Shape::NeedsLook, "square");
        assert_eq!(shape(1.5), Shape::NeedsLook, "landscape");
        assert_eq!(shape(f64::NAN), Shape::NeedsLook);
    }

    #[test]
    fn the_default_crop_is_the_largest_9_16_inside_the_frame() {
        for aspect in [1.5, 1.0, 0.75, 2.0 / 3.0, 0.5625, 0.4] {
            let r = default_crop(aspect, None);
            assert!((pixel_aspect(r, aspect) - PORTRAIT_9_16).abs() < 1e-9, "{aspect}: {r:?}");
            assert!(inside(r), "{aspect}: {r:?}");
            assert!((r.h - 1.0).abs() < 1e-9 || (r.w - 1.0).abs() < 1e-9, "largest: {r:?}");
            let (cx, cy) = r.centre();
            assert!((cx - 0.5).abs() < 1e-9 && (cy - 0.5).abs() < 1e-9, "centred: {r:?}");
        }
    }

    #[test]
    fn the_default_crop_centres_on_faces_but_stays_inside() {
        let r = default_crop(1.5, Some((0.8, 0.5)));
        assert!((r.centre().0 - 0.8).abs() < 1e-9, "{r:?}");
        let edge = default_crop(1.5, Some((0.99, 0.5)));
        assert!((edge.x + edge.w - 1.0).abs() < 1e-9, "pushed against the right edge: {edge:?}");
    }

    #[test]
    fn zoom_and_pan_keep_9_16_and_stay_inside() {
        let aspect = 1.5;
        let r = zoom(default_crop(aspect, None), aspect, 2.0);
        assert!((r.h - 0.5).abs() < 1e-9 && (pixel_aspect(r, aspect) - PORTRAIT_9_16).abs() < 1e-9);
        let moved = pan(r, aspect, 10.0, -10.0);
        assert!(inside(moved) && (moved.x + moved.w - 1.0).abs() < 1e-9 && moved.y.abs() < 1e-9, "{moved:?}");
        let out = zoom(r, aspect, 0.01);
        assert!((out.h - 1.0).abs() < 1e-9, "zoom out stops at the largest: {out:?}");
        let tiny = zoom(r, aspect, 1000.0);
        assert!((tiny.h - MIN_HEIGHT).abs() < 1e-9, "{tiny:?}");
    }

    #[test]
    fn a_confirmed_crop_refits_a_frame_that_changed_shape() {
        let r = CropRect { x: 0.2, y: 0.0, w: 0.375, h: 1.0 };
        let refit = fit(r, 1.0);
        assert!((pixel_aspect(refit, 1.0) - PORTRAIT_9_16).abs() < 1e-9 && inside(refit), "{refit:?}");
    }

    #[test]
    fn pixel_rects_and_output_sizes_are_9_16_within_a_pixel_and_never_upscale() {
        for (w, h) in [(6000u32, 4000u32), (4000, 6000), (1080, 1920), (1081, 1920), (3001, 3001), (500, 300)] {
            let aspect = w as f64 / h as f64;
            let (x, y, cw, ch) = pixel_rect(default_crop(aspect, None), w, h);
            assert!(x + cw <= w && y + ch <= h, "{w}x{h}: {x},{y} {cw}x{ch}");
            assert!((ch as f64 * PORTRAIT_9_16 - cw as f64).abs() <= 1.0, "{w}x{h}: {cw}x{ch}");
            for long in [3840, 1920] {
                let (ow, oh) = output_size(ch, long);
                assert!(oh <= ch && oh <= long, "never upscaled");
                assert!((ow as f64 * 16.0 / 9.0 - oh as f64).abs() <= 1.0, "{ow}x{oh}");
            }
        }
        assert_eq!(output_size(4000, 3840), (2160, 3840));
        assert_eq!(output_size(4000, 1920), (1080, 1920));
    }

    #[test]
    fn faces_centre_on_the_box_that_holds_them_all() {
        assert_eq!(faces_centre(&[]), None);
        let c = faces_centre(&[(0.1, 0.2, 0.1, 0.1), (0.7, 0.2, 0.1, 0.1)]).unwrap();
        assert!((c.0 - 0.45).abs() < 1e-9 && (c.1 - 0.25).abs() < 1e-9, "{c:?}");
    }

    #[test]
    fn points_follow_a_plain_version_crop_only() {
        assert_eq!(through_version_crop((0.5, 0.5), None), Some((0.5, 0.5)));
        let crop = r#"{"crop":{"x":0.5,"y":0,"w":0.5,"h":1}}"#;
        let p = through_version_crop((0.75, 0.5), Some(crop)).unwrap();
        assert!((p.0 - 0.5).abs() < 1e-9 && (p.1 - 0.5).abs() < 1e-9, "{p:?}");
        assert_eq!(through_version_crop((0.25, 0.5), Some(crop)), None, "cut away");
        assert_eq!(through_version_crop((0.5, 0.5), Some(r#"{"straighten":2}"#)), None);
        assert_eq!(through_version_crop((0.5, 0.5), Some(r#"{"tone":{"ev":1}}"#)), Some((0.5, 0.5)));
    }

    // --- the user rotation --------------------------------------------------------------

    fn close(a: (f64, f64), b: (f64, f64)) -> bool {
        (a.0 - b.0).abs() < 1e-12 && (a.1 - b.1).abs() < 1e-12
    }

    /// A point near the top-left corner, off both diagonals, so a flip, a transpose or the
    /// wrong direction lands it elsewhere. Clockwise, as `thumbnails::rotate_image` turns
    /// pixels: the top-left corner goes to the top right, then bottom right, then bottom left.
    #[test]
    fn a_point_turns_clockwise_with_the_frame() {
        let p = (0.2, 0.1);
        for (degrees, want) in [(0, p), (90, (0.9, 0.2)), (180, (0.8, 0.9)), (270, (0.1, 0.8)), (360, p), (-90, (0.1, 0.8)), (45, p)] {
            let got = turned(p, degrees);
            assert!(close(got, want), "{degrees}°: {got:?}, want {want:?}");
        }
    }

    /// A rectangle turns as its corners do: the same part of the picture.
    #[test]
    fn a_rectangle_turns_as_its_corners_do() {
        let r = CropRect { x: 0.1, y: 0.2, w: 0.3, h: 0.5 };
        for degrees in [0, 90, 180, 270] {
            let t = turned_rect(r, degrees);
            let corners = [(r.x, r.y), (r.x + r.w, r.y), (r.x, r.y + r.h), (r.x + r.w, r.y + r.h)].map(|p| turned(p, degrees));
            let (min_x, min_y) = corners.iter().fold((f64::MAX, f64::MAX), |(a, b), p| (a.min(p.0), b.min(p.1)));
            let (max_x, max_y) = corners.iter().fold((f64::MIN, f64::MIN), |(a, b), p| (a.max(p.0), b.max(p.1)));
            assert!(close((t.x, t.y), (min_x, min_y)) && close((t.x + t.w, t.y + t.h), (max_x, max_y)), "{degrees}°: {t:?}");
        }
    }

    /// The point turns exactly as the pixel under it does in `thumbnails::rotate_image`.
    #[test]
    fn a_point_turns_as_the_pixels_do() {
        let (w, h) = (10u32, 6u32);
        let (px, py) = (2u32, 1u32);
        let img = image::DynamicImage::ImageLuma8(image::GrayImage::from_fn(w, h, |x, y| image::Luma([if (x, y) == (px, py) { 255 } else { 0 }])));
        for degrees in [90, 180, 270] {
            let out = crate::thumbnails::rotate_image(img.clone(), degrees).to_luma8();
            let (ox, oy) = out.enumerate_pixels().find(|(_, _, p)| p.0[0] == 255).map(|(x, y, _)| (x, y)).unwrap();
            // Pixel centres, normalized.
            let centre = |x: u32, y: u32, w: u32, h: u32| ((x as f64 + 0.5) / w as f64, (y as f64 + 0.5) / h as f64);
            let want = centre(ox, oy, out.width(), out.height());
            let got = turned(centre(px, py, w, h), degrees);
            assert!(close(got, want), "{degrees}°: {got:?}, want {want:?}");
        }
    }
}

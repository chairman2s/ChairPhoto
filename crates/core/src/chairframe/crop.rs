//! Crops of a photo version to a frame's shape, and the geometry around them. Pure
//! arithmetic, no I/O, compiled in every build. See docs/plans/chairframe.md ("Rules").
//!
//! **The frame** (here: the picture that is cropped, not the thing on the wall). A crop is
//! normalized (0–1) against the photo's chosen version as the Show-off export renders it:
//! upright, after the version's own crop. `x`/`w` are fractions of its width, `y`/`h` of its
//! height, so a rectangle has the target shape in pixels when `w / h × aspect = ratio`.
//!
//! `aspect` is the picture's width over height, `ratio` the target's ([`super::shape::Shape::aspect`]).
//! Every function that makes or moves a rectangle keeps the ratio and keeps it inside.

use serde::{Deserialize, Serialize};

/// The smallest crop, as a fraction of the picture's height: zooming stops here.
pub const MIN_HEIGHT: f64 = 0.05;

/// Whether `aspect` (width / height) is within ±`tolerance` (a fraction of `target`) of
/// `target`. Unknown, non-finite or non-positive aspects are never near anything.
pub fn within_aspect(aspect: f64, target: f64, tolerance: f64) -> bool {
    aspect.is_finite() && aspect > 0.0 && (aspect - target).abs() <= target * tolerance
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

/// A rectangle of `ratio` and normalized height `h` on a picture of `aspect`, centred on
/// `centre` and moved (not shrunk) to lie inside it. `h` is first limited to what fits.
fn placed(aspect: f64, ratio: f64, h: f64, centre: (f64, f64)) -> CropRect {
    let max_h = largest_height(aspect, ratio);
    let h = h.clamp(MIN_HEIGHT.min(max_h), max_h);
    let w = (h * ratio / aspect).min(1.0);
    let x = (centre.0 - w / 2.0).clamp(0.0, 1.0 - w);
    let y = (centre.1 - h / 2.0).clamp(0.0, 1.0 - h);
    CropRect { x, y, w, h }
}

/// The height of the largest rectangle of `ratio` a picture of `aspect` holds: the full
/// height when the picture is wider than it, else as much as the picture's width allows.
fn largest_height(aspect: f64, ratio: f64) -> f64 {
    if !(aspect.is_finite() && aspect > 0.0) || aspect >= ratio {
        1.0
    } else {
        aspect / ratio
    }
}

/// The default crop: the largest rectangle of `ratio`, centred on `faces` (the photo's tagged
/// faces, in the picture's coordinates) when known, else on the picture.
pub fn default_crop(aspect: f64, ratio: f64, faces: Option<(f64, f64)>) -> CropRect {
    placed(aspect, ratio, 1.0, faces.unwrap_or((0.5, 0.5)))
}

/// `rect` given `ratio` again on a picture of `aspect` (which may have changed since: a new
/// version crop), keeping its centre and height where they fit.
pub fn fit(rect: CropRect, aspect: f64, ratio: f64) -> CropRect {
    if !rect.is_valid() {
        return default_crop(aspect, ratio, None);
    }
    placed(aspect, ratio, rect.h, rect.centre())
}

/// `rect` zoomed by `factor` (above 1 = in, a smaller rectangle) about its centre. Zoom stops
/// at the largest rectangle and at [`MIN_HEIGHT`].
pub fn zoom(rect: CropRect, aspect: f64, ratio: f64, factor: f64) -> CropRect {
    if !(factor.is_finite() && factor > 0.0) {
        return fit(rect, aspect, ratio);
    }
    placed(aspect, ratio, rect.h / factor, rect.centre())
}

/// `rect` moved by (`dx`, `dy`) in normalized units, stopping at the picture's edges.
pub fn pan(rect: CropRect, aspect: f64, ratio: f64, dx: f64, dy: f64) -> CropRect {
    let (cx, cy) = rect.centre();
    let dx = if dx.is_finite() { dx } else { 0.0 };
    let dy = if dy.is_finite() { dy } else { 0.0 };
    placed(aspect, ratio, rect.h, (cx + dx, cy + dy))
}

/// The pixel rectangle (`x`, `y`, `width`, `height`) `rect` covers on a `width`×`height`
/// picture, of `ratio` to the pixel: the height is rounded, the width derived from it, and
/// the whole moved inside.
pub fn pixel_rect(rect: CropRect, ratio: f64, width: u32, height: u32) -> (u32, u32, u32, u32) {
    let (fw, fh) = (width.max(1) as f64, height.max(1) as f64);
    let mut ch = (rect.h * fh).round().clamp(1.0, fh);
    let mut cw = (ch * ratio).round().max(1.0);
    if cw > fw {
        cw = fw;
        ch = (cw / ratio).round().clamp(1.0, fh);
    }
    let x = (rect.x * fw).round().clamp(0.0, fw - cw);
    let y = (rect.y * fh).round().clamp(0.0, fh - ch);
    (x as u32, y as u32, cw as u32, ch as u32)
}

/// The output size of a crop of `ratio` that is `width`×`height` pixels: its long edge, or
/// `long_edge` when that is smaller (never upscaled; 0 = no limit), and the short edge that
/// gives it the ratio (±½ px).
pub fn output_size(width: u32, height: u32, ratio: f64, long_edge: u32) -> (u32, u32) {
    let limited = |side: u32| if long_edge == 0 { side } else { side.min(long_edge) }.max(1);
    let short = |side: f64| (side.round() as u32).max(1);
    if ratio > 1.0 {
        let w = limited(width);
        (w, short(f64::from(w) / ratio))
    } else {
        let h = limited(height);
        (short(f64::from(h) * ratio), h)
    }
}

/// Whether a picture of `size` pixels looks soft on a `screen` of that many: the frame has to
/// enlarge it, since both its sides are smaller.
pub fn soft_on(size: (u32, u32), screen: (u32, u32)) -> bool {
    size.0 < screen.0 && size.1 < screen.1
}

/// A crop as someone left it: the rectangle, and the photo's user rotation (degrees
/// clockwise) when it was drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DrawnCrop {
    pub rect: CropRect,
    pub rotation: i64,
}

impl DrawnCrop {
    /// This crop on the picture as it is now: of `aspect`, turned by `rotation`. One drawn
    /// before the photo was turned is carried through the turn, and holds only if it still
    /// has the shape there (at 180° it does; at 90° a 9:16 becomes a 16:9). `None` then: open
    /// with the default rather than silently show another part of the picture.
    pub fn on(self, aspect: f64, ratio: f64, rotation: i64) -> Option<CropRect> {
        let turn = (rotation - self.rotation).rem_euclid(360);
        if turn == 0 {
            return Some(fit(self.rect, aspect, ratio));
        }
        let r = turned_rect(self.rect, turn);
        let fitted = fit(r, aspect, ratio);
        let same = [(fitted.x, r.x), (fitted.y, r.y), (fitted.w, r.w), (fitted.h, r.h)].iter().all(|(a, b)| (a - b).abs() < 1e-4);
        same.then_some(fitted)
    }
}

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
    use crate::chairframe::shape::Shape;

    /// Portrait and landscape, near square and long.
    const SHAPES: [&str; 7] = ["9x16", "16x9", "16x10", "3x4", "4x3", "5x4", "21x9"];

    fn ratio(shape: &str) -> f64 {
        shape.parse::<Shape>().unwrap().aspect()
    }

    fn assert_holds(r: CropRect, aspect: f64, ratio: f64) {
        assert!((r.w / r.h * aspect - ratio).abs() < 1e-9, "ratio {ratio} on {aspect}: {r:?}");
        assert!(r.x >= -1e-12 && r.y >= -1e-12 && r.x + r.w <= 1.0 + 1e-12 && r.y + r.h <= 1.0 + 1e-12, "inside: {r:?}");
    }

    #[test]
    fn every_shape_has_a_crop_on_every_picture_however_it_is_moved() {
        for s in SHAPES {
            let ratio = ratio(s);
            for aspect in [0.4, 0.5625, 2.0 / 3.0, 1.0, 1.5, 16.0 / 9.0, 3.0] {
                let r = default_crop(aspect, ratio, None);
                assert_holds(r, aspect, ratio);
                assert!((r.h - 1.0).abs() < 1e-9 || (r.w - 1.0).abs() < 1e-9, "the largest: {r:?}");
                let near = zoom(r, aspect, ratio, 2.0);
                assert_holds(near, aspect, ratio);
                assert_holds(pan(near, aspect, ratio, 10.0, -10.0), aspect, ratio);
                assert_holds(zoom(near, aspect, ratio, 1e6), aspect, ratio);
                assert_eq!(zoom(near, aspect, ratio, 1e-6), r, "zoomed out to the largest");
                assert_holds(fit(near, 1.1, ratio), 1.1, ratio);
            }
        }
    }

    #[test]
    fn pixels_have_the_shape_and_are_never_scaled_up() {
        for s in SHAPES {
            let ratio = ratio(s);
            for (w, h) in [(6000u32, 4000u32), (4000, 6000), (1081, 1920), (3001, 3001), (500, 300)] {
                let r = default_crop(f64::from(w) / f64::from(h), ratio, None);
                let (x, y, cw, ch) = pixel_rect(r, ratio, w, h);
                assert!(x + cw <= w && y + ch <= h, "{s} on {w}x{h}: {x},{y} {cw}x{ch}");
                for long_edge in [0, 1920, 3840] {
                    let (ow, oh) = output_size(cw, ch, ratio, long_edge);
                    let off = if ratio > 1.0 { f64::from(ow) / ratio - f64::from(oh) } else { f64::from(oh) * ratio - f64::from(ow) };
                    assert!(off.abs() <= 0.5, "{s}: {ow}x{oh}");
                    assert!(ow <= cw + 1 && oh <= ch + 1, "{s}: {cw}x{ch} became {ow}x{oh}");
                    assert!(long_edge == 0 || ow.max(oh) <= long_edge);
                }
            }
        }
        assert_eq!(output_size(6000, 3750, 1.6, 1920), (1920, 1200));
    }

    #[test]
    fn soft_is_what_the_frame_has_to_enlarge() {
        assert!(soft_on((900, 1600), (1080, 1920)));
        assert!(!soft_on((1080, 1920), (1080, 1920)));
        assert!(!soft_on((1200, 800), (1280, 800)), "a whole photo that fills one side");
    }

    #[test]
    fn a_drawn_crop_survives_a_half_turn_and_not_a_quarter() {
        let nine = 9.0 / 16.0;
        let rect = pan(zoom(default_crop(1.5, nine, None), 1.5, nine, 2.0), 1.5, nine, 0.2, 0.1);
        let drawn = DrawnCrop { rect, rotation: 90 };
        assert_eq!(drawn.on(1.5, nine, 90), Some(rect));
        let half = drawn.on(1.5, nine, 270).unwrap();
        let want = turned_rect(rect, 180);
        assert!((half.x - want.x).abs() < 1e-9 && (half.y - want.y).abs() < 1e-9, "{half:?}");
        assert_eq!(drawn.on(1.0 / 1.5, nine, 180), None);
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

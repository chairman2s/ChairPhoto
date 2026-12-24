//! The EO1 crop: one 9:16 portrait rectangle per photo version, and the geometry around it.
//! The arithmetic for any shape is [`crate::chairframe::crop`]; this is it at 9:16.
//! Pure, no I/O, compiled in every build: the sync (`app::eo1`), the Set EO1 crop
//! modal (`crates/app/src/modules/eo1/`) and Snapchat's 9:16 pre-flight
//! (`chairphoto_model::publishing`) share it. See docs/eo1.md.
//!
//! **The frame.** A crop is normalized (0–1) against the *frame*: the photo's chosen version
//! as the Show-off export renders it — upright, after the version's own crop. `x`/`w` are
//! fractions of the frame's width, `y`/`h` of its height, so a rectangle is 9:16 in pixels
//! when `w / h × frame aspect = 9 / 16`. Every function that makes or moves a rectangle keeps
//! that true and keeps the rectangle inside the frame.

use crate::chairframe::crop as any;
pub use crate::chairframe::crop::{faces_centre, through_version_crop, turned, turned_rect, within_aspect, CropRect, MIN_HEIGHT};
use serde::{Deserialize, Serialize};

/// Width over height of a 9:16 portrait (1080×1920, 2160×3840).
pub const PORTRAIT_9_16: f64 = 9.0 / 16.0;

/// How close to 9:16 a frame must be to go out with no crop of its own (±1 %).
pub const EO1_TOLERANCE: f64 = 0.01;

/// A frame at least this wide for its height is square or landscape: the server rejects it
/// uncropped, so it waits for someone to confirm a crop ("needs a look").
pub const SQUARE_FROM: f64 = 0.99;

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

/// The default crop: the largest 9:16 rectangle on the frame, centred on `faces` (the
/// photo's tagged faces, in frame coordinates) when known, else on the frame.
pub fn default_crop(aspect: f64, faces: Option<(f64, f64)>) -> CropRect {
    any::default_crop(aspect, PORTRAIT_9_16, faces)
}

/// [`any::fit`] at 9:16.
pub fn fit(rect: CropRect, aspect: f64) -> CropRect {
    any::fit(rect, aspect, PORTRAIT_9_16)
}

/// [`any::zoom`] at 9:16.
pub fn zoom(rect: CropRect, aspect: f64, factor: f64) -> CropRect {
    any::zoom(rect, aspect, PORTRAIT_9_16, factor)
}

/// [`any::pan`] at 9:16.
pub fn pan(rect: CropRect, aspect: f64, dx: f64, dy: f64) -> CropRect {
    any::pan(rect, aspect, PORTRAIT_9_16, dx, dy)
}

/// [`any::pixel_rect`] at 9:16.
pub fn pixel_rect(rect: CropRect, width: u32, height: u32) -> (u32, u32, u32, u32) {
    any::pixel_rect(rect, PORTRAIT_9_16, width, height)
}

/// The output size of a crop `crop_height` pixels tall: its own height, or `long_edge` when
/// that is smaller (never upscaled), and the width that makes it 9:16 (±½ px).
pub fn output_size(crop_height: u32, long_edge: u32) -> (u32, u32) {
    any::output_size(0, crop_height, PORTRAIT_9_16, long_edge)
}

/// Below this output height (1920, the frame's own) the frame upscales: "soft on the frame".
pub const FRAME_HEIGHT: u32 = 1920;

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
}

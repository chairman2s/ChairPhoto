//! Which rectangle of a RAW's processed picture a version is framed on.
//!
//! The decoder's picture is a little larger than the camera's: the camera declares its own
//! rectangle (LibRaw's `raw_inset_crops[0]`), and that is what its JPEG shows. Until
//! 2026-12 the engine placed that rectangle wrongly on cameras whose readout has a masked
//! border LibRaw already trims (most Canons, some Fujis): right and down by the border, and
//! cut short at the picture's edge. A saved version's crop, perspective and straighten are
//! fractions of the frame it was made on, so the frame is part of the record:
//!
//! - [`Framing::V1`] — `"frame"` absent or 1: the frame as it was. Every version saved
//!   before keeps it, pixel for pixel (docs/editing.md, "Two engines").
//! - [`Framing::Camera`] — `"frame": 2`: the camera's own rectangle. New engine-2 records.
//!
//! One decode serves both: it keeps the smallest area holding the two rectangles, with
//! [`Frames`] saying where each lies in it. On a camera without a masked border they are the
//! same rectangle and the area is exactly that.

use image::metadata::Orientation;

/// A pixel rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn whole(w: u32, h: u32) -> Rect {
        Rect { x: 0, y: 0, w, h }
    }

    /// Whether this is a non-empty rectangle inside a `w`×`h` image.
    pub fn fits(&self, w: u32, h: u32) -> bool {
        self.w > 0
            && self.h > 0
            && self.x.checked_add(self.w).is_some_and(|r| r <= w)
            && self.y.checked_add(self.h).is_some_and(|b| b <= h)
    }

    /// The smallest rectangle holding both.
    pub fn union(&self, o: &Rect) -> Rect {
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        Rect { x, y, w: (self.x + self.w).max(o.x + o.w) - x, h: (self.y + self.h).max(o.y + o.h) - y }
    }

    /// This rectangle as seen from `outer`'s top-left corner (`outer` holds it).
    fn within(&self, outer: &Rect) -> Rect {
        Rect { x: self.x - outer.x, y: self.y - outer.y, ..*self }
    }

    /// Where the rectangle lies once its `w`×`h` image is turned by `o`
    /// (`DynamicImage::apply_orientation`).
    fn oriented(&self, o: Orientation, w: u32, h: u32) -> Rect {
        let Rect { x, y, w: rw, h: rh } = *self;
        let (right, below) = (w - x - rw, h - y - rh);
        match o {
            Orientation::NoTransforms => *self,
            Orientation::FlipHorizontal => Rect { x: right, y, w: rw, h: rh },
            Orientation::Rotate180 => Rect { x: right, y: below, w: rw, h: rh },
            Orientation::FlipVertical => Rect { x, y: below, w: rw, h: rh },
            Orientation::Rotate90 => Rect { x: below, y: x, w: rh, h: rw },
            Orientation::Rotate270 => Rect { x: y, y: right, w: rh, h: rw },
            Orientation::Rotate90FlipH => Rect { x: y, y: x, w: rh, h: rw },
            Orientation::Rotate270FlipH => Rect { x: below, y: right, w: rh, h: rw },
        }
    }

    /// Copy this rectangle out of an interleaved RGB buffer `w` pixels wide.
    pub fn copy_rgb<T: Copy>(&self, data: &[T], w: u32) -> Vec<T> {
        let mut out = Vec::with_capacity(self.w as usize * self.h as usize * 3);
        for y in self.y..self.y + self.h {
            let at = (y as usize * w as usize + self.x as usize) * 3;
            out.extend_from_slice(&data[at..at + self.w as usize * 3]);
        }
        out
    }
}

/// The frame an engine-2 record's geometry is drawn on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Framing {
    /// The frame versions had before the camera's rectangle was placed right.
    V1,
    /// The camera's own rectangle.
    Camera,
}

impl Framing {
    /// The record's `frame` (absent = 1). One this build does not know is an error, never
    /// another frame.
    pub fn from_record(frame: u32) -> Result<Framing, String> {
        match frame {
            1 => Ok(Framing::V1),
            2 => Ok(Framing::Camera),
            n => Err(format!("unknown edit frame {n}")),
        }
    }
}

/// Where each [`Framing`] lies in a decoded area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frames {
    pub camera: Rect,
    pub v1: Rect,
}

impl Frames {
    /// Both frames are the whole `w`×`h` image: a camera without a masked border.
    pub const fn whole(w: u32, h: u32) -> Frames {
        Frames { camera: Rect::whole(w, h), v1: Rect::whole(w, h) }
    }

    pub fn of(&self, framing: Framing) -> Rect {
        match framing {
            Framing::V1 => self.v1,
            Framing::Camera => self.camera,
        }
    }

    pub fn fit(&self, w: u32, h: u32) -> bool {
        self.camera.fits(w, h) && self.v1.fits(w, h)
    }

    /// The area to keep — the smallest holding both — and the frames within it.
    pub fn area(&self) -> (Rect, Frames) {
        let area = self.camera.union(&self.v1);
        (area, Frames { camera: self.camera.within(&area), v1: self.v1.within(&area) })
    }

    /// The frames after their `w`×`h` image is turned by `o`.
    pub fn oriented(&self, o: Orientation, w: u32, h: u32) -> Frames {
        Frames { camera: self.camera.oriented(o, w, h), v1: self.v1.oriented(o, w, h) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, Rgb, RgbImage};

    /// Turning the image and cropping the turned rectangle is cropping and then turning, for
    /// every EXIF orientation.
    #[test]
    fn a_rectangle_follows_its_image_through_every_orientation() {
        let (w, h) = (11, 7);
        let img = RgbImage::from_fn(w, h, |x, y| Rgb([x as u8, y as u8, 0]));
        let r = Rect { x: 2, y: 1, w: 6, h: 3 };
        for exif in 1..=8 {
            let o = Orientation::from_exif(exif).unwrap();
            let mut cropped = DynamicImage::ImageRgb8(image::imageops::crop_imm(&img, r.x, r.y, r.w, r.h).to_image());
            cropped.apply_orientation(o);
            let mut turned = DynamicImage::ImageRgb8(img.clone());
            turned.apply_orientation(o);
            let t = r.oriented(o, w, h);
            assert!(t.fits(turned.width(), turned.height()), "orientation {exif}: {t:?}");
            let turned = turned.to_rgb8();
            assert_eq!((t.w, t.h), (cropped.width(), cropped.height()), "orientation {exif}");
            assert_eq!(t.copy_rgb(turned.as_raw(), turned.width()), *cropped.to_rgb8().as_raw(), "orientation {exif}");
        }
    }

    #[test]
    fn the_kept_area_is_the_smallest_holding_both_frames() {
        let same = Frames { camera: Rect { x: 12, y: 8, w: 100, h: 50 }, v1: Rect { x: 12, y: 8, w: 100, h: 50 } };
        assert_eq!(same.area(), (Rect { x: 12, y: 8, w: 100, h: 50 }, Frames::whole(100, 50)));
        // A Canon 5D Mark III (see `raw::tests`).
        let canon = Frames { camera: Rect { x: 18, y: 16, w: 5760, h: 3840 }, v1: Rect { x: 140, y: 96, w: 5656, h: 3774 } };
        let (area, within) = canon.area();
        assert_eq!(area, Rect { x: 18, y: 16, w: 5778, h: 3854 });
        assert_eq!(within, Frames { camera: Rect::whole(5760, 3840), v1: Rect { x: 122, y: 80, w: 5656, h: 3774 } });
        assert!(within.fit(area.w, area.h));
        assert!(!within.fit(area.w - 1, area.h), "the old frame would not fit");
    }

    #[test]
    fn an_unknown_frame_is_an_error() {
        assert_eq!(Framing::from_record(1), Ok(Framing::V1));
        assert_eq!(Framing::from_record(2), Ok(Framing::Camera));
        assert!(Framing::from_record(3).is_err());
    }
}

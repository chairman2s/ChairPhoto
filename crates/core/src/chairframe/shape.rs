//! The shapes of the house's frames: one crop is made per shape, and the server plays a file
//! sent for a shape only on frames of that shape. Pure arithmetic, no I/O.

use std::fmt;
use std::str::FromStr;

/// How far a frame's width ÷ height may be from a shape's, as a fraction of the shape's: the
/// server's own rule (`Shape.fits` in its `models.py`).
pub const TOLERANCE: f64 = 0.02;

/// The largest number the server takes on either side of a shape.
const MAX_SIDE: u32 = 100;

/// How far a frame may be from a well-known shape and still be called by its name.
const NAME_TOLERANCE: f64 = 0.005;

/// How far an odd screen may be from the simple shape it is given: inside [`TOLERANCE`], so
/// the file still plays there.
const SIMPLE_TOLERANCE: f64 = 0.015;

/// The largest side of a reduced fraction that still reads as a shape (5:3, not 99:58).
const SIMPLE_SIDE: u32 = 20;

/// The shapes people know by name, landscape. Tried before the reduced fraction, so 1280×800
/// is 16:10 and not 8:5, and 1366×768 is 16:9.
const KNOWN: &[(u32, u32)] = &[(16, 9), (16, 10), (4, 3), (3, 2), (5, 4)];

/// A frame shape, width to height, such as 9:16. Never square (the server refuses square
/// pictures), and both sides are 1 to 100.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Shape {
    width: u32,
    height: u32,
}

impl Shape {
    /// The shape `width`:`height`, or `None` when the server would refuse it.
    pub fn new(width: u32, height: u32) -> Option<Shape> {
        let side = 1..=MAX_SIDE;
        (side.contains(&width) && side.contains(&height) && width != height).then_some(Shape { width, height })
    }

    /// The shape of a `width`×`height` pixel screen. `None` for an unknown (zero) size, for a
    /// square or all but square screen, and for one longer than 100:1.
    pub fn of_screen(width: u32, height: u32) -> Option<Shape> {
        if width == 0 || height == 0 || width == height {
            return None;
        }
        let aspect = f64::from(width) / f64::from(height);
        let near = |s: &Shape, tolerance: f64| (aspect - s.aspect()).abs() <= s.aspect() * tolerance;
        let known = KNOWN
            .iter()
            .flat_map(|&(w, h)| [Shape { width: w, height: h }, Shape { width: h, height: w }])
            .find(|s| near(s, NAME_TOLERANCE));
        if known.is_some() {
            return known;
        }
        let divisor = gcd(width, height);
        if let Some(exact) = Shape::new(width / divisor, height / divisor) {
            if exact.width.max(exact.height) <= SIMPLE_SIDE {
                return Some(exact);
            }
        }
        // An odd size (1072×1448, 1024×600): the simplest shape near enough.
        (1..=MAX_SIDE)
            .filter_map(|short| {
                let long = |ratio: f64| (ratio * f64::from(short)).round() as u32;
                if aspect > 1.0 { Shape::new(long(aspect), short) } else { Shape::new(short, long(1.0 / aspect)) }
            })
            .find(|s| near(s, SIMPLE_TOLERANCE))
    }

    pub fn width(self) -> u32 {
        self.width
    }

    pub fn height(self) -> u32 {
        self.height
    }

    /// Width over height.
    pub fn aspect(self) -> f64 {
        f64::from(self.width) / f64::from(self.height)
    }

    pub fn is_portrait(self) -> bool {
        self.height > self.width
    }

    /// Whether the server plays a file sent for this shape on a `width`×`height` screen.
    pub fn plays_on(self, width: u32, height: u32) -> bool {
        width > 0
            && height > 0
            && (f64::from(width) / f64::from(height) - self.aspect()).abs() <= self.aspect() * TOLERANCE
    }

    /// As the user reads it: `9:16`.
    pub fn label(self) -> String {
        format!("{}:{}", self.width, self.height)
    }
}

/// As the server and file names write it: `9x16`.
impl fmt::Display for Shape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

/// From `9x16`.
impl FromStr for Shape {
    type Err = String;

    fn from_str(text: &str) -> Result<Shape, String> {
        let sides = text.trim().split_once(['x', 'X']);
        sides
            .and_then(|(w, h)| Shape::new(w.parse().ok()?, h.parse().ok()?))
            .ok_or_else(|| format!("\"{text}\" is not a frame shape"))
    }
}

/// What one file is for: a frame shape, or (`None`) the whole photo.
pub type Cut = Option<Shape>;

/// One shape to offer, with the frames (indices into the list given to [`offered`]) that play
/// a file sent for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub shape: Shape,
    pub frames: Vec<usize>,
}

/// The shapes to offer for frames with these screen sizes, in the frames' order. Frames a
/// shape already offered plays on share it; a frame of unknown or square size adds none.
pub fn offered(screens: &[Option<(u32, u32)>]) -> Vec<Offer> {
    let mut shapes: Vec<Shape> = Vec::new();
    for &(w, h) in screens.iter().flatten() {
        if !shapes.iter().any(|s| s.plays_on(w, h)) {
            shapes.extend(Shape::of_screen(w, h));
        }
    }
    shapes
        .into_iter()
        .map(|shape| {
            let plays = |s: &Option<(u32, u32)>| s.is_some_and(|(w, h)| shape.plays_on(w, h));
            Offer { shape, frames: screens.iter().enumerate().filter(|(_, s)| plays(s)).map(|(i, _)| i).collect() }
        })
        .collect()
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(w: u32, h: u32) -> Option<String> {
        Shape::of_screen(w, h).map(Shape::label)
    }

    #[test]
    fn screens_are_called_by_the_shape_people_know() {
        assert_eq!(of(1080, 1920).as_deref(), Some("9:16"), "EO1");
        assert_eq!(of(1200, 1600).as_deref(), Some("3:4"), "the e-ink frame");
        assert_eq!(of(1280, 800).as_deref(), Some("16:10"), "not 8:5");
        assert_eq!(of(800, 1280).as_deref(), Some("10:16"));
        assert_eq!(of(1366, 768).as_deref(), Some("16:9"));
        assert_eq!(of(800, 480).as_deref(), Some("5:3"), "a reduced fraction");
        assert_eq!(of(1072, 1448).as_deref(), Some("3:4"), "an e-reader's, not 57:77");
        assert_eq!(of(1024, 600).as_deref(), Some("12:7"), "not 99:58");
    }

    #[test]
    fn square_and_unknown_screens_have_no_shape() {
        assert_eq!(of(1080, 1080), None);
        assert_eq!(of(0, 1080), None);
        assert_eq!(of(1080, 0), None);
        assert_eq!(of(100_000, 1), None, "no shape the server takes is near it");
    }

    /// Whatever the size, the shape sent for a frame is one the server plays on that frame.
    #[test]
    fn a_screens_shape_plays_on_that_screen() {
        for w in (320..4000).step_by(37) {
            for h in (320..4000).step_by(41) {
                if let Some(s) = Shape::of_screen(w, h) {
                    assert!(s.plays_on(w, h), "{w}x{h} got {s}");
                    assert_eq!(s.to_string().parse(), Ok(s));
                } else {
                    let aspect = f64::from(w) / f64::from(h);
                    assert!((aspect - 1.0).abs() < 0.02, "{w}x{h} has a shape");
                }
            }
        }
    }

    #[test]
    fn only_what_the_server_takes_is_read() {
        assert_eq!("9x16".parse(), Ok(Shape::new(9, 16).unwrap()));
        for bad in ["", "9", "9:16", "0x5", "5x5", "101x5", "ax5", "9x16x2", "-9x16"] {
            assert!(bad.parse::<Shape>().is_err(), "{bad}");
        }
    }

    #[test]
    fn frames_of_one_shape_share_an_offer_and_others_get_their_own() {
        let frames = [Some((1080, 1920)), Some((1280, 800)), None, Some((2160, 3840)), Some((500, 500)), Some((1920, 1200))];
        let got: Vec<_> = offered(&frames).into_iter().map(|o| (o.shape.label(), o.frames)).collect();
        assert_eq!(got, [("9:16".to_string(), vec![0, 3]), ("16:10".to_string(), vec![1, 5])]);
        assert!(offered(&[]).is_empty());
    }
}

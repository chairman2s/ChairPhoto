//! Turning a picture for display, on every core. `image`'s own does it on one, and across a
//! 67-megapixel portrait of 32-bit floats that took 1.4 s, a fifth of the wait for the photo.

use image::metadata::Orientation;
use rayon::prelude::*;

/// Side of the squares a quarter turn is made in: what is read and what is written both stay
/// in the processor's cache.
const SQUARE: usize = 64;

/// Whether `orientation` swaps width and height.
fn sideways(orientation: Orientation) -> bool {
    use Orientation::*;
    matches!(orientation, Rotate90 | Rotate270 | Rotate90FlipH | Rotate270FlipH)
}

/// The size of a picture of `(w, h)` once it is turned.
pub(super) fn size_of((w, h): (u32, u32), orientation: Orientation) -> (u32, u32) {
    if sideways(orientation) { (h, w) } else { (w, h) }
}

/// `data`, rows of `w` pixels of `N` values, turned as [`image::DynamicImage::apply_orientation`]
/// turns it.
pub(super) fn turned<T: Copy + Send + Sync + Default, const N: usize>(data: Vec<T>, (w, h): (u32, u32), orientation: Orientation) -> Vec<T> {
    let (out_w, out_h) = size_of((w, h), orientation);
    let (w, h, out_w) = (w as usize, h as usize, out_w as usize);
    assert_eq!(data.len(), w * h * N);
    if orientation == Orientation::NoTransforms || data.is_empty() {
        return data;
    }
    let pixels = data.as_chunks::<N>().0;
    // Which pixel lands on `(x, y)`: the one at `start + x * right + y * down`.
    let (last_x, last_y, row) = (w as isize - 1, h as isize - 1, w as isize);
    let (start, right, down) = match orientation {
        Orientation::NoTransforms => (0, 1, row),
        Orientation::FlipHorizontal => (last_x, -1, row),
        Orientation::Rotate180 => (last_y * row + last_x, -1, -row),
        Orientation::FlipVertical => (last_y * row, 1, -row),
        Orientation::Rotate90 => (last_y * row, -row, 1),
        Orientation::Rotate270 => (last_x, row, -1),
        Orientation::Rotate90FlipH => (0, row, 1),
        Orientation::Rotate270FlipH => (last_y * row + last_x, -row, -1),
    };
    let mut out = vec![T::default(); data.len()];
    debug_assert_eq!(out.len(), out_w * out_h as usize * N);
    out.par_chunks_mut(out_w * N * SQUARE).enumerate().for_each(|(band, rows)| {
        for x0 in (0..out_w).step_by(SQUARE) {
            let across = x0..(x0 + SQUARE).min(out_w);
            for (i, line) in rows.chunks_mut(out_w * N).enumerate() {
                let mut from = start + (band * SQUARE + i) as isize * down + x0 as isize * right;
                for to in &mut line.as_chunks_mut::<N>().0[across.clone()] {
                    *to = pixels[from as usize];
                    from += right;
                }
            }
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, GrayImage, Rgb32FImage};

    /// The same as `image` makes of it, for every orientation and for sides that are no whole
    /// number of squares.
    #[test]
    fn every_orientation_is_as_images_own() {
        for (w, h) in [(1u32, 1u32), (5, 3), (64, 65), (200, 131)] {
            let rgb: Vec<f32> = (0..w * h * 3).map(|i| i as f32 - 7.5).collect();
            let gray: Vec<u8> = (0..w * h).map(|i| (i % 251) as u8).collect();
            for exif in 1..=8 {
                let o = Orientation::from_exif(exif).unwrap();
                let mut a = DynamicImage::ImageRgb32F(Rgb32FImage::from_raw(w, h, rgb.clone()).unwrap());
                let mut b = DynamicImage::ImageLuma8(GrayImage::from_raw(w, h, gray.clone()).unwrap());
                a.apply_orientation(o);
                b.apply_orientation(o);
                assert_eq!((a.width(), a.height()), size_of((w, h), o), "{o:?}");
                assert!(turned::<_, 3>(rgb.clone(), (w, h), o) == a.into_rgb32f().into_raw(), "{w}x{h} {o:?}");
                assert!(turned::<_, 1>(gray.clone(), (w, h), o) == b.into_luma8().into_raw(), "{w}x{h} {o:?}");
            }
        }
    }

    /// `cargo test --release -p chairphoto-core --lib turn_speed -- --ignored --nocapture`
    #[test]
    #[ignore = "prints times"]
    fn turn_speed() {
        let (w, h) = (9984u32, 6656u32);
        let rgb = vec![0.5f32; (w * h * 3) as usize];
        let mut own = DynamicImage::ImageRgb32F(Rgb32FImage::from_raw(w, h, rgb.clone()).unwrap());
        let t = std::time::Instant::now();
        own.apply_orientation(Orientation::Rotate270);
        println!("image: {:.2?}", t.elapsed());
        let t = std::time::Instant::now();
        std::hint::black_box(turned::<_, 3>(rgb, (w, h), Orientation::Rotate270));
        println!("here, {} threads: {:.2?}", rayon::current_num_threads(), t.elapsed());
    }
}

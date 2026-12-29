//! The screen-size copies a review shows: JPEGs made for it, held in memory.
//!
//! A copy is encoded from pixels alone, so it carries no EXIF, GPS, IPTC, XMP or thumbnail of
//! the original: there is nothing to strip because nothing is copied over. The picture is
//! what the photo's current look renders to (`export::render_export_image`), upright.

use super::qr::Qr;
use image::{DynamicImage, ImageEncoder};

/// The long edge of a copy: a TV's width.
pub const LONG_EDGE: u32 = 1920;
const QUALITY: u8 = 82;

/// `picture` as a review's copy: at most [`LONG_EDGE`] on its long side, as JPEG, with its
/// width and height.
pub fn encode(picture: &DynamicImage) -> Result<(Vec<u8>, u32, u32), String> {
    let small = crate::export::downscale_to_long_edge(picture.clone(), LONG_EDGE).to_rgb8();
    let (w, h) = small.dimensions();
    if w == 0 || h == 0 {
        return Err("the photo rendered empty".into());
    }
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, QUALITY)
        .write_image(small.as_raw(), w, h, image::ExtendedColorType::Rgb8)
        .map_err(|e| e.to_string())?;
    Ok((out, w, h))
}

/// A QR code as a PNG: black on white, `scale` pixels a module, with the quiet zone of four
/// modules the standard asks for.
pub fn qr_png(qr: &Qr, scale: u32) -> Vec<u8> {
    const QUIET: u32 = 4;
    let scale = scale.clamp(1, 32);
    let side = (qr.size() as u32 + 2 * QUIET) * scale;
    let pixels = image::GrayImage::from_fn(side, side, |x, y| {
        let (mx, my) = ((x / scale).checked_sub(QUIET), (y / scale).checked_sub(QUIET));
        let dark = matches!((mx, my), (Some(mx), Some(my)) if qr.dark(mx as usize, my as usize));
        image::Luma([if dark { 0 } else { 255 }])
    });
    let mut out = Vec::new();
    // Writing to memory does not fail; an empty answer would show as a broken picture.
    let _ = image::codecs::png::PngEncoder::new(&mut out).write_image(pixels.as_raw(), side, side, image::ExtendedColorType::L8);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_is_a_small_jpeg_with_no_metadata() {
        let big = DynamicImage::ImageRgb8(image::RgbImage::from_fn(3000, 2000, |x, y| image::Rgb([(x % 256) as u8, (y % 256) as u8, 90])));
        let (bytes, w, h) = encode(&big).unwrap();
        assert_eq!((w, h), (1920, 1280));
        assert_eq!(&bytes[..2], &[0xFF, 0xD8], "a JPEG");
        let back = image::load_from_memory(&bytes).unwrap();
        assert_eq!((back.width(), back.height()), (1920, 1280));
        // No APP1 (EXIF, XMP), APP2 (ICC) or APP13 (IPTC) segment: only what a picture needs.
        let mut at = 2;
        while at + 4 <= bytes.len() && bytes[at] == 0xFF && bytes[at + 1] != 0xDA {
            assert!(!matches!(bytes[at + 1], 0xE1 | 0xE2 | 0xED), "segment {:02X}", bytes[at + 1]);
            at += 2 + usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
        }
        assert!(!bytes.windows(4).any(|w| w == b"Exif"));
    }

    #[test]
    fn a_small_picture_is_not_enlarged_and_an_empty_one_is_refused() {
        let small = DynamicImage::ImageRgb8(image::RgbImage::new(300, 200));
        assert_eq!(encode(&small).map(|(_, w, h)| (w, h)), Ok((300, 200)));
        assert!(encode(&DynamicImage::ImageRgb8(image::RgbImage::new(0, 0))).is_err());
    }

    #[test]
    fn the_qr_png_has_its_quiet_zone() {
        let qr = super::super::qr::encode("http://192.168.1.2:4000/r/abc/").unwrap();
        let png = image::load_from_memory(&qr_png(&qr, 3)).unwrap().to_luma8();
        let side = (qr.size() as u32 + 8) * 3;
        assert_eq!(png.dimensions(), (side, side));
        assert_eq!(png.get_pixel(0, 0).0, [255]);
        assert_eq!(png.get_pixel(11, 11).0, [255], "the last pixel of the quiet zone");
        assert_eq!(png.get_pixel(12, 12).0, [0], "the corner of the first finder pattern");
        assert_eq!(png.get_pixel(side - 1, side - 1).0, [255]);
    }
}

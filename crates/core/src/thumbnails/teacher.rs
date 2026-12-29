//! The camera's own picture of a photo, for measuring its look against (`develop::look`).

use super::*;

/// The camera's picture of the file at `path`, upright and in sRGB.
///
/// The cached 2048 px preview when there is one: the same picture [`preview_bytes`] gives.
/// When there is none it is NOT made here. Making it means shrinking the camera's embedded
/// JPEG (the full frame, for many cameras) and encoding it in three sizes, and a first picture
/// would wait seconds for a file it then decodes again. The embedded JPEG is decoded as the
/// preview would be, made as small as the preview by the same averaging, and converted from
/// Adobe RGB like it, both in `chairphoto_rawdev` (optimized in every build, and on all
/// cores): the preview's picture before its JPEG encoding. Nothing is written; the preview
/// stays whoever shows it to make.
pub fn camera_picture(path: &Path) -> Option<RgbImage> {
    if let Some(cached) = cache_path_for(path, PREVIEW).ok().and_then(|p| std::fs::read(p).ok()) {
        if let Ok(preview) = image::load_from_memory(&cached) {
            return Some(preview.to_rgb8());
        }
    }
    let probe = probe_colour_space_beside(path);
    let whole = extract_and_decode(path, PREVIEW.max).ok()?.into_rgb8();
    let (w, h) = (whole.width() as usize, whole.height() as usize);
    let (mut small, w, h) = chairphoto_rawdev::colour::shrink_rgb8(whole.as_raw(), w, h, PREVIEW.max as usize);
    if let Some(probe) = probe {
        let _ = probe.join();
    }
    if is_adobe_rgb(path) {
        chairphoto_rawdev::colour::adobe_rgb8_to_srgb(&mut small);
    }
    RgbImage::from_raw(w as u32, h as u32, small)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without a cached preview the picture is made from the file, small, and nothing is
    /// cached; with one it is the preview. The two are the same picture.
    #[test]
    fn the_cameras_picture_does_not_make_the_preview() {
        let _cache = super::super::tests::test_lock();
        let dir = crate::test_support::TestTmpDir::new("teacher");
        std::env::set_var("XDG_CACHE_HOME", dir.join("xdg"));
        let file = dir.join("frame.jpg");
        let frame = RgbImage::from_fn(3000, 2000, |x, y| image::Rgb([(x / 12) as u8, (y / 8) as u8, ((x + y) / 20) as u8]));
        frame.save(&file).unwrap();
        let cached = cache_path_for(&file, PREVIEW).unwrap();

        let preview_size = (2048, 1365);
        let fresh = camera_picture(&file).expect("a picture");
        assert_eq!((fresh.width(), fresh.height()), (preview_size.0, preview_size.1));
        assert!(!cached.exists(), "the preview was made on the way");

        let preview = image::load_from_memory(&preview_bytes(&file).unwrap()).unwrap().to_rgb8();
        assert!(cached.exists());
        assert!(camera_picture(&file).unwrap() == preview, "a cached preview is the picture");

        assert_eq!(preview.dimensions(), fresh.dimensions());
        let off: u64 = preview.iter().zip(fresh.as_raw()).map(|(a, b)| a.abs_diff(*b) as u64).sum();
        assert!((off as f64 / fresh.len() as f64) < 1.0, "mean difference {} levels", off as f64 / fresh.len() as f64);
    }

    /// The conversion from Adobe RGB is the preview's own, to the byte.
    #[test]
    fn the_cameras_picture_is_converted_like_the_preview() {
        let mut seed = 0x1234_5678_9abc_def1u64;
        let bytes: Vec<u8> = (0..64 * 64 * 3)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed >> 32) as u8
            })
            .collect();
        let mut preview = RgbImage::from_raw(64, 64, bytes.clone()).unwrap();
        adobe_rgb_to_srgb_plain(&mut preview);
        let mut ours = bytes;
        chairphoto_rawdev::colour::adobe_rgb8_to_srgb(&mut ours);
        assert!(preview.as_raw() == &ours);
    }
}

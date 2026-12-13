//! The writer's stamp: which catalog put a file on the share (docs/eo1.md "Whose file it
//! is").
//!
//! Two catalogs holding the same photo (a laptop's and a desktop's) give its file the same
//! name on a shared EO1 folder. A catalog's record of that name can go stale: it wrote the
//! file, the file was deleted on the share, and the other catalog wrote it again under its
//! own record. Before a sync replaces or deletes a file, it reads the file's stamp; a file
//! another catalog wrote is left alone.
//!
//! The stamp is the writing catalog's identity (`settings.catalog_uuid`) in a JPEG comment
//! (COM) segment, placed after the APPn segments: `chairphoto-eo1 catalog=<catalog uuid>`.
//! In the file, so it is renamed into place with the file and copied with it to a new NAS,
//! and no second file can drift from it. It names the catalog, not the write, so a run that
//! stopped between its record write and its rename still knows its own file. It holds no
//! photo data; viewers and the server ignore comments. A file written before stamps has
//! none, and its record decides as it did then.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const PREFIX: &str = "chairphoto-eo1 ";

/// `jpeg` stamped as written by catalog `catalog`: a COM segment after the leading APPn
/// segments (EXIF, XMP and ICC stay first, where readers look for them).
pub fn stamp(jpeg: &[u8], catalog: &str) -> Result<Vec<u8>, String> {
    if jpeg.len() < 4 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return Err("not a JPEG".into());
    }
    let mut at = 2;
    while at + 4 <= jpeg.len() && jpeg[at] == 0xFF && (0xE0..=0xEF).contains(&jpeg[at + 1]) {
        let len = u16::from_be_bytes([jpeg[at + 2], jpeg[at + 3]]) as usize;
        if len < 2 || at + 2 + len > jpeg.len() {
            return Err("a JPEG segment runs past the end".into());
        }
        at += 2 + len;
    }
    let payload = format!("{PREFIX}catalog={catalog}");
    let mut out = Vec::with_capacity(jpeg.len() + payload.len() + 4);
    out.extend_from_slice(&jpeg[..at]);
    out.extend_from_slice(&[0xFF, 0xFE]);
    out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(payload.as_bytes());
    out.extend_from_slice(&jpeg[at..]);
    Ok(out)
}

/// The catalog stamped in the file at `path`: `Ok(None)` for a file with no stamp (written
/// before stamps, or not by the module at all). Reads only the segments before the image
/// data. Blocking (reads the share); `NotFound` passes through.
pub fn writer(path: &Path) -> std::io::Result<Option<String>> {
    let mut f = std::fs::File::open(path)?;
    let mut head = [0u8; 2];
    if f.read_exact(&mut head).is_err() || head != [0xFF, 0xD8] {
        return Ok(None);
    }
    // The module's own files have a handful of segments before the scan.
    for _ in 0..64 {
        let mut marker = [0u8; 4];
        if f.read_exact(&mut marker).is_err() || marker[0] != 0xFF {
            return Ok(None);
        }
        // The scan starts (or the image ends): no more header segments.
        if marker[1] == 0xDA || marker[1] == 0xD9 {
            return Ok(None);
        }
        let len = u16::from_be_bytes([marker[2], marker[3]]) as usize;
        if len < 2 {
            return Ok(None);
        }
        if marker[1] == 0xFE {
            let mut payload = vec![0u8; len - 2];
            f.read_exact(&mut payload)?;
            if let Some(rest) = std::str::from_utf8(&payload).ok().and_then(|t| t.strip_prefix(PREFIX)) {
                return Ok(rest.split(' ').find_map(|kv| kv.strip_prefix("catalog=")).map(str::to_string));
            }
        } else {
            f.seek(SeekFrom::Current(len as i64 - 2))?;
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTmpDir;

    fn jpeg() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(9, 16, image::Rgb([10, 20, 30]));
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img).write_to(&mut out, image::ImageFormat::Jpeg).unwrap();
        out.into_inner()
    }

    #[test]
    fn a_stamped_jpeg_names_its_writer_and_still_decodes() {
        let dir = TestTmpDir::new("eo1-stamp");
        let plain = jpeg();
        let stamped = stamp(&plain, "cat-a").unwrap();
        assert_eq!(&stamped[..4], &plain[..4], "SOI, then the encoder's own first segment");
        let img = image::load_from_memory(&stamped).unwrap();
        assert_eq!((img.width(), img.height()), (9, 16));
        let path = dir.join("a.jpg");
        std::fs::write(&path, &stamped).unwrap();
        assert_eq!(writer(&path).unwrap().as_deref(), Some("cat-a"));
        std::fs::write(&path, &plain).unwrap();
        assert_eq!(writer(&path).unwrap(), None, "no stamp");
        std::fs::write(&path, b"put here by hand").unwrap();
        assert_eq!(writer(&path).unwrap(), None, "not a JPEG");
        assert_eq!(writer(&dir.join("gone.jpg")).unwrap_err().kind(), std::io::ErrorKind::NotFound);
        assert!(stamp(b"nope", "cat-a").is_err());
    }
}

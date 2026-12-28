//! The f-number and the distance between two pixels, for how wide diffraction spreads a point
//! (`chairphoto_rawdev::sharpen::Optics`). Read from the file alone, never from the catalog or by
//! another program: a version drawn again from the same file must get the same numbers. So a
//! change to what this answers is a new sharpening method (`develop_source::Sharpen::METHOD`).
//!
//! No field states the pitch, and each that it follows from is sometimes wrong by a factor: Canon
//! writes the 6D Mark II's focal plane resolution 1.5 times too high, a picture cropped or
//! zoomed in the camera has another 35 mm equivalent, and a model's sensor says nothing about a
//! file that holds part of it. So **two of them have to agree**, else the pitch is unknown.
//! Two makers' files may say only one thing, which is then taken: Olympus's format has a single
//! sensor size, and older Nikons give the 35 mm equivalent alone. A few percent off do no harm.

use super::ffi;
use crate::lens::tiff::Tiff;
use chairphoto_rawdev::sharpen::Optics;
use std::io::Read;
use std::path::Path;

/// The diagonal of 35 mm film in millimetres.
const FILM: f32 = 43.267;
/// How far two readings may differ. APS-C sensors alone differ by 6 %.
const AGREE: f32 = 1.12;

/// What the file says of the lens and the sensor; 0 for what it does not say.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Said {
    f_number: f32,
    focal: f32,
    /// The focal length that shows the same angle on 35 mm film.
    equivalent: f32,
    /// The sensor's diagonal by the camera's model, in millimetres.
    diagonal: f32,
    /// The maker is one whose single reading counts.
    one_will_do: bool,
    /// By the focal plane resolution, in micrometres.
    focal_plane_pitch: f32,
}

impl Said {
    /// From the file at `path` and what LibRaw read of it.
    pub(super) fn of(lr: &ffi::libraw_data_t, path: &Path) -> Said {
        let format = u32::from(lr.lens.makernotes.CameraFormat);
        let exif = exif(path).unwrap_or_default();
        Said {
            f_number: lr.other.aperture,
            focal: lr.other.focal_len,
            equivalent: if exif.zoom > 1.0 { 0.0 } else { f32::from(lr.lens.FocalLengthIn35mmFormat) },
            diagonal: match format {
                ffi::LibRaw_camera_formats_LIBRAW_FORMAT_FF => FILM,
                ffi::LibRaw_camera_formats_LIBRAW_FORMAT_APSC => 28.0,
                ffi::LibRaw_camera_formats_LIBRAW_FORMAT_APSH => 33.8,
                ffi::LibRaw_camera_formats_LIBRAW_FORMAT_FT => 21.63,
                ffi::LibRaw_camera_formats_LIBRAW_FORMAT_1INCH => 15.86,
                ffi::LibRaw_camera_formats_LIBRAW_FORMAT_CROP645 => 54.8,
                _ => 0.0,
            },
            one_will_do: matches!(
                lr.idata.maker_index,
                ffi::LibRaw_cameramaker_index_LIBRAW_CAMERAMAKER_Olympus
                    | ffi::LibRaw_cameramaker_index_LIBRAW_CAMERAMAKER_OmDigital
                    | ffi::LibRaw_cameramaker_index_LIBRAW_CAMERAMAKER_Nikon
            ),
            focal_plane_pitch: exif.pitch,
        }
    }

    /// `size`: the file's picture in pixels.
    pub(super) fn optics(&self, (w, h): (u32, u32)) -> Option<Optics> {
        let pixels = (w as f32).hypot(h as f32);
        // 0.5 to 20 µm covers phones to the first digital backs.
        let real = |pitch: f32| (0.5..20.0).contains(&pitch).then_some(pitch);
        let by_diagonal = |mm: f32| real(1000.0 * mm / pixels);
        let readings = [real(self.focal_plane_pitch), by_diagonal(self.diagonal), by_diagonal(FILM * self.focal / self.equivalent)];
        let agree = |a: f32, b: f32| a.max(b) <= AGREE * a.min(b);
        let given: Vec<f32> = readings.into_iter().flatten().collect();
        let pitch_um = match given[..] {
            [one] if self.one_will_do => one,
            // The first that another one confirms.
            _ => (0..given.len()).find(|&i| given[i + 1..].iter().any(|v| agree(given[i], *v))).map(|i| given[i])?,
        };
        // LibRaw has 0 for a lens the camera cannot talk to.
        (0.7..=64.0).contains(&self.f_number).then_some(Optics { f_number: self.f_number, pitch_um })
    }
}

/// What LibRaw does not hand over of the EXIF block; 0 for what is not there.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Exif {
    /// The distance between pixels by the focal plane resolution, in micrometres.
    pitch: f32,
    /// The digital zoom.
    zoom: f32,
}

/// Only from files that are TIFFs, and Canon's CR3, which has its EXIF block as a TIFF inside.
fn exif(path: &Path) -> Option<Exif> {
    let mut head = Vec::new();
    std::fs::File::open(path).ok()?.take(1 << 16).read_to_end(&mut head).ok()?;
    let open = |base| Tiff::open(std::fs::File::open(path).ok()?, base);
    let (mut tiff, exif) = if head.get(4..12) == Some(b"ftypcrx ") {
        let at = head.windows(4).position(|b| b == b"CMT2")? + 4;
        let tiff = open(at as u64)?;
        let first = tiff.first;
        (tiff, first)
    } else {
        let mut tiff = open(0)?;
        let main = tiff.ifd(tiff.first)?;
        let exif = tiff.offset(main.get(&0x8769)?)?;
        (tiff, exif)
    };
    let tags = tiff.ifd(exif)?;
    let mut number = |tag| tags.get(&tag).filter(|e| e.count == 1).and_then(|e| tiff.numbers(e)).map(|v| v[0]);
    let per_unit = number(0xa20e).filter(|v| *v > 0.0);
    let micrometres = match number(0xa210).unwrap_or(2.0) as u32 {
        2 => 25_400.0,
        3 => 10_000.0,
        4 => 1_000.0,
        5 => 1.0,
        _ => 0.0,
    };
    Some(Exif { pitch: per_unit.map_or(0.0, |v| micrometres / v), zoom: number(0xa404).unwrap_or(0.0) })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL_FRAME: Said = Said { f_number: 8.0, focal: 50.0, equivalent: 50.0, diagonal: FILM, one_will_do: false, focal_plane_pitch: 0.0 };

    fn pitch(said: Said, size: (u32, u32)) -> Option<f32> {
        said.optics(size).map(|o| o.pitch_um)
    }

    /// Numbers as the cameras named write them.
    #[test]
    fn a_pitch_needs_two_readings_that_agree() {
        let near = |said, size, want: f32| {
            let got = pitch(said, size).unwrap_or(0.0);
            assert!((got / want - 1.0).abs() < 0.05, "{got} for {want}: {said:?}");
        };
        near(FULL_FRAME, (6000, 4000), 6.0); // Sony A7C
        near(Said { focal: 17.0, equivalent: 25.0, diagonal: 0.0, one_will_do: true, ..FULL_FRAME }, (3008, 2000), 7.8); // Nikon D40
        let canon = Said { equivalent: 0.0, ..FULL_FRAME };
        near(Said { focal_plane_pitch: 25_400.0 / 5773.08, ..canon }, (8192, 5464), 4.4); // R5
        near(Said { focal_plane_pitch: 4.17, equivalent: 38.0, focal: 24.0, diagonal: 0.0, ..canon }, (5472, 3648), 4.17);

        // Wrong by a factor in one place, with nothing or only one other reading to go by.
        assert_eq!(pitch(Said { focal_plane_pitch: 25_400.0 / 6673.8, ..canon }, (6240, 4160)), None, "the 6D Mark II's");
        assert_eq!(pitch(Said { focal_plane_pitch: 10_000.0 / 5773.08, ..canon }, (8192, 5464)), None, "another unit");
        assert_eq!(pitch(Said { equivalent: 75.0, ..FULL_FRAME }, (6000, 4000)), None, "zoomed in the camera");
        assert_eq!(pitch(FULL_FRAME, (3000, 2000)), pitch(FULL_FRAME, (6000, 4000)).map(|p| 2.0 * p), "a smaller RAW has larger pixels");
        assert_eq!(pitch(Said { focal: 0.0, equivalent: 0.0, ..FULL_FRAME }, (6000, 4000)), None, "an adapted lens");
        assert_eq!(pitch(Said { diagonal: 0.0, ..FULL_FRAME }, (6000, 4000)), None, "one reading alone");
        assert_eq!(pitch(Said { focal: f32::NAN, focal_plane_pitch: f32::INFINITY, ..FULL_FRAME }, (6000, 4000)), None);
        assert_eq!(pitch(Said { equivalent: 75.0, one_will_do: true, ..FULL_FRAME }, (6000, 4000)), None, "two that differ");
        // Two against one.
        near(Said { focal_plane_pitch: 12.2, ..FULL_FRAME }, (6000, 4000), 6.0);
    }

    #[test]
    fn olympus_is_known_by_its_format_and_nothing_without_an_f_number() {
        let olympus = Said { f_number: 4.5, focal: 45.0, equivalent: 0.0, diagonal: 21.63, one_will_do: true, focal_plane_pitch: 0.0 };
        assert!((olympus.optics((5184, 3888)).unwrap().pitch_um - 3.34).abs() < 0.02);
        for f_number in [0.0, f32::NAN, f32::INFINITY, 200.0] {
            assert_eq!(Said { f_number, ..olympus }.optics((5184, 3888)), None, "{f_number}");
        }
    }

    /// A little-endian TIFF directory with these entries (tag, kind, value).
    fn directory(entries: &[(u16, u16, u32)]) -> Vec<u8> {
        let mut b = (entries.len() as u16).to_le_bytes().to_vec();
        for (tag, kind, value) in entries {
            b.extend([tag.to_le_bytes(), kind.to_le_bytes()].concat());
            b.extend([1u32.to_le_bytes(), value.to_le_bytes()].concat());
        }
        b
    }

    #[test]
    fn the_exif_block_is_read_from_a_tiff_and_a_cr3() {
        let dir = crate::test_support::TestTmpDir::new("focal-plane");
        let read = |name: &str, bytes: &[u8]| {
            std::fs::write(dir.join(name), bytes).unwrap();
            exif(&dir.join(name))
        };
        let resolution = |at: u32| [(0xa20e, 5, at), (0xa210, 3, 3), (0xa404, 3, 2)];
        let want = Some(Exif { pitch: 5.0, zoom: 2.0 });
        let number = [2_000_000u32.to_le_bytes(), 1000u32.to_le_bytes()].concat(); // 2000 per cm
        let tiff = [b"II*\0\x08\0\0\0".to_vec(), directory(&[(0x8769, 4, 22)]), directory(&resolution(60)), number.clone()].concat();
        assert_eq!(read("a.cr2", &tiff), want);
        let inner = [b"II*\0\x08\0\0\0".to_vec(), directory(&resolution(46)), number].concat();
        let cr3 = [&b"\0\0\0\x18ftypcrx \0\0\0\x01...."[..], b"\0\0\0\x40CMT2", &inner].concat();
        assert_eq!(read("a.cr3", &cr3), want);
        assert_eq!(read("b.cr3", &cr3[..cr3.len() - 4]), Some(Exif { pitch: 0.0, zoom: 2.0 }), "cut short");
        assert_eq!(read("a.raf", b"FUJIFILMCCD-RAW "), None);
    }
}

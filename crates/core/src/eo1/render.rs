//! The EO1 render: a photo version as an upright, exactly 9:16 sRGB JPEG (docs/eo1.md
//! "Export format").
//!
//! The pixels come from the Show-off export path (`export::render_export_image`, what
//! `ExportPreset::ShowOff` renders): the chosen version from the full-resolution source with
//! its edits, or the embedded full-size preview for the unedited original, on the
//! EXIF-oriented frame and turned by the user rotation — already upright either way. This module only crops that frame to the EO1 crop, scales it down to the long
//! edge (never up), and encodes it:
//!
//! - 4:2:0 JPEG at the chosen quality, with the sRGB ICC profile embedded;
//! - EXIF written fresh, never copied from the original: `Orientation` 1 (the pixels are
//!   upright), the capture date, the caption as `ImageDescription`, `ColorSpace` sRGB. Nothing
//!   else, so no GPS, camera serial or maker notes reach the share;
//! - XMP with the title and caption (`dc:title`, `dc:description`).

use super::crop::{output_size, pixel_rect, CropRect, FRAME_HEIGHT};
use exif::experimental::Writer as ExifWriter;
use exif::{Field, In, Tag, Value};
use image::{DynamicImage, GenericImageView};
use std::sync::OnceLock;

/// What the EO1 file carries besides pixels.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Eo1Meta {
    /// The capture time as the catalog stores it; `None` = unknown.
    pub capture_time: Option<String>,
    pub title: String,
    pub caption: String,
}

/// How the render is encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Eo1Output {
    /// The output's long (vertical) edge at most; 0 = the crop's own size.
    pub long_edge: u32,
    /// JPEG quality, 1–100.
    pub quality: u8,
}

/// A finished render.
#[derive(Debug, Clone)]
pub struct Eo1Jpeg {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Smaller than the frame's 1080×1920: it will look soft there.
    pub soft: bool,
}

/// The sRGB ICC profile every render embeds.
pub fn srgb_icc() -> &'static [u8] {
    static ICC: OnceLock<Vec<u8>> = OnceLock::new();
    ICC.get_or_init(|| moxcms::ColorProfile::new_srgb().encode().unwrap_or_default())
}

/// Crop `frame` (the version, upright) to `crop`, scale and encode it (see the module docs).
pub fn encode(frame: &DynamicImage, crop: CropRect, out: Eo1Output, meta: &Eo1Meta) -> Result<Eo1Jpeg, String> {
    let (fw, fh) = frame.dimensions();
    if fw == 0 || fh == 0 {
        return Err("the render is empty".into());
    }
    let (x, y, cw, ch) = pixel_rect(crop, fw, fh);
    let (ow, oh) = output_size(ch, out.long_edge);
    let cropped = frame.crop_imm(x, y, cw, ch);
    let scaled = if (ow, oh) == (cw, ch) {
        cropped
    } else {
        cropped.resize_exact(ow, oh, image::imageops::FilterType::Lanczos3)
    };
    let rgb = scaled.to_rgb8();
    let (w16, h16) = (u16::try_from(ow).map_err(|_| "too wide")?, u16::try_from(oh).map_err(|_| "too tall")?);

    let mut bytes = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut bytes, out.quality.clamp(1, 100));
    encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
    encoder.add_exif_metadata(&exif_block(meta)?).map_err(|e| e.to_string())?;
    encoder.add_app_segment(1, xmp_segment(meta)).map_err(|e| e.to_string())?;
    let icc = srgb_icc();
    if icc.is_empty() {
        return Err("the sRGB profile could not be built".into());
    }
    encoder.add_icc_profile(icc).map_err(|e| e.to_string())?;
    encoder.encode(rgb.as_raw(), w16, h16, jpeg_encoder::ColorType::Rgb).map_err(|e| e.to_string())?;
    Ok(Eo1Jpeg { bytes, width: ow, height: oh, soft: oh < FRAME_HEIGHT })
}

/// EXIF's `YYYY:MM:DD HH:MM:SS` from the catalog's capture time, if it reads as one.
fn exif_date(capture_time: Option<&str>) -> Option<String> {
    let t = capture_time?.trim();
    let b = t.as_bytes();
    if b.len() < 19 || !t.is_char_boundary(19) {
        return None;
    }
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    if !(digits(0..4) && digits(5..7) && digits(8..10) && digits(11..13) && digits(14..16) && digits(17..19)) {
        return None;
    }
    Some(format!("{}:{}:{} {}", &t[0..4], &t[5..7], &t[8..10], &t[11..19]))
}

/// The TIFF block of the render's EXIF (see the module docs).
fn exif_block(meta: &Eo1Meta) -> Result<Vec<u8>, String> {
    let ascii = |s: &str| Value::Ascii(vec![s.as_bytes().to_vec()]);
    let mut fields = vec![
        Field { tag: Tag::Orientation, ifd_num: In::PRIMARY, value: Value::Short(vec![1]) },
        Field { tag: Tag::ColorSpace, ifd_num: In::PRIMARY, value: Value::Short(vec![1]) },
    ];
    let caption = meta.caption.trim();
    if !caption.is_empty() {
        fields.push(Field { tag: Tag::ImageDescription, ifd_num: In::PRIMARY, value: ascii(caption) });
    }
    if let Some(date) = exif_date(meta.capture_time.as_deref()) {
        fields.push(Field { tag: Tag::DateTimeOriginal, ifd_num: In::PRIMARY, value: ascii(&date) });
        fields.push(Field { tag: Tag::DateTime, ifd_num: In::PRIMARY, value: ascii(&date) });
    }
    let mut writer = ExifWriter::new();
    for f in &fields {
        writer.push_field(f);
    }
    let mut buf = std::io::Cursor::new(Vec::new());
    writer.write(&mut buf, false).map_err(|e| e.to_string())?;
    Ok(buf.into_inner())
}

fn xml_escape(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .fold(String::new(), |mut out, c| {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                c => out.push(c),
            }
            out
        })
}

/// The APP1 XMP segment: the title and caption, when there are any.
fn xmp_segment(meta: &Eo1Meta) -> Vec<u8> {
    let alt = |name: &str, value: &str| {
        let v = value.trim();
        if v.is_empty() {
            String::new()
        } else {
            format!("<dc:{name}><rdf:Alt><rdf:li xml:lang=\"x-default\">{}</rdf:li></rdf:Alt></dc:{name}>", xml_escape(v))
        }
    };
    let packet = format!(
        "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\
         <x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\
         <rdf:Description rdf:about=\"\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\">{}{}</rdf:Description>\
         </rdf:RDF></x:xmpmeta><?xpacket end=\"w\"?>",
        alt("title", &meta.title),
        alt("description", &meta.caption),
    );
    let mut segment = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
    segment.extend_from_slice(packet.as_bytes());
    // An APP segment holds at most 65533 bytes; titles and captions are far smaller, but a
    // pathological caption must not fail the render.
    segment.truncate(65533);
    segment
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The facts acceptance check 1 asks of one EO1 file: its size, EXIF orientation, colour
    /// space and ICC profile, GPS, chroma subsampling, and the title and caption.
    #[derive(Debug)]
    pub(crate) struct Inspected {
        pub width: u32,
        pub height: u32,
        pub orientation: Option<u32>,
        pub has_gps: bool,
        pub icc_is_srgb: bool,
        pub subsampling_420: bool,
        pub date: Option<String>,
        pub xmp: String,
    }

    /// Read back a written JPEG (or panic): pixels through `image`, EXIF through kamadak-exif,
    /// the ICC profile through moxcms, the SOF header for the chroma sampling.
    pub(crate) fn inspect(bytes: &[u8]) -> Inspected {
        let img = image::load_from_memory(bytes).expect("decodes as an image");
        assert_eq!(image::guess_format(bytes).unwrap(), image::ImageFormat::Jpeg);
        let exif = exif::Reader::new().read_from_container(&mut std::io::Cursor::new(bytes)).ok();
        let field_u32 = |tag| exif.as_ref().and_then(|e| e.get_field(tag, In::PRIMARY)).and_then(|f| f.value.get_uint(0));
        let has_gps = exif.as_ref().is_some_and(|e| e.fields().any(|f| f.ifd_num == In::PRIMARY && f.tag.context() == exif::Context::Gps))
            || exif.as_ref().is_some_and(|e| e.get_field(Tag::GPSInfoIFDPointer, In::PRIMARY).is_some());
        let date = exif
            .as_ref()
            .and_then(|e| e.get_field(Tag::DateTimeOriginal, In::PRIMARY))
            .map(|f| f.display_value().to_string());
        let icc = icc_from_jpeg(bytes);
        let icc_is_srgb = icc.as_deref().and_then(|b| moxcms::ColorProfile::new_from_slice(b).ok()).is_some_and(|p| {
            let s = moxcms::ColorProfile::new_srgb();
            let close = |a: moxcms::Xyzd, b: moxcms::Xyzd| (a.x - b.x).abs() < 1e-3 && (a.y - b.y).abs() < 1e-3 && (a.z - b.z).abs() < 1e-3;
            close(p.red_colorant, s.red_colorant) && close(p.green_colorant, s.green_colorant) && close(p.blue_colorant, s.blue_colorant)
        });
        let xmp = find_segment(bytes, 0xE1, b"http://ns.adobe.com/xap/1.0/\0")
            .map(|s| String::from_utf8_lossy(&s).into_owned())
            .unwrap_or_default();
        Inspected {
            width: img.width(),
            height: img.height(),
            orientation: field_u32(Tag::Orientation),
            has_gps,
            icc_is_srgb,
            subsampling_420: luma_sampling(bytes) == Some((2, 2)),
            date,
            xmp,
        }
    }

    /// The JPEG's segments before the scan: (marker, payload).
    fn segments(bytes: &[u8]) -> Vec<(u8, &[u8])> {
        let mut out = Vec::new();
        let mut i = 2;
        while i + 4 <= bytes.len() && bytes[i] == 0xFF {
            let marker = bytes[i + 1];
            let len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
            out.push((marker, &bytes[i + 4..(i + 2 + len).min(bytes.len())]));
            if marker == 0xDA {
                break;
            }
            i += 2 + len;
        }
        out
    }

    fn find_segment(bytes: &[u8], marker: u8, prefix: &[u8]) -> Option<Vec<u8>> {
        segments(bytes).into_iter().find(|(m, p)| *m == marker && p.starts_with(prefix)).map(|(_, p)| p[prefix.len()..].to_vec())
    }

    fn icc_from_jpeg(bytes: &[u8]) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        for (m, p) in segments(bytes) {
            if m == 0xE2 && p.starts_with(b"ICC_PROFILE\0") {
                out.extend_from_slice(&p[14..]);
            }
        }
        (!out.is_empty()).then_some(out)
    }

    /// The luma component's (horizontal, vertical) sampling factors from SOF0.
    fn luma_sampling(bytes: &[u8]) -> Option<(u8, u8)> {
        let (_, sof) = segments(bytes).into_iter().find(|(m, _)| *m == 0xC0 || *m == 0xC2)?;
        let f = *sof.get(7)?;
        Some((f >> 4, f & 0x0F))
    }

    fn landscape(w: u32, h: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(image::RgbImage::from_fn(w, h, |x, y| image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])))
    }

    #[test]
    fn a_render_is_an_exact_9_16_srgb_jpeg_with_orientation_1_and_its_metadata() {
        let meta = Eo1Meta { capture_time: Some("2024-12-24 18:30:00".into()), title: "Jul & <venner>".into(), caption: "Hele gjengen".into() };
        let rect = super::super::crop::default_crop(1.5, None);
        let out = encode(&landscape(3000, 2000), rect, Eo1Output { long_edge: 3840, quality: 90 }, &meta).unwrap();
        let seen = inspect(&out.bytes);
        assert_eq!((seen.width, seen.height), (out.width, out.height));
        assert_eq!(seen.height, 2000, "never upscaled past the crop");
        assert!((seen.width as f64 * 16.0 / 9.0 - seen.height as f64).abs() <= 1.0, "{seen:?}");
        assert_eq!(seen.orientation, Some(1));
        assert!(!seen.has_gps);
        assert!(seen.icc_is_srgb, "sRGB ICC embedded");
        assert!(seen.subsampling_420, "4:2:0");
        assert_eq!(seen.date.as_deref(), Some("2024-12-24 18:30:00"));
        assert!(seen.xmp.contains("Jul &amp; &lt;venner&gt;") && seen.xmp.contains("Hele gjengen"), "{}", seen.xmp);
        assert!(!out.soft, "2000 px tall is not below the frame's 1920");
    }

    #[test]
    fn a_large_render_is_scaled_to_the_long_edge() {
        let rect = super::super::crop::default_crop(0.5625, None);
        let out = encode(&landscape(2700, 4800), rect, Eo1Output { long_edge: 1920, quality: 85 }, &Eo1Meta::default()).unwrap();
        assert_eq!((out.width, out.height), (1080, 1920));
        assert!(!out.soft);
        let small = encode(&landscape(900, 1600), rect, Eo1Output { long_edge: 3840, quality: 90 }, &Eo1Meta::default()).unwrap();
        assert_eq!((small.width, small.height), (900, 1600));
        assert!(small.soft, "below 1080×1920: soft on the frame");
    }
}

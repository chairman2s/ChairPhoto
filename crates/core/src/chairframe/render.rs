//! The file that is sent: a photo version cropped to a frame's shape, or whole, as an upright
//! sRGB JPEG. See docs/chairframe.md ("Rules").
//!
//! The pixels come from the Show-off export path (`export::render_export_image`), upright and
//! with the version's edits. This crops them, scales them down to the long edge (never up),
//! and encodes them with the sRGB profile and metadata **written fresh, never copied from the
//! original**: what [`Meta`] holds and nothing else, so no camera serial or keyword can reach
//! the server, and the position is the catalog's, which the user may have set or corrected.

use super::crop::{output_size, pixel_rect, CropRect};
use super::shape::Shape;
use exif::experimental::Writer as ExifWriter;
use exif::{Field, In, Rational, Tag, Value};
use image::{DynamicImage, GenericImageView};
use std::sync::OnceLock;

/// JPEG quality. The server makes its own rendition from the file.
pub const QUALITY: u8 = 90;

/// Why a whole photo is not sent: the server refuses square pictures.
pub const SQUARE: &str = "The frames cannot show a square picture. Pick a shape to crop it to.";

/// Why a crop is not sent: so few pixels of a nearly square shape that it came out square.
pub const TOO_SMALL: &str = "This crop is too small to send. Zoom out a little.";

/// The most an APP segment of a JPEG holds.
const MAX_SEGMENT: usize = 65533;

/// What the file says about the photo. The position, the place and the people each have a
/// switch: leave out what is off.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Meta {
    pub title: String,
    /// The capture time as the catalog stores it; `None` = unknown.
    pub capture_time: Option<String>,
    /// Latitude and longitude in degrees, north and east positive.
    pub gps: Option<(f64, f64)>,
    pub place: Place,
    pub people: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Place {
    pub city: String,
    pub country: String,
}

/// A finished file.
#[derive(Debug, Clone)]
pub struct Rendered {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Crop `picture` (the version, upright) to `crop` of its shape, or keep it whole, scale it to
/// `long_edge` at most (0 = its own size), and encode it.
pub fn encode(picture: &DynamicImage, crop: Option<(Shape, CropRect)>, long_edge: u32, meta: &Meta) -> Result<Rendered, String> {
    let (pw, ph) = picture.dimensions();
    if pw == 0 || ph == 0 {
        return Err("the render is empty".into());
    }
    let ((x, y, cw, ch), ratio) = match crop {
        Some((shape, rect)) => (pixel_rect(rect, shape.aspect(), pw, ph), shape.aspect()),
        None => ((0, 0, pw, ph), f64::from(pw) / f64::from(ph)),
    };
    let (w, h) = output_size(cw, ch, ratio, long_edge);
    if w == h {
        return Err(if crop.is_some() { TOO_SMALL } else { SQUARE }.into());
    }
    let rgb = if (w, h) == (cw, ch) {
        picture.crop_imm(x, y, cw, ch).to_rgb8()
    } else {
        picture.crop_imm(x, y, cw, ch).resize_exact(w, h, image::imageops::FilterType::Lanczos3).to_rgb8()
    };
    let bytes = jpeg(&rgb, QUALITY, &exif_block(meta)?, &xmp_packet(meta))?;
    Ok(Rendered { bytes, width: w, height: h })
}

/// A 4:2:0 sRGB JPEG with its ICC profile, this EXIF (a TIFF block) and this XMP packet.
pub(crate) fn jpeg(rgb: &image::RgbImage, quality: u8, exif: &[u8], xmp: &str) -> Result<Vec<u8>, String> {
    let w = u16::try_from(rgb.width()).map_err(|_| "too wide")?;
    let h = u16::try_from(rgb.height()).map_err(|_| "too tall")?;
    let icc = srgb_icc();
    if icc.is_empty() {
        return Err("the sRGB profile could not be built".into());
    }
    let mut segment = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
    segment.extend_from_slice(xmp.as_bytes());
    let mut bytes = Vec::new();
    let mut encoder = jpeg_encoder::Encoder::new(&mut bytes, quality.clamp(1, 100));
    encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
    encoder.add_exif_metadata(exif).map_err(|e| e.to_string())?;
    // Half a packet is no packet: one too long for a segment is left out, not cut.
    if segment.len() <= MAX_SEGMENT {
        encoder.add_app_segment(1, segment).map_err(|e| e.to_string())?;
    }
    encoder.add_icc_profile(icc).map_err(|e| e.to_string())?;
    encoder.encode(rgb.as_raw(), w, h, jpeg_encoder::ColorType::Rgb).map_err(|e| e.to_string())?;
    Ok(bytes)
}

/// The sRGB ICC profile every file embeds.
fn srgb_icc() -> &'static [u8] {
    static ICC: OnceLock<Vec<u8>> = OnceLock::new();
    ICC.get_or_init(|| moxcms::ColorProfile::new_srgb().encode().unwrap_or_default())
}

/// The capture time's date and time of day, `("2024:12:24", "18:30:00")`, from the forms the
/// catalog stores, if it reads as one.
pub(crate) fn exif_date(capture_time: Option<&str>) -> Option<(String, String)> {
    let t = capture_time?.trim();
    let b = t.as_bytes();
    if b.len() < 19 || !t.is_char_boundary(19) {
        return None;
    }
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    if !(digits(0..4) && digits(5..7) && digits(8..10) && digits(11..13) && digits(14..16) && digits(17..19)) {
        return None;
    }
    // A camera whose clock was never set writes zeros.
    if &t[0..4] == "0000" || &t[5..7] == "00" || &t[8..10] == "00" {
        return None;
    }
    Some((format!("{}:{}:{}", &t[0..4], &t[5..7], &t[8..10]), t[11..19].to_string()))
}

/// An angle as EXIF has it: degrees, minutes, and seconds to 1/10000 (3 mm). Rounded as a
/// whole first, so there is never a 60th second.
fn degrees_minutes_seconds(angle: f64) -> Value {
    const PER_SECOND: u32 = 10_000;
    let units = (angle.abs() * 3600.0 * f64::from(PER_SECOND)).round() as u64;
    let (minute, degree) = (60 * u64::from(PER_SECOND), 3600 * u64::from(PER_SECOND));
    let whole = |num: u64| Rational { num: num as u32, denom: 1 };
    let seconds = Rational { num: (units % minute) as u32, denom: PER_SECOND };
    Value::Rational(vec![whole(units / degree), whole(units % degree / minute), seconds])
}

/// The GPS fields of a position on the globe; none for anything else.
fn gps_fields((lat, lng): (f64, f64)) -> Vec<Field> {
    if !(lat.abs() <= 90.0 && lng.abs() <= 180.0) {
        return Vec::new();
    }
    let side = |negative: bool, minus: &str, plus: &str| Value::Ascii(vec![if negative { minus } else { plus }.into()]);
    [
        (Tag::GPSVersionID, Value::Byte(vec![2, 3, 0, 0])),
        (Tag::GPSLatitudeRef, side(lat < 0.0, "S", "N")),
        (Tag::GPSLatitude, degrees_minutes_seconds(lat)),
        (Tag::GPSLongitudeRef, side(lng < 0.0, "W", "E")),
        (Tag::GPSLongitude, degrees_minutes_seconds(lng)),
    ]
    .map(|(tag, value)| Field { tag, ifd_num: In::PRIMARY, value })
    .into()
}

/// The upright orientation, sRGB, the date taken, and the position.
fn exif_block(meta: &Meta) -> Result<Vec<u8>, String> {
    let mut fields = vec![
        Field { tag: Tag::Orientation, ifd_num: In::PRIMARY, value: Value::Short(vec![1]) },
        Field { tag: Tag::ColorSpace, ifd_num: In::PRIMARY, value: Value::Short(vec![1]) },
    ];
    if let Some((date, time)) = exif_date(meta.capture_time.as_deref()) {
        let value = Value::Ascii(vec![format!("{date} {time}").into_bytes()]);
        fields.push(Field { tag: Tag::DateTimeOriginal, ifd_num: In::PRIMARY, value });
    }
    fields.extend(meta.gps.into_iter().flat_map(gps_fields));
    exif_bytes(&fields)
}

pub(crate) fn exif_bytes(fields: &[Field]) -> Result<Vec<u8>, String> {
    let mut writer = ExifWriter::new();
    for f in fields {
        writer.push_field(f);
    }
    let mut buf = std::io::Cursor::new(Vec::new());
    writer.write(&mut buf, false).map_err(|e| e.to_string())?;
    Ok(buf.into_inner())
}

/// `s` as XML text, without the characters XML 1.0 cannot hold.
pub(crate) fn xml_escape(s: &str) -> String {
    s.chars()
        .filter(|c| (!c.is_control() || matches!(c, '\n' | '\t')) && !matches!(c, '\u{fffe}' | '\u{ffff}'))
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

/// An XMP packet of this `rdf:Description` content, with the prefixes used here declared.
pub(crate) fn xmp_wrap(content: &str) -> String {
    format!(
        "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\
         <x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\
         <rdf:Description rdf:about=\"\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:photoshop=\"http://ns.adobe.com/photoshop/1.0/\" \
         xmlns:Iptc4xmpExt=\"http://iptc.org/std/Iptc4xmpExt/2008-02-29/\">{content}</rdf:Description>\
         </rdf:RDF></x:xmpmeta><?xpacket end=\"w\"?>"
    )
}

/// `<name>value</name>`, or nothing for an empty value.
fn element(name: &str, value: &str) -> String {
    match value.trim() {
        "" => String::new(),
        v => format!("<{name}>{}</{name}>", xml_escape(v)),
    }
}

/// A language alternative (`dc:title`), or nothing for an empty value.
pub(crate) fn alternative(name: &str, value: &str) -> String {
    match value.trim() {
        "" => String::new(),
        v => format!("<{name}><rdf:Alt><rdf:li xml:lang=\"x-default\">{}</rdf:li></rdf:Alt></{name}>", xml_escape(v)),
    }
}

/// The fields of the server's `docs/chairphoto.md`, S5.
fn xmp_packet(meta: &Meta) -> String {
    let mut content = alternative("dc:title", &meta.title);
    if let Some((date, time)) = exif_date(meta.capture_time.as_deref()) {
        content += &element("photoshop:DateCreated", &format!("{}T{time}", date.replace(':', "-")));
    }
    let Place { city, country } = &meta.place;
    content += &element("photoshop:City", city);
    content += &element("photoshop:Country", country);
    let shown = element("Iptc4xmpExt:City", city) + &element("Iptc4xmpExt:CountryName", country);
    if !shown.is_empty() {
        content += &format!(
            "<Iptc4xmpExt:LocationShown><rdf:Bag><rdf:li rdf:parseType=\"Resource\">{shown}</rdf:li></rdf:Bag></Iptc4xmpExt:LocationShown>"
        );
    }
    let people: String = meta.people.iter().map(|p| element("rdf:li", p)).collect();
    if !people.is_empty() {
        content += &format!("<Iptc4xmpExt:PersonInImage><rdf:Bag>{people}</rdf:Bag></Iptc4xmpExt:PersonInImage>");
    }
    xmp_wrap(&content)
}

#[cfg(test)]
mod tests {
    use super::super::crop::default_crop;
    use super::*;

    fn picture(w: u32, h: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(image::RgbImage::from_fn(w, h, |x, y| image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])))
    }

    fn cropped(shape: &str, aspect: f64) -> Option<(Shape, CropRect)> {
        let shape: Shape = shape.parse().unwrap();
        Some((shape, default_crop(aspect, shape.aspect(), None)))
    }

    /// The XMP packet, checked to be well-formed.
    fn xmp(bytes: &[u8]) -> String {
        let text = String::from_utf8_lossy(bytes);
        let (start, end) = (text.find("<x:xmpmeta").unwrap(), text.find("</x:xmpmeta>").unwrap());
        let packet = &text[start..end + "</x:xmpmeta>".len()];
        roxmltree::Document::parse(packet).expect("well-formed, every prefix declared");
        packet.to_string()
    }

    fn exif_tags(bytes: &[u8]) -> Vec<(Tag, String)> {
        let exif = exif::Reader::new().read_from_container(&mut std::io::Cursor::new(bytes)).unwrap();
        let mut tags: Vec<_> = exif.fields().map(|f| (f.tag, f.display_value().to_string())).collect();
        tags.sort_by_key(|(t, _)| t.number());
        tags
    }

    #[test]
    fn each_shape_comes_out_exact_and_never_larger_than_it_is() {
        let p = picture(3000, 2000);
        for (shape, long_edge, want) in [
            ("9x16", 3840, (1125, 2000)),
            ("9x16", 1920, (1080, 1920)),
            ("16x10", 3840, (3000, 1875)),
            ("16x10", 1920, (1920, 1200)),
            ("3x4", 1600, (1200, 1600)),
        ] {
            let out = encode(&p, cropped(shape, 1.5), long_edge, &Meta::default()).unwrap();
            let seen = image::load_from_memory(&out.bytes).unwrap();
            assert_eq!((out.width, out.height), want, "{shape} at {long_edge}");
            assert_eq!(seen.dimensions(), want);
        }
    }

    /// The JPEG's segments before its picture: marker and payload.
    fn segments(bytes: &[u8]) -> Vec<(u8, &[u8])> {
        let (mut out, mut i) = (Vec::new(), 2);
        while i + 4 <= bytes.len() && bytes[i] == 0xFF && bytes[i + 1] != 0xDA {
            let end = i + 2 + usize::from(u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]));
            out.push((bytes[i + 1], &bytes[i + 4..end]));
            i = end;
        }
        out
    }

    #[test]
    fn a_file_is_tagged_srgb_and_its_chroma_is_4_2_0() {
        let out = encode(&picture(1600, 1000), None, 0, &Meta::default()).unwrap();
        let segments = segments(&out.bytes);
        // After its name come the profile's part number and how many parts there are.
        let icc = segments.iter().find(|(m, p)| *m == 0xE2 && p.starts_with(b"ICC_PROFILE\0")).expect("a profile").1;
        let (seen, srgb) = (moxcms::ColorProfile::new_from_slice(&icc[14..]).unwrap(), moxcms::ColorProfile::new_srgb());
        for (a, b) in [(seen.red_colorant, srgb.red_colorant), (seen.green_colorant, srgb.green_colorant), (seen.blue_colorant, srgb.blue_colorant)] {
            assert!((a.x - b.x).abs() < 1e-3 && (a.y - b.y).abs() < 1e-3 && (a.z - b.z).abs() < 1e-3, "{a:?} {b:?}");
        }
        // The frame header: precision, height, width, how many components, then each one's
        // id, sampling factors and table.
        let header = segments.iter().find(|(m, _)| matches!(m, 0xC0 | 0xC2)).expect("a frame header").1;
        assert_eq!([header[7], header[10], header[13]], [0x22, 0x11, 0x11]);
    }

    #[test]
    fn the_crop_is_the_part_that_was_chosen() {
        // The left half is black, the right half white.
        let p = DynamicImage::ImageRgb8(image::RgbImage::from_fn(1600, 900, |x, _| image::Rgb([if x < 800 { 0 } else { 255 }; 3])));
        let shape: Shape = "9x16".parse().unwrap();
        for (at, want) in [(0.1, 0u8), (0.9, 255)] {
            let rect = default_crop(16.0 / 9.0, shape.aspect(), Some((at, 0.5)));
            let out = encode(&p, Some((shape, rect)), 0, &Meta::default()).unwrap();
            let seen = image::load_from_memory(&out.bytes).unwrap().to_luma8();
            assert!(seen.pixels().all(|p| p.0[0].abs_diff(want) < 4), "at {at}");
        }
    }

    #[test]
    fn a_whole_photo_keeps_its_shape_and_a_square_one_is_refused() {
        let out = encode(&picture(3000, 2000), None, 1920, &Meta::default()).unwrap();
        assert_eq!((out.width, out.height), (1920, 1280));
        assert_eq!(encode(&picture(800, 800), None, 1920, &Meta::default()).unwrap_err(), SQUARE);
        let squared = encode(&picture(3000, 2999), None, 1000, &Meta::default());
        assert_eq!(squared.err().as_deref(), Some(SQUARE), "square once it is scaled");
        assert!(encode(&picture(800, 800), cropped("9x16", 1.0), 1920, &Meta::default()).is_ok());
        let speck = CropRect { x: 0.5, y: 0.5, w: 0.05, h: 0.05 };
        let small = encode(&picture(640, 480), Some(("49x50".parse().unwrap(), speck)), 0, &Meta::default());
        assert_eq!(small.err().as_deref(), Some(TOO_SMALL));
    }

    #[test]
    fn the_file_says_the_title_and_date_and_nothing_that_was_not_asked_for() {
        let mut meta = Meta { title: "Jul & <venner>".into(), capture_time: Some("2024-12-24T18:30:00".into()), ..Meta::default() };
        let out = encode(&picture(900, 600), cropped("16x10", 1.5), 0, &meta).unwrap();
        let date = "2024-12-24 18:30:00".to_string();
        assert_eq!(
            exif_tags(&out.bytes).into_iter().filter(|(t, _)| *t != Tag::ExifVersion).collect::<Vec<_>>(),
            [(Tag::Orientation, "row 0 at top and column 0 at left".to_string()), (Tag::DateTimeOriginal, date), (Tag::ColorSpace, "sRGB".into())]
        );
        let packet = xmp(&out.bytes);
        assert!(packet.contains("Jul &amp; &lt;venner&gt;</rdf:li>"), "{packet}");
        assert!(packet.contains("<photoshop:DateCreated>2024-12-24T18:30:00</photoshop:DateCreated>"), "{packet}");
        for absent in ["City>", "Country", "LocationShown", "PersonInImage", "GPS", "subject"] {
            assert!(!packet.contains(absent), "{absent}: {packet}");
        }

        meta.place = Place { city: "Ålesund".into(), country: "Norge".into() };
        meta.people = vec!["Kari & Ola".into(), " ".into(), "Per".into()];
        let packet = xmp(&encode(&picture(900, 600), None, 0, &meta).unwrap().bytes);
        for there in [
            "<photoshop:City>Ålesund</photoshop:City><photoshop:Country>Norge</photoshop:Country>",
            "<Iptc4xmpExt:City>Ålesund</Iptc4xmpExt:City><Iptc4xmpExt:CountryName>Norge</Iptc4xmpExt:CountryName>",
            "<Iptc4xmpExt:PersonInImage><rdf:Bag><rdf:li>Kari &amp; Ola</rdf:li><rdf:li>Per</rdf:li></rdf:Bag>",
        ] {
            assert!(packet.contains(there), "{there}: {packet}");
        }
    }

    /// The position as another reader gets it from the file.
    fn position(gps: (f64, f64)) -> Option<(f64, f64)> {
        let meta = Meta { gps: Some(gps), ..Meta::default() };
        let bytes = encode(&picture(90, 60), None, 0, &meta).unwrap().bytes;
        let exif = exif::Reader::new().read_from_container(&mut std::io::Cursor::new(bytes)).unwrap();
        let field = |tag| exif.get_field(tag, In::PRIMARY);
        let angle = |tag, side, minus: &str| {
            let Value::Rational(dms) = &field(tag)?.value else { panic!("not rational") };
            assert!(dms[1].to_f64() < 60.0 && dms[2].to_f64() < 60.0, "{dms:?}");
            let degrees = dms[0].to_f64() + dms[1].to_f64() / 60.0 + dms[2].to_f64() / 3600.0;
            Some(if field(side)?.display_value().to_string() == minus { -degrees } else { degrees })
        };
        Some((angle(Tag::GPSLatitude, Tag::GPSLatitudeRef, "S")?, angle(Tag::GPSLongitude, Tag::GPSLongitudeRef, "W")?))
    }

    #[test]
    fn a_position_comes_out_where_it_was() {
        // The third rounds up into a new degree; the last two are the ends of the globe.
        for (lat, lng) in [(62.472228, 6.149482), (-33.856784, -70.5), (59.999999999, 10.999999999), (0.0, 0.0), (90.0, -180.0)] {
            let (a, b) = position((lat, lng)).unwrap();
            assert!((a - lat).abs() < 1e-7 && (b - lng).abs() < 1e-7, "{lat},{lng} became {a},{b}");
        }
        for nowhere in [(91.0, 0.0), (0.0, 181.0), (f64::NAN, 0.0), (0.0, f64::INFINITY)] {
            assert_eq!(position(nowhere), None, "{nowhere:?}");
        }
    }

    #[test]
    fn metadata_that_cannot_be_written_does_not_stop_the_photo() {
        let meta = Meta { title: "a\u{0}b\u{ffff}".into(), capture_time: Some("no date".into()), ..Meta::default() };
        let packet = xmp(&encode(&picture(90, 60), None, 0, &meta).unwrap().bytes);
        assert!(packet.contains(">ab</rdf:li>") && !packet.contains("DateCreated"), "{packet}");
        let unset = Meta { capture_time: Some("0000-00-00 00:00:00".into()), ..Meta::default() };
        assert!(!xmp(&encode(&picture(90, 60), None, 0, &unset).unwrap().bytes).contains("DateCreated"));
        let crowd = Meta { people: vec!["x".repeat(100); 1000], ..Meta::default() };
        let out = encode(&picture(90, 60), None, 0, &crowd).unwrap();
        assert!(image::load_from_memory(&out.bytes).is_ok());
        assert!(!String::from_utf8_lossy(&out.bytes).contains("xmpmeta"), "left out whole");
    }
}

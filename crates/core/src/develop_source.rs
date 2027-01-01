//! What the Develop surface's source is for a photo (docs/plans/raw-foundation): the
//! camera preview, a RAW the vendored decoder identifies, or one of the honest exceptions.
//! Ungated — a build without the `raw` feature still answers, with `NoDecoder`.

/// Settings key: the engine a **new** RAW edit is made with, `"2"` or `"3"` (Preferences ›
/// Darkroom). Only that: a saved version is always drawn by the engine on its record. Not the
/// old `develop.rawEngine`, which chose something else and may still be stored.
pub const NEW_EDIT_ENGINE_KEY: &str = "develop.newEditEngine";
/// The engine new RAW edits use when the user has not chosen.
pub const DEFAULT_NEW_EDIT_ENGINE: u32 = 3;

/// The engine [`NEW_EDIT_ENGINE_KEY`]'s stored value means.
pub fn new_edit_engine(stored: Option<&str>) -> u32 {
    match stored.map(str::trim) {
        Some("2") => 2,
        Some("3") => 3,
        _ => DEFAULT_NEW_EDIT_ENGINE,
    }
}

/// The revision of engine 3 that new edits are made with; none in a build without the engine.
pub fn newest_revision() -> Option<u32> {
    #[cfg(all(feature = "raw", feature = "edit"))]
    return Some(crate::develop::engine3::NEW_REVISION);
    #[cfg(not(all(feature = "raw", feature = "edit")))]
    None
}

/// How engine 3 developed a picture: the `raw` block of an engine-3 record. Everything that
/// decides the working image's pixels is here, so a saved version can always be told apart
/// from what the engine would make today; a block this build does not fully know is refused,
/// never drawn approximately.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawSettings {
    /// The engine's revision (`chairphoto_rawdev::REVISION`).
    pub rev: u32,
    /// Noise reduction: 1 = the calibrated amount, 0 = off.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub denoise: f32,
    /// The frames a merged burst was made of, the photo's own first. Empty for one frame.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub burst: Vec<BurstFrame>,
    /// Capture sharpening. None is off, as on every version saved before there was any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharpen: Option<Sharpen>,
}

/// The capture sharpening of a version (`chairphoto_rawdev::sharpen`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sharpen {
    /// Percent of the automatic amount, 1 to [`Sharpen::AUTOMATIC`]`.amount`. A whole number, so
    /// two records of one amount are equal however often they were written and read.
    pub amount: u8,
    /// How the amount is turned into a picture: [`Sharpen::METHOD`]. A change to the measuring
    /// or the sharpening that alters any pixel needs another number.
    pub method: u32,
}

impl Sharpen {
    /// The method this build has.
    pub const METHOD: u32 = 1;
    /// What new edits get.
    pub const AUTOMATIC: Sharpen = Sharpen { amount: 100, method: Self::METHOD };

    /// `percent` of the automatic amount with this build's method; none for 0.
    pub fn of(percent: u8) -> Option<Sharpen> {
        (percent > 0).then_some(Sharpen { amount: percent.min(Self::AUTOMATIC.amount), method: Self::METHOD })
    }
}

/// One frame of a merged burst: the photo, found through the catalog, and the file it was then.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BurstFrame {
    /// The photo's identity.
    pub uuid: String,
    /// SHA-256 of the original.
    pub sha256: String,
    /// Its file name at the time, for messages.
    pub name: String,
}

/// Where one of a saved burst's frames may be now.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameAt {
    pub frame: BurstFrame,
    /// Its copies, the best first; empty when the catalog does not know the photo.
    pub places: Vec<crate::catalog::PathCandidate>,
}

/// The frames `edit_json` was merged from, with the places `c` knows for each. Empty for any
/// other record.
pub fn burst_frames(c: &crate::catalog::Catalog, edit_json: &str) -> Vec<FrameAt> {
    let raw = serde_json::from_str::<serde_json::Value>(edit_json).ok().and_then(|v| v.get("raw").cloned());
    let burst = raw.and_then(|v| RawSettings::from_record(Some(&v)).ok()).map(|s| s.burst).unwrap_or_default();
    let places = |f: &BurstFrame| c.get_photo_by_uuid(&f.uuid).and_then(|p| c.photo_path_candidates(p.id)).unwrap_or_default();
    burst.into_iter().map(|frame| FrameAt { places: places(&frame), frame }).collect()
}

fn one() -> f32 {
    1.0
}

fn is_one(v: &f32) -> bool {
    *v == 1.0
}

impl RawSettings {
    /// The settings an engine-3 record holds; without a `raw` block, the first revision's.
    pub fn from_record(raw: Option<&serde_json::Value>) -> Result<RawSettings, String> {
        match raw {
            None | Some(serde_json::Value::Null) => Ok(RawSettings { rev: 1, denoise: 1.0, burst: Vec::new(), sharpen: None }),
            Some(v) => serde_json::from_value::<RawSettings>(v.clone())
                // An amount of 0 is off, by whichever method.
                .map(|s| RawSettings { sharpen: s.sharpen.filter(|s| s.amount > 0), ..s })
                .map_err(|e| format!("this version was made with RAW settings this build does not know ({e})")),
        }
    }

    /// The settings of the picture before it is sharpened — what the decode cache keeps, so
    /// another amount is not another develop.
    pub fn unsharpened(&self) -> RawSettings {
        RawSettings { sharpen: None, ..self.clone() }
    }
}

/// Whether a photo showing the record `a` and one showing `b` (`None`: the Original) open on the
/// same picture of the RAW, when new edits are made with `new_engine`. How much it is sharpened
/// does not count: the decode cache has the picture for every amount, so the develop of one is
/// worth waiting for.
pub fn opens_alike(a: Option<&str>, b: Option<&str>, new_engine: u32) -> bool {
    #[cfg(all(feature = "raw", feature = "edit"))]
    {
        let developed = |record| crate::develop::Want::for_open(record, new_engine).engine3().map(|s| s.unsharpened());
        developed(a) == developed(b)
    }
    #[cfg(not(all(feature = "raw", feature = "edit")))]
    {
        let _ = (a, b, new_engine);
        true
    }
}

/// What the Develop badge shows for a photo. Serialized with a `source` tag so the frontend
/// switches on one field. Which variants a build constructs depends on the `raw` feature
/// (`NoDecoder` only without it, `Raw`/`Unsupported`/`Failed` only with it) — the enum is the
/// contract, so the per-configuration dead-variant lint is silenced rather than split.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[serde(tag = "source", rename_all = "lowercase")]
pub enum DevelopSource {
    /// The camera's embedded preview: while a RAW is being prepared (`preparing`), or when
    /// the RAW engine is switched off.
    Preview { preparing: bool },
    /// A RAW the vendored decoder identifies. `bits` is the working depth this engine will
    /// use (the decode is 16-bit linear); `megapixels` from the decoder's own dimensions.
    /// `token` is set once the working image is resident — it goes into every render URL.
    /// `camera_ev` rides with the token: the offset that matched the camera's JPEG of this
    /// frame, which the Darkroom stamps on new engine-2 records.
    Raw {
        camera: String,
        megapixels: f32,
        bits: u8,
        decoder: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        token: Option<String>,
        #[serde(rename = "cameraEv", skip_serializing_if = "Option::is_none")]
        camera_ev: Option<f32>,
        /// Engine 3: the look new edits of this photo are stamped with (`develop::look`),
        /// instead of `camera_ev`. Opaque here.
        #[serde(rename = "cameraLook", skip_serializing_if = "Option::is_none")]
        camera_look: Option<String>,
        /// The as-shot light as Kelvin and tint (`linear::as_shot_kelvin`), when the
        /// camera gives what Kelvin white balance needs — the Kelvin slider's home.
        #[serde(rename = "asShotWb", skip_serializing_if = "Option::is_none")]
        as_shot_wb: Option<[f32; 2]>,
        /// The engine that made the resident working image, which new edits are stamped with:
        /// 2, or 3 with its settings. Before that, 2.
        engine: u32,
        #[serde(rename = "rawSettings", skip_serializing_if = "Option::is_none")]
        raw_settings: Option<RawSettings>,
        /// Engine 3 does not sharpen this photo, whatever the settings say: its colour filter is
        /// not a Bayer one (Fujifilm's X-Trans), or no blur could be measured.
        #[serde(rename = "noSharpening", skip_serializing_if = "std::ops::Not::not")]
        no_sharpening: bool,
        /// `token` names a draft (`develop::draft`), a stand-in at screen size while the image
        /// is developed: the engine, its settings, the look and the white balance are those
        /// the image will have, so an edit can start; the picture is still being prepared.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        draft: bool,
        /// Why this RAW is on engine 2 although new edits are set to use engine 3.
        #[serde(rename = "engineNote", skip_serializing_if = "Option::is_none")]
        engine_note: Option<String>,
        /// Which lens corrections the camera wrote into this file, once the working image
        /// is resident (docs/plans/lens-corrections) — what the Darkroom's Lens switch offers.
        #[serde(skip_serializing_if = "Option::is_none")]
        lens: Option<LensInfo>,
    },
    /// A RAW the decoder does not support (yet): the Darkroom keeps working on the camera
    /// preview and says so.
    Unsupported { camera: Option<String>, reason: String },
    /// A RAW the decoder knows, whose picture could not be made: a version saved by another
    /// revision of the engine, a burst frame that is gone, a damaged file, no memory for it.
    Failed { reason: String },
    /// Not a RAW: the file's own pixels are its full quality.
    Jpeg,
    /// The `raw` feature is compiled out of this build.
    NoDecoder,
}

/// The camera's lens tables for one photo, as the Darkroom shows them.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct LensInfo {
    /// Where the tables came from, e.g. "Sony built-in".
    pub source: String,
    pub vignetting: bool,
    pub distortion: bool,
    pub chromatic: bool,
}

/// What the decoder makes of `path` (no pixels are read).
#[cfg(feature = "raw")]
pub fn probe_source(path: &std::path::Path) -> DevelopSource {
    use crate::raw::{probe, RawSupport};
    match probe(path) {
        RawSupport::Supported(id) => DevelopSource::Raw {
            camera: format!("{} {}", id.make, id.model).trim().to_string(),
            megapixels: (id.width as f32 * id.height as f32) / 1_000_000.0,
            bits: 16,
            decoder: crate::raw::decoder_version().to_string(),
            token: None,
            camera_ev: None,
            camera_look: None,
            as_shot_wb: None,
            engine: 2,
            raw_settings: None,
            no_sharpening: false,
            draft: false,
            engine_note: None,
            lens: None,
        },
        RawSupport::Unsupported { camera, reason } => DevelopSource::Unsupported { camera, reason },
    }
}

#[cfg(not(feature = "raw"))]
pub fn probe_source(_path: &std::path::Path) -> DevelopSource {
    DevelopSource::NoDecoder
}

// Moved from the Tauri shell's `commands/develop.rs` when it was removed (#165).
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_non_raw_path_is_jpeg_and_the_source_tag_serializes() {
        let json = serde_json::to_string(&DevelopSource::Jpeg).unwrap();
        assert_eq!(json, r#"{"source":"jpeg"}"#);
        let json = serde_json::to_string(&DevelopSource::Unsupported {
            camera: Some("ILCE-7RM6".into()),
            reason: "Unsupported file format or not RAW file".into(),
        })
        .unwrap();
        assert!(json.starts_with(r#"{"source":"unsupported","camera":"ILCE-7RM6""#), "{json}");
    }

    #[test]
    fn the_new_edit_engine_is_2_or_3_and_the_default_otherwise() {
        assert_eq!((new_edit_engine(Some("2")), new_edit_engine(Some(" 3 "))), (2, 3));
        for other in [None, Some(""), Some("1"), Some("4"), Some("on")] {
            assert_eq!(new_edit_engine(other), DEFAULT_NEW_EDIT_ENGINE);
        }
    }

    /// The sharpening is no reason to start a develop over: the cache has the picture for both.
    #[cfg(all(feature = "raw", feature = "edit"))]
    #[test]
    fn records_that_differ_in_sharpening_open_alike() {
        let rev = chairphoto_rawdev::REVISION;
        let record = |more: &str| format!(r#"{{"engine":3,"raw":{{"rev":{rev}{more}}}}}"#);
        let (off, at_40) = (record(""), record(r#","sharpen":{"amount":40,"method":1}"#));
        let alike = |a: Option<&str>, b: &str| opens_alike(a, Some(b), 3);
        assert!(alike(None, &off) && alike(None, &at_40) && alike(Some(&off), &at_40));
        assert!(!alike(None, &record(r#","denoise":0.5"#)) && !alike(Some(&at_40), r#"{"engine":2}"#));
        assert!(!opens_alike(None, Some(&at_40), 2));
    }

    #[test]
    fn raw_settings_round_trip_and_refuse_what_this_build_does_not_know() {
        let read = |j: &str| RawSettings::from_record(Some(&serde_json::from_str(j).unwrap()));
        let plain = RawSettings { rev: 1, denoise: 1.0, burst: Vec::new(), sharpen: None };
        assert_eq!(serde_json::to_string(&plain).unwrap(), r#"{"rev":1}"#);
        assert_eq!(read(r#"{"rev":1}"#).unwrap(), plain);
        assert_eq!(RawSettings::from_record(None).unwrap(), plain);
        assert_eq!(read(r#"{"rev":2,"denoise":0.5}"#).unwrap(), RawSettings { denoise: 0.5, rev: 2, burst: Vec::new(), sharpen: None });
        assert!(read(r#"{"rev":1,"neural":"x"}"#).unwrap_err().contains("does not know"));
        assert!(read(r#"{"denoise":1}"#).is_err(), "a block without a revision says nothing");
    }

    #[test]
    fn a_record_without_sharpening_reads_as_off_and_an_amount_round_trips() {
        let read = |j: &str| RawSettings::from_record(Some(&serde_json::from_str(j).unwrap()));
        assert_eq!(read(r#"{"rev":1}"#).unwrap().sharpen, None, "absent is off, not automatic");
        assert_eq!(RawSettings::from_record(None).unwrap().sharpen, None);
        for amount in 1..=100 {
            let s = RawSettings { sharpen: Sharpen::of(amount), ..read(r#"{"rev":1}"#).unwrap() };
            let json = serde_json::to_string(&s).unwrap();
            assert_eq!(json, format!(r#"{{"rev":1,"sharpen":{{"amount":{amount},"method":1}}}}"#));
            assert_eq!(read(&json).unwrap(), s);
            assert_eq!(serde_json::to_string(&s.unsharpened()).unwrap(), r#"{"rev":1}"#, "the old cache key");
        }
        assert_eq!(Sharpen::of(0), None);
        assert_eq!(read(r#"{"rev":1,"sharpen":{"amount":0,"method":9}}"#).unwrap().sharpen, None);
        for unknown in [r#"{"amount":50}"#, r#"{"amount":50,"method":1,"radius":2}"#, r#"{"amount":-5,"method":1}"#, r#"{"amount":0.5,"method":1}"#] {
            let e = read(&format!(r#"{{"rev":1,"sharpen":{unknown}}}"#)).unwrap_err();
            assert!(e.contains("does not know"), "{unknown}: {e}");
        }
    }

    /// Runs only with a real RAW at `CHAIRPHOTO_RAW_FIXTURE`: prints the exact payload the
    /// Darkroom badge receives, and pins its shape.
    #[cfg(feature = "raw")]
    #[test]
    fn a_real_fixture_probes_as_raw_with_its_picture_size() {
        let Ok(fixture) = std::env::var("CHAIRPHOTO_RAW_FIXTURE") else {
            println!("SKIPPED: a_real_fixture_probes_as_raw_with_its_picture_size — set CHAIRPHOTO_RAW_FIXTURE");
            return;
        };
        let src = probe_source(std::path::Path::new(&fixture));
        println!("develop source: {}", serde_json::to_string(&src).unwrap());
        assert!(matches!(src, DevelopSource::Raw { bits: 16, .. }), "{src:?}");
    }

    #[cfg(not(feature = "raw"))]
    #[test]
    fn without_the_raw_feature_a_raw_probes_as_nodecoder() {
        assert_eq!(probe_source(std::path::Path::new("x.ARW")), DevelopSource::NoDecoder);
    }
}

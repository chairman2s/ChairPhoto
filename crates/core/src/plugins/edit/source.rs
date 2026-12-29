//! What a render reads from (docs/plans/raw-foundation): the camera's preview JPEG, an
//! already-decoded 8-bit image (export, tests), or the RAW **working image** — the
//! full-resolution linear decode the Develop session holds. The engine dispatches on the
//! record's engine id and refuses a mismatch instead of substituting: an engine-2 record
//! never renders from a JPEG, an engine-1 record never from the working image, and an
//! engine-3 record only from a working image engine 3 made with that record's settings.
//!
//! A **draft** (`develop::draft`) is none of these: a screen-size stand-in the Darkroom's stage
//! shows while the working image is made. It has a token kind, a `MadeBy` and a `RenderSource`
//! of its own, so that only a render that asks for a stand-in by name can draw from one.

use crate::develop_source::RawSettings;
use crate::framing::{Frames, Framing, Rect};
use image::{DynamicImage, Rgb32FImage};
use std::borrow::Cow;
use std::sync::Arc;

/// Names the pixels a URL renders from. `Preview` is the camera JPEG (the path that always
/// existed); `Working` is the RAW working image, valid only while its generation is the
/// develop claim's current one — a stale token renders nothing rather than something else.
/// `Draft` is the stand-in for a working image that is still being made, under the same claim:
/// it never names a working image, and a working image's token never names a draft.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum SourceToken {
    Preview,
    Working { photo_id: i64, generation: u64 },
    Draft { photo_id: i64, generation: u64 },
}

impl SourceToken {
    /// The URL form: `p`, `w:<photo>:<generation>`, or `d:<photo>:<generation>` for a draft.
    pub fn parse(s: &str) -> Option<Self> {
        if s.is_empty() || s == "p" {
            return Some(SourceToken::Preview);
        }
        let mut parts = s.split(':');
        let kind = parts.next()?;
        if kind != "w" && kind != "d" {
            return None;
        }
        let photo_id = parts.next()?.parse().ok()?;
        let generation = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(match kind {
            "w" => SourceToken::Working { photo_id, generation },
            _ => SourceToken::Draft { photo_id, generation },
        })
    }

    pub fn to_query(&self) -> String {
        match self {
            SourceToken::Preview => "p".to_string(),
            SourceToken::Working { photo_id, generation } => format!("w:{photo_id}:{generation}"),
            SourceToken::Draft { photo_id, generation } => format!("d:{photo_id}:{generation}"),
        }
    }

    /// The photo and the develop claim a resident image's token belongs to; none for the preview.
    pub fn resident(&self) -> Option<(i64, u64)> {
        match *self {
            SourceToken::Preview => None,
            SourceToken::Working { photo_id, generation } | SourceToken::Draft { photo_id, generation } => Some((photo_id, generation)),
        }
    }

    /// This token under another claim.
    #[cfg(feature = "raw")]
    pub(crate) fn rekeyed(&self, generation: u64) -> SourceToken {
        match *self {
            SourceToken::Preview => SourceToken::Preview,
            SourceToken::Working { photo_id, .. } => SourceToken::Working { photo_id, generation },
            SourceToken::Draft { photo_id, .. } => SourceToken::Draft { photo_id, generation },
        }
    }

    pub fn is_draft(&self) -> bool {
        matches!(self, SourceToken::Draft { .. })
    }
}

/// Which engine made a working image, and what only that engine's images carry.
#[derive(Clone, Debug)]
pub enum MadeBy {
    /// Engine 2: LibRaw's own development, clipped to 0..=1.
    Engine2 {
        /// Why engine 3 did not make it, when it was asked first.
        instead: Option<String>,
    },
    /// Engine 3 (`chairphoto-rawdev`): **not clipped** — a colour outside sRGB has negative
    /// channels and a rebuilt highlight is above 1, so a value of 1 does not say the sensor
    /// clipped; `clipped` does.
    Engine3 {
        settings: RawSettings,
        clipped: Arc<ClipMap>,
        /// This photo is one the engine does not sharpen, whatever the settings say.
        no_sharpening: bool,
        /// A graphics card drew it. Nobody can tell it from the processor's picture, but its
        /// last bits differ, so no file is written from it (`develop::For::File`).
        on_card: bool,
    },
    /// Engine 3's draft (`develop::draft`): the sensor data binned to screen size, shown while
    /// the image itself is made. **No record's image**: nothing but the Darkroom's stage draws
    /// from it ([`RenderSource::Draft`]), and no [`Want`](crate::develop::Want) is met by it.
    Draft {
        /// What the image it stands in for is developed with. Its noise reduction is the
        /// draft's too; nothing in a draft is sharpened.
        settings: RawSettings,
    },
}

/// Where the sensor clipped, a bit per pixel of the `area` of the working image it belongs to.
#[derive(Debug, PartialEq)]
pub struct ClipMap {
    /// Row-major, most significant bit first, rows not padded.
    pub bits: Vec<u8>,
}

impl ClipMap {
    /// White where the sensor clipped, black elsewhere.
    pub fn as_picture(&self, width: u32, height: u32) -> Rgb32FImage {
        use rayon::prelude::*;
        let mut out = Rgb32FImage::new(width, height);
        out.as_mut().par_chunks_mut(3).enumerate().for_each(|(i, px)| {
            if self.bits.get(i / 8).is_some_and(|b| b >> (7 - i % 8) & 1 == 1) {
                px.fill(1.0);
            }
        });
        out
    }
}

/// The RAW working image: scene-linear RGB (0.0 = black, 1.0 = sensor white; engine 2's is
/// clipped there — docs/plans/raw-foundation decision 3 — engine 3's is not), Rec.709/sRGB primaries, as-shot
/// white balance applied, display orientation. The as-shot multipliers and the camera
/// matrix ride along for the Kelvin slice.
///
/// Engine 2's `area` can be a little larger than the picture: it holds both frames a record
/// can be on (`crate::framing`). Engine 3's is the camera's rectangle, its only frame. Read the
/// picture through [`picture`](Self::picture).
pub struct WorkingImage {
    pub area: Rgb32FImage,
    /// Where each frame lies in `area`.
    pub frames: Frames,
    pub made_by: MadeBy,
    pub cam_mul: [f32; 4],
    /// The daylight multipliers `rgb_cam` is normalized to (`raw::LinearDecode::pre_mul`).
    pub pre_mul: [f32; 4],
    pub rgb_cam: [[f32; 3]; 3],
    /// The camera's white-balance table (`raw::LinearDecode::wbct`).
    pub wbct: Vec<[f32; 4]>,
    pub decoder: &'static str,
    /// The exposure offset that matched the camera's own JPEG of this frame
    /// (`linear::camera_match_ev`), measured when the image was prepared. New engine-2
    /// records carry it as `cameraEv`; the image never applies it by itself.
    pub camera_ev: Option<f32>,
    /// Engine 3's counterpart (`develop::look::of_photo`): what new records carry as
    /// `cameraLook`, measured when the image was prepared.
    pub camera_look: Option<String>,
    /// The camera's lens-correction tables (`raw::LinearDecode::lens`). Radial about the
    /// centre of the record's frame, so orientation does not move them.
    #[cfg(feature = "raw")]
    pub lens: Option<crate::lens::LensCorrection>,
}

fn cut(area: &Rgb32FImage, r: Rect) -> Rgb32FImage {
    Rgb32FImage::from_raw(r.w, r.h, r.copy_rgb(area.as_raw(), area.width())).expect("the frame lies in the area")
}

impl WorkingImage {
    /// A field-for-field copy, for tests that vary one field of a shared image.
    #[cfg(test)]
    pub fn clone_for_test(&self) -> WorkingImage {
        WorkingImage {
            area: self.area.clone(),
            frames: self.frames,
            made_by: self.made_by.clone(),
            cam_mul: self.cam_mul,
            pre_mul: self.pre_mul,
            rgb_cam: self.rgb_cam,
            wbct: self.wbct.clone(),
            decoder: self.decoder,
            camera_ev: self.camera_ev,
            camera_look: self.camera_look.clone(),
            #[cfg(feature = "raw")]
            lens: self.lens.clone(),
        }
    }

    /// The picture on `framing`'s frame: what a record's geometry is measured against.
    pub fn picture(&self, framing: Framing) -> Cow<'_, Rgb32FImage> {
        let r = self.frames.of(framing);
        if r == Rect::whole(self.area.width(), self.area.height()) {
            return Cow::Borrowed(&self.area);
        }
        Cow::Owned(cut(&self.area, r))
    }

    /// Where the sensor clipped, on `framing`'s frame, as a picture that is white (1.0) there:
    /// engine 2's own, which is clipped where the sensor is, or engine 3's map.
    pub fn clip_picture(&self, framing: Framing) -> Cow<'_, Rgb32FImage> {
        let clipped = match &self.made_by {
            MadeBy::Engine3 { clipped, .. } => clipped,
            // A draft's is not kept: its overlay is refused before this (`check_made_for`).
            MadeBy::Engine2 { .. } | MadeBy::Draft { .. } => return self.picture(framing),
        };
        let (w, h) = self.area.dimensions();
        let (map, r) = (clipped.as_picture(w, h), self.frames.of(framing));
        Cow::Owned(if r == Rect::whole(w, h) { map } else { cut(&map, r) })
    }

    /// [`picture`](Self::picture)'s size.
    pub fn size(&self, framing: Framing) -> (u32, u32) {
        let r = self.frames.of(framing);
        (r.w, r.h)
    }

    pub fn bytes(&self) -> usize {
        let clipped = match &self.made_by {
            MadeBy::Engine3 { clipped, .. } => clipped.bits.len(),
            MadeBy::Engine2 { .. } | MadeBy::Draft { .. } => 0,
        };
        self.area.as_raw().len() * std::mem::size_of::<f32>() + clipped
    }

    /// The least record this image renders: its engine and settings, nothing else.
    pub fn as_shot_record(&self) -> String {
        match &self.made_by {
            MadeBy::Engine2 { .. } => r#"{"engine":2}"#.into(),
            MadeBy::Engine3 { settings, .. } | MadeBy::Draft { settings } => serde_json::json!({ "engine": 3, "raw": settings }).to_string(),
        }
    }

    /// The engine whose records this image renders.
    pub fn engine(&self) -> u32 {
        match self.made_by {
            MadeBy::Engine2 { .. } => 2,
            MadeBy::Engine3 { .. } | MadeBy::Draft { .. } => 3,
        }
    }

    /// A stand-in for the image that is being made, not a record's own.
    pub fn is_draft(&self) -> bool {
        matches!(self.made_by, MadeBy::Draft { .. })
    }
}

/// The pixels a render starts from.
pub enum RenderSource<'a> {
    /// The camera's preview JPEG bytes (decoded through the one-slot cache).
    PreviewJpeg(&'a [u8]),
    /// An already-decoded image — export's full-res source, tests. Never cached.
    Decoded(DynamicImage),
    /// The resident working image, named by its token.
    Working { token: SourceToken, image: Arc<WorkingImage> },
    /// A resident draft, for the Darkroom's stage alone ([`render_proxy`](super::render_proxy)):
    /// every other render refuses it.
    Draft { token: SourceToken, image: Arc<WorkingImage> },
}

impl RenderSource<'_> {
    pub fn is_working(&self) -> bool {
        matches!(self, RenderSource::Working { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_token_parses_and_prints_roundtrip() {
        for t in [SourceToken::Preview, SourceToken::Working { photo_id: 5, generation: 3 }, SourceToken::Draft { photo_id: 5, generation: 3 }] {
            assert_eq!(SourceToken::parse(&t.to_query()), Some(t.clone()));
        }
        assert_eq!(SourceToken::parse(""), Some(SourceToken::Preview));
        assert_eq!(SourceToken::parse("w:5:3").unwrap().to_query(), "w:5:3");
        assert_eq!(SourceToken::parse("d:5:3"), Some(SourceToken::Draft { photo_id: 5, generation: 3 }), "a draft's token is not a working image's");
    }

    #[test]
    fn source_token_rejects_garbage() {
        for bad in ["x", "w:", "w:5", "w:a:3", "w:5:3:1", "p:1", "d:", "d:5", "dw:5:3"] {
            assert!(SourceToken::parse(bad).is_none(), "{bad:?} must not parse");
        }
    }
}

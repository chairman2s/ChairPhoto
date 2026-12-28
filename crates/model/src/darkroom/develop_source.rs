//! The Darkroom's source badge and source state — a port of
//! `src/components/darkroom/developSource.ts` (docs/plans/raw-foundation). Pure: the view
//! feeds it core's [`DevelopSource`] from `develop_open` / the `develop:source` event.
//!
//! Core's `f32` numbers are widened the way the TS app saw them — through their shortest
//! decimal ([`js_compat::f32_as_js`]) — so `66.45` MP still reads "66.5" and a `-1.6` EV
//! camera match stays `-1.6`.

use chairphoto_core::develop_source::{DevelopSource, LensInfo};

use crate::darkroom::kelvin::AsShotWb;
use crate::editing::{Field, RawStamp};
use crate::js_compat;

/// The badge's visual weight: `Raw` is the developed state, `Warn` an honest exception,
/// `Plain` a JPEG or the plain camera preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadgeTone {
    Raw,
    Warn,
    Plain,
}

/// What the stage is rendering from, in words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceBadge {
    /// Short text for the bar.
    pub label: String,
    /// Hover text with the detail (decoder version, why a RAW is not used).
    pub title: String,
    pub tone: BadgeTone,
}

fn badge(label: impl Into<String>, title: impl Into<String>, tone: BadgeTone) -> SourceBadge {
    SourceBadge { label: label.into(), title: title.into(), tone }
}

/// The badge for a source.
pub fn badge_for(s: &DevelopSource) -> SourceBadge {
    match s {
        DevelopSource::Preview { preparing: true } => badge(
            "camera preview · preparing full quality",
            "The RAW is being decoded; the stage swaps to it when ready.",
            BadgeTone::Warn,
        ),
        DevelopSource::Preview { preparing: false } => badge(
            "camera preview",
            "The camera's embedded preview: the RAW is not prepared for this photo.",
            BadgeTone::Plain,
        ),
        // The first picture: developed from the RAW at screen size, the real one on its way.
        DevelopSource::Raw { draft: true, camera, megapixels, .. } => badge(
            format!("RAW · first look · preparing full quality · {} MP", format_megapixels(js_compat::f32_as_js(*megapixels))),
            format!(
                "{camera} — a quick develop of the RAW at screen size, shown while the full-quality picture is prepared; that one replaces it when ready. \
                 Tone, white balance and colour can be set now and are applied to it. Sharpening, the clipping display and saving wait for it."
            ),
            BadgeTone::Warn,
        ),
        DevelopSource::Raw { camera, megapixels, bits, decoder, engine, raw_settings, engine_note, .. } => {
            let how = match (raw_settings, engine_note) {
                (Some(s), _) if *engine == 3 => {
                    format!("developed by ChairPhoto's own RAW engine (engine 3, revision {}), read by LibRaw {decoder}", s.rev)
                }
                (_, Some(why)) => format!("developed by LibRaw {decoder} (engine 2). ChairPhoto's own RAW engine cannot take this file: {why}"),
                _ => format!("decoded by LibRaw {decoder}"),
            };
            let engine = match (*engine, engine_note) {
                (3, _) => " · engine 3",
                (_, Some(_)) => " · engine 2 (fallback)",
                _ => "",
            };
            badge(
                format!("RAW · {bits}-bit · {} MP{engine}", format_megapixels(js_compat::f32_as_js(*megapixels))),
                format!("{camera} — {how}"),
                BadgeTone::Raw,
            )
        }
        DevelopSource::Unsupported { camera, reason } => badge(
            match camera.as_deref() {
                Some(c) if !c.is_empty() => format!("camera preview · RAW not supported yet · {c}"),
                _ => "camera preview · RAW not supported yet".to_string(),
            },
            format!("The bundled decoder cannot open this file yet ({reason}). Develop works on the camera's preview."),
            BadgeTone::Warn,
        ),
        // Not the decoder's doing, so not "not supported yet": the reason is the news.
        DevelopSource::Failed { reason } => badge(
            format!("camera preview · {}", in_short(reason)),
            format!("The RAW could not be developed: {reason}. The camera's preview is all there is to show."),
            BadgeTone::Warn,
        ),
        DevelopSource::Jpeg => {
            badge("JPEG · 8-bit", "Not a RAW: the file's own pixels are its full quality.", BadgeTone::Plain)
        }
        DevelopSource::NoDecoder => badge(
            "camera preview · no RAW decoder in this build",
            "This build was compiled without the `raw` feature.",
            BadgeTone::Warn,
        ),
    }
}

/// The badge while the RAW is there and the version shown cannot be drawn from it.
pub fn badge_for_undrawn(reason: &str) -> SourceBadge {
    badge(
        format!("not drawn · {}", in_short(reason)),
        format!("The RAW is ready, but this cannot be drawn from it: {reason}."),
        BadgeTone::Warn,
    )
}

/// The badge while the RAW is made once more with another amount of sharpening: the picture shown
/// is still the one before.
pub fn badge_for_sharpening() -> SourceBadge {
    badge(
        "RAW · updating sharpening",
        "The picture is being made again with the new sharpening. Until it is ready the previous one is shown.",
        BadgeTone::Raw,
    )
}

/// `reason` for the bar: cut after a word when it would make the badge longer than its longest
/// other label, which would push the buttons beside it away. The hover text has it whole.
fn in_short(reason: &str) -> String {
    const MOST: usize = 40;
    let Some((end, _)) = reason.char_indices().nth(MOST) else { return reason.to_string() };
    let cut = reason[..end].rfind(' ').filter(|c| *c > 0).unwrap_or(end);
    format!("{}…", reason[..cut].trim_end_matches([',', ';', ' ']))
}

/// One decimal, trailing zero dropped: 66.45 → "66.5", 33.0 → "33", 9.62 → "9.6"
/// (`(Math.round(mp * 10) / 10).toString()`).
pub fn format_megapixels(mp: f64) -> String {
    js_compat::number_to_string(js_compat::round(mp * 10.0) / 10.0)
}

/// Whether the RAW is still being prepared — its picture is not there yet, whether the stage
/// shows the camera's preview or the RAW's draft meanwhile — so the Darkroom's autosave waits
/// (explicit saves do not).
pub fn is_preparing(s: Option<&DevelopSource>) -> bool {
    matches!(s, Some(DevelopSource::Preview { preparing: true } | DevelopSource::Raw { draft: true, .. }))
}

/// What the stage renders from, reduced from the source events for one photo.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceState {
    /// The token of the resident RAW picture, to put in render requests — `None` = the camera
    /// preview. Never a draft's.
    pub token: Option<String>,
    /// The token of the RAW's draft, while its picture is prepared: what the stage, and only the
    /// stage, draws from meanwhile. The fields below then say what the picture will be made
    /// with, so a record can be stamped and edited before it is there.
    pub draft_token: Option<String>,
    /// The engine the working record should be written for: 1 on the preview; once the RAW is
    /// resident, the engine that made its working image (2 or 3).
    pub engine: u32,
    /// That engine's settings, as a record carries them ([`VersionEdit::raw`]).
    ///
    /// [`VersionEdit::raw`]: crate::editing::VersionEdit::raw
    pub raw: Field<serde_json::Value>,
    /// The resident RAW's camera match, in EV (0 when unmeasured or not on the RAW).
    pub camera_ev: f64,
    /// The look a new engine-3 record is stamped with, instead of the match.
    pub camera_look: Option<String>,
    /// The resident RAW's as-shot light, for Kelvin white balance.
    pub as_shot_wb: Option<AsShotWb>,
    /// The resident RAW's lens tables (none off the RAW or when the camera wrote none).
    pub lens: Option<LensInfo>,
    /// The latest source, for the badge.
    pub source: Option<DevelopSource>,
}

impl Default for SourceState {
    /// `INITIAL_SOURCE`: the camera preview, engine 1, nothing known yet.
    fn default() -> Self {
        SourceState { token: None, draft_token: None, engine: 1, raw: Field::Absent, camera_ev: 0.0, camera_look: None, as_shot_wb: None, lens: None, source: None }
    }
}

impl SourceState {
    /// The resident RAW is one that engine 3 does not sharpen.
    pub fn no_sharpening(&self) -> bool {
        matches!(&self.source, Some(DevelopSource::Raw { no_sharpening: true, .. }))
    }

    /// What a record starting on the resident RAW is stamped with; `None` on the preview.
    pub fn stamp(&self) -> Option<RawStamp> {
        (self.engine >= 2).then(|| RawStamp { engine: self.engine.into(), raw: self.raw.clone(), camera_ev: self.camera_ev, camera_look: self.camera_look.clone() })
    }
}

/// Fold a source event in. Events for another photo (`event_photo_id` set and different)
/// return `prev` unchanged; a resident RAW (a non-empty token) yields its token and the
/// engine that made it — a draft of it its token as the draft's, with the engine, settings and
/// look its picture will have; anything else drops back to the preview path.
pub fn reduce_source(prev: SourceState, e: &DevelopSource, event_photo_id: Option<i64>, photo_id: i64) -> SourceState {
    if event_photo_id.is_some_and(|id| id != photo_id) {
        return prev;
    }
    if let DevelopSource::Raw { token: Some(token), camera_ev, camera_look, as_shot_wb, engine, raw_settings, lens, draft, .. } = e {
        if !token.is_empty() {
            return SourceState {
                token: (!draft).then(|| token.clone()),
                draft_token: draft.then(|| token.clone()),
                engine: *engine,
                raw: raw_settings.as_ref().and_then(|s| serde_json::to_value(s).ok()).into(),
                camera_ev: camera_ev.map(js_compat::f32_as_js).unwrap_or(0.0),
                camera_look: camera_look.clone(),
                as_shot_wb: as_shot_wb.map(|[k, t]| AsShotWb { kelvin: js_compat::f32_as_js(k), tint: js_compat::f32_as_js(t) }),
                lens: lens.clone(),
                source: Some(e.clone()),
            };
        }
    }
    SourceState { source: Some(e.clone()), ..SourceState::default() }
}

#[cfg(test)]
mod tests {
    // --- src/components/darkroom/__tests__/developSource.test.ts (12 cases) ---
    use super::*;

    fn raw_with(f: impl FnOnce(&mut DevelopSource)) -> DevelopSource {
        let mut s = DevelopSource::Raw {
            camera: "Sony".into(),
            megapixels: 66.5,
            bits: 16,
            decoder: "x".into(),
            token: Some("w:5:3".into()),
            camera_ev: None,
            camera_look: None,
            as_shot_wb: None,
            engine: 2,
            raw_settings: None,
            no_sharpening: false,
            draft: false,
            engine_note: None,
            lens: None,
        };
        f(&mut s);
        s
    }

    fn raw() -> DevelopSource {
        raw_with(|_| {})
    }

    fn preview(preparing: bool) -> DevelopSource {
        DevelopSource::Preview { preparing }
    }

    fn unsupported(camera: Option<&str>, reason: &str) -> DevelopSource {
        DevelopSource::Unsupported { camera: camera.map(Into::into), reason: reason.into() }
    }

    fn sony_lens() -> LensInfo {
        LensInfo { source: "Sony built-in".into(), vignetting: true, distortion: true, chromatic: true }
    }

    #[test]
    fn names_a_supported_raw_by_depth_and_size() {
        let b = badge_for(&DevelopSource::Raw {
            camera: "Sony ILCE-7RM6".into(),
            megapixels: 66.45,
            bits: 16,
            decoder: "0.22.0-Devel".into(),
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
        });
        assert_eq!(b.label, "RAW · 16-bit · 66.5 MP");
        assert!(b.title.contains("Sony ILCE-7RM6"));
        assert_eq!(b.tone, BadgeTone::Raw);
    }

    #[test]
    fn says_which_engine_developed_the_raw_and_why_not_the_one_asked_for() {
        use chairphoto_core::develop_source::RawSettings;
        assert!(!badge_for(&raw()).label.contains("engine"), "the default needs no mention");
        let three = raw_with(|s| {
            if let DevelopSource::Raw { engine, raw_settings, .. } = s {
                (*engine, *raw_settings) = (3, Some(RawSettings { rev: 1, denoise: 1.0, burst: Vec::new(), sharpen: None }));
            }
        });
        assert_eq!(badge_for(&three).label, "RAW · 16-bit · 66.5 MP · engine 3");
        let state = reduce_source(SourceState::default(), &three, Some(5), 5);
        assert_eq!((state.engine, &state.raw), (3, &Field::Set(serde_json::json!({"rev": 1}))));
        assert_eq!(state.stamp().unwrap().engine, 3.0);
        let fell_back = raw_with(|s| {
            if let DevelopSource::Raw { engine_note, .. } = s {
                *engine_note = Some("not a mosaic".into());
            }
        });
        let b = badge_for(&fell_back);
        assert!(b.label.ends_with("engine 2 (fallback)") && b.title.contains("not a mosaic"), "{b:?}");
        let state = reduce_source(SourceState::default(), &fell_back, Some(5), 5);
        assert_eq!(state.stamp(), Some(RawStamp::engine2(0.0)));
        assert_eq!(SourceState::default().stamp(), None);
    }

    /// The draft: still being prepared, drawn from its own token and never the picture's, and
    /// already saying what a record on that picture is stamped with.
    #[test]
    fn a_draft_is_still_preparing_and_says_what_the_picture_will_be() {
        use chairphoto_core::develop_source::RawSettings;
        let settings = RawSettings { rev: 1, denoise: 1.0, burst: Vec::new(), sharpen: None };
        let draft = raw_with(|s| {
            if let DevelopSource::Raw { engine, raw_settings, draft, token, camera_look, as_shot_wb, .. } = s {
                (*engine, *raw_settings, *draft, *token) = (3, Some(settings.clone()), true, Some("d:5:3".into()));
                (*camera_look, *as_shot_wb) = (Some("1.look".into()), Some([5200.0, 3.0]));
            }
        });
        assert!(is_preparing(Some(&draft)) && is_preparing(Some(&preview(true))));
        assert!(!is_preparing(Some(&raw())) && !is_preparing(Some(&preview(false))) && !is_preparing(None));
        let b = badge_for(&draft);
        assert_eq!((b.label.as_str(), b.tone), ("RAW · first look · preparing full quality · 66.5 MP", BadgeTone::Warn));
        assert!(b.title.contains("Sharpening"));
        let state = reduce_source(SourceState::default(), &draft, Some(5), 5);
        assert_eq!((state.token.as_deref(), state.draft_token.as_deref()), (None, Some("d:5:3")));
        let stamp = state.stamp().expect("an edit can start");
        assert_eq!((stamp.engine, stamp.camera_look.as_deref()), (3.0, Some("1.look")));
        assert_eq!(state.as_shot_wb, Some(AsShotWb { kelvin: 5200.0, tint: 3.0 }));
        // The picture lands: the same stamp, its own token, no draft.
        let landed = raw_with(|s| {
            if let DevelopSource::Raw { engine, raw_settings, camera_look, .. } = s {
                (*engine, *raw_settings, *camera_look) = (3, Some(settings.clone()), Some("1.look".into()));
            }
        });
        let state = reduce_source(state, &landed, Some(5), 5);
        assert_eq!((state.token.as_deref(), state.draft_token.as_deref()), (Some("w:5:3"), None));
        assert_eq!(state.stamp(), Some(stamp));
        // Another photo's draft is not this one's.
        assert_eq!(reduce_source(SourceState::default(), &draft, Some(6), 5), SourceState::default());
    }

    #[test]
    fn is_honest_about_an_unsupported_camera_naming_it_when_known() {
        let b = badge_for(&unsupported(Some("ILCE-7RM6"), "Unsupported file format"));
        assert_eq!(b.label, "camera preview · RAW not supported yet · ILCE-7RM6");
        assert!(b.title.contains("Unsupported file format"));
        assert_eq!(b.tone, BadgeTone::Warn);
        assert_eq!(badge_for(&unsupported(None, "x")).label, "camera preview · RAW not supported yet");
    }

    #[test]
    fn a_raw_that_could_not_be_developed_says_why_not_that_it_is_unsupported() {
        let failed = |reason: &str| badge_for(&DevelopSource::Failed { reason: reason.into() });
        let b = failed("working image exceeds the memory budget");
        assert_eq!((b.label.as_str(), b.tone), ("camera preview · working image exceeds the memory budget", BadgeTone::Warn));
        // What is wrong comes first in core's sentences, so the cut leaves it on the bar.
        let gone = "3251.ARW cannot be found, and this version was merged from it, so the version cannot be shown as it was made";
        let b = failed(gone);
        assert_eq!(b.label, "camera preview · 3251.ARW cannot be found, and this…");
        assert!(b.title.contains(gone));
        assert_eq!(failed("version made by RAW engine revision 5; this build has revision 6").label, "camera preview · version made by RAW engine revision 5…");
        let b = badge_for_undrawn("version made by RAW engine revision 5; this build has revision 6");
        assert_eq!((b.label.as_str(), b.tone), ("not drawn · version made by RAW engine revision 5…", BadgeTone::Warn));
        // One long word, and none on a character boundary.
        assert_eq!(failed(&"é".repeat(80)).label, format!("camera preview · {}…", "é".repeat(40)));
        let state = reduce_source(SourceState::default(), &DevelopSource::Failed { reason: "x".into() }, Some(5), 5);
        assert_eq!((state.token, state.engine), (None, 1));
    }

    #[test]
    fn treats_a_jpeg_as_its_own_full_quality_and_a_decoder_less_build_as_a_warning() {
        let j = badge_for(&DevelopSource::Jpeg);
        assert_eq!((j.label.as_str(), j.tone), ("JPEG · 8-bit", BadgeTone::Plain));
        assert_eq!(badge_for(&DevelopSource::NoDecoder).tone, BadgeTone::Warn);
    }

    #[test]
    fn format_megapixels_keeps_one_decimal_and_drops_a_trailing_zero() {
        assert_eq!(format_megapixels(66.45), "66.5");
        assert_eq!(format_megapixels(33.0), "33");
        assert_eq!(format_megapixels(9.62), "9.6");
    }

    #[test]
    fn starts_on_the_preview_and_moves_to_the_raw_token_when_it_becomes_resident() {
        let preparing = reduce_source(SourceState::default(), &preview(true), Some(5), 5);
        assert_eq!(preparing.token, None);
        assert_eq!(preparing.engine, 1);
        let resident = reduce_source(preparing, &raw(), Some(5), 5);
        assert_eq!(resident.token.as_deref(), Some("w:5:3"));
        assert_eq!(resident.engine, 2);
    }

    #[test]
    fn ignores_events_for_another_photo() {
        assert_eq!(reduce_source(SourceState::default(), &raw(), Some(6), 5), SourceState::default());
    }

    #[test]
    fn drops_back_to_the_preview_when_the_source_is_not_a_resident_raw() {
        let resident = reduce_source(SourceState::default(), &raw(), Some(5), 5);
        let gone = reduce_source(resident, &unsupported(None, "x"), Some(5), 5);
        assert_eq!(gone.token, None);
        assert_eq!(gone.engine, 1);
        assert_eq!(gone.camera_ev, 0.0);
    }

    #[test]
    fn carries_the_as_shot_light_for_kelvin_and_none_off_the_raw() {
        let with_wb = raw_with(|s| {
            if let DevelopSource::Raw { as_shot_wb, .. } = s {
                *as_shot_wb = Some([5313.0, 2.4]);
            }
        });
        assert_eq!(reduce_source(SourceState::default(), &with_wb, Some(5), 5).as_shot_wb, Some(AsShotWb { kelvin: 5313.0, tint: 2.4 }));
        assert_eq!(reduce_source(SourceState::default(), &raw(), Some(5), 5).as_shot_wb, None);
        assert_eq!(reduce_source(SourceState::default(), &DevelopSource::Jpeg, Some(5), 5).as_shot_wb, None);
    }

    #[test]
    fn carries_the_resident_raws_lens_tables_and_none_off_the_raw() {
        let with_lens = raw_with(|s| {
            if let DevelopSource::Raw { lens, .. } = s {
                *lens = Some(sony_lens());
            }
        });
        assert_eq!(reduce_source(SourceState::default(), &with_lens, Some(5), 5).lens, Some(sony_lens()));
        assert_eq!(reduce_source(SourceState::default(), &raw(), Some(5), 5).lens, None);
        let resident = reduce_source(SourceState::default(), &with_lens, Some(5), 5);
        assert_eq!(reduce_source(resident, &preview(true), Some(5), 5).lens, None);
    }

    #[test]
    fn carries_the_resident_raws_camera_match_and_0_when_it_was_not_measured() {
        let with_ev = raw_with(|s| {
            if let DevelopSource::Raw { camera_ev, .. } = s {
                *camera_ev = Some(-1.6);
            }
        });
        // -1.6f32 widened as the TS app saw it (through JSON), not as `-1.600000023841858`.
        assert_eq!(reduce_source(SourceState::default(), &with_ev, Some(5), 5).camera_ev, -1.6);
        assert_eq!(reduce_source(SourceState::default(), &raw(), Some(5), 5).camera_ev, 0.0);
    }

    #[test]
    fn autosave_waits_only_while_the_raw_is_being_prepared() {
        assert!(is_preparing(Some(&preview(true))));
        assert!(!is_preparing(Some(&preview(false))));
        assert!(!is_preparing(None));
        assert!(!is_preparing(Some(&DevelopSource::Jpeg)));
        assert!(!is_preparing(Some(&unsupported(None, "x"))));
    }

    #[test]
    fn badges_the_preparing_state_honestly() {
        assert!(badge_for(&preview(true)).label.contains("preparing"));
        assert_eq!(badge_for(&preview(false)).tone, BadgeTone::Plain);
    }
}

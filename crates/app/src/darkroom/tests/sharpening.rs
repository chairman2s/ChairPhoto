//! The Sharpening slider (docs/editing.md "Capture sharpening"): the amount is part of the RAW's
//! working image, so a change asks the develop session for another one, and until that is there
//! the stage keeps its picture and asks for no frame.

use super::super::session::{DevelopCalls, Sharpening, RESHARPEN_QUIET};
use super::*;
use chairphoto_core::app::editing::{DevelopTicket, Shown};
use chairphoto_core::app::with_catalog_as;
use chairphoto_core::develop::engine3::new_settings;
use chairphoto_core::develop_source::{RawSettings, NEW_EDIT_ENGINE_KEY};
use chairphoto_model::editing::{sharpening, VersionEdit};
use std::sync::Mutex;

/// The develop session as core keeps it: every open is asked for here and answered "preparing";
/// [`land`](Session::land) then sends the image that open would have made. Its generation is the
/// open's number, so a frame request says which image it is for.
#[derive(Clone, Default)]
pub(super) struct Session(Arc<Mutex<Vec<(DevelopTicket, VersionEdit)>>>);

impl Session {
    pub(super) fn calls(&self) -> DevelopCalls {
        let asked = self.0.clone();
        DevelopCalls {
            open: Arc::new(move |state, ticket, from, photo, shown, _| {
                // As core does it (`record_to_prepare`).
                let face = || with_catalog_as(state, from, |c| c.cover_of(photo)).unwrap().map(|(_, _, json)| json);
                let record = if *shown == Shown::Unread { face() } else { shown.record().map(str::to_string) };
                asked.lock().unwrap().push((ticket, parse_edit(record.as_deref())));
                Ok(DevelopSource::Preview { preparing: true })
            }),
            close: Arc::new(|_, _| Ok(())),
        }
    }

    /// The ticket open `n` was made with.
    pub(super) fn ticket(&self, n: usize) -> DevelopTicket {
        self.0.lock().unwrap()[n].0
    }

    pub(super) fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    /// The amount open `n` asked for: a new edit's when it named no engine-3 record.
    pub(super) fn amount(&self, n: usize) -> u8 {
        sharpening(&self.0.lock().unwrap()[n].1).unwrap_or(100)
    }

    pub(super) fn source(&self, photo: i64, n: usize) -> DevelopSource {
        let mut source = resident_raw(photo);
        let named = self.0.lock().unwrap()[n].1.clone();
        if let DevelopSource::Raw { token, engine, raw_settings, .. } = &mut source {
            *token = Some(format!("w:{photo}:{n}"));
            *engine = named.engine.get().map_or(3, |e| e as u32);
            *raw_settings = (*engine == 3).then(|| named.raw.value().map_or(new_settings(), |raw| RawSettings::from_record(Some(raw)).unwrap()));
        }
        source
    }

    pub(super) fn send(&self, rig: &Rig, n: usize, source: DevelopSource, cx: &mut TestAppContext) {
        let ticket = Some(self.0.lock().unwrap()[n].0);
        rig.app.state.send(CoreEvent::DevelopSource(DevelopSourceEvent { photo_id: rig.ids[0], job: n as u64, ticket, source }));
        cx.run_until_parked();
    }

    pub(super) fn land(&self, rig: &Rig, n: usize, cx: &mut TestAppContext) {
        self.send(rig, n, self.source(rig.ids[0], n), cx);
    }

    /// No request pairs a record with the image of another amount, whenever it was made.
    fn assert_paired(&self, rig: &Rig) {
        for job in rig.edit_jobs() {
            if let SourceToken::Working { generation, .. } = job.source {
                assert_eq!(sharpening(&parse_edit(Some(&job.edit_json))), Some(self.amount(generation as usize)), "{job:?}");
            }
        }
    }
}

/// The Darkroom on a photo with a version holding `json` (none: the Original), new edits on
/// engine 3 and its first image not there yet.
pub(super) fn open(tag: &str, json: Option<&str>, cx: &mut TestAppContext) -> (Rig, Session) {
    let rig = rig(tag, 1, cx);
    rig.catalog(|c| {
        c.set_setting(NEW_EDIT_ENGINE_KEY, "3").unwrap();
        if let Some(json) = json {
            c.create_version_with(rig.ids[0], "V", json, chairphoto_core::catalog::NewVersion::Change).unwrap();
        }
    });
    let session = Session::default();
    rig.app.wired.shell.update(cx, |s, cx| s.show_library(cx));
    work(cx);
    rig.darkroom(cx).update(cx, |d, _| d.set_develop_calls(session.calls()));
    rig.app.wired.shell.update(cx, |s, cx| {
        s.set_active_version(None, cx);
        s.open_develop(cx)
    });
    work(cx);
    (rig, session)
}

/// The same with that image on the stage, and its settled frame.
fn ready(tag: &str, json: Option<&str>, cx: &mut TestAppContext) -> (Rig, Session) {
    let (rig, session) = open(tag, json, cx);
    session.land(&rig, session.len() - 1, cx);
    show(&rig, cx);
    (rig, session)
}

/// Answer the stage's settled frame.
pub(super) fn show(rig: &Rig, cx: &mut TestAppContext) {
    advance(cx, SETTLE);
    let key = rig.pool.last_batch()[0].clone();
    rig.pool.finish(&key, Ok(pixels(8, 8)));
    cx.run_until_parked();
}

pub(super) fn slider(rig: &Rig, cx: &mut TestAppContext) -> Sharpening {
    rig.darkroom(cx).read_with(cx, |d, _| d.sharpening())
}

/// Whether the stage is held, whether it has a frame, and the badge.
pub(super) fn stage(rig: &Rig, cx: &mut TestAppContext) -> (bool, bool, String) {
    rig.darkroom(cx).read_with(cx, |d, cx| {
        let open = d.open.as_ref().unwrap();
        let stage = open.stage.read(cx);
        (open.held(), stage.frame().is_some(), open.badge(stage.failure()).unwrap().label)
    })
}

pub(super) fn saved(rig: &Rig) -> Value {
    let versions = rig.catalog(|c| c.list_versions(rig.ids[0]).unwrap());
    serde_json::from_str(&versions[0].edit_json).unwrap()
}

/// A saved engine-3 version, `sharpen` what its RAW settings say about sharpening.
pub(super) fn record(sharpen: &str) -> String {
    format!(r#"{{"engine":3,"raw":{{"rev":{}{sharpen}}},"display":"camera.2","tone":{{"ev":0.5}}}}"#, new_settings().rev)
}

pub(super) fn at_40() -> String {
    record(r#","sharpen":{"amount":40,"method":1}"#)
}

/// From before there was sharpening.
fn old() -> String {
    record("")
}

/// A drag asks for one image, for the last amount, once it is still; the picture before stays on
/// the stage, and on the next one until that has a frame of its own.
#[gpui_kit::test]
fn a_drag_asks_once_and_keeps_the_picture_until_the_new_one(cx: &mut TestAppContext) {
    let (rig, session) = ready("dk-sharp-drag", None, cx);
    let first = session.len();
    assert_eq!((slider(&rig, cx), session.amount(first - 1)), (Sharpening::Amount(100), 100), "a new edit is automatic");
    assert_eq!(rig.working(cx), json!({}), "looking at it changes nothing");
    let jobs = rig.edit_jobs().len();
    for v in [90., 70., 40.] {
        rig.slide(Control::Sharpening, v, cx);
        advance(cx, RESHARPEN_QUIET / 3);
        work(cx);
    }
    assert_eq!(session.len(), first, "not while it moves");
    assert_eq!(stage(&rig, cx), (true, true, "RAW · updating sharpening".into()));
    // Another control meanwhile: kept, and drawn once the image is there.
    rig.slide(Control::Tone(ToneKey::Ev), 1.0, cx);
    advance(cx, RESHARPEN_QUIET);
    work(cx);
    assert_eq!((session.len(), session.amount(first)), (first + 1, 40));
    advance(cx, SETTLE * 4);
    work(cx);
    assert_eq!(stage(&rig, cx).0, true, "\"preparing\" does not take the picture away");
    assert_eq!(rig.edit_jobs().len(), jobs, "no frame is asked for without an image for it");

    session.land(&rig, first, cx);
    let (held, frame, badge) = stage(&rig, cx);
    assert!(!held && frame && badge.ends_with("engine 3"), "{badge}");
    show(&rig, cx);
    let job = rig.last_edit_job();
    assert_eq!(job.source, SourceToken::Working { photo_id: rig.ids[0], generation: first as u64 });
    let drawn: Value = serde_json::from_str(&job.edit_json).unwrap();
    assert_eq!((&drawn["raw"]["sharpen"]["amount"], &drawn["tone"]["ev"]), (&json!(40), &json!(1)));
    session.assert_paired(&rig);
    advance(cx, AUTOSAVE_QUIET);
    work(cx);
    assert_eq!(saved(&rig)["raw"], json!({"rev": new_settings().rev, "sharpen": {"amount": 40, "method": 1}}));
}

/// Put back before it was asked for, nothing is made again. Afterwards the image is gone, so it
/// is asked for once more, even for the amount it had.
#[gpui_kit::test]
fn an_amount_put_back_needs_a_new_image_only_once_the_old_one_is_released(cx: &mut TestAppContext) {
    let (rig, session) = ready("dk-sharp-back", Some(&at_40()), cx);
    let asks = session.len();
    rig.slide(Control::Sharpening, 60., cx);
    rig.slide(Control::Sharpening, 40., cx);
    advance(cx, RESHARPEN_QUIET * 2);
    work(cx);
    assert_eq!((session.len(), stage(&rig, cx).0), (asks, false));
    show(&rig, cx);
    assert!(stage(&rig, cx).2.ends_with("engine 3"));

    rig.slide(Control::Sharpening, 60., cx);
    advance(cx, RESHARPEN_QUIET);
    work(cx);
    rig.slide(Control::Sharpening, 40., cx);
    assert!(stage(&rig, cx).0);
    advance(cx, RESHARPEN_QUIET);
    work(cx);
    assert_eq!((session.len(), session.amount(asks), session.amount(asks + 1)), (asks + 2, 60, 40));
    session.land(&rig, asks + 1, cx);
    show(&rig, cx);
    assert!(!stage(&rig, cx).0);
    session.assert_paired(&rig);
}

/// **Forced order.** The image of an amount the user has moved on from lands late: after the next
/// one was asked for (its token names nothing any more), and while the next is about to be.
#[gpui_kit::test]
fn a_late_image_of_another_amount_is_never_drawn(cx: &mut TestAppContext) {
    let (rig, session) = ready("dk-sharp-late", None, cx);
    let first = session.len();
    let ask = |v: f32, cx: &mut TestAppContext| {
        rig.slide(Control::Sharpening, v, cx);
        advance(cx, RESHARPEN_QUIET);
        work(cx);
    };
    ask(40., cx);
    ask(70., cx);
    ask(40., cx);
    assert_eq!(session.len(), first + 3);
    let jobs = rig.edit_jobs().len();
    session.land(&rig, first, cx); // of the right amount, but released since
    session.land(&rig, first + 1, cx);
    advance(cx, SETTLE * 2);
    assert_eq!((rig.edit_jobs().len(), stage(&rig, cx).0), (jobs, true));

    // The one asked for lands while the slider has just moved on.
    rig.slide(Control::Sharpening, 10., cx);
    session.land(&rig, first + 2, cx);
    advance(cx, SETTLE / 2);
    assert_eq!((rig.edit_jobs().len(), stage(&rig, cx).0), (jobs, true));
    // Back to what that image is: it can be drawn after all.
    rig.slide(Control::Sharpening, 40., cx);
    show(&rig, cx);
    advance(cx, RESHARPEN_QUIET * 2);
    work(cx);
    assert_eq!(session.len(), first + 3);
    let generation = (first + 2) as u64;
    assert_eq!(rig.last_edit_job().source, SourceToken::Working { photo_id: rig.ids[0], generation });
    session.assert_paired(&rig);
}

/// While the photo's first image is being made, a change does not start it over.
#[gpui_kit::test]
fn a_change_waits_for_the_first_image(cx: &mut TestAppContext) {
    let (rig, session) = open("dk-sharp-first", Some(&at_40()), cx);
    let asks = session.len();
    assert_eq!((session.amount(asks - 1), slider(&rig, cx)), (40, Sharpening::Amount(40)));
    rig.slide(Control::Sharpening, 80., cx);
    advance(cx, RESHARPEN_QUIET * 4);
    work(cx);
    assert_eq!(session.len(), asks);
    session.land(&rig, asks - 1, cx);
    work(cx);
    assert_eq!((session.len(), session.amount(asks)), (asks + 1, 80));
    session.land(&rig, asks, cx);
    show(&rig, cx);
    session.assert_paired(&rig);
}

/// A version from before there was sharpening is drawn without, says so, and can be turned up;
/// 0 is off: nothing about sharpening is left on the record.
#[gpui_kit::test]
fn an_old_version_shows_0_can_be_turned_up_and_off_again(cx: &mut TestAppContext) {
    let (rig, session) = ready("dk-sharp-old", Some(&old()), cx);
    let asks = session.len();
    assert_eq!((slider(&rig, cx), session.amount(asks - 1)), (Sharpening::Amount(0), 0));
    advance(cx, AUTOSAVE_QUIET * 2);
    work(cx);
    assert_eq!(saved(&rig), serde_json::from_str::<Value>(&old()).unwrap(), "opening it changes nothing");
    let view = rig.view(cx);
    view.update(cx, |v, cx| v.reset_control(Control::Sharpening, cx)); // a double-click
    assert_eq!(slider(&rig, cx), Sharpening::Amount(100));
    advance(cx, RESHARPEN_QUIET);
    work(cx);
    assert_eq!(session.amount(asks), 100);
    session.land(&rig, asks, cx);
    show(&rig, cx);
    rig.slide(Control::Sharpening, 0., cx);
    advance(cx, AUTOSAVE_QUIET);
    work(cx);
    assert_eq!((session.len(), session.amount(asks + 1)), (asks + 2, 0));
    assert_eq!(saved(&rig), serde_json::from_str::<Value>(&old()).unwrap());
    session.assert_paired(&rig);
}

/// History, Reset, a preset and "+ New version".
#[gpui_kit::test]
fn undo_reset_presets_and_new_versions_treat_the_amount_as_part_of_the_version(cx: &mut TestAppContext) {
    let (rig, session) = ready("dk-sharp-history", Some(&at_40()), cx);
    let d = rig.darkroom(cx);
    let land = |cx: &mut TestAppContext| {
        advance(cx, AUTOSAVE_QUIET.max(RESHARPEN_QUIET));
        work(cx);
        advance(cx, RESHARPEN_QUIET);
        work(cx);
        let n = session.len() - 1;
        session.land(&rig, n, cx);
        show(&rig, cx);
        assert!(!stage(&rig, cx).0);
        session.amount(n)
    };
    rig.slide(Control::Sharpening, 70., cx);
    assert_eq!(land(cx), 70);
    let last = |cx: &mut TestAppContext| d.read_with(cx, |d, _| d.open.as_ref().unwrap().history.as_ref().unwrap().steps.last().unwrap().label.clone());
    assert_eq!(last(cx), "Sharpening 70");
    d.update(cx, |d, cx| d.undo(cx));
    work(cx);
    assert_eq!((slider(&rig, cx), stage(&rig, cx).0), (Sharpening::Amount(40), true), "the picture stays meanwhile");
    assert_eq!(land(cx), 40);
    d.update(cx, |d, cx| d.redo(cx));
    assert_eq!(land(cx), 70);

    // A look is not a sharpness: a preset keeps the version's own, and so does a copy.
    let asks = session.len();
    d.update(cx, |d, cx| {
        let preset = d.presets()[0].clone();
        d.apply_preset(&preset, cx);
        d.new_version(cx);
    });
    work(cx);
    assert_eq!((slider(&rig, cx), session.len()), (Sharpening::Amount(70), asks));
    assert_eq!(rig.catalog(|c| c.list_versions(rig.ids[0]).unwrap()).len(), 2);

    d.update(cx, |d, cx| d.reset(cx));
    assert_eq!(slider(&rig, cx), Sharpening::Amount(100), "as every new edit starts");
    assert_eq!(land(cx), 100);
    assert_eq!(rig.working(cx)["tone"], Value::Null);
    // Another version: its own amount and picture, not the one before under its controls.
    let first = d.read_with(cx, |d, _| d.open.as_ref().unwrap().versions[0].id);
    d.update(cx, |d, cx| d.switch_version(Some(first), cx));
    work(cx);
    let (held, _, badge) = stage(&rig, cx);
    assert!(!held && badge.contains("preparing"), "{badge}");
    assert_eq!(land(cx), 70);
    session.assert_paired(&rig);
}

/// The clipping layer, asked for while the stage is held, comes with the next image; and a Proof
/// cell adopted keeps the version's engine settings, though the cells name none.
#[gpui_kit::test]
fn the_clipping_layer_and_the_proof_sheet_follow_the_version(cx: &mut TestAppContext) {
    let (rig, session) = ready("dk-sharp-around", Some(&at_40()), cx);
    let d = rig.darkroom(cx);
    let (working, presets) = d.read_with(cx, |d, _| (d.open.as_ref().unwrap().working.clone(), d.presets()));
    let cells = chairphoto_model::darkroom::spreads::proof_spread(&working, &Default::default(), &presets, None);
    let cell = cells.into_iter().find(|c| c.record.raw.value().is_none()).expect("a cell without engine settings");
    d.update(cx, |d, cx| d.adopt_proof(cell, cx));
    assert_eq!((slider(&rig, cx), stage(&rig, cx).0), (Sharpening::Amount(40), false));

    let clip = |cx: &mut TestAppContext| d.read_with(cx, |d, _| d.open.as_ref().map(|o| (o.show_clipping, o.clip_stage.is_some())).unwrap());
    rig.slide(Control::Sharpening, 60., cx);
    d.update(cx, |d, cx| d.set_clipping(true, cx));
    assert_eq!(clip(cx), (true, false));
    rig.slide(Control::Sharpening, 40., cx); // nothing made again
    assert_eq!(clip(cx), (true, true));
    rig.slide(Control::Sharpening, 60., cx);
    advance(cx, RESHARPEN_QUIET);
    work(cx);
    assert_eq!(clip(cx), (true, true));
    assert!(d.read_with(cx, |d, _| d.variant_source().is_none()), "no image for a preset's or a proof's picture");
    session.land(&rig, session.len() - 1, cx);
    assert_eq!(clip(cx), (true, true));
    rig.slide(Control::Sharpening, 70., cx);
    d.update(cx, |d, cx| d.set_clipping(false, cx));
    assert_eq!(clip(cx), (false, false));
    session.assert_paired(&rig);
}

/// A photo opens before its versions are read. The version it then shows is the one its preload
/// was made for, so it is asked for once, whatever its sharpening: when the image is there at
/// once, when it comes later, and when it cannot be made.
#[gpui_kit::test]
fn opening_a_version_asks_for_its_image_once(cx: &mut TestAppContext) {
    for (tag, json, amount) in [("dk-sharp-once-40", at_40(), 40), ("dk-sharp-once-old", old(), 0)] {
        let (rig, session) = open(tag, Some(&json), cx);
        assert_eq!((session.len(), session.amount(0)), (1, amount), "{tag}");
        session.land(&rig, 0, cx);
        work(cx);
        show(&rig, cx);
        assert_eq!((session.len(), slider(&rig, cx)), (1, Sharpening::Amount(amount)), "{tag}");
        session.assert_paired(&rig);
        // The Original is another picture, and known to be one.
        let d = rig.darkroom(cx);
        d.update(cx, |d, cx| d.switch_version(None, cx));
        work(cx);
        assert_eq!((session.len(), session.amount(1)), (2, 100), "{tag}");
        session.land(&rig, 1, cx);
        work(cx);
        assert_eq!((session.len(), slider(&rig, cx)), (2, Sharpening::Amount(100)), "{tag}");

        // Resident already: the image comes before the versions do.
        rig.app.wired.shell.update(cx, |s, cx| s.show_library(cx));
        work(cx);
        let resident = Session::default();
        let (calls, answers) = (resident.calls(), resident.clone());
        let calls = DevelopCalls {
            open: Arc::new(move |state, ticket, from, photo, shown, near| {
                (calls.open)(state, ticket, from, photo, shown, near)?;
                Ok(answers.source(photo, answers.len() - 1))
            }),
            close: calls.close,
        };
        d.update(cx, |d, _| d.set_develop_calls(calls));
        rig.app.wired.shell.update(cx, |s, cx| {
            s.set_active_version(None, cx);
            s.open_develop(cx)
        });
        work_newest_first(cx);
        work(cx);
        assert_eq!((resident.len(), resident.amount(0), slider(&rig, cx)), (1, amount, Sharpening::Amount(amount)), "{tag}");

        let (rig, session) = open(&format!("{tag}-failed"), Some(&json), cx);
        session.send(&rig, 0, DevelopSource::Failed { reason: "unreadable".into() }, cx);
        work(cx);
        assert_eq!(session.len(), 1, "{tag}");
    }
}

/// While the first image is made, a version that differs in nothing but the sharpening waits for
/// it: the noise reduction is not started over. The right amount then comes from the cache.
#[gpui_kit::test]
fn switching_to_another_amount_does_not_start_the_develop_over(cx: &mut TestAppContext) {
    let (rig, session) = open("dk-sharp-switch", Some(&old()), cx);
    let asks = session.len();
    let photo = rig.ids[0];
    let other = rig.catalog(|c| c.create_version_with(photo, "W", &at_40(), chairphoto_core::catalog::NewVersion::Change).unwrap());
    let d = rig.darkroom(cx);
    d.update(cx, |d, cx| d.switch_version(Some(other), cx));
    work(cx);
    assert_eq!((slider(&rig, cx), session.len()), (Sharpening::Amount(40), asks));
    session.land(&rig, asks - 1, cx);
    work(cx);
    assert_eq!((session.len(), session.amount(asks)), (asks + 1, 40));
    session.land(&rig, asks, cx);
    show(&rig, cx);
    session.assert_paired(&rig);
}

/// "Reset" gives a version this build cannot draw back to the engine for new edits.
#[gpui_kit::test]
fn reset_makes_a_refused_version_drawable(cx: &mut TestAppContext) {
    let refused = r#"{"engine":3,"raw":{"rev":9},"display":"camera.2","tone":{"ev":0.5}}"#;
    let (rig, _) = open("dk-sharp-refused", Some(refused), cx);
    // Core gives a new edit's image instead, and the stage says why it cannot draw this one.
    let source = {
        let mut s = resident_raw(rig.ids[0]);
        if let DevelopSource::Raw { engine, raw_settings, .. } = &mut s {
            (*engine, *raw_settings) = (3, Some(new_settings()));
        }
        s
    };
    rig.app.state.send(CoreEvent::DevelopSource(DevelopSourceEvent { photo_id: rig.ids[0], job: 9, ticket: None, source }));
    cx.run_until_parked();
    let d = rig.darkroom(cx);
    d.update(cx, |d, cx| d.reset(cx));
    assert_eq!(rig.working(cx), json!({}));
}

/// "Reset" keeps a version on the engine whose picture is there, also while that is made again
/// and whatever new edits are made with.
#[gpui_kit::test]
fn reset_keeps_the_engine_whose_picture_is_there(cx: &mut TestAppContext) {
    let (rig, session) = open("dk-sharp-engine-2", Some(&at_40()), cx);
    rig.catalog(|c| c.set_setting(NEW_EDIT_ENGINE_KEY, "2").unwrap());
    rig.app.wired.shell.update(cx, |s, cx| s.show_library(cx));
    work(cx);
    rig.app.wired.shell.update(cx, |s, cx| s.open_develop(cx));
    work(cx);
    let first = session.len() - 1;
    session.land(&rig, first, cx);
    show(&rig, cx);
    let d = rig.darkroom(cx);
    let on_3 = |rig: &Rig, cx: &mut TestAppContext| rig.working(cx)["engine"] == json!(3) && slider(rig, cx) == Sharpening::Amount(100);
    rig.view(cx).update(cx, |v, cx| v.reset_control(Control::Sharpening, cx));
    d.update(cx, |d, cx| d.reset(cx));
    assert!(on_3(&rig, cx), "before the new amount is asked for");
    advance(cx, RESHARPEN_QUIET);
    work(cx);
    rig.slide(Control::Tone(ToneKey::Ev), 1.0, cx);
    d.update(cx, |d, cx| d.reset(cx));
    assert!(on_3(&rig, cx), "while it is made");
    session.land(&rig, session.len() - 1, cx);
    show(&rig, cx);
    advance(cx, AUTOSAVE_QUIET);
    work(cx);
    assert!(on_3(&rig, cx) && saved(&rig)["engine"] == json!(3));
    assert_eq!(session.amount(session.len() - 1), 100);
}

/// Only engine 3 sharpens, and not every photo.
#[gpui_kit::test]
fn the_slider_is_there_only_where_it_does_something(cx: &mut TestAppContext) {
    let two = r#"{"tone":{"ev":0.5},"engine":2,"display":"camera.2"}"#;
    let one = r#"{"tone":{"ev":0.5}}"#;
    for (tag, json) in [("dk-sharp-two", two), ("dk-sharp-one", one)] {
        let (rig, _) = ready(tag, Some(json), cx);
        assert_eq!(slider(&rig, cx), Sharpening::Hidden, "{json}");
        assert!(!rig.present("dk-sharpening", cx));
        let before = rig.working(cx);
        rig.slide(Control::Sharpening, 40., cx);
        assert_eq!(rig.working(cx), before);
    }

    let (rig, session) = open("dk-sharp-where", None, cx);
    assert_eq!(slider(&rig, cx), Sharpening::Later);
    assert!(rig.present("dk-sharpening", cx) && rig.present("dk-sharpening-later", cx));
    rig.slide(Control::Sharpening, 40., cx);
    assert_eq!(rig.working(cx), json!({}), "an edit on no engine yet has no amount to change");
    session.land(&rig, session.len() - 1, cx);
    assert!(rig.present("dk-sharpening", cx) && !rig.present("dk-sharpening-later", cx));

    let mut xtrans = session.source(rig.ids[0], session.len() - 1);
    if let DevelopSource::Raw { no_sharpening, .. } = &mut xtrans {
        *no_sharpening = true;
    }
    session.send(&rig, session.len() - 1, xtrans, cx);
    assert_eq!(slider(&rig, cx), Sharpening::NotForThisPhoto);
    assert!(rig.present("dk-sharpening-none", cx) && !rig.present("dk-sharpening", cx));
}

/// The file cannot be read any more: the held picture does not stay as if one were coming.
#[gpui_kit::test]
fn an_image_that_cannot_be_made_again_says_why(cx: &mut TestAppContext) {
    let (rig, _) = ready("dk-sharp-gone", None, cx);
    let gone = DevelopCalls { open: Arc::new(|_, _, _, _, _, _| Err("no reachable copy of photo 1".into())), close: Arc::new(|_, _| Ok(())) };
    let d = rig.darkroom(cx);
    d.update(cx, |d, _| d.set_develop_calls(gone));
    rig.slide(Control::Sharpening, 40., cx);
    advance(cx, RESHARPEN_QUIET);
    work(cx);
    let (held, _, badge) = stage(&rig, cx);
    assert!(!held && badge.contains("no reachable copy"), "{badge}");
    // The next change tries again.
    let session = Session::default();
    d.update(cx, |d, _| d.set_develop_calls(session.calls()));
    rig.slide(Control::Sharpening, 50., cx);
    advance(cx, RESHARPEN_QUIET);
    work(cx);
    assert_eq!((session.len(), session.amount(0)), (1, 50));
}

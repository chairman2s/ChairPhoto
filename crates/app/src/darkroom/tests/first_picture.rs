//! The first picture (docs/editing.md "The first picture"): while a RAW's picture is developed
//! the stage shows its draft, the same sensor data at screen size. The draft is the stage's
//! alone: nothing else draws from it, nothing is saved while it is shown, and the picture takes
//! its place under the same record and the same view.

use super::super::session::Sharpening;
use super::sharpening::{at_40, open, saved, show, slider, stage, Session};
use super::*;
use chairphoto_core::develop::engine3::new_settings;

/// The draft of the image open `n` asked for: what that image will be made with, under the
/// draft's own token.
fn draft(session: &Session, photo: i64, n: usize) -> DevelopSource {
    let mut source = session.source(photo, n);
    if let DevelopSource::Raw { token, draft, camera_look, as_shot_wb, .. } = &mut source {
        (*token, *draft) = (Some(format!("d:{photo}:{n}")), true);
        (*camera_look, *as_shot_wb) = (Some("1.look".into()), Some([5300.0, 2.0]));
    }
    source
}

/// The image itself, with the look measured on its draft.
fn picture(session: &Session, photo: i64, n: usize) -> DevelopSource {
    let mut source = draft(session, photo, n);
    if let DevelopSource::Raw { token, draft, .. } = &mut source {
        (*token, *draft) = (Some(format!("w:{photo}:{n}")), false);
    }
    source
}

fn stage_source(rig: &Rig, cx: &mut TestAppContext) -> SourceToken {
    rig.darkroom(cx).read_with(cx, |d, cx| d.open.as_ref().unwrap().stage.read(cx).source().clone())
}

fn drawn(rig: &Rig) -> (SourceToken, Value) {
    let job = rig.last_edit_job();
    (job.source.clone(), serde_json::from_str(&job.edit_json).unwrap())
}

/// The draft is on the stage before the picture, and says it is one; sliders moved on it are in
/// the record, drawn on it, and drawn on the picture when that takes its place — with the frame,
/// the zoom and the record as they were. Nothing is saved before the picture is there.
#[gpui_kit::test]
fn the_draft_is_shown_first_and_the_picture_takes_its_place(cx: &mut TestAppContext) {
    let (rig, session) = open("dk-first-picture", None, cx);
    let (photo, n) = (rig.ids[0], session.len() - 1);
    assert_eq!(stage_source(&rig, cx), SourceToken::Preview, "the camera's preview, until the draft");
    show(&rig, cx);

    session.send(&rig, n, draft(&session, photo, n), cx);
    let on_draft = SourceToken::Draft { photo_id: photo, generation: n as u64 };
    assert_eq!(stage_source(&rig, cx), on_draft);
    assert!(stage(&rig, cx).1, "the preview's frame stays until the draft's");
    let (source, edit) = drawn(&rig);
    assert_eq!(source, on_draft);
    assert_eq!((&edit["engine"], &edit["raw"]["rev"], &edit["cameraLook"]), (&json!(3), &json!(new_settings().rev), &json!("1.look")));
    assert_eq!(stage(&rig, cx).2, "RAW · first look · preparing full quality · 1 MP");
    assert_eq!(slider(&rig, cx), Sharpening::Later, "sharpening waits for the picture");
    assert!(rig.present("dk-kelvin", cx), "white balance is the RAW's already");
    assert!(!rig.present("dk-clipping", cx), "the clipping display is the picture's");
    let d = rig.darkroom(cx);
    d.read_with(cx, |d, _| {
        let open = d.open.as_ref().unwrap();
        assert!(open.preparing() && open.on_draft());
        assert_eq!((open.source_token(), open.stage_token()), (None, Some(format!("d:{photo}:{n}").as_str())));
        assert!(d.variant_source().is_none(), "no proof or duel is drawn from a draft");
    });
    show(&rig, cx);

    // A slider, and a zoom, on the draft.
    rig.slide(Control::Tone(ToneKey::Ev), 1.0, cx);
    rig.slide(Control::KelvinTemp, 1000.0, cx);
    show(&rig, cx);
    let (source, edit) = drawn(&rig);
    assert_eq!((source, &edit["tone"]["ev"], &edit["tone"]["wb"]["kelvin"]), (on_draft.clone(), &json!(1), &json!(12000)));
    rig.view(cx).update(cx, |v, _| v.zoom_in_for_test());
    let view = rig.view(cx).read_with(cx, |v, _| v.stage_view());
    assert!(!view.is_fit());
    let before = rig.working(cx);
    let jobs = rig.edit_jobs();
    assert!(jobs.iter().all(|j| j.source != on_draft || !j.clip && j.edit_json.contains("\"engine\":3")), "only the stage's own frames");
    advance(cx, AUTOSAVE_QUIET * 2);
    work(cx);
    assert!(rig.catalog(|c| c.list_versions(photo).unwrap()).is_empty(), "nothing is saved from the draft");

    // The picture lands.
    session.send(&rig, n, picture(&session, photo, n), cx);
    let on_picture = SourceToken::Working { photo_id: photo, generation: n as u64 };
    assert_eq!(stage_source(&rig, cx), on_picture);
    let (held, frame, badge) = stage(&rig, cx);
    assert!(!held && frame && badge.ends_with("engine 3"), "the draft's frame stays until the picture's: {badge}");
    assert_eq!(rig.working(cx), before, "the record is as it was set on the draft");
    assert_eq!(rig.view(cx).read_with(cx, |v, _| v.stage_view()), view, "and so is the view");
    show(&rig, cx);
    let (source, edit) = drawn(&rig);
    assert_eq!((source, &edit["tone"]["ev"], &edit["tone"]["wb"]["kelvin"]), (on_picture, &json!(1), &json!(12000)));
    assert_eq!(slider(&rig, cx), Sharpening::Amount(100));
    assert!(rig.present("dk-clipping", cx));
    advance(cx, AUTOSAVE_QUIET);
    work(cx);
    let saved = saved(&rig);
    assert_eq!((&saved["engine"], &saved["tone"]["ev"], &saved["cameraLook"]), (&json!(3), &json!(1), &json!("1.look")));
    assert_eq!(saved["raw"]["rev"], json!(new_settings().rev));
}

/// **Forced order.** The picture lands before the draft's first frame is drawn (a cache hit):
/// the draft's stage goes on drawing and its frame is shown on the picture's stage until that
/// has its own, so the stage is not empty for as long as the picture's first frame takes. A
/// draft's frame that comes after the picture's is not shown.
#[gpui_kit::test]
fn the_drafts_frame_still_on_its_way_is_shown_until_the_pictures(cx: &mut TestAppContext) {
    for draft_first in [true, false] {
        let (rig, session) = open(if draft_first { "dk-first-standin" } else { "dk-first-standin-late" }, None, cx);
        let (photo, n) = (rig.ids[0], session.len() - 1);
        session.send(&rig, n, draft(&session, photo, n), cx);
        let of_draft = rig.pool.last_batch()[0].clone();
        session.send(&rig, n, picture(&session, photo, n), cx);
        assert_eq!(stage_source(&rig, cx), SourceToken::Working { photo_id: photo, generation: n as u64 });
        assert!(!stage(&rig, cx).1, "nothing drawn yet");
        let of_picture = rig.pool.last_batch()[0].clone();
        assert_ne!(of_draft, of_picture);
        let shown = |cx: &mut TestAppContext| {
            rig.darkroom(cx).read_with(cx, |d, cx| {
                let open = d.open.as_ref().unwrap();
                (open.stage.read(cx).frame().map(|f| f.generation), open.standin.is_some())
            })
        };
        if draft_first {
            rig.pool.finish(&of_draft, Ok(flat_frame(40)));
            cx.run_until_parked();
            assert_eq!(shown(cx), (Some(0), false), "the draft's frame, on the picture's stage");
            rig.pool.finish(&of_picture, Ok(flat_frame(200)));
            cx.run_until_parked();
            assert!(shown(cx).0.is_some_and(|g| g > 0), "then the picture's own");
        } else {
            rig.pool.finish(&of_picture, Ok(flat_frame(200)));
            cx.run_until_parked();
            let own = shown(cx);
            assert!(own.0.is_some_and(|g| g > 0) && !own.1, "the stand-in is let go");
            rig.pool.finish(&of_draft, Ok(flat_frame(40)));
            cx.run_until_parked();
            assert_eq!(shown(cx), own, "a draft's frame after the picture's is dropped");
        }
        assert!(stage(&rig, cx).2.ends_with("engine 3"));
    }
}

/// **Forced order.** A draft that arrives after its picture is dropped; so is one for an open
/// that is no longer the last, and the open's own answer "preparing" when the draft overtook it.
#[gpui_kit::test]
fn a_late_draft_never_takes_the_pictures_place(cx: &mut TestAppContext) {
    let (rig, session) = open("dk-first-late", None, cx);
    let (photo, n) = (rig.ids[0], session.len() - 1);
    session.send(&rig, n, picture(&session, photo, n), cx);
    show(&rig, cx);
    let jobs = rig.edit_jobs().len();
    session.send(&rig, n, draft(&session, photo, n), cx);
    advance(cx, SETTLE * 2);
    assert_eq!(stage_source(&rig, cx), SourceToken::Working { photo_id: photo, generation: n as u64 });
    assert!(stage(&rig, cx).2.ends_with("engine 3"));
    assert_eq!(rig.edit_jobs().len(), jobs, "nothing was asked of the draft");

    // The other way round, on a fresh open: the draft's event before the open's own answer.
    let (rig, session) = open("dk-first-overtaken", None, cx);
    let (photo, n) = (rig.ids[0], session.len() - 1);
    session.send(&rig, n, draft(&session, photo, n), cx);
    rig.darkroom(cx).update(cx, |d, cx| d.on_source_for_test(&DevelopSource::Preview { preparing: true }, cx));
    cx.run_until_parked();
    assert_eq!(stage_source(&rig, cx), SourceToken::Draft { photo_id: photo, generation: n as u64 });
    // A failure does take it: the draft is gone in core by then.
    session.send(&rig, n, DevelopSource::Preview { preparing: false }, cx);
    assert_eq!(stage_source(&rig, cx), SourceToken::Preview);
}

/// A draft for one photo is never another's, and stepping away during the draft leaves nothing
/// of it: the next photo starts on its own preview, a late picture or draft of the first is
/// dropped, and nothing was saved for the photo that was only looked at.
#[gpui_kit::test]
fn a_draft_belongs_to_its_photo_and_its_open(cx: &mut TestAppContext) {
    let rig = rig("dk-first-switch", 2, cx);
    rig.catalog(|c| c.set_setting(chairphoto_core::develop_source::NEW_EDIT_ENGINE_KEY, "3").unwrap());
    let session = Session::default();
    rig.app.wired.shell.update(cx, |s, cx| s.show_library(cx));
    work(cx);
    rig.darkroom(cx).update(cx, |d, _| d.set_develop_calls(session.calls()));
    rig.app.wired.shell.update(cx, |s, cx| s.open_develop(cx));
    work(cx);
    let (a, b, n) = (rig.open_photo(cx).unwrap(), *rig.ids.iter().find(|id| Some(**id) != rig.open_photo(cx)).unwrap(), session.len() - 1);
    let send = |photo_id: i64, n: usize, source: DevelopSource, cx: &mut TestAppContext| {
        let ticket = Some(session.ticket(n));
        rig.app.state.send(CoreEvent::DevelopSource(DevelopSourceEvent { photo_id, job: n as u64, ticket, source }));
        cx.run_until_parked();
    };
    send(b, n, draft(&session, b, n), cx);
    assert_eq!(stage_source(&rig, cx), SourceToken::Preview, "another photo's draft");
    send(a, n, draft(&session, a, n), cx);
    assert_eq!(stage_source(&rig, cx), SourceToken::Draft { photo_id: a, generation: n as u64 });
    show(&rig, cx);

    rig.darkroom(cx).update(cx, |d, cx| d.step_to(b, cx));
    work(cx);
    assert_eq!((rig.open_photo(cx), stage_source(&rig, cx)), (Some(b), SourceToken::Preview));
    let m = session.len() - 1;
    assert!(m > n, "the step asked for the next photo");
    for late in [draft(&session, a, n), picture(&session, a, n)] {
        send(a, n, late.clone(), cx);
        send(b, n, late, cx); // even named for this photo, it answers the open before
        assert_eq!(stage_source(&rig, cx), SourceToken::Preview);
    }
    send(b, m, draft(&session, b, m), cx);
    assert_eq!(stage_source(&rig, cx), SourceToken::Draft { photo_id: b, generation: m as u64 });
    assert!(rig.catalog(|c| c.list_versions(a).unwrap()).is_empty(), "looking at a draft saved nothing");
}

/// Another version of the same develop but for its sharpening is opened while the draft is
/// shown: its RAW is asked for again, and the stage stays on the draft's frame until core
/// answers with the draft under the new open. The camera's preview does not come back.
#[gpui_kit::test]
fn the_preview_does_not_come_back_once_the_draft_was_shown(cx: &mut TestAppContext) {
    let (rig, session) = open("dk-first-parked", Some(&at_40()), cx);
    let (photo, n) = (rig.ids[0], session.len() - 1);
    let other = rig.catalog(|c| {
        let id = c.create_version(photo, "Other").unwrap();
        c.set_version_edit(id, &super::sharpening::record(r#","sharpen":{"amount":70,"method":1}"#)).unwrap();
        id
    });
    session.send(&rig, n, draft(&session, photo, n), cx);
    show(&rig, cx);
    let jobs = rig.edit_jobs().len();
    rig.darkroom(cx).update(cx, |d, cx| d.switch_version(Some(other), cx));
    work(cx);
    let m = session.len() - 1;
    assert!(m > n && session.amount(m) == 70, "the other version's RAW was asked for");
    // The open's own answer was "preparing": nothing new to draw from yet.
    assert_eq!(stage_source(&rig, cx), SourceToken::Draft { photo_id: photo, generation: n as u64 });
    assert!(stage(&rig, cx).1, "the draft's frame stays");
    rig.slide(Control::Tone(ToneKey::Ev), 1.0, cx);
    advance(cx, SETTLE * 2);
    assert!(rig.edit_jobs()[jobs..].iter().all(|j| j.source != SourceToken::Preview), "no frame of the camera's preview");
    assert_eq!(rig.edit_jobs().len(), jobs, "and none from the draft that is gone");
    // The draft again, under the new open.
    session.send(&rig, m, draft(&session, photo, m), cx);
    assert_eq!(stage_source(&rig, cx), SourceToken::Draft { photo_id: photo, generation: m as u64 });
    assert!(stage(&rig, cx).1, "its frame until the new one");
    show(&rig, cx);
    let (source, edit) = drawn(&rig);
    assert_eq!((source, &edit["tone"]["ev"]), (SourceToken::Draft { photo_id: photo, generation: m as u64 }, &json!(1)));
    session.send(&rig, m, picture(&session, photo, m), cx);
    show(&rig, cx);
    assert!(stage(&rig, cx).2.ends_with("engine 3"));
    assert!(rig.edit_jobs().iter().skip(jobs).all(|j| j.source != SourceToken::Preview));
}

/// A saved version on the RAW: its record is drawn on the draft as it is saved but for the
/// sharpening the draft does not have, the slider shows the version's amount, and an edit made
/// meanwhile is saved for the picture, never the draft: the record names the picture's develop.
#[gpui_kit::test]
fn a_saved_version_is_drawn_on_its_draft_and_saved_for_its_picture(cx: &mut TestAppContext) {
    let (rig, session) = open("dk-first-version", Some(&at_40()), cx);
    let (photo, n) = (rig.ids[0], session.len() - 1);
    session.send(&rig, n, draft(&session, photo, n), cx);
    let (source, edit) = drawn(&rig);
    assert_eq!(source, SourceToken::Draft { photo_id: photo, generation: n as u64 });
    assert_eq!((&edit["tone"]["ev"], &edit["engine"]), (&json!(0.5), &json!(3)));
    assert_eq!(slider(&rig, cx), Sharpening::Amount(40));
    show(&rig, cx);
    rig.slide(Control::Tone(ToneKey::Ev), 1.0, cx);
    // Leaving during the draft saves the record, stamped for the picture.
    rig.app.wired.shell.update(cx, |s, cx| s.show_library(cx));
    work(cx);
    let saved = saved(&rig);
    assert_eq!((&saved["tone"]["ev"], &saved["engine"]), (&json!(1), &json!(3)));
    assert_eq!(saved["raw"], json!({"rev": new_settings().rev, "sharpen": {"amount": 40, "method": 1}}), "what the picture is made with");
}

/// Leaving a new edit while only its draft is there: the changed record is saved, stamped for
/// the picture that is being made (engine, settings, the look measured on the draft) exactly as
/// it is when the picture is there first; nothing in it says draft. Unchanged, nothing is saved.
#[gpui_kit::test]
fn leaving_a_new_edit_during_the_draft_saves_it_for_the_picture(cx: &mut TestAppContext) {
    let record_after = |tag: &str, land: bool, change: bool, cx: &mut TestAppContext| -> Option<Value> {
        let (rig, session) = open(tag, None, cx);
        let (photo, n) = (rig.ids[0], session.len() - 1);
        session.send(&rig, n, draft(&session, photo, n), cx);
        show(&rig, cx);
        if land {
            session.send(&rig, n, picture(&session, photo, n), cx);
            show(&rig, cx);
        }
        if change {
            rig.slide(Control::Tone(ToneKey::Ev), 1.0, cx);
            rig.slide(Control::KelvinTemp, 1000.0, cx);
        }
        rig.app.wired.shell.update(cx, |s, cx| s.show_library(cx));
        work(cx);
        let versions = rig.catalog(|c| c.list_versions(photo).unwrap());
        versions.first().map(|v| serde_json::from_str(&v.edit_json).unwrap())
    };
    let on_draft = record_after("dk-first-leave", false, true, cx).expect("the change is saved");
    assert_eq!((&on_draft["engine"], &on_draft["raw"]["rev"], &on_draft["cameraLook"]), (&json!(3), &json!(new_settings().rev), &json!("1.look")));
    assert_eq!((&on_draft["tone"]["ev"], &on_draft["tone"]["wb"]["kelvin"]), (&json!(1), &json!(12000)));
    assert!(!on_draft.to_string().contains("draft"));
    assert_eq!(Some(on_draft), record_after("dk-first-leave-landed", true, true, cx), "as when the picture was there");
    assert_eq!(record_after("dk-first-leave-untouched", false, false, cx), None);
}

/// The develop session is told which photos lie further along the filmstrip, in the direction
/// the person is stepping, so that their first pictures are made ready (`filmstrip::around`).
#[gpui_kit::test]
fn the_session_is_told_which_photos_lie_ahead(cx: &mut TestAppContext) {
    use chairphoto_core::app::editing::Around;
    let rig = rig("dk-first-ahead", 12, cx);
    let asked: Arc<std::sync::Mutex<Vec<(i64, Around)>>> = Default::default();
    let log = asked.clone();
    let calls = super::super::session::DevelopCalls {
        open: Arc::new(move |_, _, _, photo, _, around| {
            log.lock().unwrap().push((photo, around.clone()));
            Ok(DevelopSource::Preview { preparing: true })
        }),
        close: Arc::new(|_, _| Ok(())),
    };
    rig.app.wired.shell.update(cx, |s, cx| s.show_library(cx));
    work(cx);
    rig.darkroom(cx).update(cx, |d, _| d.set_develop_calls(calls));
    rig.app.wired.shell.update(cx, |s, cx| s.open_develop(cx));
    work(cx);
    let ids = rig.app.wired.shell.read_with(cx, |s, _| s.library.photo_ids());
    let last = |cx: &mut TestAppContext| {
        work(cx);
        asked.lock().unwrap().last().cloned().unwrap()
    };
    let at = ids.iter().position(|id| Some(*id) == rig.open_photo(cx)).unwrap();
    assert_eq!(at, 0, "the rig opens the first photo");
    assert_eq!(last(cx), (ids[0], Around { neighbours: vec![ids[1]], ahead: ids[2..9].to_vec() }));
    rig.darkroom(cx).update(cx, |d, cx| d.step_to(ids[6], cx));
    assert_eq!(last(cx), (ids[6], Around { neighbours: vec![ids[7], ids[5]], ahead: [&ids[8..12], &ids[4..5]].concat() }));
    rig.darkroom(cx).update(cx, |d, cx| d.step_to(ids[5], cx));
    let back: Vec<i64> = ids[..4].iter().rev().copied().chain([ids[7]]).collect();
    assert_eq!(last(cx), (ids[5], Around { neighbours: vec![ids[6], ids[4]], ahead: back }));
}

// ── What an edit started on a draft is stamped with ─────────────────────────

/// The draft of open `n`, announced under open `m` as core did before it announced a draft with
/// the settings asked for: with those of the record the draft was made for.
fn draft_made_for(session: &Session, photo: i64, n: usize, m: usize) -> DevelopSource {
    let mut source = draft(session, photo, n);
    if let DevelopSource::Raw { token, .. } = &mut source {
        *token = Some(format!("d:{photo}:{m}"));
    }
    source
}

fn sharpening_saved(rig: &Rig, name_is_v: bool) -> Value {
    let versions = rig.catalog(|c| c.list_versions(rig.ids[0]).unwrap());
    let version = versions.iter().find(|v| (v.name == "V") == name_is_v).expect("the version");
    serde_json::from_str::<Value>(&version.edit_json).unwrap()["raw"]["sharpen"]["amount"].clone()
}

/// A version sharpened at 40 is on its draft; the Original is picked and a slider moved, and
/// the Darkroom is left before the picture is there. The draft serves both (no draft is
/// sharpened), but the new edit is its own: saved with the automatic amount, not the 40 of the
/// version the draft was made for — even when the draft is announced with that version's.
#[gpui_kit::test]
fn a_new_edit_on_another_versions_draft_gets_its_own_sharpening(cx: &mut TestAppContext) {
    let (rig, session) = open("dk-first-own-amount", Some(&at_40()), cx);
    let (photo, n) = (rig.ids[0], session.len() - 1);
    session.send(&rig, n, draft(&session, photo, n), cx);
    show(&rig, cx);
    rig.darkroom(cx).update(cx, |d, cx| d.switch_version(None, cx));
    work(cx);
    let m = session.len() - 1;
    assert!(m > n, "the Original's RAW was asked for");
    session.send(&rig, m, draft_made_for(&session, photo, n, m), cx);
    show(&rig, cx);
    assert_eq!(slider(&rig, cx), Sharpening::Later);
    rig.slide(Control::Tone(ToneKey::Ev), 1.0, cx);
    rig.app.wired.shell.update(cx, |s, cx| s.show_library(cx));
    work(cx);
    assert_eq!(sharpening_saved(&rig, false), json!(100), "the new edit took the other version's amount");
    assert_eq!(sharpening_saved(&rig, true), json!(40), "the version keeps its own");
}

/// Reset on a version's draft, then leaving: the version starts again as a new edit does, with
/// the automatic amount, as a Reset on its picture gives it.
#[gpui_kit::test]
fn a_reset_on_the_draft_is_saved_with_the_automatic_amount(cx: &mut TestAppContext) {
    let (rig, session) = open("dk-first-reset", Some(&at_40()), cx);
    let (photo, n) = (rig.ids[0], session.len() - 1);
    session.send(&rig, n, draft(&session, photo, n), cx);
    show(&rig, cx);
    rig.darkroom(cx).update(cx, |d, cx| d.reset(cx));
    work(cx);
    // Core answers a re-open, if there was one, with the draft it has.
    for m in n + 1..session.len() {
        session.send(&rig, m, draft_made_for(&session, photo, n, m), cx);
    }
    rig.app.wired.shell.update(cx, |s, cx| s.show_library(cx));
    work(cx);
    let saved = saved(&rig);
    assert_eq!(saved["tone"]["ev"], Value::Null, "{saved}");
    assert_eq!(sharpening_saved(&rig, true), json!(100), "{saved}");
}

/// **Forced.** The RAW is asked for again under the draft (another version of the same develop)
/// and that open fails. The stage does not stay frozen on the draft's frame: the failure is
/// said, and the sliders draw again.
#[gpui_kit::test]
fn a_reopen_that_fails_under_the_draft_does_not_freeze_the_stage(cx: &mut TestAppContext) {
    let (rig, session) = open("dk-first-parked-fails", Some(&at_40()), cx);
    let (photo, n) = (rig.ids[0], session.len() - 1);
    let other = rig.catalog(|c| {
        let id = c.create_version(photo, "Other").unwrap();
        c.set_version_edit(id, &super::sharpening::record(r#","sharpen":{"amount":70,"method":1}"#)).unwrap();
        id
    });
    session.send(&rig, n, draft(&session, photo, n), cx);
    show(&rig, cx);
    let inner = session.calls();
    let failing = super::super::session::DevelopCalls {
        open: Arc::new(move |state, ticket, from, photo, shown, around| {
            (inner.open)(state, ticket, from, photo, shown, around)?;
            Err("no reachable copy of the photo".into())
        }),
        close: Arc::new(|_, _| Ok(())),
    };
    rig.darkroom(cx).update(cx, |d, _| d.set_develop_calls(failing));
    rig.darkroom(cx).update(cx, |d, cx| d.switch_version(Some(other), cx));
    work(cx);
    assert!(session.len() - 1 > n, "the other version's RAW was asked for");
    assert_eq!(stage_source(&rig, cx), SourceToken::Preview, "the draft is gone with the open that failed");
    let jobs = rig.edit_jobs().len();
    rig.slide(Control::Tone(ToneKey::Ev), 1.0, cx);
    advance(cx, SETTLE * 2);
    show(&rig, cx);
    assert!(rig.edit_jobs().len() > jobs, "the stage was left frozen");
    assert_eq!(drawn(&rig).1["tone"]["ev"], json!(1));
}

// ── The stage before its first frame ────────────────────────────────────────

/// Until the stage has a frame it shows the photo's thumbnail, which the filmstrip has, in the
/// frame's place; the first frame takes its place.
#[gpui_kit::test]
fn the_thumbnail_stands_on_the_stage_until_the_first_frame(cx: &mut TestAppContext) {
    let (rig, _session) = open("dk-first-placeholder", None, cx);
    let photo = rig.ids[0];
    cx.run_until_parked();
    assert!(!rig.present("dk-frame", cx) && !rig.present("dk-placeholder", cx), "nothing to show yet");
    rig.pool.finish(&JobKey::photo(photo, ImageKind::Thumb), Ok(pixels(6, 4)));
    cx.run_until_parked();
    assert!(rig.present("dk-placeholder", cx), "the thumbnail was there and the stage stayed empty");
    show(&rig, cx);
    assert!(rig.present("dk-frame", cx) && !rig.present("dk-placeholder", cx));
}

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

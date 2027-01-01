//! "Upgrade" and "Delete old versions" (docs/editing.md "Upgrading a version"): the upgrade is a
//! copy on the newest engine, made once the photo's own start on it is known; only the second
//! button deletes, only what was copied, and only after a yes.

use super::sharpening::{open, Session};
use super::*;
use chairphoto_core::develop::engine3::NEW_REVISION;

const OLD: u32 = chairphoto_core::develop::engine3::NEW_REVISION - 1;

fn old_record() -> String {
    json!({"engine": 3, "raw": {"rev": OLD, "sharpen": {"amount": 40, "method": 1}}, "display": "camera.3", "cameraLook": "old", "tone": {"ev": 0.5}}).to_string()
}

fn copy_name() -> String {
    format!("V (engine 3.{NEW_REVISION})")
}

/// Image `n`, with the look a new edit gets.
fn image(session: &Session, rig: &Rig, n: usize, a_draft: bool) -> DevelopSource {
    let mut source = session.source(rig.ids[0], n);
    if let DevelopSource::Raw { camera_look, draft, token, .. } = &mut source {
        *camera_look = Some("new".into());
        if a_draft {
            (*draft, *token) = (true, Some(format!("d:{}:{n}", rig.ids[0])));
        }
    }
    source
}

/// On a version of the older revision, its picture there.
fn on_old(tag: &str, cx: &mut TestAppContext) -> (Rig, Session, i64) {
    let (rig, session) = open(tag, Some(&old_record()), cx);
    let old = rig.versions()[0].id;
    rig.darkroom(cx).update(cx, |d, cx| d.switch_version(Some(old), cx));
    work(cx);
    session.land(&rig, session.len() - 1, cx);
    (rig, session, old)
}

fn click(rig: &Rig, id: &'static str, cx: &mut TestAppContext) {
    cx.update_window(rig.app.window(), |_, window, cx| window.click(id, cx)).unwrap();
    work(cx);
}

fn names(rig: &Rig) -> Vec<String> {
    rig.versions().into_iter().map(|v| v.name).collect()
}

/// Upgraded through the button, on the draft of a new edit's picture.
fn upgrade(rig: &Rig, session: &Session, cx: &mut TestAppContext) {
    assert!(rig.present("dk-upgrade", cx));
    click(rig, "dk-upgrade", cx);
    let n = session.len() - 1;
    session.send(rig, n, image(session, rig, n, true), cx);
    work(cx);
}

#[gpui_kit::test]
fn upgrading_copies_the_settings_and_leaves_the_old_version(cx: &mut TestAppContext) {
    let (rig, session, old) = on_old("dk-upgrade", cx);
    assert!(!rig.present("dk-delete-old", cx), "nothing was upgraded");
    click(&rig, "dk-upgrade", cx);
    assert!(rig.present("dk-upgrading", cx) && !rig.present("dk-upgrade", cx));
    assert_eq!(names(&rig), ["V"], "not before the newest engine has seen the photo");
    rig.slide(Control::Tone(ToneKey::Ev), 2.0, cx);
    assert_eq!(rig.working(cx), json!({}), "a change meanwhile is refused");

    let n = session.len() - 1;
    session.send(&rig, n, image(&session, &rig, n, true), cx);
    work(cx);
    assert_eq!(names(&rig), ["V".to_string(), copy_name()]);
    let copy = rig.versions()[1].id;
    let want = json!({"engine": 3, "raw": {"rev": NEW_REVISION, "sharpen": {"amount": 40, "method": 1}}, "display": "camera.3", "cameraLook": "new", "tone": {"ev": 0.5}});
    assert_eq!((rig.saved(copy), rig.working(cx), rig.version_id(cx)), (want.clone(), want, Some(copy)));
    assert_eq!(rig.saved(old).to_string(), serde_json::from_str::<Value>(&old_record()).unwrap().to_string());
    assert!(!rig.present("dk-upgrade", cx), "it is the newest");
    // The picture itself goes on to be made; the copy can be edited.
    session.land(&rig, session.len() - 1, cx);
    rig.slide(Control::Tone(ToneKey::Ev), 1.0, cx);
    advance(cx, AUTOSAVE_QUIET);
    work(cx);
    assert_eq!((&rig.saved(copy)["tone"]["ev"], &rig.saved(old)["tone"]["ev"]), (&json!(1), &json!(0.5)));
}

/// Another version chosen, or the photo left, while it is prepared: nothing is written.
#[gpui_kit::test]
fn an_upgrade_that_is_left_writes_nothing(cx: &mut TestAppContext) {
    for leave in [false, true] {
        let (rig, session, old) = on_old(if leave { "dk-upgrade-leave" } else { "dk-upgrade-switch" }, cx);
        click(&rig, "dk-upgrade", cx);
        let n = session.len() - 1;
        if leave {
            rig.app.wired.shell.update(cx, |s, cx| s.show_library(cx));
        } else {
            rig.darkroom(cx).update(cx, |d, cx| d.switch_version(Some(old), cx));
        }
        work(cx);
        session.send(&rig, n, image(&session, &rig, n, false), cx);
        advance(cx, AUTOSAVE_QUIET);
        work(cx);
        assert_eq!(names(&rig), ["V"]);
        if !leave {
            assert_eq!(rig.version_id(cx), Some(old));
            assert!(rig.darkroom(cx).read_with(cx, |d, _| d.open.as_ref().unwrap().editable()));
        }
    }
}

/// A file that the newest engine cannot take: the version is shown again, and the reason.
#[gpui_kit::test]
fn an_upgrade_that_cannot_be_done_goes_back(cx: &mut TestAppContext) {
    let (rig, session, old) = on_old("dk-upgrade-fails", cx);
    click(&rig, "dk-upgrade", cx);
    let n = session.len() - 1;
    let mut two = image(&session, &rig, n, false);
    if let DevelopSource::Raw { engine, raw_settings, engine_note, .. } = &mut two {
        (*engine, *raw_settings, *engine_note) = (2, None, Some("no colour filter".into()));
    }
    session.send(&rig, n, two, cx);
    work(cx);
    assert_eq!((names(&rig), rig.version_id(cx)), (vec!["V".to_string()], Some(old)));
    let error = rig.darkroom(cx).read_with(cx, |d, _| d.error.clone());
    assert_eq!(error.as_deref(), Some("Could not upgrade this version: no colour filter"));
}

/// Nothing goes before "Delete", and then only the version that was copied; the stage moves to
/// the copy when it showed the one deleted.
#[gpui_kit::test]
fn old_versions_go_only_after_a_yes(cx: &mut TestAppContext) {
    let (rig, session, old) = on_old("dk-delete-old", cx);
    let other = rig.catalog(|c| c.create_version_with(rig.ids[0], "Other", &old_record(), chairphoto_core::catalog::NewVersion::Aside).unwrap());
    upgrade(&rig, &session, cx);
    assert_eq!(names(&rig), ["V".to_string(), "Other".into(), copy_name()]);
    let copy = rig.versions()[2].id;
    rig.darkroom(cx).update(cx, |d, cx| d.switch_version(Some(old), cx));
    work(cx);

    click(&rig, "dk-delete-old", cx);
    let asked = rig.darkroom(cx).read_with(cx, |d, _| d.open.as_ref().unwrap().delete_asked.clone()).unwrap();
    assert_eq!((asked.ids, asked.names), (vec![old], vec!["V".to_string()]), "never the one without a copy");
    click(&rig, "dk-delete-no", cx);
    assert!(!rig.present("dk-delete-ask", cx));
    assert_eq!(rig.versions().len(), 3);

    click(&rig, "dk-delete-old", cx);
    click(&rig, "dk-delete-yes", cx);
    assert_eq!(rig.versions().iter().map(|v| v.id).collect::<Vec<_>>(), [other, copy]);
    assert_eq!(rig.version_id(cx), Some(copy));
    assert!(!rig.present("dk-delete-old", cx) && !rig.present("dk-delete-ask", cx));
    assert!(rig.darkroom(cx).read_with(cx, |d, _| d.open.as_ref().unwrap().editable() && d.error.is_none()));
}

/// The versions changed behind the question: nothing is deleted.
#[gpui_kit::test]
fn a_yes_to_versions_that_changed_deletes_nothing(cx: &mut TestAppContext) {
    let (rig, session, _) = on_old("dk-delete-changed", cx);
    upgrade(&rig, &session, cx);
    click(&rig, "dk-delete-old", cx);
    let copy = rig.versions()[1].id;
    rig.catalog(|c| c.delete_version(copy).unwrap());
    rig.darkroom(cx).update(cx, |d, cx| {
        d.switch_version(None, cx); // reads the versions again
        d.delete_old_versions(cx);
    });
    work(cx);
    assert_eq!(names(&rig), ["V"]);
    assert!(rig.darkroom(cx).read_with(cx, |d, _| d.error.clone()).unwrap().contains("Nothing was deleted"));
}

/// The Original after a version of an older revision: a new edit is never made on that one.
#[gpui_kit::test]
fn a_new_edit_after_an_old_version_is_on_the_newest_revision(cx: &mut TestAppContext) {
    let old = json!({"engine": 3, "raw": {"rev": OLD, "sharpen": {"amount": 100, "method": 1}}, "display": "camera.2"}).to_string();
    let (rig, session) = open("dk-new-after-old", Some(&old), cx);
    let d = rig.darkroom(cx);
    let id = rig.versions()[0].id;
    d.update(cx, |d, cx| d.switch_version(Some(id), cx));
    work(cx);
    session.land(&rig, session.len() - 1, cx);
    d.update(cx, |d, cx| d.switch_version(None, cx));
    work(cx);
    session.land(&rig, session.len() - 1, cx);
    rig.slide(Control::Tone(ToneKey::Ev), 1.0, cx);
    advance(cx, AUTOSAVE_QUIET);
    work(cx);
    assert_eq!(rig.saved(rig.versions()[1].id)["raw"]["rev"], json!(NEW_REVISION));
}

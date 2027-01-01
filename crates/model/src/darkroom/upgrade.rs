//! Moving a version to the newest RAW engine, and clearing out the versions that were moved
//! (docs/editing.md "Upgrading a version"). A version is never moved in place: the upgrade is
//! a copy, and only the user deletes the old one.

use crate::editing::{is_burst, is_linear, sharpening, Field, RawStamp, VersionEdit, CAMERA_LOOK_DISPLAY, DEFAULT_LINEAR_DISPLAY, ENGINE_RAWDEV, FRAME_V1};
use chairphoto_core::catalog::PhotoVersion;
use serde_json::Value;

/// The engine revision a record was made with: 0 for an engine before engine 3, 1 for an
/// engine-3 record that names none.
fn revision(record: &VersionEdit) -> u64 {
    if record.engine.value() != Some(&ENGINE_RAWDEV) {
        return 0;
    }
    record.raw.value().and_then(|r| r.get("rev")?.as_u64()).unwrap_or(1)
}

/// Whether `record` can be copied onto the engine's revision `newest`: it renders from the RAW by
/// an older one. Not a merged burst, whose picture is made of several files, nor an engine-1
/// version, whose sliders mean something else ("Develop with the new engine").
pub fn upgradable(record: &VersionEdit, newest: u32) -> bool {
    is_linear(record) && !is_burst(record) && revision(record) < newest.into()
}

/// Whether `stamp` is a new edit's on revision `newest` of this photo alone.
pub fn stamps_newest(stamp: &RawStamp, newest: u32) -> bool {
    let raw = stamp.raw.value();
    stamp.engine == ENGINE_RAWDEV && !stamp.is_burst() && raw.and_then(|r| r.get("rev")?.as_u64()) == Some(newest.into())
}

/// Whether `record`'s crop is on a frame that the newest engine does not have (engine 2's first
/// one), so that the same numbers would cut elsewhere.
pub fn loses_framing(record: &VersionEdit) -> bool {
    let frame = record.frame.value().copied().unwrap_or(FRAME_V1);
    revision(record) == 0 && frame == FRAME_V1 && (record.crop.value().is_some() || record.perspective.value().is_some())
}

/// `record` on the engine and for the look that `stamp`, a new edit's, names. Everything the user
/// set stays, its noise reduction and amount of sharpening too. The camera's look is the stamp's:
/// it was measured against the engine's own colours. Framing that [`loses_framing`] is left out.
pub fn upgraded(record: &VersionEdit, stamp: &RawStamp) -> VersionEdit {
    let mut stamp = stamp.clone();
    if let Some(percent) = sharpening(record) {
        stamp = stamp.with_sharpening(percent);
    }
    if let (Some(denoise), Field::Set(Value::Object(raw))) = (record.raw.value().and_then(|r| r.get("denoise")), &mut stamp.raw) {
        raw.insert("denoise".into(), denoise.clone());
    }
    let mut next = VersionEdit { engine: Field::Absent, raw: Field::Absent, frame: Field::Absent, ..record.clone() };
    if loses_framing(record) {
        (next.crop, next.perspective) = (Field::Absent, Field::Absent);
    }
    // The transforms that start from the camera are measured anew; one the user chose stays.
    if next.display.value().is_none_or(|d| d == DEFAULT_LINEAR_DISPLAY || d == CAMERA_LOOK_DISPLAY) {
        (next.display, next.camera_ev, next.camera_look) = (Field::Absent, Field::Absent, Field::Absent);
    }
    crate::editing::as_linear_record(&next, &stamp)
}

/// What an upgraded copy's name ends on.
fn mark(newest: u32) -> String {
    format!(" (engine 3.{newest})")
}

/// The name of `name`'s copy on revision `newest`; an earlier upgrade's mark is replaced.
pub fn upgraded_name(name: &str, newest: u32) -> String {
    let base = name.rsplit_once(" (engine 3.").filter(|(_, end)| end.strip_suffix(')').is_some_and(|n| n.parse::<u32>().is_ok()));
    format!("{}{}", base.map_or(name, |(base, _)| base), mark(newest))
}

/// The versions of a photo that were upgraded, each with its copy: the old one could be upgraded,
/// and a version on the newest engine has the name its copy gets. One whose copy was renamed is
/// not found, nor are two old ones of one name: nothing is offered for deletion on a guess.
pub fn superseded(versions: &[PhotoVersion], newest: u32) -> Vec<(&PhotoVersion, &PhotoVersion)> {
    let read = |v: &PhotoVersion| crate::editing::parse_edit(Some(&v.edit_json));
    let old: Vec<_> = versions.iter().filter(|v| upgradable(&read(v), newest)).collect();
    old.iter()
        .filter(|o| old.iter().filter(|v| v.name == o.name).count() == 1)
        .filter_map(|o| {
            let name = upgraded_name(&o.name, newest);
            let copy = versions.iter().find(|v| v.name == name && revision(&read(v)) == u64::from(newest))?;
            Some((*o, copy))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editing::parse_edit;
    use serde_json::json;

    fn rec(v: Value) -> VersionEdit {
        parse_edit(Some(&v.to_string()))
    }

    fn stamp() -> RawStamp {
        let raw = Field::Set(json!({"rev": 11, "sharpen": {"amount": 100, "method": 1}}));
        RawStamp { engine: 3.0, raw, camera_ev: 0.0, camera_look: Some("new".into()) }
    }

    fn json_of(e: &VersionEdit) -> Value {
        serde_json::from_str(&e.to_json()).unwrap()
    }

    #[test]
    fn an_older_revision_keeps_every_setting_and_gets_the_new_look() {
        let old = rec(json!({
            "engine": 3, "raw": {"rev": 10, "denoise": 0.5, "sharpen": {"amount": 40, "method": 1}}, "display": "camera.3", "cameraLook": "old",
            "tone": {"ev": 0.5}, "crop": {"x": 0.1, "y": 0.1, "w": 0.8, "h": 0.8}, "fade": 0.2, "lens": {"distortion": true}, "future": 1
        }));
        let mut want = json_of(&old);
        want["raw"] = json!({"rev": 11, "denoise": 0.5, "sharpen": {"amount": 40, "method": 1}});
        want["cameraLook"] = json!("new");
        assert!(!loses_framing(&old));
        assert_eq!(json_of(&upgraded(&old, &stamp())), want);
        // Saved without sharpening, it stays without.
        let off = rec(json!({"engine": 3, "raw": {"rev": 10}, "display": "srgb"}));
        assert_eq!(json_of(&upgraded(&off, &stamp())), json!({"engine": 3, "raw": {"rev": 11}, "display": "srgb"}), "a chosen transform stays");
    }

    #[test]
    fn engine_2_moves_with_its_settings_and_its_crop_only_on_the_same_frame() {
        let mut old = json!({"engine": 2, "frame": 2, "display": "camera.2", "cameraEv": -0.5, "tone": {"ev": 1}, "straighten": 2, "crop": {"x": 0.1, "y": 0.1, "w": 0.8, "h": 0.8}});
        let mut want = json!({"engine": 3, "raw": stamp().raw.value().unwrap(), "display": "camera.3", "cameraLook": "new", "tone": {"ev": 1}, "straighten": 2, "crop": old["crop"]});
        assert_eq!(json_of(&upgraded(&rec(old.clone()), &stamp())), want);
        old.as_object_mut().unwrap().remove("frame");
        want.as_object_mut().unwrap().remove("crop");
        assert!(loses_framing(&rec(old.clone())));
        assert_eq!(json_of(&upgraded(&rec(old), &stamp())), want);
    }

    #[test]
    fn only_older_versions_on_the_raw_of_one_photo_are_offered() {
        for old in [json!({"engine": 2}), json!({"engine": 3}), json!({"engine": 3, "raw": {"rev": 10}})] {
            assert!(upgradable(&rec(old.clone()), 11), "{old}");
        }
        let burst = json!({"engine": 3, "raw": {"rev": 10, "burst": []}});
        for no in [json!({}), json!({"tone": {"ev": 1}}), json!({"engine": 3, "raw": {"rev": 11}}), json!({"engine": 3, "raw": {"rev": 12}}), burst] {
            assert!(!upgradable(&rec(no.clone()), 11), "{no}");
        }
        assert!(stamps_newest(&stamp(), 11) && !stamps_newest(&stamp(), 12) && !stamps_newest(&RawStamp::engine2(0.0), 11));
    }

    #[test]
    fn a_copy_is_named_after_its_original_however_often_it_moves() {
        assert_eq!(upgraded_name("Mine", 11), "Mine (engine 3.11)");
        assert_eq!(upgraded_name("Mine (engine 3.11)", 12), "Mine (engine 3.12)");
        assert_eq!(upgraded_name("Mine (engine 3.x)", 12), "Mine (engine 3.x) (engine 3.12)");
    }

    #[test]
    fn only_an_old_version_whose_copy_is_there_may_go() {
        let v = |id, name: &str, rev: u32| PhotoVersion { id, photo_id: 1, name: name.into(), edit_json: json!({"engine": 3, "raw": {"rev": rev}}).to_string(), position: id };
        let ids = |versions: &[PhotoVersion]| superseded(versions, 12).iter().map(|(o, c)| (o.id, c.id)).collect::<Vec<_>>();
        let copy = v(9, "Mine (engine 3.12)", 12);
        // Both steps of a version moved twice; not one that was never moved.
        assert_eq!(ids(&[v(1, "Mine", 10), v(2, "Mine (engine 3.11)", 11), v(3, "Other", 10), copy.clone()]), [(1, 9), (2, 9)]);
        assert_eq!(ids(&[v(1, "Mine", 10)]), [], "no copy");
        assert_eq!(ids(&[v(1, "Mine", 10), v(2, "Mine", 10), copy.clone()]), [], "nobody knows which was copied");
        assert_eq!(ids(&[v(1, "Mine", 10), PhotoVersion { name: "Renamed".into(), ..copy }]), []);
        assert_eq!(ids(&[v(1, "Mine", 10), v(2, "Mine (engine 3.12)", 11)]), [], "a name alone is no copy");
    }
}

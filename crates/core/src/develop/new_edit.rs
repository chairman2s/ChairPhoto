//! The record a new edit starts with, for what makes one outside the Darkroom: a merged burst and
//! the export of an unedited RAW. It is what the Darkroom stamps
//! (`chairphoto_model::editing::RawStamp`).

use super::{look, session};
use crate::plugins::edit::{MadeBy, WorkingImage};
use std::path::Path;

/// The record of a new edit of the photo at `path`, drawn from `image`. `learned`: its camera's
/// look, if there is one. What the Darkroom already measured on the image is not measured again.
pub(crate) fn record(path: &Path, image: &WorkingImage, learned: Option<&str>) -> String {
    let (ev, camera_look) = match (image.camera_ev, &image.camera_look) {
        (None, None) => session::camera_match(path, image, learned),
        (ev, look) => (ev, look.clone()),
    };
    let mut record = match &image.made_by {
        MadeBy::Engine2 { .. } => serde_json::json!({ "engine": 2, "frame": 2 }),
        // A draft never gets here; it carries the settings of the image it stands in for.
        MadeBy::Engine3 { settings, .. } | MadeBy::Draft { settings } => serde_json::json!({ "engine": 3, "raw": settings }),
    };
    match camera_look.filter(|l| look::unpack(l).is_ok()) {
        Some(l) => {
            record["display"] = "camera.3".into();
            record["cameraLook"] = l.into();
        }
        None => {
            record["display"] = "camera.2".into();
            if let Some(ev) = ev.filter(|ev| *ev != 0.0) {
                record["cameraEv"] = ev.into();
            }
        }
    }
    record.to_string()
}

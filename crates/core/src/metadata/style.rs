//! Which photos' own JPEGs show the camera's ordinary rendering: no in-camera tone mapping,
//! no creative or black-and-white style. Only those may teach a camera's look
//! (`app::camera_looks`): the others were rendered for one scene or one mood.
//!
//! Strict on purpose. An "Auto" tone mapping counts as tone mapping, because the file does not
//! say how much of it the scene got, and a style is ordinary only if it is a maker's standard,
//! neutral or automatic one.

use super::light::{run_killable, Ran};
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicBool;

/// Named with their maker's group: other makers use the same names for other things.
const TONE_MAPPING: &[&str] = &[
    "Sony:DynamicRangeOptimizer", "Sony:HDR", "Sony:AutoHDR",
    "Canon:AutoLightingOptimizer", "Canon:HighlightTonePriority", "Canon:HDR",
    "Nikon:ActiveD-Lighting", "Nikon:HDR",
    "FujiFilm:DevelopmentDynamicRange", "FujiFilm:AutoDynamicRange", "FujiFilm:DynamicRange",
    "Panasonic:IntelligentD-Range", "Panasonic:HDR",
    "Olympus:Gradation",
    "Pentax:DynamicRangeExpansion", "Pentax:ShadowCorrection", "Pentax:HDR",
];
const STYLE: &[&str] = &[
    "Sony:CreativeStyle", "Sony:PictureEffect", "Sony:PictureProfile",
    "Canon:PictureStyle",
    "Nikon:PictureControlName",
    "FujiFilm:FilmMode", "FujiFilm:Saturation",
    "Panasonic:PhotoStyle", "Panasonic:ColorEffect",
    "Olympus:PictureMode", "Olympus:ArtFilter",
    "Pentax:ImageTone",
];

/// Those of `paths` whose tags say the JPEG is an ordinary one. A tag the file lacks says
/// nothing against it. `None` when exiftool cannot be run or `abort` was set.
pub fn ordinary(paths: &[PathBuf], abort: &AtomicBool) -> Option<HashSet<PathBuf>> {
    if paths.is_empty() {
        return Some(HashSet::new());
    }
    let mut cmd = Command::new("exiftool");
    cmd.args(["-j", "-G"]).args(TONE_MAPPING.iter().chain(STYLE).map(|t| format!("-{t}"))).arg("--").args(paths);
    let Ran::Done(out) = run_killable(&mut cmd, abort) else { return None };
    let read: Vec<serde_json::Map<String, Value>> = serde_json::from_slice(&out).ok()?;
    let good = read.iter().filter(|tags| is_ordinary(tags));
    Some(good.filter_map(|tags| Some(PathBuf::from(tags.get("SourceFile")?.as_str()?))).collect())
}

fn is_ordinary(tags: &serde_json::Map<String, Value>) -> bool {
    tags.iter().all(|(key, value)| {
        // "MakerNotes:PictureStyle", or without the group.
        let tag = key.rsplit(':').next().unwrap_or(key);
        let value = match value {
            Value::String(s) => s.trim().to_lowercase(),
            other => other.to_string(),
        };
        let named = |list: &[&str]| list.iter().any(|t| t.rsplit(':').next() == Some(tag));
        if named(TONE_MAPPING) {
            untouched_tones(tag, &value)
        } else {
            !named(STYLE) || ordinary_style(&value)
        }
    })
}

fn untouched_tones(tag: &str, value: &str) -> bool {
    let is = |list: &[&str]| list.iter().any(|v| value.starts_with(v));
    match tag {
        "DevelopmentDynamicRange" | "AutoDynamicRange" => value.trim_end_matches('%') == "100",
        "DynamicRange" => is(&["standard"]),
        "Gradation" => is(&["normal"]),
        _ => is(&["off", "disable", "n/a", "none"]) || value == "0",
    }
}

fn ordinary_style(value: &str) -> bool {
    const PLAIN: &[&str] = &["standard", "auto", "neutral", "natural", "provia", "normal", "faithful"];
    const NOT: &[&str] = &["b&w", "mono", "acros", "sepia", "pro neg", "user def"];
    if NOT.iter().any(|n| value.contains(n)) {
        return false;
    }
    value.starts_with("off") || value == "none" || value == "n/a" || value == "0" || PLAIN.iter().any(|p| value.contains(p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn check(tags: Value) -> bool {
        is_ordinary(tags.as_object().unwrap())
    }

    /// Values as exiftool prints them for real files of each maker.
    #[test]
    fn only_a_makers_ordinary_rendering_passes() {
        for good in [
            json!({"SourceFile": "a", "MakerNotes:DynamicRangeOptimizer": "Off", "MakerNotes:CreativeStyle": "Standard", "MakerNotes:PictureEffect": "Off",
                   "MakerNotes:HDR": "Off; Uncorrected image", "MakerNotes:PictureProfile": "Gamma Still - Standard/Neutral (PP2)"}),
            json!({"MakerNotes:AutoLightingOptimizer": "Off", "MakerNotes:HighlightTonePriority": "Off", "MakerNotes:PictureStyle": "Auto"}),
            json!({"MakerNotes:ActiveD-Lighting": "Off", "MakerNotes:PictureControlName": "STANDARD"}),
            json!({"MakerNotes:DevelopmentDynamicRange": 100, "MakerNotes:DynamicRange": "Standard", "MakerNotes:FilmMode": "F0/Standard (Provia)", "MakerNotes:Saturation": "0 (normal)"}),
            json!({"MakerNotes:Gradation": "Normal; User-Selected", "MakerNotes:PictureMode": "Natural; 2", "MakerNotes:ArtFilter": "Off; 0; 0; 0"}),
            json!({"SourceFile": "no maker notes"}),
        ] {
            assert!(check(good.clone()), "{good}");
        }
        for (tag, value) in [
            ("DynamicRangeOptimizer", json!("Auto")),
            ("DynamicRangeOptimizer", json!("Advanced Lv3")),
            ("CreativeStyle", json!("Vivid")),
            ("CreativeStyle", json!("B&W")),
            ("PictureEffect", json!("Toy Camera")),
            ("PictureProfile", json!("Gamma Still - Vivid")),
            ("AutoLightingOptimizer", json!("Standard")),
            ("HighlightTonePriority", json!("On")),
            ("PictureStyle", json!("Monochrome")),
            ("PictureStyle", json!("User Def. 1")),
            ("ActiveD-Lighting", json!("Auto")),
            ("PictureControlName", json!("VIVID")),
            ("DevelopmentDynamicRange", json!(200)),
            ("AutoDynamicRange", json!("200%")),
            ("FilmMode", json!("F2/Fujichrome (Velvia)")),
            ("FilmMode", json!("Pro Neg. Std")),
            ("Saturation", json!("None (B&W)")),
            ("Gradation", json!("Auto; Auto-Override")),
            ("PictureMode", json!("Monotone; 2")),
            ("ArtFilter", json!("Pop Art; 0; 0; 0")),
        ] {
            assert!(!check(json!({ format!("MakerNotes:{tag}"): value })), "{tag} {value}");
        }
    }
}

//! Which photos' own JPEGs show the camera's ordinary rendering: no in-camera tone mapping,
//! no creative or black-and-white style. Those teach a camera's look (`app::camera_looks`): the
//! others were rendered for one scene or one mood.
//!
//! In between are the tone mappings a camera sets by itself, scene by scene, and which many
//! bodies leave the factory with. The file does not say how much of it the scene got, so those
//! are second choice. One the photographer chose does not teach, and a style is ordinary only
//! if it is a maker's standard, neutral or automatic one.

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

/// The photos that may teach.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Teachers {
    pub ordinary: HashSet<PathBuf>,
    /// Ordinary but for a tone mapping the camera set by itself.
    pub auto: HashSet<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rendering {
    Ordinary,
    Auto,
    Special,
}

/// Sort `paths` by what their tags say of the JPEG. A tag the file lacks says nothing against
/// it. `None` when exiftool cannot be run or `abort` was set.
pub fn teachers(paths: &[PathBuf], abort: &AtomicBool) -> Option<Teachers> {
    let mut found = Teachers::default();
    if paths.is_empty() {
        return Some(found);
    }
    let mut cmd = Command::new("exiftool");
    cmd.args(["-j", "-G"]).args(TONE_MAPPING.iter().chain(STYLE).map(|t| format!("-{t}"))).arg("--").args(paths);
    let Ran::Done(out) = run_killable(&mut cmd, abort) else { return None };
    let read: Vec<serde_json::Map<String, Value>> = serde_json::from_slice(&out).ok()?;
    for tags in &read {
        let Some(path) = tags.get("SourceFile").and_then(Value::as_str) else { continue };
        match rendering(tags) {
            Rendering::Ordinary => found.ordinary.insert(path.into()),
            Rendering::Auto => found.auto.insert(path.into()),
            Rendering::Special => false,
        };
    }
    Some(found)
}

/// The least ordinary thing the tags say.
fn rendering(tags: &serde_json::Map<String, Value>) -> Rendering {
    let each = tags.iter().map(|(key, value)| {
        // "MakerNotes:PictureStyle", or without the group.
        let tag = key.rsplit(':').next().unwrap_or(key);
        let value = match value {
            Value::String(s) => s.trim().to_lowercase(),
            other => other.to_string(),
        };
        let named = |list: &[&str]| list.iter().any(|t| t.rsplit(':').next() == Some(tag));
        if named(TONE_MAPPING) {
            match untouched_tones(tag, &value) {
                true => Rendering::Ordinary,
                false if set_by_the_camera(tag, &value) => Rendering::Auto,
                false => Rendering::Special,
            }
        } else if !named(STYLE) || ordinary_style(&value) {
            Rendering::Ordinary
        } else {
            Rendering::Special
        }
    });
    each.max().unwrap_or(Rendering::Ordinary)
}

/// The three that are makers' defaults. Not the likes of Fujifilm's DR Auto or an HDR, which
/// change the exposure of the RAW as well.
fn set_by_the_camera(tag: &str, value: &str) -> bool {
    match tag {
        "DynamicRangeOptimizer" => value == "auto" || value == "advanced auto",
        // Canon has no "Auto": how much a scene gets is always automatic, "Standard" is the default.
        "AutoLightingOptimizer" => value == "standard",
        "ActiveD-Lighting" => value == "auto",
        _ => false,
    }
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
        rendering(tags.as_object().unwrap()) == Rendering::Ordinary
    }

    #[test]
    fn a_tone_mapping_the_camera_sets_by_itself_is_second_choice() {
        let of = |tags: Value| rendering(tags.as_object().unwrap());
        for auto in [
            json!({"MakerNotes:DynamicRangeOptimizer": "Auto", "MakerNotes:CreativeStyle": "Standard"}),
            json!({"MakerNotes:DynamicRangeOptimizer": "Advanced Auto"}),
            json!({"MakerNotes:AutoLightingOptimizer": "Standard", "MakerNotes:HighlightTonePriority": "Off"}),
            json!({"MakerNotes:ActiveD-Lighting": "Auto", "MakerNotes:PictureControlName": "AUTO"}),
        ] {
            assert_eq!(of(auto.clone()), Rendering::Auto, "{auto}");
        }
        for special in [
            json!({"MakerNotes:DynamicRangeOptimizer": "Auto", "MakerNotes:CreativeStyle": "Vivid"}),
            json!({"MakerNotes:DynamicRangeOptimizer": "Advanced Lv5"}),
            json!({"MakerNotes:AutoLightingOptimizer": "Strong"}),
            json!({"MakerNotes:ActiveD-Lighting": "High"}),
            json!({"MakerNotes:HDR": "Auto; Uncorrected image"}),
            json!({"MakerNotes:AutoDynamicRange": "200%"}),
            json!({"MakerNotes:Gradation": "Auto; Auto-Override"}),
        ] {
            assert_eq!(of(special.clone()), Rendering::Special, "{special}");
        }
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

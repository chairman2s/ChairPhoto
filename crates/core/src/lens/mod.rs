//! Lens corrections from the camera's own tables (docs/plans/lens-corrections). Camera
//! makers embed per-shot vignetting, distortion and lateral chromatic aberration data in
//! their RAW files and apply it to their own JPEG; [`embedded`] reads those tables into a
//! [`LensCorrection`], evaluated at normalized radius: 0 at the picture's centre, 1 at its
//! corner. The picture is the working image (the camera's visible rectangle), so the frame
//! is that image in any orientation — the model is radial.
//!
//! Ported from RAWmakase (<https://github.com/pch/rawmakase>, `src/lens/mod.rs` at
//! `80b6433`), Copyright (c) 2026 RAWmakase contributors, MIT License — see
//! `MODULE_LICENSING.md`. Changed: no `default_on` flag (whether an edit is corrected is
//! on the edit record), and nothing here is tuned to another application's rendering.

use serde::{Deserialize, Serialize};

pub mod embedded;
pub(crate) mod tiff;

/// A radial function sampled at increasing radii. Radius 0 is the image centre and
/// 1 is half of the image diagonal. Values are linearly interpolated and held constant
/// beyond the outermost knots.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Radial {
    pub knots: Vec<f32>,
    pub values: Vec<f32>,
}

impl Radial {
    fn new(knots: Vec<f32>, values: Vec<f32>) -> Option<Self> {
        let r = Self { knots, values };
        r.valid().then_some(r)
    }

    fn valid(&self) -> bool {
        self.knots.len() >= 2
            && self.knots.len() == self.values.len()
            && self.knots.len() <= 64
            && self.knots.iter().chain(&self.values).all(|v| v.is_finite())
            && self.knots.windows(2).all(|k| k[0] < k[1])
            && self.knots[0] >= 0.
            && self.values.iter().all(|v| (0.2..=5.).contains(v))
    }

    pub fn eval(&self, r: f32) -> f32 {
        let k = &self.knots;
        let i = k.partition_point(|x| *x <= r);
        if i == 0 {
            return self.values[0];
        }
        if i == k.len() {
            return self.values[k.len() - 1];
        }
        let t = (r - k[i - 1]) / (k[i] - k[i - 1]);
        self.values[i - 1] + (self.values[i] - self.values[i - 1]) * t
    }
}

/// The camera's lens correction for one photo.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LensCorrection {
    /// Where the data came from, for display, e.g. "Sony built-in".
    pub source: String,
    /// Gain that restores illumination at each radius (1 = none).
    pub vignetting: Option<Radial>,
    /// Source radius divided by output radius for the green channel (1 = none).
    pub distortion: Option<Radial>,
    /// Additional source radius scale for red and blue relative to green (1 = none).
    pub chromatic: Option<[Radial; 2]>,
}

impl LensCorrection {
    pub fn is_empty(&self) -> bool {
        self.vignetting.is_none() && self.distortion.is_none() && self.chromatic.is_none()
    }

    pub fn validate(&self) -> bool {
        self.vignetting.iter().all(Radial::valid)
            && self.distortion.iter().all(Radial::valid)
            && self.chromatic.iter().flatten().all(Radial::valid)
    }

    pub fn vignetting_gain(&self, r: f32) -> f32 {
        self.vignetting.as_ref().map_or(1., |v| v.eval(r))
    }

    /// The develop has already moved red and blue this share of their way onto green
    /// (`chairphoto_rawdev::fringe`; 1 = all of it, 0 = not moved): only the rest is left to
    /// their own scales, or the fringe would be corrected a second time and come out on the
    /// other side. Green's scale, the distortion and the vignetting stay.
    pub fn already_on_green(&mut self, red: f32, blue: f32) {
        let Some(tables) = &mut self.chromatic else { return };
        for (table, done) in tables.iter_mut().zip([red, blue]) {
            let left = 1. - done.clamp(0., 1.);
            table.values.iter_mut().for_each(|v| *v = 1. + (*v - 1.) * left);
        }
    }

    /// Source radius scale for red, green and blue at output radius `r`.
    pub fn radial_scale(&self, r: f32) -> [f32; 3] {
        let g = self.distortion.as_ref().map_or(1., |d| d.eval(r));
        match &self.chromatic {
            Some([red, blue]) => [g * red.eval(r), g, g * blue.eval(r)],
            None => [g; 3],
        }
    }

    /// Output radii are scaled by this factor so every corrected corner samples inside
    /// the picture: the undefined border distortion correction opens is cropped away.
    pub fn fill_scale(&self) -> f32 {
        if self.distortion.is_none() && self.chromatic.is_none() {
            return 1.;
        }
        let widest = (0..=64)
            .flat_map(|i| self.radial_scale(i as f32 / 64.))
            .fold(1f32, f32::max);
        1. / widest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radial_interpolates_and_clamps() {
        let r = Radial::new(vec![0., 0.5, 1.], vec![1., 1.2, 1.6]).unwrap();
        assert_eq!(r.eval(-1.), 1.);
        assert!((r.eval(0.25) - 1.1).abs() < 1e-6);
        assert!((r.eval(0.75) - 1.4).abs() < 1e-6);
        assert_eq!(r.eval(2.), 1.6);
        assert!(Radial::new(vec![0., 0.], vec![1., 1.]).is_none());
        assert!(Radial::new(vec![0., 1.], vec![1., f32::NAN]).is_none());
    }

    /// A colour the develop moved onto green is read where green is; the rest is the camera's.
    #[test]
    fn a_colour_already_on_green_takes_greens_scale() {
        let table = |v: f32| Radial::new(vec![0., 1.], vec![1., v]).unwrap();
        let camera = LensCorrection { distortion: Some(table(1.02)), chromatic: Some([table(1.0004), table(0.9997)]), vignetting: Some(table(1.5)), ..Default::default() };
        let mut red = camera.clone();
        red.already_on_green(1., 0.);
        let (was, now) = (camera.radial_scale(1.), red.radial_scale(1.));
        assert_eq!((now[0], now[1], now[2]), (was[1], was[1], was[2]));
        assert!(was[0] != was[1] && red.validate());
        assert_eq!((&red.distortion, &red.vignetting), (&camera.distortion, &camera.vignetting));
        // Half moved: half of the cam's distance from green is left to the table.
        let mut half = camera.clone();
        half.already_on_green(0.5, 0.5);
        let now = half.radial_scale(1.);
        assert!((now[0] / now[1] - 1.0002).abs() < 1e-6 && (now[2] / now[1] - 0.99985).abs() < 1e-6, "{now:?}");
        let mut none = camera.clone();
        none.already_on_green(0., 0.);
        assert_eq!(none, camera);
        let mut bare = LensCorrection::default();
        bare.already_on_green(1., 1.);
        assert_eq!(bare, LensCorrection::default());
    }

    #[test]
    fn fill_scale_keeps_corners_inside() {
        let c = LensCorrection {
            distortion: Radial::new(vec![0., 1.], vec![1., 1.02]),
            ..Default::default()
        };
        let s = c.fill_scale();
        assert!(s < 1. && s > 0.97);
        assert!(c.radial_scale(s)[1] * s <= 1.0001);
        assert_eq!(LensCorrection::default().fill_scale(), 1.);
    }
}

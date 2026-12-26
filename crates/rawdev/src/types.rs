//! The engine's two images: the sensor mosaic it reads and the linear picture it writes.

/// The colour filter over each photosite: 0 = red, 1 = green, 2 = blue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cfa {
    /// A 2×2 pattern, row by row from the picture's top-left pixel.
    Bayer([u8; 4]),
    /// Fujifilm's 6×6 pattern, row by row from the picture's top-left pixel.
    XTrans([[u8; 6]; 6]),
}

impl Cfa {
    /// The filter colour at `(x, y)`.
    #[inline]
    pub fn at(&self, x: usize, y: usize) -> usize {
        match self {
            Cfa::Bayer(p) => p[(y & 1) * 2 + (x & 1)] as usize,
            Cfa::XTrans(p) => p[y % 6][x % 6] as usize,
        }
    }
}

/// One frame of sensor data, cropped to the camera's visible picture, in sensor orientation.
#[derive(Clone, Debug)]
pub struct Mosaic {
    pub width: usize,
    pub height: usize,
    /// One value per photosite: black subtracted, 1.0 = the sensor's white level. Values below
    /// 0 are kept (noise around black); **no white balance** has been applied.
    pub data: Vec<f32>,
    pub cfa: Cfa,
    /// As-shot white-balance gains for R, G, B, green = 1.
    pub wb: [f32; 3],
    /// White-balanced camera RGB → linear sRGB/Rec.709 (rows = output; rows sum to 1).
    pub cam_to_srgb: [[f32; 3]; 3],
    /// ISO the camera recorded, when known. A hint only: the engine measures noise itself.
    pub iso: Option<f32>,
    /// `"Make Model"`, the key for per-camera calibration.
    pub camera: String,
}

impl Mosaic {
    /// Refuse a frame whose parts disagree, before any stage indexes into it.
    pub fn check(&self) -> Result<(), String> {
        if self.width < 16 || self.height < 16 {
            return Err(format!("frame too small ({}x{})", self.width, self.height));
        }
        if self.data.len() != self.width * self.height {
            return Err(format!("{} samples for a {}x{} frame", self.data.len(), self.width, self.height));
        }
        if self.wb.iter().any(|g| !g.is_finite() || *g <= 0.0) {
            return Err(format!("unusable white balance {:?}", self.wb));
        }
        Ok(())
    }
}

/// A demosaiced picture: linear light, sRGB/Rec.709 primaries, as-shot white balance, 1.0 =
/// sensor white on green. **Not clamped**: colours outside sRGB are negative and rebuilt
/// highlights are above 1.
#[derive(Clone, Debug, PartialEq)]
pub struct Linear {
    pub width: usize,
    pub height: usize,
    /// Interleaved RGB.
    pub rgb: Vec<f32>,
}

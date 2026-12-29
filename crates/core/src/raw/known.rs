//! What a file's decoder states about a camera and is known to be wrong, put right for engine 3
//! (docs/editing.md, "What the decoder gets wrong"). Each entry says how it was measured.
//!
//! These numbers decide the pixels, so each belongs to the engine revision it came with: a
//! version saved with an earlier one is read as it was read then ([`Reading::of`]).

/// The first revision that reads files with these corrections.
const SINCE: u32 = 11;

/// How sensor data is read for one engine revision.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reading {
    corrected: bool,
}

/// Levels as the decoder states them, in its own units.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Levels {
    pub black: u32,
    pub maximum: u32,
    pub linear_max: u32,
}

/// What LibRaw states for Sony's "Compressed RAW 2" (ARW 6), Compressed and Compressed HQ alike:
/// the last entry of its decoding curve.
const ARW6: Levels = Levels { black: 1024, maximum: 39002, linear_max: 32800 };

/// Where those files clip. The curve gives twice the values of a lossless file of the same
/// scene: black 512 becomes 1024, and the 16383 a lossless file ends at becomes this.
///
/// Measured on 18 public files of an ILCE-7RM6: Compressed ends in a pile here and holds almost
/// nothing above it. Compressed HQ goes on, in proportion to the light, up to a level that
/// differs between parts of the frame (1.10 to 1.19 times this at ISO 100, 1.025 times at ISO
/// 2000), so this is the highest level below which no photosite of either has clipped.
const ARW6_WHITE: u32 = 2 * (16383 - 512) + 1024;

/// The camera's balanced RGB to linear sRGB, for bodies LibRaw has no row for: its table is read
/// by the beginning of the name, so such a body gets an older one's.
///
/// ILCE-7RM6: got the row of the ILCE-7R of 2013. This is LibRaw's row for the ILCE-7M5. Of the
/// three recent Sony bodies tried (7M5, 7RM5, 1M2) it follows this camera's own white-balance
/// table best (0.018 stops off, the old row 0.053), and it brings the general look nearer to
/// this camera's JPEGs (mean CIEDE2000 2.39 for 2.89, 18 photos of two shoots). A matrix fitted to one shoot did not help the other.
const MATRICES: [(&str, [[f32; 3]; 3]); 1] =
    [("ILCE-7RM6", [[1.458_268, -0.256_368, -0.201_900], [-0.193_876, 1.678_827, -0.484_951], [-0.022_716, -0.381_745, 1.404_461]])];

impl Reading {
    /// The reading that belongs to an engine revision.
    pub fn of(revision: u32) -> Reading {
        Reading { corrected: revision >= SINCE }
    }

    /// The level at which the sensor data clips.
    pub(super) fn white(&self, make: &str, stated: Levels) -> u32 {
        if self.corrected && make == "Sony" && stated == ARW6 {
            ARW6_WHITE
        } else {
            stated.maximum
        }
    }

    pub(super) fn matrix(&self, make: &str, model: &str, stated: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
        let known = MATRICES.iter().find(|(m, _)| self.corrected && make == "Sony" && *m == model);
        known.map_or(stated, |(_, m)| *m)
    }
}

/// Whether a camera look learned by engine `revision` from photos of `model` fits what the newest
/// one makes of them. A look continues from the matrix it was learned with; on another it is wrong.
pub fn look_fits(model: &str, revision: u32) -> bool {
    revision >= SINCE || !MATRICES.iter().any(|(m, _)| *m == model)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATED: [[f32; 3]; 3] = [[2.1208, -0.9674, -0.1534], [-0.1257, 1.5862, -0.4604], [0.0499, -0.4416, 1.3917]];

    #[test]
    fn revision_10_reads_every_file_as_the_decoder_states_it() {
        let r = Reading::of(10);
        assert_eq!(r.white("Sony", ARW6), 39002);
        assert_eq!(r.matrix("Sony", "ILCE-7RM6", STATED), STATED);
    }

    #[test]
    fn a_lossy_arw6_file_clips_where_a_lossless_one_does() {
        let r = Reading::of(11);
        assert_eq!(r.white("Sony", ARW6), 32766);
        // Lossless files of the same camera, and everything else, keep what is stated.
        for other in [Levels { black: 512, maximum: 16383, linear_max: 15360 }, Levels { maximum: 65535, ..ARW6 }, Levels { linear_max: 0, ..ARW6 }] {
            assert_eq!(r.white("Sony", other), other.maximum, "{other:?}");
        }
        assert_eq!(r.white("Nikon", ARW6), 39002);
    }

    #[test]
    fn only_a_body_without_a_row_of_its_own_gets_another_matrix() {
        let r = Reading::of(11);
        for model in ["ILCE-7R", "ILCE-7RM5", "ILCE-7M5", ""] {
            assert_eq!(r.matrix("Sony", model, STATED), STATED, "{model}");
        }
        let m = r.matrix("Sony", "ILCE-7RM6", STATED);
        assert_ne!(m, STATED);
        for row in m {
            assert!((row.iter().sum::<f32>() - 1.0).abs() < 1e-5, "a grey stays grey: {row:?}");
        }
    }

    #[test]
    fn a_look_learned_on_another_matrix_is_not_used() {
        assert!(!look_fits("ILCE-7RM6", 10) && look_fits("ILCE-7RM6", 11));
        assert!(look_fits("ILCE-7RM5", 10) && look_fits("Canon EOS 6D", 10));
    }
}

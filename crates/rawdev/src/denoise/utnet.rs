//! UtNet2, the network darktable 5.6 ships for RAW denoise (RawNIND, GPL-3.0), on the processor.

use super::layers::{Conv, Map, Step};
use super::network::{Network, Reads};

/// Channels at full size; doubled at each of four halvings.
const F: usize = 32;
const SLOPE: f32 = 0.2;

pub struct UtNet {
    reads: Reads,
    down: Vec<[Conv; 2]>,
    up: Vec<(Conv, [Conv; 2])>,
    last: Conv,
}

impl UtNet {
    /// From a weight file: `CPN1`, u32 1 (Bayer) or 2 (Rec.2020), then every tensor as
    /// little-endian half floats in the order PyTorch lists them.
    pub fn read(bytes: &[u8]) -> Result<UtNet, String> {
        let kind = bytes.get(..8).filter(|b| &b[..4] == b"CPN1").ok_or("not a network file")?[4];
        let (reads, c_in, c_out) = match kind {
            1 => (Reads::Bayer, 4, 12),
            2 => (Reads::Rec2020, 3, 3),
            _ => return Err("another kind of network".into()),
        };
        let mut rest = bytes[8..].chunks_exact(2).map(|b| half(u16::from_le_bytes([b[0], b[1]])));
        let mut conv = |step: Step, side: usize, i: usize, o: usize| -> Result<Conv, String> {
            let w: Vec<f32> = rest.by_ref().take(side * side * i * o).collect();
            let b: Vec<f32> = rest.by_ref().take(o).collect();
            Conv::new(step, side, i, o, &w, &b).ok_or_else(|| "the network file is damaged".to_string())
        };
        let mut down = Vec::new();
        for l in 0..5 {
            let (i, o) = (if l == 0 { c_in } else { F << (l - 1) }, F << l);
            down.push([conv(Step::Same, 3, i, o)?, conv(Step::Same, 3, o, o)?]);
        }
        let mut up = Vec::new();
        for l in (0..4).rev() {
            let o = F << l;
            up.push((conv(Step::Double, 2, 2 * o, o)?, [conv(Step::Same, 3, 2 * o, o)?, conv(Step::Same, 3, o, o)?]));
        }
        let last = conv(Step::Same, 1, F, c_out)?;
        if rest.next().is_some() {
            return Err("the network file is too long".into());
        }
        Ok(UtNet { reads, down, up, last })
    }
}

impl Network for UtNet {
    fn reads(&self) -> Reads {
        self.reads
    }

    fn side(&self) -> usize {
        if self.reads == Reads::Bayer { 256 } else { 384 }
    }

    fn many(&self) -> bool {
        true
    }

    fn run(&self, tile: &[f32]) -> Result<Vec<f32>, String> {
        let n = self.side();
        let c = tile.len() / (n * n);
        let mut x = Map::new(n, n, c);
        for (i, v) in tile.iter().enumerate() {
            let p = i % (n * n);
            x.at(p % n, p / n)[i / (n * n)] = *v;
        }
        let pair = |k: &[Conv; 2], x: &Map| k[1].run(&k[0].run(x).leak(SLOPE)).leak(SLOPE);
        let mut kept = Vec::new();
        for (l, k) in self.down.iter().enumerate() {
            x = pair(k, &x);
            if l < 4 {
                let half = x.halve();
                kept.push(std::mem::replace(&mut x, half));
            }
        }
        for (double, k) in &self.up {
            let skip = kept.pop().ok_or("no map to join")?;
            x = pair(k, &double.run(&x).beside(&skip));
        }
        let mut y = self.last.run(&x);
        if self.reads == Reads::Rec2020 {
            let mut out = vec![0f32; 3 * n * n];
            for i in 0..n * n {
                for (c, v) in y.at(i % n, i / n).iter().enumerate() {
                    out[c * n * n + i] = *v;
                }
            }
            return Ok(out);
        }
        // Twelve channels are the four pixels of three colours.
        let (big, m) = (2 * n, 4 * n * n);
        let mut out = vec![0f32; 3 * m];
        for i in 0..n * n {
            for (k, v) in y.at(i % n, i / n).iter().enumerate() {
                out[k / 4 * m + (2 * (i / n) + k % 4 / 2) * big + 2 * (i % n) + k % 2] = *v;
            }
        }
        Ok(out)
    }
}

/// IEEE half float.
pub(super) fn half(h: u16) -> f32 {
    let (s, e, f) = ((h >> 15) as u32, (h >> 10 & 31) as u32, (h & 1023) as u32);
    match e {
        0 => f as f32 * 2f32.powi(-24) * if s == 1 { -1.0 } else { 1.0 },
        31 => f32::from_bits(s << 31 | 255 << 23 | f << 13),
        _ => f32::from_bits(s << 31 | (e + 112) << 23 | f << 13),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_floats_are_read() {
        for (h, v) in [(0x3c00, 1.0), (0xc000, -2.0), (0x3555, 0.333_251_95), (0x0001, 5.960_464_5e-8), (0x7bff, 65504.0)] {
            assert_eq!(half(h), v);
        }
        assert!(half(0x7c00).is_infinite());
    }

    #[test]
    fn a_wrong_file_is_refused() {
        assert!(UtNet::read(b"").is_err());
        assert!(UtNet::read(b"CPN1\x01\0\0\0abc").is_err());
        assert!(UtNet::read(b"CPN1\x09\0\0\0").is_err());
        // The right length, all zeros, is a network that answers black.
        let mut n = 0;
        for (i, o) in [(4, 32), (32, 32), (32, 64), (64, 64), (64, 128), (128, 128), (128, 256), (256, 256), (256, 512), (512, 512)] {
            n += 9 * i * o + o;
        }
        for o in [256, 128, 64, 32] {
            n += 4 * 2 * o * o + o + 9 * 2 * o * o + o + 9 * o * o + o;
        }
        n += 32 * 12 + 12;
        let mut b = b"CPN1\x01\0\0\0".to_vec();
        b.resize(8 + 2 * n, 0);
        assert!(UtNet::read(&b).is_ok());
        b.resize(10 + 2 * n, 0);
        assert!(UtNet::read(&b).is_err());
    }
}

//! The QR code of a review's address, with no dependency: byte mode, error correction level
//! M, versions 1 to 10 (up to 213 bytes, three times the longest address). ISO/IEC 18004.
//!
//! [`encode`] answers the code's modules; who draws them (the TV page's PNG, the app's room)
//! adds the quiet zone of four modules around it.

/// A QR code: `size` × `size` modules, dark where `true`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Qr {
    size: usize,
    dark: Vec<bool>,
}

impl Qr {
    pub fn size(&self) -> usize {
        self.size
    }

    /// Whether the module in column `x` of row `y` is dark; outside the code it is light.
    pub fn dark(&self, x: usize, y: usize) -> bool {
        x < self.size && y < self.size && self.dark[y * self.size + x]
    }
}

/// Per version, at level M: error-correction bytes per block, then blocks × data bytes of
/// the first and the second group.
const BLOCKS: [(usize, (usize, usize), (usize, usize)); 10] = [
    (10, (1, 16), (0, 0)),
    (16, (1, 28), (0, 0)),
    (26, (1, 44), (0, 0)),
    (18, (2, 32), (0, 0)),
    (24, (2, 43), (0, 0)),
    (16, (4, 27), (0, 0)),
    (18, (4, 31), (0, 0)),
    (22, (2, 38), (2, 39)),
    (22, (3, 36), (2, 37)),
    (26, (4, 43), (1, 44)),
];

/// The centres of the alignment patterns, per version.
const ALIGNMENT: [&[usize]; 10] = [&[], &[6, 18], &[6, 22], &[6, 26], &[6, 30], &[6, 34], &[6, 22, 38], &[6, 24, 42], &[6, 26, 46], &[6, 28, 50]];

fn data_bytes(version: usize) -> usize {
    let (_, (n1, d1), (n2, d2)) = BLOCKS[version - 1];
    n1 * d1 + n2 * d2
}

/// How many bytes of text a version holds: its data bytes less the mode and the count.
fn capacity(version: usize) -> usize {
    data_bytes(version) - if version < 10 { 2 } else { 3 }
}

/// The QR code of `text`'s bytes, or `None` when it is longer than 213 bytes.
pub fn encode(text: &str) -> Option<Qr> {
    let bytes = text.as_bytes();
    let version = (1..=10).find(|&v| capacity(v) >= bytes.len())?;
    let codewords = interleaved(version, &data_codewords(version, bytes));
    let size = 17 + 4 * version;
    let mut code = Code { size, dark: vec![false; size * size], fixed: vec![false; size * size] };
    code.draw_fixed(version);
    code.draw_codewords(&codewords);
    let best = (0..8).min_by_key(|&mask| {
        let mut tried = code.clone();
        tried.apply_mask(mask);
        tried.draw_format(mask);
        tried.penalty()
    })?;
    code.apply_mask(best);
    code.draw_format(best);
    Some(Qr { size, dark: code.dark })
}

/// Mode, count, the bytes, the terminator and the padding: exactly the version's data bytes.
fn data_codewords(version: usize, bytes: &[u8]) -> Vec<u8> {
    let total = data_bytes(version);
    let mut bits: Vec<bool> = Vec::with_capacity(total * 8);
    let mut push = |value: u32, count: usize| bits.extend((0..count).rev().map(|i| value >> i & 1 == 1));
    push(0b0100, 4);
    push(bytes.len() as u32, if version < 10 { 8 } else { 16 });
    for &b in bytes {
        push(u32::from(b), 8);
    }
    let terminator = (total * 8 - bits.len()).min(4);
    bits.extend(std::iter::repeat_n(false, terminator));
    while bits.len() % 8 != 0 {
        bits.push(false);
    }
    let mut out: Vec<u8> = bits.chunks(8).map(|c| c.iter().fold(0, |byte, &bit| byte << 1 | u8::from(bit))).collect();
    for pad in [0xEC, 0x11].into_iter().cycle() {
        if out.len() >= total {
            break;
        }
        out.push(pad);
    }
    out
}

/// The data split into the version's blocks, each followed by its error correction, and
/// both interleaved byte by byte across the blocks.
fn interleaved(version: usize, data: &[u8]) -> Vec<u8> {
    let (ec, (n1, d1), (n2, d2)) = BLOCKS[version - 1];
    let divisor = rs_divisor(ec);
    let mut blocks: Vec<(&[u8], Vec<u8>)> = Vec::new();
    let mut at = 0;
    for len in std::iter::repeat_n(d1, n1).chain(std::iter::repeat_n(d2, n2)) {
        let block = &data[at..at + len];
        at += len;
        blocks.push((block, rs_remainder(block, &divisor)));
    }
    let mut out = Vec::new();
    for i in 0..d1.max(d2) {
        out.extend(blocks.iter().filter_map(|(d, _)| d.get(i)));
    }
    for i in 0..ec {
        out.extend(blocks.iter().map(|(_, e)| e[i]));
    }
    out
}

/// Multiplication in GF(2^8) modulo x^8 + x^4 + x^3 + x^2 + 1.
fn gf_mul(x: u8, y: u8) -> u8 {
    let mut z: u8 = 0;
    for i in (0..8).rev() {
        z = (z << 1) ^ ((z >> 7) * 0x1D);
        z ^= ((y >> i) & 1) * x;
    }
    z
}

/// The Reed-Solomon generator polynomial of `degree`, highest power first, without its
/// leading 1.
fn rs_divisor(degree: usize) -> Vec<u8> {
    let mut out = vec![0u8; degree];
    out[degree - 1] = 1;
    let mut root: u8 = 1;
    for _ in 0..degree {
        for j in 0..degree {
            out[j] = gf_mul(out[j], root);
            if j + 1 < degree {
                out[j] ^= out[j + 1];
            }
        }
        root = gf_mul(root, 2);
    }
    out
}

fn rs_remainder(data: &[u8], divisor: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; divisor.len()];
    for &b in data {
        let factor = b ^ out.remove(0);
        out.push(0);
        for (o, &d) in out.iter_mut().zip(divisor) {
            *o ^= gf_mul(d, factor);
        }
    }
    out
}

#[derive(Clone)]
struct Code {
    size: usize,
    dark: Vec<bool>,
    /// The modules that are not data: patterns, timing, format and version.
    fixed: Vec<bool>,
}

impl Code {
    fn set(&mut self, x: usize, y: usize, dark: bool) {
        self.dark[y * self.size + x] = dark;
        self.fixed[y * self.size + x] = true;
    }

    fn draw_fixed(&mut self, version: usize) {
        let size = self.size;
        for i in 0..size {
            self.set(6, i, i % 2 == 0);
            self.set(i, 6, i % 2 == 0);
        }
        for (cx, cy) in [(3, 3), (size - 4, 3), (3, size - 4)] {
            for dy in -4i32..=4 {
                for dx in -4i32..=4 {
                    let (x, y) = (cx as i32 + dx, cy as i32 + dy);
                    if x >= 0 && y >= 0 && (x as usize) < size && (y as usize) < size {
                        let ring = dx.abs().max(dy.abs());
                        self.set(x as usize, y as usize, ring != 2 && ring != 4);
                    }
                }
            }
        }
        let centres = ALIGNMENT[version - 1];
        let last = centres.len().saturating_sub(1);
        for (i, &cx) in centres.iter().enumerate() {
            for (j, &cy) in centres.iter().enumerate() {
                // Not where the three finder patterns are.
                if (i == 0 && j == 0) || (i == 0 && j == last) || (i == last && j == 0) {
                    continue;
                }
                for dy in -2i32..=2 {
                    for dx in -2i32..=2 {
                        self.set((cx as i32 + dx) as usize, (cy as i32 + dy) as usize, dx.abs().max(dy.abs()) != 1);
                    }
                }
            }
        }
        // Reserved now, so the data goes around it; the real bits come with the mask.
        self.draw_format(0);
        if version >= 7 {
            let mut rem = version as u32;
            for _ in 0..12 {
                rem = (rem << 1) ^ ((rem >> 11) * 0x1F25);
            }
            let bits = (version as u32) << 12 | rem;
            for i in 0..18 {
                let dark = bits >> i & 1 == 1;
                let (a, b) = (size - 11 + i % 3, i / 3);
                self.set(a, b, dark);
                self.set(b, a, dark);
            }
        }
    }

    /// The level (M) and the mask, twice, each with its own error correction.
    fn draw_format(&mut self, mask: u32) {
        let size = self.size;
        // Level M is 00.
        let data = mask;
        let mut rem = data;
        for _ in 0..10 {
            rem = (rem << 1) ^ ((rem >> 9) * 0x537);
        }
        let bits = (data << 10 | rem) ^ 0x5412;
        let bit = |i: usize| bits >> i & 1 == 1;
        for i in 0..6 {
            self.set(8, i, bit(i));
        }
        self.set(8, 7, bit(6));
        self.set(8, 8, bit(7));
        self.set(7, 8, bit(8));
        for i in 9..15 {
            self.set(14 - i, 8, bit(i));
        }
        for i in 0..8 {
            self.set(size - 1 - i, 8, bit(i));
        }
        for i in 8..15 {
            self.set(8, size - 15 + i, bit(i));
        }
        self.set(8, size - 8, true);
    }

    /// The bytes, most significant bit first, in the zigzag from the bottom right.
    fn draw_codewords(&mut self, data: &[u8]) {
        let size = self.size;
        let mut i = 0;
        let mut right = size as i32 - 1;
        while right >= 1 {
            if right == 6 {
                right = 5;
            }
            for vert in 0..size {
                for j in 0..2 {
                    let x = (right - j) as usize;
                    let upward = (right + 1) & 2 == 0;
                    let y = if upward { size - 1 - vert } else { vert };
                    if !self.fixed[y * size + x] && i < data.len() * 8 {
                        self.dark[y * size + x] = data[i >> 3] >> (7 - (i & 7)) & 1 == 1;
                        i += 1;
                    }
                }
            }
            right -= 2;
        }
    }

    fn apply_mask(&mut self, mask: u32) {
        for y in 0..self.size {
            for x in 0..self.size {
                let invert = match mask {
                    0 => (x + y) % 2 == 0,
                    1 => y % 2 == 0,
                    2 => x % 3 == 0,
                    3 => (x + y) % 3 == 0,
                    4 => (x / 3 + y / 2) % 2 == 0,
                    5 => x * y % 2 + x * y % 3 == 0,
                    6 => (x * y % 2 + x * y % 3) % 2 == 0,
                    _ => ((x + y) % 2 + x * y % 3) % 2 == 0,
                };
                if invert && !self.fixed[y * self.size + x] {
                    self.dark[y * self.size + x] ^= true;
                }
            }
        }
    }

    /// How hard the code is to read, by the standard's four rules: lower is better.
    fn penalty(&self) -> u32 {
        let size = self.size;
        let at = |x: usize, y: usize| self.dark[y * size + x];
        let mut total = 0u32;
        // Runs of five or more of one colour, and the finder-like 1:1:3:1:1 with four light
        // modules on a side, in rows and in columns.
        for line in 0..size * 2 {
            let cell = |i: usize| if line < size { at(i, line) } else { at(line - size, i) };
            let mut run = 1;
            for i in 1..size {
                if cell(i) == cell(i - 1) {
                    run += 1;
                    if run == 5 {
                        total += 3;
                    } else if run > 5 {
                        total += 1;
                    }
                } else {
                    run = 1;
                }
            }
            const FINDER: [bool; 7] = [true, false, true, true, true, false, true];
            for start in 0..size.saturating_sub(6) {
                if (0..7).all(|k| cell(start + k) == FINDER[k]) {
                    let light = |from: i32| (0..4).all(|k| {
                        let i = from + k;
                        i < 0 || i >= size as i32 || !cell(i as usize)
                    });
                    if light(start as i32 - 4) || light(start as i32 + 7) {
                        total += 40;
                    }
                }
            }
        }
        // 2×2 blocks of one colour.
        for y in 0..size - 1 {
            for x in 0..size - 1 {
                let c = at(x, y);
                if c == at(x + 1, y) && c == at(x, y + 1) && c == at(x + 1, y + 1) {
                    total += 3;
                }
            }
        }
        // How far the share of dark modules is from a half, in steps of 5 %.
        let dark = self.dark.iter().filter(|d| **d).count();
        let percent = dark * 100 / (size * size);
        total += (percent.abs_diff(50) / 5) as u32 * 10;
        total
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(qr: &Qr) -> Vec<String> {
        (0..qr.size()).map(|y| (0..qr.size()).map(|x| if qr.dark(x, y) { '#' } else { '.' }).collect()).collect()
    }

    #[test]
    fn the_smallest_version_that_holds_the_text_is_used() {
        assert_eq!(encode("").unwrap().size(), 21);
        assert_eq!(encode(&"a".repeat(14)).unwrap().size(), 21);
        assert_eq!(encode(&"a".repeat(15)).unwrap().size(), 25);
        // A review's address: scheme, a private address, a port and a 32-character token.
        let address = "http://192.168.178.24:53420/r/0123456789abcdef0123456789abcdef/";
        assert_eq!(encode(address).unwrap().size(), 17 + 4 * 5, "version 5: small enough to scan across a room");
        assert_eq!(encode(&"a".repeat(213)).unwrap().size(), 57);
        assert_eq!(encode(&"a".repeat(214)), None);
    }

    #[test]
    fn the_three_finder_patterns_and_the_timing_are_there() {
        for text in ["x", &"y".repeat(100), &"z".repeat(200)] {
            let qr = encode(text).unwrap();
            let r = rows(&qr);
            let n = qr.size();
            assert_eq!(&r[0][..8], "#######.");
            assert_eq!(&r[0][n - 8..], ".#######");
            assert_eq!(&r[n - 1][..8], "#######.");
            assert_eq!(&r[3][..8], "#.###.#.");
            for i in 8..n - 8 {
                assert_eq!(qr.dark(i, 6), i % 2 == 0, "timing row at {i}");
                assert_eq!(qr.dark(6, i), i % 2 == 0, "timing column at {i}");
            }
            assert!(qr.dark(8, n - 8), "the module that is always dark");
        }
    }

    /// The standard's worked example of the error correction: the 16 data bytes of
    /// "01234567" at 1-M and their 10 check bytes (ISO/IEC 18004, annex I).
    #[test]
    fn reed_solomon_matches_the_standards_example() {
        let data = [0x10, 0x20, 0x0C, 0x56, 0x61, 0x80, 0xEC, 0x11, 0xEC, 0x11, 0xEC, 0x11, 0xEC, 0x11, 0xEC, 0x11];
        let check = rs_remainder(&data, &rs_divisor(10));
        assert_eq!(check, [0xA5, 0x24, 0xD4, 0xC1, 0xED, 0x36, 0xC7, 0x87, 0x2C, 0x55]);
    }

    #[test]
    fn the_format_bits_carry_their_error_correction() {
        // Level M with mask 5 is 101000100100101 (the standard's table C.1: 0x40CE for
        // M/0b101 before the fixed XOR is applied reads 0x5412 ^ bits).
        let qr = encode("format").unwrap();
        let bits: u32 = (0..6).map(|i| (i, qr.dark(8, i))).chain([(6, qr.dark(8, 7)), (7, qr.dark(8, 8)), (8, qr.dark(7, 8))]).chain((9..15).map(|i| (i, qr.dark(14 - i, 8)))).fold(0, |acc, (i, dark)| acc | u32::from(dark) << i);
        let plain = bits ^ 0x5412;
        // A codeword of the (15, 5) code: dividing it by the generator leaves nothing.
        let mut rem = plain;
        for shift in (0..5).rev() {
            if rem >> (shift + 10) & 1 == 1 {
                rem ^= 0x537 << shift;
            }
        }
        assert_eq!(rem, 0, "{bits:015b}");
        assert_eq!(plain >> 13, 0, "level M");
        // And the second copy says the same.
        let n = qr.size();
        let second: u32 = (0..8).map(|i| (i, qr.dark(n - 1 - i, 8))).chain((8..15).map(|i| (i, qr.dark(8, n - 15 + i)))).fold(0, |acc, (i, dark)| acc | u32::from(dark) << i);
        assert_eq!(second, bits);
    }

    #[test]
    fn data_is_padded_to_the_versions_size() {
        assert_eq!(data_codewords(1, b"").len(), 16);
        assert_eq!(data_codewords(1, &[b'a'; 14]).len(), 16);
        assert_eq!(data_codewords(10, &[b'a'; 213]).len(), 216);
        assert_eq!(&data_codewords(1, b"A")[..4], &[0x40, 0x14, 0x10, 0xEC]);
        for v in 1..=10 {
            let (ec, (n1, _), (n2, _)) = BLOCKS[v - 1];
            assert_eq!(interleaved(v, &data_codewords(v, b"x")).len(), data_bytes(v) + ec * (n1 + n2));
        }
    }
}

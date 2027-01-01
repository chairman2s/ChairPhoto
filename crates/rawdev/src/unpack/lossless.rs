//! Sony's lossless compressed RAW: a grid of tiles, each a lossless JPEG (ITU-T T.81, process
//! 14) of its own. A tile's picture is half as wide and high as the tile, and its four
//! components are the four photosites of a 2×2 square. Every tile starts anew, so they are
//! unpacked side by side.

use super::{be16, known, Answer, Canvas, Refused, MOST_SAMPLES};
use crate::Stop;
use rayon::prelude::*;
use std::ops::Range;

/// The readout's size and how it is cut into tiles, all in photosites.
#[derive(Clone, Copy, Debug)]
pub struct Grid {
    pub width: usize,
    pub height: usize,
    pub tile_width: usize,
    pub tile_height: usize,
}

/// The sensor values, rows of `grid.width`. `tiles` = where in `data` each tile lies, row by row.
pub fn unpack(data: &[u8], tiles: &[Range<usize>], grid: Grid, stop: Stop) -> Answer<Vec<u16>> {
    let Grid { width, height, tile_width, tile_height } = grid;
    known(width > 0 && height > 0 && width.checked_mul(height).is_some_and(|n| n <= MOST_SAMPLES), "the size")?;
    known([tile_width, tile_height].iter().all(|n| (2..=1 << 12).contains(n) && n % 2 == 0), "the tiles' size")?;
    known(width % tile_width == 0 && height % tile_height == 0, "tiles that reach over the edge")?;
    let across = width / tile_width;
    known(tiles.len() == across * (height / tile_height), "the number of tiles")?;
    let mut out = vec![0u16; width * height];
    let canvas = Canvas::new(&mut out, width);
    tiles.par_iter().enumerate().try_for_each(|(i, range)| {
        if stop() {
            return Err(Refused::Stopped);
        }
        let bytes = data.get(range.clone()).ok_or(Refused::Unknown("a tile outside the file"))?;
        let (x, y) = (i % across * tile_width, i / across * tile_height);
        tile(bytes, tile_width / 2, tile_height / 2, |row, values| {
            // SAFETY: `out` is alive, and this tile's square is no other's.
            unsafe { canvas.put(x, y + row, values) }
        })
    })?;
    Ok(out)
}

/// What the header of a tile says, beyond what has to be there.
struct Head {
    bits: u32,
    codes: Codes,
    /// Where the coded values begin.
    at: usize,
}

/// The header as these cameras write it: frame, one table, scan, and nothing else.
fn head(b: &[u8], w: usize, h: usize) -> Answer<Head> {
    known(be16(b, 0)? == 0xffd8, "no JPEG")?;
    let (mut at, mut bits, mut codes) = (2, None, None);
    loop {
        let (marker, len) = (be16(b, at)?, be16(b, at + 2)? as usize);
        let body = b.get(at + 4..at + 2 + len.max(2)).ok_or(Refused::Unknown("cut short"))?;
        at += 2 + len;
        match marker {
            0xffc3 if bits.is_none() => {
                known(body.len() == 18 && body[5] == 4, "the number of components")?;
                known((be16(body, 1)? as usize, be16(body, 3)? as usize) == (h, w), "the size of a tile's picture")?;
                known((0..4).all(|c| body[7 + 3 * c] == 0x11), "components of several sizes")?;
                known((2..=16).contains(&body[0]), "the depth")?;
                bits = Some(body[0] as u32);
            }
            0xffc4 if codes.is_none() => codes = Some(Codes::read(body)?),
            0xffda => {
                let (Some(bits), Some(codes)) = (bits, codes) else { return Err(Refused::Unknown("a scan before its tables")) };
                known(body.len() == 12 && body[0] == 4, "the number of components")?;
                known((0..4).all(|c| body[2 + 2 * c] == 0), "another table")?;
                // Each value is told from the one left of it, and none was shifted.
                known(body[9..] == [1, 0, 0], "the way values are predicted")?;
                return Ok(Head { bits, codes, at });
            }
            _ => return Err(Refused::Unknown("a part no such file has")),
        }
    }
}

/// Bits looked up at once: most codes together with the difference after them.
const AT_ONCE: u32 = 12;

/// The codes of a tile: how many bits of a difference follow each.
struct Codes {
    /// By the next 16 bits: the code's length << 8 | the bits of the difference. 0 = no code.
    long: Vec<u16>,
    /// By the next [`AT_ONCE`] bits, where code and difference fit: the difference << 8 | the
    /// length of both. 0 = look in `long`.
    short: Vec<i32>,
}

impl Codes {
    fn read(b: &[u8]) -> Answer<Codes> {
        known(b.len() > 17 && b[0] == 0, "the table of codes")?;
        let (counts, values) = b[1..].split_at(16);
        known(counts.iter().map(|n| *n as usize).sum::<usize>() == values.len(), "the table of codes")?;
        let mut long = Vec::with_capacity(1 << 16);
        let mut values = values.iter();
        for (len, n) in (1u16..).zip(counts) {
            for v in values.by_ref().take(*n as usize) {
                known(*v <= 15, "a difference of more than 15 bits")?;
                long.resize(long.len() + (1 << (16 - len)), len << 8 | *v as u16);
                known(long.len() <= 1 << 16, "the table of codes")?;
            }
        }
        long.resize(1 << 16, 0);
        let short = (0..1u32 << AT_ONCE)
            .map(|next| {
                let next = next << (32 - AT_ONCE);
                let (len, bits) = split(long[(next >> 16) as usize]);
                if len == 0 || len + bits > AT_ONCE { 0 } else { difference(next << len, bits) << 8 | (len + bits) as i32 }
            })
            .collect();
        Ok(Codes { long, short })
    }
}

fn split(code: u16) -> (u32, u32) {
    (code as u32 >> 8, code as u32 & 0xff)
}

/// The difference in the top `bits` (0 to 15) of `next`.
#[inline(always)]
fn difference(next: u32, bits: u32) -> i32 {
    let v = (next as u64 >> (32 - bits)) as i32;
    if bits > 0 && v >> (bits - 1) == 0 { v - (1 << bits) + 1 } else { v }
}

/// The coded bits. Behind their end zeros follow; whoever used any finds out from `over`.
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
    /// The next bits, from the top.
    next: u64,
    have: u32,
    /// Zeros put in behind the end.
    padding: u32,
}

impl Bits<'_> {
    /// Have at least 48 bits.
    #[inline(always)]
    fn fill(&mut self) {
        if self.have >= 48 {
            return;
        }
        if let Some(eight) = self.data.get(self.at..).and_then(|d| d.first_chunk::<8>()) {
            let v = u64::from_be_bytes(*eight);
            // No byte of 0xff among them, which could be a marker or have a 0 put behind it.
            if (!v).wrapping_sub(0x0101_0101_0101_0101) & v & 0x8080_8080_8080_8080 == 0 {
                let bytes = (64 - self.have) / 8;
                self.next |= (v >> (64 - 8 * bytes) << (64 - 8 * bytes)) >> self.have;
                self.have += 8 * bytes;
                self.at += bytes as usize;
                return;
            }
        }
        self.fill_slowly();
    }

    #[cold]
    #[inline(never)]
    fn fill_slowly(&mut self) {
        while self.have <= 56 {
            let byte = match (self.data.get(self.at), self.data.get(self.at + 1)) {
                (Some(0xff), Some(0)) => {
                    self.at += 2;
                    0xff
                }
                // A marker ends the values.
                (Some(0xff), _) | (None, _) => {
                    self.padding += 8;
                    0
                }
                (Some(b), _) => {
                    self.at += 1;
                    *b
                }
            };
            self.next |= (byte as u64) << (56 - self.have);
            self.have += 8;
        }
    }

    #[inline(always)]
    fn skip(&mut self, n: u32) {
        self.next <<= n;
        self.have -= n;
    }

    fn over(&self) -> bool {
        self.padding > self.have
    }
}

/// One tile of `w` × `h` squares; `put` takes its rows, two for each of the picture's.
fn tile(data: &[u8], w: usize, h: usize, put: impl Fn(usize, &[u16])) -> Answer<()> {
    let Head { bits: depth, codes, at } = head(data, w, h)?;
    let (Ok(long), Ok(short)) = (<&[u16; 1 << 16]>::try_from(&codes.long[..]), <&[i32; 1 << AT_ONCE]>::try_from(&codes.short[..])) else {
        return Err(Refused::Unknown("the table of codes"));
    };
    let mut bits = Bits { data, at, next: 0, have: 0, padding: 0 };
    let (mut top, mut bottom) = (vec![0u16; 2 * w], vec![0u16; 2 * w]);
    let mut first = [1i32 << (depth - 1); 4];
    let mut wrong = false;
    for row in 0..h {
        let mut left = first;
        // Every value that was given, one on the other: too large or below 0 shows in the top bits.
        let mut all = 0i32;
        for (x, (top, bottom)) in top.as_chunks_mut::<2>().0.iter_mut().zip(bottom.as_chunks_mut::<2>().0).enumerate() {
            for v in &mut left {
                bits.fill();
                let both = short[(bits.next >> (64 - AT_ONCE)) as usize];
                *v += if both != 0 {
                    bits.skip(both as u32 & 0xff);
                    both >> 8
                } else {
                    let (len, more) = split(long[(bits.next >> 48) as usize]);
                    wrong |= len == 0;
                    bits.skip(len);
                    let d = difference((bits.next >> 32) as u32, more);
                    bits.skip(more);
                    d
                };
                all |= *v;
            }
            if x == 0 {
                first = left;
            }
            *top = [left[0] as u16, left[1] as u16];
            *bottom = [left[2] as u16, left[3] as u16];
        }
        known(all >> depth == 0 && !wrong && !bits.over(), "damaged values")?;
        put(2 * row, &top);
        put(2 * row + 1, &bottom);
    }
    Ok(())
}

/// Where in the file the tiles lie: what TIFF's TileOffsets and TileByteCounts say, as ranges
/// of the part of the file from `from` on.
pub fn ranges(offsets: &[u32], lengths: &[u32], from: u64) -> Option<Vec<Range<usize>>> {
    (offsets.len() == lengths.len()).then_some(())?;
    let range = |(at, len): (&u32, &u32)| {
        let start = u64::from(*at).checked_sub(from)?;
        Some(usize::try_from(start).ok()?..usize::try_from(start + u64::from(*len)).ok()?)
    };
    offsets.iter().zip(lengths).map(range).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRID: Grid = Grid { width: 32, height: 24, tile_width: 16, tile_height: 8 };
    const DEPTH: u32 = 14;
    /// Codes of each length there is a use for: difference sizes 0 to 14, and no code for the rest.
    const COUNTS: [u8; 16] = [0, 2, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0];

    fn go() -> bool {
        false
    }

    /// Some noise, and steps across the whole range.
    fn made_up() -> Vec<u16> {
        let mut seed = 1u32;
        (0..GRID.width * GRID.height)
            .map(|i| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = (seed >> 20) as u16 % [1, 7, 300][i / 7 % 3];
                if i % 53 == 0 { (1 << DEPTH) - 1 } else { noise + [0, 5000, 16000][i / 90 % 3] }
            })
            .collect()
    }

    /// One tile as a camera writes it, straight from T.81.
    fn coded(samples: &[u16], x0: usize, y0: usize) -> Vec<u8> {
        let (w, h) = (GRID.tile_width / 2, GRID.tile_height / 2);
        let mut out = vec![0xff, 0xd8, 0xff, 0xc4, 0, 34, 0];
        out.extend(COUNTS);
        out.extend(0..15);
        out.extend([0xff, 0xc3, 0, 20, DEPTH as u8, 0, h as u8, 0, w as u8, 4]);
        (0..4).for_each(|c| out.extend([c, 0x11, 0]));
        out.extend([0xff, 0xda, 0, 14, 4]);
        (0..4).for_each(|c| out.extend([c, 0]));
        out.extend([1, 0, 0]);
        let (mut codes, mut code) = (Vec::new(), 0u32);
        for (len, n) in (1..).zip(COUNTS) {
            for _ in 0..n {
                codes.push((code, len));
                code += 1;
            }
            code <<= 1;
        }
        let at = |x: usize, y: usize, c: usize| samples[(y0 + 2 * y + c / 2) * GRID.width + x0 + 2 * x + c % 2] as i32;
        let mut bits = Vec::new();
        let mut put = |v: u32, n: u32| bits.extend((0..n).rev().map(|i| v >> i & 1 == 1));
        for y in 0..h {
            for x in 0..w {
                for c in 0..4 {
                    let told = if x > 0 { at(x - 1, y, c) } else if y > 0 { at(0, y - 1, c) } else { 1 << (DEPTH - 1) };
                    let d = at(x, y, c) - told;
                    let size = 32 - d.unsigned_abs().leading_zeros();
                    let (code, len) = codes[size as usize];
                    put(code, len);
                    put(if d < 0 { d + (1 << size) - 1 } else { d } as u32, size);
                }
            }
        }
        for byte in bits.chunks(8) {
            let byte = (0..8).fold(0, |b, i| b << 1 | *byte.get(i).unwrap_or(&true) as u8);
            out.push(byte);
            if byte == 0xff {
                out.push(0);
            }
        }
        out.extend([0xff, 0xd9]);
        out
    }

    fn file() -> (Vec<u16>, Vec<u8>, Vec<Range<usize>>) {
        let samples = made_up();
        let (mut data, mut tiles) = (Vec::new(), Vec::new());
        for y in (0..GRID.height).step_by(GRID.tile_height) {
            for x in (0..GRID.width).step_by(GRID.tile_width) {
                let from = data.len();
                data.extend(coded(&samples, x, y));
                tiles.push(from..data.len());
            }
        }
        (samples, data, tiles)
    }

    #[test]
    fn what_was_coded_comes_back() {
        let (samples, data, tiles) = file();
        assert!(data.windows(2).any(|b| b == [0xff, 0]), "no stuffed byte to skip");
        assert!(unpack(&data, &tiles, GRID, &go).unwrap() == samples);
        assert_eq!(unpack(&data, &tiles, GRID, &|| true), Err(Refused::Stopped));
    }

    /// Whatever the bytes are there is an answer, and one cut short anywhere is refused.
    #[test]
    fn damage_is_refused_or_harmless() {
        let (_, data, tiles) = file();
        let last = tiles.last().unwrap().clone();
        for end in last.start..last.end - 2 {
            let mut tiles = tiles.clone();
            tiles.last_mut().unwrap().end = end;
            assert!(unpack(&data, &tiles, GRID, &go).is_err(), "{end} of {last:?}");
        }
        for i in 0..data.len() {
            for with in [0, 0xff, data[i] ^ 1, data[i] ^ 0x80] {
                let mut data = data.clone();
                data[i] = with;
                let _ = unpack(&data, &tiles, GRID, &go);
            }
        }
        #[allow(clippy::reversed_empty_ranges)]
        for bad in [0..usize::MAX, usize::MAX - 1..usize::MAX, 9..3] {
            let mut tiles = tiles.clone();
            tiles[1] = bad;
            assert!(unpack(&data, &tiles, GRID, &go).is_err());
        }
        for grid in [
            Grid { width: 0, ..GRID },
            Grid { width: usize::MAX, height: usize::MAX, ..GRID },
            Grid { tile_width: 0, ..GRID },
            Grid { tile_height: 7, ..GRID },
            Grid { height: 16, ..GRID },
            Grid { height: 20, ..GRID },
        ] {
            assert!(unpack(&data, &tiles, grid, &go).is_err(), "{grid:?}");
        }
        assert_eq!(ranges(&[5, 9], &[1], 0), None);
        assert_eq!(ranges(&[5, 9], &[1, 2], 6), None);
        assert_eq!(ranges(&[5, u32::MAX], &[1, u32::MAX], 5), Some(vec![0..1, 0xffff_fffa..0x1_ffff_fff9]));
    }
}

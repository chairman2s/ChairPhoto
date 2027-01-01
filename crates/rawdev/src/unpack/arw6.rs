//! Sony's lossy ARW 6 ("Compressed RAW 2": Compressed and Compressed HQ of the A7R VI), from
//! the strip of data in the file to sensor values.
//!
//! The format is as LibRaw's `sony_arw6.cpp` reads it (Copyright 2026 LibRaw LLC and Jiang
//! Yaogeng, here under its LGPL-2.1 option): this does the same sums in another order, on
//! every core. In short:
//!
//! - A strip holds up to 16 *tiles* that are coded on their own. A tile is three pictures of
//!   half its width and height (green, and red and blue less green), each taken apart by a 5/3
//!   wavelet into three levels of detail and a small rest, and a fourth level that makes the
//!   two greens out of the one.
//! - These lie in 13 *packets* (group 0 the rests, 1 to 3 the levels, 4 the greens), and a
//!   packet is a list of *records* of a few rows each. **Every record can be read without the
//!   others**, which is what makes this quick: they are shared out over the cores.
//! - Then the levels are put together, the last ones in bands of rows that stay in a core's own
//!   memory, down to the finished values.
//!
//! LibRaw also reads tiles whose height is a multiple of 16, which lie differently in the
//! records. No file at hand has one, so they are refused here.

use super::{arw6_curve::CURVE, be16, be32, known, Answer, Canvas, Refused, MOST_SAMPLES};
use crate::wide::wide;
use crate::Stop;
use rayon::prelude::*;

/// Where the first tile begins.
const FIRST: usize = 0x200;
/// The head of a tile.
const HEAD: usize = 0x80;
/// Half the range of the curve's codes: the values coded are around 0.
const MIDDLE: i32 = 2048;
/// Rows of the half-sized pictures that are finished in one go.
const BAND: usize = 32;

/// The pictures a tile is made of. Red and blue are coded as what they have beyond green.
const COLOURS: [usize; 3] = [GREEN, RED, BLUE];
const GREEN: usize = 0;
const RED: usize = 1;
const BLUE: usize = 2;

/// The sensor values, rows of `width`. `strip` is the file's one strip of sensor data.
pub fn unpack(strip: &[u8], width: usize, height: usize, stop: Stop) -> Answer<Vec<u16>> {
    known(width > 0 && height > 0 && width.checked_mul(height).is_some_and(|n| n <= MOST_SAMPLES), "the size")?;
    let tiles = tiles(strip, width, height)?;
    let packets = tiles.iter().map(Tile::packets).collect::<Answer<Vec<_>>>()?;
    let go_on = || if stop() { Err(Refused::Stopped) } else { Ok(()) };

    let mut values: Vec<Vec<Vec<i16>>> = packets.iter().map(|of| of.iter().map(|p| vec![0i16; p.room()]).collect()).collect();
    let records: Vec<(&Packet, usize, &mut [i16])> = packets
        .iter()
        .flatten()
        .zip(values.iter_mut().flatten())
        .flat_map(|(p, values)| p.records.iter().zip(values.chunks_exact_mut(p.record_room())).enumerate().map(move |(i, (_, to))| (p, i, to)))
        .collect();
    records.into_par_iter().try_for_each(|(p, i, to)| {
        go_on()?;
        p.read(i, to)
    })?;

    // The rest and the two smaller levels of every picture, whole.
    let small = packets.par_iter().zip(&values).map(|(packets, values)| {
        let picture = |colour: usize| {
            let mut ll = rest(&packets[colour], &values[colour]);
            for group in [1, 2] {
                go_on()?;
                let at = 3 * group + colour;
                let level = Level::new(&ll, &packets[at], &values[at], group, colour)?;
                let mut next = Plane::new(level.out_rows(), 2 * ll.width);
                let width = next.width;
                next.data.par_chunks_mut(width * BAND).enumerate().for_each_init(Room::default, |room, (i, out)| level.rows(i * BAND, out, room));
                ll = next;
            }
            Ok(ll)
        };
        COLOURS.into_par_iter().map(picture).collect::<Answer<Vec<Plane>>>()
    });
    let small = small.collect::<Answer<Vec<_>>>()?;

    // The largest level, the two greens and the finished values, band by band.
    let mut last = Vec::new();
    for (((tile, packets), values), small) in tiles.iter().zip(&packets).zip(&values).zip(&small) {
        let level = |colour: usize| Level::new(&small[colour], &packets[9 + colour], &values[9 + colour], 3, colour);
        last.push(Last::new(tile, [level(GREEN)?, level(RED)?, level(BLUE)?], &packets[12], &values[12])?);
    }
    let bands: Vec<(&Last, usize)> = last.iter().flat_map(|l| (0..l.tile.height / 2).step_by(BAND).map(move |y| (l, y))).collect();
    let mut out = vec![0u16; width * height];
    let canvas = Canvas::new(&mut out, width);
    bands.into_par_iter().try_for_each_init(Default::default, |room: &mut (Room, LastRoom), (l, y0)| {
        go_on()?;
        // SAFETY: `out` is alive, and no two tiles and no two bands of one share a row's place.
        l.band(y0, room, |x, y, row| unsafe { canvas.put(x, y, row) });
        Ok(())
    })?;
    Ok(out)
}

// ── What lies where ─────────────────────────────────────────────────────────

/// A part of the readout that is coded on its own.
struct Tile<'a> {
    data: &'a [u8],
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

/// The tiles of a strip, which cover the readout without a gap and without lying on each other.
fn tiles(strip: &[u8], width: usize, height: usize) -> Answer<Vec<Tile<'_>>> {
    let le32 = |at: usize| strip.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize).ok_or(Refused::Unknown("cut short"));
    let count = le32(0)?;
    known((1..=16).contains(&count), "the number of tiles")?;
    let mut tiles: Vec<Tile> = Vec::with_capacity(count);
    for i in 0..count {
        let entry = 8 + i * 0x18;
        let (start, x, y, w, h) = (le32(entry)?, le32(entry + 8)?, le32(entry + 12)?, le32(entry + 16)?, le32(entry + 20)?);
        known(start >= FIRST, "a tile within the list of tiles")?;
        let data = strip.get(start..).filter(|d| d.len() > HEAD).ok_or(Refused::Unknown("a tile outside the strip"))?;
        known(data.starts_with(b"A000") || data.starts_with(b"0000"), "the head of a tile")?;
        let (c, e) = (be16(data, 12)?, be16(data, 14)?);
        known(c >> 4 & 0x3f == 16 && e >> 13 == 3 && e >> 10 & 3 == 3, "the way a tile is coded")?;
        known((w, h) == (be16(data, 8)? as usize, 2 * be16(data, 10)? as usize), "the size of a tile")?;
        known(w >= 64 && w % 16 == 0 && h >= 64 && h % 16 != 0, "the size of a tile")?;
        known(x.checked_add(w).is_some_and(|r| r <= width) && y.checked_add(h).is_some_and(|b| b <= height), "a tile outside the readout")?;
        let apart = |t: &Tile| x + w <= t.x || t.x + t.width <= x || y + h <= t.y || t.y + t.height <= y;
        known(tiles.iter().all(apart), "tiles on each other")?;
        let groups = group_lengths(data)?;
        let length = HEAD + groups.iter().sum::<usize>();
        let data = data.get(..length).ok_or(Refused::Unknown("a tile outside the strip"))?;
        tiles.push(Tile { data, x, y, width: w, height: h });
    }
    known(tiles.iter().map(|t| t.width * t.height).sum::<usize>() == width * height, "a readout with holes")?;
    Ok(tiles)
}

/// Where the 24-bit numbers of the tile's head and its directories lie in a line of 16 bytes.
const NUMBERS: [usize; 5] = [0, 3, 6, 9, 12];

/// How long each of the five groups of packets is.
fn group_lengths(tile: &[u8]) -> Answer<[usize; 5]> {
    let mut lengths = [0; 5];
    for (length, at) in lengths.iter_mut().zip(NUMBERS) {
        *length = (be32(tile, 0x10 + at)? >> 4 & 0x0fff_fff0) as usize;
    }
    Ok(lengths)
}

impl<'a> Tile<'a> {
    /// The 13 packets: of groups 0 to 3 one for each of [`COLOURS`], of group 4 one.
    fn packets(&self) -> Answer<Vec<Packet<'a>>> {
        let mut packets = Vec::with_capacity(13);
        let (mut line, mut start) = (0x30, HEAD);
        for (group, group_length) in group_lengths(self.data)?.into_iter().enumerate() {
            let n = (*self.data.get(line).ok_or(Refused::Unknown("cut short"))? & 0x0f) as usize;
            let wanted = if group == 4 { 1 } else { COLOURS.len() };
            known((wanted..=9).contains(&n), "the number of packets")?;
            let mut at = start;
            for i in 0..n {
                let place = line + 0x10 * (i / 5) + NUMBERS[i % 5];
                let length = ((be32(self.data, place)? & 0x00ff_ffff) << 4) as usize;
                let data = self.data.get(at..at + length).ok_or(Refused::Unknown("a packet outside its tile"))?;
                if i < wanted {
                    packets.push(Packet::new(data, group, self.width, self.height)?);
                }
                at += length;
            }
            known(at - start <= group_length, "packets longer than their group")?;
            start += group_length;
            line += if n >= 5 { 0x20 } else { 0x10 };
        }
        Ok(packets)
    }
}

/// One or three wavelet bands of one picture, in records that can be read one by one.
struct Packet<'a> {
    data: &'a [u8],
    group: usize,
    records: Vec<Record>,
    bands: usize,
    /// Rows of each band that a record holds.
    rows: usize,
    /// Rows of each band in all.
    height: usize,
    width: usize,
}

struct Record {
    at: usize,
    length: usize,
    shifts: [u32; 3],
}

impl<'a> Packet<'a> {
    fn new(data: &'a [u8], group: usize, tile_width: usize, tile_height: usize) -> Answer<Packet<'a>> {
        let head: &[u8; 16] = data.first_chunk().ok_or(Refused::Unknown("cut short"))?;
        let control = be16(head, 0)? as usize;
        let extra = (be32(head, 1)? & 0x00ff_ffff) as usize;
        let count = be16(head, 7)? as usize;
        let bands = (head[6] >> 6) as usize;
        known(head[5] == 0x40 && head[6] & 0x3f == 0 && head[9..] == [0x10, 0, 0, 0, 0, 0, 0], "the head of a packet")?;
        let expected = if group == 0 || group == 4 { 1 } else { 3 };
        known(bands == expected && count > 0, "the head of a packet")?;
        let (control, all) = ((control + 1) << 4, (control + 1 + extra) << 4);
        known(all == data.len(), "the length of a packet")?;
        let (rows, width) = match group {
            0 => (1, tile_width / 16),
            4 => (8, tile_width / 2),
            _ => (1 << (group - 1), tile_width >> (5 - group)),
        };
        // The list may end one record early; what is not there is 0.
        let whole = tile_height.div_ceil(16) + 1;
        known(count == whole || count + 1 == whole, "the number of records")?;
        let mut at = control;
        let mut records = Vec::with_capacity(count);
        // 16 bits for the length and 4 for each band's shift.
        let bits = 16 + 4 * bands;
        for i in 0..count {
            let from = 128 + i * bits;
            let line = (be32(data, from / 8)? << (from % 8)) >> (32 - bits);
            let length = (line >> (4 * bands)) as usize;
            let shifts = std::array::from_fn(|b| if b < bands { line >> (4 * (bands - 1 - b)) & 15 } else { 0 });
            known(at + length <= data.len(), "a record outside its packet")?;
            records.push(Record { at, length, shifts });
            at += length;
        }
        Ok(Packet { data, group, records, bands, rows, height: whole * rows, width })
    }

    /// Values from one row of a band to the next: a whole number of fours.
    fn stride(&self) -> usize {
        self.width.next_multiple_of(4)
    }

    fn record_room(&self) -> usize {
        self.bands * self.rows * self.stride()
    }

    fn room(&self) -> usize {
        self.record_room() * (self.height / self.rows)
    }

    /// Row `y` of a band, in the `values` that the records were read into.
    fn row<'v>(&self, values: &'v [i16], band: usize, y: usize) -> &'v [i16] {
        let from = y / self.rows * self.record_room() + (band * self.rows + y % self.rows) * self.stride();
        &values[from..from + self.width]
    }

    /// Whether row `y` of a band has a part in the picture.
    fn is_used(&self, band: usize, y: usize) -> bool {
        // Of the picture that this level starts from.
        let h = rows_before(self.group, self.height / self.rows);
        match (self.group, band) {
            (0, _) => (1..=h).contains(&y),
            (1, 2) => (1..=h).contains(&y),
            (1, _) => (1..=h + 1).contains(&y),
            (2, 0) => y <= h + 1,
            (2, _) => (2..=h).contains(&y),
            (3, 0) => y <= h + 4 && y != 3,
            (3, _) => (4..=h + 1).contains(&y),
            _ => y < 2 || (8..=h + 5).contains(&y),
        }
    }

    /// Read record `i` into its rows, which hold zeros: up to the last that is used.
    fn read(&self, i: usize, to: &mut [i16]) -> Answer<()> {
        let record = &self.records[i];
        if record.length == 0 {
            return Ok(());
        }
        let used = |n: usize| self.is_used(n / self.rows, i * self.rows + n % self.rows);
        let Some(last) = (0..self.bands * self.rows).rev().find(|n| used(*n)) else { return Ok(()) };
        // It may be read up to the next whole 16 bytes. What is not there is 0.
        let data = &self.data[record.at..];
        let end = 8 * record.length.next_multiple_of(16);
        let mut bits = Bits { data, at: 0 };
        let mut rows = to.chunks_exact_mut(self.stride()).enumerate().take(last + 1);
        if rows.all(|(n, row)| bits.row(row, record.shifts[n / self.rows]) && bits.at <= end) {
            return Ok(());
        }
        // The first and the last record hold fewer rows than the others. LibRaw reads on as if
        // they held them all, until nothing is left; what comes of that is in its outcome, and
        // some of it in rows at the lower edge that are used.
        let mut bits = Ending { data, at: 0, end, over: false };
        let mut wide = vec![0i32; self.stride()];
        for (n, row) in to.chunks_exact_mut(self.stride()).enumerate().take(last + 1) {
            bits.row(&mut wide, record.shifts[n / self.rows]);
            for (to, v) in row.iter_mut().zip(&wide) {
                *to = *v as i16;
                // No camera writes such a value.
                known(*to as i32 == *v || !used(n), "damaged values")?;
            }
        }
        Ok(())
    }
}

/// Rows of the picture that the level of `group` starts from, in a tile whose packets have
/// room for `records` records.
fn rows_before(group: usize, records: usize) -> usize {
    let rest = records - 2;
    match group {
        0 | 1 => rest,
        2 => 2 * rest + 1,
        3 => 4 * rest + 2,
        _ => 8 * rest + 4,
    }
}

// ── The coded values ────────────────────────────────────────────────────────

struct Bits<'a> {
    data: &'a [u8],
    /// In bits.
    at: usize,
}

impl Bits<'_> {
    /// The next bits from the top, at least 57 of them. Behind the end there are zeros.
    #[inline(always)]
    fn next(&self) -> u64 {
        let rest = self.data.get(self.at / 8..).unwrap_or_default();
        let eight = match rest.first_chunk::<8>() {
            Some(b) => u64::from_be_bytes(*b),
            None => rest.iter().enumerate().fold(0, |v, (i, b)| v | (*b as u64) << (56 - 8 * i)),
        };
        eight << (self.at % 8)
    }

    /// How many bits the coming four values have, when the last ones had `width`. At most 24
    /// bits are read for any width that there is.
    #[inline(always)]
    fn width(&self, next: u64, width: u32) -> (u32, u32) {
        match next >> 62 {
            0 | 1 => (width, 1),
            // More: one, and one for each 0 before the next 1.
            2 => {
                let zeros = (next << 2).leading_zeros();
                (width + zeros + 1, zeros + 3)
            }
            // Fewer, counted in the same way, but after the last that can be there is no 1.
            _ => {
                let zeros = (next << 2).leading_zeros();
                let most = width.saturating_sub(1);
                if zeros < most { (width - zeros - 1, zeros + 3) } else { (0, most + 2) }
            }
        }
    }

    /// One row of values, four at a time. `false` for what no camera writes.
    #[inline(always)]
    fn row(&mut self, to: &mut [i16], shift: u32) -> bool {
        let mut fours = to.as_chunks_mut::<4>().0.iter_mut();
        let (mut width, read) = self.width(self.next(), 0);
        self.at += read as usize;
        loop {
            if width == 0 {
                let left = fours.len();
                let run = self.zeros(left);
                if run >= left {
                    return true;
                }
                // Skips that many.
                fours.nth(run - 1);
                let zeros = self.next().leading_zeros();
                width = zeros + 1;
                self.at += zeros as usize + 1;
            }
            // More would not fit 16 bits; the codes have 12, and their differences little more.
            if width + shift > 15 {
                return false;
            }
            let Some(four) = fours.next() else { return true };
            let next = self.next();
            let mut x = [0u32; 4];
            if width <= 14 {
                for (i, x) in (0..).zip(&mut x) {
                    *x = ((next << (i * width)) >> (64 - width)) as u32;
                }
            } else {
                for (i, x) in (0..).zip(&mut x) {
                    let next = Bits { data: self.data, at: self.at + i * width as usize }.next();
                    *x = (next >> (64 - width)) as u32;
                }
            }
            self.at += 4 * width as usize;
            let mut next = self.next();
            if fours.len() > 0 {
                let read;
                (width, read) = self.width(next, width);
                if width > 19 {
                    return false;
                }
                next <<= read;
                self.at += read as usize;
            }
            // Then a sign for each that is not 0.
            for (to, x) in four.iter_mut().zip(x) {
                let there = (x != 0) as u32;
                let size = if shift > 0 { ((2 * x + 1) << (shift - 1)) - (x & 1) } else { x } as i32 * there as i32;
                let minus = -((next >> 63) as i32 & there as i32);
                *to = ((size ^ minus) - minus) as i16;
                next <<= there;
                self.at += there as usize;
            }
        }
    }

    /// How many fours of zeros come now, of `left`.
    #[inline(always)]
    fn zeros(&mut self, left: usize) -> usize {
        if left <= 1 {
            return left;
        }
        let most = usize::BITS - (left - 1).leading_zeros();
        let next = self.next();
        let zeros = next.leading_zeros();
        if zeros >= most {
            self.at += most as usize;
            return left;
        }
        let more = (next << (zeros + 1)) >> 1 >> (63 - zeros);
        self.at += 2 * zeros as usize + 1;
        ((1 << zeros) + more as usize).min(left)
    }
}

/// [`Bits`] of a record that ends before its rows do, read bit by bit in the very steps that
/// LibRaw takes: a value cut off by the end keeps the bits it has, and after it all is 0.
struct Ending<'a> {
    data: &'a [u8],
    at: usize,
    end: usize,
    /// Something was asked for behind the end, or there was a width that cannot be.
    over: bool,
}

impl Ending<'_> {
    fn bits(&mut self, n: u32) -> u32 {
        let mut v = 0;
        for left in (0..n).rev() {
            if self.at >= self.end {
                self.over = true;
                return v << (left + 1);
            }
            let byte = self.data.get(self.at / 8).copied().unwrap_or(0);
            v = v << 1 | (byte >> (7 - self.at % 8) & 1) as u32;
            self.at += 1;
        }
        v
    }

    /// The zeros before the next 1, and one.
    fn zeros_and_one(&mut self) -> u32 {
        let mut n = 1;
        while !self.over && self.bits(1) == 0 && !self.over {
            n += 1;
        }
        n
    }

    fn width(&mut self, width: u32) -> u32 {
        if self.bits(1) == 0 || self.over {
            return width;
        }
        if self.bits(1) == 0 || self.over {
            return width + self.zeros_and_one();
        }
        (1..width).find(|_| self.bits(1) == 1).map_or(0, |less| width - less)
    }

    fn zeros(&mut self, left: usize) -> usize {
        if left <= 1 {
            return left;
        }
        let most = usize::BITS - (left - 1).leading_zeros();
        let mut zeros = 0;
        while self.bits(1) == 0 {
            zeros += 1;
            if self.over || zeros == most {
                return left;
            }
        }
        if 1 << zeros >= left { left } else { ((1 << zeros) + self.bits(zeros) as usize).min(left) }
    }

    fn row(&mut self, to: &mut [i32], shift: u32) {
        to.fill(0);
        let mut width = self.width(0);
        let fours = to.as_chunks_mut::<4>().0;
        let (mut i, n) = (0, fours.len());
        while i < n {
            self.over |= width > 19;
            if self.over {
                return;
            }
            if width == 0 {
                i += self.zeros(n - i);
                if i < n {
                    width = self.zeros_and_one();
                }
                continue;
            }
            for to in &mut fours[i] {
                let x = self.bits(width) as u64;
                *to = if shift > 0 && x > 0 { ((2 * x + 1) << (shift - 1)) - (x & 1) } else { x } as i32;
            }
            if i + 1 < n {
                width = self.width(width);
            }
            for to in &mut fours[i] {
                if *to > 0 && self.bits(1) == 1 {
                    *to = -*to;
                }
            }
            i += 1;
        }
    }
}

// ── The wavelet ─────────────────────────────────────────────────────────────

/// A picture on its way. Its values stay far from the ends of 32 bits: a rest is at most 2²⁷,
/// 4096 steps of 16 bits, and each of three levels adds less than 2²⁰ to that.
struct Plane {
    data: Vec<i32>,
    rows: usize,
    width: usize,
}

impl Plane {
    fn new(rows: usize, width: usize) -> Plane {
        Plane { data: vec![0; rows * width], rows, width }
    }

    fn row(&self, y: usize) -> &[i32] {
        &self.data[y * self.width..][..self.width]
    }
}

/// The small rest of a picture: each value is told from the one left of it. The first row is
/// not part of the picture.
fn rest(p: &Packet, values: &[i16]) -> Plane {
    let mut out = Plane::new(p.height - 2, p.width);
    for (y, row) in out.data.chunks_exact_mut(p.width).enumerate() {
        let mut sum = 0i32;
        for (to, d) in row.iter_mut().zip(p.row(values, 0, y + 1)) {
            sum += *d as i32;
            *to = sum;
        }
    }
    out
}

/// One step of putting a picture together: from `ll` and three bands of detail to twice the
/// width and height.
struct Level<'a> {
    ll: &'a Plane,
    packet: &'a Packet<'a>,
    values: &'a [i16],
    group: usize,
    /// Which values of the outermost rows are rounded away from 0 by half a step.
    odd: bool,
    /// The first row out is one of detail, and so is the last when `ll` has one row less.
    leading: bool,
    /// Rows of the upright detail.
    high_rows: usize,
}

/// A thread's memory for some rows of a level.
#[derive(Default)]
struct Room {
    /// Upright detail of the left and of the right half, then the rows between it.
    planes: [Vec<i32>; 4],
    /// One of each half, and one for [`across`].
    lines: [Vec<i32>; 3],
}

/// Which of the two halves [`Level::upright`] and its neighbours are about.
const LEFT: usize = 0;
const RIGHT: usize = 1;

impl<'a> Level<'a> {
    fn new(ll: &'a Plane, packet: &'a Packet<'a>, values: &'a [i16], group: usize, colour: usize) -> Answer<Level<'a>> {
        let needed = ll.rows + [2, 3, 5][group - 1];
        known(ll.rows >= 2 && packet.height >= needed && packet.width == ll.width, "the rows of a level")?;
        Ok(Level { ll, packet, values, group, odd: group == 3 && colour != GREEN, leading: group < 3, high_rows: ll.rows + (group == 1) as usize })
    }

    fn out_rows(&self) -> usize {
        self.ll.rows + self.high_rows
    }

    /// Row `y` of the detail across, which goes with `ll`. In the two larger levels the first
    /// rows of the packet hold what belongs to the picture's upper edge.
    fn beside(&self, y: usize) -> &'a [i16] {
        let at = match self.group {
            1 => y + 1,
            2 => y + 2,
            _ if y == 0 => 0,
            _ => y + 3,
        };
        self.packet.row(self.values, 0, at)
    }

    /// Row `y` of the upright detail of a half, into `to`.
    fn upright(&self, half: usize, y: usize, to: &mut [i32]) {
        let h = self.ll.rows;
        // The rows at the edges lie in other bands, and those of the right half are coarser.
        let (band, at, edge) = match (self.group, half) {
            (1, _) if y == h => (half, h + 1, false),
            (1, _) => (1 + half, y + 1, false),
            (2, _) if y == 0 => (0, half, half == RIGHT),
            (2, _) => (1 + half, y + 1, false),
            _ if y == 0 => (0, 1 + half, half == RIGHT),
            _ if y == h - 1 => (0, h + 3 + half, half == RIGHT),
            _ => (1 + half, y + 3, false),
        };
        let from = self.packet.row(self.values, band, at);
        if edge {
            coarse(to, from, self.odd);
        } else {
            widen(to, from);
        }
    }

    /// The rows from `first` on, as many as `out` has room for.
    fn rows(&self, first: usize, out: &mut [i32], room: &mut Room) {
        let (w, h) = (self.ll.width, self.ll.rows);
        let end = first + out.len() / (2 * w);
        // The rows between the detail that are needed, and the detail that they need.
        let low = (first / 2).saturating_sub(1).min(h - 1)..((end - 1) / 2 + 2).min(h);
        let high = low.start.saturating_sub(1)..(low.end + 1).min(self.high_rows);
        let Room { planes: [left_high, right_high, left, right], lines: [left_line, right_line, line] } = room;
        for v in [&mut *left_line, &mut *right_line, &mut *line] {
            v.resize(w, 0);
        }
        for (half, to) in [(LEFT, &mut *left_high), (RIGHT, &mut *right_high)] {
            to.resize(high.len() * w, 0);
            for (y, to) in high.clone().zip(to.chunks_exact_mut(w)) {
                self.upright(half, y, to);
            }
        }
        let at = |y: usize| (y - high.start) * w..(y - high.start + 1) * w;
        for v in [&mut *left, &mut *right] {
            v.resize(low.len() * w, 0);
        }
        for ((y, left), right) in low.clone().zip(left.chunks_exact_mut(w)).zip(right.chunks_exact_mut(w)) {
            let (a, b) = if self.leading { (y, (y + 1).min(self.high_rows - 1)) } else { (y.saturating_sub(1), y) };
            lower(left, self.ll.row(y), &left_high[at(a)], &left_high[at(b)]);
            widen(right_line, self.beside(y));
            lower(right, right_line, &right_high[at(a)], &right_high[at(b)]);
        }
        let low_at = |y: usize| (y - low.start) * w..(y - low.start + 1) * w;
        for (r, out) in (first..end).zip(out.chunks_exact_mut(2 * w)) {
            let y = r / 2;
            if (r % 2 == 1) == self.leading {
                across(out, &left[low_at(y)], &right[low_at(y)], line);
                continue;
            }
            let (a, b) = if self.leading { (y.saturating_sub(1), y.min(h - 1)) } else { (y, (y + 1).min(h - 1)) };
            upper(left_line, &left_high[at(y)], &left[low_at(a)], &left[low_at(b)]);
            upper(right_line, &right_high[at(y)], &right[low_at(a)], &right[low_at(b)]);
            across(out, left_line, right_line, line);
        }
    }
}

#[inline(always)]
fn widen_all(to: &mut [i32], from: &[i16]) {
    to.iter_mut().zip(from).for_each(|(t, f)| *t = *f as i32);
}
wide!(fn widen(to: &mut [i32], from: &[i16]) = widen_all);

/// Twice the values, and one more away from 0 for those that are odd, or for those that are not.
fn coarse(to: &mut [i32], from: &[i16], odd: bool) {
    for (t, f) in to.iter_mut().zip(from) {
        let f = *f as i32;
        *t = 2 * f + if (f % 2 != 0) == odd { f.signum() } else { 0 };
    }
}

#[inline(always)]
fn lower_all(to: &mut [i32], low: &[i32], a: &[i32], b: &[i32]) {
    for (((t, l), a), b) in to.iter_mut().zip(low).zip(a).zip(b) {
        *t = l - ((a + b + 2) >> 2);
    }
}
wide!(fn lower(to: &mut [i32], low: &[i32], a: &[i32], b: &[i32]) = lower_all);

#[inline(always)]
fn upper_all(to: &mut [i32], high: &[i32], a: &[i32], b: &[i32]) {
    for (((t, h), a), b) in to.iter_mut().zip(high).zip(a).zip(b) {
        *t = h + ((a + b) >> 1);
    }
}
wide!(fn upper(to: &mut [i32], high: &[i32], a: &[i32], b: &[i32]) = upper_all);

/// A row of twice the width from its two halves, the plain one and the one of detail.
#[inline(always)]
fn across_all(out: &mut [i32], low: &[i32], high: &[i32], even: &mut [i32]) {
    let w = even.len();
    let (out, low, high) = (&mut out.as_chunks_mut::<2>().0[..w], &low[..w], &high[..w]);
    even[0] = low[0] - ((2 * high[0] + 2) >> 2);
    for (((e, l), a), b) in even[1..].iter_mut().zip(&low[1..]).zip(high).zip(&high[1..]) {
        *e = l - ((a + b + 2) >> 2);
    }
    for (((out, e), next), h) in out.iter_mut().zip(&*even).zip(&even[1..]).zip(high) {
        *out = [*e, h + ((e + next) >> 1)];
    }
    let e = even[w - 1];
    out[w - 1] = [e, high[w - 1] + e];
}
wide!(fn across(out: &mut [i32], low: &[i32], high: &[i32], even: &mut [i32]) = across_all);

// ── The finished values ─────────────────────────────────────────────────────

/// What the last band of rows of a tile is made from.
struct Last<'a> {
    tile: &'a Tile<'a>,
    levels: [Level<'a>; 3],
    /// What tells the two greens of a square apart.
    greens: &'a Packet<'a>,
    values: &'a [i16],
    rows: usize,
}

/// A thread's memory for a band.
#[derive(Default)]
struct LastRoom {
    colours: [Vec<i32>; 3],
    /// The difference of the greens in two rows, and the greens beside blue in two.
    lines: [Vec<i32>; 4],
    even: Vec<i32>,
    top: Vec<u16>,
    bottom: Vec<u16>,
}

impl<'a> Last<'a> {
    fn new(tile: &'a Tile<'a>, levels: [Level<'a>; 3], greens: &'a Packet<'a>, values: &'a [i16]) -> Answer<Last<'a>> {
        let rows = levels[GREEN].out_rows();
        known(rows >= tile.height / 2 && greens.height >= rows + 6 && greens.width == tile.width / 2, "the rows of a tile")?;
        known(levels.iter().all(|l| l.out_rows() == rows && 2 * l.ll.width == greens.width), "the rows of a tile")?;
        Ok(Last { tile, levels, greens, values, rows })
    }

    /// The values of up to [`BAND`] rows of squares from `y0` on, given to `put` row by row.
    fn band(&self, y0: usize, (room, last): &mut (Room, LastRoom), put: impl Fn(usize, usize, &[u16])) {
        let w = self.greens.width;
        let y1 = (y0 + BAND).min(self.tile.height / 2);
        let LastRoom { colours, lines: [apart, apart_before, odd, odd_next], even, top, bottom } = last;
        for (colour, to) in colours.iter_mut().enumerate() {
            // The greens of a row depend on the row below it.
            let end = if colour == GREEN { (y1 + 1).min(self.rows) } else { y1 };
            to.resize((end - y0) * w, 0);
            self.levels[colour].rows(y0, to, room);
        }
        for v in [&mut *apart, &mut *apart_before, &mut *odd, &mut *odd_next, &mut *even] {
            v.resize(w, 0);
        }
        for v in [&mut *top, &mut *bottom] {
            v.resize(2 * w, 0);
        }
        let apart_at = |y: usize| self.greens.row(self.values, 0, if y < 2 { y } else { y + 6 });
        let row = |colour: usize, y: usize| &colours[colour][(y - y0) * w..][..w];
        widen(apart_before, apart_at(y0.saturating_sub(1)));
        widen(apart, apart_at(y0));
        one_green(odd, row(GREEN, y0), apart, apart_before);
        for y in y0..y1 {
            // Above this row's `apart` now, and the next one's in its place afterwards.
            std::mem::swap(apart, apart_before);
            if y + 1 < self.rows {
                widen(apart, apart_at(y + 1));
                one_green(odd_next, row(GREEN, y + 1), apart, apart_before);
            } else {
                odd_next.copy_from_slice(odd);
            }
            other_green(even, apart_before, odd, odd_next);
            values(top, bottom, even, odd, row(RED, y), row(BLUE, y));
            put(self.tile.x, self.tile.y + 2 * y, top);
            put(self.tile.x, self.tile.y + 2 * y + 1, bottom);
            std::mem::swap(odd, odd_next);
        }
    }
}

/// The greens beside red, from the green of the squares and the difference around them.
#[inline(always)]
fn one_green_all(to: &mut [i32], green: &[i32], apart: &[i32], before: &[i32]) {
    let w = to.len();
    let (green, apart, before) = (&green[..w], &apart[..w], &before[..w]);
    let sums = apart.iter().zip(&apart[1..]).zip(before.iter().zip(&before[1..]));
    for ((to, g), ((a, b), (c, d))) in to.iter_mut().zip(green).zip(sums) {
        *to = (2 * g - ((a + b + c + d) >> 2)) >> 1;
    }
    to[w - 1] = (2 * green[w - 1] - ((2 * (apart[w - 1] + before[w - 1])) >> 2)) >> 1;
}
wide!(fn one_green(to: &mut [i32], green: &[i32], apart: &[i32], before: &[i32]) = one_green_all);

/// The greens beside blue, from the others around them.
#[inline(always)]
fn other_green_all(to: &mut [i32], apart: &[i32], odd: &[i32], next: &[i32]) {
    let w = to.len();
    let (apart, odd, next) = (&apart[..w], &odd[..w], &next[..w]);
    to[0] = apart[0] + ((2 * (odd[0] + next[0])) >> 2);
    let sums = odd.iter().zip(&odd[1..]).zip(next.iter().zip(&next[1..]));
    for ((to, s), ((a, b), (c, d))) in to[1..].iter_mut().zip(&apart[1..]).zip(sums) {
        *to = s + ((a + b + c + d) >> 2);
    }
}
wide!(fn other_green(to: &mut [i32], apart: &[i32], odd: &[i32], next: &[i32]) = other_green_all);

/// Two rows of the readout, red and green, then green and blue.
fn values(top: &mut [u16], bottom: &mut [u16], even: &[i32], odd: &[i32], red: &[i32], blue: &[i32]) {
    let value = |v: i32| CURVE[(v + MIDDLE).clamp(0, 4095) as usize];
    let held = |v: i32| v.clamp(-MIDDLE, 4095 - MIDDLE);
    let rows = top.as_chunks_mut::<2>().0.iter_mut().zip(bottom.as_chunks_mut::<2>().0);
    for ((top, bottom), ((e, o), (r, b))) in rows.zip(even.iter().zip(odd).zip(red.iter().zip(blue))) {
        let green = (held(*e) + held(*o)) >> 1;
        *top = [value(green + 2 * r), value(*o)];
        *bottom = [value(*e), value(green + 2 * b)];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (usize, usize) = (128, 72);

    fn go() -> bool {
        false
    }

    /// Two tiles side by side whose records are what `record` says for a packet and a place in it.
    fn strip(mut record: impl FnMut(usize, usize) -> Vec<u8>) -> Vec<u8> {
        let (w, h) = (SIZE.0 / 2, SIZE.1);
        let mut tiles = Vec::new();
        for _ in 0..2 {
            let (mut groups, mut lines, mut body) = ([0usize; 5], vec![0u8; 0x50], Vec::new());
            let number = |line: &mut [u8], i: usize, v: usize| line[NUMBERS[i] + 1..][..3].copy_from_slice(&(v as u32).to_be_bytes()[1..]);
            for p in 0..13 {
                let (group, bands) = (p / 3, if p < 3 || p == 12 { 1 } else { 3 });
                let records: Vec<Vec<u8>> = (0..h.div_ceil(16) + 1).map(|i| record(p, i)).collect();
                let mut head = vec![0, 0, 0, 0, 0, 0x40, (bands as u8) << 6, 0, records.len() as u8, 0x10, 0, 0, 0, 0, 0, 0];
                let mut list: Vec<u8> = records.iter().flat_map(|r| (r.len() as u16).to_be_bytes().into_iter().flat_map(|b| [b >> 4, b & 15]).chain(vec![0; bands])).collect();
                list.resize(list.len().next_multiple_of(32), 0);
                head.extend(list.chunks(2).map(|n| n[0] << 4 | n[1]));
                let mut all: Vec<u8> = records.concat();
                all.resize(all.len().next_multiple_of(16), 0);
                let control = head.len() as u16 / 16 - 1;
                head[..2].copy_from_slice(&control.to_be_bytes());
                head[2..5].copy_from_slice(&(all.len() as u32 / 16).to_be_bytes()[1..]);
                head.extend(all);
                groups[group] += head.len();
                lines[0x10 * group] = if group == 4 { 1 } else { 3 };
                number(&mut lines[0x10 * group..], p % 3, head.len() / 16);
                body.extend(head);
            }
            let mut tile = vec![0u8; 0x30];
            tile[..4].copy_from_slice(b"0000");
            tile[8..10].copy_from_slice(&(w as u16).to_be_bytes());
            tile[10..12].copy_from_slice(&(h as u16 / 2).to_be_bytes());
            tile[12..16].copy_from_slice(&[1, 0, 0x6c, 0]);
            for (i, g) in groups.into_iter().enumerate() {
                // A byte earlier than the numbers in the directories.
                number(&mut tile[0x0f..], i, g / 16);
            }
            tile.extend(lines);
            tile.extend(body);
            tiles.push(tile);
        }
        let mut out = vec![0u8; FIRST];
        out[0] = 2;
        for (i, tile) in tiles.iter().enumerate() {
            for (at, v) in [(0, out.len()), (8, i * w), (16, w), (20, h)] {
                out[8 + i * 0x18 + at..][..4].copy_from_slice(&(v as u32).to_le_bytes());
            }
            out.extend(tile);
        }
        out
    }

    /// Files without any detail: one value all over, by the curve.
    #[test]
    fn a_flat_file_is_flat() {
        let (w, h) = SIZE;
        let flat = unpack(&strip(|_, _| Vec::new()), w, h, &go).unwrap();
        assert_eq!(flat, vec![CURVE[MIDDLE as usize]; w * h]);
        // Green's rest: one four of 5 bits each to a row (100_0001), the first value 20, which is
        // told on along the row.
        let lit = unpack(&strip(|p, _| if p == GREEN { vec![0b1000_0011, 0b0100_0000, 0, 0] } else { Vec::new() }), w, h, &go).unwrap();
        assert_eq!(lit, vec![CURVE[MIDDLE as usize + 20]; w * h]);
        assert_eq!(unpack(&strip(|_, _| Vec::new()), w, h, &|| true), Err(Refused::Stopped));
    }

    /// The two readers of a record give the same where the quick one is content.
    #[test]
    fn a_row_reads_the_same_bit_by_bit() {
        let mut seed = 99u64;
        let mut same = 0;
        for round in 0..20_000u32 {
            let data: Vec<u8> = (0..96)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    (seed >> 11 & seed >> (11 + round % 4)) as u8
                })
                .collect();
            let (mut quick, mut slow) = (Bits { data: &data, at: 0 }, Ending { data: &data, at: 0, end: 8 * data.len(), over: false });
            for shift in [0, 1, 3] {
                let (mut a, mut b) = ([0i16; 24], [0i32; 24]);
                if !quick.row(&mut a, shift) || quick.at > slow.end {
                    break;
                }
                slow.row(&mut b, shift);
                assert_eq!((a.map(i32::from), quick.at, false), (b, slow.at, slow.over), "round {round}");
                same += 1;
            }
        }
        assert!(same > 10_000, "only {same} rows");
    }

    /// Whatever the bytes are there is an answer.
    #[test]
    fn damage_is_refused_or_harmless() {
        let (w, h) = SIZE;
        let mut seed = 7u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed >> 11
        };
        let (mut read, mut refused) = (0, 0);
        let mut count = |r: Answer<Vec<u16>>| match r {
            Ok(_) => read += 1,
            Err(_) => refused += 1,
        };
        // Any bits at all as records, with few ones and with many.
        for round in 0..3000 {
            let only = round % 13;
            count(unpack(&strip(|p, _| if p == only { (0..64).map(|_| (next() & next() >> (round % 5)) as u8).collect() } else { Vec::new() }), w, h, &go));
        }
        let good = strip(|_, i| vec![0x55; 16 * (i % 3)]);
        for i in (0..good.len()).filter(|i| i % 16 < 12) {
            for with in [0, 0xff, good[i] ^ 1, good[i] ^ 0x80] {
                let mut bad = good.clone();
                bad[i] = with;
                count(unpack(&bad, w, h, &go));
            }
        }
        for end in 0..good.len() {
            assert!(unpack(&good[..end], w, h, &go).is_err(), "cut at {end}");
        }
        assert!(read > 100 && refused > 100, "{read} read, {refused} refused: one side is not tried");
        for (w, h) in [(0, 0), (w, h + 2), (w + 2, h), (usize::MAX, usize::MAX), (w / 2, h)] {
            assert!(unpack(&good, w, h, &go).is_err(), "{w}x{h}");
        }
    }
}

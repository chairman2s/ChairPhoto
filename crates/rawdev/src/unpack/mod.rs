//! Two kinds of compressed sensor data, unpacked on every core: what Sony's newer cameras
//! write and LibRaw reads on one ([`arw6`], [`lossless`]).
//!
//! Both take bytes that come from a file, so from anywhere. They take only what they know in
//! every detail and answer [`Refused::Unknown`] to the rest, damaged data included; the caller
//! then lets LibRaw read the file, so what becomes of such a file is as it was. For what they
//! do take they give LibRaw's values to the bit (`raw::own` in the core holds them to it).

pub mod arw6;
mod arw6_curve;
pub mod lossless;

pub use arw6_curve::CURVE as ARW6_CURVE;

/// Why there are no sensor values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Not what this decoder knows, or damaged.
    Unknown(&'static str),
    /// The caller's `stop` said so.
    Stopped,
}

type Answer<T> = Result<T, Refused>;

/// More samples than any camera's file has: a size beyond it is damage.
const MOST_SAMPLES: usize = 1 << 28;

fn known(is: bool, what: &'static str) -> Answer<()> {
    if is { Ok(()) } else { Err(Refused::Unknown(what)) }
}

fn be32(b: &[u8], at: usize) -> Answer<u32> {
    let b = b.get(at..).and_then(|b| b.first_chunk::<4>()).ok_or(Refused::Unknown("cut short"))?;
    Ok(u32::from_be_bytes(*b))
}

fn be16(b: &[u8], at: usize) -> Answer<u16> {
    let b = b.get(at..).and_then(|b| b.first_chunk::<2>()).ok_or(Refused::Unknown("cut short"))?;
    Ok(u16::from_be_bytes(*b))
}

/// A readout that several threads fill at once, each its own rows and columns.
struct Canvas {
    at: *mut u16,
    len: usize,
    width: usize,
}

// SAFETY: the pointer is only written through, in `put`, whose callers keep to places of their own.
unsafe impl Sync for Canvas {}

impl Canvas {
    /// Over `samples`, rows of `width`, which must not be looked at while this is in use.
    fn new(samples: &mut [u16], width: usize) -> Canvas {
        Canvas { at: samples.as_mut_ptr(), len: samples.len(), width }
    }

    /// Write `row` at (`x`, `y`).
    ///
    /// # Safety
    /// The samples this was made over are alive, and no other thread writes to this place.
    unsafe fn put(&self, x: usize, y: usize, row: &[u16]) {
        let from = y * self.width + x;
        assert!(x + row.len() <= self.width && from + row.len() <= self.len);
        std::ptr::copy_nonoverlapping(row.as_ptr(), self.at.add(from), row.len());
    }
}

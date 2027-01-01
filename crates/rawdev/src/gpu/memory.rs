//! A picture where the card's memory may not do for it. Others use the same memory, the desktop
//! first of all, and how much they leave changes from one picture to the next. That is no fault
//! of the card: see [`Gpu::within`].

use super::device::{Gpu, Room};
use std::sync::TryLockError;
use std::time::{Duration, Instant};

/// How long a picture waits for the one before it, which may have been told to stop a moment ago.
const PATIENCE: Duration = Duration::from_secs(3);

/// Bytes a picture of `w` x `h` takes on the card at once at most, `tight` or not: so many of its
/// own size (four bytes a photosite), what grows with its width alone, and the network's maps and the memory to
/// copy through. A little more than is counted ([`Gpu::taken`]).
pub(super) fn need([w, h]: [usize; 2], tight: bool) -> u64 {
    let (w, h) = (w as u64, h as u64);
    if tight {
        13 * w * h + 12_000 * w + (110 << 20)
    } else {
        14 * w * h + 14_000 * w + (210 << 20)
    }
}

impl Gpu {
    /// Make a picture of `size` by `attempt`, which answers `None` where the card cannot go on.
    /// One at a time: two would need twice the memory.
    ///
    /// Where the memory runs out, all that is spare goes back and the picture is tried once more in smaller
    /// parts ([`Gpu::tight`]), if there is room for that. If not it is `None`, [`Gpu::lacked`] says
    /// so, and the card is as good as before. From then on each picture first asks for all it will
    /// need at once, which takes no time to speak of: so none is begun in vain, and the first one
    /// there is room for is the card's again.
    pub(crate) fn within<T>(&self, size: [usize; 2], stop: crate::Stop, mut attempt: impl FnMut() -> Option<T>) -> Option<T> {
        let since = Instant::now();
        let _turn = loop {
            match self.turn.try_lock() {
                Ok(turn) => break turn,
                Err(TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(TryLockError::WouldBlock) if stop() => return None,
                Err(TryLockError::WouldBlock) if since.elapsed() > PATIENCE => {
                    self.lack("the card is busy with another picture".into());
                    return None;
                }
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(2)),
            }
        };
        self.forget_lack();
        // The demosaic's answer is one piece.
        let piece = 8 * (size[0] * size[1]) as u64;
        if piece > self.piece() {
            self.lack(format!("the picture needs {piece} bytes in one piece, the card gives {}", self.piece()));
            return None;
        }
        let scarce = self.scarce();
        for tight in [false, true] {
            if (scarce || tight) && !self.holds(need(size, tight)) {
                continue;
            }
            self.be_tight(tight);
            let made = attempt();
            self.be_tight(false);
            if !self.ran_short() {
                self.be_scarce(tight);
                return made;
            }
            if self.lacked().is_none() {
                self.lack("the graphics card has too little free memory".into());
            }
            self.give_back();
        }
        self.be_scarce(true);
        None
    }

    /// Whether there are `bytes` bytes for a picture now.
    fn holds(&self, bytes: u64) -> bool {
        const PIECE: u64 = 64 << 20;
        let more = bytes.saturating_sub(self.held());
        self.uncounted(|| {
            let all: Option<Vec<Room>> = (0..more).step_by(PIECE as usize).map(|at| self.space((PIECE.min(more - at) / 4) as usize)).collect();
            drop(all);
            self.rest();
        });
        !self.ran_short()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::proof::photo;
    use crate::gpu::{apart, Pick};
    use crate::testing::CFAS;
    use crate::{develop_told, develop_told_on, Mosaic, Options, Told};

    /// Four tiles of the network, and groups everywhere.
    const SIDES: (usize, usize) = (1100, 900);

    fn own(test: &str) -> Option<Gpu> {
        crate::gpu::tests::card(test)?;
        Gpu::open(Pick::Any).map_err(|e| eprintln!("SKIPPED: {test} — {e}")).ok()
    }

    fn drawn(gpu: &Gpu, photo: &Mosaic) -> Told {
        (gpu.moved(), gpu.taken());
        develop_told_on(gpu, photo, &Options::default(), None, &|| false).unwrap()
    }

    fn most(gpu: &Gpu) -> u64 {
        gpu.taken().iter().map(|t| t.counted).max().unwrap()
    }

    /// Too little memory for the usual way, for any, and enough again: what there is room for is
    /// the card's, nothing else is even begun there, and nothing is ever wrong with it.
    #[test]
    fn too_little_memory_is_no_fault() {
        let Some(gpu) = own("too_little_memory_is_no_fault") else { return };
        let photo = photo(CFAS[0], SIDES);
        let size = [SIDES.0, SIDES.1];
        let usual = drawn(&gpu, &photo);
        let whole = most(&gpu);
        assert!(usual.on_card && whole <= need(size, false), "{whole}");
        assert!(whole > need(size, true), "{whole}: the photo is too small to tell");

        // Others take some of it, and the picture finds that out in the middle.
        gpu.limit(need(size, true));
        let mut counted = f64::MAX;
        for begun in ["twice", "once"] {
            let less = drawn(&gpu, &photo);
            let operations = gpu.moved().operations;
            assert!(operations < counted, "the second one knows from the start");
            counted = operations;
            assert!(less.on_card && gpu.fault().is_none(), "{:?} {:?}", gpu.fault(), gpu.lacked());
            let off = apart(&usual.picture, &less.picture, photo.wb, 0.0);
            println!("tight, begun {begun}: {off:?}, {} MB instead of {}", most(&gpu) >> 20, whole >> 20);
            assert!(off.most <= 1 && off.mean < 1e-3);
        }

        // Next to none left.
        gpu.limit(need(size, true) / 2);
        let here = develop_told(&photo, &Options::default(), None, &|| false).unwrap();
        for _ in 0..2 {
            let none = drawn(&gpu, &photo);
            assert!(!none.on_card && none.picture == here.picture && none.capture == here.capture);
            assert!(gpu.fault().is_none() && gpu.lacked().is_some_and(|l| l.contains("too little free memory")));
            assert_eq!(gpu.moved().operations, 0.0, "it was seen beforehand that there is no room");
        }

        // The others are gone.
        gpu.limit(u64::MAX);
        let again = drawn(&gpu, &photo);
        assert!(again.on_card && again.picture == usual.picture && gpu.lacked().is_none());
    }

    /// Wherever in a picture the memory runs out, it is no fault, and the card draws the next one.
    #[test]
    fn memory_may_run_out_anywhere() {
        let Some(gpu) = own("memory_may_run_out_anywhere") else { return };
        let photo = photo(CFAS[0], (240, 168));
        let usual = drawn(&gpu, &photo);
        let whole = most(&gpu);
        assert!(whole <= need([240, 168], false));
        for part in 1..12 {
            gpu.limit(whole * part / 12);
            // As if it were the first to find too little.
            gpu.be_scarce(false);
            let some = drawn(&gpu, &photo);
            assert!(gpu.fault().is_none(), "{part}: {:?}", gpu.fault());
            // What is spare may be just enough.
            assert!(if some.on_card { some.picture == usual.picture } else { gpu.lacked().is_some() }, "{part}: {:?}", gpu.lacked());
            gpu.limit(u64::MAX);
            let next = drawn(&gpu, &photo);
            assert!(next.on_card && next.picture == usual.picture, "{part}: {:?} {:?}", gpu.fault(), gpu.lacked());
        }
    }

    /// Two at once would need twice the memory: one waits for the other, and not for ever.
    #[test]
    fn one_picture_at_a_time() {
        let Some(gpu) = own("one_picture_at_a_time") else { return };
        let (begun, go) = (std::sync::Barrier::new(2), std::sync::Barrier::new(2));
        std::thread::scope(|s| {
            s.spawn(|| {
                gpu.within([64, 64], &|| false, || {
                    begun.wait();
                    go.wait();
                    Some(())
                })
            });
            begun.wait();
            assert!(gpu.within([64, 64], &|| true, || Some(())).is_none(), "told to stop");
            let since = Instant::now();
            assert!(gpu.within([64, 64], &|| false, || Some(())).is_none() && since.elapsed() >= PATIENCE);
            assert!(gpu.lacked().is_some() && gpu.fault().is_none());
            go.wait();
        });
        assert!(gpu.within([64, 64], &|| false, || Some(())).is_some());
    }

    #[test]
    fn what_went_wrong_for_want_of_memory_is_told_from_the_rest() {
        assert!(super::super::of_memory("the graphics card was lost (Unknown) Out of memory"));
        assert!(super::super::of_memory("Not enough memory left."));
        assert!(!super::super::of_memory("memory shared with the card cannot be used: None"));
    }
}

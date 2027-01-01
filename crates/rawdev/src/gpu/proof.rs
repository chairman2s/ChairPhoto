//! Whether a card draws what the processor draws: a small made-up photo, developed on both.

use super::{apart, Apart, Gpu, Taken};
use crate::{develop_told, Cfa, Linear, Mosaic, Options, OLDEST, REVISION};

const SIDES: (usize, usize) = (240, 168);

/// One photo of each kind of filter, drawn by each revision.
pub(super) const ALL: usize = 2 * (REVISION - OLDEST + 1) as usize;

fn place(cfa: &Cfa, revision: u32) -> usize {
    2 * (revision - OLDEST) as usize + usize::from(matches!(cfa, Cfa::XTrans(_)))
}

/// The largest and the mean difference that passes, in steps of 8 bits. Rounding alone moves a
/// few values in ten thousand by one step.
const MOST: u8 = 1;
const MEAN: f64 = 0.01;

/// A small photo with what the stages go by: a slope, an edge, texture down to the pixel, a
/// blown spot, whose edge on Bayer the revisions draw each in their way, and noise as
/// at a high ISO, stronger towards the dark side.
pub(super) fn photo(cfa: Cfa, (w, h): (usize, usize)) -> Mosaic {
    let wb = [2.0, 1.0, 1.5];
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut dice = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 40) as f32 / (1u64 << 24) as f32
    };
    // On Bayer bright enough to run out in all three colours. On X-Trans that much put two look-alike
    // patches on a tie, and a tie proves nothing about a card.
    let blown = if matches!(cfa, Cfa::Bayer(_)) { 14.0 } else { 9.0 };
    let data = (0..w * h)
        .map(|i| {
            let (x, y) = ((i % w) as f32, (i / w) as f32);
            let c = cfa.at(i % w, i / w);
            let slope = 0.004 + 0.25 * (x / w as f32).powi(2);
            let edge = if y > 60.0 + 0.4 * x { 0.4 } else { 1.0 };
            let weave = 1.0 + 0.5 * (x * 0.8).sin() * (y * 0.6).cos() * (y / h as f32);
            let spot = if (x - 200.0).hypot(y - 40.0) < 14.0 { blown } else { 1.0 };
            let v = slope * edge * weave * spot * [0.8, 1.0, 0.6][c] / wb[c];
            // Twelve even throws make a bell.
            let bell = (0..12).map(|_| dice()).sum::<f32>() - 6.0;
            (v + bell * (0.002 * v + 4e-6).sqrt()).min(1.0)
        })
        .collect();
    let cam_to_srgb = [[1.6, -0.5, -0.1], [-0.2, 1.5, -0.3], [0.0, -0.5, 1.5]];
    Mosaic { width: w, height: h, data, cfa, wb, cam_to_srgb, iso: Some(12800.0), camera: "proof".into() }
}

/// The photo and the processor's picture of it.
pub(super) struct Proof {
    photo: Mosaic,
    pub(super) picture: Linear,
}

impl Proof {
    pub(super) fn new(cfa: Cfa, revision: u32) -> Option<Proof> {
        let photo = photo(cfa, SIDES);
        let picture = develop_told(&photo, &Options::of(revision), None, &|| false).ok()?.picture;
        Some(Proof { photo, picture })
    }
}

impl Gpu {
    /// Develop a small known photo, with `cfa`'s kind of filter, by `revision` on the card and compare
    /// it with the processor's picture. A card that cannot, or whose picture a person could tell apart,
    /// has a [`Gpu::fault`] from then on.
    pub fn prove(&self, cfa: &Cfa, revision: u32) -> Option<Apart> {
        if !crate::draws(revision) {
            self.fail(format!("there is no test photo of revision {revision}"));
            return None;
        }
        let kind = place(cfa, revision);
        let mut proofs = self.proofs.lock().unwrap_or_else(|e| e.into_inner());
        if proofs[kind].is_none() {
            proofs[kind] = Proof::new(*cfa, revision);
        }
        let Some(proof) = &proofs[kind] else {
            self.fail("the processor could not develop the test photo");
            return None;
        };
        let (laps, taken, moved, look, since) = (self.laps(), self.taken(), self.moved(), self.look(), std::time::Instant::now());
        let there = self.guarded(|| crate::told_on(&proof.photo, &Options::of(revision), None, Some(self), &|| false));
        self.rest();
        // Its stages and its work are nobody's; the time counts, for whoever waits for a picture.
        self.laps();
        self.keep_moved(moved);
        self.keep_look(look);
        self.step("the test photo", since, since.elapsed());
        laps.into_iter().for_each(|(stage, took)| self.keep_lap(stage, took));
        self.lap("test photo", since);
        let own = self.taken();
        let most = |of: fn(&Taken) -> u64| own.iter().map(of).max().unwrap_or(0);
        let own = Taken { stage: "test photo", counted: most(|t| t.counted), reserved: most(|t| t.reserved) };
        self.keep_taken(taken.into_iter().chain([own]).collect());
        let picture = match there? {
            Ok(there) => there.picture,
            Err(e) => {
                self.fail(format!("the test photo was not developed: {e}"));
                return None;
            }
        };
        let apart = apart(&proof.picture, &picture, proof.photo.wb, 0.0);
        if apart.most > MOST || !(apart.mean <= MEAN) {
            self.fail(format!("the test photo came out {} levels off, {:.4} in the mean", apart.most, apart.mean));
        }
        self.fault().is_none().then_some(apart)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::develop_told_on;
    use crate::gpu::Pick;
    use crate::testing::CFAS;

    /// A device of the test's own, since it is broken in it.
    fn own(test: &str) -> Option<Gpu> {
        crate::gpu::tests::card(test)?;
        Gpu::open(Pick::Any).map_err(|e| eprintln!("SKIPPED: {test} — {e}")).ok()
    }

    #[test]
    fn a_card_proves_itself_with_every_stage() {
        let Some(gpu) = own("a_card_proves_itself_with_every_stage") else { return };
        for (cfa, revision) in CFAS.into_iter().flat_map(|cfa| (OLDEST..=REVISION).map(move |r| (cfa, r))) {
            let apart = gpu.prove(&cfa, revision);
            println!("{apart:?} {:?}", gpu.fault());
            assert!(apart.is_some_and(|a| a.most <= 1));
            assert_eq!(gpu.laps().iter().map(|l| l.0).collect::<Vec<_>>(), ["test photo"]);
            let photo = photo(cfa, SIDES);
            let there = develop_told_on(&gpu, &photo, &Options::of(revision), None, &|| false).unwrap();
            assert!(there.on_card);
            let stages: Vec<_> = gpu.laps().iter().map(|l| l.0).collect();
            let of = "brightness and colour";
            assert_eq!(stages, [of, "patches", of, "network", of, "demosaic", "test photo"], "the photo must need them all");
        }
    }

    /// The two revisions' test photos are two pictures: each is held against its own.
    #[test]
    fn each_revision_has_its_own_test_photo() {
        for cfa in CFAS {
            let [old, new] = [OLDEST, REVISION].map(|r| Proof::new(cfa, r).unwrap().picture);
            // What tells them apart in a photo this small is the edge of the blown spot, on Bayer.
            assert_eq!(old == new, matches!(cfa, Cfa::XTrans(_)));
        }
        let mut places: Vec<_> = CFAS.iter().flat_map(|c| (OLDEST..=REVISION).map(|r| place(c, r))).collect();
        places.sort();
        assert_eq!(places, (0..ALL).collect::<Vec<_>>());
    }

    /// Red a lens drew larger than green: from revision 11 on it is moved, alike whichever made
    /// the picture, and what is told of it is what was done; revision 10 moves nothing.
    #[test]
    fn a_cards_picture_has_its_colours_moved_as_the_processors() {
        let Some(gpu) = own("a_cards_picture_has_its_colours_moved_as_the_processors") else { return };
        let photo = crate::fringe::tests::scene(1800, 1600, CFAS[0], 1.0015, 0.999);
        let half = 0.5 * 1800f64.hypot(1600.0);
        for revision in OLDEST..=REVISION {
            let options = Options::of(revision);
            let here = develop_told(&photo, &options, None, &|| false).unwrap();
            let there = develop_told_on(&gpu, &photo, &options, None, &|| false).unwrap();
            assert!(there.on_card && !here.on_card, "{:?}", gpu.fault());
            let apart = apart(&here.picture, &there.picture, photo.wb, 0.0);
            println!("{revision}: {:?} and {:?}; {apart:?}", here.moved, there.moved);
            assert!(apart.most <= 1 && apart.mean <= MEAN);
            if revision < 11 {
                assert!(here.moved == Default::default() && there.moved == Default::default());
                continue;
            }
            assert!(here.moved.red.is_some() && here.moved.blue.is_some());
            for (a, b) in [(here.moved.red, there.moved.red), (here.moved.blue, there.moved.blue)] {
                let (a, b) = (a.unwrap(), b.unwrap());
                assert!((a.law.at(1.0) - b.law.at(1.0)).abs() < 0.002, "of {half:.0} pixels");
                assert!((a.share - b.share).abs() < 1e-3);
            }
        }
    }

    /// Whatever breaks, the picture is the processor's, to the bit, and the card is asked no more.
    #[test]
    fn a_broken_card_gives_the_processors_picture() {
        let test = "a_broken_card_gives_the_processors_picture";
        let photo = photo(CFAS[0], SIDES);
        let options = Options::default();
        let whole = develop_told(&photo, &options, None, &|| false).unwrap();
        let wrong = |gpu: &Gpu| {
            let mut proof = Proof::new(CFAS[0], REVISION).unwrap();
            proof.picture.rgb.iter_mut().for_each(|v| *v *= 1.1);
            gpu.proofs.lock().unwrap()[place(&CFAS[0], REVISION)] = Some(proof);
        };
        let breaks: [(&str, &dyn Fn(&Gpu)); 5] = [
            ("failed before", &|g| g.fail("broken")),
            ("lost", &|g| g.lose()),
            ("draws something else", &wrong),
            ("no memory", &|g| drop(g.room(usize::MAX / 8))),
            ("a program it refuses", &|g| g.spoil()),
        ];
        for (what, broken) in breaks {
            let Some(gpu) = own(test) else { return };
            broken(&gpu);
            let there = develop_told_on(&gpu, &photo, &options, None, &|| false).unwrap();
            println!("{what}: {:?}", gpu.fault());
            assert!(!there.on_card && gpu.fault().is_some(), "{what}");
            assert!(there.picture == whole.picture && there.capture == whole.capture && there.moved == whole.moved, "{what}");
        }
    }

    /// Told to stop at any moment, it says so, and the card is still good.
    #[test]
    fn a_develop_on_a_card_stops() {
        let Some(gpu) = own("a_develop_on_a_card_stops") else { return };
        let photo = photo(CFAS[0], SIDES);
        let asked = std::sync::atomic::AtomicUsize::new(0);
        for after in [0, 3, 9, 20] {
            asked.store(0, std::sync::atomic::Ordering::Relaxed);
            let stop = || asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= after;
            let e = develop_told_on(&gpu, &photo, &Options::default(), None, &stop).err();
            assert_eq!(e.as_deref(), Some(crate::STOPPED), "after {after}");
            assert_eq!(gpu.fault(), None);
        }
    }
}

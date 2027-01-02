//! The graphics card engine 3 develops on, where there is one it can trust
//! (docs/editing.md "On the graphics card").
//!
//! It is got ready when the app has started ([`super::get_card_ready`]), else at the first develop,
//! on a thread of its own: after an update the driver compiles our programs for seconds (7.8 on an
//! RTX 3080 with a photo opening beside it), and a develop that comes too early is the processor's.
//! Before it is used
//! it develops a small known photo as the processor does, by each revision of the engine, and
//! again after every picture. Whatever goes wrong, the picture at hand is made on the processor
//! and nobody hears of it but the log; after the second time the card is left alone until the app
//! starts again. Too little free memory is nothing that went wrong: others use the card too. The
//! photo at hand is the processor's then, and the next one asks again. Bayer frames only: see
//! [`develop`].
//!
//! A driver can also take the whole app down. Everything here runs under a crash marker whose
//! subject names the card, its driver and our programs, so a new driver earns a new chance.
//!
//! Lock order: `STATE` is a leaf, never held while a card works.

use super::For;
use chairphoto_rawdev::{develop_told, sharpen, Mosaic, Options, Stop, Told};

#[cfg(not(feature = "raw-gpu"))]
pub(super) use without::{develop, in_use, is_ready};
#[cfg(feature = "raw-gpu")]
pub(super) use with::{develop, get_ready, in_use, is_ready};

#[cfg(not(feature = "raw-gpu"))]
mod without {
    use super::*;

    /// Whether pictures drawn by a card are wanted at all.
    pub fn in_use() -> bool {
        false
    }

    /// Whether a card is there to draw with at once.
    pub fn is_ready() -> bool {
        false
    }

    /// A develop for the screen on the card, any other and every other build's on the processor.
    pub fn develop(_: For, m: &Mosaic, options: &Options, optics: Option<sharpen::Optics>, stop: Stop) -> Result<Told, String> {
        develop_told(m, options, optics, stop)
    }
}

#[cfg(feature = "raw-gpu")]
mod with {
    use super::*;
    use crate::crash_marker;
    use chairphoto_rawdev::gpu::{self, Gpu, Pick};
    use chairphoto_rawdev::{Cfa, OLDEST, REVISION};
    use std::sync::{Arc, Condvar, Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    /// Crash-marker kind of everything a card is asked to do.
    const KIND: &str = "raw-gpu";
    /// How long a develop waits for a card that is being got ready.
    const PATIENCE: Duration = Duration::from_secs(2);
    /// Faults after which the card is left alone until the app starts again.
    const FAULTS: u32 = 2;
    /// A card that was lost for want of memory, or had none left to be opened, is not asked again
    /// for so long: opening it takes the time of a develop, and others may still hold the memory.
    #[cfg(not(test))]
    const PAUSE: Duration = Duration::from_secs(60);
    #[cfg(test)]
    const PAUSE: Duration = Duration::from_secs(3);

    enum State {
        Unasked,
        Opening,
        Ready(Arc<Gpu>),
        /// Asked anew from then on.
        Later(Instant),
        Off,
    }

    static STATE: (Mutex<(State, u32)>, Condvar) = (Mutex::new((State::Unasked, 0)), Condvar::new());

    fn state() -> MutexGuard<'static, (State, u32)> {
        STATE.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `CHAIRPHOTO_RAW_GPU=off` never asks for a card.
    #[cfg(not(test))]
    fn pick() -> Option<Pick> {
        (!matches!(std::env::var("CHAIRPHOTO_RAW_GPU").as_deref(), Ok("off" | "0"))).then_some(Pick::Card)
    }

    /// Tests use none, but in [`tests::with_a_card`].
    #[cfg(test)]
    fn pick() -> Option<Pick> {
        tests::HERE.get().then_some(Pick::Any)
    }

    /// Whether pictures drawn by a card are wanted at all: also those it drew before.
    pub fn in_use() -> bool {
        pick().is_some() && !matches!(state().0, State::Off)
    }

    fn subject(name: &str) -> String {
        format!("{name}, programs {}", gpu::REVISION)
    }

    /// Open the card and have it prove itself. The error is for the log.
    fn open(pick: Pick) -> Result<Gpu, String> {
        // Asking the driver for its cards runs its code too.
        let looking = subject(concat!("looking for a card, ", env!("CARGO_PKG_VERSION")));
        let name = {
            blocked(&looking)?;
            let _marker = crash_marker::enter(KIND, &looking, "looking for a graphics card");
            gpu::name_of(pick).ok_or("no graphics card that Vulkan can use")?
        };
        blocked(&subject(&name))?;
        let _marker = crash_marker::enter(KIND, &subject(&name), &name);
        let gpu = Gpu::open(pick)?;
        for revision in OLDEST..=REVISION {
            if gpu.prove(&Cfa::Bayer([0, 1, 1, 2]), revision).is_none() {
                let why = gpu.fault().unwrap_or_else(|| "out of memory".into());
                let_go(Arc::new(gpu));
                return Err(format!("{name}, revision {revision}: {why}"));
            }
        }
        Ok(gpu)
    }

    fn blocked(subject: &str) -> Result<(), String> {
        match crash_marker::blocked(KIND, subject) {
            Some(s) => Err(format!("{} took the app down {} times", s.label, s.strikes)),
            None => Ok(()),
        }
    }

    /// Drop a device; one that hangs is forgotten, since the driver might wait for it for ever.
    fn let_go(gpu: Arc<Gpu>) {
        if gpu.hangs() {
            std::mem::forget(gpu);
        }
    }

    /// Begin to open the card, unless that was done before; does not wait.
    pub fn get_ready() {
        if let Some(pick) = pick() {
            begin(&mut state(), pick);
        }
    }

    fn begin(now: &mut (State, u32), pick: Pick) {
        if matches!(now.0, State::Later(when) if when <= Instant::now()) {
            now.0 = State::Unasked;
        }
        if matches!(now.0, State::Unasked) {
            now.0 = State::Opening;
            let begun = std::thread::Builder::new().name("raw-gpu-open".into()).spawn(move || {
                let t = Instant::now();
                let opened = std::panic::catch_unwind(|| open(pick)).unwrap_or_else(|_| Err("opening it broke off".into()));
                state().0 = match opened {
                    Ok(gpu) => {
                        eprintln!("develop: engine 3 may use {}, ready in {:.2?}", gpu.name(), t.elapsed());
                        State::Ready(Arc::new(gpu))
                    }
                    Err(why) if gpu::of_memory(&why) => {
                        eprintln!("develop: engine 3 is on the processor for now: {why}");
                        State::Later(Instant::now() + PAUSE)
                    }
                    Err(why) => {
                        eprintln!("develop: engine 3 stays on the processor: {why}");
                        State::Off
                    }
                };
                STATE.1.notify_all();
            });
            if begun.is_err() {
                now.0 = State::Off;
            }
        }
    }

    /// Whether a card is there to draw with at once; asks for none.
    pub fn is_ready() -> bool {
        pick().is_some() && matches!(state().0, State::Ready(_))
    }

    /// The card, once it is ready; `None` while the processor has to do.
    fn ready() -> Option<Arc<Gpu>> {
        let pick = pick()?;
        let mut now = state();
        begin(&mut now, pick);
        let waited = STATE.1.wait_timeout_while(now, PATIENCE, |s| matches!(s.0, State::Opening));
        match &waited.unwrap_or_else(|e| e.into_inner()).0 .0 {
            State::Ready(gpu) => Some(gpu.clone()),
            _ => None,
        }
    }

    /// A develop for the screen on the card, any other on the processor. X-Trans frames never go
    /// to the card: the first real one asked (an RTX 3080) drew Bayer's test photos right and
    /// X-Trans's up to 5 levels off, and one fault would turn it off for every photo.
    pub fn develop(what: For, m: &Mosaic, options: &Options, optics: Option<sharpen::Optics>, stop: Stop) -> Result<Told, String> {
        let gpu = match (what, &m.cfa) {
            (For::Screen, Cfa::Bayer(_)) => ready(),
            _ => None,
        };
        let Some(gpu) = gpu else { return develop_told(m, options, optics, stop) };
        let made = {
            let name = gpu.name();
            let _marker = crash_marker::enter(KIND, &subject(&name), &name);
            chairphoto_rawdev::develop_told_on(&gpu, m, options, optics, stop)
        };
        if let Some(why) = gpu.lacked().filter(|_| made.as_ref().is_ok_and(|m| !m.on_card)) {
            eprintln!("develop: engine 3 made this photo on the processor: {why}");
        }
        if let Some(why) = gpu.fault() {
            let mut now = state();
            // Two develops may have met the same fault.
            if matches!(&now.0, State::Ready(g) if Arc::ptr_eq(g, &gpu)) {
                let next = if gpu::of_memory(&why) {
                    now.0 = State::Later(Instant::now() + PAUSE);
                    "asked anew in a while"
                } else {
                    now.1 += 1;
                    now.0 = if now.1 < FAULTS { State::Unasked } else { State::Off };
                    if now.1 < FAULTS { "asked anew next time" } else { "left alone until the app starts again" }
                };
                eprintln!("develop: engine 3 went back to the processor; the graphics card is {next}: {why}");
                drop(now);
                // The state's own hold on it, which was just replaced, went with it; keep a
                // hanging one alive for good.
                if gpu.hangs() {
                    std::mem::forget(gpu.clone());
                }
            }
        }
        made
    }

    #[cfg(test)]
    pub(in crate::develop) mod tests {
        use super::*;

        thread_local! {
            /// Whether this thread is in [`with_a_card`].
            pub(super) static HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }

        /// Run `f` with whatever plays a card, or say why not. One at a time: the device
        /// is the process's.
        pub(in crate::develop) fn with_a_card(test: &str, f: impl FnOnce()) {
            static ONE: Mutex<()> = Mutex::new(());
            let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(why) = Gpu::open(Pick::Any) {
                eprintln!("SKIPPED: {test} — {why}");
                return;
            }
            HERE.set(true);
            *state() = (State::Unasked, 0);
            assert!(opened().is_some(), "it proves itself");
            f();
            HERE.set(false);
            *state() = (State::Off, 0);
        }

        /// The card, however long it takes: a program that plays one is slow.
        fn opened() -> Option<Arc<Gpu>> {
            let t = Instant::now();
            loop {
                match ready() {
                    Some(gpu) => return Some(gpu),
                    None if matches!(state().0, State::Off) || t.elapsed() > Duration::from_secs(300) => return None,
                    None => {}
                }
            }
        }

        /// Give the card a fault that the next develop meets.
        pub(in crate::develop) fn break_it() {
            opened().expect("still in use").lose();
        }

        /// Getting the card ready answers at once, and the first develop after it finds it there.
        #[test]
        fn a_card_got_ready_before_is_there_for_the_first_develop() {
            with_a_card("a_card_got_ready_before_is_there_for_the_first_develop", || {
                *state() = (State::Unasked, 0);
                let t = Instant::now();
                get_ready();
                assert!(t.elapsed() < Duration::from_secs(1) && !matches!(state().0, State::Unasked));
                let card = opened().expect("it was asked for");
                // Asked again, it is the same one.
                get_ready();
                assert!(matches!(&state().0, State::Ready(now) if Arc::ptr_eq(now, &card)));
                *state() = (State::Off, 0);
                get_ready();
                assert!(matches!(state().0, State::Off), "a card that is left alone stays so");
            });
        }

        fn slope() -> Mosaic {
            Mosaic {
                width: 96,
                height: 96,
                data: (0..96 * 96).map(|i| 0.1 + 0.3 * (i % 96) as f32 / 96.0).collect(),
                cfa: Cfa::Bayer([0, 1, 1, 2]),
                wb: [2.0, 1.0, 1.5],
                cam_to_srgb: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
                iso: None,
                camera: "test".into(),
            }
        }

        /// However often the memory does not do, the card stays in use, and has the first photo
        /// there is room for.
        #[test]
        fn too_little_memory_never_turns_the_card_off() {
            with_a_card("too_little_memory_never_turns_the_card_off", || {
                let drawn = || develop(For::Screen, &slope(), &Options::default(), None, &|| false).unwrap();
                let whole = drawn();
                let card = opened().expect("in use");
                card.limit(1 << 20);
                for _ in 0..2 * FAULTS {
                    assert!(!drawn().on_card && in_use());
                }
                assert_eq!(faults(), (false, 0));
                card.limit(u64::MAX);
                let again = drawn();
                assert!(again.on_card && again.picture == whole.picture);
                assert!(Arc::ptr_eq(&card, &opened().expect("in use")), "it was never opened anew");
            });
        }

        /// A card lost for want of memory is asked anew, but not at once, and that is not counted
        /// either.
        #[test]
        fn a_card_lost_for_want_of_memory_is_asked_later() {
            with_a_card("a_card_lost_for_want_of_memory_is_asked_later", || {
                *state() = (State::Later(Instant::now() + PAUSE), 0);
                let t = Instant::now();
                assert!(ready().is_none() && t.elapsed() < Duration::from_secs(1), "nobody waits for it");
                assert!(in_use() && matches!(state().0, State::Later(_)));
                std::thread::sleep(PAUSE);
                assert!(opened().is_some());
                assert_eq!(faults(), (false, 0));
            });
        }

        /// An X-Trans frame for the screen is the processor's, and no fault of the card.
        #[test]
        fn an_x_trans_frame_never_goes_to_the_card() {
            let bayer = slope();
            let cfa = Cfa::XTrans([[1, 1, 0, 1, 1, 2], [1, 1, 2, 1, 1, 0], [2, 0, 1, 0, 2, 1], [1, 1, 2, 1, 1, 0], [1, 1, 0, 1, 1, 2], [0, 2, 1, 2, 0, 1]]);
            let xtrans = Mosaic { cfa, data: bayer.data.clone(), camera: "test".into(), ..bayer };
            with_a_card("an_x_trans_frame_never_goes_to_the_card", || {
                let drawn = |m: &Mosaic| develop(For::Screen, m, &Options::default(), None, &|| false).unwrap();
                assert!(drawn(&bayer).on_card);
                let there = drawn(&xtrans);
                assert!(!there.on_card && there.picture == develop_told(&xtrans, &Options::default(), None, &|| false).unwrap().picture);
                assert_eq!(faults(), (false, 0));
            });
        }

        /// The state after a fault: the next develop asks again, after another none does.
        pub(in crate::develop) fn faults() -> (bool, u32) {
            let now = state();
            (matches!(now.0, State::Off), now.1)
        }
    }
}

#[cfg(all(test, feature = "raw-gpu"))]
pub(super) use with::tests::{break_it, faults, with_a_card};

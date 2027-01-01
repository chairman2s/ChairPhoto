//! One graphics card through Vulkan: programs, buffers, and work handed over in short pieces.
//!
//! Nothing in here panics on a card that fails. The first thing that goes wrong is kept as the
//! [`Gpu::fault`], everything after it answers `None`, and the caller starts again on the
//! processor.

use super::look::{Kind, Look};
use super::patches::Way;
use rayon::prelude::*;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use wgpu::{Buffer, BufferUsages, ComputePass, ComputePipeline, Features, MapMode, QuerySet};

/// Memory one group of threads must be able to share: what the patches' largest program takes.
/// Every desktop card since 2016 has it; WebGPU promises only half.
const SHARED: u32 = 32 << 10;
/// Pieces of work handed over and not yet done. Two keep the card busy while the next is written;
/// of small ones as many as hold no more work than two, up to [`SMALL`].
const AHEAD: usize = 2;
const SMALL: usize = 16;
/// What a piece of work should take. The desktop is drawn between two pieces, by the same card.
const PIECE: Duration = Duration::from_millis(12);
/// Operations in the first piece, before anything is known of the card, and in the smallest.
const FIRST: f64 = 4e9;
const LEAST: f64 = 2.5e8;
/// A piece takes milliseconds. A card that has not answered in this time never will.
const PATIENCE: Duration = Duration::from_secs(20);
/// The same for a program that only plays a card.
const PATIENCE_SOFT: Duration = Duration::from_secs(600);
/// Runs of programs in one piece at most: as many as its memory for their numbers holds.
const RUNS: usize = 256;
/// Bytes of numbers one run has at most.
const NUMBERS: usize = 256;
/// Large pictures cross in blocks of this many bytes, one filled or emptied by the processor
/// while the card copies another. The memory for them stays from picture to picture: asking for
/// it anew takes longer than the copies.
const BLOCK: usize = 4 << 20;
const BLOCKS: usize = 8;

/// Which device to take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    /// The strongest real graphics card.
    Card,
    /// Also a program that plays one (Mesa's lavapipe), where there is no card: for tests. It
    /// shows whether the picture is right, never how fast a card is.
    Any,
}

/// What a card was given to do.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Moved {
    /// Additions and multiplications, counted from the programs, not measured.
    pub operations: f64,
    /// Bytes copied to the card and back.
    pub there: u64,
    pub back: u64,
    /// The most memory that was taken on the card at once, in bytes, as far as it is known.
    pub memory: u64,
}

/// The most memory a stage had on the card at once, in bytes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Taken {
    pub stage: &'static str,
    /// What we asked for and had not given back, whether in use or kept for what comes next.
    pub counted: u64,
    /// What the allocator had taken from the system for it, as far as it is known: whole blocks, and what was
    /// given back and not yet freed.
    pub reserved: u64,
}

pub struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    info: wgpu::AdapterInfo,
    programs: Mutex<HashMap<String, ComputePipeline>>,
    fault: Arc<Mutex<Option<String>>>,
    laps: Mutex<Vec<(&'static str, Duration)>>,
    taken: Mutex<Vec<Taken>>,
    /// The picture at hand found no memory; nothing more is written down for it. See
    /// [`Gpu::within`], as for the next four: why the last one was not made here; whether the
    /// last one found too little; whether the one at hand is to do with less; the one at hand.
    short: Arc<AtomicBool>,
    lack: Mutex<Option<String>>,
    scarce: AtomicBool,
    tight: AtomicBool,
    pub(super) turn: Mutex<()>,
    /// Bytes there may be on the card at once: for tests, and to try what becomes of too few.
    limit: AtomicU64,
    moved: Mutex<Moved>,
    /// Operations that take about [`PIECE`].
    pace: Mutex<f64>,
    /// The test photos of [`Gpu::prove`], for Bayer and for X-Trans.
    pub(super) proofs: Mutex<[Option<super::proof::Proof>; super::proof::ALL]>,
    /// The card stopped answering; see [`Gpu::hangs`].
    hangs: AtomicBool,
    look: Mutex<Look>,
    /// Whether each run is to be timed by the card's own clock.
    watched: AtomicBool,
    way: Mutex<Way>,
    spares: Arc<Mutex<Spares>>,
    /// Memory of [`BLOCK`] bytes that both can reach, for the way there and for the way back.
    shelves: [Mutex<Vec<Buffer>>; 2],
}

/// Memory on the card that is not in use and will be again in the same picture: asking for more
/// takes longer than most of the work that is done in it.
#[derive(Default)]
struct Spares {
    /// Each with how many pieces of work had been begun when it was let go.
    free: Vec<(Buffer, u64)>,
    begun: u64,
    /// The pieces that are being written, by their numbers.
    open: Vec<u64>,
    /// What is to be zero before anything that is handed over next.
    clear: Vec<Buffer>,
    /// Bytes in rooms, here and on the shelves; the most of them since a stage ended, and the
    /// most the allocator had.
    held: u64,
    most: u64,
    reserved: u64,
}

impl Spares {
    /// Memory of `bytes` bytes, or up to four times that, which no piece still to be handed over
    /// uses for something else.
    fn again(&mut self, bytes: u64) -> Option<Buffer> {
        let Spares { free, open, .. } = self;
        let fits = |(b, begun): &(Buffer, u64)| (bytes..=4 * bytes).contains(&b.size()) && open.iter().all(|o| o > begun);
        let at = (0..free.len()).filter(|i| fits(&free[*i])).min_by_key(|i| free[*i].0.size())?;
        Some(free.swap_remove(at).0)
    }

    fn rest(&mut self) {
        self.held -= self.free.drain(..).map(|(b, _)| b.size()).sum::<u64>();
    }
}

/// Memory on the card. Let go, it may serve again until [`Gpu::rest`].
pub(crate) struct Room {
    buffer: Buffer,
    spares: Arc<Mutex<Spares>>,
}

impl std::ops::Deref for Room {
    type Target = Buffer;
    fn deref(&self) -> &Buffer {
        &self.buffer
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        let mut spares = locked(&self.spares);
        let begun = spares.begun;
        spares.free.push((self.buffer.clone(), begun));
    }
}

/// The ways of [`Gpu::shelves`].
const THERE: usize = 0;
const BACK: usize = 1;

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The answer of a future that needs nobody to wake it: natively wgpu's are ready at once.
fn now<F: Future>(f: F) -> Option<F::Output> {
    let mut f = std::pin::pin!(f);
    for _ in 0..1000 {
        if let Poll::Ready(v) = f.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            return Some(v);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    None
}

/// The devices this computer offers, strongest kind first, with what Vulkan says of each.
fn adapters() -> Vec<wgpu::Adapter> {
    let mut d = wgpu::InstanceDescriptor::new_without_display_handle();
    d.backends = wgpu::Backends::VULKAN;
    d.flags = if cfg!(test) { wgpu::InstanceFlags::from_build_config() } else { wgpu::InstanceFlags::empty() };
    let mut all = now(wgpu::Instance::new(d).enumerate_adapters(wgpu::Backends::VULKAN)).unwrap_or_default();
    all.sort_by_key(|a| rank(a.get_info().device_type));
    all
}

fn rank(kind: wgpu::DeviceType) -> u8 {
    match kind {
        wgpu::DeviceType::DiscreteGpu => 0,
        wgpu::DeviceType::IntegratedGpu => 1,
        wgpu::DeviceType::VirtualGpu | wgpu::DeviceType::Other => 2,
        wgpu::DeviceType::Cpu => 3,
    }
}

/// Name and driver of a device: a new driver is another device, and earns a fresh chance.
fn named(i: &wgpu::AdapterInfo) -> String {
    format!("{} ({} {})", i.name, i.driver, i.driver_info)
}

/// What [`Gpu::open`] would take, without opening it.
pub fn name_of(pick: Pick) -> Option<String> {
    adapters().iter().map(|a| a.get_info()).find(|i| allowed(i, pick)).map(|i| named(&i))
}

fn allowed(i: &wgpu::AdapterInfo, pick: Pick) -> bool {
    pick == Pick::Any || rank(i.device_type) < 3
}

/// Whether what went wrong is that the card's memory ran out.
pub fn of_memory(why: &str) -> bool {
    let why = why.to_lowercase();
    ["out of memory", "not enough memory"].iter().any(|t| why.contains(t))
}

/// What the card tells of work that is done. Another thread may be the one it told, and that one
/// passes it on a moment after everybody can see that the work is done.
fn heard<T>(told: &std::sync::mpsc::Receiver<T>) -> Result<T, std::sync::mpsc::RecvTimeoutError> {
    told.recv_timeout(PATIENCE)
}

impl Gpu {
    /// Open the strongest device. The error says in plain words why there is none.
    pub fn open(pick: Pick) -> Result<Gpu, String> {
        let adapter = adapters().into_iter().find(|a| allowed(&a.get_info(), pick)).ok_or("no graphics card that Vulkan can use")?;
        let (info, limits) = (adapter.get_info(), adapter.limits());
        if limits.max_compute_workgroup_storage_size < SHARED {
            return Err(format!("{} shares only {} bytes within a group", named(&info), limits.max_compute_workgroup_storage_size));
        }
        let asked = adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("raw engine"),
            required_limits: limits,
            // A card without it is only not told how long each program took.
            required_features: adapter.features() & Features::TIMESTAMP_QUERY,
            // Whole pictures come and go: no large blocks held back for small ones.
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        });
        let (device, queue) = now(asked).ok_or("the graphics card did not answer")?.map_err(|e| format!("{}: {e}", named(&info)))?;
        let fault = Arc::new(Mutex::new(None));
        let keep = |fault: &Arc<Mutex<Option<String>>>| {
            let fault = fault.clone();
            move |why: String| {
                locked(&fault).get_or_insert(why);
            }
        };
        let (error, lost) = (keep(&fault), fault.clone());
        let short = Arc::new(AtomicBool::new(false));
        let found = short.clone();
        device.on_uncaptured_error(Arc::new(move |e: wgpu::Error| match e {
            wgpu::Error::OutOfMemory { .. } => found.store(true, Ordering::Relaxed),
            // Without the memory whatever was to use it is refused too.
            _ if found.load(Ordering::Relaxed) => {}
            e => error(e.to_string()),
        }));
        device.set_device_lost_callback(move |why, text| {
            let why = format!("the graphics card was lost ({why:?}) {text}");
            let mut first = locked(&lost);
            if first.is_none() || of_memory(&why) {
                *first = Some(why);
            }
        });
        Ok(Gpu { device, queue, info, programs: Default::default(), fault, laps: Default::default(), taken: Default::default(), short, lack: Default::default(), scarce: AtomicBool::new(false), tight: AtomicBool::new(false), turn: Default::default(), limit: AtomicU64::new(u64::MAX), moved: Default::default(), pace: Mutex::new(FIRST), proofs: Default::default(), hangs: AtomicBool::new(false), look: Default::default(), watched: AtomicBool::new(false), way: Default::default(), spares: Default::default(), shelves: Default::default() })
    }

    /// The device and its driver.
    pub fn name(&self) -> String {
        named(&self.info)
    }

    /// Whether it is a program that plays a graphics card.
    pub fn is_software(&self) -> bool {
        self.info.device_type == wgpu::DeviceType::Cpu
    }

    /// What went wrong first, if anything did. From then on this device draws nothing.
    pub fn fault(&self) -> Option<String> {
        locked(&self.fault).clone()
    }

    /// Run `f`; a panic in it, in the driver's library too, is a fault of the card.
    pub(crate) fn guarded<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            Ok(v) => Some(v),
            Err(_) => {
                self.broken("the work for the graphics card broke off");
                None
            }
        }
    }

    /// Something is wrong, unless it is so for want of memory.
    pub(crate) fn fail(&self, why: impl Into<String>) {
        if !self.short.load(Ordering::Relaxed) {
            self.broken(why);
        }
    }

    fn broken(&self, why: impl Into<String>) {
        locked(&self.fault).get_or_insert(why.into());
    }

    /// `None` where the picture at hand cannot go on: for a fault, or for want of memory.
    pub(crate) fn sound(&self) -> Option<()> {
        (!self.short.load(Ordering::Relaxed) && locked(&self.fault).is_none()).then_some(())
    }

    /// Why the last picture was not made here although nothing is wrong with the card, or why it
    /// had to do with less memory.
    pub fn lacked(&self) -> Option<String> {
        locked(&self.lack).clone()
    }

    pub(super) fn lack(&self, why: String) {
        *locked(&self.lack) = Some(why);
    }

    pub(super) fn forget_lack(&self) {
        *locked(&self.lack) = None;
    }

    /// Whether the picture at hand found no memory; it is over then.
    pub(super) fn ran_short(&self) -> bool {
        self.short.swap(false, Ordering::Relaxed)
    }

    pub(super) fn scarce(&self) -> bool {
        self.scarce.load(Ordering::Relaxed)
    }

    pub(super) fn be_scarce(&self, scarce: bool) {
        self.scarce.store(scarce, Ordering::Relaxed);
    }

    /// Whether the picture at hand is to do with less memory: in smaller parts, and with what is
    /// not needed at the moment in the main memory. That takes longer.
    pub(super) fn tight(&self) -> bool {
        self.tight.load(Ordering::Relaxed)
    }

    pub(super) fn be_tight(&self, tight: bool) {
        self.tight.store(tight, Ordering::Relaxed);
    }

    /// Have no more than `bytes` bytes on the card at once from now on, as if others had the rest: to
    /// try what becomes of a picture that needs more.
    pub fn limit(&self, bytes: u64) {
        self.limit.store(bytes, Ordering::Relaxed);
    }

    /// Bytes that are on the card for us, in use or not.
    pub(super) fn held(&self) -> u64 {
        locked(&self.spares).held
    }

    /// Bytes the card gives in one piece.
    pub(super) fn piece(&self) -> u64 {
        let limits = self.device.limits();
        limits.max_storage_buffer_binding_size.min(limits.max_buffer_size)
    }

    /// The time each stage of the last picture took, from handing its data over to having
    /// the answer in the processor's memory.
    pub fn laps(&self) -> Vec<(&'static str, Duration)> {
        std::mem::take(&mut locked(&self.laps))
    }

    /// The most memory each stage had since this was last asked, in the order in which their
    /// work was written down.
    pub fn taken(&self) -> Vec<Taken> {
        let mut s = locked(&self.spares);
        (s.most, s.reserved) = (s.held, 0);
        drop(s);
        std::mem::take(&mut locked(&self.taken))
    }

    pub(super) fn keep_taken(&self, t: Vec<Taken>) {
        *locked(&self.taken) = t;
    }

    /// Run `f`, whose memory is no picture's.
    pub(super) fn uncounted(&self, f: impl FnOnce()) {
        let before = |s: &Spares| (s.most, s.reserved);
        let (kept, memory) = (before(&locked(&self.spares)), locked(&self.moved).memory);
        f();
        {
            let mut s = locked(&self.spares);
            (s.most, s.reserved) = kept;
        }
        locked(&self.moved).memory = memory;
    }

    /// A stage asks for no more: note the most it had, and begin to count for the next.
    fn note_taken(&self, stage: &'static str) {
        let now = {
            let mut s = locked(&self.spares);
            let now = Taken { stage, counted: s.most.max(s.held), reserved: s.reserved };
            (s.most, s.reserved) = (s.held, 0);
            now
        };
        let reserved = now.reserved.max(self.device.generate_allocator_report().map_or(0, |r| r.total_reserved_bytes));
        let mut all = locked(&self.taken);
        match all.iter_mut().find(|t| t.stage == stage) {
            Some(t) => (t.counted, t.reserved) = (t.counted.max(now.counted), t.reserved.max(reserved)),
            None => all.push(Taken { reserved, ..now }),
        }
    }

    /// What it was given to do since this was last asked.
    pub fn moved(&self) -> Moved {
        std::mem::take(&mut locked(&self.moved))
    }

    /// Time every run by the card's own clock from now on, or no longer. It costs a little, so
    /// it is for one picture and not for all; `false` where the card has no such clock.
    pub fn watch(&self, on: bool) -> bool {
        let can = self.device.features().contains(Features::TIMESTAMP_QUERY);
        self.watched.store(on && can, Ordering::Relaxed);
        can
    }

    /// Make the groups another way from now on: to try which one suits a card.
    pub fn go(&self, way: Way) {
        *locked(&self.way) = way;
    }

    pub(super) fn way(&self) -> Way {
        *locked(&self.way)
    }

    /// Where the time of the last picture went.
    pub fn look(&self) -> Look {
        std::mem::take(&mut locked(&self.look))
    }

    pub(crate) fn begin(&self) {
        locked(&self.look).begin();
    }

    pub(super) fn keep_look(&self, look: Look) {
        *locked(&self.look) = look;
    }

    /// Note a step of the processor's.
    pub(crate) fn step(&self, what: &str, since: Instant, took: Duration) {
        locked(&self.look).step(what, since, took);
    }

    fn spend(&self, kind: Kind, since: Instant) {
        locked(&self.look).spend(kind, since.elapsed());
    }

    pub(super) fn keep_moved(&self, m: Moved) {
        *locked(&self.moved) = m;
    }

    pub(crate) fn lap(&self, stage: &'static str, since: Instant) {
        self.note_taken(stage);
        self.keep_lap(stage, since.elapsed());
    }

    pub(super) fn keep_lap(&self, stage: &'static str, took: Duration) {
        // Two of the same stage in a row, a picture made and then fetched, are one.
        let mut laps = locked(&self.laps);
        match laps.last_mut() {
            Some(last) if last.0 == stage => last.1 += took,
            _ => laps.push((stage, took)),
        }
    }

    /// Whether the card stopped answering in the middle of its work. Letting go of such a device
    /// may wait for it for ever: forget it instead.
    pub fn hangs(&self) -> bool {
        self.hangs.load(Ordering::Relaxed)
    }

    /// Lose the device, as a crash of its driver would: to try what follows.
    pub fn lose(&self) {
        self.device.destroy();
    }

    /// Hand the device a program that is none, for tests.
    #[cfg(test)]
    pub(super) fn spoil(&self) {
        let _ = self.program("spoilt", "none", &|| "not a program".into());
    }

    /// Room for `len` numbers of four bytes, all zero. Refused, as a fault, where the card has
    /// no buffers of that size.
    pub(crate) fn room(&self, len: usize) -> Option<Room> {
        self.room_or_spare(len, true)
    }

    /// Give back to the system the memory that is kept and not in use.
    pub(crate) fn rest(&self) {
        locked(&self.spares).rest();
    }

    /// All that nobody uses, the memory to copy through too, and once it is given back: what it
    /// was used for may still be under way.
    pub(super) fn give_back(&self) {
        for shelf in &self.shelves {
            let gone: u64 = locked(shelf).drain(..).map(|b| b.size()).sum();
            locked(&self.spares).held -= gone;
        }
        self.rest();
        self.hears(None);
    }

    /// New memory on the card; where there is none, all that is spare goes back first.
    fn fresh(&self, size: u64, usage: BufferUsages) -> Option<Buffer> {
        for again in [false, true] {
            if again {
                self.give_back();
            }
            if self.held().saturating_add(size) > self.limit.load(Ordering::Relaxed) {
                continue;
            }
            let scope = self.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
            let b = self.device.create_buffer(&wgpu::BufferDescriptor { label: None, size, usage, mapped_at_creation: false });
            if let Some(None) = now(scope.pop()) {
                self.sound()?;
                self.count(size);
                return Some(b);
            }
        }
        self.lack(format!("the graphics card has too little free memory: {:.0} MB more were asked for beside {:.0} MB", size as f64 / 1e6, self.held() as f64 / 1e6));
        self.short.store(true, Ordering::Relaxed);
        None
    }

    /// Hand work over, after what is to be zero before it. Until both are handed over nobody gets
    /// to see that there is nothing left to make zero: they would fill it, and lose that.
    fn submit(&self, work: Option<wgpu::CommandBuffer>) -> wgpu::SubmissionIndex {
        let mut spares = locked(&self.spares);
        let zero = (!spares.clear.is_empty()).then(|| {
            let mut e = self.device.create_command_encoder(&Default::default());
            spares.clear.drain(..).for_each(|b| e.clear_buffer(&b, 0, None));
            e.finish()
        });
        self.queue.submit(zero.into_iter().chain(work))
    }

    /// [`Gpu::room`] for what is written before it is read: whatever was there is there.
    pub(super) fn space(&self, len: usize) -> Option<Room> {
        self.room_or_spare(len, false)
    }

    /// [`Gpu::room`]; `zero`: whether it matters what is in it.
    fn room_or_spare(&self, len: usize, zero: bool) -> Option<Room> {
        let bytes = (len.max(4) * 4) as u64;
        let most = self.piece();
        if bytes > most {
            self.fail(format!("the picture needs {bytes} bytes in one piece, the card gives {most}"));
        }
        self.sound()?;
        let since = Instant::now();
        let again = locked(&self.spares).again(bytes);
        let buffer = match again {
            Some(b) => {
                if zero {
                    locked(&self.spares).clear.push(b.clone());
                }
                b
            }
            None => {
                let usage = BufferUsages::STORAGE | BufferUsages::COPY_SRC | BufferUsages::COPY_DST;
                self.fresh(bytes, usage)?
            }
        };
        self.spend(Kind::Room, since);
        Some(Room { buffer, spares: self.spares.clone() })
    }

    /// Note that there are `bytes` more on the card.
    fn count(&self, bytes: u64) {
        // The report lists every piece there is: not for each small one.
        let reserved = (bytes >= 1 << 20).then(|| self.device.generate_allocator_report()).flatten().map_or(0, |r| r.total_reserved_bytes);
        let mut s = locked(&self.spares);
        s.held += bytes;
        (s.most, s.reserved) = (s.most.max(s.held), s.reserved.max(reserved));
        drop(s);
        let mut moved = locked(&self.moved);
        moved.memory = moved.memory.max(reserved);
    }

    /// A copy of `data` on the card.
    pub(crate) fn give<T: bytemuck::NoUninit + Sync>(&self, data: &[T]) -> Option<Room> {
        let b = self.room_or_spare(data.len(), false)?;
        self.give_at(&b, 0, data).map(|()| b)
    }

    /// Copy `data` into `to`, from its number `first` on, before the work that is handed over next.
    pub(crate) fn give_at<T: bytemuck::NoUninit + Sync>(&self, to: &Buffer, first: usize, data: &[T]) -> Option<()> {
        const { assert!(size_of::<T>() == 4) };
        if data.is_empty() {
            return self.sound();
        }
        let since = Instant::now();
        if !locked(&self.spares).clear.is_empty() {
            // `to` may be among them, and is to be zero first.
            self.submit(None);
        }
        let at = 4 * first as u64;
        locked(&self.moved).there += 4 * data.len() as u64;
        if 4 * data.len() < BLOCK {
            self.queue.write_buffer(to, at, bytemuck::cast_slice(data));
            self.spend(Kind::There, since);
            return self.sound();
        }
        // Half of the blocks are filled, each by a thread, while the card copies the others.
        let mut shelf = self.shelf(THERE)?;
        let mut sent = [None, None];
        for (i, some) in data.chunks(BLOCKS / 2 * BLOCK / 4).enumerate() {
            let blocks = &shelf[i % 2 * BLOCKS / 2..][..some.len().div_ceil(BLOCK / 4)];
            if let Some(index) = sent[i % 2].take() {
                self.wait(index)?;
            }
            blocks.iter().try_for_each(|b| self.map(b, MapMode::Write))?;
            blocks.par_iter().zip(some.par_chunks(BLOCK / 4)).for_each(|(b, some)| {
                let from: &[u8] = bytemuck::cast_slice(some);
                b.get_mapped_range_mut(..).slice(..from.len()).copy_from_slice(from);
            });
            let mut e = self.device.create_command_encoder(&Default::default());
            for (k, (b, some)) in blocks.iter().zip(some.chunks(BLOCK / 4)).enumerate() {
                b.unmap();
                e.copy_buffer_to_buffer(b, 0, to, at + ((i * BLOCKS / 2 + k) * BLOCK) as u64, 4 * some.len() as u64);
            }
            sent[i % 2] = Some(self.submit(Some(e.finish())));
        }
        self.shelve(THERE, shelf.drain(..));
        self.spend(Kind::There, since);
        self.sound()
    }

    /// The blocks of memory for one way, for the caller alone; [`Gpu::shelve`] puts them back.
    fn shelf(&self, way: usize) -> Option<Vec<Buffer>> {
        let mut shelf = std::mem::take(&mut *locked(&self.shelves[way]));
        let usage = if way == THERE { BufferUsages::MAP_WRITE | BufferUsages::COPY_SRC } else { BufferUsages::MAP_READ | BufferUsages::COPY_DST };
        while shelf.len() < BLOCKS {
            match self.fresh(BLOCK as u64, usage) {
                Some(b) => shelf.push(b),
                None => {
                    self.shelve(way, shelf.drain(..));
                    return None;
                }
            }
        }
        self.sound().map(|()| shelf)
    }

    fn shelve(&self, way: usize, blocks: impl Iterator<Item = Buffer>) {
        let mut shelf = locked(&self.shelves[way]);
        shelf.extend(blocks);
        shelf.truncate(BLOCKS);
    }

    /// Make a block that the card is done with readable or writable here.
    fn map(&self, b: &Buffer, mode: MapMode) -> Option<()> {
        let (tell, told) = std::sync::mpsc::channel();
        b.map_async(mode, .., move |r| {
            let _ = tell.send(r);
        });
        if let Err(e) = self.device.poll(wgpu::PollType::Poll) {
            self.fail(format!("the graphics card did not answer: {e}"));
        }
        // Not ready in the one case that the card still copies into it.
        let answer = told.try_recv().or_else(|_| {
            self.hears(None);
            heard(&told)
        });
        if !matches!(answer, Ok(Ok(()))) {
            self.fail(format!("memory shared with the card cannot be used: {answer:?}"));
        }
        self.sound()
    }

    /// Wait until the card has done what was handed over as `index`, or all of it.
    fn wait(&self, index: wgpu::SubmissionIndex) -> Option<()> {
        let since = Instant::now();
        self.hears(Some(index));
        self.spend(Kind::Wait, since);
        self.sound()
    }

    fn hears(&self, submission_index: Option<wgpu::SubmissionIndex>) {
        let timeout = Some(if self.is_software() { PATIENCE_SOFT } else { PATIENCE });
        if let Err(e) = self.device.poll(wgpu::PollType::Wait { submission_index, timeout }) {
            self.hangs.store(true, Ordering::Relaxed);
            self.broken(format!("the graphics card stopped answering: {e}"));
        }
    }

    /// The program `entry` of `source`, made once. `key` names the source.
    fn program(&self, key: &str, entry: &str, source: &dyn Fn() -> String) -> Option<ComputePipeline> {
        self.sound()?;
        let name = format!("{key}/{entry}");
        if let Some(p) = locked(&self.programs).get(&name) {
            return Some(p.clone());
        }
        let text = wgpu::ShaderModuleDescriptor { label: Some(key), source: wgpu::ShaderSource::Wgsl(source().into()) };
        // SAFETY: what is left out is only the guard against loops without an end; every loop in
        // our programs counts to a constant or to a number held below one.
        let checks = wgpu::ShaderRuntimeChecks { force_loop_bounding: false, ..wgpu::ShaderRuntimeChecks::checked() };
        let module = unsafe { self.device.create_shader_module_trusted(text, checks) };
        let p = self.device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(&name),
            layout: None,
            module: &module,
            entry_point: Some(entry),
            // Every program writes its shared memory before it reads it.
            compilation_options: wgpu::PipelineCompilationOptions { zero_initialize_workgroup_memory: false, ..Default::default() },
            cache: None,
        });
        self.sound()?;
        locked(&self.programs).insert(name, p.clone());
        Some(p)
    }

    /// Operations that take about [`PIECE`], as far as is known.
    pub(super) fn pace(&self) -> f64 {
        *locked(&self.pace)
    }

    /// Go on where another has left.
    pub(crate) fn go_on<'a>(&'a self, left: Option<Left>, stop: crate::Stop<'a>) -> Work<'a> {
        let work = self.work(stop);
        match left {
            Some(Left { sent, ahead, over, done }) => Work { sent, ahead, over, done, ..work },
            None => work,
        }
    }

    /// Begin a stage; `stop` is asked whenever a piece is handed over.
    pub(crate) fn work<'a>(&'a self, stop: crate::Stop<'a>) -> Work<'a> {
        Work { gpu: self, stop, open: None, sent: VecDeque::new(), ahead: 0, over: 0, done: Instant::now(), since: Instant::now() }
    }
}

/// A program and where its text comes from.
#[derive(Clone, Copy)]
pub(crate) struct Program<'a> {
    /// Names the text: the same key, the same text.
    pub key: &'a str,
    pub entry: &'a str,
    pub source: &'a dyn Fn() -> String,
}

/// Pieces of work in their order. Whoever draws the desktop gets its turn between two of them.
pub(crate) struct Work<'a> {
    gpu: &'a Gpu,
    stop: crate::Stop<'a>,
    open: Option<Open>,
    sent: VecDeque<Piece>,
    /// How many pieces were handed over, and how many are known to be done.
    ahead: usize,
    over: usize,
    /// When the last piece known to be done was.
    done: Instant,
    /// When the stage at hand began.
    since: Instant,
}

/// The piece that is being written.
struct Open {
    _number: Number,
    encoder: wgpu::CommandEncoder,
    /// Runs follow each other in one pass, but for watched ones and copies between them.
    pass: Option<ComputePass<'static>>,
    /// The runs' numbers, there and as they are collected.
    numbers: Buffer,
    bytes: Vec<u8>,
    /// Operations in it.
    cost: f64,
    /// The card's clock before and after each run, and the runs' names.
    stamps: Option<(QuerySet, Vec<String>)>,
}

/// The number of a piece that is being written, in [`Spares`] for as long.
struct Number(u64, Arc<Mutex<Spares>>);

impl Number {
    fn next(spares: &Arc<Mutex<Spares>>) -> Number {
        let mut own = locked(spares);
        own.begun += 1;
        let number = own.begun;
        own.open.push(number);
        Number(number, spares.clone())
    }
}

impl Drop for Number {
    fn drop(&mut self) {
        locked(&self.1).open.retain(|o| *o != self.0);
    }
}

struct Piece {
    index: wgpu::SubmissionIndex,
    cost: f64,
    at: Instant,
    /// The clock's readings on their way back, and the runs' names.
    stamps: Option<(Buffer, Vec<String>)>,
    /// The stage that ends with it.
    ends: Option<&'static str>,
}

/// The pieces that [`Work::leave`] left to [`Gpu::go_on`].
pub(crate) struct Left {
    sent: VecDeque<Piece>,
    ahead: usize,
    over: usize,
    done: Instant,
}

/// Numbers on their way back: [`Work::answer`] waits for them.
pub(crate) struct Answer<T> {
    here: Option<Buffer>,
    /// The piece they come with.
    piece: usize,
    told: std::sync::mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>,
    came: Option<Result<(), wgpu::BufferAsyncError>>,
    len: usize,
    kind: std::marker::PhantomData<T>,
}

impl Work<'_> {
    fn open(&mut self) -> &mut Open {
        let gpu = self.gpu;
        self.open.get_or_insert_with(|| Open {
            _number: Number::next(&gpu.spares),
            encoder: gpu.device.create_command_encoder(&Default::default()),
            pass: None,
            numbers: gpu.device.create_buffer(&wgpu::BufferDescriptor { label: None, size: (RUNS * NUMBERS) as u64, usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST, mapped_at_creation: false }),
            bytes: Vec::new(),
            cost: 0.0,
            stamps: gpu.watched.load(Ordering::Relaxed).then(|| {
                let set = gpu.device.create_query_set(&wgpu::QuerySetDescriptor { label: None, ty: wgpu::QueryType::Timestamp, count: 2 * RUNS as u32 });
                (set, Vec::new())
            }),
        })
    }

    /// Add a program's run to the piece at hand: `numbers` are its binding 0, `buffers` the
    /// others, each with its place. `cost` is about how many operations it takes: once a piece holds enough of
    /// them it is handed over.
    pub(crate) fn run(&mut self, p: Program, numbers: &[u32], buffers: &[(u32, &Buffer)], groups: [u32; 3], cost: f64) -> Option<()> {
        let gpu = self.gpu;
        let full = |o: &Open| (o.cost > 0.0 && o.cost + cost > *locked(&gpu.pace)) || o.bytes.len() + NUMBERS > RUNS * NUMBERS;
        if self.open.as_ref().is_some_and(full) {
            self.send()?;
        }
        locked(&gpu.moved).operations += cost;
        let pipeline = gpu.program(p.key, p.entry, p.source)?;
        if groups.contains(&0) {
            return Some(());
        }
        let limits = gpu.device.limits();
        if groups.iter().any(|g| *g > limits.max_compute_workgroups_per_dimension) || 4 * numbers.len() > NUMBERS || limits.min_uniform_buffer_offset_alignment as usize > NUMBERS {
            gpu.fail(format!("{groups:?} groups with {} numbers are more than the card takes", numbers.len()));
            return None;
        }
        let since = Instant::now();
        let open = self.open();
        open.cost += cost;
        let offset = open.bytes.len();
        open.bytes.extend_from_slice(bytemuck::cast_slice(numbers));
        // Uniforms come in sixteens.
        let size = std::num::NonZeroU64::new((4 * numbers.len()).next_multiple_of(16) as u64);
        open.bytes.resize(offset + NUMBERS, 0);
        let first = wgpu::BufferBinding { buffer: &open.numbers, offset: offset as u64, size };
        let entries: Vec<_> = std::iter::once(wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::Buffer(first) })
            .chain(buffers.iter().map(|(binding, b)| wgpu::BindGroupEntry { binding: *binding, resource: b.as_entire_binding() }))
            .collect();
        let bound = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor { label: None, layout: &pipeline.get_bind_group_layout(0), entries: &entries });
        if let Some((set, names)) = &mut open.stamps {
            open.pass = None;
            let at = 2 * names.len() as u32;
            names.push(format!("{}: {}", p.key.split(' ').next().unwrap_or_default(), p.entry));
            let timestamp_writes = Some(wgpu::ComputePassTimestampWrites { query_set: set, beginning_of_pass_write_index: Some(at), end_of_pass_write_index: Some(at + 1) });
            open.pass = Some(open.encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: None, timestamp_writes }).forget_lifetime());
        }
        let pass = open.pass.get_or_insert_with(|| open.encoder.begin_compute_pass(&Default::default()).forget_lifetime());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bound, &[]);
        pass.dispatch_workgroups(groups[0], groups[1], groups[2]);
        locked(&gpu.look).runs += 1;
        gpu.spend(Kind::Write, since);
        gpu.sound()
    }

    /// Copy `len` numbers of `from`, from its number `at` on, into `to` from its number `there` on.
    pub(crate) fn copy(&mut self, (from, at): (&Buffer, usize), (to, there): (&Buffer, usize), len: usize) -> Option<()> {
        let [at, there, len] = [at, there, len].map(|n| 4 * n as u64);
        let open = self.open();
        open.pass = None;
        open.encoder.copy_buffer_to_buffer(from, at, to, there, len);
        self.gpu.sound()
    }

    /// Make `len` numbers of `of` zero, from its number `at` on.
    pub(crate) fn clear(&mut self, of: &Buffer, at: usize, len: usize) -> Option<()> {
        let open = self.open();
        open.pass = None;
        open.encoder.clear_buffer(of, 4 * at as u64, Some(4 * len as u64));
        self.gpu.sound()
    }

    /// Hand the piece over, and wait while the card has enough to do. `None` once the picture is
    /// not wanted any more or the card failed.
    pub(crate) fn send(&mut self) -> Option<()> {
        let gpu = self.gpu;
        if let Some(mut open) = self.open.take() {
            let since = Instant::now();
            open.pass = None;
            if !open.bytes.is_empty() {
                gpu.queue.write_buffer(&open.numbers, 0, &open.bytes);
            }
            let stamps = open.stamps.filter(|(_, names)| !names.is_empty()).map(|(set, names)| {
                let size = 16 * names.len() as u64;
                let buffer = |usage| gpu.device.create_buffer(&wgpu::BufferDescriptor { label: None, size, usage, mapped_at_creation: false });
                let (there, here) = (buffer(BufferUsages::QUERY_RESOLVE | BufferUsages::COPY_SRC), buffer(BufferUsages::MAP_READ | BufferUsages::COPY_DST));
                open.encoder.resolve_query_set(&set, 0..2 * names.len() as u32, &there, 0);
                open.encoder.copy_buffer_to_buffer(&there, 0, &here, 0, size);
                (here, names)
            });
            let index = gpu.submit(Some(open.encoder.finish()));
            self.sent.push_back(Piece { index, cost: open.cost, at: Instant::now(), stamps, ends: None });
            self.ahead += 1;
            locked(&gpu.look).pieces += 1;
            gpu.spend(Kind::Write, since);
        }
        let most = AHEAD as f64 * *locked(&gpu.pace);
        while self.sent.len() > SMALL || self.sent.len() > AHEAD && self.sent.iter().map(|p| p.cost).sum::<f64>() > most {
            self.first_done()?;
        }
        gpu.sound()?;
        (!(self.stop)()).then_some(())
    }

    /// Wait for the oldest piece, and learn from it how much the next ones should hold.
    fn first_done(&mut self) -> Option<()> {
        let Some(piece) = self.sent.pop_front() else { return self.gpu.sound() };
        self.gpu.wait(piece.index)?;
        self.over += 1;
        let from = std::mem::replace(&mut self.done, Instant::now()).max(piece.at);
        let mut pace = locked(&self.gpu.pace);
        if piece.cost > 0.25 * *pace {
            let took = (self.done - from).as_secs_f64().max(1e-4);
            // By no more than twice at once: a single piece may have waited for somebody else's.
            let more = (PIECE.as_secs_f64() / took * piece.cost / *pace).clamp(0.5, 2.0);
            *pace = (*pace * more).clamp(LEAST, 1e12);
        }
        drop(pace);
        if let Some(stage) = piece.ends {
            self.gpu.keep_lap(stage, self.done - std::mem::replace(&mut self.since, self.done));
        }
        if let Some((here, names)) = piece.stamps {
            self.read_clock(&here, names)?;
        }
        self.gpu.sound()
    }

    fn read_clock(&mut self, here: &Buffer, names: Vec<String>) -> Option<()> {
        let gpu = self.gpu;
        gpu.map(here, MapMode::Read)?;
        let view = here.get_mapped_range(..);
        let ticks: Vec<u64> = view.chunks_exact(8).map(|b| b.iter().rev().fold(0, |v, b| v << 8 | u64::from(*b))).collect();
        let first = locked(&gpu.look).clock(ticks[0]);
        let nanos = f64::from(gpu.queue.get_timestamp_period());
        let at = |t: u64| Duration::from_nanos((t.saturating_sub(first) as f64 * nanos) as u64);
        let runs = names.into_iter().zip(ticks.chunks_exact(2)).map(|(what, t)| super::look::Stretch { what, from: at(t[0]), to: at(t[1]) });
        locked(&gpu.look).card.extend(runs);
        gpu.sound()
    }

    /// Hand over what is open and wait until all of it is done.
    pub(crate) fn finish(&mut self) -> Option<()> {
        self.send()?;
        while !self.sent.is_empty() {
            self.first_done()?;
        }
        self.gpu.sound()
    }

    /// Hand over what is open, for somebody else to go on from there.
    pub(crate) fn leave(mut self) -> Option<Left> {
        self.send()?;
        Some(Left { sent: self.sent, ahead: self.ahead, over: self.over, done: self.done })
    }

    /// A stage ends with what is written so far; its time is known once the card has done that.
    pub(crate) fn ends(&mut self, stage: &'static str) -> Option<()> {
        self.send()?;
        self.gpu.note_taken(stage);
        match self.sent.back_mut() {
            // Two that end with the same piece are told as one.
            Some(last) => last.ends = Some(stage),
            None => self.gpu.keep_lap(stage, std::mem::replace(&mut self.since, Instant::now()).elapsed()),
        }
        Some(())
    }

    /// Wait until all of it is done, and give back to the system the memory that it needs no
    /// more: where the next step needs much of another size.
    pub(crate) fn rest(&mut self) -> Option<()> {
        self.finish()?;
        self.gpu.rest();
        Some(())
    }

    /// Whether an answer is there already.
    pub(crate) fn ready<T>(&self, a: &mut Answer<T>) -> bool {
        if a.came.is_none() {
            a.came = a.told.try_recv().ok();
        }
        a.here.is_none() || a.came.is_some()
    }

    /// Ask for the first `len` numbers of a buffer as they are once everything before is done,
    /// and go on.
    pub(crate) fn ask<T>(&mut self, from: &Buffer, len: usize) -> Option<Answer<T>> {
        const { assert!(size_of::<T>() == 4) };
        let (tell, told) = std::sync::mpsc::channel();
        let mut here = None;
        if len > 0 {
            let size = 4 * len as u64;
            let b = self.gpu.device.create_buffer(&wgpu::BufferDescriptor { label: None, size, usage: BufferUsages::MAP_READ | BufferUsages::COPY_DST, mapped_at_creation: false });
            self.gpu.sound()?;
            let open = self.open();
            open.pass = None;
            open.encoder.copy_buffer_to_buffer(from, 0, &b, 0, size);
            self.send()?;
            b.map_async(MapMode::Read, .., move |r| {
                let _ = tell.send(r);
            });
            here = Some(b);
        }
        Some(Answer { here, piece: self.ahead, told, came: None, len, kind: Default::default() })
    }

    /// The numbers that were asked for.
    pub(crate) fn answer<T: bytemuck::AnyBitPattern>(&mut self, mut a: Answer<T>) -> Option<Vec<T>> {
        while !self.ready(&mut a) && self.over < a.piece {
            self.first_done()?;
        }
        let Some(here) = a.here else { return Some(Vec::new()) };
        match a.came.map_or_else(|| heard(&a.told), Ok) {
            Ok(Ok(())) => {}
            other => {
                self.gpu.fail(format!("the answer cannot be read: {other:?}"));
                return None;
            }
        }
        let since = Instant::now();
        locked(&self.gpu.moved).back += 4 * a.len as u64;
        let numbers = bytemuck::cast_slice(&here.get_mapped_range(..)).to_vec();
        self.gpu.spend(Kind::Back, since);
        Some(numbers)
    }

    /// Go through the first `len` numbers of a buffer, once everything before is done: `each`
    /// has them in their order, `block` at a time (as many of those as fit in [`BLOCK`]) with the
    /// place of the first. While it looks at some the card copies the next.
    pub(crate) fn read<T: bytemuck::AnyBitPattern>(&mut self, from: &Buffer, len: usize, block: usize, each: impl FnMut(usize, &[T])) -> Option<()> {
        self.read_made(from, len, block, |_, _| Some(()), each)
    }

    /// [`Work::read`] of what is still to be made: `make` writes the work down that makes the
    /// first so many numbers, unless it has before.
    pub(crate) fn read_made<T: bytemuck::AnyBitPattern>(
        &mut self,
        from: &Buffer,
        len: usize,
        block: usize,
        mut make: impl FnMut(&mut Self, usize) -> Option<()>,
        mut each: impl FnMut(usize, &[T]),
    ) -> Option<()> {
        const { assert!(size_of::<T>() == 4) };
        let gpu = self.gpu;
        let some = BLOCK / 4 / block * block;
        if some == 0 {
            gpu.fail(format!("{block} numbers do not fit in one block"));
            return None;
        }
        self.send()?;
        let mut shelf = gpu.shelf(BACK)?;
        let mut sent: VecDeque<(Buffer, wgpu::SubmissionIndex, usize, usize)> = VecDeque::new();
        let mut asked = 0;
        loop {
            while asked < len && !shelf.is_empty() {
                make(self, (asked + some).min(len))?;
                self.send()?;
                let here = shelf.pop()?;
                let mut e = gpu.device.create_command_encoder(&Default::default());
                e.copy_buffer_to_buffer(from, 4 * asked as u64, &here, 0, 4 * some.min(len - asked) as u64);
                sent.push_back((here, gpu.submit(Some(e.finish())), asked, self.ahead));
                asked += some;
            }
            // What was handed over before them is done before them.
            let Some((here, index, first, before)) = sent.pop_front() else { break };
            while self.over < before {
                self.first_done()?;
            }
            gpu.wait(index)?;
            gpu.map(&here, MapMode::Read)?;
            let since = Instant::now();
            {
                let view = here.get_mapped_range(..);
                each(first, &bytemuck::cast_slice(&view)[..some.min(len - first)]);
            }
            here.unmap();
            gpu.spend(Kind::Back, since);
            shelf.push(here);
            if (self.stop)() {
                return None;
            }
        }
        gpu.shelve(BACK, shelf.into_iter());
        locked(&gpu.moved).back += 4 * len as u64;
        gpu.sound()
    }

    /// The first `len` numbers of a buffer, once everything before is done.
    pub(crate) fn take<T: bytemuck::AnyBitPattern + bytemuck::NoUninit + Send + Sync>(&mut self, from: &Buffer, len: usize) -> Option<Vec<T>> {
        if 4 * len < BLOCK {
            let asked = self.ask(from, len)?;
            return self.answer(asked);
        }
        let mut out: Vec<T> = bytemuck::zeroed_vec(len);
        self.take_into(from, &mut out)?;
        Some(out)
    }

    /// [`Work::take`] into memory that is there already.
    pub(crate) fn take_into<T: bytemuck::AnyBitPattern + bytemuck::NoUninit + Send + Sync>(&mut self, from: &Buffer, out: &mut [T]) -> Option<()> {
        self.read(from, out.len(), 1, |first, numbers| {
            out[first..].par_chunks_mut(SOME).zip(numbers.par_chunks(SOME)).for_each(|(o, n)| o.copy_from_slice(n));
        })
    }
}

/// Numbers one thread copies at a time.
const SOME: usize = 1 << 16;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::tests::card;

    const ADD: &str = "@group(0) @binding(0) var<uniform> n: vec4u;
@group(0) @binding(1) var<storage, read_write> v: array<u32>;
@compute @workgroup_size(64) fn add(@builtin(global_invocation_id) id: vec3u) { v[id.x] += n.x; }";

    /// What a stage had at once is what was asked for and not given back, its spares with it, and
    /// the next one begins with what is still there.
    #[test]
    fn memory_is_counted_for_each_stage() {
        // A device of its own: the other tests ask for memory too.
        if card("memory_is_counted_for_each_stage").is_none() {
            return;
        }
        let gpu = Gpu::open(Pick::Any).unwrap();
        const LEN: usize = 1 << 19;
        let (a, b) = (gpu.room(LEN).unwrap(), gpu.room(LEN).unwrap());
        drop(a);
        let c = gpu.room(LEN).unwrap();
        gpu.lap("first", Instant::now());
        gpu.rest();
        drop((b, c));
        gpu.rest();
        let d = gpu.room(LEN / 2).unwrap();
        gpu.lap("second", Instant::now());
        gpu.lap("third", Instant::now());
        let taken = gpu.taken();
        let counted: Vec<_> = taken.iter().map(|t| (t.stage, t.counted / LEN as u64)).collect();
        assert_eq!(counted, [("first", 8), ("second", 8), ("third", 2)]);
        assert!(taken.iter().all(|t| t.reserved == 0 || t.reserved >= t.counted.min(4 * LEN as u64)));
        drop(d);
    }

    /// Memory let go serves again once every piece that was being written then is handed over, and
    /// only for something not much smaller.
    #[test]
    fn memory_serves_again_only_after_who_had_it() {
        let Some(gpu) = card("memory_serves_again_only_after_who_had_it") else { return };
        let usage = BufferUsages::STORAGE;
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor { label: None, size: 4096, usage, mapped_at_creation: false });
        let spares = Arc::new(Mutex::new(Spares::default()));
        let (first, second) = (Number::next(&spares), Number::next(&spares));
        drop(Room { buffer: buffer.clone(), spares: spares.clone() });
        let later = Number::next(&spares);
        let again = |bytes| locked(&spares).again(bytes);
        assert!(again(4096).is_none());
        drop(first);
        assert!(again(4096).is_none());
        drop(second);
        assert!(again(4100).is_none() && again(1020).is_none());
        assert!(again(1024) == Some(buffer) && again(1024).is_none());
        drop(later);
    }

    /// Memory that serves again is zero where it was asked for so, holds what is given where that
    /// is, and never serves while a piece still to be handed over uses it for something else.
    #[test]
    fn memory_serves_again_as_if_it_were_new() {
        let Some(gpu) = card("memory_serves_again_as_if_it_were_new") else { return };
        const LEN: usize = 64 * 7919;
        let add = |work: &mut Work, n: u32, to: &Buffer| {
            let program = Program { key: "add", entry: "add", source: &|| ADD.into() };
            work.run(program, &[n, 0, 0, 0], &[(1, to)], [(LEN / 64) as u32, 1, 1], 1.0).unwrap();
        };
        let mut work = gpu.work(&|| false);
        let first = gpu.give(&vec![5u32; LEN]).unwrap();
        add(&mut work, 1, &first);
        drop(first);
        // The piece that adds to it has not been handed over.
        let second = gpu.room(LEN).unwrap();
        add(&mut work, 2, &second);
        work.send().unwrap();
        let third = gpu.room(LEN).unwrap();
        add(&mut work, 3, &third);
        assert_eq!(work.take::<u32>(&second, LEN).unwrap(), vec![2; LEN]);
        assert_eq!(work.take::<u32>(&third, LEN).unwrap(), vec![3; LEN]);
        // Asked for as zero, let go unused, and given something.
        drop(third);
        drop(gpu.room(LEN).unwrap());
        let fourth = gpu.give(&vec![7u32; LEN]).unwrap();
        add(&mut work, 1, &fourth);
        // Zero but for what is given later.
        let fifth = gpu.room(LEN).unwrap();
        gpu.give_at(&fifth, 3, &[9u32]).unwrap();
        assert_eq!(work.take::<u32>(&fourth, LEN).unwrap(), vec![8; LEN]);
        let fifth = work.take::<u32>(&fifth, LEN).unwrap();
        assert!(fifth.iter().enumerate().all(|(i, v)| *v == if i == 3 { 9 } else { 0 }));
        assert_eq!(gpu.fault(), None);
    }

    /// The same while others ask for memory too: what one of them has made zero is not what
    /// another has meanwhile been given.
    #[test]
    fn memory_serves_several_at_once() {
        let Some(gpu) = card("memory_serves_several_at_once") else { return };
        std::thread::scope(|s| {
            for me in 1..=4u32 {
                s.spawn(move || {
                    let mut work = gpu.work(&|| false);
                    // Too few for anyone else's.
                    const LEN: usize = 192;
                    for i in 0..1500 {
                        let (zero, mine) = (gpu.room(LEN).unwrap(), gpu.room(LEN).unwrap());
                        gpu.give_at(&mine, 0, &[me * 10_000 + i; LEN]).unwrap();
                        let given = gpu.give(&[me * 20_000 + i; LEN]).unwrap();
                        let program = Program { key: "add", entry: "add", source: &|| ADD.into() };
                        for b in [&zero, &mine, &given] {
                            work.run(program, &[1, 0, 0, 0], &[(1, b)], [(LEN / 64) as u32, 1, 1], 1.0).unwrap();
                        }
                        for (b, n) in [(&zero, 0), (&mine, me * 10_000 + i), (&given, me * 20_000 + i)] {
                            assert_eq!(work.take::<u32>(b, LEN).unwrap(), vec![n + 1; LEN], "{me} {i}");
                        }
                    }
                });
            }
        });
    }

    /// Whoever asks the card how far it is may be told that somebody else's answer has come, and
    /// tell them only after they saw that the work is done.
    #[test]
    fn an_answer_that_somebody_else_hears_of_arrives() {
        let Some(gpu) = card("an_answer_that_somebody_else_hears_of_arrives") else { return };
        let over = AtomicBool::new(false);
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| {
                    while !over.load(Ordering::Relaxed) {
                        let _ = gpu.device.poll(wgpu::PollType::Poll);
                    }
                });
            }
            let mut work = gpu.work(&|| false);
            let some = gpu.give(&[1u32, 2, 3]).unwrap();
            let all = (0..3000).all(|_| work.take::<u32>(&some, 3) == Some(vec![1, 2, 3]));
            over.store(true, Ordering::Relaxed);
            assert!(all, "{:?}", gpu.fault());
        });
    }
}

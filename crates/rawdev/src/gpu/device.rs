//! One graphics card through Vulkan: programs, buffers, and work handed over in short pieces.
//!
//! Nothing in here panics on a card that fails. The first thing that goes wrong is kept as the
//! [`Gpu::fault`], everything after it answers `None`, and the caller starts again on the
//! processor.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use wgpu::{Buffer, BufferUsages, ComputePipeline};

/// Memory one group of threads must be able to share: what the patches' largest program takes.
/// Every desktop card since 2016 has it; WebGPU promises only half.
const SHARED: u32 = 32 << 10;
/// Pieces of work handed over and not yet done. Two keep the card busy while the next is written.
const AHEAD: usize = 2;
/// What a piece of work should take. The desktop is drawn between two pieces, by the same card.
const PIECE: Duration = Duration::from_millis(12);
/// Operations in the first piece, before anything is known of the card, and in the smallest.
const FIRST: f64 = 4e9;
const LEAST: f64 = 2.5e8;
/// A piece takes milliseconds. A card that has not answered in this time never will.
const PATIENCE: Duration = Duration::from_secs(20);
/// The same for a program that only plays a card.
const PATIENCE_SOFT: Duration = Duration::from_secs(600);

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

pub struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    info: wgpu::AdapterInfo,
    programs: Mutex<HashMap<String, ComputePipeline>>,
    fault: Arc<Mutex<Option<String>>>,
    laps: Mutex<Vec<(&'static str, Duration)>>,
    moved: Mutex<Moved>,
    /// Operations that take about [`PIECE`].
    pace: Mutex<f64>,
    /// The test photos of [`Gpu::prove`], for Bayer and for X-Trans.
    pub(super) proofs: Mutex<[Option<super::proof::Proof>; super::proof::ALL]>,
    /// The card stopped answering; see [`Gpu::hangs`].
    hangs: AtomicBool,
}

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
        let (error, lost) = (keep(&fault), keep(&fault));
        device.on_uncaptured_error(Arc::new(move |e: wgpu::Error| error(e.to_string())));
        device.set_device_lost_callback(move |why, text| lost(format!("the graphics card was lost ({why:?}) {text}")));
        Ok(Gpu { device, queue, info, programs: Default::default(), fault, laps: Default::default(), moved: Default::default(), pace: Mutex::new(FIRST), proofs: Default::default(), hangs: AtomicBool::new(false) })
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
                self.fail("the work for the graphics card broke off");
                None
            }
        }
    }

    pub(crate) fn fail(&self, why: impl Into<String>) {
        locked(&self.fault).get_or_insert(why.into());
    }

    fn sound(&self) -> Option<()> {
        locked(&self.fault).is_none().then_some(())
    }

    /// The time each stage of the last picture took, from handing its data over to having
    /// the answer in the processor's memory.
    pub fn laps(&self) -> Vec<(&'static str, Duration)> {
        std::mem::take(&mut locked(&self.laps))
    }

    /// What it was given to do since this was last asked.
    pub fn moved(&self) -> Moved {
        std::mem::take(&mut locked(&self.moved))
    }

    pub(super) fn keep_moved(&self, m: Moved) {
        *locked(&self.moved) = m;
    }

    pub(crate) fn lap(&self, stage: &'static str, since: Instant) {
        self.keep_lap(stage, since.elapsed());
    }

    pub(super) fn keep_lap(&self, stage: &'static str, took: Duration) {
        locked(&self.laps).push((stage, took));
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
    pub(crate) fn room(&self, len: usize) -> Option<Buffer> {
        let bytes = (len.max(4) * 4) as u64;
        let most = self.device.limits().max_storage_buffer_binding_size.min(self.device.limits().max_buffer_size);
        if bytes > most {
            self.fail(format!("the picture needs {bytes} bytes in one piece, the card gives {most}"));
        }
        self.sound()?;
        let usage = BufferUsages::STORAGE | BufferUsages::COPY_SRC | BufferUsages::COPY_DST;
        let b = self.device.create_buffer(&wgpu::BufferDescriptor { label: None, size: bytes, usage, mapped_at_creation: false });
        self.sound()?;
        if let Some(r) = self.device.generate_allocator_report() {
            let mut moved = locked(&self.moved);
            moved.memory = moved.memory.max(r.total_reserved_bytes);
        }
        Some(b)
    }

    /// A copy of `data` on the card.
    pub(crate) fn give<T: bytemuck::NoUninit>(&self, data: &[T]) -> Option<Buffer> {
        const { assert!(size_of::<T>() == 4) };
        let b = self.room(data.len())?;
        if !data.is_empty() {
            self.queue.write_buffer(&b, 0, bytemuck::cast_slice(data));
            locked(&self.moved).there += 4 * data.len() as u64;
        }
        self.sound().map(|()| b)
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

    /// Begin a stage; `stop` is asked whenever a piece is handed over.
    pub(crate) fn work<'a>(&'a self, stop: crate::Stop<'a>) -> Work<'a> {
        Work { gpu: self, stop, open: None, cost: 0.0, sent: VecDeque::new(), done: Instant::now() }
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
    open: Option<wgpu::CommandEncoder>,
    /// Operations in it.
    cost: f64,
    sent: VecDeque<Piece>,
    /// When the last piece known to be done was.
    done: Instant,
}

struct Piece {
    index: wgpu::SubmissionIndex,
    cost: f64,
    at: Instant,
}

impl Work<'_> {
    fn encoder(&mut self) -> &mut wgpu::CommandEncoder {
        self.open.get_or_insert_with(|| self.gpu.device.create_command_encoder(&Default::default()))
    }

    /// Add a program's run to the piece at hand: `numbers` are its binding 0, `buffers` the
    /// others, each with its place. `cost` is about how many operations it takes: once a piece holds enough of
    /// them it is handed over.
    pub(crate) fn run(&mut self, p: Program, numbers: &[u32], buffers: &[(u32, &Buffer)], groups: [u32; 3], cost: f64) -> Option<()> {
        let gpu = self.gpu;
        if self.cost > 0.0 && self.cost + cost > *locked(&gpu.pace) {
            self.send()?;
        }
        self.cost += cost;
        locked(&gpu.moved).operations += cost;
        let pipeline = gpu.program(p.key, p.entry, p.source)?;
        if groups.contains(&0) {
            return Some(());
        }
        let most = gpu.device.limits().max_compute_workgroups_per_dimension;
        if groups.iter().any(|g| *g > most) {
            gpu.fail(format!("{groups:?} groups are more than the card takes"));
            return None;
        }
        // Uniforms come in sixteens.
        let mut numbers = numbers.to_vec();
        numbers.resize(numbers.len().next_multiple_of(4), 0);
        let size = 4 * numbers.len() as u64;
        let first = gpu.device.create_buffer(&wgpu::BufferDescriptor { label: None, size, usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST, mapped_at_creation: false });
        gpu.queue.write_buffer(&first, 0, bytemuck::cast_slice(&numbers));
        let entries: Vec<_> = std::iter::once((0, &first))
            .chain(buffers.iter().copied())
            .map(|(binding, b)| wgpu::BindGroupEntry { binding, resource: b.as_entire_binding() })
            .collect();
        let bound = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor { label: None, layout: &pipeline.get_bind_group_layout(0), entries: &entries });
        let mut pass = self.encoder().begin_compute_pass(&Default::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bound, &[]);
        pass.dispatch_workgroups(groups[0], groups[1], groups[2]);
        drop(pass);
        gpu.sound()
    }

    /// Hand the piece over, and wait while the card has enough to do. `None` once the picture is
    /// not wanted any more or the card failed.
    pub(crate) fn send(&mut self) -> Option<()> {
        if let Some(e) = self.open.take() {
            let index = self.gpu.queue.submit([e.finish()]);
            self.sent.push_back(Piece { index, cost: std::mem::take(&mut self.cost), at: Instant::now() });
        }
        while self.sent.len() > AHEAD {
            self.first_done()?;
        }
        self.gpu.sound()?;
        (!(self.stop)()).then_some(())
    }

    /// Wait for the oldest piece, and learn from it how much the next ones should hold.
    fn first_done(&mut self) -> Option<()> {
        let Some(piece) = self.sent.pop_front() else { return self.gpu.sound() };
        let timeout = Some(if self.gpu.is_software() { PATIENCE_SOFT } else { PATIENCE });
        if let Err(e) = self.gpu.device.poll(wgpu::PollType::Wait { submission_index: Some(piece.index), timeout }) {
            self.gpu.hangs.store(true, Ordering::Relaxed);
            self.gpu.fail(format!("the graphics card stopped answering: {e}"));
        }
        let from = std::mem::replace(&mut self.done, Instant::now()).max(piece.at);
        let mut pace = locked(&self.gpu.pace);
        if piece.cost > 0.25 * *pace {
            let took = (self.done - from).as_secs_f64().max(1e-4);
            // By no more than twice at once: a single piece may have waited for somebody else's.
            let more = (PIECE.as_secs_f64() / took * piece.cost / *pace).clamp(0.5, 2.0);
            *pace = (*pace * more).clamp(LEAST, 1e12);
        }
        drop(pace);
        self.gpu.sound()
    }

    /// Hand over what is open and wait until all of it is done.
    pub(crate) fn finish(&mut self) -> Option<()> {
        self.send()?;
        while !self.sent.is_empty() {
            self.first_done()?;
        }
        self.gpu.sound()
    }

    /// The first `len` numbers of a buffer, once everything before is done.
    pub(crate) fn take<T: bytemuck::AnyBitPattern + bytemuck::NoUninit + Send + Sync>(&mut self, from: &Buffer, len: usize) -> Option<Vec<T>> {
        use rayon::prelude::*;
        const { assert!(size_of::<T>() == 4) };
        if len == 0 {
            return Some(Vec::new());
        }
        let size = 4 * len as u64;
        let usage = BufferUsages::MAP_READ | BufferUsages::COPY_DST;
        let here = self.gpu.device.create_buffer(&wgpu::BufferDescriptor { label: None, size, usage, mapped_at_creation: false });
        self.gpu.sound()?;
        self.encoder().copy_buffer_to_buffer(from, 0, &here, 0, size);
        self.send()?;
        let (tell, told) = std::sync::mpsc::channel();
        here.map_async(wgpu::MapMode::Read, .., move |r| {
            let _ = tell.send(r);
        });
        self.finish()?;
        match told.try_recv() {
            Ok(Ok(())) => {}
            other => {
                self.gpu.fail(format!("the answer cannot be read: {other:?}"));
                return None;
            }
        }
        locked(&self.gpu.moved).back += size;
        let view = here.get_mapped_range(..);
        let numbers: &[T] = bytemuck::cast_slice(&view);
        Some(numbers.par_iter().with_min_len(1 << 14).copied().collect())
    }
}

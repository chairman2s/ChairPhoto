//! Bounded LIFO worker pool for image rendering with in-flight deduplication.
//!
//! # Design
//!
//! A fast grid scroll can ask for hundreds of thumbnails within milliseconds.
//! The old approach spawned one OS thread per request, potentially launching hundreds
//! of threads and exiv2/exiftool subprocesses in parallel, all racing each other with
//! no priority ordering.
//!
//! This pool fixes three problems:
//!
//! 1. **Bounded concurrency** — at most N worker threads run simultaneously (2–6,
//!    based on available parallelism / 3).
//!
//! 2. **LIFO ordering** — jobs are popped from a stack, so the *newest* submitted
//!    request (the tile the user just scrolled to) is rendered first, not last.
//!
//! 3. **In-flight deduplication** — if the same `(photo_id, kind)` key is submitted
//!    while it is already queued or actively rendering, the new responder is attached
//!    to the existing job. The runner is called exactly once and all responders share
//!    the result.
//!
//! # Safety invariants
//!
//! * A job key lives in `jobs` from the moment it is first submitted until *after*
//!   the runner completes and every responder has been called. This window is wider
//!   than the time the key lives in `stack` (which ends when a worker pops it), which
//!   is what makes mid-render attach work.
//!
//! * Every responder is *always* called — success, error, or panic. A responder dropped
//!   without being called leaves its requester waiting forever.
//!
//! * A panicking runner maps to `Err("render panicked")` via `catch_unwind`; the
//!   worker thread itself is never killed.
//!
//! # What a job returns
//!
//! The pool is generic over its result `T`: the GPUI app's renders decoded pixels
//! (`media::render_image`, #101). The pool never looks at `T`; it only clones it for a
//! job's extra responders, so a cheap-to-clone `T` (an `Arc`) is what a multi-responder job
//! wants.
//!
//! # Priority batches and cancellation (the GPUI app, #101)
//!
//! [`ImagePool::submit_batch`] submits several keys under one lock, most urgent first, so no
//! worker can pop between them: the first key ends on top of the stack. A key that is still
//! queued moves to the top instead of staying where it was — the batch is the newest request.
//! A job that must wait for minutes (a first engine-3 develop) says so with [`while_waiting`]:
//! the pool then has one worker more until it goes on, so other pictures keep coming.
//!
//! [`ImagePool::cancel`] takes a queued (not yet started) job off the stack and answers every
//! responder with [`CANCELLED`]; a job already rendering runs to completion.

use std::collections::HashMap;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// Which cached tier of a photo a job renders. Lives here, beside the key that carries it,
/// so the pool needs nothing from a front end.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ImageKind {
    Thumb,
    Preview,
    Zoom,
}

/// Key identifying a unique image job. A photo tier is `(photo_id, kind)`; an edit render
/// (the `edit` feature) carries its whole request, so two identical requests coalesce into
/// one render and any difference is a different job. The pool never
/// inspects a key — it only hashes and compares it.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum JobKey {
    Photo { id: i64, kind: ImageKind },
    #[cfg(feature = "edit")]
    Edit(EditJob),
    #[cfg(feature = "faces")]
    Avatar(AvatarJob),
}

impl JobKey {
    pub fn photo(id: i64, kind: ImageKind) -> Self {
        JobKey::Photo { id, kind }
    }

    /// The photo a job renders, whichever kind it is.
    pub fn photo_id(&self) -> i64 {
        match self {
            JobKey::Photo { id, .. } => *id,
            #[cfg(feature = "edit")]
            JobKey::Edit(job) => job.photo_id,
            #[cfg(feature = "faces")]
            JobKey::Avatar(job) => job.photo_id,
        }
    }
}

/// One avatar-crop render request (the Faces module's People view, #223 F1): a small square
/// cut from a face in its photo's original frame (never a cover render — #152), rendered on
/// the pool like any tier. People-view avatars used to claim the whole `Preview` tier
/// (≤2048px, tens of MB) just to show a 72px circle; many covered avatars on screen could
/// exceed the image budget and never settle. This key renders only the avatar's own pixels,
/// so the budget holds hundreds of them.
#[cfg(feature = "faces")]
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct AvatarJob {
    pub photo_id: i64,
    /// For the key's identity only — the render itself only needs `bbox` and `size` (below).
    pub face_id: i64,
    /// The face's normalized box `(x, y, w, h)`, already turned by the photo's user rotation
    /// (`modules::faces::logic::rotate_box`, the app crate) — the frame `ImageKind::Preview`
    /// decodes into. Stored as the four `f32`s' bits so the key hashes and compares exactly
    /// (`f32` is not `Eq`); a rotation change turns the box, so it is naturally a different
    /// job, no separate version needed here.
    bbox_bits: [u32; 4],
    /// Output edge, pixels — the avatar's native size (e.g. 144 for a 72px avatar at 2x).
    pub size: u32,
}

#[cfg(feature = "faces")]
impl AvatarJob {
    pub fn new(photo_id: i64, face_id: i64, bbox: (f32, f32, f32, f32), size: u32) -> Self {
        Self { photo_id, face_id, bbox_bits: [bbox.0.to_bits(), bbox.1.to_bits(), bbox.2.to_bits(), bbox.3.to_bits()], size }
    }

    /// The box `new` was given, back as floats.
    pub fn bbox(&self) -> (f32, f32, f32, f32) {
        let [x, y, w, h] = self.bbox_bits;
        (f32::from_bits(x), f32::from_bits(y), f32::from_bits(w), f32::from_bits(h))
    }
}

/// One edit render request (the Darkroom's frame), rendered by `media::render_edit_image`.
#[cfg(feature = "edit")]
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct EditJob {
    pub photo_id: i64,
    /// The edit record, verbatim.
    pub edit_json: String,
    /// Longest output edge; 0 = full size.
    pub max_edge: u32,
    /// Render from the native-size zoom tier instead of the 2048 px proxy.
    pub hi_res: bool,
    /// Geometry only, no look.
    pub base_only: bool,
    /// Which pixels to render from: the camera preview, or a resident RAW working image by
    /// token.
    pub source: crate::plugins::edit::SourceToken,
    /// The sensor-clipping overlay instead of the render: a transparent image with the same
    /// geometry and size, marked where the RAW itself clipped. Engine 2 only.
    pub clip: bool,
    /// The catalog `photo_id` was read from (#251). Photo ids are per catalog, and a switch
    /// publishes the new catalog before `catalog:switched` reaches a front end, so a request
    /// made for one catalog can reach a worker while another is open. The renderer resolves
    /// the photo only while this catalog is still the open one, checked under the same
    /// catalog lock as the read (`app::with_catalog_as`); otherwise it renders nothing and
    /// answers [`CATALOG_CHANGED`](crate::app::CATALOG_CHANGED) — a stale request, never
    /// another photo's pixels. Part of the key, so two otherwise identical requests across a
    /// switch (or a re-root, which reopens under a new identity) are different jobs and never
    /// merge into one render. The pool itself never reads it.
    pub catalog: crate::app::CatalogIdentity,
}

/// A one-shot callback that receives the rendered result (or an error string).
pub type Respond<T> = Box<dyn FnOnce(Result<T, String>) + Send>;

/// The render function. Must be `Send + Sync` so it can be shared across workers.
pub type Runner<T> = Arc<dyn Fn(JobKey) -> Result<T, String> + Send + Sync>;

thread_local! {
    /// On a pool's worker: starts another worker of that pool, which ends when told.
    static ANOTHER: std::cell::RefCell<Option<Another>> = const { std::cell::RefCell::new(None) };
}

type Another = std::rc::Rc<dyn Fn() -> Box<dyn FnOnce()>>;

/// Run `f`, which can take minutes; on a pool's worker another one takes its place meanwhile.
pub fn while_waiting<T>(f: impl FnOnce() -> T) -> T {
    struct End(Option<Box<dyn FnOnce()>>);
    impl Drop for End {
        fn drop(&mut self) {
            if let Some(end) = self.0.take() {
                end();
            }
        }
    }
    let another = ANOTHER.with(|a| a.borrow().clone());
    let _end = End(another.map(|start| start()));
    f()
}

/// The error every responder of a [cancelled](ImagePool::cancel) job receives.
pub const CANCELLED: &str = "cancelled";

struct PoolInner<T> {
    /// LIFO stack of keys waiting to be picked up by a worker.
    stack: Vec<JobKey>,
    /// All pending or in-flight jobs, keyed by `JobKey`.
    /// A key is present here from first submit until *after* the runner finishes.
    jobs: HashMap<JobKey, Vec<Respond<T>>>,
    /// Workers waiting for a job.
    idle: usize,
    /// Workers started by [`ImagePool::submit_ahead`] that have not ended yet.
    ahead: usize,
}

/// The most workers [`ImagePool::submit_ahead`] has running beside the pool's own.
const AHEAD_MOST: usize = 2;

/// Bounded image-render pool. Create with [`ImagePool::start_with_runner`] and
/// submit work with [`ImagePool::submit`].
pub struct ImagePool<T> {
    inner: Mutex<PoolInner<T>>,
    cond: Condvar,
    runner: Runner<T>,
    /// The pool itself, for the workers [`submit_ahead`](Self::submit_ahead) starts.
    me: std::sync::Weak<ImagePool<T>>,
}

impl<T: Clone + Send + 'static> ImagePool<T> {
    /// Spawn `n_threads` worker threads backed by `runner` and return the pool.
    pub fn start_with_runner(n_threads: usize, runner: Runner<T>) -> Arc<Self> {
        let pool = Arc::new_cyclic(|me| ImagePool {
            inner: Mutex::new(PoolInner { stack: Vec::new(), jobs: HashMap::new(), idle: 0, ahead: 0 }),
            cond: Condvar::new(),
            runner: Arc::clone(&runner),
            me: me.clone(),
        });

        for _ in 0..n_threads {
            let pool_ref = Arc::clone(&pool);
            let runner_ref = Arc::clone(&runner);
            std::thread::Builder::new()
                .name("image-pool-worker".into())
                .spawn(move || pool_ref.worker_loop(runner_ref, None))
                .expect("failed to spawn image pool worker");
        }

        pool
    }

    /// Submit a render request for `key`.
    ///
    /// * If a job for `key` is already queued or rendering, `respond` is attached to
    ///   it and will be called when the ongoing render completes (dedup).
    /// * Otherwise a new job is created, pushed to the top of the LIFO stack, and a
    ///   worker is woken.
    pub fn submit(&self, key: JobKey, respond: Respond<T>) {
        let mut guard = self.inner.lock().expect("image pool lock poisoned");
        if let Some(responders) = guard.jobs.get_mut(&key) {
            // Job already exists (queued or mid-render) — attach and return.
            responders.push(respond);
        } else {
            guard.stack.push(key.clone()); // LIFO: newest at top
            guard.jobs.insert(key, vec![respond]);
            self.cond.notify_one();
        }
    }

    /// Submit several requests at once, **most urgent first**, under one lock: when the call
    /// returns, `batch[0]` is on top of the stack, then `batch[1]`, and so on — no worker can
    /// pop one before the rest are in place. What the loupe needs: the current photo, then
    /// N+1, then N−1.
    ///
    /// Per key, as [`submit`](Self::submit) — an in-flight or queued job gets the responder
    /// attached — except that a key still **queued** moves to the top in batch order rather
    /// than keeping its old, lower place: a preload queued earlier becomes the current photo.
    pub fn submit_batch(&self, batch: Vec<(JobKey, Respond<T>)>) {
        self.submit_batch_ahead(batch, false);
    }

    /// [`submit_batch`](Self::submit_batch) for what the person is looking at and cannot wait
    /// behind a render already running, which no one can interrupt and which may take seconds
    /// (a tier made from a file for the first time): when no worker is free, one more is
    /// started for it, and ends when nothing is left waiting. At most [`AHEAD_MOST`] of those
    /// run at a time; beyond that the batch waits on top of the stack like any other.
    pub fn submit_ahead(&self, batch: Vec<(JobKey, Respond<T>)>) {
        self.submit_batch_ahead(batch, true);
    }

    fn submit_batch_ahead(&self, batch: Vec<(JobKey, Respond<T>)>, ahead: bool) {
        let mut guard = self.inner.lock().expect("image pool lock poisoned");
        let mut new_jobs = 0usize;
        // Least urgent first, so the most urgent ends on top.
        for (key, respond) in batch.into_iter().rev() {
            if let Some(responders) = guard.jobs.get_mut(&key) {
                responders.push(respond);
                if let Some(at) = guard.stack.iter().position(|k| *k == key) {
                    let k = guard.stack.remove(at);
                    guard.stack.push(k);
                }
            } else {
                guard.stack.push(key.clone());
                guard.jobs.insert(key, vec![respond]);
                new_jobs += 1;
            }
        }
        // Counted under the lock, like the stack: a worker that is not waiting is rendering.
        let more = if ahead { new_jobs.saturating_sub(guard.idle).min(AHEAD_MOST.saturating_sub(guard.ahead)) } else { 0 };
        guard.ahead += more;
        drop(guard);
        for _ in 0..new_jobs {
            self.cond.notify_one();
        }
        for _ in 0..more {
            let started = self.me.upgrade().and_then(|pool| std::thread::Builder::new().name("image-pool-ahead".into()).spawn(move || pool.ahead_loop()).ok());
            if started.is_none() {
                // Without the thread the batch waits its turn, as it would have.
                self.inner.lock().expect("image pool lock poisoned").ahead -= 1;
            }
        }
    }

    /// A worker started for an urgent batch: renders what is waiting, newest first, and ends
    /// when nothing is.
    fn ahead_loop(self: Arc<Self>) {
        loop {
            let key = {
                let mut guard = self.inner.lock().expect("image pool lock poisoned");
                match guard.stack.pop() {
                    Some(key) => key,
                    None => {
                        guard.ahead -= 1;
                        return;
                    }
                }
            };
            self.serve(&self.runner, key);
        }
    }

    /// Render `key` and answer everyone who asked for it.
    fn serve(&self, runner: &Runner<T>, key: JobKey) {
        // Run the renderer outside the lock.  Catch panics so the thread lives.
        let result: Result<T, String> = panic::catch_unwind(AssertUnwindSafe(|| runner(key.clone()))).unwrap_or_else(|_| Err("render panicked".into()));

        // Collect all responders for this key, removing the job entry *after*
        // render so that any attach arriving mid-render still sees the key.
        let responders: Vec<Respond<T>> = {
            let mut guard = self.inner.lock().expect("image pool lock poisoned");
            guard.jobs.remove(&key).unwrap_or_default()
        };

        // Call every responder with its own clone (or move for the last one).
        let n = responders.len();
        for (i, respond) in responders.into_iter().enumerate() {
            if i + 1 < n {
                // Clone the result for every responder except the last.
                respond(result.clone());
            } else {
                respond(result);
                break;
            }
        }
    }

    /// Take `key` off the stack if no worker has started it, and answer every responder
    /// attached to it with `Err(CANCELLED)`. Returns whether it did. A job already rendering
    /// is left alone (it cannot be interrupted); its result reaches its responders as usual,
    /// and a caller that no longer wants it drops it.
    pub fn cancel(&self, key: &JobKey) -> bool {
        let responders = {
            let mut guard = self.inner.lock().expect("image pool lock poisoned");
            let Some(at) = guard.stack.iter().position(|k| k == key) else {
                return false;
            };
            guard.stack.remove(at);
            guard.jobs.remove(key).unwrap_or_default()
        };
        // Outside the lock, like the worker's answers: a responder may submit again.
        for respond in responders {
            respond(Err(CANCELLED.into()));
        }
        true
    }

    /// How many jobs are waiting for a worker (not counting those rendering).
    pub fn queued(&self) -> usize {
        self.inner.lock().expect("image pool lock poisoned").stack.len()
    }

    // --- internals -----------------------------------------------------------

    /// What [`while_waiting`] calls on this pool's workers.
    fn another(self: &Arc<Self>, runner: &Runner<T>) -> Another {
        let (pool, runner) = (Arc::clone(self), Arc::clone(runner));
        std::rc::Rc::new(move || {
            let end = Arc::new(AtomicBool::new(false));
            let (p, r, e) = (Arc::clone(&pool), Arc::clone(&runner), Arc::clone(&end));
            // Without the thread the pool is one worker short, as it would have been.
            let _ = std::thread::Builder::new().name("image-pool-extra".into()).spawn(move || p.worker_loop(r, Some(e)));
            let pool = Arc::clone(&pool);
            Box::new(move || {
                let guard = pool.inner.lock().expect("image pool lock poisoned");
                end.store(true, Ordering::Relaxed);
                drop(guard);
                pool.cond.notify_all();
            })
        })
    }

    /// Render jobs, for ever or until `end` is set.
    fn worker_loop(self: Arc<Self>, runner: Runner<T>, end: Option<Arc<AtomicBool>>) {
        ANOTHER.with(|a| *a.borrow_mut() = Some(self.another(&runner)));
        loop {
            // Acquire a key from the top of the stack.
            let key = {
                let mut guard = self.inner.lock().expect("image pool lock poisoned");
                loop {
                    if end.as_ref().is_some_and(|e| e.load(Ordering::Relaxed)) {
                        drop(guard);
                        // A submit may have woken this one alone.
                        self.cond.notify_one();
                        return;
                    }
                    if let Some(k) = guard.stack.pop() {
                        break k;
                    }
                    guard.idle += 1;
                    guard = self.cond.wait(guard).expect("image pool condvar poisoned");
                    guard.idle -= 1;
                }
            }; // lock released here

            self.serve(&runner, key);
        }
    }
}

/// Compute the number of worker threads: `available_parallelism / 3`, clamped to 2..=6.
pub fn default_thread_count() -> usize {
    let par = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    ((par / 3) as usize).clamp(2, 6)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Barrier};

    /// A pool of one worker, whose job waits: the next job is rendered meanwhile, and once the
    /// wait is over the pool has one worker again.
    #[test]
    fn a_waiting_job_does_not_hold_up_the_others() {
        let (go, gone) = std::sync::mpsc::channel::<()>();
        let gone = Mutex::new(gone);
        let running = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let (r, m) = (running.clone(), most.clone());
        let pool = ImagePool::start_with_runner(
            1,
            Arc::new(move |key: JobKey| {
                if key.photo_id() == 1 {
                    while_waiting(|| gone.lock().unwrap().recv().unwrap());
                } else {
                    m.fetch_max(r.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    r.fetch_sub(1, Ordering::SeqCst);
                }
                Ok(vec![key.photo_id() as u8])
            }),
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let ask = |id: i64| {
            let tx = tx.clone();
            pool.submit(JobKey::photo(id, ImageKind::Thumb), Box::new(move |res| tx.send(res.unwrap()[0]).unwrap()));
        };
        let next = || rx.recv_timeout(std::time::Duration::from_secs(20)).expect("held up");
        ask(1);
        ask(2);
        assert_eq!(next(), 2, "while the first waits");
        go.send(()).unwrap();
        assert_eq!(next(), 1);
        // The extra worker leaves: no two jobs at once any more.
        std::thread::sleep(std::time::Duration::from_millis(50));
        most.store(0, Ordering::SeqCst);
        (10..20).for_each(&ask);
        let mut got: Vec<u8> = (10..20).map(|_| next()).collect();
        got.sort();
        assert_eq!(got, (10..20).collect::<Vec<u8>>());
        assert_eq!(most.load(Ordering::SeqCst), 1);
    }

    // -----------------------------------------------------------------------
    // 1. Dedup: runner blocks; submit same key 5×; runner called exactly once.
    // -----------------------------------------------------------------------
    #[test]
    fn test_dedup() {
        let gate_wait3 = Arc::new(Barrier::new(2));
        let gate_wait4 = Arc::clone(&gate_wait3);

        let run_count3 = Arc::new(AtomicUsize::new(0));
        let run_count4 = Arc::clone(&run_count3);

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();

        let runner2: Runner<Vec<u8>> = Arc::new(move |_key| {
            run_count4.fetch_add(1, Ordering::SeqCst);
            let _ = entered_tx.send(());
            gate_wait4.wait(); // block
            Ok(b"dedup-result".to_vec())
        });

        let pool2 = ImagePool::start_with_runner(1, runner2);

        let (result_tx, result_rx) = std::sync::mpsc::channel::<Result<Vec<u8>, String>>();

        let key: JobKey = JobKey::photo(42, ImageKind::Thumb);
        // First submit — enters the runner (which then blocks).
        {
            let tx = result_tx.clone();
            pool2.submit(key.clone(), Box::new(move |r| { let _ = tx.send(r); }));
        }

        // Wait until the runner is actually executing (entered the barrier wait).
        entered_rx.recv().unwrap();

        // Now submit 4 more identical keys — these should attach to the in-flight job.
        for _ in 0..4 {
            let tx = result_tx.clone();
            pool2.submit(key.clone(), Box::new(move |r| { let _ = tx.send(r); }));
        }

        // Release the runner.
        gate_wait3.wait();

        // Collect all 5 results.
        let mut results = Vec::new();
        for _ in 0..5 {
            results.push(result_rx.recv().expect("no result"));
        }

        assert_eq!(run_count3.load(Ordering::SeqCst), 1, "runner should be called exactly once");
        for r in &results {
            assert!(r.is_ok(), "expected Ok result");
            assert_eq!(r.as_deref().unwrap(), b"dedup-result");
        }
    }

    // -----------------------------------------------------------------------
    // 2. LIFO: pool with 1 thread; block on job A; submit B then C; order = A, C, B.
    // -----------------------------------------------------------------------
    #[test]
    fn test_lifo_ordering() {
        let (a_entered_tx, a_entered_rx) = std::sync::mpsc::channel::<()>();
        let gate = Arc::new(Barrier::new(2));
        let gate2 = Arc::clone(&gate);

        let key_a: JobKey = JobKey::photo(1, ImageKind::Thumb);
        let key_b: JobKey = JobKey::photo(2, ImageKind::Thumb);
        let key_c: JobKey = JobKey::photo(3, ImageKind::Thumb);

        let key_a_in = key_a.clone();
        let runner: Runner<Vec<u8>> = Arc::new(move |key| {
            if key == key_a_in {
                let _ = a_entered_tx.send(());
                gate2.wait(); // block until released
            }
            Ok(vec![key.photo_id() as u8])
        });

        let pool = ImagePool::start_with_runner(1, runner);
        let (tx, rx) = std::sync::mpsc::channel::<i64>();

        // Submit A first; worker picks it up immediately.
        let tx1 = tx.clone();
        pool.submit(key_a, Box::new(move |r| {
            if let Ok(b) = r { let _ = tx1.send(b[0] as i64); }
        }));

        // Wait until A is inside the runner (blocking at the gate).
        a_entered_rx.recv().unwrap();

        // Now submit B then C — both land in the stack. LIFO means C is on top.
        let tx2 = tx.clone();
        pool.submit(key_b, Box::new(move |r| {
            if let Ok(b) = r { let _ = tx2.send(b[0] as i64); }
        }));
        let tx3 = tx.clone();
        pool.submit(key_c, Box::new(move |r| {
            if let Ok(b) = r { let _ = tx3.send(b[0] as i64); }
        }));

        // Release A.
        gate.wait();

        let first  = rx.recv().unwrap(); // A completes
        let second = rx.recv().unwrap(); // LIFO: C next
        let third  = rx.recv().unwrap(); // then B

        assert_eq!(first,  1, "A should complete first");
        assert_eq!(second, 3, "C should be second (LIFO)");
        assert_eq!(third,  2, "B should be last");
    }

    // -----------------------------------------------------------------------
    // 2b. An urgent batch does not wait for a render that is running: with the one worker
    //     held in job A, B submitted plainly waits, C submitted ahead is rendered at once —
    //     and B with it, since the extra worker serves what is waiting until nothing is.
    // -----------------------------------------------------------------------
    #[test]
    fn an_urgent_batch_is_rendered_beside_a_running_job() {
        let (a_entered_tx, a_entered_rx) = std::sync::mpsc::channel::<()>();
        let gate = Arc::new(Barrier::new(2));
        let gate2 = Arc::clone(&gate);
        let key = |id| JobKey::photo(id, ImageKind::Thumb);
        let runner: Runner<Vec<u8>> = Arc::new(move |k| {
            if k.photo_id() == 1 {
                let _ = a_entered_tx.send(());
                gate2.wait();
            }
            Ok(vec![k.photo_id() as u8])
        });
        let pool = ImagePool::start_with_runner(1, runner);
        let (tx, rx) = std::sync::mpsc::channel::<i64>();
        let answer = |tx: &std::sync::mpsc::Sender<i64>| -> Respond<Vec<u8>> {
            let tx = tx.clone();
            Box::new(move |r| {
                let _ = tx.send(r.map_or(-1, |b| b[0] as i64));
            })
        };
        pool.submit(key(1), answer(&tx));
        a_entered_rx.recv().unwrap();
        pool.submit(key(2), answer(&tx));
        assert!(rx.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "B ran with the only worker busy");
        pool.submit_ahead(vec![(key(3), answer(&tx))]);
        let wait = std::time::Duration::from_secs(20);
        assert_eq!(rx.recv_timeout(wait), Ok(3), "the urgent job waited for A");
        assert_eq!(rx.recv_timeout(wait), Ok(2));
        // The extra worker has ended; with a worker free, none is started.
        gate.wait();
        assert_eq!(rx.recv_timeout(wait), Ok(1));
        for _ in 0..200 {
            if pool.inner.lock().unwrap().ahead == 0 && pool.inner.lock().unwrap().idle == 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        pool.submit_ahead(vec![(key(4), answer(&tx))]);
        assert_eq!(rx.recv_timeout(wait), Ok(4));
        assert_eq!(pool.inner.lock().unwrap().ahead, 0);
    }

    // -----------------------------------------------------------------------
    // 3. Panic safety: runner panics for one key; responders get Err;
    //    subsequent submit on the same pool completes normally.
    // -----------------------------------------------------------------------
    #[test]
    fn test_panic_safety() {
        let panic_key: JobKey = JobKey::photo(999, ImageKind::Thumb);
        let ok_key:    JobKey = JobKey::photo(1, ImageKind::Thumb);

        let panic_key_in = panic_key.clone();
        let runner: Runner<Vec<u8>> = Arc::new(move |key| {
            if key == panic_key_in {
                panic!("deliberate test panic");
            }
            Ok(b"ok".to_vec())
        });

        let pool = ImagePool::start_with_runner(2, runner);
        let (tx, rx) = std::sync::mpsc::channel::<Result<Vec<u8>, String>>();

        let tx1 = tx.clone();
        pool.submit(panic_key, Box::new(move |r| { let _ = tx1.send(r); }));

        let panic_result = rx.recv().unwrap();
        assert!(panic_result.is_err(), "panic should produce Err");

        // Worker must have survived — submit a normal key.
        let tx2 = tx.clone();
        pool.submit(ok_key, Box::new(move |r| { let _ = tx2.send(r); }));

        let ok_result = rx.recv().unwrap();
        assert!(ok_result.is_ok(), "subsequent job should succeed");
    }

    // -----------------------------------------------------------------------
    // 4. Concurrent attach: submit while mid-render; late responder gets result.
    // -----------------------------------------------------------------------
    #[test]
    fn test_concurrent_attach() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let gate = Arc::new(Barrier::new(2));
        let gate2 = Arc::clone(&gate);

        let key: JobKey = JobKey::photo(77, ImageKind::Thumb);

        let runner: Runner<Vec<u8>> = Arc::new(move |_key| {
            let _ = entered_tx.send(());
            gate2.wait();
            Ok(b"shared-bytes".to_vec())
        });

        let pool = ImagePool::start_with_runner(1, runner);
        let (tx, rx) = std::sync::mpsc::channel::<Result<Vec<u8>, String>>();

        // First submit.
        let tx1 = tx.clone();
        pool.submit(key.clone(), Box::new(move |r| { let _ = tx1.send(r); }));

        // Wait until runner has started (is inside the gate).
        entered_rx.recv().unwrap();

        // Late attach while runner is blocked.
        let tx2 = tx.clone();
        pool.submit(key.clone(), Box::new(move |r| { let _ = tx2.send(r); }));

        // Release the runner.
        gate.wait();

        // Both responders should receive the bytes.
        let r1 = rx.recv().unwrap();
        let r2 = rx.recv().unwrap();
        assert!(r1.is_ok());
        assert!(r2.is_ok());
        assert_eq!(r1.unwrap(), b"shared-bytes");
        assert_eq!(r2.unwrap(), b"shared-bytes");
    }

    /// A 1-thread pool whose runner blocks on `gate` for photo 0 and records every photo it
    /// renders, in order.
    fn gated_pool() -> (Arc<ImagePool<Vec<u8>>>, Arc<Barrier>, std::sync::mpsc::Receiver<i64>, std::sync::mpsc::Receiver<()>) {
        let gate = Arc::new(Barrier::new(2));
        let (ran_tx, ran_rx) = std::sync::mpsc::channel::<i64>();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let g = Arc::clone(&gate);
        let ran_tx = std::sync::Mutex::new(ran_tx);
        let entered_tx = std::sync::Mutex::new(entered_tx);
        let runner: Runner<Vec<u8>> = Arc::new(move |key| {
            if key.photo_id() == 0 {
                let _ = entered_tx.lock().unwrap().send(());
                g.wait();
            }
            let _ = ran_tx.lock().unwrap().send(key.photo_id());
            Ok(vec![key.photo_id() as u8])
        });
        (ImagePool::start_with_runner(1, runner), gate, ran_rx, entered_rx)
    }

    fn noop() -> Respond<Vec<u8>> {
        Box::new(|_| {})
    }

    // -----------------------------------------------------------------------
    // 5. Batch order: the first key of a batch renders first, then the rest in order —
    //    even with older jobs queued underneath.
    // -----------------------------------------------------------------------
    #[test]
    fn a_batch_renders_most_urgent_first_above_older_queued_jobs() {
        let (pool, gate, ran, entered) = gated_pool();
        pool.submit(JobKey::photo(0, ImageKind::Thumb), noop());
        entered.recv().unwrap(); // the only worker is now busy with photo 0
        pool.submit(JobKey::photo(9, ImageKind::Thumb), noop()); // an older grid request
        pool.submit_batch(vec![
            (JobKey::photo(5, ImageKind::Preview), noop()), // current
            (JobKey::photo(6, ImageKind::Preview), noop()), // N+1
            (JobKey::photo(4, ImageKind::Preview), noop()), // N-1
        ]);
        assert_eq!(pool.queued(), 4);
        gate.wait();
        let order: Vec<i64> = (0..5).map(|_| ran.recv().unwrap()).collect();
        assert_eq!(order, vec![0, 5, 6, 4, 9]);
    }

    // -----------------------------------------------------------------------
    // 6. A key a batch names that is already queued moves to the top and keeps one job:
    //    both responders get the one render.
    // -----------------------------------------------------------------------
    #[test]
    fn a_batch_promotes_a_queued_key_and_merges_its_responders() {
        let (pool, gate, ran, entered) = gated_pool();
        pool.submit(JobKey::photo(0, ImageKind::Thumb), noop());
        entered.recv().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<Result<Vec<u8>, String>>();
        let tx1 = tx.clone();
        pool.submit(JobKey::photo(6, ImageKind::Preview), Box::new(move |r| { let _ = tx1.send(r); }));
        pool.submit(JobKey::photo(7, ImageKind::Preview), noop());
        pool.submit(JobKey::photo(8, ImageKind::Preview), noop());
        // 6 was queued at the bottom; the batch makes it the most urgent.
        pool.submit_batch(vec![(JobKey::photo(6, ImageKind::Preview), Box::new(move |r| { let _ = tx.send(r); }))]);
        assert_eq!(pool.queued(), 3, "a merged key is still one job");
        gate.wait();
        let order: Vec<i64> = (0..4).map(|_| ran.recv().unwrap()).collect();
        assert_eq!(order, vec![0, 6, 8, 7]);
        assert_eq!(rx.recv().unwrap().unwrap(), vec![6]);
        assert_eq!(rx.recv().unwrap().unwrap(), vec![6]);
    }

    // -----------------------------------------------------------------------
    // 7. Cancel: a queued job never renders and every responder hears CANCELLED; a job
    //    already rendering cannot be cancelled and still answers.
    // -----------------------------------------------------------------------
    #[test]
    fn cancel_answers_a_queued_job_and_leaves_a_rendering_one() {
        let (pool, gate, ran, entered) = gated_pool();
        let (tx, rx) = std::sync::mpsc::channel::<(i64, Result<Vec<u8>, String>)>();
        let respond = |id: i64| -> Respond<Vec<u8>> {
            let tx = tx.clone();
            Box::new(move |r| { let _ = tx.send((id, r)); })
        };
        pool.submit(JobKey::photo(0, ImageKind::Thumb), respond(0));
        entered.recv().unwrap();
        pool.submit(JobKey::photo(3, ImageKind::Thumb), respond(3));
        pool.submit(JobKey::photo(3, ImageKind::Thumb), respond(3));
        pool.submit(JobKey::photo(4, ImageKind::Thumb), respond(4));

        assert!(!pool.cancel(&JobKey::photo(0, ImageKind::Thumb)), "photo 0 is rendering");
        assert!(pool.cancel(&JobKey::photo(3, ImageKind::Thumb)));
        assert!(!pool.cancel(&JobKey::photo(3, ImageKind::Thumb)), "already gone");
        for _ in 0..2 {
            assert_eq!(rx.recv().unwrap(), (3, Err(CANCELLED.to_string())));
        }
        gate.wait();
        let order: Vec<i64> = (0..2).map(|_| ran.recv().unwrap()).collect();
        assert_eq!(order, vec![0, 4], "the cancelled job never reached the runner");
        let mut answered: Vec<i64> = (0..2).map(|_| rx.recv().unwrap().0).collect();
        answered.sort();
        assert_eq!(answered, vec![0, 4]);
    }

    // -----------------------------------------------------------------------
    // 8. Generic result: a pool of `Arc`s hands every merged responder the same `Arc`.
    // -----------------------------------------------------------------------
    #[test]
    fn a_pool_of_arcs_shares_one_result_between_merged_responders() {
        let gate = Arc::new(Barrier::new(2));
        let g = Arc::clone(&gate);
        let runner: Runner<Arc<String>> = Arc::new(move |_| {
            g.wait();
            Ok(Arc::new("pixels".to_string()))
        });
        let pool = ImagePool::start_with_runner(1, runner);
        let (tx, rx) = std::sync::mpsc::channel::<Arc<String>>();
        for _ in 0..2 {
            let tx = tx.clone();
            pool.submit(JobKey::photo(1, ImageKind::Zoom), Box::new(move |r| { let _ = tx.send(r.unwrap()); }));
        }
        gate.wait();
        let (a, b) = (rx.recv().unwrap(), rx.recv().unwrap());
        assert!(Arc::ptr_eq(&a, &b));
    }
}

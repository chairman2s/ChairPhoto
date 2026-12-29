//! The listener of one review: the phone page, the TV page, their state, the copies, and
//! what guests send. It exists from [`open`] until it is closed, and binds one address: the
//! computer's own on the home network ([`super::net`]).
//!
//! # What it can reach
//!
//! The review's state, the copies in memory, the two pages compiled into the binary, and a
//! [`Recorder`] it hands each accepted change to. It has no file-system code and never sees
//! the catalog: no request can name a file, a photo id or a table.
//!
//! # Addresses
//!
//! `/r/<token>/…` for guests, with a token of 122 random bits (the QR code), and
//! `/tv/<code>…` for the TV, with a code short enough to type on a remote (40 bits). Every
//! other address is answered `404` with no body. A wrong token or code is a wrong try, and
//! so is a request that is not one, or a connection that says nothing: a device with
//! [`rules::WRONG_TRIES`] of them is not answered at all for a minute, so neither address
//! can be found by trying. What cannot be a guess does not count — an address under
//! neither `/r/` nor `/tv/`, or another name for this computer — because any page can make
//! a browser ask for those, and that must not lock the TV or a phone out. Joining answers a
//! key that names the guest from then on; a guest's requests, and each device's requests
//! to the TV's address, are counted by the minute.
//!
//! # Many connections
//!
//! [`MAX_CONNECTIONS`] are served at once and [`PER_DEVICE`] of them for one address, so
//! one device cannot keep the others out. (Someone with many addresses on the home network
//! still can: the review answers the home network, and that is who is on it.)
//!
//! # Closing
//!
//! [`Room::close`] — by the owner, the time limit (on the clock that keeps running while
//! the computer sleeps, too), the computer leaving the network, the job's abort flag (a
//! catalog switch or a newer review; looked at every 100 ms and before every answer), a
//! failed record, or the [`Room`] being dropped — drops the copies and the keys, wakes every
//! waiting request (each is told `410` once, so a phone can say the review has ended), stops
//! every answer that is still being sent, and ends the listener: after that the address
//! refuses connections.
//!
//! # Locks
//!
//! Each mutex here is a leaf: held for a few statements, never across an `await`, a write to
//! a socket, or the recorder. Changes reach the recorder through a queue, on a blocking
//! thread; each is put on the queue while the review's mutex is still held, so the queue has
//! them in the order they were made.

use super::http::{self, Method, Request, Response};
use super::net::Lan;
use super::qr::{self, Qr};
use super::rules;
use super::state::{Action, Change, Refusal, Remote, Review};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{mpsc, watch, Notify, Semaphore};

const PHONE_PAGE: &str = include_str!("pages/phone.html");
const TV_PAGE: &str = include_str!("pages/tv.html");

/// How long a request may take to arrive, and an answer to be taken.
const READ_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a phone or the TV waits for news before it is told "nothing new".
const POLL: Duration = Duration::from_secs(25);
/// How long wrong tries count against a device.
const STRIKES_LAST: Duration = Duration::from_secs(if cfg!(test) { 6 } else { 60 });
/// Connections served at once: every guest waiting for news, the TV, and pictures loading.
const MAX_CONNECTIONS: usize = 128;
/// Connections served at once for one address: a browser opens six to one place.
const PER_DEVICE: u32 = 8;
/// Screens that can show the TV's page at once.
pub const TV_SCREENS: usize = 4;
/// How long after its last request a screen still counts as showing the page.
const SCREEN_SEEN: Duration = Duration::from_secs(40);
/// How often the listener looks whether the computer still has its address.
const LOOK_AT_NETWORK: Duration = Duration::from_secs(3);

/// Why a review ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    Owner,
    Time,
    /// Its catalog was closed or switched, or a newer review was started.
    Catalog,
    /// What guests entered could no longer be recorded.
    Record(String),
    /// The computer no longer has the address the review was open on.
    Network,
}

impl Ended {
    pub fn words(&self) -> String {
        match self {
            Ended::Owner => "You ended it.".into(),
            Ended::Time => "Its time was up.".into(),
            Ended::Catalog => "The catalog was closed, or another review was started.".into(),
            Ended::Record(why) => format!("It could not be recorded: {why}"),
            Ended::Network => "The computer left the network it was open on.".into(),
        }
    }
}

/// Where accepted changes go: the review's record in its catalog. Called on a blocking
/// thread, one call at a time, in the order the changes were accepted.
pub trait Recorder: Send + Sync + 'static {
    /// `Err` ends the review: a guest is never told "saved" for what is not.
    fn record(&self, change: &Change) -> Result<(), String>;
    /// The review ended. Called once, after every change before it.
    fn ended(&self, why: &Ended);
}

/// What a review is opened with.
pub struct Setup {
    pub lan: Lan,
    pub review: Review,
    /// How long it stays open at most.
    pub open_for: Duration,
    pub recorder: Arc<dyn Recorder>,
    /// The job's abort flag: once it is set the review closes and nothing more is answered.
    pub stop: Arc<AtomicBool>,
}

enum Entry {
    Change(Change),
    Ended(Ended),
}

struct Shared {
    lan: Lan,
    port: u16,
    token: String,
    /// The TV's code, and how often the owner has replaced it.
    tv_code: Mutex<(String, u64)>,
    qr_png: Arc<Vec<u8>>,
    review: Mutex<Review>,
    /// Key → guest.
    keys: Mutex<HashMap<String, u32>>,
    /// Guest → the device they joined from.
    homes: Mutex<HashMap<u32, IpAddr>>,
    /// The devices of removed guests: they do not join again.
    barred: Mutex<std::collections::HashSet<IpAddr>>,
    /// Guest → the minute and what they sent in it.
    rates: Mutex<HashMap<u32, (u64, u32)>>,
    devices: Mutex<HashMap<IpAddr, Device>>,
    copies: RwLock<Vec<Arc<Vec<u8>>>>,
    /// Counts every change and the close: what waiting requests wake on.
    news: watch::Sender<u64>,
    ended: Mutex<Option<Ended>>,
    closed: AtomicBool,
    /// The listener is dropped: the address refuses connections.
    gone: AtomicBool,
    /// The record is complete: every change and the end have been handed to the recorder.
    recorded: AtomicBool,
    wake: Notify,
    stop: Arc<AtomicBool>,
    record: mpsc::UnboundedSender<Entry>,
    opened: Instant,
    deadline: Instant,
    /// The same moment on the clock that keeps running while the computer sleeps.
    deadline_wall: Mutex<SystemTime>,
    sent: AtomicU64,
}

/// What is counted for one address of the home network.
#[derive(Default)]
struct Device {
    /// Wrong tries, and when the first of them was.
    strikes: u32,
    struck_since: Option<Instant>,
    joins: u32,
    /// Connections being served now.
    open: u32,
    /// The minute, and its requests to the TV's address.
    tv: (u64, u32),
    /// When it last asked for the TV's state: it is a screen showing the page.
    screen: Option<Instant>,
}

/// One connection being served; dropping it gives the device its place back.
struct Visit<'a> {
    shared: &'a Shared,
    device: IpAddr,
}

impl Drop for Visit<'_> {
    fn drop(&mut self) {
        if let Some(device) = lock(&self.shared.devices).get_mut(&self.device) {
            device.open = device.open.saturating_sub(1);
        }
    }
}

/// Whether a review's time is up: on either clock. `Instant` stands still while the computer
/// sleeps, the wall clock can be set back; whichever passes first closes it.
fn time_is_up(deadline: Instant, deadline_wall: SystemTime, now: Instant, now_wall: SystemTime) -> bool {
    now >= deadline || now_wall >= deadline_wall
}

/// A leaf lock: nothing panics while holding one, and if something did, the data is still
/// a review's.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// 32 hexadecimal characters: a version 4 UUID's 122 random bits, from the system's source.
fn random_hex() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Eight characters of an alphabet without 0, 1, I and O: 40 random bits to type on a TV.
fn random_code() -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    uuid::Uuid::new_v4().as_bytes().iter().rev().take(8).map(|b| ALPHABET[usize::from(b & 31)] as char).collect()
}

/// Equal, in time that depends on the lengths only.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Shared {
    fn host(&self) -> String {
        format!("{}:{}", self.lan.address, self.port)
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.stop.load(Ordering::SeqCst)
    }

    /// Change the review, then wake who waits for news if it moved.
    fn change<T>(&self, f: impl FnOnce(&mut Review) -> T) -> T {
        self.change_recorded(|r| (f(r), None))
    }

    /// Change the review and put what changed on the record's queue **before the review's
    /// mutex is let go**: two changes are then on the queue in the order they were made,
    /// whichever request finishes first. (The queue never blocks: it has no bound.)
    fn change_recorded<T>(&self, f: impl FnOnce(&mut Review) -> (T, Option<Change>)) -> T {
        let (out, moved) = {
            let mut review = lock(&self.review);
            let before = review.version();
            let (out, change) = f(&mut review);
            if let Some(change) = change {
                let _ = self.record.send(Entry::Change(change));
            }
            (out, review.version() != before)
        };
        if moved {
            self.news.send_modify(|n| *n += 1);
        }
        out
    }

    /// What a guest does, and what their phone is told after it.
    fn act(&self, guest: u32, action: Action, have: usize) -> Result<super::state::PhoneView, Refusal> {
        self.change_recorded(|r| match r.act(guest, action, now()) {
            Err(refusal) => (Err(refusal), None),
            Ok(change) => (r.phone(guest, have), change),
        })
    }

    fn close(&self, why: Ended) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        *lock(&self.ended) = Some(why.clone());
        self.copies.write().unwrap_or_else(|e| e.into_inner()).clear();
        lock(&self.keys).clear();
        let _ = self.record.send(Entry::Ended(why));
        self.news.send_modify(|n| *n += 1);
        self.wake.notify_one();
    }

    /// A wrong try. They count for [`STRIKES_LAST`] from the first one.
    fn strike(&self, device: IpAddr) {
        let mut devices = lock(&self.devices);
        let device = devices.entry(device).or_default();
        if device.struck_since.is_none_or(|since| since.elapsed() >= STRIKES_LAST) {
            device.struck_since = Some(Instant::now());
            device.strikes = 0;
        }
        device.strikes += 1;
    }

    fn struck_out(&self, device: IpAddr) -> bool {
        lock(&self.devices).get(&device).is_some_and(|d| d.strikes >= rules::WRONG_TRIES && d.struck_since.is_some_and(|since| since.elapsed() < STRIKES_LAST))
    }

    /// A place for one more connection from `device`, while it has fewer than [`PER_DEVICE`].
    fn visit(&self, device: IpAddr) -> Option<Visit<'_>> {
        let mut devices = lock(&self.devices);
        let counted = devices.entry(device).or_default();
        // A network of one address (the computer itself, in tests) has one device for all.
        let most = if self.lan.mask == std::net::Ipv4Addr::BROADCAST { MAX_CONNECTIONS as u32 } else { PER_DEVICE };
        if counted.open >= most {
            return None;
        }
        counted.open += 1;
        Some(Visit { shared: self, device })
    }

    /// One request to the TV's address from `device`, counted against its minute; a request
    /// for the state makes it one of the screens, of which there are at most [`TV_SCREENS`].
    fn tv_request(&self, device: IpAddr, state: bool) -> Result<(), Response> {
        let minute = self.opened.elapsed().as_secs() / 60;
        let mut devices = lock(&self.devices);
        let screens = devices.iter().filter(|(d, c)| **d != device && c.screen.is_some_and(|at| at.elapsed() < SCREEN_SEEN)).count();
        let counted = devices.entry(device).or_default();
        if counted.tv.0 != minute {
            counted.tv = (minute, 0);
        }
        counted.tv.1 += 1;
        if counted.tv.1 > rules::TV_PER_MINUTE {
            return Err(Response::error(429, Refusal::TooMany.words()));
        }
        if state {
            if screens >= TV_SCREENS {
                return Err(Response::error(429, "Enough screens show this review."));
            }
            counted.screen = Some(Instant::now());
        }
        Ok(())
    }

    fn tv_code(&self) -> (String, u64) {
        lock(&self.tv_code).clone()
    }

    /// Resolves once the review is closed.
    async fn closed(&self) {
        let mut news = self.news.subscribe();
        while !self.is_closed() {
            if news.changed().await.is_err() {
                return;
            }
        }
    }

    /// The guest `key` names, counting this request against their minute.
    fn guest(&self, key: &str) -> Result<u32, Response> {
        let Some(guest) = lock(&self.keys).get(key).copied() else {
            return Err(Response::error(403, Refusal::NoSuchGuest.words()));
        };
        // Every guest request passes here, the copies included: a removed guest gets none.
        if !lock(&self.review).is_present(guest) {
            return Err(Response::error(403, Refusal::Removed.words()));
        }
        let minute = self.opened.elapsed().as_secs() / 60;
        let mut rates = lock(&self.rates);
        let rate = rates.entry(guest).or_insert((minute, 0));
        if rate.0 != minute {
            *rate = (minute, 0);
        }
        rate.1 += 1;
        if rate.1 > rules::ACTIONS_PER_MINUTE {
            return Err(Response::error(429, Refusal::TooMany.words()));
        }
        Ok(guest)
    }

    fn seconds_left(&self) -> u64 {
        let wall = lock(&self.deadline_wall).duration_since(SystemTime::now()).unwrap_or_default();
        self.deadline.saturating_duration_since(Instant::now()).min(wall).as_secs()
    }
}

/// The owner's handle on an open review. Dropping it closes the review.
pub struct Room {
    shared: Arc<Shared>,
}

impl Room {
    /// What guests open: the QR code's text.
    pub fn guest_address(&self) -> String {
        format!("http://{}/r/{}/", self.shared.host(), self.shared.token)
    }

    /// What is typed into the TV's browser.
    pub fn tv_address(&self) -> String {
        let (code, _) = self.shared.tv_code();
        format!("http://{}/tv/{}-{}", self.shared.host(), &code[..4], &code[4..])
    }

    /// The devices that show the TV's page now: each one's address on the home network.
    /// The TV's address lets a device see the photos, the picks and the names, and the QR
    /// code that lets guests in; it is not a guest and has no row among them.
    pub fn screens(&self) -> Vec<IpAddr> {
        let devices = lock(&self.shared.devices);
        let mut out: Vec<IpAddr> = devices.iter().filter(|(_, c)| c.screen.is_some_and(|at| at.elapsed() < SCREEN_SEEN)).map(|(d, _)| *d).collect();
        out.sort();
        out
    }

    /// Give the TV a new address: every screen showing the old one is told the review has
    /// ended, and the old address is a wrong one from now on. This is how the owner turns a
    /// screen off that should not be showing the review.
    pub fn new_tv_code(&self) {
        {
            let mut code = lock(&self.shared.tv_code);
            *code = (random_code(), code.1 + 1);
        }
        for device in lock(&self.shared.devices).values_mut() {
            device.screen = None;
        }
        self.shared.news.send_modify(|n| *n += 1);
    }

    pub fn qr(&self) -> Option<Qr> {
        qr::encode(&self.guest_address())
    }

    pub fn lan(&self) -> Lan {
        self.shared.lan
    }

    /// The review as it is now.
    pub fn look(&self) -> Review {
        lock(&self.shared.review).clone()
    }

    /// Counts up with every change and with the end.
    pub fn news(&self) -> watch::Receiver<u64> {
        self.shared.news.subscribe()
    }

    /// Remove a guest: what they entered goes, and their phone is told so.
    ///
    /// Their key stays known, so the phone's waiting request is answered "you were removed"
    /// and not "join first"; the device they joined from (its address on the home network)
    /// cannot join again under another name. Someone who has the address can still join
    /// from another device: to shut them out for good, end the review and start another,
    /// which has a new address.
    pub fn remove(&self, guest: u32) -> Result<(), Refusal> {
        self.shared.change_recorded(|r| match r.remove(guest) {
            Ok(change) => (Ok(()), Some(change)),
            Err(refusal) => (Err(refusal), None),
        })?;
        if let Some(device) = lock(&self.shared.homes).get(&guest).copied() {
            lock(&self.shared.barred).insert(device);
        }
        Ok(())
    }

    pub fn remote(&self, remote: Remote) {
        self.shared.change(|r| r.remote(remote));
    }

    /// The next photo's copy: see [`CopySink::put`].
    pub fn put_copy(&self, copy: Option<(Vec<u8>, u32, u32)>) {
        self.copy_sink().put(copy);
    }

    /// Where whoever makes the copies puts them. It does not keep the review open.
    pub fn copy_sink(&self) -> CopySink {
        CopySink { shared: self.shared.clone() }
    }

    pub fn close(&self, why: Ended) {
        self.shared.close(why);
    }

    /// Why it ended, once it has. Also true of a review whose abort flag was set and whose
    /// listener is about to notice.
    pub fn ended(&self) -> Option<Ended> {
        let ended = lock(&self.shared.ended).clone();
        ended.or_else(|| self.shared.stop.load(Ordering::SeqCst).then_some(Ended::Catalog))
    }

    /// Whether the review has ended and its record is complete: everything guests entered
    /// before the end is written, and the end itself. What the review offers the owner is
    /// read after this, not before.
    pub fn is_recorded(&self) -> bool {
        self.shared.recorded.load(Ordering::SeqCst)
    }

    /// Whether the listener is gone: from then on the address refuses connections.
    pub fn is_gone(&self) -> bool {
        self.shared.gone.load(Ordering::SeqCst)
    }

    pub fn seconds_left(&self) -> u64 {
        self.shared.seconds_left()
    }

    /// Bytes answered so far, all of them to the home network.
    pub fn sent_bytes(&self) -> u64 {
        self.shared.sent.load(Ordering::Relaxed)
    }
}

/// Where a review's copies are put as they are made.
pub struct CopySink {
    shared: Arc<Shared>,
}

impl CopySink {
    /// Whether the review is closed: no more copies are wanted.
    pub fn is_closed(&self) -> bool {
        self.shared.is_closed()
    }

    /// The next photo's copy, in the photos' order: its JPEG with width and height, or
    /// `None` when it cannot be made. Ignored once the review is closed.
    pub fn put(&self, copy: Option<(Vec<u8>, u32, u32)>) {
        if self.shared.is_closed() {
            return;
        }
        let mut copies = self.shared.copies.write().unwrap_or_else(|e| e.into_inner());
        let settled = match copy {
            Some((jpeg, w, h)) => {
                copies.push(Arc::new(jpeg));
                super::state::Copy::Ready(w, h)
            }
            None => {
                copies.push(Arc::new(Vec::new()));
                super::state::Copy::Missing
            }
        };
        drop(copies);
        self.shared.change(|r| r.settle_next(settled));
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        self.shared.close(Ended::Owner);
    }
}

/// Open a review: bind the home network's address on a port the system picks, and serve
/// until closed. Fails when the address cannot be bound.
pub fn open(setup: Setup) -> std::io::Result<Room> {
    let listener = std::net::TcpListener::bind((setup.lan.address, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let (record, queue) = mpsc::unbounded_channel();
    let token = random_hex();
    let address = format!("http://{}:{port}/r/{token}/", setup.lan.address);
    let qr_png = qr::encode(&address).map(|q| super::copies::qr_png(&q, 8)).unwrap_or_default();
    let opened = Instant::now();
    let shared = Arc::new(Shared {
        lan: setup.lan,
        port,
        token,
        tv_code: Mutex::new((random_code(), 0)),
        qr_png: Arc::new(qr_png),
        review: Mutex::new(setup.review),
        keys: Mutex::default(),
        homes: Mutex::default(),
        barred: Mutex::default(),
        rates: Mutex::default(),
        devices: Mutex::default(),
        copies: RwLock::default(),
        news: watch::Sender::new(0),
        ended: Mutex::default(),
        closed: AtomicBool::new(false),
        gone: AtomicBool::new(false),
        recorded: AtomicBool::new(false),
        wake: Notify::new(),
        stop: setup.stop,
        record,
        opened,
        deadline: opened + setup.open_for,
        deadline_wall: Mutex::new(SystemTime::now() + setup.open_for),
        sent: AtomicU64::new(0),
    });
    let runtime = crate::app::runtime();
    runtime.spawn(accept(shared.clone(), listener));
    runtime.spawn(keep_record(shared.clone(), queue, setup.recorder));
    Ok(Room { shared })
}

/// Hand each accepted change to the recorder, in order, off the async threads.
async fn keep_record(shared: Arc<Shared>, mut queue: mpsc::UnboundedReceiver<Entry>, recorder: Arc<dyn Recorder>) {
    while let Some(entry) = queue.recv().await {
        let recorder = recorder.clone();
        match entry {
            Entry::Change(change) => {
                let written = tokio::task::spawn_blocking(move || recorder.record(&change)).await;
                match written {
                    Ok(Ok(())) => {}
                    Ok(Err(why)) => shared.close(Ended::Record(why)),
                    Err(_) => shared.close(Ended::Record("the record stopped".into())),
                }
            }
            Entry::Ended(why) => {
                let _ = tokio::task::spawn_blocking(move || recorder.ended(&why)).await;
                break;
            }
        }
    }
    shared.recorded.store(true, Ordering::SeqCst);
}

async fn accept(shared: Arc<Shared>, listener: std::net::TcpListener) {
    let listener = match tokio::net::TcpListener::from_std(listener) {
        Ok(listener) => listener,
        Err(e) => {
            shared.close(Ended::Record(format!("the address stopped listening: {e}")));
            shared.gone.store(true, Ordering::SeqCst);
            return;
        }
    };
    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let mut looked = Instant::now();
    while !shared.closed.load(Ordering::SeqCst) {
        tokio::select! {
            _ = shared.wake.notified() => {}
            _ = tick.tick() => {
                if shared.stop.load(Ordering::SeqCst) {
                    shared.close(Ended::Catalog);
                } else if time_is_up(shared.deadline, *lock(&shared.deadline_wall), Instant::now(), SystemTime::now()) {
                    shared.close(Ended::Time);
                } else if looked.elapsed() >= LOOK_AT_NETWORK {
                    looked = Instant::now();
                    // The Wi-Fi was left, or the address given to another network: what
                    // listens here is no longer on the network the owner opened it on.
                    if super::net::has_address(shared.lan.address) == Some(false) {
                        shared.close(Ended::Network);
                    }
                }
            }
            accepted = listener.accept() => {
                let Ok((stream, peer)) = accepted else { continue };
                // Not of the home network, or struck out: the connection is dropped unread.
                if !shared.lan.holds(peer.ip()) || shared.struck_out(peer.ip()) {
                    continue;
                }
                let Ok(permit) = permits.clone().try_acquire_owned() else { continue };
                let shared = shared.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    // One address has so many connections and no more: the rest are dropped.
                    let Some(_visit) = shared.visit(peer.ip()) else { return };
                    serve(&shared, stream, peer.ip()).await;
                });
            }
        }
    }
    drop(listener);
    shared.gone.store(true, Ordering::SeqCst);
}

async fn serve(shared: &Shared, mut stream: tokio::net::TcpStream, device: IpAddr) {
    let response = match tokio::time::timeout(READ_TIMEOUT, http::read(&mut stream)).await {
        Ok(Err(http::Bad::Gone)) => return,
        // It connected and said nothing, or not all of it: that held a place for nothing.
        Err(_) => {
            shared.strike(device);
            return;
        }
        Ok(Err(bad)) => {
            shared.strike(device);
            bad.status().map(Response::empty)
        }
        Ok(Ok(request)) => answer(shared, &request, device).await,
    };
    // Closed while it was being answered: nothing of the review leaves any more.
    let Some(response) = response.filter(|r| !shared.is_closed() || r.status == 410) else { return };
    shared.sent.fetch_add(response.body.len() as u64, Ordering::Relaxed);
    let write = tokio::time::timeout(WRITE_TIMEOUT, response.write(&mut stream));
    if response.status == 410 {
        let _ = write.await;
        return;
    }
    // A copy that is still leaving when the review closes stops there: the socket is
    // dropped with the rest unsent.
    tokio::select! {
        _ = write => {}
        _ = shared.closed() => {}
    }
}

/// The answer to a request; `None` to say nothing.
async fn answer(shared: &Shared, request: &Request, device: IpAddr) -> Option<Response> {
    if shared.is_closed() {
        return None;
    }
    // The address as the owner's QR code has it, and no other name for it: a page from
    // elsewhere that points a guest's browser here under another name is not answered.
    let host = shared.host();
    if request.host.as_deref() != Some(host.as_str()) {
        // Not a try either: under another name no token is looked at, so nothing is learnt.
        return Some(Response::empty(404));
    }
    if request.origin.as_ref().is_some_and(|o| *o != format!("http://{host}")) {
        return Some(Response::empty(403));
    }
    let parts: Vec<&str> = request.path.split('/').filter(|p| !p.is_empty()).collect();
    let (tv_code, tv_turn) = shared.tv_code();
    match parts.as_slice() {
        ["r", token, rest @ ..] if same(token, &shared.token) => Some(guest_route(shared, request, rest, device).await),
        ["tv", code, rest @ ..] if request.method == Method::Get && same(&code.replace('-', "").to_ascii_uppercase(), &tv_code) => Some(tv_route(shared, request, rest, device, tv_turn).await),
        // A wrong token or code: a try at finding the right one.
        ["r", ..] | ["tv", ..] => {
            shared.strike(device);
            Some(Response::empty(404))
        }
        // Anything else cannot be a guess (what a browser asks for unasked, what a page
        // from elsewhere makes it ask for): no answer to learn from, and no wrong try.
        _ => Some(Response::empty(404)),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Join {
    name: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
#[derive(Default)]
struct Act {
    key: String,
    r#do: String,
    photo: usize,
    on: bool,
    stars: u8,
    text: String,
    face: i64,
    name: String,
    have: usize,
}

fn number(request: &Request, name: &str) -> Result<u64, Response> {
    match request.query(name) {
        None => Ok(0),
        Some(text) => text.parse().map_err(|_| Response::empty(400)),
    }
}

fn refused(refusal: Refusal) -> Response {
    let status = match refusal {
        Refusal::NoSuchGuest | Refusal::Removed | Refusal::NotAllowed => 403,
        Refusal::NoSuchPhoto | Refusal::NoSuchFace => 404,
        Refusal::TooMany | Refusal::Full => 429,
        Refusal::BadText | Refusal::BadStars | Refusal::AlreadyThere => 400,
    };
    Response::error(status, refusal.words())
}

fn ended() -> Response {
    Response::error(410, "The review has ended.")
}

async fn guest_route(shared: &Shared, request: &Request, rest: &[&str], device: IpAddr) -> Response {
    match (request.method, rest) {
        (Method::Get, []) => Response::new(200, http::HTML, PHONE_PAGE.as_bytes().to_vec()),
        (Method::Post, ["join"]) => {
            let Ok(join) = serde_json::from_slice::<Join>(&request.body) else { return Response::empty(400) };
            if lock(&shared.barred).contains(&device) {
                return refused(Refusal::Removed);
            }
            {
                let mut devices = lock(&shared.devices);
                let joins = &mut devices.entry(device).or_default().joins;
                if *joins >= rules::JOINS_PER_DEVICE {
                    return refused(Refusal::TooMany);
                }
                *joins += 1;
            }
            let joined = shared.change_recorded(|r| match r.join(&join.name, now()) {
                Ok((guest, change)) => (Ok(guest), Some(change)),
                Err(refusal) => (Err(refusal), None),
            });
            match joined {
                Err(refusal) => refused(refusal),
                Ok(guest) => {
                    let key = random_hex();
                    lock(&shared.keys).insert(key.clone(), guest);
                    lock(&shared.homes).insert(guest, device);
                    Response::json(200, &serde_json::json!({ "key": key, "number": guest }))
                }
            }
        }
        (Method::Get, ["state"]) => {
            let guest = match shared.guest(request.query("key").unwrap_or("")) {
                Ok(guest) => guest,
                Err(response) => return response,
            };
            let (since, have) = match (number(request, "since"), number(request, "have")) {
                (Ok(since), Ok(have)) => (since, have as usize),
                _ => return Response::empty(400),
            };
            let mut news = shared.news.subscribe();
            let until = tokio::time::Instant::now() + POLL;
            loop {
                if shared.is_closed() {
                    return ended();
                }
                let waited_out = tokio::time::Instant::now() >= until;
                match lock(&shared.review).phone(guest, have) {
                    Err(refusal) => return refused(refusal),
                    Ok(view) if view.shared > since || waited_out => return Response::json(200, &view),
                    Ok(_) => {}
                }
                let _ = tokio::time::timeout_at(until, news.changed()).await;
            }
        }
        (Method::Post, ["act"]) => {
            let Ok(act) = serde_json::from_slice::<Act>(&request.body) else { return Response::empty(400) };
            let guest = match shared.guest(&act.key) {
                Ok(guest) => guest,
                Err(response) => return response,
            };
            let action = match act.r#do.as_str() {
                "look" => Action::Look { photo: act.photo },
                "pick" => Action::Pick { photo: act.photo, on: act.on },
                "stars" => Action::Stars { photo: act.photo, stars: act.stars },
                "tag" => Action::Tag { photo: act.photo, text: act.text, on: act.on },
                "name" => Action::Name { photo: act.photo, face: act.face, name: act.name },
                _ => return Response::empty(400),
            };
            match shared.act(guest, action, act.have) {
                Err(refusal) => refused(refusal),
                Ok(view) => Response::json(200, &view),
            }
        }
        (Method::Get, ["photo", place]) => match shared.guest(request.query("key").unwrap_or("")) {
            Ok(_) => copy(shared, place),
            Err(response) => response,
        },
        _ => Response::empty(404),
    }
}

/// The copy at `place`, a number: the only way a request names a picture.
fn copy(shared: &Shared, place: &str) -> Response {
    let copies = shared.copies.read().unwrap_or_else(|e| e.into_inner());
    match place.parse::<usize>().ok().and_then(|i| copies.get(i)).filter(|jpeg| !jpeg.is_empty()) {
        Some(jpeg) => Response { status: 200, content_type: http::JPEG, body: jpeg.clone() },
        None => Response::empty(404),
    }
}

async fn tv_route(shared: &Shared, request: &Request, rest: &[&str], device: IpAddr, turn: u64) -> Response {
    if let Err(response) = shared.tv_request(device, rest == ["state"]) {
        return response;
    }
    match rest {
        [] => Response::new(200, http::HTML, TV_PAGE.as_bytes().to_vec()),
        ["qr.png"] => Response { status: 200, content_type: http::PNG, body: shared.qr_png.clone() },
        ["photo", place] => copy(shared, place),
        ["state"] => {
            let Ok(since) = number(request, "since") else { return Response::empty(400) };
            let mut news = shared.news.subscribe();
            let until = tokio::time::Instant::now() + POLL;
            loop {
                // Closed, or the owner gave the TV a new address: this screen is done.
                if shared.is_closed() || shared.tv_code().1 != turn {
                    return ended();
                }
                let view = lock(&shared.review).tv();
                if view.version > since || tokio::time::Instant::now() >= until {
                    return Response::json(200, &serde_json::json!({ "tv": view, "left": shared.seconds_left(), "network": shared.lan.label() }));
                }
                let _ = tokio::time::timeout_at(until, news.changed()).await;
            }
        }
        _ => Response::empty(404),
    }
}

#[cfg(test)]
mod tests;

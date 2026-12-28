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
//! other address is answered `404` with no body, and counted: a device that asked for
//! [`rules::WRONG_TRIES`] wrong ones is no longer answered at all, so neither can be found
//! by trying. Joining answers a key that names the guest from then on; a guest's requests
//! are counted by the minute.
//!
//! # Closing
//!
//! [`Room::close`] — by the owner, the time limit, the job's abort flag (a catalog switch or
//! a newer review; looked at every 100 ms and before every answer), a failed record, or the
//! [`Room`] being dropped — drops the copies and the keys, wakes every waiting request (each
//! is told `410` once, so a phone can say the review has ended), and ends the listener: after
//! that the address refuses connections.
//!
//! # Locks
//!
//! Each mutex here is a leaf: held for a few statements, never across an `await`, a write to
//! a socket, or the recorder. Changes reach the recorder through a queue, in the order they
//! were accepted, on a blocking thread.

use super::http::{self, Method, Request, Response};
use super::net::Lan;
use super::qr::{self, Qr};
use super::rules;
use super::state::{Action, Change, Refusal, Remote, Review};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Notify, Semaphore};

const PHONE_PAGE: &str = include_str!("pages/phone.html");
const TV_PAGE: &str = include_str!("pages/tv.html");

/// How long a request may take to arrive, and an answer to be taken.
const READ_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a phone or the TV waits for news before it is told "nothing new".
const POLL: Duration = Duration::from_secs(25);
/// Connections served at once: every guest waiting for news, the TV, and pictures loading.
const MAX_CONNECTIONS: usize = 128;

/// Why a review ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    Owner,
    Time,
    /// Its catalog was closed or switched, or a newer review was started.
    Catalog,
    /// What guests entered could no longer be recorded.
    Record(String),
}

impl Ended {
    pub fn words(&self) -> String {
        match self {
            Ended::Owner => "You ended it.".into(),
            Ended::Time => "Its time was up.".into(),
            Ended::Catalog => "The catalog was closed, or another review was started.".into(),
            Ended::Record(why) => format!("It could not be recorded: {why}"),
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
    tv_code: String,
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
    /// Device → wrong addresses asked for, and joins.
    devices: Mutex<HashMap<IpAddr, (u32, u32)>>,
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
    sent: AtomicU64,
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
        let (out, moved) = {
            let mut review = lock(&self.review);
            let before = review.version();
            let out = f(&mut review);
            (out, review.version() != before)
        };
        if moved {
            self.news.send_modify(|n| *n += 1);
        }
        out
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

    fn strike(&self, device: IpAddr) {
        lock(&self.devices).entry(device).or_default().0 += 1;
    }

    fn struck_out(&self, device: IpAddr) -> bool {
        lock(&self.devices).get(&device).is_some_and(|(wrong, _)| *wrong >= rules::WRONG_TRIES)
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
        self.deadline.saturating_duration_since(Instant::now()).as_secs()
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
        let code = &self.shared.tv_code;
        format!("http://{}/tv/{}-{}", self.shared.host(), &code[..4], &code[4..])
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
        let change = self.shared.change(|r| r.remove(guest))?;
        if let Some(device) = lock(&self.shared.homes).get(&guest).copied() {
            lock(&self.shared.barred).insert(device);
        }
        let _ = self.shared.record.send(Entry::Change(change));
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
        tv_code: random_code(),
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
    while !shared.closed.load(Ordering::SeqCst) {
        tokio::select! {
            _ = shared.wake.notified() => {}
            _ = tick.tick() => {
                if shared.stop.load(Ordering::SeqCst) {
                    shared.close(Ended::Catalog);
                } else if Instant::now() >= shared.deadline {
                    shared.close(Ended::Time);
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
        Err(_) | Ok(Err(http::Bad::Gone)) => return,
        Ok(Err(bad)) => {
            shared.strike(device);
            bad.status().map(Response::empty)
        }
        Ok(Ok(request)) => answer(shared, &request, device).await,
    };
    // Closed while it was being answered: nothing of the review leaves any more.
    let Some(response) = response.filter(|r| !shared.is_closed() || r.status == 410) else { return };
    shared.sent.fetch_add(response.body.len() as u64, Ordering::Relaxed);
    let _ = tokio::time::timeout(WRITE_TIMEOUT, response.write(&mut stream)).await;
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
        shared.strike(device);
        return Some(Response::empty(404));
    }
    if request.origin.as_ref().is_some_and(|o| *o != format!("http://{host}")) {
        return Some(Response::empty(403));
    }
    let parts: Vec<&str> = request.path.split('/').filter(|p| !p.is_empty()).collect();
    match parts.as_slice() {
        // Browsers ask for it unasked: not a wrong try.
        ["favicon.ico"] => Some(Response::empty(404)),
        ["r", token, rest @ ..] if same(token, &shared.token) => Some(guest_route(shared, request, rest, device).await),
        ["tv", code, rest @ ..] if request.method == Method::Get && same(&code.replace('-', "").to_ascii_uppercase(), &shared.tv_code) => Some(tv_route(shared, request, rest).await),
        _ => {
            shared.strike(device);
            Some(Response::empty(404))
        }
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
                let joins = &mut devices.entry(device).or_default().1;
                if *joins >= rules::JOINS_PER_DEVICE {
                    return refused(Refusal::TooMany);
                }
                *joins += 1;
            }
            match shared.change(|r| r.join(&join.name, now())) {
                Err(refusal) => refused(refusal),
                Ok((guest, change)) => {
                    let key = random_hex();
                    lock(&shared.keys).insert(key.clone(), guest);
                    lock(&shared.homes).insert(guest, device);
                    let _ = shared.record.send(Entry::Change(change));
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
            let done = shared.change(|r| r.act(guest, action, now()).and_then(|change| Ok((change, r.phone(guest, act.have)?))));
            match done {
                Err(refusal) => refused(refusal),
                Ok((change, view)) => {
                    if let Some(change) = change {
                        let _ = shared.record.send(Entry::Change(change));
                    }
                    Response::json(200, &view)
                }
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

async fn tv_route(shared: &Shared, request: &Request, rest: &[&str]) -> Response {
    match rest {
        [] => Response::new(200, http::HTML, TV_PAGE.as_bytes().to_vec()),
        ["qr.png"] => Response { status: 200, content_type: http::PNG, body: shared.qr_png.clone() },
        ["photo", place] => copy(shared, place),
        ["state"] => {
            let Ok(since) = number(request, "since") else { return Response::empty(400) };
            let mut news = shared.news.subscribe();
            let until = tokio::time::Instant::now() + POLL;
            loop {
                if shared.is_closed() {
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

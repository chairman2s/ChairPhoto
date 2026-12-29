//! A review's server, spoken to over real HTTP on loopback (`Lan::loopback`): what guests
//! and the TV get, what a stranger gets, and how it ends.

use super::*;
use crate::review::state::{Allowed, FaceIn, PhotoIn, TvMode};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};

#[derive(Default)]
struct Log {
    changes: Mutex<Vec<Change>>,
    ended: Mutex<Vec<Ended>>,
    fail: AtomicBool,
}

impl Recorder for Log {
    fn record(&self, change: &Change) -> Result<(), String> {
        if self.fail.load(Ordering::SeqCst) {
            return Err("the disk is full".into());
        }
        // The end must never overtake a change.
        assert!(self.ended.lock().unwrap().is_empty(), "a change after the end");
        self.changes.lock().unwrap().push(change.clone());
        Ok(())
    }

    fn ended(&self, why: &Ended) {
        self.ended.lock().unwrap().push(why.clone());
    }
}

struct Rig {
    room: Room,
    log: Arc<Log>,
    stop: Arc<AtomicBool>,
    port: u16,
}

fn jpeg(shade: u8) -> Vec<u8> {
    let picture = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(60, 40, image::Rgb([shade, 90, 40])));
    crate::review::copies::encode(&picture).unwrap().0
}

/// A review of `photos` photos on loopback, their copies made. The second photo has a face
/// (id 7), and the first the tag Snow.
fn rig_for(photos: usize, allowed: Allowed, open_for: Duration) -> Rig {
    let mut ins: Vec<PhotoIn> = (0..photos).map(|i| PhotoIn { uuid: format!("uuid-{i}"), ..Default::default() }).collect();
    if let Some(first) = ins.first_mut() {
        first.tags = vec!["Snow".into()];
    }
    if let Some(second) = ins.get_mut(1) {
        second.faces = vec![FaceIn { face: 7, rect: [0.2, 0.2, 0.2, 0.3], name: None }];
    }
    let (log, stop) = (Arc::new(Log::default()), Arc::new(AtomicBool::new(false)));
    let review = Review::new("Christmas", allowed, TvMode::Owner, ins);
    let room = open(Setup { lan: Lan::loopback(), review, open_for, recorder: log.clone(), stop: stop.clone() }).unwrap();
    for i in 0..photos {
        room.put_copy(Some((jpeg(i as u8), 60, 40)));
    }
    let port = room.shared.port;
    Rig { room, log, stop, port }
}

/// A review on loopback that takes `127.0.0.x` for its home network, so that a test can be
/// several devices. `None` when this computer cannot send from `127.0.0.2`.
fn wide_rig(photos: usize) -> Option<Rig> {
    std::net::TcpListener::bind((Ipv4Addr::new(127, 0, 0, 2), 0)).ok()?;
    let ins: Vec<PhotoIn> = (0..photos).map(|i| PhotoIn { uuid: format!("uuid-{i}"), ..Default::default() }).collect();
    let (log, stop) = (Arc::new(Log::default()), Arc::new(AtomicBool::new(false)));
    let lan = Lan { address: Ipv4Addr::LOCALHOST, mask: Ipv4Addr::new(255, 255, 255, 0) };
    let room = open(Setup { lan, review: Review::new("Christmas", Allowed::ALL, TvMode::Owner, ins), open_for: Duration::from_secs(600), recorder: log.clone(), stop: stop.clone() }).unwrap();
    for i in 0..photos {
        room.put_copy(Some((jpeg(i as u8), 60, 40)));
    }
    let port = room.shared.port;
    Some(Rig { room, log, stop, port })
}

/// A connection to `port` from `127.0.0.<device>`.
fn connect_from(device: u8, port: u16) -> std::io::Result<TcpStream> {
    let socket = tokio::net::TcpSocket::new_v4()?;
    socket.bind(SocketAddr::from((Ipv4Addr::new(127, 0, 0, device), 0)))?;
    let stream = crate::app::runtime().block_on(socket.connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))))?.into_std()?;
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    Ok(stream)
}

/// What `127.0.0.<device>` is answered to a GET of `path`: the status, or `None` for nothing.
fn get_from(device: u8, port: u16, path: &str) -> Option<u16> {
    let mut stream = connect_from(device, port).ok()?;
    let _ = stream.write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes());
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    String::from_utf8_lossy(&answer).split(' ').nth(1)?.parse().ok()
}

fn rig(photos: usize) -> Rig {
    rig_for(photos, Allowed::ALL, Duration::from_secs(600))
}

impl Rig {
    fn token(&self) -> String {
        self.room.shared.token.clone()
    }

    fn connect(&self) -> std::io::Result<TcpStream> {
        let stream = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)), Duration::from_secs(5))?;
        stream.set_read_timeout(Some(Duration::from_secs(40)))?;
        Ok(stream)
    }

    /// Send these bytes; the status and body of the answer, or `None` when the server said
    /// nothing (it closed the connection, or refused it).
    fn raw(&self, bytes: &[u8]) -> Option<(u16, Vec<u8>, String)> {
        let mut stream = self.connect().ok()?;
        // The server may close before everything is written: that is an answer too.
        let _ = stream.write_all(bytes);
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
        let split = answer.windows(4).position(|w| w == b"\r\n\r\n")?;
        let head = String::from_utf8_lossy(&answer[..split]).to_string();
        let status = head.split(' ').nth(1)?.parse().ok()?;
        Some((status, answer[split + 4..].to_vec(), head))
    }

    fn get(&self, path: &str) -> Option<(u16, Vec<u8>)> {
        self.raw(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", self.port).as_bytes()).map(|(s, b, _)| (s, b))
    }

    fn post(&self, path: &str, body: &[u8]) -> Option<(u16, Vec<u8>)> {
        let mut bytes = format!("POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", self.port, body.len()).into_bytes();
        bytes.extend_from_slice(body);
        self.raw(&bytes).map(|(s, b, _)| (s, b))
    }

    fn guest(&self, path: &str) -> String {
        format!("/r/{}/{path}", self.token())
    }

    fn tv(&self, path: &str) -> String {
        format!("/tv/{}{path}", self.room.shared.tv_code().0)
    }

    /// Join as `name`; the key.
    fn join(&self, name: &str) -> String {
        let (status, body) = self.post(&self.guest("join"), json!({ "name": name }).to_string().as_bytes()).unwrap();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        serde_json::from_slice::<Value>(&body).unwrap()["key"].as_str().unwrap().to_string()
    }

    fn act(&self, body: Value) -> (u16, Value) {
        let (status, body) = self.post(&self.guest("act"), body.to_string().as_bytes()).unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    fn state(&self, key: &str, since: u64) -> (u16, Value) {
        let (status, body) = self.get(&self.guest(&format!("state?key={key}&since={since}&have=0"))).unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    fn tv_state(&self, since: u64) -> Value {
        let (status, body) = self.get(&self.tv(&format!("/state?since={since}"))).unwrap();
        assert_eq!(status, 200);
        serde_json::from_slice(&body).unwrap()
    }

    /// Wait until the record has caught up with what was accepted.
    fn changes(&self, at_least: usize) -> Vec<Change> {
        wait_for(|| self.log.changes.lock().unwrap().len() >= at_least);
        self.log.changes.lock().unwrap().clone()
    }

    fn wait_gone(&self) {
        wait_for(|| self.room.is_gone());
    }
}

fn wait_for(mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < until, "waited ten seconds");
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ── An evening ────────────────────────────────────────────────────────────────

#[test]
fn a_guest_joins_picks_rates_tags_and_names_and_the_tv_and_the_record_have_it() {
    let rig = rig(3);
    assert!(rig.room.guest_address().starts_with(&format!("http://127.0.0.1:{}/r/", rig.port)));
    let (status, page) = rig.get(&rig.guest("")).unwrap();
    assert_eq!(status, 200);
    assert!(String::from_utf8(page).unwrap().contains("<title>Review</title>"));
    assert_eq!(rig.get(&format!("/r/{}", rig.token())).unwrap().0, 200, "without the last slash too");

    let anna = rig.join("Anna");
    let (status, view) = rig.state(&anna, 0);
    assert_eq!(status, 200);
    assert_eq!((view["you"].as_str(), view["total"].as_u64(), view["photos"].as_array().map(Vec::len)), (Some("Anna"), Some(3), Some(3)));
    assert_eq!(view["chips"], json!(["Snow"]));
    assert_eq!(view["photos"][1]["faces"][0]["id"], json!(7));

    assert_eq!(rig.act(json!({ "key": anna, "do": "pick", "photo": 2, "on": true })).0, 200);
    assert_eq!(rig.act(json!({ "key": anna, "do": "stars", "photo": 2, "stars": 4 })).0, 200);
    assert_eq!(rig.act(json!({ "key": anna, "do": "tag", "photo": 2, "text": "  Oma's   cake ", "on": true })).0, 200);
    let (status, view) = rig.act(json!({ "key": anna, "do": "name", "photo": 1, "face": 7, "name": "Jonas" }));
    assert_eq!(status, 200);
    assert_eq!(view["mine"], json!([
        { "i": 1, "pick": false, "stars": 0, "tags": [], "names": [[7, "Jonas"]] },
        { "i": 2, "pick": true, "stars": 4, "tags": ["Oma's cake"], "names": [] },
    ]));
    assert_eq!(view["chips"], json!(["Oma's cake", "Snow"]));

    // The TV: first the lobby with who joined, then the photo with who picked it.
    let tv = rig.tv_state(0);
    assert_eq!((tv["tv"]["phase"].as_str(), tv["tv"]["guests"][0]["name"].as_str(), tv["network"].as_str()), (Some("lobby"), Some("Anna"), Some("127.0.0.x")));
    rig.room.remote(Remote::Show(2));
    let tv = rig.tv_state(0);
    assert_eq!(tv["tv"]["now"]["picked"], json!([1]));
    assert_eq!(tv["tv"]["now"]["suggested"], json!([{ "text": "Oma's cake", "by": [1] }]));
    assert_eq!(tv["tv"]["now"]["average"], json!(4.0), "everyone in the room (one guest) has rated");
    assert_eq!(rig.get(&rig.tv("")).unwrap().0, 200);
    let code = rig.room.shared.tv_code().0.to_lowercase();
    assert_eq!(rig.get(&format!("/tv/{}-{}/state", &code[..4], &code[4..])).unwrap().0, 200, "as it is typed: any case, with the dash");

    // The record, in the order it happened.
    let changes = rig.changes(5);
    assert!(matches!(&changes[0], Change::Joined { guest: 1, name, .. } if name == "Anna"));
    assert!(matches!(&changes[1], Change::Pick { guest: 1, photo: 2, on: true, .. }));
    assert!(matches!(&changes[2], Change::Stars { guest: 1, photo: 2, stars: 4, .. }));
    assert!(matches!(&changes[3], Change::Tag { guest: 1, photo: 2, text, on: true, .. } if text == "Oma's cake"));
    assert!(matches!(&changes[4], Change::Name { guest: 1, photo: 1, face: 7, name: Some(name), .. } if name == "Jonas"));
    assert!(rig.room.sent_bytes() > 1000);
}

#[test]
fn the_copies_are_served_by_place_to_guests_and_the_tv_only() {
    let rig = rig(2);
    let anna = rig.join("Anna");
    let (status, body) = rig.get(&rig.guest(&format!("photo/1?key={anna}"))).unwrap();
    assert_eq!((status, &body), (200, &jpeg(1)));
    assert_eq!(rig.get(&rig.tv("/photo/0")).unwrap(), (200, jpeg(0)));
    // No key, a made-up key, or a place that is not a number of this review.
    assert_eq!(rig.get(&rig.guest("photo/1")).unwrap().0, 403);
    assert_eq!(rig.get(&rig.guest("photo/1?key=0123456789abcdef0123456789abcdef")).unwrap().0, 403);
    for place in ["2", "99999999999999999999999999", "-1", "1.jpg", "x", "0/1"] {
        assert_eq!(rig.get(&rig.guest(&format!("photo/{place}?key={anna}"))).unwrap(), (404, vec![]), "{place}");
    }
    // The QR code the TV shows is a PNG of the guests' address.
    let (status, png) = rig.get(&rig.tv("/qr.png")).unwrap();
    assert_eq!(status, 200);
    assert_eq!(image::load_from_memory(&png).unwrap().width(), (rig.room.qr().unwrap().size() as u32 + 8) * 8);
}

#[test]
fn a_photo_that_could_not_be_copied_is_skipped_and_never_served() {
    let rig = rig(1);
    rig.room.put_copy(None);
    let anna = rig.join("Anna");
    assert_eq!(rig.get(&rig.guest(&format!("photo/1?key={anna}"))).unwrap().0, 404);
    assert_eq!(rig.state(&anna, 0).1["photos"].as_array().unwrap().len(), 1, "one photo was the whole review");
}

// ── Strangers ─────────────────────────────────────────────────────────────────

#[test]
fn a_wrong_or_old_address_is_answered_with_nothing_to_learn_from() {
    let old = rig(1);
    let old_token = old.token();
    let rig = rig(1);
    for path in [
        "/".to_string(),
        "/r/".to_string(),
        "/r/0123456789abcdef0123456789abcdef/".to_string(),
        format!("/r/{old_token}/"),
        format!("/r/{}x/", rig.token()),
        format!("/r/{}/", &rig.token()[..31]),
        format!("/tv/{}", old.room.shared.tv_code().0),
        "/tv/AAAAAAAA/state".to_string(),
        "/index.html".to_string(),
        "/photo/0".to_string(),
        "/.git/config".to_string(),
    ] {
        assert_eq!(rig.get(&path).unwrap(), (404, vec![]), "{path}");
    }
    // The TV's address takes no POST, and the guests' no made-up page.
    assert_eq!(rig.post(&rig.tv("/state"), b"{}").unwrap(), (404, vec![]));
    assert_eq!(rig.get(&rig.guest("admin")).unwrap(), (404, vec![]));
}

#[test]
fn a_device_that_keeps_guessing_is_no_longer_answered() {
    let rig = rig(1);
    for _ in 0..rules::WRONG_TRIES {
        assert_eq!(rig.get("/r/00000000000000000000000000000000/").unwrap().0, 404);
    }
    assert_eq!(rig.get("/r/00000000000000000000000000000000/"), None);
    assert_eq!(rig.get(&rig.guest("")), None, "not with the right address either: it could have been the next guess");
    assert_eq!(rig.get("/favicon.ico"), None);
}

#[test]
fn what_a_browser_asks_for_unasked_is_not_a_guess() {
    let rig = rig(1);
    for _ in 0..rules::WRONG_TRIES + 5 {
        assert_eq!(rig.get("/favicon.ico").unwrap().0, 404);
    }
    assert_eq!(rig.get(&rig.guest("")).unwrap().0, 200);
}

#[test]
fn a_device_outside_the_home_network_is_not_answered() {
    let rig = rig(1);
    // 127.0.0.2 is this computer too, but not the review's network (127.0.0.1 alone).
    let from = SocketAddr::from((Ipv4Addr::new(127, 0, 0, 2), 0));
    let socket = socket_from(from);
    let Some(mut stream) = socket else {
        eprintln!("SKIPPED: a_device_outside_the_home_network_is_not_answered — cannot bind 127.0.0.2 here");
        return;
    };
    let request = format!("GET /r/{}/ HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", rig.token(), rig.port);
    let connected = stream.connect(&SocketAddr::from((Ipv4Addr::LOCALHOST, rig.port)));
    assert!(connected.is_ok(), "the connection is taken and dropped");
    let _ = stream.write_all(request.as_bytes());
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    assert_eq!(answer, b"", "not one byte");
    assert_eq!(rig.get(&rig.guest("")).unwrap().0, 200, "the home network still is");
}

/// A client that connects from a chosen address of this computer.
struct BoundClient {
    from: SocketAddr,
    stream: Option<TcpStream>,
}

/// `None` when `from` cannot be bound here.
fn socket_from(from: SocketAddr) -> Option<BoundClient> {
    std::net::TcpListener::bind(from).ok()?;
    Some(BoundClient { from, stream: None })
}

impl BoundClient {
    fn connect(&mut self, to: &SocketAddr) -> std::io::Result<()> {
        let socket = tokio::net::TcpSocket::new_v4()?;
        socket.bind(self.from)?;
        let stream = crate::app::runtime().block_on(socket.connect(*to))?.into_std()?;
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        self.stream = Some(stream);
        Ok(())
    }

    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.stream.as_mut().unwrap().write_all(bytes)
    }

    fn read_to_end(&mut self, out: &mut Vec<u8>) -> std::io::Result<usize> {
        self.stream.as_mut().unwrap().read_to_end(out)
    }
}

#[test]
fn another_name_for_the_address_or_a_page_from_elsewhere_is_refused() {
    let rig = rig(1);
    let path = rig.guest("");
    let with = |headers: &str| rig.raw(format!("GET {path} HTTP/1.1\r\n{headers}\r\n\r\n").as_bytes()).map(|(status, body, _)| (status, body.len()));
    assert_eq!(with(&format!("Host: 127.0.0.1:{}", rig.port)).unwrap().0, 200);
    assert_eq!(with(&format!("Host: evil.example:{}", rig.port)), Some((404, 0)), "a name that was pointed at this address");
    assert_eq!(with("Host: 127.0.0.1"), Some((404, 0)));
    assert_eq!(with("X-Nothing: 1"), Some((404, 0)), "no Host at all");
    assert_eq!(with(&format!("Host: 127.0.0.1:{}\r\nOrigin: http://evil.example", rig.port)), Some((403, 0)));
    assert_eq!(with(&format!("Host: 127.0.0.1:{0}\r\nOrigin: http://127.0.0.1:{0}", rig.port)).unwrap().0, 200);
}

// ── Hostile input ─────────────────────────────────────────────────────────────

#[test]
fn malformed_requests_are_refused_and_change_nothing() {
    let rig = rig(2);
    let anna = rig.join("Anna");
    let host = format!("Host: 127.0.0.1:{}", rig.port);
    let act = rig.guest("act");
    let status = |bytes: Vec<u8>| rig.raw(&bytes).map(|(status, _, _)| status);
    let with_body = |body: &[u8]| {
        let mut bytes = format!("POST {act} HTTP/1.1\r\n{host}\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        bytes.extend_from_slice(body);
        bytes
    };
    // Not JSON, not UTF-8, fields nobody knows, numbers that are none.
    assert_eq!(status(with_body(b"pick!")), Some(400));
    assert_eq!(status(with_body(b"{\"key\": \"\xFF\xFE\"}")), Some(400));
    assert_eq!(status(with_body(json!({ "key": anna, "do": "pick", "photo": 0, "admin": true }).to_string().as_bytes())), Some(400));
    assert_eq!(status(with_body(json!({ "key": anna, "do": "pick", "photo": -1 }).to_string().as_bytes())), Some(400));
    assert_eq!(status(with_body(json!({ "key": anna, "do": "stars", "photo": 0, "stars": 999 }).to_string().as_bytes())), Some(400));
    assert_eq!(status(with_body(json!({ "key": anna, "do": "format-disk", "photo": 0 }).to_string().as_bytes())), Some(400));
    assert_eq!(status(with_body(json!({ "key": anna, "do": "pick", "photo": 2, "on": true }).to_string().as_bytes())), Some(404), "a photo that is not in the review");
    assert_eq!(status(with_body(json!({ "key": anna, "do": "name", "photo": 0, "face": 7, "name": "x" }).to_string().as_bytes())), Some(404), "a face of another photo");
    assert_eq!(status(with_body(json!({ "key": anna, "do": "stars", "photo": 0, "stars": 6 }).to_string().as_bytes())), Some(400));
    assert_eq!(status(with_body(json!({ "key": anna, "do": "tag", "photo": 0, "text": "x".repeat(41), "on": true }).to_string().as_bytes())), Some(400));
    assert_eq!(status(with_body(json!({ "key": anna, "do": "tag", "photo": 0, "text": "\u{202E}\u{200B}", "on": true }).to_string().as_bytes())), Some(400));
    // Too much: more than a tag needs is not read.
    assert_eq!(status(format!("POST {act} HTTP/1.1\r\n{host}\r\nContent-Length: 99999\r\n\r\n").into_bytes()), Some(413));
    assert_eq!(status(format!("GET {} HTTP/1.1\r\n{host}\r\nX-Pad: {}\r\n\r\n", rig.guest(""), "a".repeat(20_000)).into_bytes()), Some(413));
    // Not this protocol.
    assert_eq!(status(format!("DELETE {act} HTTP/1.1\r\n{host}\r\n\r\n").into_bytes()), Some(405));
    assert_eq!(status(format!("POST {act} HTTP/1.1\r\n{host}\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n").into_bytes()), Some(400));
    assert_eq!(status(format!("GET /r/{}/../../etc/passwd HTTP/1.1\r\n{host}\r\n\r\n", rig.token()).into_bytes()), Some(400));
    assert_eq!(status(format!("GET /r/{}/photo/%2e%2e%2f%2e%2e%2fetc%2fpasswd?key={anna} HTTP/1.1\r\n{host}\r\n\r\n", rig.token()).into_bytes()), Some(400));
    assert_eq!(status(format!("GET /r/{}/state?key={anna}&since=abc HTTP/1.1\r\n{host}\r\n\r\n", rig.token()).into_bytes()), Some(400));
    assert_eq!(status(b"\x16\x03\x01\x02\x00\x01\x00\x01\xfc\x03\x03 a TLS hello\r\n\r\n".to_vec()), Some(400));
    // A second request hidden behind the first is not run.
    let smuggled = format!("POST {act} HTTP/1.1\r\n{host}\r\nContent-Length: 2\r\n\r\n{{}}POST {act} HTTP/1.1\r\n{host}\r\nContent-Length: 0\r\n\r\n");
    assert_eq!(status(smuggled.into_bytes()), Some(400));

    assert_eq!(rig.room.look().record().picks, [], "none of it did anything");
    assert_eq!(rig.changes(1).len(), 1, "only the join is on record");
}

#[test]
fn a_request_that_never_ends_is_dropped() {
    let rig = rig(1);
    let mut stream = rig.connect().unwrap();
    stream.write_all(b"GET /r/").unwrap();
    let started = Instant::now();
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    assert_eq!(answer, b"");
    assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
}

#[test]
fn what_a_guest_types_is_kept_and_told_as_text() {
    let rig = rig(1);
    let name = "<img src=x onerror=a()>";
    let tag = "\"><script>alert(1)</script>";
    let key = rig.join(name);
    assert_eq!(rig.act(json!({ "key": key, "do": "tag", "photo": 0, "text": tag, "on": true })).0, 200);
    rig.room.remote(Remote::Begin);
    let (_, body) = rig.get(&rig.tv("/state?since=0")).unwrap();
    let text = String::from_utf8(body).unwrap();
    // JSON, with the JSON type: a browser does not read it as a page, and the pages put
    // every string on screen with textContent.
    let (_, _, head) = rig.raw(format!("GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", rig.tv("/state?since=0"), rig.port).as_bytes()).unwrap();
    assert!(head.contains("Content-Type: application/json") && head.contains("nosniff"), "{head}");
    let told: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(told["tv"]["guests"][0]["name"], json!(name));
    assert_eq!(told["tv"]["now"]["suggested"][0]["text"], json!("\"><script>alert(1)< script>"), "one level: the slash is gone, the rest is text");
    for page in [PHONE_PAGE, TV_PAGE] {
        for never in ["innerHTML", "outerHTML", "insertAdjacentHTML", "document.write", "eval(", "http://", "https://", "src=\"//", "@import", "url(http"] {
            assert!(!page.contains(never), "the page has {never}");
        }
    }
}

#[test]
fn a_guest_is_slowed_after_too_many_requests_a_minute() {
    let rig = rig(1);
    let anna = rig.join("Anna");
    let tom = rig.join("Tom");
    let body = json!({ "key": anna, "do": "look", "photo": 0 });
    for sent in 0..rules::ACTIONS_PER_MINUTE {
        assert_eq!(rig.act(body.clone()).0, 200, "request {sent}");
    }
    assert_eq!(rig.act(body.clone()).0, 429);
    assert_eq!(rig.state(&anna, 0).0, 429, "every kind of request counts");
    assert_eq!(rig.act(json!({ "key": tom, "do": "look", "photo": 0 })).0, 200, "another guest is not");
}

#[test]
fn one_device_joins_only_so_often_and_a_bad_name_is_refused() {
    let rig = rig(1);
    let join = |body: &[u8]| rig.post(&rig.guest("join"), body).unwrap().0;
    assert_eq!(join(b"{}"), 400);
    assert_eq!(join(b"{\"name\": 7}"), 400);
    assert_eq!(join(json!({ "name": "" }).to_string().as_bytes()), 400);
    assert_eq!(join(json!({ "name": "x".repeat(25) }).to_string().as_bytes()), 400);
    assert_eq!(join(json!({ "name": "Anna", "admin": true }).to_string().as_bytes()), 400);
    let mut joined = 0;
    while join(json!({ "name": "Anna" }).to_string().as_bytes()) == 200 {
        joined += 1;
        assert!(joined <= rules::JOINS_PER_DEVICE);
    }
    assert!(joined >= 1 && joined <= rules::JOINS_PER_DEVICE, "{joined}");
    assert_eq!(join(json!({ "name": "Anna" }).to_string().as_bytes()), 429);
}

// ── Several at once, and waiting for news ─────────────────────────────────────

#[test]
fn two_guests_at_once_each_keep_their_own() {
    let rig = Arc::new(rig(40));
    let keys = [rig.join("Anna"), rig.join("Tom")];
    let threads: Vec<_> = keys
        .iter()
        .cloned()
        .enumerate()
        .map(|(n, key)| {
            let rig = rig.clone();
            std::thread::spawn(move || {
                for photo in 0..40usize {
                    // Anna picks the even ones, Tom every third; both rate everything.
                    let wants = if n == 0 { photo % 2 == 0 } else { photo % 3 == 0 };
                    if wants {
                        assert_eq!(rig.act(json!({ "key": key, "do": "pick", "photo": photo, "on": true })).0, 200);
                    }
                    assert_eq!(rig.act(json!({ "key": key, "do": "stars", "photo": photo, "stars": 1 + (photo + n) % 5 })).0, 200);
                    assert_eq!(rig.act(json!({ "key": key, "do": "tag", "photo": photo, "text": "Lametta", "on": true })).0, 200);
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let record = rig.room.look().record();
    assert_eq!(record.picks.iter().filter(|(g, _)| *g == 1).count(), 20);
    assert_eq!(record.picks.iter().filter(|(g, _)| *g == 2).count(), 14);
    assert_eq!(record.stars.len(), 80);
    assert_eq!(record.tags.len(), 80);
    assert!(record.tags.iter().all(|(_, _, text)| text == "Lametta"));
    // Every one of them reached the record: 2 joins, 34 picks, 80 ratings, 80 tags.
    assert_eq!(rig.changes(196).len(), 196);
    // And each phone is told its own.
    let (_, anna) = rig.state(&keys[0], 0);
    assert_eq!(anna["mine"].as_array().unwrap().iter().filter(|m| m["pick"] == json!(true)).count(), 20);
}

#[test]
fn the_tv_hears_of_a_pick_at_once_and_other_phones_do_not() {
    let rig = Arc::new(rig(2));
    let (anna, tom) = (rig.join("Anna"), rig.join("Tom"));
    let version = rig.room.look().version();
    let shared = rig.room.look().shared();
    let waiting_tv = {
        let rig = rig.clone();
        std::thread::spawn(move || (Instant::now(), rig.tv_state(version)))
    };
    let waiting_phone = {
        let (rig, tom) = (rig.clone(), tom.clone());
        std::thread::spawn(move || rig.state(&tom, shared))
    };
    std::thread::sleep(Duration::from_millis(300));
    assert!(!waiting_tv.is_finished() && !waiting_phone.is_finished(), "nothing new: both wait");
    let picked = Instant::now();
    rig.act(json!({ "key": anna, "do": "pick", "photo": 0, "on": true }));
    let (_, told) = waiting_tv.join().unwrap();
    assert!(picked.elapsed() < Duration::from_millis(900), "{:?}", picked.elapsed());
    assert_eq!(told["tv"]["phase"], json!("lobby"));
    std::thread::sleep(Duration::from_millis(200));
    assert!(!waiting_phone.is_finished(), "Anna's pick is not Tom's news");
    rig.room.remote(Remote::Begin);
    let (status, told) = waiting_phone.join().unwrap();
    assert_eq!((status, &told["tv"], &told["phase"]), (200, &json!(0), &json!("showing")), "the TV moving is");
    assert_eq!(told["mine"], json!([]), "and Tom is still not told what Anna picked");
}

#[test]
fn the_tv_is_told_an_average_only_when_everyone_in_the_room_has_rated_or_at_the_end() {
    let rig = rig(2);
    let (anna, tom, mila) = (rig.join("Anna"), rig.join("Tom"), rig.join("Mila"));
    rig.room.remote(Remote::Begin);
    rig.act(json!({ "key": anna, "do": "stars", "photo": 0, "stars": 5 }));
    rig.act(json!({ "key": tom, "do": "stars", "photo": 0, "stars": 4 }));
    let tv = rig.tv_state(0);
    assert_eq!((&tv["tv"]["now"]["average"], &tv["tv"]["now"]["rated"]), (&Value::Null, &json!(2)), "Mila has not rated: two of three");
    // All the TV is told of the photo: no average, and nobody's own stars.
    let told = json!({ "names": [], "photo": { "faces": [], "h": 40, "i": 0, "state": 1, "tags": ["Snow"], "w": 60 }, "picked": [], "rated": 2, "suggested": [] });
    assert_eq!(tv["tv"]["now"], told);
    // A phone is told its own stars and nobody else's, and no average either.
    let (_, phone) = rig.state(&mila, 0);
    assert!(!phone.to_string().contains("4.5"), "{phone}");
    assert_eq!(phone["mine"], json!([]));
    rig.act(json!({ "key": mila, "do": "stars", "photo": 0, "stars": 3 }));
    assert_eq!(rig.tv_state(0)["tv"]["now"]["average"], json!(4.0), "all three have");
    // Taking a rating back hides it again; the results show it whoever rated.
    rig.act(json!({ "key": mila, "do": "stars", "photo": 0, "stars": 0 }));
    assert_eq!(rig.tv_state(0)["tv"]["now"]["average"], Value::Null);
    rig.room.remote(Remote::Results);
    assert_eq!(rig.tv_state(0)["tv"]["results"][0]["average"], json!(4.5));
}

// ── Removing a guest ──────────────────────────────────────────────────────────

#[test]
fn a_removed_guest_is_told_so_and_their_device_does_not_join_again() {
    let rig = Arc::new(rig(1));
    let tom = rig.join("Tom");
    rig.act(json!({ "key": tom, "do": "pick", "photo": 0, "on": true }));
    let shared = rig.room.look().shared();
    let waiting = {
        let (rig, tom) = (rig.clone(), tom.clone());
        std::thread::spawn(move || rig.state(&tom, shared))
    };
    std::thread::sleep(Duration::from_millis(200));
    rig.room.remove(1).unwrap();
    let (status, told) = waiting.join().unwrap();
    assert_eq!((status, told["error"].as_str()), (403, Some("You were removed from this review.")));
    assert_eq!(rig.room.look().record().picks, [], "what they entered is gone");
    assert!(matches!(rig.changes(3)[2], Change::Removed { guest: 1 }));
    // Their key gets nothing more, and their device does not join anew.
    assert_eq!(rig.act(json!({ "key": tom, "do": "pick", "photo": 0, "on": true })).0, 403);
    assert_eq!(rig.get(&rig.guest(&format!("photo/0?key={tom}"))).unwrap(), (403, br#"{"error":"You were removed from this review."}"#.to_vec()));
    let (status, body) = rig.post(&rig.guest("join"), json!({ "name": "Tom again" }).to_string().as_bytes()).unwrap();
    assert_eq!((status, String::from_utf8(body).unwrap().contains("removed")), (403, true));
    assert_eq!(rig.room.look().guests().iter().filter(|g| !g.removed).count(), 0);
    assert_eq!(rig.room.remove(1), Err(Refusal::Removed));
    assert_eq!(rig.room.remove(9), Err(Refusal::NoSuchGuest));
}

// ── Ending ────────────────────────────────────────────────────────────────────

#[test]
fn after_the_owner_ends_it_the_address_answers_nothing() {
    let rig = Arc::new(rig(2));
    let anna = rig.join("Anna");
    rig.act(json!({ "key": anna, "do": "pick", "photo": 0, "on": true }));
    let shared = rig.room.look().shared();
    let waiting = {
        let (rig, anna) = (rig.clone(), anna.clone());
        std::thread::spawn(move || rig.state(&anna, shared))
    };
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(rig.room.ended(), None);
    rig.room.close(Ended::Owner);
    assert_eq!(waiting.join().unwrap().0, 410, "a phone that was waiting is told once that it is over");
    rig.wait_gone();
    assert!(rig.connect().is_err(), "the address refuses connections");
    assert_eq!(rig.get(&rig.guest("")), None);
    assert_eq!(rig.get(&rig.guest(&format!("photo/0?key={anna}"))), None);
    assert_eq!(rig.get(&rig.tv("/photo/0")), None);
    assert_eq!(rig.room.ended(), Some(Ended::Owner));
    assert!(rig.room.shared.copies.read().unwrap().is_empty(), "the copies are dropped");
    assert!(rig.room.shared.keys.lock().unwrap().is_empty());
    wait_for(|| rig.room.is_recorded());
    assert_eq!(*rig.log.ended.lock().unwrap(), [Ended::Owner], "recorded once, after the changes");
    assert_eq!(rig.log.changes.lock().unwrap().len(), 2);
    // Closing again, or a copy arriving late, changes nothing.
    rig.room.close(Ended::Time);
    rig.room.put_copy(Some((jpeg(9), 60, 40)));
    assert_eq!(rig.room.ended(), Some(Ended::Owner));
    assert!(rig.room.shared.copies.read().unwrap().is_empty());
}

#[test]
fn it_closes_by_itself_when_its_time_is_up() {
    let rig = rig_for(1, Allowed::ALL, Duration::from_millis(400));
    assert_eq!(rig.get(&rig.guest("")).unwrap().0, 200);
    rig.wait_gone();
    assert_eq!(rig.room.ended(), Some(Ended::Time));
    assert!(rig.connect().is_err());
    wait_for(|| *rig.log.ended.lock().unwrap() == [Ended::Time]);
}

#[test]
fn the_jobs_abort_flag_stops_every_answer_at_once() {
    let rig = rig(1);
    let anna = rig.join("Anna");
    rig.changes(1);
    // What a catalog switch or a newer review does: it trips the flag and tells nobody.
    rig.stop.store(true, Ordering::SeqCst);
    // From this moment, not from when the listener notices.
    assert_eq!(rig.post(&rig.guest("act"), json!({ "key": anna, "do": "pick", "photo": 0, "on": true }).to_string().as_bytes()), None);
    assert_eq!(rig.get(&rig.guest(&format!("photo/0?key={anna}"))), None);
    assert_eq!(rig.room.ended(), Some(Ended::Catalog));
    rig.wait_gone();
    assert!(rig.connect().is_err());
    assert_eq!(rig.room.look().record().picks, []);
    wait_for(|| *rig.log.ended.lock().unwrap() == [Ended::Catalog]);
    assert_eq!(rig.log.changes.lock().unwrap().len(), 1, "only the join from before");
}

#[test]
fn a_review_that_cannot_be_recorded_ends() {
    let rig = rig(1);
    let anna = rig.join("Anna");
    rig.changes(1);
    rig.log.fail.store(true, Ordering::SeqCst);
    rig.act(json!({ "key": anna, "do": "pick", "photo": 0, "on": true }));
    rig.wait_gone();
    assert_eq!(rig.room.ended(), Some(Ended::Record("the disk is full".into())));
    assert_eq!(rig.get(&rig.guest("")), None);
}

#[test]
fn dropping_the_owners_handle_closes_the_review() {
    let rig = rig(1);
    let (port, log, shared) = (rig.port, rig.log.clone(), rig.room.shared.clone());
    drop(rig);
    wait_for(|| shared.gone.load(Ordering::SeqCst));
    assert!(TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)), Duration::from_secs(2)).is_err());
    wait_for(|| *log.ended.lock().unwrap() == [Ended::Owner]);
}

#[test]
fn what_is_switched_off_is_refused_over_the_network_too() {
    let quiet = Allowed { favourite: true, stars: false, tags: false, people: false };
    let rig = rig_for(2, quiet, Duration::from_secs(600));
    let anna = rig.join("Anna");
    assert_eq!(rig.act(json!({ "key": anna, "do": "pick", "photo": 0, "on": true })).0, 200);
    assert_eq!(rig.act(json!({ "key": anna, "do": "stars", "photo": 0, "stars": 5 })).0, 403);
    assert_eq!(rig.act(json!({ "key": anna, "do": "tag", "photo": 0, "text": "x", "on": true })).0, 403);
    assert_eq!(rig.act(json!({ "key": anna, "do": "name", "photo": 1, "face": 7, "name": "x" })).0, 403);
    let (_, view) = rig.state(&anna, 0);
    assert_eq!((&view["chips"], &view["photos"][1]["faces"]), (&json!([]), &json!([])), "no tags and no faces are told");
}

#[test]
fn addresses_and_codes_are_long_random_and_different_each_time() {
    let (a, b) = (rig(1), rig(1));
    assert_eq!(a.token().len(), 32);
    assert!(a.token().bytes().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(a.token(), b.token());
    assert_ne!(a.room.shared.tv_code().0, b.room.shared.tv_code().0);
    assert_eq!(a.room.shared.tv_code().0.len(), 8);
    assert!(a.room.shared.tv_code().0.bytes().all(|c| b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789".contains(&c)));
    let tv = a.room.tv_address();
    assert_eq!(tv.len(), format!("http://127.0.0.1:{}/tv/", a.port).len() + 9, "{tv}");
    assert_ne!(a.join("Anna"), a.join("Tom"));
    assert!(same("abc", "abc") && !same("abc", "abd") && !same("abc", "abcd") && !same("", "a"));
}

// ── Many, slow or hostile devices ─────────────────────────────────────────────

#[test]
fn one_device_cannot_take_every_connection() {
    let Some(rig) = wide_rig(1) else {
        eprintln!("SKIPPED: one_device_cannot_take_every_connection — cannot bind 127.0.0.2 here");
        return;
    };
    // One device opens more connections than the review serves at once, and says nothing.
    let silent: Vec<TcpStream> = (0..MAX_CONNECTIONS + 12).filter_map(|_| connect_from(2, rig.port).ok()).collect();
    assert!(silent.len() > MAX_CONNECTIONS, "{}", silent.len());
    // Everyone else is still answered, at once.
    assert_eq!(get_from(1, rig.port, &rig.guest("")), Some(200));
    assert_eq!(get_from(3, rig.port, &rig.tv("")), Some(200));
    drop(silent);
}

#[test]
fn a_device_that_connects_and_says_nothing_is_struck_out_for_a_while() {
    let Some(rig) = wide_rig(1) else {
        eprintln!("SKIPPED: a_device_that_connects_and_says_nothing_is_struck_out_for_a_while — cannot bind 127.0.0.2 here");
        return;
    };
    // Each silent connection that runs into the read timeout is a wrong try.
    // (Only so many are served at once for one address; the rest are dropped unread.)
    let mut waited = 0;
    while waited < rules::WRONG_TRIES {
        let silent: Vec<TcpStream> = (0..PER_DEVICE).filter_map(|_| connect_from(2, rig.port).ok()).collect();
        waited += silent.len() as u32;
        std::thread::sleep(READ_TIMEOUT + Duration::from_millis(300));
    }
    assert!(READ_TIMEOUT * 4 < STRIKES_LAST, "the rounds above fit into the time wrong tries count for");
    assert_eq!(get_from(2, rig.port, &rig.guest("")), None, "the silent device is not answered");
    assert_eq!(get_from(1, rig.port, &rig.guest("")), Some(200), "another one is");
}

#[test]
fn the_tvs_address_is_slowed_too() {
    let rig = rig(1);
    let path = rig.tv("/state?since=0");
    for i in 0..rules::TV_PER_MINUTE {
        assert_eq!(rig.get(&path).unwrap().0, 200, "request {i}");
    }
    assert_eq!(rig.get(&path).unwrap().0, 429);
    assert_eq!(rig.get(&rig.tv("/photo/0")).unwrap().0, 429, "the copies count as well");
    assert_eq!(rig.get(&rig.guest("")).unwrap().0, 200, "the guests' address has its own count");
}

/// A page from anywhere can make a browser on the home network ask this address for
/// pictures. That must not lock the device (the TV, a guest's phone, the owner's PC) out.
#[test]
fn a_page_from_elsewhere_cannot_lock_a_device_out() {
    let rig = rig(1);
    for i in 0..rules::WRONG_TRIES + 10 {
        assert_eq!(rig.get(&format!("/pixel-{i}.png")).unwrap(), (404, vec![]));
        assert_eq!(rig.get("/").unwrap(), (404, vec![]));
        // Under another name for the address (a name pointed at it): nothing to learn, no try.
        let other = rig.raw(format!("GET {} HTTP/1.1\r\nHost: evil.example:{}\r\n\r\n", rig.guest(""), rig.port).as_bytes());
        assert_eq!(other.map(|(status, body, _)| (status, body.len())), Some((404, 0)));
    }
    assert_eq!(rig.get(&rig.guest("")).unwrap().0, 200);
    assert_eq!(rig.get(&rig.tv("")).unwrap().0, 200);
}

#[test]
fn a_device_that_guessed_is_answered_again_after_a_while() {
    let rig = rig(1);
    for _ in 0..rules::WRONG_TRIES {
        assert_eq!(rig.get("/tv/AAAA-AAAA").unwrap().0, 404);
    }
    assert_eq!(rig.get(&rig.guest("")), None);
    std::thread::sleep(STRIKES_LAST + Duration::from_millis(200));
    assert_eq!(rig.get(&rig.guest("")).unwrap().0, 200, "the lockout is for a while, not for the review");
    // And then the count starts again.
    for _ in 0..rules::WRONG_TRIES {
        assert_eq!(rig.get("/tv/AAAA-AAAA").unwrap().0, 404);
    }
    assert_eq!(rig.get(&rig.guest("")), None);
}

/// A phone that asks for a copy and then reads slowly must not be sent the rest after the
/// review has ended, by the owner or by a catalog switch.
#[test]
fn a_copy_stops_leaving_when_the_review_ends() {
    for by_switch in [false, true] {
        let (log, stop) = (Arc::new(Log::default()), Arc::new(AtomicBool::new(false)));
        let review = Review::new("Christmas", Allowed::ALL, TvMode::Owner, vec![PhotoIn { uuid: "big".into(), ..Default::default() }]);
        let room = open(Setup { lan: Lan::loopback(), review, open_for: Duration::from_secs(600), recorder: log.clone(), stop: stop.clone() }).unwrap();
        // Far more than the sockets between the two ends hold.
        let size = 96 << 20;
        room.put_copy(Some((vec![7u8; size], 60, 40)));
        let port = room.shared.port;
        let rig = Rig { room, log, stop, port };
        let key = rig.join("Anna");
        let mut stream = rig.connect().unwrap();
        stream.write_all(format!("GET {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n", rig.guest(&format!("photo/0?key={key}"))).as_bytes()).unwrap();
        let mut first = [0u8; 4096];
        stream.read_exact(&mut first).unwrap();
        assert!(first.starts_with(b"HTTP/1.1 200"));
        if by_switch {
            rig.stop.store(true, Ordering::SeqCst);
        } else {
            rig.room.close(Ended::Owner);
        }
        rig.wait_gone();
        std::thread::sleep(Duration::from_millis(300));
        let mut rest = Vec::new();
        let _ = stream.read_to_end(&mut rest);
        assert!(first.len() + rest.len() < size, "by_switch {by_switch}: all {} bytes still left", first.len() + rest.len());
    }
}

/// The record is what the owner decides from afterwards: it must hold the changes in the
/// order they were made, whoever's request finished first.
#[test]
fn the_record_has_every_change_in_the_order_it_was_made() {
    let rig = rig(1);
    rig.join("Anna");
    let shared = &rig.room.shared;
    std::thread::scope(|scope| {
        for thread in 0..8 {
            scope.spawn(move || {
                for i in 0..3000 {
                    let _ = shared.act(1, Action::Pick { photo: 0, on: (i + thread) % 2 == 0 }, 0);
                }
            });
        }
    });
    let picked = !rig.room.look().picked_by(0).is_empty();
    rig.room.close(Ended::Owner);
    wait_for(|| rig.room.is_recorded());
    let changes = rig.log.changes.lock().unwrap();
    let picks: Vec<bool> = changes.iter().filter_map(|c| if let Change::Pick { on, .. } = c { Some(*on) } else { None }).collect();
    assert!(picks.windows(2).all(|w| w[0] != w[1]), "each recorded pick undoes the one before");
    assert_eq!(picks.last().copied().unwrap_or(false), picked, "the record ends as the review did");
}

// ── The TV's screens ──────────────────────────────────────────────────────────

/// The TV's address is a pass to look: the owner sees which devices show it, and can take
/// the pass back by giving the TV a new address.
#[test]
fn the_owner_sees_the_screens_and_a_new_tv_address_ends_them() {
    let rig = rig(1);
    assert_eq!(rig.room.screens(), Vec::<IpAddr>::new());
    assert_eq!(rig.get(&rig.tv("")).unwrap().0, 200);
    assert_eq!(rig.room.screens(), Vec::<IpAddr>::new(), "the page alone shows nothing yet");
    let seen = rig.tv_state(0)["tv"]["version"].as_u64().unwrap();
    assert_eq!(rig.room.screens(), [IpAddr::from(Ipv4Addr::LOCALHOST)]);

    // A screen is waiting for news when the owner replaces the address.
    let old = rig.tv(&format!("/state?since={seen}"));
    let old_page = rig.tv("");
    let old_address = rig.room.tv_address();
    let waiting = std::thread::scope(|scope| {
        let waiting = scope.spawn(|| rig.get(&old));
        std::thread::sleep(Duration::from_millis(300));
        rig.room.new_tv_code();
        waiting.join().unwrap()
    });
    assert_eq!(waiting.unwrap().0, 410, "the screen is told the review has ended for it");
    assert_eq!(rig.room.screens(), Vec::<IpAddr>::new());
    assert_ne!(rig.room.tv_address(), old_address);
    assert_eq!(rig.get(&old_page).unwrap(), (404, vec![]), "the old address is a wrong one now");
    assert_eq!(rig.get(&rig.tv("")).unwrap().0, 200);
    // Guests are untouched.
    let anna = rig.join("Anna");
    assert_eq!(rig.state(&anna, 0).0, 200);
}

#[test]
fn only_so_many_screens_show_the_tvs_page() {
    let Some(rig) = wide_rig(1) else {
        eprintln!("SKIPPED: only_so_many_screens_show_the_tvs_page — cannot bind 127.0.0.2 here");
        return;
    };
    let state = rig.tv("/state?since=0");
    for device in 0..TV_SCREENS as u8 {
        assert_eq!(get_from(10 + device, rig.port, &state), Some(200));
    }
    assert_eq!(rig.room.screens().len(), TV_SCREENS);
    assert_eq!(get_from(30, rig.port, &state), Some(429), "one screen too many");
    assert_eq!(get_from(10, rig.port, &state), Some(200), "one of them asks again");
    rig.room.new_tv_code();
    assert_eq!(get_from(30, rig.port, &rig.tv("/state?since=0")), Some(200), "with the new address there is room");
}

// ── Time ──────────────────────────────────────────────────────────────────────

/// A computer that sleeps stops the clock `Instant` reads; the review must still close
/// when the time on the wall says so.
#[test]
fn the_time_is_up_on_whichever_clock_says_so_first() {
    let (now, wall) = (Instant::now(), SystemTime::now());
    let hour = Duration::from_secs(3600);
    assert!(!time_is_up(now + hour, wall + hour, now, wall));
    assert!(time_is_up(now + hour, wall + hour, now + hour, wall), "awake for an hour");
    assert!(time_is_up(now + hour, wall + hour, now + Duration::from_secs(60), wall + hour), "asleep for most of it");
    assert!(!time_is_up(now + hour, wall + hour, now, wall - hour), "the clock was set back: the other one still counts");
}

#[test]
fn a_review_whose_wall_clock_time_has_passed_closes() {
    let rig = rig(1);
    assert!(rig.room.seconds_left() > 500);
    // As after a sleep: the steady clock says ten minutes are left, the wall clock none.
    *lock(&rig.room.shared.deadline_wall) = SystemTime::now() - Duration::from_secs(1);
    assert_eq!(rig.room.seconds_left(), 0);
    rig.wait_gone();
    assert_eq!(rig.room.ended(), Some(Ended::Time));
    assert_eq!(rig.get(&rig.guest("")), None);
}

//! A ChairFrame-Server for tests, on the loopback: the calls ChairPhoto makes, answered as the
//! server's `docs/uploads.md` says and its `app.py` does. Files live in memory. It checks names,
//! shapes and titles as the server does, but not the picture itself: any bytes will do.

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub(crate) const KEY: &str = "test-key";

struct File {
    bytes: Vec<u8>,
    shape: Option<String>,
    title: Option<String>,
}

#[derive(Default)]
struct State {
    albums: BTreeMap<String, BTreeMap<String, File>>,
    requests: usize,
    /// Answered to the next request instead of the real answer: status, `Location`, body.
    next: Option<(u16, Option<String>, String)>,
}

pub(crate) struct TestServer {
    address: SocketAddr,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
}

struct Request {
    method: String,
    path: Vec<String>,
    query: BTreeMap<String, String>,
    keyed: bool,
    body: Vec<u8>,
}

type Answer = (u16, serde_json::Value);

impl TestServer {
    pub(crate) fn start() -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (state, stop) = (Arc::new(Mutex::new(State::default())), Arc::new(AtomicBool::new(false)));
        let (shared, stopped) = (state.clone(), stop.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                if let Ok(stream) = stream {
                    serve(stream, &shared);
                }
            }
        });
        TestServer { address, state, stop }
    }

    pub(crate) fn address(&self) -> String {
        format!("http://{}", self.address)
    }

    pub(crate) fn requests(&self) -> usize {
        self.state.lock().unwrap().requests
    }

    pub(crate) fn file(&self, album: &str, name: &str) -> Option<Vec<u8>> {
        Some(self.state.lock().unwrap().albums.get(album)?.get(name)?.bytes.clone())
    }

    pub(crate) fn answer_next(&self, status: u16, body: &str) {
        self.state.lock().unwrap().next = Some((status, None, body.to_string()));
    }

    pub(crate) fn redirect_next(&self, status: u16, to: &str) {
        self.state.lock().unwrap().next = Some((status, Some(to.to_string()), String::new()));
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address); // wakes the accept
    }
}

fn serve(mut stream: TcpStream, state: &Mutex<State>) {
    let Some(request) = read(&stream) else { return };
    let mut state = state.lock().unwrap();
    state.requests += 1;
    let (status, location, body) = state.next.take().unwrap_or_else(|| {
        let (status, body) = answer(&mut state, &request);
        (status, None, body.to_string())
    });
    let location = location.map(|to| format!("location: {to}\r\n")).unwrap_or_default();
    let _ = write!(
        stream,
        "HTTP/1.1 {status} x\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{location}connection: close\r\n\r\n{body}",
        body.len()
    );
}

fn read(stream: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next()?.to_string(), parts.next()?.to_string());
    let (mut length, mut keyed) = (0, false);
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).ok()?;
        let Some((name, value)) = header.trim_end().split_once(':') else { break };
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = value.trim().parse().ok()?,
            "authorization" => keyed = value.trim() == format!("Bearer {KEY}"),
            _ => {}
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    let url = reqwest::Url::parse(&format!("http://x{target}")).ok()?;
    let path = url.path_segments()?.map(decoded).collect();
    Some(Request { method, path, query: url.query_pairs().into_owned().collect(), keyed, body })
}

/// A percent-encoded path segment, decoded.
fn decoded(segment: &str) -> String {
    let (bytes, mut out, mut i) = (segment.as_bytes(), Vec::new(), 0);
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%').then(|| u8::from_str_radix(segment.get(i + 1..i + 3)?, 16).ok()).flatten();
        out.push(escaped.unwrap_or(bytes[i]));
        i += if escaped.is_some() { 3 } else { 1 };
    }
    String::from_utf8(out).unwrap()
}

fn failed(status: u16, detail: &str) -> Answer {
    (status, serde_json::json!({ "detail": detail }))
}

fn answer(state: &mut State, r: &Request) -> Answer {
    let path: Vec<&str> = r.path.iter().map(String::as_str).collect();
    match (r.method.as_str(), path.as_slice()) {
        ("GET", ["api", "ui", "info"]) => {
            return (200, serde_json::json!({"name": "ChairFrame-Server", "version": "0.1.0", "features": ["sizes", "shape", "title"]}))
        }
        ("GET", ["api", "ui", "devices"]) => {
            let eo1 = serde_json::json!({"id": "eo1", "name": "EO1", "type": "eo1", "screen": null, "width": 1080, "height": 1920, "display": "colour"});
            return (200, serde_json::json!({ "devices": [eo1] }));
        }
        _ if !r.keyed => return failed(401, "wrong or missing key"),
        ("GET", ["api", "albums"]) => {
            let albums: Vec<_> = state.albums.keys().map(|a| serde_json::json!({"name": a, "occasion": null})).collect();
            return (200, serde_json::json!({"albums": albums, "only": null}));
        }
        ("POST", ["api", "albums"]) => {
            let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
            let name = body["name"].as_str().unwrap();
            if !name_ok(name, 60) {
                return failed(422, "the album's name");
            }
            return match album_of(state, name) {
                Some(there) => (200, serde_json::json!({"name": there, "new": false})),
                None => {
                    state.albums.insert(name.to_string(), BTreeMap::new());
                    (201, serde_json::json!({"name": name, "new": true}))
                }
            };
        }
        _ => {}
    }
    let ["api", "albums", album, "photos", name @ ..] = path.as_slice() else { return failed(404, "Not Found") };
    let Some(album) = album_of(state, album) else { return failed(404, "no such album: create it first") };
    let files = state.albums.get_mut(&album).unwrap();
    match (r.method.as_str(), name) {
        ("GET", []) => {
            let photos: Vec<_> = files.iter().map(|(name, f)| view(&album, name, f)).collect();
            (200, serde_json::json!({ "photos": photos }))
        }
        ("PUT", [name]) => {
            if !name_ok(name, 180) || !name.to_lowercase().ends_with(".jpg") {
                return failed(422, "the file's name");
            }
            if r.query.get("shape").is_some_and(|s| s.parse::<super::shape::Shape>().is_err()) {
                return failed(422, "shape: two whole numbers from 1 to 100 that are not equal, such as 9x16");
            }
            if r.query.get("title").is_some_and(|t| t.chars().count() > 200 || t.contains(char::is_control)) {
                return failed(422, "title: at most 200 characters, all printable");
            }
            if r.body.is_empty() {
                return failed(422, "the body is empty: send the file itself");
            }
            let file = File { bytes: r.body.clone(), shape: r.query.get("shape").cloned(), title: r.query.get("title").cloned() };
            let unchanged = files.get(*name).is_some_and(|f| f.bytes == file.bytes);
            let mut answer = view(&album, name, &file);
            answer["unchanged"] = unchanged.into();
            files.insert(name.to_string(), file);
            (if unchanged { 200 } else { 201 }, answer)
        }
        ("DELETE", [name]) => (200, serde_json::json!({"deleted": files.remove(*name).is_some()})),
        _ => failed(405, "Method Not Allowed"),
    }
}

/// The server's rule for a name of at most `most` characters.
fn name_ok(name: &str, most: usize) -> bool {
    let forbidden = |c: char| c.is_control() || "/\\:*?\"<>|".contains(c);
    (1..=most).contains(&name.chars().count()) && name.len() <= 230 && !name.starts_with(['.', '~']) && !name.contains(forbidden)
}

/// The album of this name, whatever its case.
fn album_of(state: &State, name: &str) -> Option<String> {
    state.albums.keys().find(|a| a.to_lowercase() == name.to_lowercase()).cloned()
}

fn view(album: &str, name: &str, f: &File) -> serde_json::Value {
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    let sha256: String = Sha256::digest(&f.bytes).iter().map(|b| format!("{b:02x}")).collect();
    serde_json::json!({
        "id": "x", "album": album, "name": name, "title": f.title.as_deref().unwrap_or(stem), "own_title": f.title,
        "shape": f.shape, "size": f.bytes.len(), "sha256": sha256, "status": "waiting", "detail": null,
        "kind": "picture", "orientation": "portrait", "preview": null, "frames": [{"id": "eo1", "name": "EO1"}],
    })
}

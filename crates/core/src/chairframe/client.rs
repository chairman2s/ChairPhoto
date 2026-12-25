//! The network half of ChairFrame: the devices, the albums, and the files ChairPhoto sent.
//!
//! **Privacy** (AGENTS.md "Privacy and originals"). A [`Client`] talks only to the address
//! the user typed in the module's preferences: it follows no redirect and uses no proxy, so a
//! photo cannot end up anywhere else. A photo leaves only through [`Client::put_photo`].
//!
//! Every call is **blocking** (it waits on the core runtime): run it on a worker.

use super::shape::Shape;
use reqwest::header::{HeaderValue, AUTHORIZATION};
use reqwest::{Method, RequestBuilder, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fmt;
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a call without a file may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
/// How long one upload may take: a few MB over the house's Wi-Fi, and the server's look at it.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// The most of the server's own words to show, in characters.
const MAX_DETAIL: usize = 300;

/// Why the server did not do it, in words for the user ([`fmt::Display`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The address in Preferences is empty or not an `http(s)://` address.
    Address,
    /// The key in Preferences is empty, or the server says it is wrong.
    Key,
    /// The server has no `NOTIFY_KEY`, so it takes no uploads.
    NoKeyOnServer,
    /// Nothing answered, or the connection broke.
    Unreachable(String),
    /// 404: no such album (or a server without this call).
    NotFound(String),
    /// 413 or 422: the server will not take this name, shape, title or file.
    Refused(String),
    /// 507: the server's disk is nearly full.
    Full,
    /// Any other answer, or one that could not be read.
    Unexpected(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Address => write!(f, "Set the ChairFrame server's address in Preferences, for example http://192.168.1.13:8090."),
            Error::Key => write!(f, "The ChairFrame server did not accept the key. Check it in Preferences."),
            Error::NoKeyOnServer => write!(f, "The ChairFrame server takes no uploads: it has no NOTIFY_KEY set."),
            Error::Unreachable(why) => write!(f, "The ChairFrame server does not answer: {why}"),
            Error::NotFound(why) => write!(f, "The ChairFrame server did not find it: {why}"),
            Error::Refused(why) => write!(f, "The ChairFrame server refused it: {why}"),
            Error::Full => write!(f, "The ChairFrame server's disk is nearly full."),
            Error::Unexpected(why) => write!(f, "The ChairFrame server gave an unexpected answer: {why}"),
        }
    }
}

impl std::error::Error for Error {}

/// What this server can do (`GET /api/ui/info`). An older server has none of it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Features {
    /// Every device reports its size.
    pub sizes: bool,
    /// An upload can be for one shape of frame.
    pub shape: bool,
    /// An upload can have a title other than its file name.
    pub title: bool,
}

/// A frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
    /// Its screen in pixels, `None` when the server does not know it.
    pub size: Option<(u32, u32)>,
    /// How the server is told it hangs: it plays only files of this orientation there.
    pub portrait: Option<bool>,
    pub eink: bool,
}

impl Device {
    /// The screen to offer a shape for. `None` when its size is unknown, and when it
    /// contradicts the orientation set on the server, which then plays no file of the
    /// screen's own shape there.
    pub fn screen(&self) -> Option<(u32, u32)> {
        self.size.filter(|&(w, h)| self.portrait.is_none_or(|portrait| portrait == (h > w)))
    }
}

/// A file ChairPhoto (or another program or phone) sent, as the server has it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Photo {
    /// The album and the name it is kept under: record these, not the ones asked for. The
    /// server finds an album whatever its case, and tidies spaces in a name.
    pub album: String,
    pub name: String,
    /// Of the file as it was sent.
    pub sha256: String,
    /// `waiting`, `ready` or `rejected`.
    pub status: String,
    /// Why it was rejected.
    #[serde(default)]
    pub detail: Option<String>,
    /// The shape it was sent for, as `9x16`.
    #[serde(default)]
    pub shape: Option<String>,
    /// The title it was sent with. (`title` in the answer is what the frames show.)
    #[serde(default)]
    pub own_title: Option<String>,
    /// The frames that can play it. Empty in a list ([`Client::photos`]) while the file is
    /// still `waiting`, which does not mean that it plays nowhere.
    #[serde(default)]
    pub frames: Vec<FrameRef>,
    /// Exactly this file was there already.
    #[serde(default)]
    pub unchanged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct FrameRef {
    pub id: String,
    pub name: String,
}

/// A connection to the server at one address, with one key.
pub struct Client {
    base: Url,
    key: Option<HeaderValue>,
    http: reqwest::Client,
}

impl Client {
    /// `address` and `key` as the user typed them. The devices and albums can be read without
    /// a key; everything about photos needs one and answers [`Error::Key`] without it.
    pub fn new(address: &str, key: &str) -> Result<Client, Error> {
        let base = Url::parse(address.trim()).map_err(|_| Error::Address)?;
        if !matches!(base.scheme(), "http" | "https") || base.host_str().is_none() {
            return Err(Error::Address);
        }
        // They would be sent as a second `Authorization`, and the key would not be read.
        if !base.username().is_empty() || base.password().is_some() {
            return Err(Error::Address);
        }
        let key = match key.trim() {
            "" => None,
            key => {
                let mut value = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| Error::Key)?;
                value.set_sensitive(true);
                Some(value)
            }
        };
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|e| Error::Unexpected(e.to_string()))?;
        Ok(Client { base, key, http })
    }

    /// What the server can do. An older one, which does not know the question, can do nothing
    /// of it; any other failure is an error, never "no features".
    pub fn features(&self) -> Result<Features, Error> {
        #[derive(Deserialize)]
        struct Info {
            features: Vec<String>,
        }
        match self.call::<Info>(self.request(Method::GET, &["api", "ui", "info"])) {
            Ok(info) => {
                let has = |name: &str| info.features.iter().any(|f| f == name);
                Ok(Features { sizes: has("sizes"), shape: has("shape"), title: has("title") })
            }
            Err(Error::NotFound(_)) => Ok(Features::default()),
            Err(e) => Err(e),
        }
    }

    /// The house's frames.
    pub fn devices(&self) -> Result<Vec<Device>, Error> {
        #[derive(Deserialize)]
        struct Answer {
            devices: Vec<Raw>,
        }
        #[derive(Deserialize)]
        struct Raw {
            id: String,
            name: String,
            #[serde(default, rename = "type")]
            kind: String,
            screen: Option<String>,
            width: Option<u32>,
            height: Option<u32>,
            display: Option<String>,
            orientation: Option<String>,
        }
        let answer: Answer = self.call(self.request(Method::GET, &["api", "ui", "devices"]))?;
        Ok(answer
            .devices
            .into_iter()
            .map(|d| {
                let reported = d.width.zip(d.height);
                // A server without `sizes`: what the frame last reported, else the EO1's own
                // size, which it never reports.
                let screen = || {
                    let (w, h) = d.screen.as_deref()?.split_once('x')?;
                    Some((w.parse().ok()?, h.parse().ok()?))
                };
                let usual = || (d.kind == "eo1").then_some((1080, 1920));
                Device {
                    size: reported.or_else(screen).or_else(usual).filter(|&(w, h)| w > 0 && h > 0),
                    portrait: match d.orientation.as_deref() {
                        Some("portrait") => Some(true),
                        Some("landscape") => Some(false),
                        _ => None,
                    },
                    eink: d.display.as_deref() == Some("eink") || d.kind == "eink",
                    id: d.id,
                    name: d.name,
                }
            })
            .collect())
    }

    /// The names of the server's albums, also the ones from its own library folder.
    pub fn albums(&self) -> Result<Vec<String>, Error> {
        #[derive(Deserialize)]
        struct Answer {
            albums: Vec<Album>,
        }
        #[derive(Deserialize)]
        struct Album {
            name: String,
        }
        let answer: Answer = self.call(self.keyed(Method::GET, &["api", "albums"])?)?;
        Ok(answer.albums.into_iter().map(|a| a.name).collect())
    }

    /// Make an album, or find the one of this name. Answers the name the server uses.
    pub fn create_album(&self, name: &str) -> Result<String, Error> {
        #[derive(Deserialize)]
        struct Answer {
            name: String,
        }
        let request = self.keyed(Method::POST, &["api", "albums"])?;
        self.call::<Answer>(request.json(&serde_json::json!({ "name": name }))).map(|a| a.name)
    }

    /// Everything that was sent to an album. Not the files of the server's own library.
    pub fn photos(&self, album: &str) -> Result<Vec<Photo>, Error> {
        #[derive(Deserialize)]
        struct Answer {
            photos: Vec<Photo>,
        }
        self.call::<Answer>(self.keyed(Method::GET, &["api", "albums", album, "photos"])?).map(|a| a.photos)
    }

    /// Send a file, **replacing** the one sent under this name before: compare that one's
    /// `sha256` first ([`Client::photos`]). `shape` and `title` say everything about the
    /// file: without them it has none. Pass them only to a server with those [`Features`];
    /// an older one ignores them.
    pub fn put_photo(
        &self,
        album: &str,
        name: &str,
        jpeg: Vec<u8>,
        shape: Option<Shape>,
        title: Option<&str>,
    ) -> Result<Photo, Error> {
        let sent = hex(&Sha256::digest(&jpeg));
        let mut request = self.keyed(Method::PUT, &["api", "albums", album, "photos", name])?;
        if let Some(shape) = shape {
            request = request.query(&[("shape", shape.to_string())]);
        }
        if let Some(title) = title {
            request = request.query(&[("title", title)]);
        }
        let photo: Photo = self.call(request.timeout(UPLOAD_TIMEOUT).body(jpeg))?;
        if photo.sha256 != sent {
            return Err(Error::Unexpected("the file it has is not the one that was sent".into()));
        }
        Ok(photo)
    }

    /// Delete a file that was sent. `false` when it was not there. The server never deletes a
    /// file of its own library.
    pub fn delete_photo(&self, album: &str, name: &str) -> Result<bool, Error> {
        #[derive(Deserialize)]
        struct Answer {
            deleted: bool,
        }
        self.call::<Answer>(self.keyed(Method::DELETE, &["api", "albums", album, "photos", name])?).map(|a| a.deleted)
    }

    /// A request to the path of these segments, each encoded whole (a `/` or `%` in an album's
    /// name stays in that name), under the address the user typed.
    fn request(&self, method: Method, path: &[&str]) -> RequestBuilder {
        let mut url = self.base.clone();
        url.set_query(None);
        url.set_fragment(None);
        if let Ok(mut segments) = url.path_segments_mut() {
            segments.pop_if_empty().extend(path);
        }
        self.http.request(method, url).timeout(CALL_TIMEOUT)
    }

    fn keyed(&self, method: Method, path: &[&str]) -> Result<RequestBuilder, Error> {
        // `Url` drops dot segments, and strips tabs and newlines, instead of encoding them,
        // which would address another call. The server takes no control character or `/` in
        // a name.
        if path.iter().any(|s| matches!(*s, "" | "." | "..") || s.contains(|c: char| c.is_control() || c == '/')) {
            return Err(Error::Refused("a name cannot be empty, \".\" or \"..\", or hold a / or a line break".into()));
        }
        let key = self.key.clone().ok_or(Error::Key)?;
        Ok(self.request(method, path).header(AUTHORIZATION, key))
    }

    fn call<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T, Error> {
        let key = self.key.as_ref().and_then(|k| k.to_str().ok()?.strip_prefix("Bearer ")).unwrap_or_default().to_string();
        crate::app::runtime().block_on(async move {
            let response = request.send().await.map_err(unreachable)?;
            let status = response.status();
            let body = response.bytes().await.map_err(unreachable)?;
            if status.is_success() {
                serde_json::from_slice(&body).map_err(|e| Error::Unexpected(e.to_string()))
            } else {
                Err(failure(status, &body, &key))
            }
        })
    }
}

/// `reqwest`'s own words end at "error sending request": the cause says why.
fn unreachable(e: reqwest::Error) -> Error {
    if e.is_timeout() {
        return Error::Unreachable("it took too long".into());
    }
    let e = e.without_url();
    let mut cause: &dyn std::error::Error = &e;
    while let Some(source) = cause.source() {
        cause = source;
    }
    Error::Unreachable(cause.to_string())
}

/// The error of this answer, without the `key`, should the server have repeated it.
fn failure(status: StatusCode, body: &[u8], key: &str) -> Error {
    let without_key = |text: &str| if key.is_empty() { text.to_string() } else { text.replace(key, "***") };
    // `{"detail": "in words"}`; a list instead when the request itself was malformed.
    let detail = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| Some(without_key(v.get("detail")?.as_str()?).chars().take(MAX_DETAIL).collect::<String>()))
        .unwrap_or_else(|| status.to_string());
    match status.as_u16() {
        401 => Error::Key,
        404 => Error::NotFound(detail),
        413 | 422 => Error::Refused(detail),
        503 if detail.contains("NOTIFY_KEY") => Error::NoKeyOnServer,
        507 => Error::Full,
        _ => Error::Unexpected(format!("{status}: {detail}")),
    }
}

/// Lowercase hex, as the server writes a checksum.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::super::test_server::{TestServer, KEY};
    use super::*;

    fn connect(server: &TestServer) -> Client {
        Client::new(&server.address(), KEY).unwrap()
    }

    fn shape(text: &str) -> Shape {
        text.parse().unwrap()
    }

    #[test]
    fn an_address_is_an_http_address() {
        for good in ["http://192.168.1.13:8090", " https://frames.lan/ ", "http://host/under/a/path/"] {
            assert!(Client::new(good, "").is_ok(), "{good}");
        }
        for bad in ["", "192.168.1.13:8090", "ftp://x", "http://", "file:///etc", "http://user:pw@host", "http://user@host"] {
            assert_eq!(Client::new(bad, "k").err(), Some(Error::Address), "{bad}");
        }
        assert_eq!(Client::new("http://x", "a\nb").err(), Some(Error::Key), "no header can hold it");
    }

    #[test]
    fn a_server_says_what_it_can_do_and_an_older_one_can_do_nothing() {
        let server = TestServer::start();
        assert_eq!(connect(&server).features(), Ok(Features { sizes: true, shape: true, title: true }));
        server.answer_next(404, r#"{"detail": "Not Found"}"#);
        assert_eq!(connect(&server).features(), Ok(Features::default()));
        server.answer_next(500, "oops");
        assert!(matches!(connect(&server).features(), Err(Error::Unexpected(_))), "a broken server is not an old one");
    }

    #[test]
    fn devices_have_their_size_from_whatever_the_server_knows() {
        let server = TestServer::start();
        server.answer_next(
            200,
            r#"{"devices": [
                {"id": "a", "name": "New server", "type": "lcd", "screen": "1x2", "width": 1280, "height": 800, "display": "colour"},
                {"id": "b", "name": "Paper", "type": "eink", "screen": "1200x1600", "width": 1200, "height": 1600, "display": "eink"},
                {"id": "c", "name": "Old server", "type": "lcd", "screen": "1920x1200"},
                {"id": "d", "name": "Old EO1", "type": "eo1", "screen": null},
                {"id": "e", "name": "Never seen", "type": "lcd", "screen": null, "width": null, "height": null}
            ], "types": [], "server_time": 1.0}"#,
        );
        let got: Vec<_> = connect(&server).devices().unwrap().into_iter().map(|d| (d.id, d.size, d.eink)).collect();
        assert_eq!(
            got,
            [
                ("a".to_string(), Some((1280, 800)), false),
                ("b".to_string(), Some((1200, 1600)), true),
                ("c".to_string(), Some((1920, 1200)), false),
                ("d".to_string(), Some((1080, 1920)), false),
                ("e".to_string(), None, false),
            ]
        );
    }

    #[test]
    fn a_photo_is_sent_listed_replaced_and_deleted() {
        let server = TestServer::start();
        let client = connect(&server);
        assert_eq!(client.create_album("Hytta 100% på/ved sjøen?"), Err(Error::Refused("the album's name".into())));
        assert_eq!(client.create_album("Hytta 100% på sjøen"), Ok("Hytta 100% på sjøen".into()));
        assert_eq!(client.create_album("hytta 100% på sjøen"), Ok("Hytta 100% på sjøen".into()), "found, whatever its case");
        assert_eq!(client.albums(), Ok(vec!["Hytta 100% på sjøen".into()]));

        let (album, name) = ("hytta 100% på sjøen", "Sol & måne #1 + 2 (9x16).jpg");
        let sent = client.put_photo(album, name, b"one".to_vec(), Some(shape("9x16")), Some("Sol & måne #1 + 2")).unwrap();
        assert_eq!((sent.album.as_str(), sent.name.as_str()), ("Hytta 100% på sjøen", name));
        assert_eq!((sent.shape.as_deref(), sent.own_title.as_deref()), (Some("9x16"), Some("Sol & måne #1 + 2")));
        assert_eq!(sent.sha256, hex(&Sha256::digest(b"one")));
        assert!(!sent.unchanged);
        assert_eq!(server.file("Hytta 100% på sjøen", name).as_deref(), Some(&b"one"[..]));

        assert!(client.put_photo(album, name, b"one".to_vec(), None, None).unwrap().unchanged);
        let now = client.photos(album).unwrap();
        assert_eq!(now.len(), 1);
        assert_eq!((&now[0].shape, &now[0].own_title), (&None, &None), "a PUT says everything about the file");

        client.put_photo(album, name, b"two".to_vec(), None, None).unwrap();
        assert_eq!(server.file("Hytta 100% på sjøen", name).as_deref(), Some(&b"two"[..]));
        assert_eq!(client.delete_photo(album, name), Ok(true));
        assert_eq!(client.delete_photo(album, name), Ok(false));
        assert_eq!(client.photos(album), Ok(vec![]));
    }

    #[test]
    fn a_missing_album_is_not_made_by_a_typing_mistake() {
        let server = TestServer::start();
        let client = connect(&server);
        assert!(matches!(client.put_photo("Trisp", "a.jpg", b"x".to_vec(), None, None), Err(Error::NotFound(_))));
        assert!(matches!(client.photos("Trisp"), Err(Error::NotFound(_))));
        assert_eq!(client.albums(), Ok(vec![]));
    }

    #[test]
    fn without_the_right_key_nothing_is_sent() {
        let server = TestServer::start();
        let put = |c: &Client| c.put_photo("A", "a.jpg", b"x".to_vec(), None, None);
        let none = Client::new(&server.address(), " ").unwrap();
        assert_eq!(put(&none), Err(Error::Key));
        assert_eq!(server.requests(), 0, "refused before the network");
        assert!(none.devices().is_ok(), "the frames can be read without one");
        let wrong = Client::new(&server.address(), "wrong").unwrap();
        assert_eq!(put(&wrong), Err(Error::Key));
    }

    /// A name `Url` would drop from the path would address another call: `DELETE …/photos/..`.
    #[test]
    fn names_that_would_change_the_address_are_refused_before_the_network() {
        let server = TestServer::start();
        let client = connect(&server);
        // `Url` also strips tabs and newlines, before it looks for dots.
        for name in ["", ".", "..", ".\t.", "..\n", "\t", "a\tb.jpg", "a\u{0}.jpg", "a/b.jpg"] {
            assert!(matches!(client.delete_photo("A", name), Err(Error::Refused(_))), "{name:?}");
            assert!(matches!(client.photos(name), Err(Error::Refused(_))), "{name:?}");
        }
        assert_eq!(server.requests(), 0);
    }

    #[test]
    fn a_photo_is_not_sent_on_to_another_address() {
        let (server, elsewhere) = (TestServer::start(), TestServer::start());
        server.redirect_next(307, &format!("{}/api/albums/A/photos/a.jpg", elsewhere.address()));
        let answer = connect(&server).put_photo("A", "a.jpg", b"x".to_vec(), None, None);
        assert!(matches!(answer, Err(Error::Unexpected(_))), "{answer:?}");
        assert_eq!((server.requests(), elsewhere.requests()), (1, 0));
    }

    /// Runs itself again in a process of its own, whose environment names a proxy: set here,
    /// it would reach the other tests' clients.
    #[test]
    fn a_proxy_in_the_environment_gets_nothing() {
        const SERVER: &str = "CHAIRFRAME_TEST_SERVER";
        if let Ok(address) = std::env::var(SERVER) {
            Client::new(&address, KEY).unwrap().devices().unwrap();
            return;
        }
        let (server, proxy) = (TestServer::start(), TestServer::start());
        let module = module_path!().split_once("::").unwrap().1;
        let name = format!("{module}::a_proxy_in_the_environment_gets_nothing");
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--test-threads=1"])
            .env(SERVER, server.address())
            .envs(["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"].map(|v| (v, proxy.address())))
            .env_remove("no_proxy")
            .env_remove("NO_PROXY")
            .output()
            .unwrap();
        assert!(child.status.success(), "{}", String::from_utf8_lossy(&child.stdout));
        assert_eq!((server.requests(), proxy.requests()), (1, 0));
    }

    /// The server plays only files of a device's set orientation there, whatever it reports.
    #[test]
    fn a_screen_that_contradicts_its_orientation_is_offered_no_shape() {
        let server = TestServer::start();
        server.answer_next(
            200,
            r#"{"devices": [
                {"id": "a", "name": "A", "type": "lcd", "orientation": "landscape", "width": 1200, "height": 1920},
                {"id": "b", "name": "B", "type": "lcd", "orientation": "portrait", "width": 1200, "height": 1920},
                {"id": "c", "name": "C", "type": "lcd", "width": 1920, "height": 1200}
            ]}"#,
        );
        let screens: Vec<_> = connect(&server).devices().unwrap().iter().map(Device::screen).collect();
        assert_eq!(screens, [None, Some((1200, 1920)), Some((1920, 1200))]);
    }

    #[test]
    fn a_file_that_arrived_as_another_is_not_called_sent() {
        let server = TestServer::start();
        server.answer_next(201, r#"{"album": "A", "name": "a.jpg", "sha256": "00", "status": "waiting"}"#);
        let answer = connect(&server).put_photo("A", "a.jpg", b"x".to_vec(), None, None);
        assert!(matches!(answer, Err(Error::Unexpected(_))), "{answer:?}");
    }

    #[test]
    fn each_refusal_has_its_reason() {
        let server = TestServer::start();
        let client = connect(&server);
        let answered = |status, body: &str| {
            server.answer_next(status, body);
            client.put_photo("A", "a.jpg", b"x".to_vec(), None, None).unwrap_err()
        };
        assert_eq!(answered(422, r#"{"detail": "square: 1080×1080"}"#), Error::Refused("square: 1080×1080".into()));
        assert_eq!(answered(413, r#"{"detail": "too big"}"#), Error::Refused("too big".into()));
        assert_eq!(answered(422, r#"{"detail": [{"msg": "x"}]}"#), Error::Refused("422 Unprocessable Entity".into()));
        assert_eq!(answered(503, r#"{"detail": "this is off: set NOTIFY_KEY on the server"}"#), Error::NoKeyOnServer);
        assert!(matches!(answered(503, "a proxy's page"), Error::Unexpected(_)));
        assert_eq!(answered(422, &format!(r#"{{"detail": "{}"}}"#, "é".repeat(5000))), Error::Refused("é".repeat(300)));
        assert_eq!(answered(507, "{}"), Error::Full);
        assert_eq!(answered(422, &format!(r#"{{"detail": "got Bearer {KEY}"}}"#)), Error::Refused("got Bearer ***".into()));
        assert!(matches!(answered(200, "<html>"), Error::Unexpected(_)));
    }

    #[test]
    fn a_server_that_is_not_there_is_unreachable_and_the_key_stays_out_of_the_words() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let error = Client::new(&address, "s3cret").unwrap().albums().unwrap_err();
        assert!(matches!(error, Error::Unreachable(_)), "{error:?}");
        assert!(!format!("{error} {error:?}").contains("s3cret"));
    }
}

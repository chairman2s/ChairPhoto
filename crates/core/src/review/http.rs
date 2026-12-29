//! Reading one request and writing one answer: all of HTTP a review speaks.
//!
//! Hand-written, like LocalSend's register listener (docs/adr/0001): every feature of HTTP
//! that is not here cannot be used against the review. One request a connection
//! (`Connection: close`), `GET` and `POST` only, a body only with a `Content-Length` within
//! the limit, no chunked bodies, no percent-encoding: the review's own addresses are letters,
//! digits and `/._-`, and a target with anything else is not one of them.

use super::rules::{BODY_BYTES, HEAD_BYTES};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

/// A request, as far as a review reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: Method,
    /// The target before any `?`: only letters, digits and `/._-`.
    pub path: String,
    /// The `name=value` pairs after the `?`, of the same characters.
    pub query: Vec<(String, String)>,
    pub host: Option<String>,
    pub origin: Option<String>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn query(&self, name: &str) -> Option<&str> {
        self.query.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

/// Why no request was read. Each is answered with its status, or with nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bad {
    /// The connection ended or stalled: nothing to answer.
    Gone,
    Malformed,
    TooLarge,
    /// Not `GET` or `POST`.
    Method,
}

impl Bad {
    pub fn status(self) -> Option<u16> {
        match self {
            Bad::Gone => None,
            Bad::Malformed => Some(400),
            Bad::TooLarge => Some(413),
            Bad::Method => Some(405),
        }
    }
}

fn plain(text: &str) -> bool {
    text.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
}

/// Parse the first line and the headers (without the blank line that ends them). The
/// length of the body to read comes back with it.
pub fn parse_head(head: &[u8]) -> Result<(Request, usize), Bad> {
    let head = std::str::from_utf8(head).map_err(|_| Bad::Malformed)?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next().ok_or(Bad::Malformed)?.split(' ');
    let (method, target, version) = (first.next(), first.next(), first.next());
    if first.next().is_some() {
        return Err(Bad::Malformed);
    }
    let (Some(method), Some(target), Some("HTTP/1.1" | "HTTP/1.0")) = (method, target, version) else {
        return Err(Bad::Malformed);
    };
    let method = match method {
        "GET" => Method::Get,
        "POST" => Method::Post,
        _ => return Err(Bad::Method),
    };
    let (path, query_text) = target.split_once('?').unwrap_or((target, ""));
    if !path.starts_with('/') || !plain(path) || path.contains("..") || path.contains("//") {
        return Err(Bad::Malformed);
    }
    let mut query = Vec::new();
    for pair in query_text.split('&').filter(|p| !p.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if !plain(name) || !plain(value) || name.contains('/') || value.contains('/') {
            return Err(Bad::Malformed);
        }
        query.push((name.to_string(), value.to_string()));
    }
    let (mut host, mut origin, mut length) = (None, None, None);
    for line in lines {
        let (name, value) = line.split_once(':').ok_or(Bad::Malformed)?;
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "host" => host = Some(value.to_string()),
            "origin" => origin = Some(value.to_string()),
            "content-length" => {
                // Twice, or not a plain number: which body would it be?
                if length.is_some() || value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(Bad::Malformed);
                }
                length = Some(value.parse::<usize>().map_err(|_| Bad::TooLarge)?);
            }
            "transfer-encoding" => return Err(Bad::Malformed),
            _ => {}
        }
    }
    let length = length.unwrap_or(0);
    if length > BODY_BYTES {
        return Err(Bad::TooLarge);
    }
    if method == Method::Get && length != 0 {
        return Err(Bad::Malformed);
    }
    Ok((Request { method, path: path.to_string(), query, host, origin, body: Vec::new() }, length))
}

/// Read one request. The caller bounds the time.
pub async fn read<S: AsyncReadExt + Unpin>(stream: &mut S) -> Result<Request, Bad> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let end = loop {
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        if buf.len() > HEAD_BYTES {
            return Err(Bad::TooLarge);
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return Err(Bad::Gone),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    if end > HEAD_BYTES {
        return Err(Bad::TooLarge);
    }
    let (mut request, length) = parse_head(&buf[..end])?;
    let mut body = buf.split_off(end + 4);
    if body.len() > length {
        // More than it announced: a second request on a connection that carries one.
        return Err(Bad::Malformed);
    }
    while body.len() < length {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return Err(Bad::Gone),
            Ok(n) if body.len() + n > length => return Err(Bad::Malformed),
            Ok(n) => body.extend_from_slice(&chunk[..n]),
        }
    }
    request.body = body;
    Ok(request)
}

/// An answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: std::sync::Arc<Vec<u8>>,
}

pub const HTML: &str = "text/html; charset=utf-8";
pub const JSON: &str = "application/json; charset=utf-8";
pub const JPEG: &str = "image/jpeg";
pub const PNG: &str = "image/png";

impl Response {
    pub fn new(status: u16, content_type: &'static str, body: Vec<u8>) -> Response {
        Response { status, content_type, body: std::sync::Arc::new(body) }
    }

    /// A status and nothing else: what every address that is not a review's gets.
    pub fn empty(status: u16) -> Response {
        Response::new(status, "text/plain; charset=utf-8", Vec::new())
    }

    pub fn json(status: u16, value: &impl serde::Serialize) -> Response {
        Response::new(status, JSON, serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec()))
    }

    /// `{"error": words}`.
    pub fn error(status: u16, words: &str) -> Response {
        Response::json(status, &serde_json::json!({ "error": words }))
    }

    /// The whole answer as bytes. Every answer forbids caching (a phone keeps nothing of the
    /// review on its disk), framing and sniffing, sends no referrer, and allows the page
    /// only itself: no script, style, image or request from anywhere else.
    pub fn bytes(&self) -> Vec<u8> {
        let reason = match self.status {
            200 => "OK",
            204 => "No Content",
            400 => "Bad Request",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            410 => "Gone",
            413 => "Payload Too Large",
            429 => "Too Many Requests",
            _ => "Error",
        };
        let mut out = format!(
            "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\
             X-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\
             Content-Security-Policy: default-src 'none'; img-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n\r\n",
            self.status,
            self.content_type,
            self.body.len()
        )
        .into_bytes();
        out.extend_from_slice(&self.body);
        out
    }

    pub async fn write<S: AsyncWriteExt + Unpin>(&self, stream: &mut S) -> std::io::Result<()> {
        stream.write_all(&self.bytes()).await?;
        stream.shutdown().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(text: &str) -> Result<(Request, usize), Bad> {
        parse_head(text.as_bytes())
    }

    #[test]
    fn a_plain_get_and_post_are_read() {
        let (r, len) = head("GET /r/abc/state?key=k1&since=4 HTTP/1.1\r\nHost: 192.168.1.2:4000\r\nOrigin: http://192.168.1.2:4000").unwrap();
        assert_eq!((r.method, r.path.as_str(), len), (Method::Get, "/r/abc/state", 0));
        assert_eq!((r.query("key"), r.query("since"), r.query("nope")), (Some("k1"), Some("4"), None));
        assert_eq!((r.host.as_deref(), r.origin.as_deref()), (Some("192.168.1.2:4000"), Some("http://192.168.1.2:4000")));
        let (r, len) = head("POST /r/abc/act HTTP/1.1\r\ncontent-LENGTH: 12").unwrap();
        assert_eq!((r.method, len), (Method::Post, 12));
    }

    #[test]
    fn what_is_not_a_reviews_address_is_not_read() {
        for target in ["/../etc/passwd", "/r/..%2f..%2fetc", "/r/%2e%2e/x", "/a//b", "r/abc", "/r/abc/photo/1;x", "/r/a b", "/r/<script>", "/r/abc?key=../x", "/r/abc?a/b=1", "*", "http://example.com/", "/r/ü"] {
            assert_eq!(head(&format!("GET {target} HTTP/1.1")).unwrap_err(), Bad::Malformed, "{target}");
        }
    }

    #[test]
    fn only_get_and_post_and_only_http_one() {
        for method in ["PUT", "DELETE", "OPTIONS", "HEAD", "CONNECT", "TRACE", "get"] {
            assert_eq!(head(&format!("{method} / HTTP/1.1")).unwrap_err(), Bad::Method, "{method}");
        }
        assert_eq!(head("GET / HTTP/2").unwrap_err(), Bad::Malformed);
        assert_eq!(head("GET /").unwrap_err(), Bad::Malformed);
        assert_eq!(head("GET / HTTP/1.1 extra").unwrap_err(), Bad::Malformed);
        assert_eq!(head("").unwrap_err(), Bad::Malformed);
        assert_eq!(parse_head(&[0xFF, 0xFE]).unwrap_err(), Bad::Malformed);
    }

    #[test]
    fn a_body_is_announced_once_and_small() {
        assert_eq!(head(&format!("POST /x HTTP/1.1\r\nContent-Length: {}", BODY_BYTES)).unwrap().1, BODY_BYTES);
        assert_eq!(head(&format!("POST /x HTTP/1.1\r\nContent-Length: {}", BODY_BYTES + 1)).unwrap_err(), Bad::TooLarge);
        assert_eq!(head("POST /x HTTP/1.1\r\nContent-Length: 99999999999999999999999").unwrap_err(), Bad::TooLarge);
        assert_eq!(head("POST /x HTTP/1.1\r\nContent-Length: 4\r\nContent-Length: 4").unwrap_err(), Bad::Malformed);
        assert_eq!(head("POST /x HTTP/1.1\r\nContent-Length: -1").unwrap_err(), Bad::Malformed);
        assert_eq!(head("POST /x HTTP/1.1\r\nContent-Length: 4, 4").unwrap_err(), Bad::Malformed);
        assert_eq!(head("POST /x HTTP/1.1\r\nTransfer-Encoding: chunked").unwrap_err(), Bad::Malformed);
        assert_eq!(head("GET /x HTTP/1.1\r\nContent-Length: 4").unwrap_err(), Bad::Malformed);
        assert_eq!(head("GET /x HTTP/1.1\r\nno colon here").unwrap_err(), Bad::Malformed);
    }

    #[tokio::test]
    async fn a_request_is_read_whole_and_no_further() {
        let mut ok: &[u8] = b"POST /x HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello";
        assert_eq!(read(&mut ok).await.unwrap().body, b"hello");
        let mut more: &[u8] = b"POST /x HTTP/1.1\r\nContent-Length: 5\r\n\r\nhelloGET / HTTP/1.1\r\n\r\n";
        assert_eq!(read(&mut more).await.unwrap_err(), Bad::Malformed, "a second request smuggled behind the first");
        let mut short: &[u8] = b"POST /x HTTP/1.1\r\nContent-Length: 5\r\n\r\nhel";
        assert_eq!(read(&mut short).await.unwrap_err(), Bad::Gone);
        let mut endless: &[u8] = &[b'a'; HEAD_BYTES * 2];
        assert_eq!(read(&mut endless).await.unwrap_err(), Bad::TooLarge);
        let mut nothing: &[u8] = b"";
        assert_eq!(read(&mut nothing).await.unwrap_err(), Bad::Gone);
    }

    #[test]
    fn every_answer_closes_and_allows_nothing_from_elsewhere() {
        let text = String::from_utf8(Response::error(403, "no").bytes()).unwrap();
        assert!(text.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{text}");
        for needed in ["Connection: close", "Cache-Control: no-store", "X-Content-Type-Options: nosniff", "default-src 'none'", "frame-ancestors 'none'", "Referrer-Policy: no-referrer", "Content-Length: 14"] {
            assert!(text.contains(needed), "{needed} in {text}");
        }
        assert!(text.ends_with("\r\n\r\n{\"error\":\"no\"}"));
        assert_eq!(Response::empty(404).body.len(), 0);
    }
}

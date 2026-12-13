//! The module's one network call: `POST <server>/api/ui/rescan`, which tells eo1bian-server to
//! read its library now rather than at its next 5-minute rescan.
//!
//! **Privacy** (AGENTS.md: nothing leaves the machine by default). It runs only when the user
//! has set a server address in the module's preferences, carries no body and no photo data,
//! and goes only to that address. The photos themselves reach the server as files the user's
//! own share holds.

use std::time::Duration;

/// How long the rescan call may take before it is given up (it is a courtesy: the server
/// rescans on its own within 5 minutes anyway).
pub const TIMEOUT: Duration = Duration::from_secs(5);

/// The rescan URL for a server address as the user typed it (`http://192.168.1.13:8090`,
/// with or without a trailing `/`). `None` when it is not an `http(s)://` address.
pub fn rescan_url(server: &str) -> Option<String> {
    let s = server.trim().trim_end_matches('/');
    let rest = s.strip_prefix("http://").or_else(|| s.strip_prefix("https://"))?;
    if rest.is_empty() || rest.contains(char::is_whitespace) {
        return None;
    }
    Some(format!("{s}/api/ui/rescan"))
}

/// Ask the server at `server` to rescan. Blocking: runs on the core runtime and waits, so
/// call it from a worker thread.
pub fn request_rescan(server: &str) -> Result<(), String> {
    let url = rescan_url(server).ok_or_else(|| format!("\"{server}\" is not an http:// address"))?;
    crate::app::runtime().block_on(async move {
        let client = reqwest::Client::builder().timeout(TIMEOUT).build().map_err(|e| e.to_string())?;
        let response = client.post(&url).send().await.map_err(|e| e.to_string())?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(format!("the server answered {}", response.status()))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_become_the_rescan_url() {
        assert_eq!(rescan_url("http://192.168.1.13:8090").as_deref(), Some("http://192.168.1.13:8090/api/ui/rescan"));
        assert_eq!(rescan_url(" https://eo1.lan/ ").as_deref(), Some("https://eo1.lan/api/ui/rescan"));
        assert_eq!(rescan_url("192.168.1.13:8090"), None, "no scheme");
        assert_eq!(rescan_url("ftp://x"), None);
        assert_eq!(rescan_url("http://"), None);
    }
}

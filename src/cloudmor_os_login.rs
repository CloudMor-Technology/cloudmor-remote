// CloudMor: deliver a workstation's OS-login (Windows) password at connect time
// via a one-time token, so the password never has to live in per-machine peer
// config on every computer an admin connects from.
//
// Flow:
//   1. The RMM server mints a single-use, short-lived token for the device and
//      appends it to the connect URL as `os_login_token` (the password itself
//      never rides in the URL).
//   2. When the connect URL/uni-link is handled here, we pull the token out and
//      stash it transiently in RAM, keyed by peer id. Nothing is written to disk.
//   3. When the session reaches the remote's login/lock screen, we redeem the
//      token exactly once over TLS for the real password, type it, and drop it.
//
// The token is consumed on first use and expires on a short TTL, so a stale or
// replayed entry is harmless.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

lazy_static::lazy_static! {
    static ref PENDING: Mutex<HashMap<String, (String, Instant)>> = Mutex::new(HashMap::new());
}

// Slightly longer than a normal connect-to-login-screen handshake, short enough
// that a token left unused never lingers. The server-side token TTL is the real
// security boundary; this is just housekeeping.
const TTL: Duration = Duration::from_secs(90);

/// Pull `os_login_token` out of a connect URL / uni-link and stash it against
/// the peer id. Safe to call on any string; a no-op when the param is absent.
pub fn stash_from_url(url: &str) {
    if let Some((id, token)) = parse_id_and_token(url) {
        let mut m = PENDING.lock().unwrap();
        purge(&mut m);
        m.insert(id, (token, Instant::now()));
    }
}

/// Take (and remove) a still-fresh token for this peer id, if any.
pub fn take(id: &str) -> Option<String> {
    let mut m = PENDING.lock().unwrap();
    purge(&mut m);
    m.remove(id).map(|(t, _)| t)
}

fn purge(m: &mut HashMap<String, (String, Instant)>) {
    let now = Instant::now();
    m.retain(|_, (_, at)| now.duration_since(*at) < TTL);
}

fn parse_id_and_token(url: &str) -> Option<(String, String)> {
    // Accept `scheme://authority/id?...`, `scheme://id?...`, and bare `id?...`.
    let after_scheme = url.splitn(2, "://").nth(1).unwrap_or(url);
    let (path, query) = after_scheme.split_once('?')?; // no query => no token
    let token = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("os_login_token="))
        .map(percent_decode)?;
    if token.is_empty() {
        return None;
    }
    // id is the last non-empty path segment (handles `connect/123` and `123`).
    let id = path
        .trim_end_matches('/')
        .rsplit('/')
        .find(|s| !s.is_empty())?
        .to_string();
    if id.is_empty() {
        return None;
    }
    Some((id, token))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Redeem a token for the OS-login password over TLS. Blocking; call off the UI
/// thread. Returns the password on success, `None` on any failure (the session
/// simply proceeds without auto-typing).
pub fn redeem(token: &str) -> Option<String> {
    let base = crate::ui_interface::get_api_server();
    if base.is_empty() {
        return None;
    }
    let url = format!("{}/api/v1/remote-os-login/redeem", base);
    let body = serde_json::json!({ "token": token }).to_string();
    match crate::post_request_sync(url, body, "Content-Type: application/json") {
        Ok(text) => {
            let v: serde_json::Value = serde_json::from_str(&text).ok()?;
            v.get("password")?.as_str().map(|s| s.to_string())
        }
        Err(e) => {
            hbb_common::log::warn!("os-login token redeem failed: {}", e);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_token_and_id_variants() {
        assert_eq!(
            parse_id_and_token("cloudmorremote://connect/294064193?password=plain&os_login_token=tok_abc"),
            Some(("294064193".to_string(), "tok_abc".to_string()))
        );
        assert_eq!(
            parse_id_and_token("cloudmorremote://294064193?os_login_token=tok_abc"),
            Some(("294064193".to_string(), "tok_abc".to_string()))
        );
        assert_eq!(
            parse_id_and_token("rustdesk://294064193?password=plain&os_login_token=a%2Fb%2Bc"),
            Some(("294064193".to_string(), "a/b+c".to_string()))
        );
    }

    #[test]
    fn no_token_is_none() {
        assert_eq!(parse_id_and_token("cloudmorremote://connect/294064193?password=plain"), None);
        assert_eq!(parse_id_and_token("cloudmorremote://294064193"), None);
        assert_eq!(parse_id_and_token("cloudmorremote://connect/294064193?os_login_token="), None);
    }

    #[test]
    fn stash_take_is_single_use() {
        stash_from_url("cloudmorremote://connect/55501?os_login_token=zzz");
        assert_eq!(take("55501"), Some("zzz".to_string()));
        assert_eq!(take("55501"), None);
    }
}

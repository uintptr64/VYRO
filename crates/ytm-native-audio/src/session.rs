//! Cookie and `SAPISIDHASH` handling for the signed-in path.
//!
//! Rules (matching `docs/ARCHITECTURE.md` §7 and `ytm-api`'s client):
//!
//! * The session is `ytm_api::Session`, held in memory only. It has no
//!   `Serialize`/`Display`, and its `Debug` is redacted. This crate never stores,
//!   logs or includes cookie values or derived `Authorization` values in errors.
//! * Cookies and `Authorization` are attached only to requests whose URL is HTTPS
//!   on an **exact** YouTube host (`music.youtube.com`, `www.youtube.com`,
//!   `accounts.youtube.com`). Media URLs (`*.googlevideo.com`) never receive
//!   credentials, even when signed in.
//! * The only exception is an explicit test-only loopback origin
//!   (`allow_insecure_loopback_tests`), used with synthetic sessions against a
//!   local fake server; production configuration always has it `false`.
//! * Redirects are not followed automatically; a cross-host redirect never
//!   carries credentials.

use std::time::{SystemTime, UNIX_EPOCH};

use ytm_api::Session;

/// Exact HTTPS hosts that may receive session cookies/authorization.
pub const YOUTUBE_COOKIE_HOSTS: [&str; 3] =
    ["music.youtube.com", "www.youtube.com", "accounts.youtube.com"];

const SAPISID: &str = "SAPISID";
const SAPISID_1P: &str = "__Secure-1PAPISID";
const SAPISID_3P: &str = "__Secure-3PAPISID";

/// Parses `(scheme, host, port)` from a URL without userinfo tricks.
pub fn parse_origin(url: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    if let Some(after) = authority.strip_prefix('[') {
        let (host, tail) = after.split_once(']')?;
        let port = match tail.strip_prefix(':') {
            Some(raw) => raw.parse().ok()?,
            None if tail.is_empty() => default_port,
            None => return None,
        };
        return Some((scheme, format!("[{host}]"), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && !host.contains(':') => {
            let port = port.parse().ok()?;
            Some((scheme, host.to_ascii_lowercase(), port))
        }
        Some(_) => None,
        None => Some((scheme, authority.to_ascii_lowercase(), default_port)),
    }
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// Whether `url` may receive session cookies and `Authorization`.
///
/// `api_base_url` + `allow_loopback` describe the configured origin; in test
/// mode only that exact loopback origin is allowed, never another host or port.
pub fn credentials_allowed(url: &str, api_base_url: &str, allow_loopback: bool) -> bool {
    let Some((scheme, host, port)) = parse_origin(url) else {
        return false;
    };
    if scheme == "https"
        && port == 443
        && YOUTUBE_COOKIE_HOSTS.contains(&host.as_str())
        && api_base_url.starts_with("https://")
    {
        return true;
    }
    if allow_loopback {
        if let Some((base_scheme, base_host, base_port)) = parse_origin(api_base_url) {
            if base_scheme == "http" && is_loopback(&base_host) {
                return scheme == "http" && host == base_host && port == base_port;
            }
        }
    }
    false
}

/// Value of a cookie by name from a `Cookie:` header (name match only).
pub fn cookie_value<'a>(cookie_header: &'a str, name: &str) -> Option<&'a str> {
    for part in cookie_header.split(';') {
        let part = part.trim();
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        if key.trim() == name {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

fn unix_timestamp_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Builds the `Authorization: SAPISIDHASH …` header value for `origin`.
///
/// Returns `None` when the session has no SAPISID-family cookie. The returned
/// value is a secret and is never logged.
pub fn authorization_header(session: &Session, origin: &str, timestamp: u64) -> Option<String> {
    let header = session.cookie_header();
    let mut parts = Vec::new();
    for (scheme, name) in
        [("SAPISIDHASH", SAPISID), ("SAPISID1PHASH", SAPISID_1P), ("SAPISID3PHASH", SAPISID_3P)]
    {
        if let Some(secret) = cookie_value(header, name) {
            let input = format!("{timestamp} {secret} {origin}");
            let digest =
                ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, input.as_bytes());
            parts.push(format!("{scheme} {timestamp}_{}", hex_lower(digest.as_ref())));
        }
    }
    if parts.is_empty() { None } else { Some(parts.join(" ")) }
}

/// Session headers for a request URL, if credentials are allowed there.
///
/// `origin` is the API origin used for `SAPISIDHASH` (`https://music.youtube.com`
/// or `https://www.youtube.com`). Nothing here is logged.
pub fn session_headers(
    url: &str,
    api_base_url: &str,
    allow_loopback: bool,
    session: &Session,
    origin: &str,
) -> Vec<(String, String)> {
    if !session.is_signed_in()
        || !session.account_context_valid()
        || !credentials_allowed(url, api_base_url, allow_loopback)
    {
        // An invalid page account context drops all session/account headers; never
        // fall back to sending X-Goog-AuthUser: 0 for it.
        return Vec::new();
    }
    let mut headers = Vec::new();
    let cookie = session.cookie_header().trim();
    if !cookie.is_empty() {
        headers.push(("Cookie".to_owned(), cookie.to_owned()));
    }
    if let Some(auth) = authorization_header(session, origin, unix_timestamp_secs()) {
        headers.push(("Authorization".to_owned(), auth));
    }
    headers.push(("X-Goog-AuthUser".to_owned(), session.auth_user().to_string()));
    if let Some(page_id) = session.page_id() {
        headers.push(("X-Goog-PageId".to_owned(), page_id.to_owned()));
    }
    if let Some(visitor) = session.visitor_data() {
        headers.push(("X-Goog-Visitor-Id".to_owned(), visitor.to_owned()));
    }
    headers.push(("X-Youtube-Bootstrap-Logged-In".to_owned(), "true".to_owned()));
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "SAPISID=super-secret-value-123; __Secure-3PSID=another-secret";

    #[test]
    fn cookies_only_go_to_exact_youtube_hosts_over_https() {
        let base = "https://www.youtube.com";
        assert!(credentials_allowed("https://www.youtube.com/youtubei/v1/player", base, false));
        assert!(credentials_allowed("https://music.youtube.com/youtubei/v1/player", base, false));
        assert!(!credentials_allowed("http://www.youtube.com/youtubei/v1/player", base, false));
        assert!(!credentials_allowed("https://evil.youtube.com/x", base, false));
        assert!(!credentials_allowed("https://music.youtube.com.evil.test/x", base, false));
        assert!(!credentials_allowed(
            "https://rr1---sn.googlevideo.com/videoplayback",
            base,
            false
        ));
        assert!(!credentials_allowed("https://www.youtube.com@evil.test/x", base, false));
        assert!(!credentials_allowed("http://127.0.0.1:9999/x", base, false));
        // Only the explicit test loopback origin, and only when enabled.
        let loop_base = "http://127.0.0.1:8123";
        assert!(!credentials_allowed("http://127.0.0.1:8123/x", loop_base, false));
        assert!(credentials_allowed("http://127.0.0.1:8123/x", loop_base, true));
        assert!(!credentials_allowed("http://127.0.0.1:8124/x", loop_base, true));
    }

    #[test]
    fn session_headers_are_absent_for_media_and_foreign_hosts() {
        let session = Session::from_cookie_header(SECRET).with_auth_user(1);
        let base = "https://www.youtube.com";
        let ok = session_headers(
            "https://music.youtube.com/youtubei/v1/player",
            base,
            false,
            &session,
            "https://music.youtube.com",
        );
        assert!(ok.iter().any(|(k, _)| k == "Cookie"));
        assert!(ok.iter().any(|(k, v)| k == "Authorization" && v.starts_with("SAPISIDHASH ")));
        assert!(ok.iter().all(|(_, v)| !v.contains("another-secret") || v.contains("SAPISID")));

        let media = session_headers(
            "https://rr1---sn.googlevideo.com/videoplayback",
            base,
            false,
            &session,
            "https://www.youtube.com",
        );
        assert!(media.is_empty());
    }

    #[test]
    fn brand_context_sends_auth_user_and_page_id_and_invalid_context_drops_headers() {
        let base = "https://www.youtube.com";
        let url = "https://music.youtube.com/youtubei/v1/player";
        let brand = Session::from_cookie_header(SECRET)
            .with_auth_user(2)
            .with_page_id("BRAND_PAGE")
            .with_visitor_data("visitor");
        let headers = session_headers(url, base, false, &brand, "https://music.youtube.com");
        assert!(headers.iter().any(|(k, v)| k == "X-Goog-AuthUser" && v == "2"));
        assert!(headers.iter().any(|(k, v)| k == "X-Goog-PageId" && v == "BRAND_PAGE"));
        assert!(headers.iter().any(|(k, v)| k == "X-Youtube-Bootstrap-Logged-In" && v == "true"));
        assert!(headers.iter().any(|(k, _)| k == "Cookie"));
        assert!(headers.iter().any(|(k, _)| k == "Authorization"));
        let invalid = brand.clone().with_account_context_valid(false);
        let headers = session_headers(url, base, false, &invalid, "https://music.youtube.com");
        assert!(headers.is_empty(), "invalid context must drop all account headers: {headers:?}");
        let media = session_headers(
            "https://rr1.googlevideo.com/videoplayback",
            base,
            false,
            &brand,
            "https://www.youtube.com",
        );
        assert!(media.is_empty());
    }

    #[test]
    fn authorization_hashes_all_present_sapisid_cookies() {
        let session = Session::from_cookie_header(
            "SAPISID=a; __Secure-1PAPISID=b; __Secure-3PAPISID=c; SID=d",
        );
        let auth = authorization_header(&session, "https://www.youtube.com", 1700000000).unwrap();
        assert!(auth.contains("SAPISIDHASH 1700000000_"));
        assert!(auth.contains("SAPISID1PHASH 1700000000_"));
        assert!(auth.contains("SAPISID3PHASH 1700000000_"));
        assert!(!auth.contains("SID="));
        // Debug of Session is redacted; our header helper never logs.
        let debug = format!("{session:?}");
        assert!(!debug.contains("SAPISID="));
    }
}

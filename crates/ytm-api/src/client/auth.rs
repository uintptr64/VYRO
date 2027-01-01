//! Session cookie/auth handling for the InnerTube client.
//!
//! The cookie header and the derived `Authorization` value are secrets. Nothing
//! in this module formats either into an error, a `Debug` implementation or a
//! log line.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::session::Session;

/// The `Origin` used by the YouTube Music web client and in `SAPISIDHASH`.
pub const ORIGIN: &str = "https://music.youtube.com";

/// Exact host allowlist for session credentials over HTTPS.
///
/// This is an exact list, not a suffix match: `evil.youtube.com` or
/// `music.youtube.com.example` is not allowed.
pub const COOKIE_HOST_ALLOWLIST: [&str; 3] =
    ["music.youtube.com", "www.youtube.com", "accounts.youtube.com"];

/// The cookie names used for the three `SAPISIDHASH`-family schemes.
const SAPISID: &str = "SAPISID";
const SAPISID_1P: &str = "__Secure-1PAPISID";
const SAPISID_3P: &str = "__Secure-3PAPISID";

/// Cookie value for `name` from a `Cookie:` header, if present and non-empty.
pub(crate) fn cookie_value<'a>(cookie_header: &'a str, name: &str) -> Option<&'a str> {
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

/// Parses a simple URL into `(scheme, host, port)`, without userinfo tricks.
///
/// Returns `None` for malformed URLs, non-http(s) schemes or URLs containing a
/// userinfo component. Host is lowercased.
pub(crate) fn parse_origin(url: &str) -> Option<(String, String, u16)> {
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
    // IPv6 literals in brackets, e.g. [::1]:8080.
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let (host, tail) = after_bracket.split_once(']')?;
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

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// Whether a request URL may receive session cookies and auth headers.
///
/// Production: HTTPS to an exact host in [`COOKIE_HOST_ALLOWLIST`]. Test mode:
/// only the exact configured loopback base origin, never another port or host.
pub(crate) fn credentials_allowed(url: &str, config: &crate::client::ClientConfig) -> bool {
    let Some((scheme, host, port)) = parse_origin(url) else {
        return false;
    };
    let Some((base_scheme, base_host, base_port)) = parse_origin(&config.base_url) else {
        return false;
    };

    if base_scheme == "https" && COOKIE_HOST_ALLOWLIST.contains(&base_host.as_str()) {
        return scheme == "https" && port == 443 && COOKIE_HOST_ALLOWLIST.contains(&host.as_str());
    }

    if config.allow_insecure_loopback_tests && base_scheme == "http" && is_loopback_host(&base_host)
    {
        return scheme == base_scheme && host == base_host && port == base_port;
    }

    false
}

/// Whether a history-report tracking URL may be contacted.
///
/// Production: HTTPS on port 443 at `youtube.com` or any of its subdomains.
/// Loopback tests: only the exact configured loopback base origin. This is
/// deliberately broader than the exact cookie host list for ordinary API calls
/// because YouTube's `videostatsPlaybackUrl` can live on another `*.youtube.com`
/// host (for example `s.youtube.com`), and narrower than any other host.
pub(crate) fn report_url_allowed(url: &str, config: &crate::client::ClientConfig) -> bool {
    let Some((scheme, host, port)) = parse_origin(url) else {
        return false;
    };
    let Some((base_scheme, base_host, base_port)) = parse_origin(&config.base_url) else {
        return false;
    };
    if config.allow_insecure_loopback_tests && base_scheme == "http" && is_loopback_host(&base_host)
    {
        return scheme == base_scheme && host == base_host && port == base_port;
    }
    scheme == "https" && port == 443 && (host == "youtube.com" || host.ends_with(".youtube.com"))
}

/// Whether session credentials may be attached to a request URL.
///
/// Ordinary requests keep the exact allowlist in [`credentials_allowed`]. A
/// history-report request may opt in to the `*.youtube.com` tracking host rule
/// through [`report_url_allowed`].
pub(crate) fn session_allowed(
    url: &str,
    config: &crate::client::ClientConfig,
    allow_youtube_subdomains: bool,
) -> bool {
    if credentials_allowed(url, config) {
        return true;
    }
    allow_youtube_subdomains && report_url_allowed(url, config)
}

/// A `SAPISIDHASH`-family authorization header value for `session` at `timestamp`.
///
/// Produces all three schemes that are present in the jar, in the order
/// `SAPISIDHASH`, `SAPISID1PHASH`, `SAPISID3PHASH`, separated by spaces.
/// Returns `None` when the session carries no SAPISID-family cookie.
pub(crate) fn authorization_header(session: &Session, timestamp: u64) -> Option<String> {
    let header = session.cookie_header();
    let mut parts = Vec::new();
    for (scheme, name) in
        [("SAPISIDHASH", SAPISID), ("SAPISID1PHASH", SAPISID_1P), ("SAPISID3PHASH", SAPISID_3P)]
    {
        if let Some(secret) = cookie_value(header, name) {
            let input = format!("{timestamp} {secret} {ORIGIN}");
            let digest =
                ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, input.as_bytes());
            parts.push(format!("{scheme} {timestamp}_{}", hex_lower(digest.as_ref())));
        }
    }
    if parts.is_empty() { None } else { Some(parts.join(" ")) }
}

/// Current Unix time in whole seconds.
pub(crate) fn unix_timestamp_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|duration| duration.as_secs()).unwrap_or(0)
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Accepted attributes of a `Set-Cookie` we care about.
struct ParsedSetCookie {
    name: String,
    value: String,
    delete: bool,
    domain_ok: bool,
}

fn parse_set_cookie(raw: &str, request_host: &str) -> Option<ParsedSetCookie> {
    let mut parts = raw.split(';');
    let pair = parts.next()?.trim();
    let (name, value) = pair.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let value = value.trim().to_owned();
    let mut delete = value.is_empty();
    let mut domain_ok = true;
    for attr in parts {
        let attr = attr.trim();
        let Some((key, val)) = attr.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let val = val.trim();
        match key.as_str() {
            "max-age" => {
                if let Ok(seconds) = val.parse::<i64>()
                    && seconds <= 0
                {
                    delete = true;
                }
            }
            "domain" => {
                let domain = val.trim_start_matches('.').to_ascii_lowercase();
                // Only YouTube domains are absorbed. Host-only cookies (no Domain)
                // are accepted because the request itself was to an allowed host.
                let host_ok = domain == request_host.to_ascii_lowercase()
                    || domain == "youtube.com"
                    || domain == "music.youtube.com"
                    || domain == "www.youtube.com"
                    || domain == "accounts.youtube.com";
                domain_ok = host_ok;
            }
            _ => {}
        }
    }
    Some(ParsedSetCookie { name: name.to_owned(), value, delete, domain_ok })
}

/// Merges response `Set-Cookie` values into the current cookie header.
///
/// Returns `Some(new_header)` only when the jar actually changed. Cookies for a
/// non-YouTube domain are ignored. `request_host` is the host that answered.
pub(crate) fn merge_set_cookies(
    existing_cookie_header: &str,
    set_cookies: &[String],
    request_host: &str,
) -> Option<String> {
    let mut pairs: Vec<(String, String)> = existing_cookie_header
        .split(';')
        .filter_map(|part| {
            let part = part.trim();
            if part.is_empty() {
                return None;
            }
            let (name, value) = part.split_once('=')?;
            Some((name.trim().to_owned(), value.trim().to_owned()))
        })
        .collect();

    for raw in set_cookies {
        let Some(cookie) = parse_set_cookie(raw, request_host) else {
            continue;
        };
        if !cookie.domain_ok {
            continue;
        }
        let position = pairs.iter().position(|(name, _)| name == &cookie.name);
        if cookie.delete {
            if let Some(index) = position {
                pairs.remove(index);
            }
            continue;
        }
        if let Some(index) = position {
            pairs[index].1 = cookie.value;
        } else {
            pairs.push((cookie.name, cookie.value));
        }
    }

    let merged =
        pairs.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>().join("; ");
    if merged == existing_cookie_header { None } else { Some(merged) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ClientConfig;

    #[test]
    fn authorization_matches_independent_sha1_vectors() {
        let expected_1 = "38c8e54935567bd2e7bf17aa88bf3a79ef58a63b";
        let expected_1p = "42b0f6dc4a6adedd0ba2156c1bcf6688523f253a";
        let expected_3p = "35adfde3704eff3c7e13804393353b9f543797ba";

        let session = Session::from_cookie_header(
            "SAPISID=sapisid-test-value; __Secure-1PAPISID=one-papisid; __Secure-3PAPISID=three-papisid",
        );
        let header = authorization_header(&session, 1_700_000_000).expect("header");
        assert_eq!(
            header,
            format!(
                "SAPISIDHASH 1700000000_{expected_1} SAPISID1PHASH 1700000000_{expected_1p} SAPISID3PHASH 1700000000_{expected_3p}"
            )
        );

        // Missing SAPISID and 3P: only the 1P scheme is emitted.
        let only_1p = Session::from_cookie_header("__Secure-1PAPISID=one-papisid");
        assert_eq!(
            authorization_header(&only_1p, 1_700_000_000),
            Some(format!("SAPISID1PHASH 1700000000_{expected_1p}"))
        );
        assert_eq!(authorization_header(&Session::from_cookie_header("SID=x"), 1), None);
    }

    #[test]
    fn credential_allowlist_is_exact_https_and_does_not_match_suffixes() {
        let config = ClientConfig::default();
        assert!(credentials_allowed("https://music.youtube.com/youtubei/v1/browse", &config));
        assert!(credentials_allowed("https://www.youtube.com/watch?v=x", &config));
        assert!(!credentials_allowed("http://music.youtube.com/", &config));
        assert!(!credentials_allowed("https://evil.youtube.com/", &config));
        assert!(!credentials_allowed("https://music.youtube.com.evil.test/", &config));
        assert!(!credentials_allowed(
            "https://evil.test/?next=https://music.youtube.com/",
            &config
        ));
        assert!(!credentials_allowed("https://music.youtube.com@evil.test/", &config));
        assert!(!credentials_allowed("https://music.youtube.com:8443/", &config));

        // A test origin only allows that exact loopback origin.
        let test_config =
            ClientConfig::default().with_loopback_test_base_url("http://127.0.0.1:1234");
        assert!(credentials_allowed("http://127.0.0.1:1234/youtubei/v1/browse", &test_config));
        assert!(!credentials_allowed("http://127.0.0.1:5678/youtubei/v1/browse", &test_config));
        assert!(!credentials_allowed("http://localhost:1234/", &test_config));
        assert!(!credentials_allowed("https://music.youtube.com/", &test_config));
    }

    #[test]
    fn report_url_allowlist_is_https_youtube_subdomains_only() {
        let config = ClientConfig::default();
        for allowed in [
            "https://youtube.com/api/stats/playback?docid=x",
            "https://s.youtube.com/api/stats/playback?docid=x",
            "https://music.youtube.com/api/stats/playback",
            "https://www.youtube.com/api/stats/playback",
            "https://m.youtube.com/api/stats/playback",
        ] {
            assert!(report_url_allowed(allowed, &config), "{allowed}");
        }
        for rejected in [
            "http://s.youtube.com/api/stats/playback",
            "https://s.youtube.com:8443/api/stats/playback",
            "https://youtube.com.evil.test/api/stats/playback",
            "https://evil.test/?next=https://s.youtube.com/",
            "https://user@s.youtube.com/api/stats/playback",
            "https://s.youtube.com@evil.test/api/stats/playback",
            "https://google.com/api/stats/playback",
        ] {
            assert!(!report_url_allowed(rejected, &config), "{rejected}");
        }
        let test_config =
            ClientConfig::default().with_loopback_test_base_url("http://127.0.0.1:1234");
        assert!(report_url_allowed("http://127.0.0.1:1234/api/stats/playback", &test_config));
        assert!(!report_url_allowed("http://127.0.0.1:5678/api/stats/playback", &test_config));
        assert!(!report_url_allowed("http://localhost:1234/api/stats/playback", &test_config));
        assert!(!report_url_allowed("https://s.youtube.com/api/stats/playback", &test_config));
        assert!(session_allowed("https://s.youtube.com/api/stats/playback", &config, true));
        assert!(!session_allowed("https://s.youtube.com/api/stats/playback", &config, false));
    }

    #[test]
    fn set_cookie_rotation_updates_values_adds_cookies_and_deletes_expired_ones() {
        let existing = "SAPISID=old; __Secure-3PSID=keep; LOGIN_INFO=abc";
        let set_cookies = vec![
            "SAPISID=new-value; Path=/; Domain=.youtube.com; HttpOnly; Secure".to_owned(),
            "__Secure-1PSIDTS=rotated; Domain=.youtube.com; Path=/; Secure".to_owned(),
            "LOGIN_INFO=; Max-Age=0; Domain=.youtube.com; Path=/".to_owned(),
            "EVIL=1; Domain=.google.com; Path=/".to_owned(),
            "BAD=2; Domain=youtube.com.evil.test; Path=/".to_owned(),
        ];
        let merged =
            merge_set_cookies(existing, &set_cookies, "music.youtube.com").expect("changed");
        assert_eq!(merged, "SAPISID=new-value; __Secure-3PSID=keep; __Secure-1PSIDTS=rotated");
        assert_eq!(
            merge_set_cookies(existing, &["SAPISID=old; Path=/".to_owned()], "music.youtube.com"),
            None
        );
        assert_eq!(
            merge_set_cookies(
                existing,
                &["X=1; Domain=.google.com".to_owned()],
                "music.youtube.com"
            ),
            None
        );
    }

    #[test]
    fn parse_origin_rejects_userinfo_and_weird_ports() {
        assert_eq!(
            parse_origin("https://music.youtube.com/path?q=1"),
            Some(("https".into(), "music.youtube.com".into(), 443))
        );
        assert_eq!(
            parse_origin("http://127.0.0.1:8080/x"),
            Some(("http".into(), "127.0.0.1".into(), 8080))
        );
        assert_eq!(parse_origin("http://[::1]:9/x"), Some(("http".into(), "[::1]".into(), 9)));
        assert_eq!(parse_origin("https://user@music.youtube.com/"), None);
        assert_eq!(parse_origin("file:///etc/passwd"), None);
        assert_eq!(parse_origin("https://music.youtube.com:notaport/"), None);
    }
}

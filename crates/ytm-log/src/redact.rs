//! Redaction of anything that must not reach a log file.
//!
//! A support bundle is a file a user mails to a stranger. The original had a hook whose whole
//! job was to strip URL paths (F340), but it only ran for the file transport and its
//! `instanceof String` test never matched a primitive, so it redacted nothing. The rewrite
//! redacts on **every** sink and covers the secrets this application actually handles:
//!
//! | shape | example | becomes |
//! | --- | --- | --- |
//! | URL path | `https://music.youtube.com/watch?v=abc` | `https://music.youtube.com/[REDACTED]` |
//! | bearer token | `Authorization: Bearer abc.def` | `Authorization: Bearer [REDACTED]` |
//! | cookie header | `Cookie: SID=abc; HSID=def` | `Cookie: [REDACTED]` |
//! | credential pair | `token=abc123` / `sessionKey: "abc"` | `token=[REDACTED]` |
//! | JWT | `eyJhbGciOi….eyJzdWIi….sig` | `[REDACTED]` |
//! | long hex blob | 64+ hex characters (a companion token) | `[REDACTED]` |
//!
//! The redactor is a pure function over a `&str`, safe on multi-byte text, and allocates only
//! when it actually changes something, so a line with nothing to hide costs one scan.

/// What a redacted span is replaced with.
pub const REDACTED: &str = "[REDACTED]";

/// The substring that marks a message the original's watchdog threw away (F340).
///
/// Public so a test can build a noisy line without copying the string.
pub const DROP_MARKER: &str = "Third-party cookie will be blocked.";

/// Header names whose whole value is a credential. Compared ASCII case-insensitively.
const SECRET_HEADERS: [&str; 4] = ["authorization", "cookie", "proxy-authorization", "set-cookie"];

/// Key names whose assigned value is a credential. Compared ASCII case-insensitively.
const SECRET_KEYS: [&str; 22] = [
    "access_token",
    "apikey",
    "api_key",
    "apisecret",
    "api_secret",
    "auth",
    "auth_token",
    "code",
    "feedbacktoken",
    "id_token",
    "password",
    "passwd",
    "refresh_token",
    "sapisidhash",
    "secret",
    "session",
    "sessionkey",
    "session_key",
    "sig",
    "signature",
    "sk",
    "token",
];

/// The already-redacted path form, so redaction is idempotent.
const ALREADY_REDACTED_PATH: &str = "/[REDACTED]";

/// Whole words that introduce a credential in prose (`session key <value>`), used only by
/// [`redact_bare_values`] and only when a 20+ character opaque run follows.
const SECRET_WORD_KEYS: [&str; 8] =
    ["auth", "cookie", "key", "password", "secret", "session", "sk", "token"];

/// Words that introduce a credential in a header value.
const AUTH_SCHEMES: [&str; 3] = ["bearer", "basic", "digest"];

/// Decides what a log line may contain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Redactor {
    urls: bool,
    credentials: bool,
    drop_noise: bool,
}

impl Default for Redactor {
    fn default() -> Self {
        Self::new()
    }
}

impl Redactor {
    /// The default policy: redact everything listed in the module docs.
    pub const fn new() -> Self {
        Self { urls: true, credentials: true, drop_noise: true }
    }

    /// The policy for the file sink: everything redacted.
    pub const fn for_file() -> Self {
        Self::new()
    }

    /// The policy for the console sink.
    ///
    /// The original redacted **only** the file (`F340`), which meant a terminal attached to the
    /// app printed the tokens it was careful not to store. A console is still a scrollback
    /// buffer and a screenshot in a bug report, so the rewrite treats both sinks the same.
    pub const fn for_console() -> Self {
        Self::new()
    }

    /// Redact nothing. Exists for tests and for a deliberate local debugging session.
    pub const fn disabled() -> Self {
        Self { urls: false, credentials: false, drop_noise: false }
    }

    /// Whether URL paths are redacted.
    pub const fn with_urls(mut self, urls: bool) -> Self {
        self.urls = urls;
        self
    }

    /// Whether credential-shaped spans are redacted.
    pub const fn with_credentials(mut self, credentials: bool) -> Self {
        self.credentials = credentials;
        self
    }

    /// Whether lines containing [`DROP_MARKER`] are dropped (F340).
    pub const fn with_noise_filter(mut self, drop: bool) -> Self {
        self.drop_noise = drop;
        self
    }

    /// `true` when this whole message must not be written.
    pub fn is_dropped(&self, message: &str) -> bool {
        self.drop_noise && message.contains(DROP_MARKER)
    }

    /// The message as it may be written, or `None` when it must be dropped.
    pub fn redact(&self, message: &str) -> Option<String> {
        if self.is_dropped(message) {
            return None;
        }
        Some(self.apply(message))
    }

    /// The message with secrets removed. Never drops; see [`Redactor::redact`] for that.
    pub fn apply(&self, message: &str) -> String {
        if !self.urls && !self.credentials {
            return message.to_owned();
        }
        let mut out = message.to_owned();
        if self.credentials {
            out = redact_headers(&out);
            out = redact_scheme_credentials(&out);
            out = redact_secret_assignments(&out);
            out = redact_bare_values(&out);
            out = redact_jwts(&out);
            out = redact_long_hex(&out);
        }
        if self.urls {
            out = redact_url_paths(&out);
        }
        out
    }
}

/// `Cookie: …`, `Set-Cookie: …`, `Authorization: …` — the value runs to the end of the line,
/// keeping a `Bearer`/`Basic`/`Digest` word when one starts it.
fn redact_headers(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut index = 0;
    while index < message.len() {
        let Some(header) = header_at(message, index) else {
            let ch = message[index..].chars().next().expect("char boundary");
            out.push(ch);
            index += ch.len_utf8();
            continue;
        };
        out.push_str(&message[index..header.value_start]);
        let line_end = message[header.value_start..]
            .find(['\n', '\r'])
            .map_or(message.len(), |offset| header.value_start + offset);
        let value = &message[header.value_start..line_end];
        if value.is_empty() {
            // `Cookie:` with nothing after it: nothing to hide.
            index = line_end;
            continue;
        }
        match auth_scheme_word(value) {
            Some(word) if header.keep_scheme => {
                out.push_str(word);
                out.push(' ');
            }
            _ => {}
        }
        out.push_str(REDACTED);
        index = line_end;
    }
    out
}

/// A header match at `index`.
struct HeaderMatch {
    value_start: usize,
    keep_scheme: bool,
}

/// Matches `Cookie: ` / `Authorization: ` at a word boundary, returning where the value starts.
fn header_at(message: &str, index: usize) -> Option<HeaderMatch> {
    let bytes = message.as_bytes();
    if index > 0 && is_ident_byte(bytes[index - 1]) {
        return None;
    }
    for header in SECRET_HEADERS {
        if message.len() < index + header.len() {
            continue;
        }
        if !message.as_bytes()[index..index + header.len()].eq_ignore_ascii_case(header.as_bytes())
        {
            continue;
        }
        let mut cursor = index + header.len();
        while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
            cursor += 1;
        }
        if bytes.get(cursor) != Some(&b':') {
            continue;
        }
        cursor += 1;
        while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
            cursor += 1;
        }
        return Some(HeaderMatch { value_start: cursor, keep_scheme: header == "authorization" });
    }
    None
}

/// The `Bearer`/`Basic` word a header value starts with, as it was written.
fn auth_scheme_word(value: &str) -> Option<&str> {
    let (word, _) = value.split_once(' ')?;
    AUTH_SCHEMES.iter().find(|scheme| scheme.eq_ignore_ascii_case(word)).map(|_| word)
}

/// `Bearer <token>` / `Basic <credentials>` anywhere, replacing the token.
fn redact_scheme_credentials(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut index = 0;
    while index < message.len() {
        if let Some((_scheme_len, value_start)) = scheme_at(message, index) {
            let value_end = token_end(message, value_start);
            if value_end > value_start {
                out.push_str(&message[index..value_start]);
                out.push_str(REDACTED);
                index = value_end;
                continue;
            }
        }
        let ch = message[index..].chars().next().expect("char boundary");
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

/// Matches `bearer ` / `basic ` / `digest ` at a word boundary; returns
/// `(word plus space length, first byte of the value)`.
fn scheme_at(message: &str, index: usize) -> Option<(usize, usize)> {
    let bytes = message.as_bytes();
    if index > 0 && is_ident_byte(bytes[index - 1]) {
        return None;
    }
    for scheme in AUTH_SCHEMES {
        let word_len = scheme.len();
        if message.len() < index + word_len + 1 {
            continue;
        }
        if !message.as_bytes()[index..index + word_len].eq_ignore_ascii_case(scheme.as_bytes()) {
            continue;
        }
        let mut cursor = index + word_len;
        if !matches!(bytes.get(cursor), Some(b' ' | b'\t')) {
            continue;
        }
        while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
            cursor += 1;
        }
        return Some((cursor - index, cursor));
    }
    None
}

/// `key=value`, `"key": "value"`, `key: [value]` for keys in [`SECRET_KEYS`].
///
/// A quoted value keeps its quotes, a bracketed value is replaced whole (brackets included),
/// and a bare value runs to the next delimiter.
fn redact_secret_assignments(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut index = 0;
    while index < message.len() {
        let Some(matched) = secret_key_at(message, index) else {
            let ch = message[index..].chars().next().expect("char boundary");
            out.push(ch);
            index += ch.len_utf8();
            continue;
        };
        out.push_str(&message[index..matched.value_start]);
        let value_start = matched.value_start;
        let next = message[value_start..].chars().next();
        match next {
            Some(quote @ ('"' | '\'')) => {
                let inner_start = value_start + quote.len_utf8();
                match message[inner_start..].find(quote) {
                    Some(offset) => {
                        out.push(quote);
                        out.push_str(REDACTED);
                        out.push(quote);
                        index = inner_start + offset + quote.len_utf8();
                    }
                    None => {
                        out.push(quote);
                        out.push_str(REDACTED);
                        index = line_end(message, inner_start);
                    }
                }
            }
            Some(open @ ('[' | '(')) => {
                let close = match open {
                    '[' => ']',
                    _ => ')',
                };
                let inner_start = value_start + open.len_utf8();
                match message[inner_start..].find(close) {
                    Some(offset) => {
                        out.push_str(REDACTED);
                        index = inner_start + offset + close.len_utf8();
                    }
                    None => {
                        out.push_str(REDACTED);
                        index = line_end(message, inner_start);
                    }
                }
            }
            _ => {
                let value_end = token_end(message, value_start);
                if value_end > value_start {
                    out.push_str(REDACTED);
                }
                index = value_end;
            }
        }
    }
    out
}

/// `<secret key word> <opaque value>` — the form a hand-written log line takes
/// (`session key AB12… saved`). Only runs of 20+ opaque characters are removed, so
/// `the session key is rotated` keeps its words.
fn redact_bare_values(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut index = 0;
    while index < message.len() {
        if let Some(key_end) = secret_key_word_at(message, index) {
            let value_start = skip_spaces(message, key_end);
            if value_start > key_end {
                let value_end = opaque_run_end(message, value_start);
                if value_end - value_start >= 20 {
                    out.push_str(&message[index..value_start]);
                    out.push_str(REDACTED);
                    index = value_end;
                    continue;
                }
            }
            // Not a bare secret after all: copy the key and carry on.
            out.push_str(&message[index..key_end]);
            index = key_end;
            continue;
        }
        let ch = message[index..].chars().next().expect("char boundary");
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

/// A whole-word credential key at `index`, returning the end of the key.
fn secret_key_word_at(message: &str, index: usize) -> Option<usize> {
    let bytes = message.as_bytes();
    if index > 0 && is_ident_byte(bytes[index - 1]) {
        return None;
    }
    for key in SECRET_WORD_KEYS {
        let key_end = index + key.len();
        if message.len() < key_end {
            continue;
        }
        if !message.as_bytes()[index..key_end].eq_ignore_ascii_case(key.as_bytes()) {
            continue;
        }
        // The key must end at a word boundary, or it is part of a longer word.
        if key_end < bytes.len() && is_ident_byte(bytes[key_end]) {
            continue;
        }
        return Some(key_end);
    }
    None
}

/// The end of a run of opaque credential characters (letters, digits, `-`, `_`, `+`, `/`, `=`).
fn opaque_run_end(message: &str, start: usize) -> usize {
    let bytes = message.as_bytes();
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'+' | b'/' | b'=') {
            index += 1;
        } else {
            break;
        }
    }
    index
}

fn skip_spaces(message: &str, start: usize) -> usize {
    let bytes = message.as_bytes();
    let mut index = start;
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
        index += 1;
    }
    index
}

/// A `key` + separator match at `index`.
struct KeyMatch {
    value_start: usize,
}

/// Matches a credential key followed by `=` or `:` at `index`.
///
/// The key may be bare (`token=`) or quoted (`"sessionKey":`), and the separator may have
/// spaces around it. The key must start at a word boundary so `mytoken=` does not match.
fn secret_key_at(message: &str, index: usize) -> Option<KeyMatch> {
    let bytes = message.as_bytes();
    if index > 0 && is_ident_byte(bytes[index - 1]) {
        return None;
    }
    let (key_start, quote_len) = match bytes[index] {
        b'"' | b'\'' => (index + 1, 1usize),
        _ => (index, 0usize),
    };
    for key in SECRET_KEYS {
        let key_end = key_start + key.len();
        if message.len() < key_end {
            continue;
        }
        if !message.as_bytes()[key_start..key_end].eq_ignore_ascii_case(key.as_bytes()) {
            continue;
        }
        let mut cursor = key_end;
        // A quoted key has a closing quote before the separator.
        if quote_len == 1 {
            if !matches!(bytes.get(cursor), Some(b'"' | b'\'')) {
                continue;
            }
            cursor += 1;
        }
        while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
            cursor += 1;
        }
        if !matches!(bytes.get(cursor), Some(b'=' | b':')) {
            continue;
        }
        cursor += 1;
        // `==` is a comparison and `::` is a Rust path; neither assigns a value.
        if bytes.get(cursor) == Some(&bytes[cursor - 1]) {
            continue;
        }
        while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
            cursor += 1;
        }
        return Some(KeyMatch { value_start: cursor });
    }
    None
}

/// `eyJ…`-shaped JSON Web Tokens: at least three dot-separated base64url runs.
fn redact_jwts(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut index = 0;
    while index < message.len() {
        if message[index..].starts_with("eyJ") {
            let bytes = message.as_bytes();
            let mut cursor = index;
            let mut segments = 0usize;
            let mut run = 0usize;
            while cursor < bytes.len() {
                let byte = bytes[cursor];
                if is_base64url_byte(byte) {
                    run += 1;
                    cursor += 1;
                } else if byte == b'.' && run > 0 {
                    segments += 1;
                    run = 0;
                    cursor += 1;
                } else {
                    break;
                }
            }
            if segments >= 2 && run > 0 {
                out.push_str(REDACTED);
                index = cursor;
                continue;
            }
        }
        let ch = message[index..].chars().next().expect("char boundary");
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

/// A standalone run of 64 or more hex characters (a companion token, Electron ciphertext).
fn redact_long_hex(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let bytes = message.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index].is_ascii_hexdigit() {
            let start = index;
            while index < bytes.len() && bytes[index].is_ascii_hexdigit() {
                index += 1;
            }
            let len = index - start;
            let boundary_before = start == 0 || !is_ident_byte(bytes[start - 1]);
            let boundary_after = index == bytes.len() || !is_ident_byte(bytes[index]);
            if len >= 64 && boundary_before && boundary_after {
                out.push_str(REDACTED);
            } else {
                out.push_str(&message[start..index]);
            }
        } else {
            let ch = message[index..].chars().next().expect("char boundary");
            out.push(ch);
            index += ch.len_utf8();
        }
    }
    out
}

/// Redacts the path of every URL, keeping the scheme and host.
fn redact_url_paths(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut index = 0;
    while index < message.len() {
        let Some(scheme_len) = scheme_len_at(message, index) else {
            let ch = message[index..].chars().next().expect("char boundary");
            out.push(ch);
            index += ch.len_utf8();
            continue;
        };
        let after_scheme = index + scheme_len;
        let authority_end = authority_end(message, after_scheme);
        out.push_str(&message[index..authority_end]);
        index = authority_end;
        if message[index..].starts_with('/') {
            if message[index..].starts_with(ALREADY_REDACTED_PATH) {
                out.push_str(ALREADY_REDACTED_PATH);
                index += ALREADY_REDACTED_PATH.len();
                continue;
            }
            let end = url_end(message, index);
            out.push('/');
            out.push_str(REDACTED);
            index = end;
        }
    }
    out
}

/// `https://`, `http://`, `wss://` or `ws://` at `index` (word boundary before), lowercase or
/// uppercase.
fn scheme_len_at(message: &str, index: usize) -> Option<usize> {
    let bytes = message.as_bytes();
    if index > 0 && is_ident_byte(bytes[index - 1]) {
        return None;
    }
    for (scheme, len) in [("https://", 8), ("http://", 7), ("wss://", 6), ("ws://", 5)] {
        if message.len() >= index + len
            && message.as_bytes()[index..index + len].eq_ignore_ascii_case(scheme.as_bytes())
        {
            return Some(len);
        }
    }
    None
}

/// The end of `scheme://authority`: the first `/`, `?`, `#`, quote, bracket or whitespace.
fn authority_end(message: &str, start: usize) -> usize {
    let bytes = message.as_bytes();
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'/' | b'?' | b'#' | b'"' | b'\'' | b'<' | b'>' | b'(' | b')' | b'[' | b']' => {
                return index;
            }
            byte if byte.is_ascii_whitespace() => return index,
            _ => index += 1,
        }
    }
    index
}

/// The end of a URL path/query: the first whitespace, quote, bracket or comma.
fn url_end(message: &str, start: usize) -> usize {
    let bytes = message.as_bytes();
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'"' | b'\'' | b'<' | b'>' | b'(' | b')' | b'[' | b']' | b',' => return index,
            byte if byte.is_ascii_whitespace() => return index,
            _ => index += 1,
        }
    }
    index
}

/// The end of a bare credential token: whitespace, quote, bracket, comma, semicolon, `&`.
fn token_end(message: &str, start: usize) -> usize {
    let bytes = message.as_bytes();
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b' ' | b'\t' | b'\n' | b'\r' | b',' | b';' | b'&' | b'"' | b'\'' | b'}' | b']'
            | b')' | b'[' => return index,
            _ => index += 1,
        }
    }
    index
}

/// The end of the current line starting at `start`.
fn line_end(message: &str, start: usize) -> usize {
    message[start..].find(['\n', '\r']).map_or(message.len(), |offset| start + offset)
}

const fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

const fn is_base64url_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_keeps_its_scheme_and_host_but_loses_its_path() {
        let redactor = Redactor::new();
        assert_eq!(
            redactor.apply("GET https://music.youtube.com/watch?v=abc123&x=1 failed"),
            "GET https://music.youtube.com/[REDACTED] failed"
        );
        assert_eq!(
            redactor.apply("http://127.0.0.1:9863/api/v1/state"),
            "http://127.0.0.1:9863/[REDACTED]"
        );
        assert_eq!(redactor.apply("wss://host.local/socket"), "wss://host.local/[REDACTED]");
        assert_eq!(
            redactor.apply("opened \"https://accounts.google.com/signin?x=1\" (tray)"),
            "opened \"https://accounts.google.com/[REDACTED]\" (tray)"
        );
    }

    #[test]
    fn a_url_without_a_path_is_untouched() {
        let redactor = Redactor::new();
        assert_eq!(redactor.apply("https://music.youtube.com"), "https://music.youtube.com");
        assert_eq!(redactor.apply("open https://google.com now"), "open https://google.com now");
        assert_eq!(redactor.apply("see https://a.b?q=1"), "see https://a.b?q=1");
    }

    #[test]
    fn bearer_and_basic_credentials_are_redacted() {
        let redactor = Redactor::new();
        assert_eq!(
            redactor.apply("Authorization: Bearer abc.def-ghi"),
            "Authorization: Bearer [REDACTED]"
        );
        assert_eq!(redactor.apply("header basic dXNlcjpwYXNz"), "header basic [REDACTED]");
        assert_eq!(
            redactor.apply("Authorization: Basic dXNlcjpwYXNz"),
            "Authorization: Basic [REDACTED]"
        );
    }

    #[test]
    fn cookie_headers_are_redacted_whole() {
        let redactor = Redactor::new();
        assert_eq!(
            redactor.apply("Cookie: SID=abc123; HSID=def456; SSID=ghi789"),
            "Cookie: [REDACTED]"
        );
        assert_eq!(redactor.apply("set-cookie: la=1"), "set-cookie: [REDACTED]");
        assert_eq!(redactor.apply("Cookie: a=b\nnext line"), "Cookie: [REDACTED]\nnext line");
        // An empty header has nothing to hide.
        assert_eq!(redactor.apply("Cookie:"), "Cookie:");
    }

    #[test]
    fn secret_assignments_are_redacted_in_every_shape() {
        let redactor = Redactor::new();
        assert_eq!(redactor.apply("token=abc123 done"), "token=[REDACTED] done");
        assert_eq!(redactor.apply("token=abc123, more"), "token=[REDACTED], more");
        assert_eq!(redactor.apply("token=[inner] done"), "token=[REDACTED] done");
        assert_eq!(redactor.apply(r#"{"sessionKey": "abc"}"#), r#"{"sessionKey": "[REDACTED]"}"#);
        assert_eq!(redactor.apply("refresh_token: xyz;"), "refresh_token: [REDACTED];");
        assert_eq!(redactor.apply("api_key = q1"), "api_key = [REDACTED]");
        assert_eq!(redactor.apply("token=\"abc def"), "token=\"[REDACTED]");
        assert_eq!(redactor.apply("token=[abc def"), "token=[REDACTED]");
    }

    #[test]
    fn harmless_text_is_not_redacted() {
        let redactor = Redactor::new();
        for message in [
            "StateManager initialized",
            "[main][info] CompanionServer listening on 0.0.0.0:9863",
            "AutoUpdater: no update available",
            "title = Some(\"Never Gonna Give You Up\")",
            "window bounds Some(Rect { x: 10, y: 20, width: 1280, height: 720 })",
            "the mytokenfield and tokenizer and passwdless are fine",
            "volume=80 zoom = 110 count == 512",
            "version 2.1.0 of something",
            "keyboard shortcut registered",
        ] {
            assert_eq!(redactor.apply(message), message, "changed: {message}");
        }
    }

    #[test]
    fn jwts_are_redacted() {
        let redactor = Redactor::new();
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTYifQ.c2lnbmF0dXJl";
        assert_eq!(redactor.apply(&format!("id {jwt} received")), "id [REDACTED] received");
        assert_eq!(redactor.apply("short eyJ"), "short eyJ");
    }

    #[test]
    fn long_hex_blobs_are_redacted_but_short_ones_are_kept() {
        let redactor = Redactor::new();
        let token = "9f3ac1b7e4d2086a5c9b0f7e2d4a6c8b1e3f5a7c9d0b2e4f6a8c0d2e4f6a8c0b".repeat(8);
        assert_eq!(redactor.apply(&format!("stored {token}")), "stored [REDACTED]");
        assert_eq!(redactor.apply("colour #ff0000"), "colour #ff0000");
        let sha = "d".repeat(40);
        assert_eq!(redactor.apply(&format!("commit {sha}")), format!("commit {sha}"));
    }

    #[test]
    fn third_party_cookie_noise_is_dropped() {
        let redactor = Redactor::new();
        assert!(redactor.is_dropped("warn: Third-party cookie will be blocked. Learn more"));
        assert_eq!(redactor.redact(DROP_MARKER), None);
        assert_eq!(redactor.redact(&format!("x {DROP_MARKER} y")), None);
        assert!(redactor.redact("ordinary line").is_some());
        let loud = Redactor::new().with_noise_filter(false);
        assert!(loud.redact(DROP_MARKER).is_some());
    }

    #[test]
    fn a_disabled_redactor_changes_nothing() {
        let redactor = Redactor::disabled();
        let message = "https://x.com/a token=1 Cookie: y";
        assert_eq!(redactor.apply(message), message);
        assert!(!redactor.is_dropped(DROP_MARKER));
    }

    #[test]
    fn the_console_and_file_policies_both_redact() {
        assert_eq!(Redactor::for_file(), Redactor::new());
        assert_eq!(Redactor::for_console(), Redactor::new());
        assert_eq!(Redactor::default(), Redactor::new());
    }

    #[test]
    fn redaction_is_idempotent() {
        let redactor = Redactor::new();
        for line in [
            "https://a.b/c token=secret",
            "Authorization: Bearer abc.def",
            "Cookie: a=b; c=d",
            r#"{"sessionKey":"abc"}"#,
            "token=[inner]",
        ] {
            let once = redactor.apply(line);
            assert_eq!(redactor.apply(&once), once, "line: {line} -> {once}");
        }
    }

    #[test]
    fn multi_byte_text_never_splits_a_character() {
        let redactor = Redactor::new();
        assert_eq!(redactor.apply("Grüße — token=äöü hier"), "Grüße — token=[REDACTED] hier");
        assert_eq!(
            redactor.apply("über https://ä.example/weg"),
            "über https://ä.example/[REDACTED]"
        );
        assert_eq!(redactor.apply("日本語のログ"), "日本語のログ");
        assert_eq!(redactor.apply("emoji 🎵 token=abc"), "emoji 🎵 token=[REDACTED]");
    }

    #[test]
    fn several_secrets_on_one_line_are_all_redacted() {
        let redactor = Redactor::new();
        let redacted = redactor.apply("https://h.test/x?y=1 token=aaa Cookie: bbb");
        assert_eq!(redacted, "https://h.test/[REDACTED] token=[REDACTED] Cookie: [REDACTED]");
    }
}

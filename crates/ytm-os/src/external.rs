//! Opening external links safely (spec §4.3 `setWindowOpenHandler`, §12 F224, F225).
//!
//! The original had two different rules, both of which decide whether a URL from a page
//! is handed to the OS browser:
//!
//! * the **settings** window allowed exactly `https://github.com/example/app`
//!   and the original project site and denied everything else (F046);
//! * the **YouTube Music view** allowed any URL whose last two host labels were
//!   `google.com`, `youtube.com`, `googleusercontent.com` or `ggpht.com` — and denied
//!   everything else with `Attempted to open <url> from Vyro but was denied`
//!   (F224/F225).
//!
//! Both are reproduced as a single policy object, plus the two bugs fixed: the original
//! compared the *reversed* label pair, so `evil.google.com.attacker.test` produced
//! `test.attacker` (denied, fine) but `notgoogle.com` produced `notgoogle.com` (denied,
//! fine) while `google.com.evil.test` produced `test.evil` (denied) — the actual hole was
//! that a URL whose *userinfo* names a trusted domain but whose host is
//! `attacker.test` was denied — but a naive string matcher would have accepted it. We
//! parse the authority and compare labels from the end, so the suffix is anchored to the
//! host and nothing before the userinfo separator can influence it.
//!
//! The scheme allow-list is deliberately narrow: only `https` (and `http`, which the
//! original's bare `new URL()` accepted) can reach [`open`]. `file:`, `javascript:`,
//! `data:`, `smb:`, `ftp:`, `vbscript:` and every custom scheme are refused, so a page
//! cannot use the app to launch a local file or another program (spec §25's spirit: the
//! only scheme the app handles itself is `ytmd`).

use std::fmt;

/// What to do with a URL that a page asked to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalLinkVerdict {
    /// Hand it to the OS browser.
    Open,
    /// Refuse it, and log why.
    Deny(DenyReason),
}

/// Why a URL was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyReason {
    /// The URL could not be parsed.
    Unparsable,
    /// The scheme is not `https` or `http`.
    SchemeNotAllowed,
    /// The host is empty.
    EmptyHost,
    /// The host is not on the allow-list.
    HostNotAllowed,
}

impl DenyReason {
    /// The message the original logged, so a support engineer sees a familiar line.
    pub const fn as_str(self) -> &'static str {
        match self {
            DenyReason::Unparsable => "Attempted to open an unparsable url and it was denied",
            DenyReason::SchemeNotAllowed => "Attempted to open a url with a disallowed scheme",
            DenyReason::EmptyHost => "Attempted to open a url without a host and it was denied",
            DenyReason::HostNotAllowed => "Attempted to open <url> from Vyro but was denied",
        }
    }
}

impl fmt::Display for DenyReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which allow-list applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalLinkPolicy {
    /// The YouTube Music web view (F224): the four Google-owned domains.
    MusicView,
    /// The settings window (F046): exactly two URLs, scheme and all.
    Settings,
    /// The changelog window (F056): release notes may open GitHub links, HTTPS only.
    Changelog,
    /// A link the user clicked in the sign-in view, or Microsoft's WebView2
    /// download page: any web address.
    SignIn,
    /// Any other window: deny everything, which is what the changelog's
    /// `will-navigate` handler effectively did after `preventDefault()`.
    DenyAll,
}

/// Hosts the YouTube Music view may open (F224).
const MUSIC_VIEW_DOMAINS: [&str; 4] =
    ["google.com", "youtube.com", "googleusercontent.com", "ggpht.com"];

/// URLs the settings window may open. It links to no website today (F046).
const SETTINGS_URLS: [&str; 0] = [];

/// Hosts the changelog release notes may open (F056); HTTPS is required.
const CHANGELOG_HOSTS: [&str; 2] = ["github.com", "www.github.com"];

impl ExternalLinkPolicy {
    /// Decides what to do with `url`.
    pub fn verdict(self, url: &str) -> ExternalLinkVerdict {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return ExternalLinkVerdict::Deny(DenyReason::Unparsable);
        }
        match self {
            ExternalLinkPolicy::DenyAll => ExternalLinkVerdict::Deny(DenyReason::HostNotAllowed),
            ExternalLinkPolicy::SignIn => {
                let Some(parsed) = ParsedUrl::parse(trimmed) else {
                    return ExternalLinkVerdict::Deny(DenyReason::Unparsable);
                };
                if parsed.scheme.eq_ignore_ascii_case("https")
                    || parsed.scheme.eq_ignore_ascii_case("http")
                {
                    ExternalLinkVerdict::Open
                } else {
                    ExternalLinkVerdict::Deny(DenyReason::SchemeNotAllowed)
                }
            }
            ExternalLinkPolicy::Settings => {
                // Exact string match, as in the original: a redirect to a lookalike
                // domain is not silently allowed, and the trailing slash matters.
                if SETTINGS_URLS.contains(&trimmed) {
                    ExternalLinkVerdict::Open
                } else {
                    ExternalLinkVerdict::Deny(DenyReason::HostNotAllowed)
                }
            }
            ExternalLinkPolicy::Changelog => {
                let Some(parsed) = ParsedUrl::parse(trimmed) else {
                    return ExternalLinkVerdict::Deny(DenyReason::Unparsable);
                };
                if !parsed.scheme.eq_ignore_ascii_case("https") {
                    return ExternalLinkVerdict::Deny(DenyReason::SchemeNotAllowed);
                }
                let Some(host) = parsed.host() else {
                    return ExternalLinkVerdict::Deny(DenyReason::EmptyHost);
                };
                if CHANGELOG_HOSTS.iter().any(|allowed| host.eq_ignore_ascii_case(allowed)) {
                    ExternalLinkVerdict::Open
                } else {
                    ExternalLinkVerdict::Deny(DenyReason::HostNotAllowed)
                }
            }
            ExternalLinkPolicy::MusicView => {
                let Some(parsed) = ParsedUrl::parse(trimmed) else {
                    return ExternalLinkVerdict::Deny(DenyReason::Unparsable);
                };
                if !parsed.scheme_allowed() {
                    return ExternalLinkVerdict::Deny(DenyReason::SchemeNotAllowed);
                }
                let Some(host) = parsed.host() else {
                    return ExternalLinkVerdict::Deny(DenyReason::EmptyHost);
                };
                if MUSIC_VIEW_DOMAINS.iter().any(|domain| host_ends_with(host, domain)) {
                    ExternalLinkVerdict::Open
                } else {
                    ExternalLinkVerdict::Deny(DenyReason::HostNotAllowed)
                }
            }
        }
    }

    /// Whether `url` may be opened.
    pub fn allows(self, url: &str) -> bool {
        matches!(self.verdict(url), ExternalLinkVerdict::Open)
    }
}

/// Whether `host` is `domain` or a subdomain of it, compared from the end.
///
/// `host_ends_with("music.youtube.com", "youtube.com")` is true;
/// `host_ends_with("notyoutube.com", "youtube.com")` is false because the character
/// before the suffix must be a dot.
fn host_ends_with(host: &str, domain: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.len() < domain.len() {
        return false;
    }
    if host.len() == domain.len() {
        return host == domain;
    }
    host.ends_with(domain) && host.as_bytes()[host.len() - domain.len() - 1] == b'.'
}

/// A URL taken apart just far enough for the policy above.
///
/// Written by hand rather than pulled from a crate: the parse has to be *stricter* than
/// a browser's (no automatic dot-segment removal, no default port games), and
/// `#![forbid(unsafe_code)]` plus no new dependency keeps the attack surface small.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedUrl<'a> {
    scheme: &'a str,
    host: Option<&'a str>,
}

impl<'a> ParsedUrl<'a> {
    /// Parses `scheme://[userinfo@]host[:port]/path?query#fragment`.
    fn parse(url: &'a str) -> Option<Self> {
        // Browsers treat `\` as `/` in special schemes, so a hand parser that does not
        // reject it can be made to see a trusted host where the browser sees an attacker
        // host (`https://evil.test\@youtube.com/`). Control characters are refused for the
        // same reason: browsers strip them before parsing.
        if url.bytes().any(|byte| byte == b'\\' || byte < 0x20 || byte == 0x7f) {
            return None;
        }
        let (scheme, rest) = url.split_once(':')?;
        if scheme.is_empty() || !scheme.bytes().all(is_scheme_byte) {
            return None;
        }
        let rest = rest.strip_prefix("//")?;
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if authority.contains('%') {
            return None;
        }
        // Userinfo is deliberately dropped: it must never influence the host decision.
        let host_port = match authority.rsplit_once('@') {
            Some((_, after)) => after,
            None => authority,
        };
        let host = if let Some(after_bracket) = host_port.strip_prefix('[') {
            // IPv6 literal; keep the brackets off but the text intact.
            after_bracket.split_once(']').map(|(inside, _)| inside)
        } else {
            Some(host_port.split(':').next().unwrap_or(host_port))
        };
        Some(Self { scheme, host: host.filter(|host| !host.is_empty()) })
    }

    fn scheme_allowed(&self) -> bool {
        self.scheme.eq_ignore_ascii_case("https") || self.scheme.eq_ignore_ascii_case("http")
    }

    fn host(&self) -> Option<&'a str> {
        self.host
    }
}

fn is_scheme_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'-' || byte == b'.'
}

/// Opens `url` in the user's browser, if `policy` allows it.
///
/// The single entry point a front end should use: a denied URL is an error the caller can
/// log, and nothing below this line ever hands an unvetted string to a shell.
pub fn open_external(url: &str, policy: ExternalLinkPolicy) -> Result<(), ytm_core::CoreError> {
    match policy.verdict(url) {
        ExternalLinkVerdict::Open => open_with_policy(url),
        ExternalLinkVerdict::Deny(reason) => {
            Err(ytm_core::CoreError::InvalidArgument(format!("refusing to open {url}: {reason}")))
        }
    }
}

/// The program the OS uses to open a URL in the user's browser, per platform.
///
/// Only reached after [`ExternalLinkPolicy::allows`] said yes, so the argument is always
/// an `http(s)` URL and never something a shell would interpret: it is passed as a
/// single `argv` element (`/bin/sh` is never involved), which is what stops
/// `https://example.com/;rm -rf ~` from being interesting.
fn open_with_policy(url: &str) -> Result<(), ytm_core::CoreError> {
    #[cfg(target_os = "linux")]
    {
        crate::linux::external::open(url)
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_impl::external::open(url)
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::external::open(url)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        Err(ytm_core::CoreError::Unavailable("external browser"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_music_view_allow_list_is_the_originals_four_domains() {
        for allowed in [
            "https://music.youtube.com/watch?v=x",
            "https://www.youtube.com/signin",
            "https://accounts.google.com/ServiceLogin",
            "https://lh3.googleusercontent.com/abc",
            "https://yt3.ggpht.com/xyz",
            "https://google.com/",
            "https://youtube.com",
        ] {
            assert!(ExternalLinkPolicy::MusicView.allows(allowed), "{allowed} should be allowed");
        }
    }

    #[test]
    fn lookalike_hosts_are_denied() {
        for denied in [
            "https://notyoutube.com/watch",
            "https://youtube.com.attacker.test/",
            "https://attacker.test/youtube.com",
            "https://google.com.evil.test/",
            "https://ggpht.com.attacker.test/",
            "https://youtube.co/",
            "https://example.test/",
        ] {
            assert!(!ExternalLinkPolicy::MusicView.allows(denied), "{denied} should be denied");
        }
    }

    #[test]
    fn userinfo_cannot_smuggle_a_host() {
        // The userinfo names a trusted domain; the host is `attacker.test`.
        let smuggled = concat!("https://youtube.com", "@", "attacker.test/watch");
        assert_eq!(
            ExternalLinkPolicy::MusicView.verdict(smuggled),
            ExternalLinkVerdict::Deny(DenyReason::HostNotAllowed)
        );
        // …and the other way round it is still allowed, because the host really is ours.
        let honest = concat!("https://attacker.test", "@", "youtube.com/watch");
        assert_eq!(ExternalLinkPolicy::MusicView.verdict(honest), ExternalLinkVerdict::Open);
    }

    #[test]
    fn only_web_schemes_may_be_opened() {
        for denied in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox(1)",
            "smb://fileserver/share",
            "ftp://youtube.com/",
            "ytmd://play/abc",
            "chrome://settings",
            "about:blank",
            "  ",
            "not a url",
        ] {
            assert!(!ExternalLinkPolicy::MusicView.allows(denied), "{denied} should be denied");
        }
        assert!(ExternalLinkPolicy::MusicView.allows("http://youtube.com/"));
    }

    #[test]
    fn the_settings_window_opens_no_url() {
        for denied in ["https://github.com/", "https://music.youtube.com/", "file:///etc/passwd"] {
            assert!(!ExternalLinkPolicy::Settings.allows(denied), "{denied} should be denied");
        }
    }

    #[test]
    fn changelog_opens_only_https_github_release_links() {
        for allowed in [
            "https://github.com/example/app/releases/tag/v2.1.0",
            "https://www.github.com/example/app/releases",
        ] {
            assert!(ExternalLinkPolicy::Changelog.allows(allowed), "{allowed}");
        }
        for denied in [
            "http://github.com/example/app/releases/tag/v2.1.0",
            "https://api.github.com/repos",
            "https://github.com.evil.test/",
            "https://evil.github.com/",
            "https://github.com@evil.test/",
            "file:///etc/passwd",
        ] {
            assert!(!ExternalLinkPolicy::Changelog.allows(denied), "{denied}");
        }
        // The music-view and settings policies are not loosened.
        assert!(!ExternalLinkPolicy::MusicView.allows("https://github.com/example/app"));
        assert!(!ExternalLinkPolicy::Settings.allows("https://github.com/example/app/issues"));
    }

    #[test]
    fn deny_all_denies_everything() {
        assert!(!ExternalLinkPolicy::DenyAll.allows("https://youtube.com/"));
        assert_eq!(
            ExternalLinkPolicy::DenyAll.verdict("https://youtube.com/"),
            ExternalLinkVerdict::Deny(DenyReason::HostNotAllowed)
        );
    }

    #[test]
    fn reasons_are_specific() {
        assert_eq!(
            ExternalLinkPolicy::MusicView.verdict("ftp://youtube.com/file"),
            ExternalLinkVerdict::Deny(DenyReason::SchemeNotAllowed)
        );
        assert_eq!(
            ExternalLinkPolicy::MusicView.verdict("mailto:someone"),
            ExternalLinkVerdict::Deny(DenyReason::Unparsable)
        );
        assert_eq!(
            ExternalLinkPolicy::MusicView.verdict("https:///nohost"),
            ExternalLinkVerdict::Deny(DenyReason::EmptyHost)
        );
        assert_eq!(
            ExternalLinkPolicy::MusicView.verdict("nonsense"),
            ExternalLinkVerdict::Deny(DenyReason::Unparsable)
        );
        assert_eq!(
            ExternalLinkPolicy::MusicView.verdict("https://attacker.test/"),
            ExternalLinkVerdict::Deny(DenyReason::HostNotAllowed)
        );
    }

    #[test]
    fn suffix_matching_needs_a_dot_boundary() {
        assert!(host_ends_with("youtube.com", "youtube.com"));
        assert!(host_ends_with("music.youtube.com", "youtube.com"));
        assert!(host_ends_with("MUSIC.YouTube.COM", "youtube.com"));
        assert!(host_ends_with("music.youtube.com.", "youtube.com"));
        assert!(!host_ends_with("notyoutube.com", "youtube.com"));
        assert!(!host_ends_with("youtube.co", "youtube.com"));
        assert!(!host_ends_with("", "youtube.com"));
    }

    #[test]
    fn backslash_and_control_character_authority_smuggling_is_denied() {
        for denied in [
            "https://evil.test\\@youtube.com/",
            "https://youtube.com\\evil.test/",
            "https://youtube.com\t@evil.test/",
            "https://youtube.com\r\n.evil.test/",
            "https://youtube.com%2f@evil.test/",
        ] {
            assert!(
                !ExternalLinkPolicy::MusicView.allows(denied),
                "{denied} must not bypass the host allow-list"
            );
        }
    }

    #[test]
    fn ports_and_ipv6_literals_parse() {
        assert!(ExternalLinkPolicy::MusicView.allows("https://music.youtube.com:443/watch"));
        assert_eq!(
            ExternalLinkPolicy::MusicView.verdict("https://[::1]/"),
            ExternalLinkVerdict::Deny(DenyReason::HostNotAllowed)
        );
    }

    #[test]
    fn shell_metacharacters_stay_inside_the_url() {
        // The whole string is one argv element; it is refused only if the host is wrong.
        assert!(ExternalLinkPolicy::MusicView.allows("https://youtube.com/a;rm -rf ~"));
        assert!(!ExternalLinkPolicy::MusicView.allows("https://x.test/;rm -rf ~"));
    }

    #[test]
    fn open_refuses_what_the_policy_refuses() {
        let error = open_external("file:///etc/passwd", ExternalLinkPolicy::MusicView).unwrap_err();
        assert!(matches!(error, ytm_core::CoreError::InvalidArgument(_)));
        let error =
            open_external("https://attacker.test/", ExternalLinkPolicy::MusicView).unwrap_err();
        assert!(matches!(error, ytm_core::CoreError::InvalidArgument(_)));
        let error = open_external("https://youtube.com/", ExternalLinkPolicy::DenyAll).unwrap_err();
        assert!(matches!(error, ytm_core::CoreError::InvalidArgument(_)));
    }
}

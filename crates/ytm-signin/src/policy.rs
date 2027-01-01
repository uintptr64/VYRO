//! Which top-level pages the sign-in view may show.

/// Google's supported_domains list; only `accounts.<domain>` of each is allowed
/// (the sign-in hands its cookies on through the user's country domain).
const GOOGLE_ACCOUNT_DOMAINS: &[&str] = &[
    ".google.com",
    ".google.ad",
    ".google.ae",
    ".google.com.af",
    ".google.com.ag",
    ".google.al",
    ".google.am",
    ".google.co.ao",
    ".google.com.ar",
    ".google.as",
    ".google.at",
    ".google.com.au",
    ".google.az",
    ".google.ba",
    ".google.com.bd",
    ".google.be",
    ".google.bf",
    ".google.bg",
    ".google.com.bh",
    ".google.bi",
    ".google.bj",
    ".google.com.bn",
    ".google.com.bo",
    ".google.com.br",
    ".google.bs",
    ".google.bt",
    ".google.co.bw",
    ".google.by",
    ".google.com.bz",
    ".google.ca",
    ".google.cd",
    ".google.cf",
    ".google.cg",
    ".google.ch",
    ".google.ci",
    ".google.co.ck",
    ".google.cl",
    ".google.cm",
    ".google.cn",
    ".google.com.co",
    ".google.co.cr",
    ".google.com.cu",
    ".google.cv",
    ".google.com.cy",
    ".google.cz",
    ".google.de",
    ".google.dj",
    ".google.dk",
    ".google.dm",
    ".google.com.do",
    ".google.dz",
    ".google.com.ec",
    ".google.ee",
    ".google.com.eg",
    ".google.es",
    ".google.com.et",
    ".google.fi",
    ".google.com.fj",
    ".google.fm",
    ".google.fr",
    ".google.ga",
    ".google.ge",
    ".google.gg",
    ".google.com.gh",
    ".google.com.gi",
    ".google.gl",
    ".google.gm",
    ".google.gr",
    ".google.com.gt",
    ".google.gy",
    ".google.com.hk",
    ".google.hn",
    ".google.hr",
    ".google.ht",
    ".google.hu",
    ".google.co.id",
    ".google.ie",
    ".google.co.il",
    ".google.im",
    ".google.co.in",
    ".google.iq",
    ".google.is",
    ".google.it",
    ".google.je",
    ".google.com.jm",
    ".google.jo",
    ".google.co.jp",
    ".google.co.ke",
    ".google.com.kh",
    ".google.ki",
    ".google.kg",
    ".google.co.kr",
    ".google.com.kw",
    ".google.kz",
    ".google.la",
    ".google.com.lb",
    ".google.li",
    ".google.lk",
    ".google.co.ls",
    ".google.lt",
    ".google.lu",
    ".google.lv",
    ".google.com.ly",
    ".google.co.ma",
    ".google.md",
    ".google.me",
    ".google.mg",
    ".google.mk",
    ".google.ml",
    ".google.com.mm",
    ".google.mn",
    ".google.com.mt",
    ".google.mu",
    ".google.mv",
    ".google.mw",
    ".google.com.mx",
    ".google.com.my",
    ".google.co.mz",
    ".google.com.na",
    ".google.com.ng",
    ".google.com.ni",
    ".google.ne",
    ".google.nl",
    ".google.no",
    ".google.com.np",
    ".google.nr",
    ".google.nu",
    ".google.co.nz",
    ".google.com.om",
    ".google.com.pa",
    ".google.com.pe",
    ".google.com.pg",
    ".google.com.ph",
    ".google.com.pk",
    ".google.pl",
    ".google.pn",
    ".google.com.pr",
    ".google.ps",
    ".google.pt",
    ".google.com.py",
    ".google.com.qa",
    ".google.ro",
    ".google.ru",
    ".google.rw",
    ".google.com.sa",
    ".google.com.sb",
    ".google.sc",
    ".google.se",
    ".google.com.sg",
    ".google.sh",
    ".google.si",
    ".google.sk",
    ".google.com.sl",
    ".google.sn",
    ".google.so",
    ".google.sm",
    ".google.sr",
    ".google.st",
    ".google.com.sv",
    ".google.td",
    ".google.tg",
    ".google.co.th",
    ".google.com.tj",
    ".google.tl",
    ".google.tm",
    ".google.tn",
    ".google.to",
    ".google.com.tr",
    ".google.tt",
    ".google.com.tw",
    ".google.co.tz",
    ".google.com.ua",
    ".google.co.ug",
    ".google.co.uk",
    ".google.com.uy",
    ".google.co.uz",
    ".google.com.vc",
    ".google.co.ve",
    ".google.co.vi",
    ".google.com.vn",
    ".google.vu",
    ".google.ws",
    ".google.rs",
    ".google.co.za",
    ".google.co.zm",
    ".google.co.zw",
    ".google.cat",
];

/// Exact hosts of the sign-in flow besides `accounts.<google domain>`.
const HOSTS: &[&str] = &[
    "accounts.youtube.com",
    "music.youtube.com",
    "www.youtube.com",
    "consent.youtube.com",
    "consent.google.com",
    "gds.google.com",
];

/// Where the flow starts.
pub const SIGN_IN_URL: &str = "https://accounts.google.com/ServiceLogin?service=youtube&continue=https%3A%2F%2Fmusic.youtube.com%2F";

/// The host of an `https` URL with no user info and no unusual port.
pub fn https_host(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.strip_suffix(":443").unwrap_or(authority);
    let valid =
        !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
    valid.then(|| host.to_ascii_lowercase())
}

/// Whether the view may navigate to `url`.
pub fn allowed(url: &str) -> bool {
    let Some(host) = https_host(url) else { return false };
    HOSTS.contains(&host.as_str())
        || host
            .strip_prefix("accounts")
            .is_some_and(|domain| GOOGLE_ACCOUNT_DOMAINS.contains(&domain))
}

/// Whether a refused link may be handed to the default browser: web links only.
pub fn external(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

/// Whether this is the page sign-in ends on.
pub fn is_music(url: &str) -> bool {
    https_host(url).as_deref() == Some("music.youtube.com")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_sign_in_hosts_are_allowed() {
        for url in [
            SIGN_IN_URL,
            "https://accounts.google.co.za/accounts/SetSID",
            "https://music.youtube.com/",
            "https://consent.youtube.com/m",
            "https://accounts.google.com:443/v3/signin/challenge/pk",
        ] {
            assert!(allowed(url), "{url}");
        }
        for url in [
            "http://accounts.google.com/",
            "https://google.com/",
            "https://support.google.com/accounts",
            "https://evilaccounts.google.com/",
            "https://accounts.google.com.evil.test/",
            "https://accounts.google.com@evil.test/",
            "https://evil.test/?u=https://accounts.google.com/",
            "https://accounts.google.com:8443/",
            "data:text/html,x",
            "file:///c:/x",
        ] {
            assert!(!allowed(url), "{url}");
        }
    }
}

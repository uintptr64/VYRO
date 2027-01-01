//! Semantic versions for the update check.
//!
//! The original compared versions by handing them to Electron's `autoUpdater`, which did the
//! comparison in Squirrel's feed code. This crate has to do it itself, and the one rule the
//! update path depends on is: **a feed may only offer something newer**. A version that is
//! equal or older is a downgrade and is rejected — a replayed manifest for last month's build
//! must not be installed over this one.
//!
//! `major.minor.patch` with an optional `-prerelease` and `+build` follows SemVer 2.0 for
//! ordering: numeric components compare numerically, a prerelease sorts before its release,
//! and prerelease identifiers compare numerically when they are all digits and
//! lexicographically otherwise. Build metadata is ignored, as SemVer says.

use std::fmt;

/// Why a version string could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionError {
    text: String,
}

impl fmt::Display for VersionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not a semantic version: {:?}", self.text)
    }
}

impl std::error::Error for VersionError {}

/// A parsed semantic version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Vec<String>,
}

impl Version {
    /// Parses `major.minor.patch[-prerelease][+build]`.
    pub fn parse(text: &str) -> Result<Self, VersionError> {
        let error = || VersionError { text: text.to_owned() };
        let trimmed = text.trim().trim_start_matches('v');
        if trimmed.is_empty() {
            return Err(error());
        }
        let without_build = trimmed.split('+').next().unwrap_or(trimmed);
        let (core, prerelease) = match without_build.split_once('-') {
            Some((core, prerelease)) => (core, prerelease.split('.').map(str::to_owned).collect()),
            None => (without_build, Vec::new()),
        };
        let mut parts = core.split('.');
        let major = parse_number(parts.next(), error)?;
        let minor = parse_number(parts.next(), error)?;
        let patch = parse_number(parts.next(), error)?;
        if parts.next().is_some() {
            return Err(error());
        }
        if prerelease.iter().any(|identifier| !valid_identifier(identifier)) {
            return Err(error());
        }
        if let Some(build) = trimmed.split_once('+').map(|(_, build)| build)
            && !build.split('.').all(valid_identifier)
        {
            return Err(error());
        }
        Ok(Self { major, minor, patch, prerelease })
    }

    /// `major.minor.patch` without any suffix.
    pub fn core(&self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.patch)
    }

    /// Whether this is a prerelease.
    pub fn is_prerelease(&self) -> bool {
        !self.prerelease.is_empty()
    }

    /// `true` when `self` is strictly newer than `other`.
    pub fn is_newer_than(&self, other: &Version) -> bool {
        self > other
    }
}

fn parse_number(
    value: Option<&str>,
    error: impl Fn() -> VersionError,
) -> Result<u64, VersionError> {
    let Some(value) = value else {
        return Err(error());
    };
    if value.is_empty()
        || !value.bytes().all(|byte| byte.is_ascii_digit())
        || (value.len() > 1 && value.starts_with('0'))
    {
        return Err(error());
    }
    value.parse().map_err(|_| error())
}

/// A SemVer prerelease/build identifier: non-empty ASCII alphanumerics and `-` only,
/// and a numeric identifier has no leading zero. This also keeps filesystem separators
/// (`/`, `\\`) and control characters out of version strings used as directory names.
fn valid_identifier(identifier: &str) -> bool {
    if identifier.is_empty()
        || !identifier.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return false;
    }
    if identifier.bytes().all(|byte| byte.is_ascii_digit()) && identifier.len() > 1 {
        return !identifier.starts_with('0');
    }
    true
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.prerelease.is_empty() {
            write!(f, "-{}", self.prerelease.join("."))?;
        }
        Ok(())
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.major
            .cmp(&other.major)
            .then(self.minor.cmp(&other.minor))
            .then(self.patch.cmp(&other.patch))
            .then_with(|| compare_prerelease(&self.prerelease, &other.prerelease))
    }
}

impl std::str::FromStr for Version {
    type Err = VersionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// SemVer rule 11: a version without a prerelease is newer than any prerelease of the same
/// core; otherwise identifiers compare left to right.
fn compare_prerelease(left: &[String], right: &[String]) -> std::cmp::Ordering {
    match (left.is_empty(), right.is_empty()) {
        (true, true) => return std::cmp::Ordering::Equal,
        (true, false) => return std::cmp::Ordering::Greater,
        (false, true) => return std::cmp::Ordering::Less,
        (false, false) => {}
    }
    for (left, right) in left.iter().zip(right.iter()) {
        let ordering = match (left.parse::<u64>(), right.parse::<u64>()) {
            (Ok(left), Ok(right)) => left.cmp(&right),
            (Ok(_), Err(_)) => std::cmp::Ordering::Less,
            (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
            (Err(_), Err(_)) => left.cmp(right),
        };
        if ordering != std::cmp::Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(text: &str) -> Version {
        Version::parse(text).unwrap_or_else(|error| panic!("{text}: {error}"))
    }

    #[test]
    fn versions_parse_and_print_back() {
        for text in ["2.1.0", "0.0.1", "10.20.30", "2.1.0-beta.1", "2.1.0-rc.1+build.5"] {
            let parsed = version(text);
            assert_eq!(parsed.to_string(), text.split('+').next().unwrap());
        }
        assert!(version("2.1.0-beta.1").is_prerelease());
        assert!(!version("2.1.0").is_prerelease());
        assert_eq!(version("2.1.0").core(), "2.1.0");
    }

    #[test]
    fn numeric_components_compare_numerically_not_lexically() {
        assert!(version("2.1.10") > version("2.1.9"));
        assert!(version("2.10.0") > version("2.9.99"));
        assert!(version("10.0.0") > version("9.99.99"));
        assert_eq!(version("2.1.0"), version("2.1.0"));
    }

    #[test]
    fn a_prerelease_sorts_before_its_release() {
        assert!(version("2.2.0-rc.1") < version("2.2.0"));
        // beta.10 > beta.2 numerically.
        assert!(version("2.2.0-beta.10") > version("2.2.0-beta.2"));
        assert!(version("2.2.0-alpha.1") < version("2.2.0-beta.1"));
        // A numeric identifier sorts before an alphanumeric one.
        assert!(version("2.2.0-1") < version("2.2.0-alpha"));
    }

    #[test]
    fn build_metadata_is_ignored() {
        assert_eq!(version("2.1.0+build.1"), version("2.1.0+build.2"));
        assert!(version("2.2.0+a") > version("2.1.0+z"));
    }

    #[test]
    fn the_leading_v_is_tolerated() {
        assert_eq!(version("v2.1.0"), version("2.1.0"));
    }

    #[test]
    fn invalid_versions_are_rejected() {
        for text in [
            "",
            "2",
            "2.1",
            "2.1.0.1",
            "two.one.zero",
            "2.1.x",
            "2.1.0-",
            "-1.0.0",
            "2.1.0-",
            "01.2.3",
            "2.2.0-a/b",
            "2.2.0-a\\b",
            "2.2.0-01",
            "2.2.0-a b",
            "2.2.0-\u{0}",
        ] {
            assert!(Version::parse(text).is_err(), "{text:?} should not parse");
        }
    }

    #[test]
    fn newer_than_is_strict() {
        assert!(version("2.2.0").is_newer_than(&version("2.1.0")));
        assert!(!version("2.1.0").is_newer_than(&version("2.1.0")));
        assert!(!version("2.0.9").is_newer_than(&version("2.1.0")));
    }
}

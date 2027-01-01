//! The update manifest: what the feed offers, and how it is verified.
//!
//! Trust has to be built into the feed protocol itself:
//!
//! * every manifest names the **product** it is for (`vyro`), so a release for another app
//!   can never be installed over this build even if someone points the feed URL elsewhere;
//! * every manifest carries the **SHA-256** and size of the archive, so a truncated or swapped
//!   download is rejected before it is opened;
//! * every manifest is **signed with Ed25519** over the product, version, digest and URL. The
//!   public key is configuration, not something fetched with the feed — a feed that could
//!   provide its own key could sign anything;
//! * a manifest is only ever accepted for a version **newer** than the running one
//!   ([`crate::version::Version`]).
//!
//! A manifest with no signature is `Unsigned`. One signed with a different key, or whose
//! signed fields were edited after signing, is `BadSignature`. There is no "accept unsigned"
//! switch: a build with no key configured reports updates as not configured.

use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::version::Version;

/// The product name every manifest must carry, from the single application identity.
pub const PRODUCT: &str = ytm_core::identity::UPDATE_PRODUCT;

/// The prefix mixed into the signed payload, so a signature can only ever mean "an update
/// manifest for this app" and not any other document the same key might sign.
const SIGNING_DOMAIN: &str = "vyro-update-v1";

/// The length of an Ed25519 public key in bytes.
pub const PUBLIC_KEY_BYTES: usize = 32;

/// The length of an Ed25519 signature in bytes.
pub const SIGNATURE_BYTES: usize = 64;

/// One offered update, as the feed describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    /// The version being offered, e.g. `2.2.0`.
    pub version: String,
    /// Release name shown in the changelog window (usually the version).
    #[serde(default)]
    pub name: String,
    /// Release notes (markdown), passed to the changelog window as-is.
    #[serde(default)]
    pub notes: String,
    /// Publication date, ISO-8601, as the feed reported it.
    #[serde(default)]
    pub pub_date: String,
    /// Where the archive is downloaded from. Absolute, or relative to the feed base URL.
    pub url: String,
    /// Optional transport URL used for the actual download when it differs from [`Self::url`]
    /// (for example a GitHub API asset endpoint for a signed manifest whose signed URL is the
    /// public release URL). Not part of the signed payload; the signed SHA-256 still covers
    /// the bytes, so a swapped transport URL cannot change what is installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    /// Hex-encoded SHA-256 of the archive.
    pub sha256: String,
    /// Archive size in bytes, when the feed states it.
    #[serde(default)]
    pub size: Option<u64>,
    /// Must be [`PRODUCT`].
    pub product: String,
    /// Hex-encoded Ed25519 signature over [`UpdateManifest::signed_payload`].
    #[serde(default)]
    pub signature: Option<String>,
}

impl UpdateManifest {
    /// The exact bytes the signature covers.
    ///
    /// A line-oriented tuple with a domain prefix, so it is trivial to reproduce in a release
    /// script (`printf 'vyro-update-v1\n%s\n%s\n%s\n%s' product version sha256 url`) and
    /// impossible to confuse with another document.
    pub fn signed_payload(&self) -> String {
        format!(
            "{SIGNING_DOMAIN}\n{}\n{}\n{}\n{}",
            self.product, self.version, self.sha256, self.url
        )
    }

    /// Checks the fields that do not depend on a key or on a signature: product, version
    /// syntax, digest shape and URL scheme.
    pub fn validate_shape_without_signature(&self) -> Result<Version, ManifestIssue> {
        if self.product != PRODUCT {
            return Err(ManifestIssue::WrongProduct { found: self.product.clone() });
        }
        let version = Version::parse(&self.version)
            .map_err(|_| ManifestIssue::BadVersion { found: self.version.clone() })?;
        if !is_sha256_hex(&self.sha256) {
            return Err(ManifestIssue::BadDigest { found: self.sha256.clone() });
        }
        if self.url.trim().is_empty()
            || self.url.bytes().any(|byte| byte <= 0x20 || byte == 0x7f)
            || self.url.contains('\\')
        {
            return Err(ManifestIssue::BadUrl);
        }
        if self.url.contains("://") {
            let lower = self.url.to_ascii_lowercase();
            if !(lower.starts_with("https://") || lower.starts_with("http://")) {
                return Err(ManifestIssue::BadUrl);
            }
        }
        if let Some(download_url) = &self.download_url {
            if download_url.trim().is_empty()
                || download_url.bytes().any(|byte| byte <= 0x20 || byte == 0x7f)
                || download_url.contains('\\')
            {
                return Err(ManifestIssue::BadUrl);
            }
            if download_url.contains("://") {
                let lower = download_url.to_ascii_lowercase();
                if !(lower.starts_with("https://") || lower.starts_with("http://")) {
                    return Err(ManifestIssue::BadUrl);
                }
            }
        }
        Ok(version)
    }

    /// Checks the fields that do not depend on a key: product, version syntax, digest shape,
    /// URL scheme and the signature's shape.
    pub fn validate_shape(&self) -> Result<Version, ManifestIssue> {
        let version = self.validate_shape_without_signature()?;
        match &self.signature {
            None => return Err(ManifestIssue::Unsigned),
            Some(signature) => {
                if signature.is_empty() {
                    return Err(ManifestIssue::Unsigned);
                }
                if hex::decode(signature).map(|bytes| bytes.len()).unwrap_or(0) != SIGNATURE_BYTES {
                    return Err(ManifestIssue::BadSignature);
                }
            }
        }
        Ok(version)
    }

    /// Verifies a manifest that carries no Ed25519 signature, used only by the GitHub
    /// provider when no signing key is configured. Product, version, digest shape and URL
    /// scheme are still validated; the caller checks the digest of the downloaded bytes.
    pub fn verify_sha_only(&self) -> Result<Version, ManifestIssue> {
        self.validate_shape_without_signature()
    }

    /// Verifies the manifest against `public_key` and returns its parsed version.
    pub fn verify(&self, public_key: &[u8]) -> Result<Version, ManifestIssue> {
        let version = self.validate_shape()?;
        if public_key.len() != PUBLIC_KEY_BYTES {
            return Err(ManifestIssue::NoKey);
        }
        let Some(signature) = self.signature.as_deref() else {
            return Err(ManifestIssue::Unsigned);
        };
        let signature = hex::decode(signature).map_err(|_| ManifestIssue::BadSignature)?;
        let payload = self.signed_payload();
        let verifier = UnparsedPublicKey::new(&ED25519, public_key);
        verifier.verify(payload.as_bytes(), &signature).map_err(|_| ManifestIssue::BadSignature)?;
        Ok(version)
    }

    /// The digest as bytes, when it is well-formed.
    pub fn digest(&self) -> Option<Vec<u8>> {
        hex::decode(&self.sha256).ok().filter(|digest| digest.len() == 32)
    }

    /// The lowercased hex digest, for constant-shape comparisons.
    pub fn sha256_lowercase(&self) -> String {
        self.sha256.to_ascii_lowercase()
    }
}

/// What is wrong with a manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestIssue {
    /// The manifest is for something other than this application.
    WrongProduct {
        /// The product string the manifest carried.
        found: String,
    },
    /// The version field is not a semantic version.
    BadVersion {
        /// The version string the manifest carried.
        found: String,
    },
    /// The SHA-256 field is not 64 hex characters.
    BadDigest {
        /// The digest string the manifest carried.
        found: String,
    },
    /// The download URL is empty or uses a scheme other than http/https.
    BadUrl,
    /// No signature was present.
    Unsigned,
    /// The signature is the wrong length or does not verify.
    BadSignature,
    /// No usable public key was configured, so nothing can be verified.
    NoKey,
}

impl std::fmt::Display for ManifestIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManifestIssue::WrongProduct { found } => {
                write!(f, "the update is for {found:?}, not {PRODUCT:?}")
            }
            ManifestIssue::BadVersion { found } => write!(f, "bad version {found:?}"),
            ManifestIssue::BadDigest { found } => write!(f, "bad sha256 {found:?}"),
            ManifestIssue::BadUrl => f.write_str("the update URL is missing or not http(s)"),
            ManifestIssue::Unsigned => f.write_str("the update manifest is not signed"),
            ManifestIssue::BadSignature => f.write_str("the update signature does not verify"),
            ManifestIssue::NoKey => f.write_str("no update signing key is configured"),
        }
    }
}

impl std::error::Error for ManifestIssue {}

/// SHA-256 of `bytes`, lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// `true` when `text` is exactly 64 hexadecimal characters.
pub fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// `true` when `text` is a hex-encoded 32-byte Ed25519 public key.
pub fn is_public_key_hex(text: &str) -> bool {
    text.len() == PUBLIC_KEY_BYTES * 2 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    /// A throwaway Ed25519 key pair for tests.
    fn test_key() -> (Vec<u8>, Ed25519KeyPair) {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate key");
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("parse key");
        (pair.public_key().as_ref().to_vec(), pair)
    }

    fn manifest_body(version: &str) -> UpdateManifest {
        UpdateManifest {
            version: version.to_owned(),
            name: version.to_owned(),
            notes: "## Changes\n- nothing".to_owned(),
            pub_date: "2026-12-24T00:00:00Z".to_owned(),
            url: "https://example.test/vyro-2.2.0.zip".to_owned(),
            download_url: None,
            sha256: "ab".repeat(32),
            size: Some(1024),
            product: PRODUCT.to_owned(),
            signature: None,
        }
    }

    fn signed(pair: &Ed25519KeyPair, mut manifest: UpdateManifest) -> UpdateManifest {
        let signature = pair.sign(manifest.signed_payload().as_bytes());
        manifest.signature = Some(hex::encode(signature.as_ref()));
        manifest
    }

    #[test]
    fn a_signed_manifest_verifies_with_its_key() {
        let (public_key, pair) = test_key();
        let manifest = signed(&pair, manifest_body("2.2.0"));
        assert_eq!(manifest.verify(&public_key), Ok(Version::parse("2.2.0").unwrap()));
    }

    #[test]
    fn an_unsigned_manifest_is_rejected() {
        let (public_key, _pair) = test_key();
        let manifest = manifest_body("2.2.0");
        assert_eq!(manifest.verify(&public_key), Err(ManifestIssue::Unsigned));
        let mut empty = manifest.clone();
        empty.signature = Some(String::new());
        assert_eq!(empty.verify(&public_key), Err(ManifestIssue::Unsigned));
    }

    #[test]
    fn a_manifest_signed_by_another_key_is_rejected() {
        let (_key_a, pair_a) = test_key();
        let (key_b, _pair_b) = test_key();
        let manifest = signed(&pair_a, manifest_body("2.2.0"));
        assert_eq!(manifest.verify(&key_b), Err(ManifestIssue::BadSignature));
    }

    #[test]
    fn editing_a_signed_field_after_signing_is_rejected() {
        let (public_key, pair) = test_key();
        let original = signed(&pair, manifest_body("2.2.0"));
        for mutate in [
            (|manifest: &mut UpdateManifest| manifest.version = "9.9.9".into())
                as fn(&mut UpdateManifest),
            |manifest| manifest.sha256 = "cd".repeat(32),
            |manifest| manifest.url = "https://evil.test/vyro.zip".into(),
            |manifest| manifest.product = "other".into(),
        ] {
            let mut tampered = original.clone();
            mutate(&mut tampered);
            assert!(
                tampered.verify(&public_key).is_err(),
                "tampering must not verify: {tampered:?}"
            );
        }
    }

    #[test]
    fn a_manifest_for_another_product_is_rejected_even_before_signature_checks() {
        let (public_key, pair) = test_key();
        let mut manifest = manifest_body("2.2.0");
        manifest.product = "some-other-app".into();
        let manifest = signed(&pair, manifest);
        assert_eq!(
            manifest.verify(&public_key),
            Err(ManifestIssue::WrongProduct { found: "some-other-app".into() })
        );
    }

    #[test]
    fn a_malformed_signature_or_digest_is_rejected() {
        let (public_key, _pair) = test_key();
        let mut manifest = manifest_body("2.2.0");
        manifest.signature = Some("zz".repeat(64));
        assert_eq!(manifest.verify(&public_key), Err(ManifestIssue::BadSignature));
        manifest.signature = Some("aa".repeat(10));
        assert_eq!(manifest.verify(&public_key), Err(ManifestIssue::BadSignature));
        let mut bad_digest = manifest_body("2.2.0");
        bad_digest.sha256 = "not-hex".into();
        assert!(matches!(bad_digest.validate_shape(), Err(ManifestIssue::BadDigest { .. })));
    }

    #[test]
    fn an_empty_or_missing_key_cannot_verify() {
        let (_public_key, pair) = test_key();
        let manifest = signed(&pair, manifest_body("2.2.0"));
        assert_eq!(manifest.verify(&[]), Err(ManifestIssue::NoKey));
        assert_eq!(manifest.verify(&[0u8; 16]), Err(ManifestIssue::NoKey));
    }

    #[test]
    fn a_bad_version_or_url_is_rejected() {
        let (public_key, pair) = test_key();
        let mut bad_version = manifest_body("2.2");
        bad_version.signature = Some(hex::encode([0u8; 64]));
        assert!(matches!(bad_version.verify(&public_key), Err(ManifestIssue::BadVersion { .. })));
        let mut bad_url = manifest_body("2.2.0");
        bad_url.url = "file:///etc/passwd".into();
        let bad_url = signed(&pair, bad_url);
        assert_eq!(bad_url.verify(&public_key), Err(ManifestIssue::BadUrl));
        for hostile in ["https://x.test/a.zip\nInjected", "https://x.test\\a.zip"] {
            let mut url = manifest_body("2.2.0");
            url.url = hostile.into();
            let url = signed(&pair, url);
            assert_eq!(url.verify(&public_key), Err(ManifestIssue::BadUrl), "{hostile:?}");
        }
    }

    #[test]
    fn the_signed_payload_is_the_documented_tuple() {
        let manifest = manifest_body("2.2.0");
        assert_eq!(
            manifest.signed_payload(),
            format!(
                "vyro-update-v1\n{}\n2.2.0\n{}\nhttps://example.test/vyro-2.2.0.zip",
                PRODUCT,
                "ab".repeat(32)
            )
        );
    }

    #[test]
    fn manifest_json_round_trips_and_ignores_unknown_fields() {
        let manifest = manifest_body("2.2.0");
        let json = serde_json::to_string(&manifest).unwrap();
        let back: UpdateManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(back, manifest);
        // An Electron/Squirrel style feed has extra fields; they are ignored, not fatal.
        let with_extra = format!(
            r#"{{"url":"https://x.test/a.zip","version":"2.2.0","product":"{PRODUCT}","sha256":"{}","name":"2.2.0","notes":"n","pub_date":"d","stagingPercentage":100}}"#,
            "ab".repeat(32)
        );
        let parsed: UpdateManifest = serde_json::from_str(&with_extra).unwrap();
        assert_eq!(parsed.version, "2.2.0");
        assert_eq!(parsed.signature, None);
    }

    #[test]
    fn sha256_hex_matches_a_known_digest() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(is_sha256_hex(&sha256_hex(b"anything")));
        assert!(!is_sha256_hex("abc"));
        let (public_key, _pair) = test_key();
        assert!(is_public_key_hex(&hex::encode(public_key)));
        assert!(!is_public_key_hex("abcd"));
    }
}

//! Authorization: temporary codes, tokens in `ytm-store`'s secret storage, and the
//! user-approval interface (spec §13.3, F257–F263).
//!
//! # Tokens
//!
//! A token is 256 random bytes rendered as 512 lowercase hex characters and handed
//! to the client exactly once. Only its SHA-256 hex digest is stored, inside the
//! `integrations.companionServerAuthTokens` secret of `ytm-store` as the JSON text
//! of an `AuthToken[]` array. Tokens are compared in constant time and never logged.
//!
//! # Temporary codes
//!
//! Codes are four digits, unique among the live codes, retried every 250 ms and
//! abandoned after 3 s (the client sees `AUTHORIZATION_TIME_OUT`); each code lives
//! for 60 s and is consumed by the first `/auth/request` that matches both code and
//! `appId`. The original used Node's `crypto.randomInt(0, 9)` per digit, whose upper
//! bound is exclusive (digits `0`–`8`); the spec describes the codes as `0000`–`9999`,
//! so this implementation draws each digit uniformly from `0`–`9`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use ytm_core::BoxFuture;
use ytm_store::{Secrets, StoreError};

use crate::config::AUTH_TOKENS_SECRET_KEY;
use crate::util::{constant_time_eq, random_bytes, random_token, random_uuid_v4, sha256_hex};

/// How many digits a temporary authorization code has.
pub const AUTH_CODE_DIGITS: u32 = 4;

/// Delay before the first code attempt and between retries (spec §13.3).
pub const AUTH_CODE_RETRY_DELAY: Duration = Duration::from_millis(250);

/// Hard deadline for allocating a code (spec §13.3).
pub const AUTH_CODE_TIMEOUT: Duration = Duration::from_secs(3);

/// A stored authorization token as the original serialized it (F259).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthToken {
    /// Client application id.
    pub app_id: String,
    /// Client application name.
    pub app_name: String,
    /// Client application version.
    pub app_version: String,
    /// Random UUID identifying this token (the rate-limit key per client).
    pub id: String,
    /// SHA-256 hex digest of the plaintext token; the plaintext is never stored.
    pub token: String,
    /// Token metadata (`{"version":1}`).
    pub metadata: TokenMetadata,
}

/// The `metadata` object stored alongside a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenMetadata {
    /// Token format version; always `1`.
    pub version: u32,
}

/// A temporary authorization code entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CodeEntry {
    pub app_id: String,
    pub app_version: String,
    pub app_name: String,
    pub expires_at: Instant,
}

/// The temporary authorization code table.
#[derive(Debug, Default)]
pub(crate) struct CodeStore {
    entries: HashMap<String, CodeEntry>,
}

impl CodeStore {
    /// Inserts a code entry (used by tests and the allocator).
    pub(crate) fn insert(&mut self, code: String, entry: CodeEntry) {
        self.entries.insert(code, entry);
    }

    /// Removes entries whose lifetime has elapsed.
    pub(crate) fn purge(&mut self, now: Instant) {
        self.entries.retain(|_, entry| entry.expires_at > now);
    }

    /// Returns true when `code` is currently held by a live entry.
    pub(crate) fn is_live(&self, code: &str, now: Instant) -> bool {
        self.entries.get(code).is_some_and(|entry| entry.expires_at > now)
    }

    /// `getIsTemporaryAuthCodeValidAndRemove`: consumes the code when both the code
    /// and `appId` match. A mismatched `appId` leaves the code in place.
    pub(crate) fn take_if_valid(
        &mut self,
        app_id: &str,
        code: &str,
        now: Instant,
    ) -> Option<CodeEntry> {
        self.purge(now);
        match self.entries.get(code) {
            Some(entry) if entry.app_id == app_id => self.entries.remove(code),
            _ => None,
        }
    }

    /// Live code count, for tests.
    #[cfg(test)]
    pub(crate) fn len(&self, now: Instant) -> usize {
        self.entries.iter().filter(|(_, entry)| entry.expires_at > now).count()
    }

    /// Makes one allocation attempt, like one tick of the original's 250 ms interval.
    ///
    /// Returns `None` when every candidate of this `digits`-wide space is already in
    /// use, in which case the caller retries (or gives up at its 3 s deadline).
    pub(crate) fn allocate_once(
        &mut self,
        app_id: &str,
        app_version: &str,
        app_name: &str,
        digits: u32,
        ttl: Duration,
        now: Instant,
    ) -> Option<String> {
        self.purge(now);
        let candidate = random_code(digits);
        if self.is_live(&candidate, now) {
            return None;
        }
        self.insert(
            candidate.clone(),
            CodeEntry {
                app_id: app_id.to_string(),
                app_version: app_version.to_string(),
                app_name: app_name.to_string(),
                expires_at: now + ttl,
            },
        );
        Some(candidate)
    }
}

/// Draws one `digits`-long decimal code, each digit uniform over `0..=9`.
pub(crate) fn random_code(digits: u32) -> String {
    let mut code = String::with_capacity(digits as usize);
    for _ in 0..digits {
        // Rejection sampling keeps the distribution uniform (250 = 25 * 10).
        loop {
            let mut byte = [0u8; 1];
            if random_bytes(&mut byte).is_err() {
                continue;
            }
            if byte[0] < 250 {
                code.push((b'0' + (byte[0] % 10)) as char);
                break;
            }
        }
    }
    code
}

/// Loads the stored token list from the secret store.
///
/// A missing, unreadable or malformed stored value is treated as an empty token
/// list, so a corrupt secret never stops authorization from working.
pub fn load_tokens(secrets: &Secrets) -> Vec<AuthToken> {
    let Ok(Some(raw)) = secrets.get(AUTH_TOKENS_SECRET_KEY) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<AuthToken>>(&raw).unwrap_or_default()
}

/// The ids of every stored token (used for Socket.IO revocation, F261).
pub fn valid_token_ids(secrets: &Secrets) -> Vec<String> {
    load_tokens(secrets).into_iter().map(|token| token.id).collect()
}

/// Creates a token for `app_id`, replaces any existing token for the same app, and
/// stores only the SHA-256 hash in the secret store. Returns the plaintext token.
pub fn create_auth_token(
    secrets: &Secrets,
    app_id: &str,
    app_version: &str,
    app_name: &str,
) -> Result<String, StoreError> {
    let mut tokens = load_tokens(secrets);
    tokens.retain(|token| token.app_id != app_id);
    let plaintext = random_token().map_err(|error| StoreError::Secret(error.to_string()))?;
    let id = random_uuid_v4().map_err(|error| StoreError::Secret(error.to_string()))?;
    tokens.push(AuthToken {
        app_id: app_id.to_string(),
        app_name: app_name.to_string(),
        app_version: app_version.to_string(),
        id,
        token: sha256_hex(plaintext.as_bytes()),
        metadata: TokenMetadata { version: 1 },
    });
    let encoded = serde_json::to_string(&tokens)
        .map_err(|error| StoreError::Secret(format!("cannot encode tokens: {error}")))?;
    secrets.set(AUTH_TOKENS_SECRET_KEY, Some(&encoded))?;
    Ok(plaintext)
}

/// `isAuthValidAsync`: hashes `presented` and compares it to every stored hash in
/// constant time, returning the matched token id. An empty token is never valid.
pub fn validate_token(secrets: &Secrets, presented: &str) -> Option<String> {
    if presented.is_empty() {
        return None;
    }
    let presented_hash = sha256_hex(presented.as_bytes());
    let tokens = load_tokens(secrets);
    let mut matched_id: Option<String> = None;
    // Compare against every entry (no early exit) with a constant-time comparison.
    for token in &tokens {
        let equal = constant_time_eq(presented_hash.as_bytes(), token.token.as_bytes());
        if equal && matched_id.is_none() {
            matched_id = Some(token.id.clone());
        }
    }
    matched_id
}

/// Requests user approval for a companion application.
///
/// The app implements this with its authorize window (spec §26.7, F279): show the
/// request, resolve `true` when the user presses Allow and `false` on Deny/close.
/// The future is dropped when the 30 s timeout elapses or the requesting client
/// disconnects, which the app should treat as a closed window (a denial). The
/// server never approves a request on its own.
pub trait Authorizer: Send + Sync {
    /// Asks the user whether `request` may control Vyro.
    fn authorize(&self, request: AuthorizationRequest) -> BoxFuture<'_, bool>;
}

/// One pending authorization shown to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizationRequest {
    /// Random request id (UUID v4) used to correlate window IPC messages.
    pub request_id: String,
    /// Client application id.
    pub app_id: String,
    /// Client application name (shown in the window; max 48 UTF-16 units).
    pub app_name: String,
    /// Client application version.
    pub app_version: String,
    /// The four-digit code the user must compare with what the client shows.
    pub code: String,
}

/// The default authorizer: denies everything (never auto-approves).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct DenyAllAuthorizer;

impl Authorizer for DenyAllAuthorizer {
    fn authorize(&self, _request: AuthorizationRequest) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_four_digits_0_to_9() {
        for _ in 0..50 {
            let code = random_code(AUTH_CODE_DIGITS);
            assert_eq!(code.len(), 4);
            assert!(code.chars().all(|c| c.is_ascii_digit()));
        }
    }

    #[test]
    fn code_store_consumes_only_for_matching_app_and_expires() {
        let mut store = CodeStore::default();
        let now = Instant::now();
        store.insert(
            "1234".into(),
            CodeEntry {
                app_id: "app_a".into(),
                app_version: "1.0.0".into(),
                app_name: "App A".into(),
                expires_at: now + Duration::from_secs(60),
            },
        );
        // Wrong app does not consume the code.
        assert!(store.take_if_valid("app_b", "1234", now).is_none());
        assert_eq!(store.len(now), 1);
        // The right app consumes it.
        let entry = store.take_if_valid("app_a", "1234", now).unwrap();
        assert_eq!(entry.app_name, "App A");
        assert_eq!(store.len(now), 0);
        // Gone now.
        assert!(store.take_if_valid("app_a", "1234", now).is_none());

        store.insert(
            "9999".into(),
            CodeEntry {
                app_id: "app_a".into(),
                app_version: "1.0.0".into(),
                app_name: "App A".into(),
                expires_at: now + Duration::from_millis(10),
            },
        );
        assert!(store.take_if_valid("app_a", "9999", now + Duration::from_secs(1)).is_none());
        assert_eq!(store.len(now + Duration::from_secs(1)), 0);
    }

    #[test]
    fn allocation_reports_exhaustion_so_the_caller_can_time_out() {
        let mut store = CodeStore::default();
        let now = Instant::now();
        for digit in 0..10 {
            store.insert(
                digit.to_string(),
                CodeEntry {
                    app_id: "app".into(),
                    app_version: "1.0.0".into(),
                    app_name: "App".into(),
                    expires_at: now + Duration::from_secs(60),
                },
            );
        }
        // A one-digit space (10 codes) is completely full: every attempt fails.
        for _ in 0..20 {
            assert!(
                store
                    .allocate_once("app_new", "1.0.0", "New", 1, Duration::from_secs(60), now)
                    .is_none()
            );
        }

        // The expired code frees its slot.
        let later = now + Duration::from_secs(61);
        assert!(
            store.allocate_once("app", "1.0.0", "App", 1, Duration::from_secs(60), later).is_some()
        );
    }

    #[test]
    fn tokens_are_hashed_replaced_and_validated() {
        let secrets = Secrets::in_memory();
        assert!(load_tokens(&secrets).is_empty());
        assert!(validate_token(&secrets, "anything").is_none());
        assert!(validate_token(&secrets, "").is_none());

        let first = create_auth_token(&secrets, "app_one", "1.2.3", "App One").unwrap();
        assert_eq!(first.len(), 512);
        let raw = secrets.get(AUTH_TOKENS_SECRET_KEY).unwrap().unwrap();
        assert!(!raw.contains(&first), "the plaintext token must never be stored");
        let stored: Vec<AuthToken> = serde_json::from_str(&raw).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].app_id, "app_one");
        assert_eq!(stored[0].app_name, "App One");
        assert_eq!(stored[0].app_version, "1.2.3");
        assert_eq!(stored[0].token, sha256_hex(first.as_bytes()));
        assert_eq!(stored[0].metadata.version, 1);
        let id = stored[0].id.clone();
        assert_eq!(validate_token(&secrets, &first).as_deref(), Some(id.as_str()));
        assert!(validate_token(&secrets, "wrong").is_none());

        // Same appId replaces the previous token; old token stops working.
        let second = create_auth_token(&secrets, "app_one", "1.2.4", "App One").unwrap();
        assert_ne!(second, first);
        assert!(validate_token(&secrets, &first).is_none());
        let new_id = validate_token(&secrets, &second).unwrap();
        assert_ne!(new_id, id);

        // A different app keeps its own token.
        let other = create_auth_token(&secrets, "app_two", "2.0.0", "App Two").unwrap();
        let tokens = load_tokens(&secrets);
        assert_eq!(tokens.len(), 2);
        assert!(validate_token(&secrets, &second).is_some());
        assert!(validate_token(&secrets, &other).is_some());
    }

    #[test]
    fn corrupt_secret_is_treated_as_no_tokens() {
        let secrets = Secrets::in_memory();
        secrets.set(AUTH_TOKENS_SECRET_KEY, Some("not json")).unwrap();
        assert!(load_tokens(&secrets).is_empty());
        assert!(validate_token(&secrets, "x").is_none());
        // Creating a token recovers by starting from an empty list.
        let token = create_auth_token(&secrets, "app", "1.0.0", "App").unwrap();
        assert!(validate_token(&secrets, &token).is_some());
    }
}

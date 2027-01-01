//! The signed-in session, held in memory only.
//!
//! The cookie header is the credential that authenticates YouTube Music requests.
//! It must never be serialised, logged, sent to the companion API or included in a
//! crash report. This type deliberately has:
//!
//! * no `Serialize` / `Deserialize` (it cannot be written to a settings file by accident);
//! * no `Display` (it cannot be formatted into an error string by accident);
//! * a `Debug` implementation that prints sizes and booleans, never values.
//!
//! The app never persists a `Session` anywhere. The webview's own profile is the only
//! persistent cookie jar; when the classic-view webview is signed in, the main process
//! copies the cookies into memory for API requests and drops the `Session` when the
//! process exits or the user signs out. Do not add keyring/config/state persistence
//! for session cookies — that is a deliberate security rule (`docs/ARCHITECTURE.md` §7).

use std::fmt;

use crate::model::AccountProfile;

/// An authenticated YouTube Music session held only in memory.
#[derive(Clone)]
pub struct Session {
    cookie_header: String,
    account: Option<AccountProfile>,
    auth_user: u32,
    page_id: Option<String>,
    visitor_data: Option<String>,
    account_context_valid: bool,
}

impl Session {
    /// Builds a session from the `Cookie:` header value exported by the webview jar.
    ///
    /// The value is treated as opaque. It is logged nowhere and printed as a byte
    /// count in `Debug`.
    pub fn from_cookie_header(cookie_header: impl Into<String>) -> Self {
        Self {
            cookie_header: cookie_header.into(),
            account: None,
            auth_user: 0,
            page_id: None,
            visitor_data: None,
            // Manually built sessions (tests, offline demo) are treated as
            // context-valid; the player-host export explicitly marks a missing
            // or contradictory page context invalid.
            account_context_valid: true,
        }
    }

    /// The same session with other cookies.
    pub fn with_cookie_header(&self, cookie_header: impl Into<String>) -> Self {
        Self { cookie_header: cookie_header.into(), ..self.clone() }
    }

    /// Attaches the profile the session belongs to.
    pub fn with_account(mut self, account: AccountProfile) -> Self {
        self.account = Some(account);
        self
    }

    /// Sets the `X-Goog-AuthUser` session slot (`0` for the first account).
    pub fn with_auth_user(mut self, auth_user: u32) -> Self {
        self.auth_user = auth_user;
        self
    }

    /// Sets the brand-channel page id (`X-Goog-PageId`), when acting as one.
    pub fn with_page_id(mut self, page_id: impl Into<String>) -> Self {
        self.page_id = Some(page_id.into());
        self
    }

    /// Sets the account's `visitorData` value used for `X-Goog-Visitor-Id`.
    pub fn with_visitor_data(mut self, visitor_data: impl Into<String>) -> Self {
        self.visitor_data = Some(visitor_data.into());
        self
    }

    /// Records whether the page supplied a complete, consistent account context
    /// (`LOGGED_IN`, `SESSION_INDEX`, optional `DELEGATED_SESSION_ID`). A session
    /// with an invalid/missing context may be used for reads but writes must be
    /// refused until it is verified again.
    pub fn with_account_context_valid(mut self, valid: bool) -> Self {
        self.account_context_valid = valid;
        self
    }

    /// The raw cookie header value.
    ///
    /// **Secret.** Attach this only to requests whose host is a YouTube host. Never
    /// log it, include it in an error, or send it anywhere else.
    pub fn cookie_header(&self) -> &str {
        &self.cookie_header
    }

    /// Whether a cookie of the given name appears in the header (name comparison only).
    pub fn has_cookie(&self, name: &str) -> bool {
        self.cookie_header.split(';').any(|part| {
            part.trim().split_once('=').map(|(key, _)| key.trim() == name).unwrap_or(false)
        })
    }

    /// The account profile associated with the session, when known.
    pub fn account(&self) -> Option<&AccountProfile> {
        self.account.as_ref()
    }

    /// The `X-Goog-AuthUser` session slot.
    pub fn auth_user(&self) -> u32 {
        self.auth_user
    }

    /// The brand-channel page id, when acting as a brand channel.
    pub fn page_id(&self) -> Option<&str> {
        self.page_id.as_deref()
    }

    /// The account's visitor data, when known.
    pub fn visitor_data(&self) -> Option<&str> {
        self.visitor_data.as_deref()
    }

    /// Whether the page supplied a complete, consistent account context.
    pub fn account_context_valid(&self) -> bool {
        self.account_context_valid
    }

    /// Whether a non-empty cookie header is present.
    pub fn is_signed_in(&self) -> bool {
        !self.cookie_header.trim().is_empty()
    }
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("signed_in", &self.is_signed_in())
            .field("cookie_bytes", &self.cookie_header.len())
            .field("has_account", &self.account.is_some())
            .field("auth_user", &self.auth_user)
            .field("has_page_id", &self.page_id.is_some())
            .field("has_visitor_data", &self.visitor_data.is_some())
            .field("account_context_valid", &self.account_context_valid)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "SAPISID=super-secret-value-123; __Secure-3PSID=another-secret";

    #[test]
    fn debug_redacts_the_cookie_and_never_prints_values() {
        let session = Session::from_cookie_header(SECRET)
            .with_auth_user(2)
            .with_page_id("brand-page-id")
            .with_visitor_data("visitor-data-value");
        let debug = format!("{session:?}");
        assert!(!debug.contains("super-secret"));
        assert!(!debug.contains("SAPISID"));
        assert!(!debug.contains("another-secret"));
        assert!(!debug.contains("brand-page-id"));
        assert!(!debug.contains("visitor-data-value"));
        assert!(debug.contains(&format!("cookie_bytes: {}", SECRET.len())));
        assert!(debug.contains("auth_user: 2"));
    }

    #[test]
    fn cookie_inspection_is_name_based_and_trimmed() {
        let session = Session::from_cookie_header(SECRET);
        assert!(session.is_signed_in());
        assert!(session.has_cookie("SAPISID"));
        assert!(session.has_cookie("__Secure-3PSID"));
        assert!(!session.has_cookie("__Secure-3PAPISID"));
        assert!(!session.has_cookie("SAPISID=super-secret-value-123"));
        assert!(!Session::from_cookie_header("   ").is_signed_in());
    }

    #[test]
    fn cloning_keeps_the_same_value_and_debug_shape() {
        // `serde_json::to_string(&session)` and `format!("{session}")` must not
        // compile; the absence of Serialize and Display is part of the contract.
        let session = Session::from_cookie_header(SECRET);
        let clone = session.clone();
        assert_eq!(clone.cookie_header(), SECRET);
        assert_eq!(format!("{session:?}"), format!("{clone:?}"));
    }
}

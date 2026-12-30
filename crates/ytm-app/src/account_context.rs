//! What a sign-in source says about the signed-in account. Part of the
//! "session provided by sign-in" interface ([`crate::controller::HostControl`]).

use std::fmt;

use serde::{Deserialize, Serialize};

/// Largest `SESSION_INDEX` accepted from a page.
pub const MAX_SESSION_INDEX: u32 = 99;
/// Longest `DELEGATED_SESSION_ID` accepted from a page.
pub const MAX_DELEGATED_SESSION_ID_LEN: usize = 128;

/// Validated account context read from the page's own `ytcfg`.
///
/// The official page sends `X-Goog-AuthUser` from `SESSION_INDEX` and
/// `X-Goog-PageId` from `DELEGATED_SESSION_ID` when `LOGGED_IN` is true. Values
/// are validated and bounded before they leave the host; a missing or
/// contradictory context is marked `valid = false` and never logged with values.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageAccountContext {
    /// `ytcfg.LOGGED_IN` when the page states it.
    pub logged_in: Option<bool>,
    /// Validated `ytcfg.SESSION_INDEX` (`0..=99`), when present and valid.
    pub session_index: Option<u32>,
    /// Validated `ytcfg.DELEGATED_SESSION_ID`, when present and valid.
    pub delegated_session_id: Option<String>,
    /// `true` only when the page supplied a complete, consistent signed-in context.
    #[serde(default)]
    pub valid: bool,
}

impl fmt::Debug for PageAccountContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageAccountContext")
            .field("logged_in", &self.logged_in)
            .field("has_session_index", &self.session_index.is_some())
            .field("has_delegated_session_id", &self.delegated_session_id.is_some())
            .field("valid", &self.valid)
            .finish()
    }
}

impl PageAccountContext {
    /// Validates raw page values without logging or retaining invalid values.
    pub fn validated(
        logged_in: Option<bool>,
        session_index_raw: Option<&str>,
        delegated_session_id_raw: Option<&str>,
    ) -> Self {
        let mut valid = true;
        let session_index = match session_index_raw {
            Some(raw) => {
                let trimmed = raw.trim();
                let parsed = if !raw.bytes().any(|byte| byte.is_ascii_control())
                    && !trimmed.is_empty()
                    && trimmed.len() <= 2
                    && trimmed.bytes().all(|byte| byte.is_ascii_digit())
                {
                    trimmed.parse::<u32>().ok().filter(|value| *value <= MAX_SESSION_INDEX)
                } else {
                    None
                };
                if parsed.is_none() {
                    valid = false;
                }
                parsed
            }
            None => {
                valid = false;
                None
            }
        };
        let delegated_session_id = match delegated_session_id_raw {
            Some(raw) => {
                let trimmed = raw.trim();
                if raw.bytes().any(|byte| byte.is_ascii_control())
                    || trimmed.is_empty()
                    || trimmed.len() > MAX_DELEGATED_SESSION_ID_LEN
                    || trimmed == "[invalid]"
                    || !trimmed.bytes().all(|byte| byte.is_ascii_graphic())
                {
                    valid = false;
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
            None => None,
        };
        if logged_in != Some(true) {
            valid = false;
        }
        if logged_in == Some(false)
            && (session_index_raw.is_some() || delegated_session_id_raw.is_some())
        {
            valid = false;
        }
        Self { logged_in, session_index, delegated_session_id, valid }
    }

    /// Whether writes may use this context.
    pub const fn is_usable_for_writes(&self) -> bool {
        self.valid
    }
}

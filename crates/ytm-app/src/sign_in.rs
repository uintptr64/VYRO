//! What a sign-in hands over: credentials and, when it knows it, the account
//! context. Whatever produces it (today a cookie export, perhaps an OAuth token
//! later) passes it to [`crate::controller::Controller::submit_sign_in`], which
//! asks the service who it belongs to before anything is stored or written.

use serde::{Deserialize, Serialize};
use ytm_api::Session;

/// The credentials of a sign-in. Secret: there is no `Debug`, and they are only
/// serialised into the OS secret store.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub enum Credentials {
    /// A `Cookie:` header for the YouTube hosts.
    Cookies(String),
}

/// Which identity of a multi-account or multi-channel sign-in is in use.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountContext {
    /// `X-Goog-AuthUser`.
    pub auth_user: u32,
    /// `X-Goog-PageId` for a brand channel.
    pub page_id: Option<String>,
}

/// One sign-in.
#[derive(Clone)]
pub struct SignIn {
    /// The credentials.
    pub credentials: Credentials,
    /// The context; `None` means the service's default identity.
    pub context: Option<AccountContext>,
}

impl SignIn {
    /// The candidate session to verify.
    pub(crate) fn session(&self) -> Session {
        let Credentials::Cookies(cookie) = &self.credentials;
        let mut session = Session::from_cookie_header(cookie.clone());
        if let Some(context) = &self.context {
            session = session.with_auth_user(context.auth_user);
            if let Some(page_id) = &context.page_id {
                session = session.with_page_id(page_id.clone());
            }
        }
        session
    }
}

/// Why a sign-in was not accepted. Nothing is stored in any of these cases,
/// except that [`SignInError::NotStored`] leaves the account signed in for this run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SignInError {
    /// The page did not report a signed-in user.
    #[error("The sign-in isn't finished yet.")]
    NotSignedIn,
    /// The cookies that authenticate requests are missing.
    #[error("The sign-in didn't include everything needed. Try again.")]
    MissingCookies,
    /// `SESSION_INDEX` or `DELEGATED_SESSION_ID` is out of range or malformed.
    #[error("YouTube Music sent account details that can't be used. Try again.")]
    InvalidContext,
    /// The service does not accept these credentials.
    #[error("YouTube Music didn't accept the sign-in. Try again.")]
    Rejected,
    /// The account has no channel id, handle or account id to tell it apart.
    #[error("YouTube Music didn't report a channel, handle or account id for this account.")]
    NoAccountIdentity,
    /// The account could not be asked about.
    #[error("Couldn't reach YouTube Music. Check your connection and try again.")]
    Unreachable,
    /// The check took too long.
    #[error("Checking your account took too long. Try again.")]
    TimedOut,
    /// Another sign-in or a sign-out happened meanwhile.
    #[error("The account changed while it was being checked. Try again.")]
    Superseded,
    /// Verified, but the secret store would not keep it.
    #[error(
        "You're signed in, but it couldn't be saved. You may need to sign in again after a restart."
    )]
    NotStored,
}

impl SignIn {
    /// Builds a sign-in from the one-step export of the sign-in page: the `Cookie:`
    /// header for the YouTube hosts plus `ytcfg`'s `LOGGED_IN`, `SESSION_INDEX`
    /// and `DELEGATED_SESSION_ID`.
    pub fn from_page_export(
        cookie_header: String,
        logged_in: bool,
        session_index: u32,
        delegated_session_id: Option<String>,
    ) -> Result<Self, SignInError> {
        if !logged_in {
            return Err(SignInError::NotSignedIn);
        }
        let probe = Session::from_cookie_header(cookie_header.clone());
        if !probe.has_cookie("SAPISID") && !probe.has_cookie("__Secure-3PAPISID") {
            return Err(SignInError::MissingCookies);
        }
        let page_id_ok = delegated_session_id.as_deref().is_none_or(|id| {
            !id.is_empty() && id.len() <= 128 && id.bytes().all(|byte| byte.is_ascii_graphic())
        });
        if session_index > 99 || !page_id_ok {
            return Err(SignInError::InvalidContext);
        }
        Ok(Self {
            credentials: Credentials::Cookies(cookie_header),
            context: Some(AccountContext {
                auth_user: session_index,
                page_id: delegated_session_id,
            }),
        })
    }
}

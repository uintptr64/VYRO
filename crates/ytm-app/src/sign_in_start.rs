//! The one seam between the Sign in button and whatever signs the user in.
//!
//! No sign-in method is built in yet: [`Unavailable`] is installed by default
//! and the controller tells the user so.

use ytm_core::CoreError;

/// Starts sign-in.
pub trait SignInStarter: Send + Sync {
    /// Begins sign-in. Must not block the UI thread; the result of the sign-in
    /// itself arrives later through [`crate::controller::Controller::submit_sign_in`].
    fn start_sign_in(&self) -> Result<(), CoreError>;
}

/// This build has no sign-in method.
#[derive(Debug, Default, Clone, Copy)]
pub struct Unavailable;

impl SignInStarter for Unavailable {
    fn start_sign_in(&self) -> Result<(), CoreError> {
        Err(CoreError::Unavailable("sign-in"))
    }
}

/// What a hidden renewal brought back. Secret: no `Debug`.
pub enum HiddenAnswer {
    /// The `Cookie:` header of the kept browser profile.
    Cookies(String),
    /// Google shows a sign-in page or a challenge.
    NeedsUser,
    /// No sign-in ever left a browser profile.
    NoProfile,
    /// It could not be done now. Says nothing about the session.
    Unavailable,
}

/// Renews the session in a view nobody sees.
pub trait HiddenRenewal: Send + Sync {
    /// Blocks (never call on the UI thread) until the view is done, bounded.
    fn renew(&self) -> HiddenAnswer;
}

//! The seam between the controller's in-memory [`ytm_api::Session`] and the real API
//! client.
//!
//! The frozen `MusicApi` trait does not carry a session setter; the real
//! `InnerTubeClient` keeps its own `Option<Session>`. The controller owns the single
//! current session (rotation, webview refresh and sign-out), and publishes every
//! change through this trait so the client adapter can update or rebuild itself.
//! When a request is rejected as signed out/unauthorised, the controller asks the
//! player process for a fresh export from the webview profile and retries once;
//! `Expired` from the client is only a hint, not an immediate sign-out. Nothing here
//! serialises or logs the session.

use std::sync::{Arc, Mutex, PoisonError, Weak};

use ytm_api::Session;
use ytm_api::client::{InnerTubeClient, SessionCallback, SessionUpdate};

use crate::controller::Controller;
use crate::engine::Player;

/// Receives session changes from the controller.
///
/// A real-client adapter implements this to replace the session used by subsequent
/// requests. `rotate_session` is separate so an adapter that supports an atomic cookie
/// swap can override it; the default simply replaces the session.
pub trait SessionSink: Send + Sync {
    /// Sets or clears the current session. `None` is sign-out or expiry.
    fn set_session(&self, session: Option<Session>);

    /// Start-up: the stored sign-in has been read. `stored` is the session
    /// found there, not yet checked.
    fn account_known(&self, _stored: Option<Session>) {}

    /// YouTube says the sign-in is no longer valid.
    fn sign_in_expired(&self) {}

    /// Replaces a rotated session (a fresh cookie header for the same account).
    fn rotate_session(&self, session: Session) {
        self.set_session(Some(session));
    }

    /// Verified-source hook: sets or clears the session together with the
    /// controller's monotonic session generation. Default adapters ignore the
    /// generation and call `set_session`.
    fn set_session_at(&self, session: Option<Session>, _generation: u64) {
        self.set_session(session);
    }

    /// Verified-source hook for a same-account rotation with generation.
    fn rotate_session_at(&self, session: Session, _generation: u64) {
        self.rotate_session(session);
    }
}

/// Forwards session changes to both the API client and the playback
/// engine (so the engine receives the in-memory [`Session`]).
pub struct PlayerSessionSink {
    client: Arc<dyn SessionSink>,
    engine: Arc<Player>,
    /// Serialises session changes and discards a stale generation so the API
    /// client and the playback engine can never end up on the older account.
    latest_generation: Mutex<u64>,
}

impl PlayerSessionSink {
    /// Wraps the client sink and the playback engine.
    pub fn new(client: Arc<dyn SessionSink>, engine: Arc<Player>) -> Self {
        Self { client, engine, latest_generation: Mutex::new(0) }
    }
}

impl SessionSink for PlayerSessionSink {
    fn account_known(&self, stored: Option<Session>) {
        let latest = self.latest_generation.lock().unwrap_or_else(PoisonError::into_inner);
        // A newer sign-in or sign-out wins over what was stored.
        if *latest == 0
            && let Some(stored) = stored
        {
            self.engine.set_session(Some(stored));
        }
        self.engine.release_play();
    }

    fn sign_in_expired(&self) {
        self.engine.sign_in_expired();
    }

    fn set_session(&self, session: Option<Session>) {
        let _guard = self.latest_generation.lock().unwrap_or_else(PoisonError::into_inner);
        self.client.set_session(session.clone());
        self.engine.set_session(session);
    }

    fn rotate_session(&self, session: Session) {
        let _guard = self.latest_generation.lock().unwrap_or_else(PoisonError::into_inner);
        self.client.rotate_session(session.clone());
        self.engine.set_session(Some(session));
    }

    fn set_session_at(&self, session: Option<Session>, generation: u64) {
        let mut latest = self.latest_generation.lock().unwrap_or_else(PoisonError::into_inner);
        if generation != 0 && generation < *latest {
            return;
        }
        if generation != 0 {
            *latest = generation;
        }
        self.client.set_session(session.clone());
        self.engine.set_session(session);
    }

    fn rotate_session_at(&self, session: Session, generation: u64) {
        let mut latest = self.latest_generation.lock().unwrap_or_else(PoisonError::into_inner);
        if generation != 0 && generation < *latest {
            return;
        }
        if generation != 0 {
            *latest = generation;
        }
        self.client.rotate_session(session.clone());
        self.engine.set_session(Some(session));
    }
}

/// A sink that ignores every change (used by the demo and tests that only inspect the
/// controller).
#[derive(Debug, Default, Clone, Copy)]
pub struct NullSessionSink;

impl SessionSink for NullSessionSink {
    fn set_session(&self, _session: Option<Session>) {}
}

/// Bridges the real InnerTube client's session callbacks back into the controller.
///
/// `attach` is called once the controller exists; updates that arrive earlier are
/// queued and replayed, so there is no window where a rotation can be lost.
#[derive(Default)]
pub struct ClientSessionHook {
    controller: Mutex<Option<Controller>>,
    pending: Mutex<Vec<SessionUpdate>>,
    client: Mutex<Option<Weak<InnerTubeClient>>>,
}

impl ClientSessionHook {
    /// Creates an unattached hook.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A [`SessionCallback`] for `InnerTubeClient::with_config`.
    pub fn callback(self: &Arc<Self>) -> SessionCallback {
        let hook = Arc::clone(self);
        Arc::new(move |update| hook.on_update(update))
    }

    /// Attaches the real client so stale callbacks from an older session can be
    /// detected (the client's current session is the source of truth).
    pub fn attach_client(&self, client: &Arc<InnerTubeClient>) {
        *self.client.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::downgrade(client));
    }

    fn callback_is_current(&self, update: &SessionUpdate) -> bool {
        let weak = self.client.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let Some(weak) = weak else {
            return true;
        };
        let Some(client) = weak.upgrade() else {
            return false;
        };
        match update {
            SessionUpdate::Expired => !client.has_session(),
            SessionUpdate::Rotated(session) => {
                client.session().as_ref().is_some_and(|current| sessions_match(current, session))
            }
        }
    }

    /// Attaches the controller and replays any updates received before attachment.
    pub fn attach(&self, controller: Controller) {
        let pending = {
            let mut slot = self.controller.lock().unwrap_or_else(PoisonError::into_inner);
            *slot = Some(controller.clone());
            std::mem::take(&mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner))
        };
        for update in pending {
            if self.callback_is_current(&update) {
                apply_update(&controller, update);
            }
        }
    }

    fn on_update(&self, update: SessionUpdate) {
        if !self.callback_is_current(&update) {
            return;
        }
        let controller = self.controller.lock().unwrap_or_else(PoisonError::into_inner).clone();
        match controller {
            Some(controller) => apply_update(&controller, update),
            None => self.pending.lock().unwrap_or_else(PoisonError::into_inner).push(update),
        }
    }
}

fn sessions_match(a: &Session, b: &Session) -> bool {
    a.cookie_header() == b.cookie_header()
        && a.auth_user() == b.auth_user()
        && a.page_id() == b.page_id()
        && a.visitor_data() == b.visitor_data()
        && a.account_context_valid() == b.account_context_valid()
}

fn apply_update(controller: &Controller, update: SessionUpdate) {
    match update {
        SessionUpdate::Rotated(session) => {
            controller.apply_client_rotation(session);
        }
        SessionUpdate::Expired => {
            // The client has cleared its own copy after a rejected request. Do not
            // expire the app's session here: the request completion first asks the
            // player/webview for one fresh export and retries; only if that fails
            // does the controller enter the clear "sign in again" state.
            controller.note_client_session_rejected();
        }
    }
}

/// [`SessionSink`] that writes the controller's session into the real client.
pub struct ClientSink {
    client: Arc<InnerTubeClient>,
}

impl ClientSink {
    /// Wraps a real client.
    pub fn new(client: Arc<InnerTubeClient>) -> Self {
        Self { client }
    }
}

impl SessionSink for ClientSink {
    fn set_session(&self, session: Option<Session>) {
        self.client.set_session(session);
    }

    fn rotate_session(&self, session: Session) {
        self.client.set_session(Some(session));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_session_callbacks_are_rejected_against_the_client_session() {
        let hook = ClientSessionHook::new();
        let client = Arc::new(InnerTubeClient::new(None));
        hook.attach_client(&client);
        let first = Session::from_cookie_header("SAPISID=first");
        let second = Session::from_cookie_header("SAPISID=second");
        assert!(!hook.callback_is_current(&SessionUpdate::Rotated(first.clone())));
        client.set_session(Some(first.clone()));
        assert!(hook.callback_is_current(&SessionUpdate::Rotated(first.clone())));
        assert!(!hook.callback_is_current(&SessionUpdate::Rotated(second)));
        assert!(!hook.callback_is_current(&SessionUpdate::Expired));
        client.set_session(None);
        assert!(hook.callback_is_current(&SessionUpdate::Expired));
    }
}

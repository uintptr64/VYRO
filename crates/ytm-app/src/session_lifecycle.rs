//! Platform-neutral decisions for OS session end, suspend and resume.
//!
//! The OS hook (`ytm-os`) only queues an [`ytm_os::OsRequest`]; the runtime translates it
//! into one of these decisions and executes the resulting [`SessionPlan`]. Keeping the
//! decisions pure makes the shutdown guarantees testable on every platform:
//!
//! * session ending flushes state/settings/logger but does not stop the player or quit
//!   yet (Windows may still cancel the shutdown);
//! * session end flushes, force-terminates the player immediately and asks to quit at
//!   once, never waiting on the graceful backend shutdown;
//! * suspend flushes state/settings only;
//! * resume asks the backend to reset its heartbeat/connection state;
//! * no plan ever shows a dialog or enters the crash screen, and repeats are idempotent.

/// An OS session/power event that needs a runtime decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEvent {
    /// The OS is asking whether the app allows ending the session.
    Ending,
    /// The OS confirmed the session is ending.
    End,
    /// The OS cancelled a previously queried session end (WM_ENDSESSION with wParam
    /// FALSE); the app must stop suppressing dialogs and keep running.
    EndingCancelled,
    /// The machine is about to suspend.
    Suspend,
    /// The machine resumed from sleep.
    Resume,
}

/// One ordered step in a [`SessionPlan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionAction {
    /// Flush persisted runtime state.
    FlushState,
    /// Flush pending settings writes.
    FlushSettings,
    /// Flush the global logger.
    FlushLogger,
    /// Kill the player host immediately (non-blocking force terminate).
    ForceTerminatePlayer,
    /// Ask the app's window loop to quit.
    RequestQuit,
    /// Exit without waiting on the normal teardown deadline.
    RequestImmediateExit,
    /// Tell the player backend to reset heartbeat/connection state.
    ResetPlayerConnection,
    /// Suppress dialogs and overlays for this decision.
    SuppressDialogs,
}

/// What the runtime should do for one session/power event.
///
/// The boolean flags are the executable form; [`SessionPlan::actions`] is the ordered
/// view used to pin the order (flushes before termination/quit) and the prohibitions in
/// tests. `wait_for_graceful_backend_shutdown`, `show_dialog`, `enter_crash_screen` and
/// `blocking` are always `false` for every plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionPlan {
    /// Flush runtime state now.
    pub flush_state: bool,
    /// Flush settings now.
    pub flush_settings: bool,
    /// Flush the logger now.
    pub flush_logger: bool,
    /// Force-terminate the player host without waiting for backend shutdown.
    pub force_terminate_player: bool,
    /// Ask the window loop to quit.
    pub request_quit: bool,
    /// Tell `main` to exit promptly instead of using the normal shutdown deadline.
    pub immediate_exit: bool,
    /// Reset the player backend's heartbeat/connection state.
    pub reset_player_connection: bool,
    /// Do not show dialogs or overlays for this event.
    pub suppress_dialogs: bool,
    /// Never wait on the graceful backend shutdown for this event.
    pub wait_for_graceful_backend_shutdown: bool,
    /// Never show a dialog for this event.
    pub show_dialog: bool,
    /// Never enter the crash screen for this event.
    pub enter_crash_screen: bool,
    /// Never perform a blocking wait for this event.
    pub blocking: bool,
}

impl SessionPlan {
    /// A no-op plan (used for idempotent repeats).
    pub const fn none() -> Self {
        Self {
            flush_state: false,
            flush_settings: false,
            flush_logger: false,
            force_terminate_player: false,
            request_quit: false,
            immediate_exit: false,
            reset_player_connection: false,
            suppress_dialogs: false,
            wait_for_graceful_backend_shutdown: false,
            show_dialog: false,
            enter_crash_screen: false,
            blocking: false,
        }
    }

    /// Session-ending query: flush quickly, keep running for now.
    pub const fn ending() -> Self {
        Self {
            flush_state: true,
            flush_settings: true,
            flush_logger: true,
            suppress_dialogs: true,
            ..Self::none()
        }
    }

    /// Session confirmed ending: flush, force-terminate the player, quit immediately.
    pub const fn session_end() -> Self {
        Self {
            flush_state: true,
            flush_settings: true,
            flush_logger: true,
            force_terminate_player: true,
            request_quit: true,
            immediate_exit: true,
            suppress_dialogs: true,
            ..Self::none()
        }
    }

    /// Machine suspending: flush state/settings quickly, stay alive.
    pub const fn suspend() -> Self {
        Self { flush_state: true, flush_settings: true, suppress_dialogs: true, ..Self::none() }
    }

    /// Machine resumed: reset the player connection state, never a crash.
    pub const fn resume() -> Self {
        Self { reset_player_connection: true, suppress_dialogs: true, ..Self::none() }
    }

    /// The plan as ordered steps.
    pub fn actions(&self) -> Vec<SessionAction> {
        let mut actions = Vec::new();
        if self.flush_state {
            actions.push(SessionAction::FlushState);
        }
        if self.flush_settings {
            actions.push(SessionAction::FlushSettings);
        }
        if self.flush_logger {
            actions.push(SessionAction::FlushLogger);
        }
        if self.force_terminate_player {
            actions.push(SessionAction::ForceTerminatePlayer);
        }
        if self.request_quit {
            actions.push(SessionAction::RequestQuit);
        }
        if self.immediate_exit {
            actions.push(SessionAction::RequestImmediateExit);
        }
        if self.reset_player_connection {
            actions.push(SessionAction::ResetPlayerConnection);
        }
        if self.suppress_dialogs {
            actions.push(SessionAction::SuppressDialogs);
        }
        actions
    }
}

/// Remembers which session events have already been handled so repeats are idempotent.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SessionLifecycle {
    ending: bool,
    ended: bool,
    suspended: bool,
}

impl SessionLifecycle {
    /// Creates a fresh lifecycle state.
    pub const fn new() -> Self {
        Self { ending: false, ended: false, suspended: false }
    }

    /// Plans one event, returning an empty plan for duplicate terminal events.
    pub fn plan(&mut self, event: SessionEvent) -> SessionPlan {
        match event {
            SessionEvent::Ending => {
                if self.ending || self.ended {
                    SessionPlan::none()
                } else {
                    self.ending = true;
                    SessionPlan::ending()
                }
            }
            SessionEvent::End => {
                if self.ended {
                    SessionPlan::none()
                } else {
                    self.ended = true;
                    self.ending = true;
                    SessionPlan::session_end()
                }
            }
            SessionEvent::EndingCancelled => {
                if !self.ended {
                    self.ending = false;
                }
                SessionPlan::none()
            }
            SessionEvent::Suspend => {
                if self.suspended || self.ended {
                    SessionPlan::none()
                } else {
                    self.suspended = true;
                    SessionPlan::suspend()
                }
            }
            SessionEvent::Resume => {
                self.suspended = false;
                if self.ended { SessionPlan::none() } else { SessionPlan::resume() }
            }
        }
    }

    /// Whether the OS asked whether the session may end, or confirmed it is ending.
    pub const fn is_ending(&self) -> bool {
        self.ending
    }

    /// Whether the OS confirmed the session is ending.
    pub const fn is_end_requested(&self) -> bool {
        self.ended
    }

    /// Whether the machine is currently considered suspended.
    pub const fn is_suspended(&self) -> bool {
        self.suspended
    }

    /// Whether dialogs/overlays must be suppressed for the session event.
    pub const fn session_terminating(&self) -> bool {
        self.ending || self.ended
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_no_side_effects(plan: &SessionPlan) {
        assert!(!plan.wait_for_graceful_backend_shutdown);
        assert!(!plan.show_dialog);
        assert!(!plan.enter_crash_screen);
        assert!(!plan.blocking);
    }

    #[test]
    fn cancelled_session_end_clears_ending_and_allows_dialogs_again() {
        let mut lifecycle = SessionLifecycle::new();
        let ending = lifecycle.plan(SessionEvent::Ending);
        assert!(ending.flush_state);
        assert!(lifecycle.session_terminating());
        let cancelled = lifecycle.plan(SessionEvent::EndingCancelled);
        assert_eq!(cancelled, SessionPlan::none());
        assert!(!lifecycle.session_terminating());
        assert!(!lifecycle.is_end_requested());
        // A later real shutdown still plans normally.
        let end = lifecycle.plan(SessionEvent::End);
        assert!(end.force_terminate_player);
        assert!(lifecycle.is_end_requested());
    }

    #[test]
    fn session_ending_flushes_and_keeps_running_without_dialogs() {
        let plan = SessionLifecycle::new().plan(SessionEvent::Ending);
        assert!(plan.flush_state);
        assert!(plan.flush_settings);
        assert!(plan.flush_logger);
        assert!(!plan.force_terminate_player);
        assert!(!plan.request_quit);
        assert!(!plan.immediate_exit);
        assert!(!plan.reset_player_connection);
        assert!(plan.suppress_dialogs);
        assert_no_side_effects(&plan);
        assert_eq!(
            plan.actions(),
            vec![
                SessionAction::FlushState,
                SessionAction::FlushSettings,
                SessionAction::FlushLogger,
                SessionAction::SuppressDialogs,
            ]
        );
    }

    #[test]
    fn session_end_flushes_then_force_terminates_and_quits_without_waiting() {
        let plan = SessionLifecycle::new().plan(SessionEvent::End);
        assert!(plan.flush_state);
        assert!(plan.flush_settings);
        assert!(plan.flush_logger);
        assert!(plan.force_terminate_player);
        assert!(plan.request_quit);
        assert!(plan.immediate_exit);
        assert!(!plan.reset_player_connection);
        assert!(plan.suppress_dialogs);
        assert_no_side_effects(&plan);
        let actions = plan.actions();
        assert_eq!(
            actions,
            vec![
                SessionAction::FlushState,
                SessionAction::FlushSettings,
                SessionAction::FlushLogger,
                SessionAction::ForceTerminatePlayer,
                SessionAction::RequestQuit,
                SessionAction::RequestImmediateExit,
                SessionAction::SuppressDialogs,
            ]
        );
        // Ordering invariant: flush before killing/asking to quit, and nothing in the
        // plan waits on the normal shutdown path.
        let flush = actions.iter().position(|a| *a == SessionAction::FlushLogger).unwrap();
        let kill = actions.iter().position(|a| *a == SessionAction::ForceTerminatePlayer).unwrap();
        let quit = actions.iter().position(|a| *a == SessionAction::RequestQuit).unwrap();
        assert!(flush < kill);
        assert!(kill < quit);
        assert!(
            !actions.iter().any(|action| matches!(action, SessionAction::ResetPlayerConnection))
        );
    }

    #[test]
    fn session_end_never_waits_on_a_graceful_shutdown_or_join() {
        let plan = SessionPlan::session_end();
        assert!(!plan.wait_for_graceful_backend_shutdown);
        assert!(!plan.blocking);
        assert!(plan.force_terminate_player);
        assert!(plan.immediate_exit);
        assert!(!plan.actions().contains(&SessionAction::ResetPlayerConnection));
    }

    #[test]
    fn suspend_flushes_state_and_settings_only() {
        let plan = SessionLifecycle::new().plan(SessionEvent::Suspend);
        assert!(plan.flush_state);
        assert!(plan.flush_settings);
        assert!(!plan.flush_logger);
        assert!(!plan.force_terminate_player);
        assert!(!plan.request_quit);
        assert!(!plan.immediate_exit);
        assert!(!plan.reset_player_connection);
        assert!(plan.suppress_dialogs);
        assert_no_side_effects(&plan);
        assert_eq!(
            plan.actions(),
            vec![
                SessionAction::FlushState,
                SessionAction::FlushSettings,
                SessionAction::SuppressDialogs,
            ]
        );
    }

    #[test]
    fn resume_resets_the_player_connection_without_crashing_or_quitting() {
        let plan = SessionLifecycle::new().plan(SessionEvent::Resume);
        assert!(plan.reset_player_connection);
        assert!(!plan.flush_state);
        assert!(!plan.flush_settings);
        assert!(!plan.flush_logger);
        assert!(!plan.force_terminate_player);
        assert!(!plan.request_quit);
        assert!(!plan.immediate_exit);
        assert!(plan.suppress_dialogs);
        assert_no_side_effects(&plan);
        assert_eq!(
            plan.actions(),
            vec![SessionAction::ResetPlayerConnection, SessionAction::SuppressDialogs]
        );
    }

    #[test]
    fn repeats_are_idempotent_and_ending_then_end_still_terminates() {
        let mut lifecycle = SessionLifecycle::new();
        let ending = lifecycle.plan(SessionEvent::Ending);
        assert_eq!(ending, SessionPlan::ending());
        assert!(lifecycle.is_ending());
        assert_eq!(lifecycle.plan(SessionEvent::Ending), SessionPlan::none());
        assert_eq!(lifecycle.plan(SessionEvent::Ending), SessionPlan::none());

        let end = lifecycle.plan(SessionEvent::End);
        assert_eq!(end, SessionPlan::session_end());
        assert!(lifecycle.is_end_requested());
        assert_eq!(lifecycle.plan(SessionEvent::End), SessionPlan::none());
        assert_eq!(lifecycle.plan(SessionEvent::Ending), SessionPlan::none());

        let mut suspend = SessionLifecycle::new();
        assert_eq!(suspend.plan(SessionEvent::Suspend), SessionPlan::suspend());
        assert!(suspend.is_suspended());
        assert_eq!(suspend.plan(SessionEvent::Suspend), SessionPlan::none());
        assert_eq!(suspend.plan(SessionEvent::Resume), SessionPlan::resume());
        assert!(!suspend.is_suspended());
        // A fresh suspend can happen again after resume.
        assert_eq!(suspend.plan(SessionEvent::Suspend), SessionPlan::suspend());
    }

    #[test]
    fn resume_is_safe_to_repeat_and_after_end_it_is_a_no_op() {
        let mut lifecycle = SessionLifecycle::new();
        let first = lifecycle.plan(SessionEvent::Resume);
        let second = lifecycle.plan(SessionEvent::Resume);
        assert_eq!(first, second);
        assert_eq!(first, SessionPlan::resume());
        assert_no_side_effects(&first);
        lifecycle.plan(SessionEvent::End);
        assert_eq!(lifecycle.plan(SessionEvent::Resume), SessionPlan::none());
    }
}

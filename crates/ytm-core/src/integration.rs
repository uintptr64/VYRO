//! Lifecycle contract for optional features.
//!
//! The original app had seven integrations (companion server, Discord presence,
//! now-playing notifications, volume ratio, custom CSS, enhanced media service)
//! driven by an `IntegrationManager` that called `onEnabled`/`onDisabled`
//! on every config change. That implementation was racy: `onDisabled` dereferenced
//! servers it had not nulled out, and re-enabling re-registered listeners (spec §13.8
//! `[UNCLEAR]`). [`Integration`] fixes the contract rather than the symptom:
//!
//! * **`enable` and `disable` are idempotent.** Calling either twice in a row must be
//!   a no-op that returns `Ok(())`. Calling them from several threads must be safe.
//! * **They never partially apply.** Either the integration is fully running after
//!   `enable` returns `Ok`, or it is fully stopped after `Err`.
//! * **`is_enabled` reports the truth** and is cheap enough to poll.
//! * **A panic inside an integration must not kill the app.** The manager calls
//!   these methods inside `catch_unwind`, which is why the release profile keeps
//!   unwinding (`panic = "unwind"`).

use crate::error::CoreError;

/// An optional feature with a toggleable lifecycle.
///
/// Implementors: the companion server, Discord presence, the OS layer and the
/// enhanced media service. The app enables and disables them in a fixed order whenever the matching
/// settings change.
///
/// # Example
///
/// ```
/// use std::sync::atomic::{AtomicUsize, Ordering};
/// use ytm_core::{CoreError, Integration};
///
/// struct Counter(AtomicUsize);
///
/// impl Integration for Counter {
///     fn name(&self) -> &'static str { "counter" }
///     fn is_enabled(&self) -> bool { self.0.load(Ordering::SeqCst) > 0 }
///     fn enable(&self) -> Result<(), CoreError> {
///         if self.is_enabled() { return Ok(()); }
///         self.0.fetch_add(1, Ordering::SeqCst);
///         Ok(())
///     }
///     fn disable(&self) -> Result<(), CoreError> {
///         self.0.store(0, Ordering::SeqCst);
///         Ok(())
///     }
/// }
///
/// let integration = Counter(AtomicUsize::new(0));
/// integration.enable().unwrap();
/// integration.enable().unwrap();       // idempotent
/// assert!(integration.is_enabled());
/// integration.disable().unwrap();
/// integration.disable().unwrap();      // idempotent
/// assert!(!integration.is_enabled());
/// ```
pub trait Integration: Send + Sync {
    /// Stable machine name, used in logs, in [`crate::Event::IntegrationState`] and in
    /// the "Integration Error" dialog's message. Never translated, never changes.
    ///
    /// The built-in names, in enable order, are:
    /// `companion-server`, `discord-presence`, `os-layer`.
    fn name(&self) -> &'static str;

    /// Human-readable name for the settings UI (e.g. `Discord Rich Presence`).
    fn display_name(&self) -> &'static str {
        self.name()
    }

    /// Whether the integration is currently running.
    fn is_enabled(&self) -> bool;

    /// Starts the integration.
    ///
    /// Must return `Ok(())` immediately when already enabled, and must leave nothing
    /// running when it returns `Err`.
    fn enable(&self) -> Result<(), CoreError>;

    /// Stops the integration and releases everything `enable` acquired.
    ///
    /// Must return `Ok(())` when already disabled, and must be safe to call after a
    /// partially failed `enable`.
    fn disable(&self) -> Result<(), CoreError>;

    /// Called once before the app window exists, so an integration can contribute
    /// process-wide configuration (the original's `onSetup`, which appended a
    /// Chromium switch for the media service).
    ///
    /// Default: nothing. Must not start the integration; `enable` does that.
    fn setup(&self) -> Result<(), CoreError> {
        Ok(())
    }
}

/// A no-op integration, useful in tests and as a placeholder for features that are not
/// available on the current platform.
#[derive(Debug, Clone, Copy, Default)]
pub struct NullIntegration {
    /// Name reported by [`Integration::name`].
    pub name: &'static str,
}

impl NullIntegration {
    /// Creates a named no-op integration.
    pub const fn new(name: &'static str) -> Self {
        Self { name }
    }
}

impl Integration for NullIntegration {
    fn name(&self) -> &'static str {
        self.name
    }

    fn is_enabled(&self) -> bool {
        false
    }

    fn enable(&self) -> Result<(), CoreError> {
        Ok(())
    }

    fn disable(&self) -> Result<(), CoreError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[derive(Default)]
    struct Counting {
        enables: AtomicUsize,
        disables: AtomicUsize,
        enabled: AtomicUsize,
        fail_enable: AtomicUsize,
    }

    impl Integration for Counting {
        fn name(&self) -> &'static str {
            "counting"
        }

        fn display_name(&self) -> &'static str {
            "Counting Integration"
        }

        fn is_enabled(&self) -> bool {
            self.enabled.load(Ordering::SeqCst) == 1
        }

        fn enable(&self) -> Result<(), CoreError> {
            if self.is_enabled() {
                return Ok(());
            }
            self.enables.fetch_add(1, Ordering::SeqCst);
            if self.fail_enable.load(Ordering::SeqCst) == 1 {
                return Err(CoreError::Integration("nope".into()));
            }
            self.enabled.store(1, Ordering::SeqCst);
            Ok(())
        }

        fn disable(&self) -> Result<(), CoreError> {
            if !self.is_enabled() {
                return Ok(());
            }
            self.disables.fetch_add(1, Ordering::SeqCst);
            self.enabled.store(0, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn enable_and_disable_are_idempotent() {
        let integration = Counting::default();
        assert!(!integration.is_enabled());
        integration.enable().unwrap();
        integration.enable().unwrap();
        integration.enable().unwrap();
        assert!(integration.is_enabled());
        assert_eq!(integration.enables.load(Ordering::SeqCst), 1);

        integration.disable().unwrap();
        integration.disable().unwrap();
        assert!(!integration.is_enabled());
        assert_eq!(integration.disables.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn disable_before_enable_is_a_no_op() {
        let integration = Counting::default();
        integration.disable().unwrap();
        assert_eq!(integration.disables.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_failed_enable_leaves_the_integration_disabled() {
        let integration = Counting::default();
        integration.fail_enable.store(1, Ordering::SeqCst);
        let error = integration.enable().unwrap_err();
        assert!(matches!(error, CoreError::Integration(_)));
        assert!(!integration.is_enabled());
        // Recovery: once the cause is gone, enable works.
        integration.fail_enable.store(0, Ordering::SeqCst);
        integration.enable().unwrap();
        assert!(integration.is_enabled());
    }

    #[test]
    fn enable_disable_cycles_do_not_leak_state() {
        let integration = Counting::default();
        for _ in 0..10 {
            integration.enable().unwrap();
            integration.disable().unwrap();
        }
        assert!(!integration.is_enabled());
        assert_eq!(integration.enables.load(Ordering::SeqCst), 10);
        assert_eq!(integration.disables.load(Ordering::SeqCst), 10);
    }

    #[test]
    fn null_integration_does_nothing_and_is_named() {
        let integration = NullIntegration::new("noop");
        assert_eq!(integration.name(), "noop");
        assert_eq!(integration.display_name(), "noop");
        integration.setup().unwrap();
        integration.enable().unwrap();
        integration.disable().unwrap();
        assert!(!integration.is_enabled());
    }

    #[test]
    fn integrations_are_object_safe() {
        let integrations: Vec<Box<dyn Integration>> =
            vec![Box::new(Counting::default()), Box::new(NullIntegration::new("x"))];
        for integration in &integrations {
            integration.enable().unwrap();
            integration.disable().unwrap();
        }
        assert_eq!(integrations.len(), 2);
    }
}

//! Scoped suppression of the application panic hook for guarded parser calls.
//!
//! Third-party parsers can panic on malformed untrusted input. The native audio
//! decoder catches such panics at the parser boundary and turns them into a
//! normal typed decode error, but the process-wide crash hook would otherwise
//! mark the whole app as crashed for a handled parse failure. Code that guards
//! a third-party parser wraps the call in [`suppress_panic_hook`]; the hook
//! checks [`panic_hook_suppressed`] on the panicking thread and leaves genuine
//! uncaught panics elsewhere untouched.

use std::cell::Cell;

thread_local! {
    static SUPPRESSED: Cell<u32> = const { Cell::new(0) };
}

/// RAII guard: suppresses the panic hook on this thread until dropped.
pub struct PanicHookSuppression {
    _private: (),
}

impl Drop for PanicHookSuppression {
    fn drop(&mut self) {
        SUPPRESSED.with(|count| count.set(count.get().saturating_sub(1)));
    }
}

/// Suppresses the panic hook on the current thread while the returned guard is
/// alive (nestable; restores the previous state on drop, including on unwind).
pub fn suppress_panic_hook() -> PanicHookSuppression {
    SUPPRESSED.with(|count| count.set(count.get().saturating_add(1)));
    PanicHookSuppression { _private: () }
}

/// Whether the current thread is inside [`suppress_panic_hook`].
pub fn panic_hook_suppressed() -> bool {
    SUPPRESSED.with(|count| count.get() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppression_is_scoped_and_restores_after_unwind() {
        assert!(!panic_hook_suppressed());
        {
            let _guard = suppress_panic_hook();
            assert!(panic_hook_suppressed());
        }
        assert!(!panic_hook_suppressed());
        let result = std::panic::catch_unwind(|| {
            let _guard = suppress_panic_hook();
            assert!(panic_hook_suppressed());
            panic!("guarded parser panic");
        });
        assert!(result.is_err());
        assert!(!panic_hook_suppressed());
    }
}

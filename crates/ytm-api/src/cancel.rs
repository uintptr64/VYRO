//! Cooperative cancellation for API requests.
//!
//! Each request takes a `&Cancellation`. The caller can flip it from any thread and
//! await [`Cancellation::cancelled`] in a select against the request future. The
//! implementation is built on `std` only: no async runtime is required.

use std::fmt;
use std::future::poll_fn;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

use crate::error::ApiError;

/// A cheap, cloneable cancel handle.
///
/// Clones share one flag. Cancelling one cancels all of them and resolves every
/// outstanding [`Cancellation::cancelled`] future.
#[derive(Clone, Default)]
pub struct Cancellation {
    inner: Arc<Inner>,
    single_attempt: bool,
}

#[derive(Default)]
struct Inner {
    cancelled: AtomicBool,
    waiters: Mutex<Vec<Waker>>,
}

impl Cancellation {
    /// Creates a fresh, not-cancelled handle.
    pub fn new() -> Self {
        Self::default()
    }

    /// A handle for background requests that must not be retried: each call
    /// sends what it asks for once, so the caller can count requests.
    pub fn single_attempt() -> Self {
        Self { single_attempt: true, ..Self::default() }
    }

    /// Whether this handle came from [`Self::single_attempt`].
    pub fn is_single_attempt(&self) -> bool {
        self.single_attempt
    }

    /// Requests cancellation. Idempotent and callable from any thread.
    pub fn cancel(&self) {
        if self.inner.cancelled.swap(true, Ordering::AcqRel) {
            return;
        }
        let waiters: Vec<Waker> = {
            let mut guard = self.inner.waiters.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for waker in waiters {
            waker.wake();
        }
    }

    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    /// Returns [`ApiError::Cancelled`] if this handle has been cancelled.
    pub fn check(&self) -> Result<(), ApiError> {
        if self.is_cancelled() { Err(ApiError::Cancelled) } else { Ok(()) }
    }

    /// Resolves as soon as cancellation is requested.
    ///
    /// If the handle is already cancelled this resolves immediately on first poll.
    pub async fn cancelled(&self) {
        poll_fn(|cx| {
            if self.is_cancelled() {
                return Poll::Ready(());
            }
            {
                let mut guard = self.inner.waiters.lock().unwrap_or_else(|e| e.into_inner());
                if self.is_cancelled() {
                    return Poll::Ready(());
                }
                guard.push(cx.waker().clone());
            }
            Poll::Pending
        })
        .await;
    }
}

impl fmt::Debug for Cancellation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cancellation").field("cancelled", &self.is_cancelled()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::block_on;

    #[test]
    fn starts_uncancelled_and_cancels_idempotently() {
        let c = Cancellation::new();
        assert!(!c.is_cancelled());
        assert!(c.check().is_ok());
        let clone = c.clone();
        c.cancel();
        c.cancel();
        assert!(c.is_cancelled());
        assert!(clone.is_cancelled());
        assert_eq!(c.check(), Err(ApiError::Cancelled));
        assert_eq!(format!("{c:?}"), "Cancellation { cancelled: true }");
    }

    #[test]
    fn cancelled_future_resolves_before_and_after_cancel() {
        let already = Cancellation::new();
        already.cancel();
        block_on(already.cancelled());

        let c = Cancellation::new();
        let trigger = c.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(10));
            trigger.cancel();
        });
        block_on(c.cancelled());
        assert!(c.is_cancelled());
        handle.join().unwrap();
    }
}

//! Helpers shared by the crate's tests and by offline UI shells.
//!
//! The demo and trait futures never park on I/O, so a `yield_now` executor is enough
//! and keeps `ytm-api` free of an async runtime dependency. The real client will use
//! whatever runtime the app chooses behind the same [`crate::MusicApi`] trait.

use std::future::Future;
use std::task::{Context, Poll, Waker};

/// Drives a future to completion on the current thread.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_ready_futures() {
        assert_eq!(block_on(async { 2 + 2 }), 4);
    }
}

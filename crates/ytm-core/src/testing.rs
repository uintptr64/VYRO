//! Test doubles shared by the crate's own tests and by dependent crates.
//!
//! Not a testing framework: just the two things every consumer needs when it wants to
//! exercise code without a real player or a real main screen.

use std::future::Future;
use std::sync::Mutex;

use crate::backend::{BoxFuture, PlayerBackend};
use crate::bus::EventBus;
use crate::command::Command;
use crate::error::CoreError;
use crate::event::Event;
use crate::models::PlayerState;

/// Drives a future to completion on the current thread.
///
/// The futures in this workspace never park on I/O (integration and backend
/// implementations return immediately-completed futures in tests), so a `yield_now`
/// loop is enough and keeps the crates free of an async runtime dependency.
pub fn block_on<F: Future>(future: F) -> F::Output {
    use std::task::{Context, Poll, Waker};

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

/// An in-memory [`PlayerBackend`] that records commands and can publish state.
///
/// Used by the store, integration and app tests; never compiled into the binary.
#[derive(Default)]
pub struct FakeBackend {
    started: Mutex<bool>,
    state: Mutex<PlayerState>,
    executed: Mutex<Vec<Command>>,
    events: EventBus<Event>,
}

impl FakeBackend {
    /// Creates a stopped backend with default state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Every command this backend has accepted, in order.
    pub fn executed(&self) -> Vec<Command> {
        self.executed.lock().unwrap().clone()
    }

    /// Replaces the state snapshot and publishes [`Event::PlayerState`].
    ///
    /// This is how tests simulate "the page reported new state".
    pub fn set_state(&self, state: PlayerState) {
        *self.state.lock().unwrap() = state.clone();
        self.events.publish(&Event::PlayerState(Box::new(state)));
    }

    /// Publishes an arbitrary event on this backend's bus.
    pub fn publish(&self, event: Event) {
        self.events.publish(&event);
    }
}

impl PlayerBackend for FakeBackend {
    fn start(&self) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move {
            *self.started.lock().unwrap() = true;
            Ok(())
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move {
            *self.started.lock().unwrap() = false;
            Ok(())
        })
    }

    fn is_started(&self) -> bool {
        *self.started.lock().unwrap()
    }

    fn state(&self) -> PlayerState {
        self.state.lock().unwrap().clone()
    }

    fn execute(&self, command: Command) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move {
            if !self.is_started() {
                return Err(CoreError::Unavailable("player backend"));
            }
            self.executed.lock().unwrap().push(command);
            Ok(())
        })
    }

    fn state_events(&self) -> EventBus<Event> {
        self.events.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::models::{RepeatMode, Track};

    #[test]
    fn block_on_resolves_ready_futures() {
        assert_eq!(block_on(async { 1 + 1 }), 2);
    }

    #[test]
    fn fake_backend_records_and_publishes() {
        let backend = FakeBackend::new();
        let bus = backend.state_events();
        let seen = Arc::new(Mutex::new(0usize));
        let counter = Arc::clone(&seen);
        let _sub = bus.subscribe(move |event| {
            if matches!(event, Event::PlayerState(_)) {
                *counter.lock().unwrap() += 1;
            }
        });

        assert!(block_on(backend.execute(Command::Play)).is_err());
        block_on(backend.start()).unwrap();
        block_on(backend.execute(Command::Play)).unwrap();
        assert_eq!(backend.executed(), vec![Command::Play]);

        let state = PlayerState {
            track: Some(Track::placeholder("abc")),
            queue: Some(crate::models::Queue {
                repeat_mode: RepeatMode::All,
                ..Default::default()
            }),
            ..PlayerState::default()
        };
        backend.set_state(state.clone());
        assert_eq!(backend.state(), state);
        assert_eq!(*seen.lock().unwrap(), 1);
        block_on(backend.shutdown()).unwrap();
        assert!(!backend.is_started());
    }
}

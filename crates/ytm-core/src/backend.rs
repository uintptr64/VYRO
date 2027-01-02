//! The playback engine contract.
//!
//! [`PlayerBackend`] is the only way the rest of the app reaches the thing that
//! actually plays music. It is written so that either architecture satisfies it:
//!
//! * a **webview** backend, which forwards commands into `music.youtube.com` through
//!   an injected script and reports state through a bridge (the original design), and
//! * a **native** backend, which talks to YouTube Music's internal API and owns an
//!   audio sink.
//!
//! Because of that, the trait makes no assumption about DOM, threads, HTTP, or time
//! sources. Everything is `async` behind [`BoxFuture`] so a backend can be a pure
//! in-process state machine (tests) or a channel to another runtime (a webview).

use std::future::Future;
use std::pin::Pin;

use crate::command::{Command, NavigateTarget};
use crate::error::CoreError;
use crate::models::{PlayerState, RepeatMode, VideoState};

/// Boxed future returned by [`PlayerBackend`] methods.
///
/// `Send` so the app can hold a `dyn PlayerBackend` across an await point on a
/// multi-threaded runtime; `'static` so no method may borrow from `self` beyond the
/// call.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Whatever drives playback.
///
/// # Contract
///
/// * Every method is safe to call at any time, from any async context, including
///   before [`PlayerBackend::start`] and after [`PlayerBackend::shutdown`]; calls in
///   those states return [`CoreError::Unavailable`] rather than panicking.
/// * Implementations must be `Send + Sync` because the app shares one backend
///   between the UI, the OS layer and every integration.
/// * [`PlayerBackend::state`] is a cheap snapshot: it must not block on the playback
///   engine's own thread and must not perform I/O. Callers poll it on every event.
/// * Reporting is push-only via `state_events`: a backend publishes
///   [`crate::Event::PlayerState`] through that bus whenever state changes. `state()`
///   is for late joiners and for request/response paths (the companion server's
///   `GET /state`).
/// * Commands are advisory: `execute` returns `Ok(())` once the command has been
///   accepted, not when its effect is observable. Effects arrive as state events.
pub trait PlayerBackend: Send + Sync {
    /// Starts the engine (creates the webview, opens the audio device, …).
    ///
    /// Idempotent: calling it while already started is a no-op that returns `Ok`.
    fn start(&self) -> BoxFuture<'_, Result<(), CoreError>>;

    /// Stops the engine and releases its resources.
    ///
    /// Idempotent: calling it while stopped is a no-op that returns `Ok`.
    fn shutdown(&self) -> BoxFuture<'_, Result<(), CoreError>>;

    /// Whether the engine is currently able to accept commands.
    fn is_started(&self) -> bool;

    /// Notifies the backend that the machine resumed from sleep/standby.
    ///
    /// Backends that supervise a child process or connection override this to reset
    /// heartbeat timers and probe/recover the peer after a stale sleep connection. The
    /// default is a no-op so in-process backends and mocks need no changes. Must be
    /// cheap and non-blocking.
    fn on_system_resume(&self) {}

    /// The pointer rests (`hover`) or is pressed on a song that may be played
    /// next: a backend may ask for it ahead. Must be cheap and non-blocking.
    fn prepare(&self, _video_id: &str, _hover: bool) {}

    /// The current player state snapshot.
    fn state(&self) -> PlayerState;

    /// Executes one command.
    ///
    /// Implementations validate their arguments (volume range, seek position, queue
    /// index) and return [`CoreError::InvalidArgument`] on rejection, matching the
    /// original's server-side validation rules. For the two command families the
    /// original had no equivalent for, a backend may return
    /// [`CoreError::Unsupported`].
    fn execute(&self, command: Command) -> BoxFuture<'_, Result<(), CoreError>>;

    /// Sets the repeat mode directly (some OS integrations report the mode rather
    /// than a "cycle" request; this avoids synthesising a cycle from a snapshot).
    ///
    /// The default implementation cycles until the requested mode is reached, which
    /// is correct for any backend whose mode space is the three known modes.
    fn set_repeat_mode(&self, mode: RepeatMode) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move {
            let current = self.state().queue.map(|queue| queue.repeat_mode).unwrap_or_default();
            if current == mode {
                return Ok(());
            }
            let mut mode_now = current;
            for _ in 0..3 {
                mode_now = mode_now.cycle();
                if mode_now == mode {
                    break;
                }
            }
            self.execute(Command::RepeatMode(mode_now)).await
        })
    }

    /// Captures the full playback session for a lossless engine hand-over:
    /// queue order/metadata, selected index, shuffle/repeat, current track and
    /// position, volume/mute. Backends with richer state may override this;
    /// the default returns [`Self::state`].
    fn capture_playback_session(&self) -> PlayerState {
        self.state()
    }

    /// Restores a session captured by [`Self::capture_playback_session`] on a
    /// freshly selected engine without racing an API queue fetch. The default
    /// implementation replays commands for backends that do not override it.
    fn restore_playback_session(
        &self,
        snapshot: &PlayerState,
    ) -> BoxFuture<'_, Result<(), CoreError>> {
        let snapshot = snapshot.clone();
        Box::pin(async move {
            let has_queue = snapshot
                .queue
                .as_ref()
                .is_some_and(|queue| !queue.items.is_empty() || !queue.automix_items.is_empty());
            if snapshot.track.is_none() && !has_queue {
                self.execute(Command::Pause).await?;
                return Ok(());
            }
            if let Some(track) = snapshot.track.as_ref() {
                self.execute(Command::Navigate(NavigateTarget {
                    video_id: track.id.clone(),
                    playlist_id: snapshot.playlist_id.clone(),
                    as_video: false,
                }))
                .await?;
            }
            if let Some(queue) = snapshot.queue.as_ref() {
                if queue.shuffle_enabled {
                    self.execute(Command::Shuffle).await?;
                }
                self.execute(Command::RepeatMode(queue.repeat_mode)).await?;
            }
            self.execute(Command::SetVolume(snapshot.volume.min(100))).await?;
            if snapshot.muted {
                self.execute(Command::Mute).await?;
            } else {
                self.execute(Command::Unmute).await?;
            }
            if snapshot.track.is_some() {
                self.execute(Command::SeekTo(snapshot.video_progress.max(0.0))).await?;
                if snapshot.track_state == VideoState::Playing {
                    self.execute(Command::Play).await?;
                } else {
                    self.execute(Command::Pause).await?;
                }
            }
            Ok(())
        })
    }

    /// The bus on which this backend publishes [`crate::Event::PlayerState`] and the
    /// other player-facing events.
    ///
    /// Backends own their bus; the app subscribes once and fans out.
    fn state_events(&self) -> crate::bus::EventBus<crate::event::Event>;
}

/// Cheap way to hold a backend without knowing its concrete type.
pub type SharedBackend = std::sync::Arc<dyn PlayerBackend>;

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;

    use super::*;
    use crate::bus::EventBus;
    use crate::event::Event;
    use crate::testing::block_on;

    /// Minimal in-memory backend: enough to pin the trait's default behaviour.
    #[derive(Default)]
    struct FakeBackend {
        started: Mutex<bool>,
        state: Mutex<PlayerState>,
        events: EventBus<Event>,
        executed: Mutex<Vec<Command>>,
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

    #[test]
    fn default_repeat_set_reaches_the_requested_mode() {
        let backend = Arc::new(FakeBackend::default());
        block_on(backend.start()).unwrap();
        backend.state.lock().unwrap().queue =
            Some(crate::models::Queue { repeat_mode: RepeatMode::None, ..Default::default() });

        block_on(backend.set_repeat_mode(RepeatMode::One)).unwrap();
        assert_eq!(*backend.executed.lock().unwrap(), vec![Command::RepeatMode(RepeatMode::One)]);

        // Once the backend reports the mode, asking again sends nothing.
        backend.state.lock().unwrap().queue =
            Some(crate::models::Queue { repeat_mode: RepeatMode::One, ..Default::default() });
        backend.executed.lock().unwrap().clear();
        block_on(backend.set_repeat_mode(RepeatMode::One)).unwrap();
        assert!(backend.executed.lock().unwrap().is_empty());
    }

    #[test]
    fn default_repeat_set_from_unknown_cycles_to_the_target() {
        let backend = Arc::new(FakeBackend::default());
        block_on(backend.start()).unwrap();
        // No queue at all -> current mode is Unknown.
        block_on(backend.set_repeat_mode(RepeatMode::All)).unwrap();
        assert_eq!(*backend.executed.lock().unwrap(), vec![Command::RepeatMode(RepeatMode::All)]);
    }

    #[test]
    fn backend_rejects_commands_before_start() {
        let backend = FakeBackend::default();
        let error = block_on(backend.execute(Command::PlayPause)).unwrap_err();
        assert!(matches!(error, CoreError::Unavailable("player backend")));
        assert!(!backend.is_started());
        block_on(backend.start()).unwrap();
        assert!(backend.is_started());
        block_on(backend.execute(Command::PlayPause)).unwrap();
    }

    #[test]
    fn backend_is_object_safe_and_shareable() {
        let backend: SharedBackend = Arc::new(FakeBackend::default());
        let clone = Arc::clone(&backend);
        let handle = std::thread::spawn(move || {
            let _ = clone.is_started();
        });
        handle.join().unwrap();
        let _bus = backend.state_events();
    }
}

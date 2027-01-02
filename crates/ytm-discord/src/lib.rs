//! `ytm-discord` — Discord Rich Presence.
//!
//! Talks to the local Discord client over its IPC channel (a unix socket, or the
//! named pipe `\\?\pipe\discord-ipc-<n>` on Windows): a handshake with
//! [`CLIENT_ID`], then frames of `int32le` opcode, `int32le` length and JSON, with
//! `PING` answered by `PONG`. Changes are collected briefly before they are sent,
//! the presence is cleared a while after playback stops, and a lost connection is
//! retried a limited number of times before it is reported.
//!
//! # Wiring
//!
//! The app enables and disables the integration through [`ytm_core::Integration`] and
//! either forwards events with [`DiscordPresence::handle_event`] or, preferably, lets the
//! integration subscribe itself:
//!
//! ```no_run
//! use ytm_core::{EventBus, Event, Integration};
//! use ytm_discord::DiscordPresence;
//!
//! let presence = DiscordPresence::new();
//! let bus: EventBus<Event> = EventBus::new();
//! presence.attach(&bus);
//! presence.enable().unwrap();
//! // The settings window's "Discord connection could not be established after 30
//! // attempts" block reads this flag, then toggles the integration to retry.
//! assert!(!presence.connection_failed());
//! # presence.disable().unwrap();
//! ```
//!
//! `attach` subscribes on `enable` and unsubscribes on `disable`, so repeated
//! cycles never stack listeners. A failed connection is a background state, not an
//! `enable` error. Frames over 1 MiB are refused, and disabling forgets the last
//! track so that re-enabling publishes the current one again.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod activity;
pub mod discovery;
pub mod frame;
mod machine;
mod runtime;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ytm_core::{
    CoreError, Event, EventBus, Integration, PlaybackSignal, PlayerState, Subscription,
};

pub use activity::{
    ACTIVITY_TYPE_LISTENING, Activity, ActivityAssets, ActivityButton, ActivityTimestamps,
    BUTTON_LABEL, FIELD_MINIMUM, IMAGE_URL_LIMIT, STATUS_DISPLAY_TYPE_STATE, presence_line,
};
pub use machine::Timings;
use runtime::{Message, RuntimeOptions, WorkerHandle};

/// The Discord application the presence belongs to. This is the only place it is
/// written. Replace it with Vyro's own application id, and in the same change set
/// [`FALLBACK_IMAGE_ASSET`] to a picture name uploaded under this application
/// (for example `vyro-logo`, with a render of `assets/icons/vyro-tray-white.svg`): the picture name is looked
/// up in this application.
pub const CLIENT_ID: &str = "1143202598460076053";

/// The uploaded picture shown when a song has no usable cover; belongs to
/// [`CLIENT_ID`].
pub const FALLBACK_IMAGE_ASSET: &str = "vyro-logo";

/// How long changes are collected before the presence is sent.
pub const DEBOUNCE: Duration = Duration::from_millis(1000);

/// How long after playback stops the presence is cleared.
pub const PAUSE_CLEAR_DELAY: Duration = Duration::from_secs(30);

/// Wait between two attempts to reach Discord.
pub const RETRY_DELAY: Duration = Duration::from_secs(5);

/// Attempts before the connection is reported as failed.
pub const MAX_RETRIES: u32 = 30;

/// Largest string Discord accepts in a presence field (spec §14.2).
pub const FIELD_LIMIT: usize = 128;

/// Options for a [`DiscordPresence`] instance.
///
/// [`DiscordOptions::default`] is the shipped configuration. The other fields exist so
/// tests can shorten the timings, point socket discovery at a temporary directory and
/// pin the clock; the app never needs to set them.
#[derive(Clone, Default)]
pub struct DiscordOptions {
    /// Debounce, pause-clear, retry timings and retry count.
    pub timings: Timings,
    /// Overrides the socket directory/prefix instead of asking the environment.
    pub socket_prefix: Option<PathBuf>,
    /// PID reported in `SET_ACTIVITY.args.pid`; `None` means this process.
    pub pid: Option<u32>,
    /// Clock returning milliseconds since the Unix epoch; `None` means the system clock.
    pub now_ms: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    /// Bound for a single socket/pipe write; `None` uses the production 5-second limit.
    pub write_timeout: Option<Duration>,
}

impl std::fmt::Debug for DiscordOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscordOptions")
            .field("timings", &self.timings)
            .field("socket_prefix", &self.socket_prefix)
            .field("pid", &self.pid)
            .field("now_ms", &self.now_ms.as_ref().map(|_| "<clock>"))
            .finish()
    }
}

/// The Discord rich presence integration.
///
/// Cheap to clone-free share: construct once and keep it in an `Arc` if several modules
/// need to enable it; `enable`/`disable` are serialised internally.
pub struct DiscordPresence {
    inner: Arc<Inner>,
}

struct Inner {
    enabled: AtomicBool,
    /// Set by the worker when the 30th retry has failed.
    connection_failed: Arc<AtomicBool>,
    lifecycle: Mutex<Lifecycle>,
    bus: Mutex<Option<EventBus<Event>>>,
    options: DiscordOptions,
}

#[derive(Default)]
struct Lifecycle {
    worker: Option<WorkerHandle>,
    sender: Option<std::sync::mpsc::Sender<Message>>,
    subscription: Option<Subscription<Event>>,
}

impl std::fmt::Debug for DiscordPresence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiscordPresence")
            .field("enabled", &self.is_enabled())
            .field("connection_failed", &self.connection_failed())
            .finish()
    }
}

impl Default for DiscordPresence {
    fn default() -> Self {
        Self::new()
    }
}

impl DiscordPresence {
    /// Creates a disabled presence integration with the shipped settings.
    pub fn new() -> Self {
        Self::with_options(DiscordOptions::default())
    }

    /// Creates a disabled presence integration with explicit options (tests/embedding).
    pub fn with_options(options: DiscordOptions) -> Self {
        Self {
            inner: Arc::new(Inner {
                enabled: AtomicBool::new(false),
                connection_failed: Arc::new(AtomicBool::new(false)),
                lifecycle: Mutex::new(Lifecycle::default()),
                bus: Mutex::new(None),
                options,
            }),
        }
    }

    /// Whether Discord could not be reached after [`MAX_RETRIES`] attempts.
    ///
    /// The original kept this in its memory store as `discordPresenceConnectionFailed`
    /// so the settings window could show "Discord connection could not be established
    /// after 30 attempts" plus a Retry button (F365). The app reads this flag and toggles
    /// the integration to retry; disabling clears it.
    pub fn connection_failed(&self) -> bool {
        self.inner.connection_failed.load(Ordering::Acquire)
    }

    /// Subscribes to player events for every future `enable`.
    ///
    /// The subscription is owned by the integration: `enable` installs it and `disable`
    /// removes it. Attaching while enabled installs it immediately.
    pub fn attach(&self, bus: &EventBus<Event>) {
        let bus = bus.clone();
        *self.inner.bus.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(bus.clone());
        let mut lifecycle =
            self.inner.lifecycle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(sender) = &lifecycle.sender {
            lifecycle.subscription = Some(subscribe(&bus, sender.clone()));
        }
    }

    /// Handles one event when the app forwards events itself.
    ///
    /// Events are ignored while disabled. Do not combine this with [`Self::attach`] for
    /// the same bus or every state would be processed twice.
    pub fn handle_event(&self, event: &Event) {
        match event {
            Event::PlayerState(state) => self.on_player_state(state),
            Event::PlaybackSignal(signal) => self.on_playback_signal(*signal),
            _ => {}
        }
    }

    /// Reports a new player state to the presence.
    pub fn on_player_state(&self, state: &PlayerState) {
        self.send(Message::State(Box::new(state.clone())));
    }

    /// Reports a playback signal to the presence (it does not change the presence).
    pub fn on_playback_signal(&self, signal: PlaybackSignal) {
        self.send(Message::Signal(signal));
    }

    fn send(&self, message: Message) {
        let sender = {
            let lifecycle =
                self.inner.lifecycle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            lifecycle.sender.clone()
        };
        if let Some(sender) = sender {
            let _ = sender.send(message);
        }
    }
}

fn subscribe(
    bus: &EventBus<Event>,
    sender: std::sync::mpsc::Sender<Message>,
) -> Subscription<Event> {
    bus.subscribe(move |event| match event {
        Event::PlayerState(state) => {
            let _ = sender.send(Message::State(Box::new(state.as_ref().clone())));
        }
        Event::PlaybackSignal(signal) => {
            let _ = sender.send(Message::Signal(*signal));
        }
        _ => {}
    })
}

impl Integration for DiscordPresence {
    fn name(&self) -> &'static str {
        "discord-presence"
    }

    fn display_name(&self) -> &'static str {
        "Discord Rich Presence"
    }

    fn is_enabled(&self) -> bool {
        self.inner.enabled.load(Ordering::Acquire)
    }

    fn enable(&self) -> Result<(), CoreError> {
        let mut lifecycle =
            self.inner.lifecycle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.is_enabled() {
            return Ok(());
        }
        let bus = self.inner.bus.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        self.inner.connection_failed.store(false, Ordering::Release);
        let options = RuntimeOptions {
            timings: self.inner.options.timings,
            socket_prefix: self
                .inner
                .options
                .socket_prefix
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            pid: self.inner.options.pid.unwrap_or_else(std::process::id),
            now_ms: self.inner.options.now_ms.clone(),
            write_timeout: self
                .inner
                .options
                .write_timeout
                .unwrap_or(runtime::DEFAULT_WRITE_TIMEOUT),
        };
        let worker = runtime::spawn_worker(options, Arc::clone(&self.inner.connection_failed))
            .map_err(|error| CoreError::integration(format!("discord worker: {error}")))?;
        let subscription = bus.map(|bus| subscribe(&bus, worker.sender.clone()));
        lifecycle.sender = Some(worker.sender.clone());
        lifecycle.subscription = subscription;
        lifecycle.worker = Some(worker);
        self.inner.enabled.store(true, Ordering::Release);
        Ok(())
    }

    fn disable(&self) -> Result<(), CoreError> {
        let mut lifecycle =
            self.inner.lifecycle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(subscription) = lifecycle.subscription.take() {
            subscription.unsubscribe();
        }
        lifecycle.sender = None;
        if let Some(worker) = lifecycle.worker.take() {
            worker.shutdown();
        }
        self.inner.enabled.store(false, Ordering::Release);
        self.inner.connection_failed.store(false, Ordering::Release);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_core::{Thumbnail, Track, VideoState};

    #[test]
    fn constants_are_pinned() {
        assert_eq!(CLIENT_ID, "1143202598460076053");
        assert_eq!(MAX_RETRIES, 30);
        assert_eq!(FIELD_LIMIT, 128);
        assert_eq!(DEBOUNCE.as_millis(), 1000);
        assert_eq!(PAUSE_CLEAR_DELAY.as_secs(), 30);
        assert_eq!(RETRY_DELAY.as_secs(), 5);
    }

    #[test]
    fn lifecycle_is_idempotent_and_reports_enabled_while_running() {
        let presence = DiscordPresence::new();
        let integration: &dyn Integration = &presence;
        assert_eq!(integration.name(), "discord-presence");
        assert_eq!(integration.display_name(), "Discord Rich Presence");
        assert!(!integration.is_enabled());

        integration.enable().unwrap();
        assert!(integration.is_enabled());
        integration.enable().unwrap();
        assert!(integration.is_enabled());
        assert!(!presence.connection_failed());

        integration.disable().unwrap();
        assert!(!integration.is_enabled());
        integration.disable().unwrap();
        assert!(!integration.is_enabled());
        assert!(!presence.connection_failed());
    }

    #[test]
    fn attach_then_enable_subscribes_and_disable_unsubscribes() {
        let presence = DiscordPresence::new();
        let bus: EventBus<Event> = EventBus::new();
        presence.attach(&bus);
        assert_eq!(bus.subscriber_count(), 0, "attach must not subscribe while disabled");

        presence.enable().unwrap();
        assert_eq!(bus.subscriber_count(), 1);
        presence.enable().unwrap();
        assert_eq!(bus.subscriber_count(), 1, "idempotent enable");

        presence.disable().unwrap();
        assert_eq!(bus.subscriber_count(), 0);

        for _ in 0..3 {
            presence.enable().unwrap();
            assert_eq!(bus.subscriber_count(), 1);
            presence.disable().unwrap();
            assert_eq!(bus.subscriber_count(), 0);
        }
    }

    #[test]
    fn events_published_while_disabled_do_not_start_anything() {
        let presence = DiscordPresence::new();
        let bus: EventBus<Event> = EventBus::new();
        presence.attach(&bus);
        let mut track = Track::placeholder("v1");
        track.title = "Song".into();
        track.author = "Artist".into();
        track.thumbnails = vec![Thumbnail::new("https://img/x.jpg")];
        track.metadata_filled = true;
        bus.publish(&Event::PlayerState(Box::new(PlayerState {
            track_state: VideoState::Playing,
            track: Some(track),
            ..PlayerState::default()
        })));
        assert!(!presence.is_enabled());
        assert_eq!(bus.subscriber_count(), 0);
    }

    #[test]
    fn an_unknown_event_is_ignored_by_handle_event() {
        let presence = DiscordPresence::new();
        presence.handle_event(&Event::ViewRecreated);
        assert!(!presence.is_enabled());
    }
}

//! Background play-history reporting.
//!
//! The player event bus only sends a tiny non-blocking sample to a dedicated
//! counter thread; the network report runs on a second thread, one at a time,
//! through a small bounded queue. Nothing here runs on the playback path, under
//! the controller's state lock, or on the UI thread. A report is tagged with the
//! account session generation it was counted under and is dropped if the user
//! signs out or switches accounts. A stop answer turns reporting off (and sets
//! the existing playback STOP notice) until the user resets it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use ytm_api::{Cancellation, ListenCounter, ListenSample, PlayReport};
use ytm_core::{Event, EventBus, PlayerState, Subscription, VideoState};
use ytm_store::SettingsStore;

use crate::controller::Controller;
use crate::engine::Player;

/// Settings key for the history switch.
pub const REPORT_HISTORY_KEY: &str = "playback.reportHistory";

/// Bounded report queue length (one report in flight, the rest wait or are dropped).
const REPORT_QUEUE_CAPACITY: usize = 8;
/// Bounded player-state observation queue (samples are small; drop when full).
const OBSERVATION_QUEUE_CAPACITY: usize = 64;

#[derive(Debug, Clone)]
struct Observation {
    video_id: Option<String>,
    track_state: VideoState,
    progress_secs: f64,
    duration_secs: u32,
    is_preview: bool,
}

enum ObservationMessage {
    Sample(Observation),
    Shutdown,
}

struct ReportJob {
    video_id: String,
    generation: u64,
}

enum ReportMessage {
    Report(ReportJob),
    Shutdown,
}

struct Shared {
    stopped: AtomicBool,
    shutting_down: AtomicBool,
    active_cancel: Mutex<Option<Cancellation>>,
}

/// The app's background history reporter.
pub struct HistoryReporter {
    shared: Arc<Shared>,
    observation_tx: SyncSender<ObservationMessage>,
    report_tx: SyncSender<ReportMessage>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    subscription: Mutex<Option<Subscription<Event>>>,
}

impl HistoryReporter {
    /// Starts the counter and report threads and subscribes to player state events.
    pub fn start(
        controller: Controller,
        store: SettingsStore,
        player: Option<Arc<Player>>,
        bus: &EventBus<Event>,
    ) -> Result<Self, std::io::Error> {
        let shared = Arc::new(Shared {
            stopped: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            active_cancel: Mutex::new(None),
        });
        let (observation_tx, observation_rx) =
            mpsc::sync_channel::<ObservationMessage>(OBSERVATION_QUEUE_CAPACITY);
        let (report_tx, report_rx) = mpsc::sync_channel::<ReportMessage>(REPORT_QUEUE_CAPACITY);
        let sub_tx = observation_tx.clone();
        let subscription = bus.subscribe(move |event| {
            let Event::PlayerState(state) = event else {
                return;
            };
            let observation = observation_from_state(state);
            let _ = sub_tx.try_send(ObservationMessage::Sample(observation));
        });

        let counter_shared = Arc::clone(&shared);
        let counter_controller = controller.clone();
        let counter_store = store.clone();
        let counter_player = player.clone();
        let counter_tx = report_tx.clone();
        let counter_handle = std::thread::Builder::new()
            .name("ytm-history-counter".to_owned())
            .stack_size(256 * 1024)
            .spawn(move || {
                counter_loop(
                    counter_shared,
                    counter_controller,
                    counter_store,
                    counter_player,
                    counter_tx,
                    observation_rx,
                );
            })?;

        let report_shared = Arc::clone(&shared);
        let report_controller = controller;
        let report_store = store;
        let report_player = player;
        let report_handle = match std::thread::Builder::new()
            .name("ytm-history-report".to_owned())
            .stack_size(256 * 1024)
            .spawn(move || {
                report_loop(
                    report_shared,
                    report_controller,
                    report_store,
                    report_player,
                    report_rx,
                );
            }) {
            Ok(handle) => handle,
            Err(error) => {
                let _ = observation_tx.send(ObservationMessage::Shutdown);
                let _ = counter_handle.join();
                return Err(error);
            }
        };

        Ok(Self {
            shared,
            observation_tx,
            report_tx,
            threads: Mutex::new(vec![counter_handle, report_handle]),
            subscription: Mutex::new(Some(subscription)),
        })
    }

    /// Whether reporting is off after a YouTube stop answer.
    pub fn is_stopped(&self) -> bool {
        self.shared.stopped.load(Ordering::Acquire)
    }

    /// Allows reporting again after the user resets the STOP notice.
    pub fn reset_stopped(&self) {
        self.shared.stopped.store(false, Ordering::Release);
    }

    /// Stops both worker threads and joins them. Idempotent.
    pub fn shutdown(self: &Arc<Self>) {
        if self.shared.shutting_down.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(cancel) =
            self.shared.active_cancel.lock().unwrap_or_else(PoisonError::into_inner).take()
        {
            cancel.cancel();
        }
        if let Some(subscription) =
            self.subscription.lock().unwrap_or_else(PoisonError::into_inner).take()
        {
            subscription.unsubscribe();
        }
        let _ = self.observation_tx.send(ObservationMessage::Shutdown);
        let _ = self.report_tx.send(ReportMessage::Shutdown);
        let handles =
            std::mem::take(&mut *self.threads.lock().unwrap_or_else(PoisonError::into_inner));
        for handle in handles {
            let _ = handle.join();
        }
    }
}

fn observation_from_state(state: &PlayerState) -> Observation {
    let (video_id, duration_secs) = match state.track.as_ref() {
        Some(track) => (Some(track.id.clone()), track.duration_seconds),
        None => (None, 0),
    };
    Observation {
        video_id,
        track_state: state.track_state,
        progress_secs: state.video_progress,
        duration_secs,
        // Previews have their own output and never change the player state, so
        // nothing that arrives here is one.
        is_preview: false,
    }
}

fn setting_enabled(store: &SettingsStore) -> bool {
    store.get_bool(REPORT_HISTORY_KEY).unwrap_or(true)
}

fn stop_requested(shared: &Shared, player: Option<&Arc<Player>>) -> bool {
    shared.stopped.load(Ordering::Acquire)
        || player.is_some_and(|player| player.stop_reason().is_some())
}

fn counter_loop(
    shared: Arc<Shared>,
    controller: Controller,
    store: SettingsStore,
    player: Option<Arc<Player>>,
    report_tx: SyncSender<ReportMessage>,
    rx: Receiver<ObservationMessage>,
) {
    let mut counter = ListenCounter::new();
    let mut initialized = false;
    let mut active_generation: Option<u64> = None;
    let mut last_video: Option<String> = None;
    let mut suppressed: Option<(String, f64)> = None;

    while let Ok(message) = rx.recv() {
        let ObservationMessage::Sample(observation) = message else {
            break;
        };
        if shared.shutting_down.load(Ordering::Acquire) {
            break;
        }

        let generation = controller.active_session_generation();
        if !initialized {
            initialized = true;
            active_generation = generation;
        } else if generation != active_generation {
            counter.reset();
            suppressed = last_video.clone().map(|video| (video, observation.progress_secs));
            active_generation = generation;
        }
        last_video = observation.video_id.clone();

        if stop_requested(&shared, player.as_ref())
            || !setting_enabled(&store)
            || generation.is_none()
        {
            counter.reset();
            continue;
        }

        if let Some((video, last_progress)) = suppressed.take()
            && observation.video_id.as_deref() == Some(video.as_str())
        {
            let restarted = observation.progress_secs <= 1.0 && last_progress > 1.0
                || observation.progress_secs < last_progress - 3.0;
            if !restarted {
                suppressed = Some((video, observation.progress_secs));
                continue;
            }
        }

        let sample = ListenSample {
            video_id: observation.video_id.as_deref().unwrap_or(""),
            track_state: observation.track_state,
            progress_secs: observation.progress_secs,
            duration_secs: observation.duration_secs,
            is_preview: observation.is_preview,
        };
        let Some(reached) = counter.observe(sample) else {
            continue;
        };
        if stop_requested(&shared, player.as_ref()) || !setting_enabled(&store) {
            continue;
        }
        let Some(generation) = generation else {
            continue;
        };
        let job = ReportJob { video_id: reached.video_id, generation };
        match report_tx.try_send(ReportMessage::Report(job)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                ytm_log::debug!("history report queue full; dropped one play");
            }
            Err(TrySendError::Disconnected(_)) => break,
        }
    }
}

fn report_loop(
    shared: Arc<Shared>,
    controller: Controller,
    store: SettingsStore,
    player: Option<Arc<Player>>,
    rx: Receiver<ReportMessage>,
) {
    while let Ok(message) = rx.recv() {
        let ReportMessage::Report(job) = message else {
            break;
        };
        if shared.shutting_down.load(Ordering::Acquire) {
            break;
        }
        if stop_requested(&shared, player.as_ref()) || !setting_enabled(&store) {
            continue;
        }
        if controller.active_session_generation() != Some(job.generation) {
            ytm_log::debug!("history report dropped: account changed or signed out");
            continue;
        }

        let cancel = Cancellation::new();
        {
            let mut active = shared.active_cancel.lock().unwrap_or_else(PoisonError::into_inner);
            if shared.shutting_down.load(Ordering::Acquire) {
                cancel.cancel();
            }
            *active = Some(cancel.clone());
        }
        let result = controller.report_play_for_generation(&job.video_id, job.generation, &cancel);
        *shared.active_cancel.lock().unwrap_or_else(PoisonError::into_inner) = None;
        if shared.shutting_down.load(Ordering::Acquire) {
            break;
        }
        match result {
            PlayReport::Reported => ytm_log::debug!("history report: reported"),
            PlayReport::NotOffered => ytm_log::debug!("history report: not offered"),
            PlayReport::SignedOut => ytm_log::debug!("history report: signed out"),
            PlayReport::Failed => ytm_log::warn!("history report failed"),
            PlayReport::Stopped(kind) => {
                shared.stopped.store(true, Ordering::Release);
                ytm_log::warn!("history report stopped: {}", kind.label());
                if let Some(player) = &player {
                    player.stop(kind);
                } else {
                    ytm_log::warn!("vyro-player: bot-check-or-sign-in-required");
                }
            }
        }
    }
}

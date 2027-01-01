//! The UI event channel: the only way background workers wake the UI.
//!
//! Workers never touch the [`ytm_ui::ViewModel`] directly. They push a [`UiEvent`] and
//! the channel calls the registered wake callback (in the binary this is
//! `egui::Context::request_repaint`). When nothing is pushed, nothing wakes, so the UI
//! sleeps between events.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ytm_ui::UiEvent;
use ytm_ui::notice::{Kind, Notice};

type Wake = Arc<dyn Fn() + Send + Sync + 'static>;
type Alert = Arc<dyn Fn(Notice) + Send + Sync + 'static>;
/// Whether this update is news (and records that it was said).
type Once = Arc<dyn Fn(&Notice) -> bool + Send + Sync + 'static>;
type Visible = Arc<dyn Fn() -> bool + Send + Sync + 'static>;

/// Position reports wake the UI no more often than this: twice a second, with
/// room for the engine's 500 ms tick arriving a little early.
const PROGRESS_WAKE: Duration = Duration::from_millis(450);

/// How long a stop has to last before Windows is told.
const ALERT_DELAY: Duration = Duration::from_millis(if cfg!(test) { 40 } else { 3_000 });
/// Windows hears of a stop no more often than this.
const ALERT_AGAIN: Duration = Duration::from_secs(600);

#[derive(Default)]
struct Inner {
    queue: Mutex<VecDeque<UiEvent>>,
    wake: Mutex<Option<Wake>>,
    pushes: AtomicU64,
    wakes: AtomicU64,
    last_wake: Mutex<Option<Instant>>,
    /// Whether the main window shows; unset means it does.
    visible: Mutex<Option<Visible>>,
    miniplayer: AtomicBool,
    /// Sends a Windows notification.
    alert: Mutex<Option<Alert>>,
    alerted: Mutex<Option<Instant>>,
    once: Mutex<Option<Once>>,
    playing: AtomicBool,
    picked: Mutex<Option<String>>,
}

/// Cloneable queue of [`UiEvent`]s plus the UI wake callback.
#[derive(Clone, Default)]
pub struct UiChannel {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for UiChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UiChannel")
            .field("pending", &self.len())
            .field("pushes", &self.pushes())
            .field("wakes", &self.wakes())
            .finish()
    }
}

impl UiChannel {
    /// Creates an empty channel with no wake callback yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the callback used to wake the UI (for eframe, `request_repaint`).
    pub fn set_wake(&self, wake: Wake) {
        *self.inner.wake.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(wake);
    }

    /// Queues an event and wakes the UI.
    pub fn push(&self, event: UiEvent) {
        self.enqueue(event);
        self.wake();
    }

    /// Queues an event without calling the wake callback, for callers that hold
    /// a lock. They must call [`UiChannel::wake`] after releasing it.
    pub(crate) fn enqueue(&self, event: UiEvent) {
        self.follow(&event);
        if let UiEvent::UpdateReady(version) = &event {
            self.update_ready(version);
        }
        if let UiEvent::Notice(notice) = &event {
            if notice.alerts() {
                self.alert(notice.clone());
            }
            // Nobody sees it, and it would be old by the time somebody does.
            if notice.kind() == Kind::Quiet && !self.shows() {
                return;
            }
        }
        self.inner.queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push_back(event);
        self.inner.pushes.fetch_add(1, Ordering::Relaxed);
    }

    /// Who sends a Windows notification.
    pub(crate) fn set_alert(&self, alert: Alert) {
        *self.inner.alert.lock().unwrap_or_else(|p| p.into_inner()) = Some(alert);
    }

    /// Remembers which updates were said.
    pub(crate) fn set_once(&self, once: Once) {
        *self.inner.once.lock().unwrap_or_else(|p| p.into_inner()) = Some(once);
    }

    /// Which song the user asked to play.
    pub(crate) fn pick(&self, video_id: &str) {
        let mut picked = self.inner.picked.lock().unwrap_or_else(|p| p.into_inner());
        *picked = Some(video_id.to_string());
    }

    /// Whether the user asked for this song; answers once per pick.
    pub(crate) fn take_pick(&self, video_id: &str) -> bool {
        let mut picked = self.inner.picked.lock().unwrap_or_else(|p| p.into_inner());
        picked.take_if(|id| id == video_id).is_some()
    }

    /// Settings shows a ready update. Windows says it too, once per version, if
    /// no window shows.
    fn update_ready(&self, version: &str) {
        if self.shows() {
            return;
        }
        let notice = Notice::UpdateReady(version.to_string());
        let once = self.inner.once.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if once.is_some_and(|once| once(&notice)) {
            self.alert(notice);
        }
    }

    fn follow(&self, event: &UiEvent) {
        if let UiEvent::PlayerState(state) = event {
            let playing = state.track_state == ytm_core::VideoState::Playing;
            self.inner.playing.store(playing, Ordering::SeqCst);
        }
    }

    fn shows(&self) -> bool {
        let visible = self.inner.visible.lock().unwrap_or_else(|p| p.into_inner()).clone();
        self.inner.miniplayer.load(Ordering::SeqCst) || visible.is_none_or(|shows| shows())
    }

    /// An update is always told. A stop is told only if no window shows and
    /// nothing plays a moment later.
    fn alert(&self, notice: Notice) {
        let Some(alert) = self.inner.alert.lock().unwrap_or_else(|p| p.into_inner()).clone() else {
            return;
        };
        let channel = self.clone();
        let spawned = std::thread::Builder::new().name("ytm-alert".into()).spawn(move || {
            if !matches!(notice, Notice::UpdateReady(_)) {
                std::thread::sleep(ALERT_DELAY);
                if channel.shows() || channel.inner.playing.load(Ordering::SeqCst) {
                    return;
                }
                let mut last = channel.inner.alerted.lock().unwrap_or_else(|p| p.into_inner());
                if last.is_some_and(|at| at.elapsed() < ALERT_AGAIN) {
                    return;
                }
                *last = Some(Instant::now());
            }
            alert(notice);
        });
        if let Err(error) = spawned {
            ytm_log::warn!("could not send a notification: {error}");
        }
    }

    /// Tells position reports whether anything on screen follows them.
    pub(crate) fn set_visible_source(&self, visible: Visible) {
        *self.inner.visible.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(visible);
    }

    /// The miniplayer follows the position even with the main window hidden.
    pub(crate) fn set_miniplayer_open(&self, open: bool) {
        self.inner.miniplayer.store(open, Ordering::SeqCst);
    }

    /// Queues a report that differs from the one before it in position only. It
    /// replaces one still waiting, and wakes the UI rarely, or not at all while
    /// no window shows.
    pub(crate) fn push_progress(&self, event: UiEvent) {
        self.follow(&event);
        {
            let mut queue = self.inner.queue.lock().unwrap_or_else(|p| p.into_inner());
            match queue.back_mut() {
                Some(last @ UiEvent::PlayerState(_)) => *last = event,
                _ => queue.push_back(event),
            }
        }
        self.inner.pushes.fetch_add(1, Ordering::Relaxed);
        let watched = self.shows();
        let recent = self
            .inner
            .last_wake
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some_and(|at| at.elapsed() < PROGRESS_WAKE);
        if watched && !recent {
            self.wake();
        }
    }

    /// Wakes the UI without queueing an event (used by window/authorizer state).
    pub fn wake(&self) {
        let wake = self.inner.wake.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        if let Some(wake) = wake {
            self.inner.wakes.fetch_add(1, Ordering::Relaxed);
            *self.inner.last_wake.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
            wake();
        }
    }

    /// Drains every queued event in order.
    pub fn drain(&self) -> Vec<UiEvent> {
        let mut queue = self.inner.queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.drain(..).collect()
    }

    /// Number of events waiting.
    pub fn len(&self) -> usize {
        self.inner.queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).len()
    }

    /// Whether no event is waiting.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total events pushed since creation.
    pub fn pushes(&self) -> u64 {
        self.inner.pushes.load(Ordering::Relaxed)
    }

    /// Total wake callbacks invoked since creation.
    pub fn wakes(&self) -> u64 {
        self.inner.wakes.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_core::PlayerState;

    fn report(position: f64) -> UiEvent {
        UiEvent::PlayerState(Box::new(PlayerState {
            video_progress: position,
            ..PlayerState::default()
        }))
    }

    #[test]
    fn position_reports_are_coalesced_and_quiet_while_hidden() {
        let channel = UiChannel::new();
        channel.set_wake(Arc::new(|| {}));
        for position in 0..20 {
            channel.push_progress(report(f64::from(position)));
        }
        assert_eq!((channel.len(), channel.wakes()), (1, 1));
        channel.set_visible_source(Arc::new(|| false));
        std::thread::sleep(PROGRESS_WAKE);
        channel.push_progress(report(20.0));
        assert_eq!(channel.wakes(), 1);
        channel.set_miniplayer_open(true);
        channel.push_progress(report(21.0));
        assert_eq!(channel.wakes(), 2);
    }

    #[test]
    fn a_hidden_window_only_alerts_for_a_stop() {
        let channel = UiChannel::new();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&sent);
        channel.set_alert(Arc::new(move |notice| record.lock().unwrap().push(notice)));
        channel.set_visible_source(Arc::new(|| false));
        let stopped = Notice::PlaybackStopped("Playback stopped".into());
        channel.push(UiEvent::Notice(Notice::QueueCleared));
        channel.push(UiEvent::Notice(stopped.clone()));
        channel.push(UiEvent::Notice(stopped.clone()));
        assert_eq!(channel.len(), 2, "the confirmation is dropped");
        std::thread::sleep(ALERT_DELAY * 5);
        assert_eq!(*sent.lock().unwrap(), [stopped]);
    }

    #[test]
    fn a_shown_window_or_a_recovery_alerts_nothing() {
        let channel = UiChannel::new();
        let sent = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&sent);
        channel.set_alert(Arc::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        channel.push(UiEvent::Notice(Notice::SongFailed("no".into())));
        std::thread::sleep(ALERT_DELAY * 5);
        channel.set_visible_source(Arc::new(|| false));
        channel.push(UiEvent::Notice(Notice::SongFailed("no".into())));
        channel.push(UiEvent::PlayerState(Box::new(ytm_core::PlayerState {
            track_state: ytm_core::VideoState::Playing,
            ..Default::default()
        })));
        std::thread::sleep(ALERT_DELAY * 5);
        assert_eq!(sent.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_update_is_told_to_windows_once_and_only_while_hidden() {
        let channel = UiChannel::new();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&sent);
        channel.set_alert(Arc::new(move |notice| record.lock().unwrap().push(notice)));
        let said = Mutex::new(Vec::new());
        channel.set_once(Arc::new(move |notice| {
            let mut said = said.lock().unwrap();
            let new = !said.contains(notice);
            said.push(notice.clone());
            new
        }));
        let ready = || UiEvent::UpdateReady("9.9.9".into());
        channel.push(ready());
        channel.set_visible_source(Arc::new(|| false));
        channel.push(ready());
        channel.push(ready());
        std::thread::sleep(ALERT_DELAY * 5);
        assert_eq!(*sent.lock().unwrap(), [Notice::UpdateReady("9.9.9".into())]);
        assert_eq!(channel.len(), 3, "no message of its own in the app");
    }

    #[test]
    fn a_pick_answers_once_for_its_own_song() {
        let channel = UiChannel::new();
        channel.pick("a");
        assert!(!channel.take_pick("b"));
        assert!(channel.take_pick("a"));
        assert!(!channel.take_pick("a"));
    }
}

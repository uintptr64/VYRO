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

type Wake = Arc<dyn Fn() + Send + Sync + 'static>;
type Visible = Arc<dyn Fn() -> bool + Send + Sync + 'static>;

/// Position reports wake the UI no more often than this: twice a second, with
/// room for the engine's 500 ms tick arriving a little early.
const PROGRESS_WAKE: Duration = Duration::from_millis(450);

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
        self.inner.queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push_back(event);
        self.inner.pushes.fetch_add(1, Ordering::Relaxed);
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
        {
            let mut queue = self.inner.queue.lock().unwrap_or_else(|p| p.into_inner());
            match queue.back_mut() {
                Some(last @ UiEvent::PlayerState(_)) => *last = event,
                _ => queue.push_back(event),
            }
        }
        self.inner.pushes.fetch_add(1, Ordering::Relaxed);
        let visible = self.inner.visible.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let watched =
            self.inner.miniplayer.load(Ordering::SeqCst) || visible.is_none_or(|shows| shows());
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
}

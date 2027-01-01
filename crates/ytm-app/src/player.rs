//! A complete in-memory [`PlayerBackend`] for the demo binary and offline runs.
//!
//! The native audio engine (`ytm-native-audio`) plugs into the same
//! `PlayerBackend` trait. This fake keeps the demo shell interactive: play/pause,
//! volume, mute, seek, like/dislike and navigation mutate a synthetic state and publish
//! it on the backend's event bus, so every integration sees real state transitions.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use ytm_core::{
    BoxFuture, Command, CoreError, Event, EventBus, LikeStatus, PlayerBackend, PlayerState, Queue,
    QueueItem, Track, VideoState,
};

/// In-memory playback backend used when no real player host is present.
pub struct DemoPlayerBackend {
    started: AtomicBool,
    state: Mutex<PlayerState>,
    executed: Mutex<Vec<Command>>,
    events: EventBus<Event>,
}

impl std::fmt::Debug for DemoPlayerBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DemoPlayerBackend")
            .field("started", &self.started.load(Ordering::Acquire))
            .finish()
    }
}

impl Default for DemoPlayerBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl DemoPlayerBackend {
    /// Creates a stopped fake player with default state.
    pub fn new() -> Self {
        Self {
            started: AtomicBool::new(false),
            state: Mutex::new(PlayerState::default()),
            executed: Mutex::new(Vec::new()),
            events: EventBus::new(),
        }
    }

    /// Every command accepted so far, in order.
    pub fn executed(&self) -> Vec<Command> {
        self.executed.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Replaces the state and publishes it on the bus (for tests/demo scripts).
    pub fn set_state(&self, state: PlayerState) {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = state.clone();
        self.events.publish(&Event::PlayerState(Box::new(state)));
    }

    /// Publishes an arbitrary event on the backend bus.
    pub fn publish(&self, event: Event) {
        self.events.publish(&event);
    }

    /// Simulates a player-host crash: marks the backend stopped and publishes a load
    /// failure so the controller shows `Unavailable` and can restart on the next action.
    pub fn simulate_crash(&self) {
        self.started.store(false, Ordering::Release);
        self.events.publish(&Event::ViewLoadFailed {
            code: -1,
            description: "demo player crashed".to_string(),
        });
    }

    fn publish_state(&self, state: PlayerState) {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = state.clone();
        self.events.publish(&Event::PlayerState(Box::new(state)));
    }

    fn mutate(&self, command: &Command) -> Result<(), CoreError> {
        match command {
            Command::SetVolume(volume) => {
                if *volume > 100 {
                    return Err(CoreError::InvalidArgument("volume must be 0..=100".into()));
                }
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                state.volume = *volume;
                self.publish_state(state);
            }
            Command::SeekTo(seconds) => {
                if !seconds.is_finite() || *seconds < 0.0 {
                    return Err(CoreError::InvalidArgument("seek must be >= 0".into()));
                }
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                state.video_progress = *seconds;
                self.publish_state(state);
            }
            // Only the native engine needs to know.
            Command::Episodes(_) => {}
            Command::Mute => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                state.muted = true;
                self.publish_state(state);
            }
            Command::Unmute => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                state.muted = false;
                self.publish_state(state);
            }
            Command::ToggleMute => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                state.muted = !state.muted;
                self.publish_state(state);
            }
            Command::VolumeUp => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                state.volume = Command::step_volume(state.volume, true);
                self.publish_state(state);
            }
            Command::VolumeDown => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                state.volume = Command::step_volume(state.volume, false);
                self.publish_state(state);
            }
            Command::PlayPause => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                state.track_state = if state.track_state == VideoState::Playing {
                    VideoState::Paused
                } else {
                    VideoState::Playing
                };
                self.publish_state(state);
            }
            Command::Play => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                state.track_state = VideoState::Playing;
                self.publish_state(state);
            }
            Command::Pause => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                state.track_state = VideoState::Paused;
                self.publish_state(state);
            }
            Command::Navigate(target) => {
                if target.video_id.trim().is_empty() {
                    return Err(CoreError::InvalidArgument("empty video id".into()));
                }
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                let track = Track::placeholder(target.video_id.clone());
                state.track = Some(track.clone());
                state.playlist_id = target.playlist_id.clone();
                state.track_state = VideoState::Playing;
                state.video_progress = 0.0;
                state.queue = Some(Queue {
                    items: vec![QueueItem {
                        video_id: track.id.clone(),
                        title: track.title.clone(),
                        author: track.author.clone(),
                        duration: track.duration_seconds,
                        selected: true,
                        thumbnails: Vec::new(),
                        counterparts: None,
                        podcast: None,
                    }],
                    selected_item_index: 0,
                    ..Queue::default()
                });
                self.publish_state(state);
            }
            Command::ToggleLike => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                if let Some(track) = state.track.as_mut() {
                    track.like_status = if track.like_status == LikeStatus::Like {
                        LikeStatus::Indifferent
                    } else {
                        LikeStatus::Like
                    };
                    self.publish_state(state);
                }
            }
            Command::ToggleDislike => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                if let Some(track) = state.track.as_mut() {
                    track.like_status = if track.like_status == LikeStatus::Dislike {
                        LikeStatus::Indifferent
                    } else {
                        LikeStatus::Dislike
                    };
                    self.publish_state(state);
                }
            }
            Command::CycleRepeatMode => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                let queue = state.queue.get_or_insert_with(Queue::default);
                queue.repeat_mode = queue.repeat_mode.cycle();
                self.publish_state(state);
            }
            Command::RepeatMode(mode) => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                let queue = state.queue.get_or_insert_with(Queue::default);
                queue.repeat_mode = *mode;
                self.publish_state(state);
            }
            Command::Shuffle => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                let queue = state.queue.get_or_insert_with(Queue::default);
                queue.shuffle_enabled = !queue.shuffle_enabled;
                self.publish_state(state);
            }
            Command::QueueAdd(request) => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                let queue = state.queue.get_or_insert_with(Queue::default);
                let item = QueueItem::new(request.video_id.clone(), request.video_id.clone());
                match request.index {
                    Some(index) if index <= queue.items.len() => queue.items.insert(index, item),
                    _ => queue.items.push(item),
                }
                self.publish_state(state);
            }
            Command::QueueRemove(index) => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                let Some(queue) = state.queue.as_mut() else {
                    return Err(CoreError::InvalidArgument("no queue".into()));
                };
                if *index >= queue.items.len() {
                    return Err(CoreError::InvalidArgument("queue index out of range".into()));
                }
                queue.items.remove(*index);
                self.publish_state(state);
            }
            Command::QueueMove { from_index, to_index } => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                let Some(queue) = state.queue.as_mut() else {
                    return Err(CoreError::InvalidArgument("no queue".into()));
                };
                if *from_index >= queue.items.len() || *to_index >= queue.items.len() {
                    return Err(CoreError::InvalidArgument("queue index out of range".into()));
                }
                let item = queue.items.remove(*from_index);
                queue.items.insert(*to_index, item);
                self.publish_state(state);
            }
            Command::PlayQueueIndex(index) => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                let Some(queue) = state.queue.as_mut() else {
                    return Err(CoreError::InvalidArgument("no queue".into()));
                };
                if *index >= queue.items.len() {
                    return Err(CoreError::InvalidArgument("queue index out of range".into()));
                }
                queue.selected_item_index = *index;
                let item = &queue.items[*index];
                state.track = Some(Track::placeholder(item.video_id.clone()));
                state.track_state = VideoState::Playing;
                self.publish_state(state);
            }
            Command::ClearQueue => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                if let Some(queue) = state.queue.as_mut() {
                    let keep = if state.track.is_some() || queue.items.is_empty() {
                        (queue.selected_item_index + 1).min(queue.items.len())
                    } else {
                        0
                    };
                    queue.items.truncate(keep);
                    queue.automix_items.clear();
                    queue.autoplay = false;
                    queue.is_generating = false;
                    queue.is_infinite = false;
                    if queue.items.is_empty() {
                        queue.selected_item_index = 0;
                    } else {
                        queue.selected_item_index =
                            queue.selected_item_index.min(queue.items.len() - 1);
                    }
                }
                self.publish_state(state);
            }
            Command::QueueRestore { items, index } => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                let queue = state.queue.get_or_insert_with(Queue::default);
                match index {
                    Some(index) => {
                        let at = (*index).min(queue.items.len());
                        if state.track.is_some() && at <= queue.selected_item_index {
                            queue.selected_item_index = queue.selected_item_index.saturating_add(1);
                        }
                        for (offset, item) in items.iter().cloned().enumerate() {
                            let at = (at + offset).min(queue.items.len());
                            queue.items.insert(at, item);
                        }
                    }
                    None => queue.items.extend(items.iter().cloned()),
                }
                self.publish_state(state);
            }
            Command::Next | Command::Previous => {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();
                if let Some(queue) = state.queue.as_mut()
                    && !queue.items.is_empty()
                {
                    let next = match command {
                        Command::Next => (queue.selected_item_index + 1) % queue.items.len(),
                        _ => queue
                            .selected_item_index
                            .checked_sub(1)
                            .unwrap_or(queue.items.len() - 1),
                    };
                    queue.selected_item_index = next;
                    let item = &queue.items[next];
                    state.track = Some(Track::placeholder(item.video_id.clone()));
                    state.track_state = VideoState::Playing;
                    state.video_progress = 0.0;
                    self.publish_state(state);
                }
            }
        }
        Ok(())
    }
}

impl PlayerBackend for DemoPlayerBackend {
    fn start(&self) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move {
            self.started.store(true, Ordering::Release);
            Ok(())
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move {
            self.started.store(false, Ordering::Release);
            Ok(())
        })
    }

    fn is_started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }

    fn state(&self) -> PlayerState {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn execute(&self, command: Command) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move {
            if !self.is_started() {
                return Err(CoreError::Unavailable("demo player backend"));
            }
            self.executed.lock().unwrap_or_else(PoisonError::into_inner).push(command.clone());
            self.mutate(&command)
        })
    }

    fn state_events(&self) -> EventBus<Event> {
        self.events.clone()
    }
}

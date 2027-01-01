//! The controller's side of discovery: the [`Host`] it works through, and the
//! few places where the user's own actions reach it.

use std::collections::HashSet;
use std::sync::{Arc, Weak};
use std::time::Duration;

use sha2::{Digest, Sha256};
use ytm_api::{AccountState, LikeState};
use ytm_core::{Command, PlayerState, Queue, QueueItem, Track, VideoState};
use ytm_ui::{HomeVm, Toast, UiEvent};

use super::{Controller, Inner, PlayerAvailability, StableAccountId, stable_account_id};
use crate::discover::book::TrackBook;
use crate::discover::{Handle, Host, Intent, Options};
use ytm_recommend::{Feedback, SongRef};

struct ControllerHost(Weak<Inner>);

impl Host for ControllerHost {
    fn player(&self) -> PlayerState {
        self.0.upgrade().map(|inner| inner.shown_player()).unwrap_or_default()
    }

    fn edit(&self, command: Command) {
        if let Some(inner) = self.0.upgrade()
            && !inner.edit_saved_queue(&command)
        {
            inner.queue_player_commands(vec![command]);
        }
    }

    fn offer_paused(&self, snapshot: PlayerState) -> bool {
        self.0.upgrade().is_some_and(|inner| inner.offer_paused_queue(snapshot))
    }

    fn account(&self) -> Option<String> {
        self.0.upgrade()?.discover_account()
    }

    fn setting(&self, key: &str) -> bool {
        self.0.upgrade().is_some_and(|inner| inner.store.get_bool(key).unwrap_or(true))
    }

    fn show(&self, vm: HomeVm) {
        if let Some(inner) = self.0.upgrade() {
            inner.emit(UiEvent::Home(Box::new(vm)));
        }
    }

    fn not_interested(&self, ids: Arc<HashSet<String>>) {
        if let Some(inner) = self.0.upgrade() {
            inner.emit(UiEvent::NotInterested(ids));
        }
    }

    fn home_hidden(&self, shelves: Arc<HashSet<String>>, cards: Arc<HashSet<String>>) {
        if let Some(inner) = self.0.upgrade() {
            inner.emit(UiEvent::HomeHidden { shelves, cards });
        }
    }

    fn skip(&self, video_id: &str) {
        if let Some(inner) = self.0.upgrade() {
            inner.skip_not_interested(video_id);
        }
    }

    fn play_mix(&self, songs: Vec<SongRef>) {
        if let Some(inner) = self.0.upgrade() {
            inner.play_mix(songs);
        }
    }

    fn play_recommended(&self, songs: Vec<SongRef>) {
        if let Some(inner) = self.0.upgrade() {
            inner.play_recommended(songs);
        }
    }

    fn notice(&self, text: &str) {
        if let Some(inner) = self.0.upgrade() {
            inner.toast(Toast::info(text));
        }
    }

    fn not_interested_removed(
        &self,
        video_id: &str,
        index: usize,
        item: QueueItem,
        queue_index: Option<usize>,
    ) {
        if let Some(inner) = self.0.upgrade() {
            inner.not_interested_removed(video_id, index, item, queue_index);
        }
    }
}

impl Controller {
    /// Turns discovery on. It stays quiet until [`Self::start_discovery`].
    pub fn attach_discovery(&self, options: Options, book: Arc<TrackBook>) {
        let host = Arc::new(ControllerHost(Arc::downgrade(&self.inner)));
        let handle = Handle::spawn(options, host, book);
        handle.set_focus_mode(self.inner.focus_mode() == ytm_ui::Mood::Focus);
        let _ = self.inner.discover.set(handle);
    }

    /// Called once the first page was asked for.
    pub fn start_discovery(&self) {
        if let Some(discover) = self.inner.discover.get() {
            discover.start();
        }
    }

    /// A discovery setting changed.
    pub fn refresh_discovery(&self) {
        if let Some(discover) = self.inner.discover.get() {
            discover.poke();
        }
    }

    /// Forgets what this account's recommendations learned.
    pub fn reset_recommendations(&self) {
        if let Some(discover) = self.inner.discover.get() {
            discover.reset();
        }
    }

    /// Notes a player command that reaches the player another way (companion).
    pub fn note_command(&self, command: &Command) {
        self.inner.discover_intent(command);
    }

    /// Saves the learning data, waiting at most `limit`.
    pub fn shutdown_discovery(&self, limit: Duration) {
        if let Some(discover) = self.inner.discover.get() {
            discover.shutdown(limit);
        }
    }
}

impl Inner {
    /// Appends recommendations after the current song and starts the first
    /// one when the queue ran out. Used when the last song ends or Next is
    /// pressed with nothing after it.
    fn play_recommended(self: &Arc<Self>, songs: Vec<SongRef>) {
        let Some(first) = songs.first() else { return };
        let shown = self.shown_player();
        let Some(queue) = shown.queue.as_ref() else { return };
        let current = queue.selected_item_index.min(queue.items.len().saturating_sub(1));
        let mut items = queue.items.clone();
        // Keep anything the user added after the current song: it plays first.
        let tail = (current + 1).min(items.len());
        let first_index = items.len();
        items.extend(songs.iter().map(crate::discover::queue_item));
        let selected = if tail < first_index { tail } else { first_index };
        let mut snapshot = shown.clone();
        snapshot.track_state = VideoState::Playing;
        snapshot.track = Some(if selected < first_index {
            let item = &items[selected];
            let mut track = Track::placeholder(item.video_id.clone());
            track.title = item.title.clone();
            track.author = item.author.clone();
            track.duration_seconds = item.duration;
            track.thumbnails = item.thumbnails.clone();
            track.metadata_filled = true;
            track
        } else {
            crate::discover::track_of_song(first)
        });
        snapshot.queue = Some(Queue {
            items,
            automix_items: Vec::new(),
            selected_item_index: selected,
            autoplay: queue.autoplay,
            is_generating: false,
            is_infinite: false,
            shuffle_enabled: queue.shuffle_enabled,
            repeat_mode: queue.repeat_mode,
        });
        if let Some(discover) = self.discover.get() {
            discover.book().fill(&mut snapshot);
        }
        self.load_queue(snapshot);
    }

    /// Plays these songs as the queue, without YouTube's radio around them.
    fn play_mix(self: &Arc<Self>, songs: Vec<SongRef>) {
        let items: Vec<QueueItem> = songs.iter().map(crate::discover::queue_item).collect();
        let Some(first) = songs.first() else { return };
        let shown = self.shown_player();
        let mut snapshot = PlayerState {
            track_state: VideoState::Playing,
            volume: shown.volume,
            muted: shown.muted,
            track: Some(crate::discover::track_of_song(first)),
            queue: Some(Queue { items, ..Queue::default() }),
            ..PlayerState::default()
        };
        if let Some(discover) = self.discover.get() {
            discover.book().fill(&mut snapshot);
        }
        self.load_queue(snapshot);
    }

    pub(super) fn discover_rated_like(
        &self,
        video_id: &str,
        state: LikeState,
        previous: Option<LikeState>,
    ) {
        let Some(discover) = self.discover.get() else { return };
        let feedback = match state {
            LikeState::Liked => Feedback::Like,
            LikeState::Disliked => Feedback::Dislike,
            _ if previous == Some(LikeState::Liked) => Feedback::Unlike,
            _ => return,
        };
        discover.rated(video_id, feedback);
    }

    /// A song the user queues goes before the automatic ones. (The engine ends
    /// a preview on transport commands itself.)
    pub(super) fn discover_user_commands(&self, commands: &mut [Command]) {
        let Some(discover) = self.discover.get() else { return };
        for command in commands {
            self.discover_intent(command);
            match command {
                Command::ClearQueue => discover.queue_cleared(),
                Command::QueueAdd(request) => {
                    if request.index.is_none() {
                        request.index = discover.user_insert_index(&self.shown_player());
                    }
                    discover.rated(&request.video_id, Feedback::Queue);
                    discover.queue_edited();
                }
                _ => {}
            }
        }
    }

    /// Tells discovery that the user asked for another song.
    fn discover_intent(&self, command: &Command) {
        let Some(discover) = self.discover.get() else { return };
        match command {
            Command::Next => discover.intent(Intent::Next, None),
            Command::Previous => discover.intent(Intent::Previous, None),
            Command::Navigate(target) => {
                let picked = Some(target.video_id.clone()).filter(|id| !id.is_empty());
                discover.intent(Intent::Other, picked);
            }
            Command::PlayQueueIndex(index) => {
                let state = self.shown_player();
                let picked =
                    state.queue.and_then(|q| q.items.get(*index).map(|i| i.video_id.clone()));
                discover.intent(Intent::Other, picked);
            }
            _ => {}
        }
    }

    /// The player as the user sees it, including a saved queue not loaded yet.
    fn shown_player(&self) -> PlayerState {
        let state = self.backend.state();
        if state.track.is_none() {
            let restored = self.lock().restored.clone();
            if let Some(restored) = restored.filter(|restored| restored.track.is_some()) {
                return restored;
            }
        }
        state
    }

    /// Adds to or removes from a queue that is saved but not loaded, without
    /// starting the player. False when there is none.
    pub(super) fn edit_saved_queue(&self, command: &Command) -> bool {
        if !matches!(
            command,
            Command::QueueAdd(_)
                | Command::QueueRemove(_)
                | Command::QueueMove { .. }
                | Command::ClearQueue
                | Command::QueueRestore { .. }
        ) {
            return false;
        }
        let (changed, offered) = {
            let mut control = self.lock();
            if control.availability != PlayerAvailability::Idle {
                return false;
            }
            let Some(restored) = control.restored.as_mut().filter(|r| r.track.is_some()) else {
                return false;
            };
            let Some(queue) = restored.queue.as_mut() else { return false };
            edit_queue(queue, command);
            if let Some(discover) = self.discover.get() {
                discover.book().fill(restored);
            }
            (restored.clone(), control.offered)
        };
        if !offered {
            self.resume.observe(&changed);
        }
        self.sync_queue_page(&changed);
        self.emit(UiEvent::PlayerState(Box::new(changed)));
        true
    }

    /// Shows an automatic queue paused, as a saved one is shown: nothing is
    /// loaded and nothing plays until the user presses play.
    fn offer_paused_queue(&self, mut snapshot: PlayerState) -> bool {
        self.restore_player_view();
        if self.backend.is_started() || self.backend.state().track.is_some() {
            return false;
        }
        let Some(track) = snapshot.track.as_ref().map(|track| track.id.clone()) else {
            return false;
        };
        {
            let mut control = self.lock();
            if control.availability != PlayerAvailability::Idle {
                return false;
            }
            if let Some(saved) = &control.restored {
                if saved.track.is_some() {
                    return false;
                }
                snapshot.volume = saved.volume;
                snapshot.muted = saved.muted;
            }
            control.tray_released = Some((track, None, 0.0));
            control.restored = Some(snapshot.clone());
            control.offered = true;
        }
        self.emit(UiEvent::PlayerState(Box::new(snapshot)));
        self.emit(UiEvent::PlayerAvailability(PlayerAvailability::Idle));
        true
    }

    /// The data folder of the current account; `None` while it is being checked.
    pub(super) fn discover_account(&self) -> Option<String> {
        let control = self.lock();
        if control.account_checking
            || control.context_verify_running
            || control.sign_out_in_progress
        {
            return None;
        }
        let profile = match &control.account {
            AccountState::SignedIn(profile) if control.session.is_some() => profile,
            _ if control.session.is_none() => return Some("signed-out".to_owned()),
            _ => return None,
        };
        if control.account_unconfirmed || control.account_context_invalid {
            return Some("unconfirmed".to_owned());
        }
        let id = match stable_account_id(profile)? {
            StableAccountId::Channel(id) => format!("channel {id}"),
            StableAccountId::Handle(id) => format!("handle {id}"),
            StableAccountId::DataSync(id) => format!("datasync {id}"),
        };
        let hash = Sha256::digest(id.as_bytes());
        Some(hash.iter().take(16).map(|byte| format!("{byte:02x}")).collect())
    }
}

fn edit_queue(queue: &mut Queue, command: &Command) {
    match command {
        Command::QueueAdd(request) => {
            let item = QueueItem::new(request.video_id.clone(), "");
            let at = request.index.unwrap_or(queue.items.len()).min(queue.items.len());
            if at <= queue.selected_item_index && !queue.items.is_empty() {
                queue.selected_item_index += 1;
            }
            queue.items.insert(at, item);
        }
        Command::QueueRemove(index) => {
            // Never the selected song: the view would name one that is gone.
            if *index < queue.items.len() && *index != queue.selected_item_index {
                queue.items.remove(*index);
                if *index < queue.selected_item_index {
                    queue.selected_item_index -= 1;
                }
            }
        }
        Command::QueueMove { from_index, to_index } => {
            if *from_index < queue.items.len() && *to_index < queue.items.len() {
                let item = queue.items.remove(*from_index);
                queue.items.insert(*to_index, item);
                if queue.selected_item_index == *from_index {
                    queue.selected_item_index = *to_index;
                } else if *from_index < queue.selected_item_index
                    && *to_index >= queue.selected_item_index
                {
                    queue.selected_item_index -= 1;
                } else if *from_index > queue.selected_item_index
                    && *to_index <= queue.selected_item_index
                {
                    queue.selected_item_index += 1;
                }
            }
        }
        Command::ClearQueue => {
            let keep = if queue.items.is_empty() {
                0
            } else {
                (queue.selected_item_index + 1).min(queue.items.len())
            };
            queue.items.truncate(keep);
            queue.automix_items.clear();
            queue.autoplay = false;
            queue.is_generating = false;
            queue.is_infinite = false;
            if queue.items.is_empty() {
                queue.selected_item_index = 0;
            } else {
                queue.selected_item_index = queue.selected_item_index.min(queue.items.len() - 1);
            }
        }
        Command::QueueRestore { items, index } => match index {
            Some(index) => {
                let at = (*index).min(queue.items.len());
                if at <= queue.selected_item_index && !queue.items.is_empty() {
                    queue.selected_item_index = queue.selected_item_index.saturating_add(1);
                }
                for (offset, item) in items.iter().cloned().enumerate() {
                    let at = (at + offset).min(queue.items.len());
                    queue.items.insert(at, item);
                }
            }
            None => queue.items.extend(items.iter().cloned()),
        },
        _ => {}
    }
}

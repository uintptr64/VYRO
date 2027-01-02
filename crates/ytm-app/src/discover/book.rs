//! Titles of songs the app queued by video id.
//!
//! The engine's `QueueAdd` carries only an id, so such a song would have no
//! title in the player bar or Discord. The player fills the gaps of
//! every state it reports from this small, bounded table.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};

use ytm_core::{PlayerState, QueueItem, Thumbnail};

use ytm_recommend::SongRef;

const LIMIT: usize = 1500;

#[derive(Default)]
struct Books {
    songs: HashMap<String, SongRef>,
    order: VecDeque<String>,
}

/// Known song metadata by video id.
#[derive(Default)]
pub struct TrackBook {
    inner: Mutex<Books>,
}

impl TrackBook {
    fn lock(&self) -> MutexGuard<'_, Books> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Remembers a song's metadata by video id.
    pub fn remember(&self, song: &SongRef) {
        if song.video_id.is_empty() || song.title.is_empty() {
            return;
        }
        let mut books = self.lock();
        if books.songs.insert(song.video_id.clone(), song.clone()).is_none() {
            books.order.push_back(song.video_id.clone());
            if books.order.len() > LIMIT
                && let Some(old) = books.order.pop_front()
            {
                books.songs.remove(&old);
            }
        }
    }

    /// Returns the remembered song for `video_id`, if any.
    pub fn get(&self, video_id: &str) -> Option<SongRef> {
        self.lock().songs.get(video_id).cloned()
    }

    /// Fills empty titles in the current track and the queue.
    pub fn fill(&self, state: &mut PlayerState) {
        let books = self.lock();
        if books.songs.is_empty() {
            return;
        }
        if let Some(track) = state.track.as_mut()
            && track.title.is_empty()
            && let Some(song) = books.songs.get(&track.id)
        {
            track.title.clone_from(&song.title);
            track.author = artist_line(song);
            track.duration_seconds = song.duration_secs.unwrap_or(track.duration_seconds);
            track.thumbnails = thumbnails(song);
            track.metadata_filled = true;
        }
        if let Some(queue) = state.queue.as_mut() {
            for item in queue.items.iter_mut().filter(|item| item.title.is_empty()) {
                if let Some(song) = books.songs.get(&item.video_id) {
                    *item = queue_item(song);
                }
            }
        }
    }
}

fn thumbnails(song: &SongRef) -> Vec<Thumbnail> {
    song.artwork_url
        .iter()
        .map(|url| Thumbnail { url: url.clone(), width: 544, height: 544 })
        .collect()
}

/// A queue entry with everything known about `song`.
pub fn queue_item(song: &SongRef) -> QueueItem {
    let mut item = QueueItem::new(song.video_id.clone(), song.title.clone());
    item.author = artist_line(song);
    item.duration = song.duration_secs.unwrap_or(0);
    item.thumbnails = thumbnails(song);
    item
}

/// The artists on one line.
pub fn artist_line(song: &SongRef) -> String {
    song.artists.iter().map(|a| a.1.as_str()).collect::<Vec<_>>().join(", ")
}

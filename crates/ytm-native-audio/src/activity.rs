//! Counts for the one line logged about a refused media address. Numbers only.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SPAN: Duration = Duration::from_secs(10);

/// Events of the last ten seconds.
pub(crate) struct Recent(Mutex<VecDeque<Instant>>);

/// Media range requests.
pub(crate) static MEDIA: Recent = Recent(Mutex::new(VecDeque::new()));
/// Seeks asked for.
pub(crate) static SEEKS: Recent = Recent(Mutex::new(VecDeque::new()));

impl Recent {
    pub(crate) fn note(&self) {
        let mut list = self.0.lock().unwrap_or_else(|p| p.into_inner());
        list.push_back(Instant::now());
        while list.len() > 512 || list.front().is_some_and(|at| at.elapsed() > SPAN) {
            list.pop_front();
        }
    }

    pub(crate) fn recent(&self) -> usize {
        let list = self.0.lock().unwrap_or_else(|p| p.into_inner());
        list.iter().filter(|at| at.elapsed() <= SPAN).count()
    }
}

/// Seconds until the `expire` time of a media address, if it says.
pub(crate) fn seconds_left(url: &str) -> Option<i64> {
    let expire: i64 = crate::http::query_value(url, "expire")?.parse().ok()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(expire - now as i64)
}

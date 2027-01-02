//! Ranged HTTP media source for Symphonia.
//!
//! A reader thread per source fetches bounded `Range: bytes=<pos>-<end>`
//! requests (at most [`CHUNK_BYTES`]) at network speed into memory and asks for
//! the next one while [`REFILL_BYTES`] are still unplayed, so no response stays
//! open while audio plays and the decoder never waits for a request. The last
//! [`BACK_BYTES`] are kept for the small backward steps a container reader
//! takes. Nothing touches disk and no credentials are attached.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use symphonia::core::io::MediaSource;

use crate::error::{NativeAudioError, ResolutionError};
use crate::http::{Http, HttpError};

/// Longest forward seek satisfied by waiting instead of a new request.
const MAX_SKIP_BY_READING: u64 = 64 * 1024;

/// Largest range asked for in one request (about a minute of Opus audio).
pub const CHUNK_BYTES: u64 = 1024 * 1024;

/// The next range is requested when no more than this is left unplayed (about
/// half a minute), so at most this plus one range is held ahead.
pub const REFILL_BYTES: u64 = 512 * 1024;

/// Downloaded parts of one song kept in memory, so a seek into them asks
/// nothing: 16 MiB is a whole song of over eight minutes at 256 kbps. A longer
/// one loses what lies furthest behind the position first.
pub const CACHE_BYTES: u64 = 16 * 1024 * 1024;

/// Dropped in one go when the cache is full.
const EVICT_BYTES: u64 = 256 * 1024;

/// An open range is finished when what is needed next is at most this far into
/// it, or at most this much of it is left.
const NEAR_BYTES: u64 = 256 * 1024;

/// With at least this much in memory after the position, an open range that
/// went elsewhere is still read to its end: nothing is waited for yet.
const URGENT_BYTES: u64 = 128 * 1024;

/// Reconnects in a row without a byte. With the doubling delay this rides out
/// about 15 seconds without a network (wake from sleep, network change).
const RECONNECT_ATTEMPTS: u32 = 5;
const RECONNECT_DELAY: Duration = Duration::from_millis(500);
/// How long the reader with nothing to fetch, and a read with nothing to give,
/// go without looking at the stop flag.
const READER_IDLE: Duration = Duration::from_secs(1);
const WAITING: Duration = Duration::from_millis(50);

/// Counters for diagnostics/measurements.
#[derive(Debug, Clone, Copy, Default)]
pub struct RangeStats {
    /// Number of ranged HTTP requests opened.
    pub requests: u64,
    /// Total media bytes received.
    pub bytes_fetched: u64,
    /// Bytes in memory that the decoder has not read yet.
    pub ahead: u64,
}

/// Room is added to a part in steps of this size. Left to itself a `VecDeque`
/// doubles, so a song of a few MiB could hold nearly twice its size.
const GROW_BYTES: usize = 512 * 1024;

fn grow(part: &mut VecDeque<u8>, more: usize) {
    let needed = part.len() + more;
    if needed > part.capacity() {
        part.reserve_exact(needed.next_multiple_of(GROW_BYTES) - part.len());
    }
}

/// The downloaded parts of a track, by the offset each starts at. Parts never
/// overlap, and parts that meet are joined.
#[derive(Default)]
struct Cache {
    parts: BTreeMap<u64, VecDeque<u8>>,
    bytes: u64,
}

impl Cache {
    /// The part holding `at`.
    fn holding(&self, at: u64) -> Option<(u64, &VecDeque<u8>)> {
        let (&start, data) = self.parts.range(..=at).next_back()?;
        (at < start + data.len() as u64).then_some((start, data))
    }

    /// The first offset to ask for so that reading goes on from `want`: where
    /// the part holding it, or ending just short of it, ends.
    fn need(&self, want: u64) -> u64 {
        match self.parts.range(..=want).next_back() {
            Some((&start, data)) if want <= start + data.len() as u64 + MAX_SKIP_BY_READING => {
                start + data.len() as u64
            }
            _ => want,
        }
    }

    /// Where the next part after `at` starts.
    fn next_start(&self, at: u64) -> Option<u64> {
        self.parts.range(at.saturating_add(1)..).next().map(|(&start, _)| start)
    }

    /// Adds bytes at `at`, as far as the next part. `false`: that was reached.
    fn push(&mut self, at: u64, bytes: &[u8]) -> bool {
        let next = self.next_start(at);
        let room = next.map_or(bytes.len(), |next| bytes.len().min((next - at) as usize));
        let start = match self.parts.range(..=at).next_back() {
            Some((&start, data)) if start + data.len() as u64 >= at => start,
            _ => at,
        };
        let part = self.parts.entry(start).or_default();
        let have = (start + part.len() as u64).saturating_sub(at) as usize;
        if have < room {
            grow(part, room - have);
            part.extend(&bytes[have..room]);
            self.bytes += (room - have) as u64;
        }
        let end = start + part.len() as u64;
        let Some(mut rest) = self.parts.remove(&end) else { return true };
        if let Some(part) = self.parts.get_mut(&start) {
            grow(part, rest.len());
            part.append(&mut rest);
        }
        false
    }

    /// Keeps the cache under its cap, giving up what is furthest behind `want`
    /// first and then what is furthest ahead.
    fn trim(&mut self, want: u64) {
        while self.bytes > CACHE_BYTES {
            let Some(first) = self.parts.keys().next().copied() else { return };
            if first + EVICT_BYTES <= want {
                let Some(mut data) = self.parts.remove(&first) else { return };
                let count = data.len().min(EVICT_BYTES as usize);
                data.drain(..count);
                self.bytes -= count as u64;
                if !data.is_empty() {
                    self.parts.insert(first + count as u64, data);
                }
            } else {
                let Some(mut last) = self.parts.last_entry() else { return };
                let length = last.get().len();
                let count = length.min(EVICT_BYTES as usize);
                last.get_mut().truncate(length - count);
                self.bytes -= count as u64;
                if count == length {
                    last.remove();
                }
            }
        }
    }
}

struct Buffer {
    cache: Cache,
    /// Where the decoder is reading.
    want: u64,
    len: Option<u64>,
    error: Option<NativeAudioError>,
}

/// What the reader thread and the decoder share.
struct Shared {
    buffer: Mutex<Buffer>,
    changed: Condvar,
    stats: Arc<Mutex<RangeStats>>,
    /// Playback of this track was stopped.
    stop: Arc<AtomicBool>,
    /// The source was dropped.
    closed: Arc<AtomicBool>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Buffer> {
        self.buffer.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Waits for a change. Reads, arrivals and the drop of the source notify;
    /// only the stop flag does not, which `most` bounds.
    fn wait<'a>(&self, buffer: MutexGuard<'a, Buffer>, most: Duration) -> MutexGuard<'a, Buffer> {
        self.changed.wait_timeout(buffer, most).unwrap_or_else(|p| p.into_inner()).0
    }

    fn done(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || self.closed.load(Ordering::Relaxed)
    }

    fn count(&self, change: impl FnOnce(&mut RangeStats)) {
        change(&mut self.stats.lock().unwrap_or_else(|p| p.into_inner()));
    }
}

struct Fetcher {
    http: Http,
    url: String,
    user_agent: String,
    max_reconnects: u32,
    reconnect_delay: Duration,
    shared: Arc<Shared>,
}

impl Fetcher {
    fn run(self) {
        let closed = Arc::clone(&self.shared.closed);
        crate::http::with_cancel_token(Some(closed), || self.fill());
    }

    fn fill(&self) {
        let mut failures = 0u32;
        while !self.shared.done() {
            let (from, last, len) = {
                let buffer = self.shared.lock();
                let need = buffer.cache.need(buffer.want);
                let full = need.saturating_sub(buffer.want) > REFILL_BYTES;
                if buffer.error.is_some() || full || buffer.len.is_some_and(|len| need >= len) {
                    drop(self.shared.wait(buffer, READER_IDLE));
                    continue;
                }
                let mut last = need.saturating_add(CHUNK_BYTES - 1);
                let ends = [buffer.len, buffer.cache.next_start(need)];
                for end in ends.into_iter().flatten() {
                    last = last.min(end.saturating_sub(1));
                }
                (need, last, buffer.len)
            };
            let before = self.fetched();
            let outcome = self.range(from, last, len);
            if self.fetched() > before {
                failures = 0;
            }
            let error = match outcome {
                Ok(()) => continue,
                Err(error) => error,
            };
            let mut buffer = self.shared.lock();
            let retry = matches!(error, NativeAudioError::StreamNetwork { .. })
                && failures < self.max_reconnects;
            if !retry {
                buffer.error = Some(error);
                self.shared.changed.notify_all();
                continue;
            }
            drop(buffer);
            failures += 1;
            // A first connection that failed before any byte is tried again at
            // once; after that the waits double.
            let delay = if failures == 1 && self.fetched() == 0 {
                Duration::ZERO
            } else {
                self.reconnect_delay.saturating_mul(1 << (failures - 1).min(5))
            };
            let until = Instant::now() + delay;
            while Instant::now() < until && !self.shared.done() {
                std::thread::sleep(Duration::from_millis(50).min(delay));
            }
        }
    }

    fn fetched(&self) -> u64 {
        self.shared.stats.lock().unwrap_or_else(|p| p.into_inner()).bytes_fetched
    }

    /// One bounded request, read into the cache until it is done or what the
    /// decoder needs next lies somewhere else.
    fn range(&self, from: u64, last: u64, len: Option<u64>) -> Result<(), NativeAudioError> {
        let began = Instant::now();
        crate::activity::MEDIA.note();
        // A repeat on a new connection is one more request.
        let again = || {
            if self.shared.done() {
                return false;
            }
            crate::activity::MEDIA.note();
            self.shared.count(|stats| stats.requests += 1);
            true
        };
        let result = self.http.get_range(&self.url, from, last, &self.user_agent, &again);
        let status = match &result {
            Ok(response) => response.status.to_string(),
            Err(HttpError::Status { status, .. }) => status.to_string(),
            Err(HttpError::Network(_)) => "network error".to_owned(),
        };
        crate::trace::stage(format_args!(
            "stage=media offset={from} range={from}-{last} status={status} ms={}{}",
            began.elapsed().as_millis(),
            crate::trace::queued()
        ));
        let stage = if from == 0 {
            "first range request".to_owned()
        } else {
            format!("range request at byte {from}")
        };
        let mut response = match result {
            Ok(response) => response,
            Err(HttpError::Network(detail)) => {
                return Err(NativeAudioError::StreamNetwork { detail });
            }
            Err(HttpError::Status { status, retry_after, .. }) => {
                let left = crate::activity::seconds_left(&self.url);
                // Numbers only; -1 and len=0 mean unknown.
                ytm_log::warn!(
                    "media refused: endpoint=media status={status} offset={from} len={} \
                     ttl_s={} media_requests_10s={}",
                    len.unwrap_or(0),
                    left.unwrap_or(-1),
                    crate::activity::MEDIA.recent()
                );
                return Err(NativeAudioError::StreamRejected {
                    status,
                    retry_after,
                    detail: format!("media request returned HTTP {status} at {stage}"),
                });
            }
        };
        let refused = |detail: String| NativeAudioError::StreamRejected {
            status: response.status,
            retry_after: None,
            detail,
        };
        if response.status == 200 && from > 0 {
            return Err(refused("media server ignored the Range header".to_owned()));
        }
        // An empty answer would otherwise be asked for again and again.
        if response.content_length == Some(0) {
            return Err(refused(format!("media server sent an empty range at {stage}")));
        }
        self.shared.count(|stats| stats.requests += 1);
        let total = len.or(response.total_len);
        let expected = response
            .content_length
            .map(|length| from.saturating_add(length))
            .or_else(|| total.map(|total| total.min(last.saturating_add(1))));
        {
            let mut buffer = self.shared.lock();
            buffer.len = buffer.len.or(total);
            self.shared.changed.notify_all();
        }
        let mut piece = [0u8; 16 * 1024];
        let mut at = from;
        let mut quiet = Instant::now();
        loop {
            if self.shared.done() {
                return Ok(());
            }
            // A failed read is handled like a short answer below.
            let read = response.reader.read(&mut piece).unwrap_or_default();
            let mut buffer = self.shared.lock();
            if read == 0 {
                if expected.is_some_and(|expected| at < expected) {
                    crate::trace::stage(format_args!(
                        "stage=media-stall offset={at} quiet_ms={}",
                        quiet.elapsed().as_millis()
                    ));
                    return Err(NativeAudioError::StreamNetwork {
                        detail: "media connection lost; reconnect budget exhausted".to_owned(),
                    });
                }
                if expected.is_none() {
                    buffer.len = Some(at);
                    self.shared.changed.notify_all();
                }
                return Ok(());
            }
            quiet = Instant::now();
            let room = buffer.cache.push(at, &piece[..read]);
            at += read as u64;
            let want = buffer.want;
            buffer.cache.trim(want);
            let need = buffer.cache.need(want);
            self.shared.count(|stats| {
                stats.bytes_fetched += read as u64;
                stats.ahead = need.saturating_sub(want);
            });
            self.shared.changed.notify_all();
            if !room {
                return Ok(());
            }
            // A seek went elsewhere: finish only a range that gets there soon
            // or is nearly done, so no connection is dropped for nothing.
            let waiting =
                need.saturating_sub(want) < URGENT_BYTES && buffer.len.is_none_or(|len| need < len);
            let coming = need >= at
                && need <= last
                && (need - at <= NEAR_BYTES || (last + 1).saturating_sub(at) <= NEAR_BYTES);
            if waiting && !coming {
                return Ok(());
            }
        }
    }
}

/// `MediaSource` backed by ranged HTTP requests.
pub struct RangedSource {
    /// The first bytes of the stream, filled as they are read.
    head: Arc<Mutex<Vec<u8>>>,
    pos: u64,
    /// Taken by the first read, which starts the reader thread.
    fetcher: Option<Box<Fetcher>>,
    shared: Arc<Shared>,
    failure: Arc<Mutex<Option<NativeAudioError>>>,
}

/// How much of the start of a stream is kept for header inspection.
const HEAD_BYTES: usize = 64 * 1024;

impl RangedSource {
    /// Creates a source. `failure` receives a typed error when a range request
    /// fails so the playback thread can turn the IO error into the real reason.
    pub fn new(
        http: Http,
        url: String,
        user_agent: String,
        len: Option<u64>,
        stop: Arc<AtomicBool>,
    ) -> (Self, Arc<Mutex<Option<NativeAudioError>>>, Arc<Mutex<RangeStats>>) {
        let failure = Arc::new(Mutex::new(None));
        let stats = Arc::new(Mutex::new(RangeStats::default()));
        let shared = Arc::new(Shared {
            buffer: Mutex::new(Buffer { cache: Cache::default(), want: 0, len, error: None }),
            changed: Condvar::new(),
            stats: Arc::clone(&stats),
            stop,
            closed: Arc::default(),
        });
        let fetcher = Fetcher {
            http,
            url,
            user_agent,
            max_reconnects: RECONNECT_ATTEMPTS,
            reconnect_delay: RECONNECT_DELAY,
            shared: Arc::clone(&shared),
        };
        let source = Self {
            head: Arc::default(),
            pos: 0,
            fetcher: Some(Box::new(fetcher)),
            shared,
            failure: Arc::clone(&failure),
        };
        (source, failure, stats)
    }

    /// The first bytes of the stream, as far as they have been read.
    pub fn head(&self) -> Arc<Mutex<Vec<u8>>> {
        Arc::clone(&self.head)
    }

    /// Sets the reconnect budget/delay (tests use a short delay).
    pub fn with_reconnect(mut self, attempts: u32, delay: Duration) -> Self {
        if let Some(fetcher) = self.fetcher.as_mut() {
            fetcher.max_reconnects = attempts;
            fetcher.reconnect_delay = delay;
        }
        self
    }

    fn set_failure(&self, error: NativeAudioError) -> io::Error {
        let message = error.to_string();
        *self.failure.lock().unwrap_or_else(|p| p.into_inner()) = Some(error);
        io::Error::other(message)
    }

    /// Tells the reader where the decoder is, starting it if needed.
    fn aim(&mut self) -> io::Result<()> {
        self.shared.lock().want = self.pos;
        self.shared.changed.notify_all();
        if let Some(fetcher) = self.fetcher.take() {
            std::thread::Builder::new()
                .name("ytm-media-read".to_owned())
                .spawn(move || fetcher.run())?;
        }
        Ok(())
    }

    /// The total length, from the resolver or the first answer. Containers that
    /// require `byte_len()` ask for it (WebM and MP4 readers both do).
    fn ensure_len(&mut self) -> io::Result<Option<u64>> {
        if let Some(len) = self.shared.lock().len {
            return Ok(Some(len));
        }
        self.aim()?;
        let mut buffer = self.shared.lock();
        loop {
            if buffer.len.is_some() {
                return Ok(buffer.len);
            }
            if let Some(error) = buffer.error.clone() {
                drop(buffer);
                return Err(self.set_failure(error));
            }
            if !buffer.cache.parts.is_empty() || self.shared.done() {
                return Ok(None);
            }
            buffer = self.shared.wait(buffer, WAITING);
        }
    }
}

impl Drop for RangedSource {
    fn drop(&mut self) {
        {
            // Under the lock, or a reader about to wait would miss it.
            let _buffer = self.shared.lock();
            self.shared.closed.store(true, Ordering::Relaxed);
        }
        self.shared.changed.notify_all();
    }
}

impl Read for RangedSource {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        self.aim()?;
        let shared = Arc::clone(&self.shared);
        let mut buffer = shared.lock();
        loop {
            if shared.stop.load(Ordering::Relaxed) {
                // Not `Interrupted`: read loops retry that for ever.
                return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "playback stopped"));
            }
            if let Some((start, data)) = buffer.cache.holding(self.pos) {
                let skip = (self.pos - start) as usize;
                let (front, back) = data.as_slices();
                let part =
                    if skip < front.len() { &front[skip..] } else { &back[skip - front.len()..] };
                let count = part.len().min(out.len());
                out[..count].copy_from_slice(&part[..count]);
                {
                    let mut head = self.head.lock().unwrap_or_else(|p| p.into_inner());
                    // Whatever this read adds to the head, read before or not.
                    let have = (head.len() as u64).checked_sub(self.pos);
                    if let Some(have) = have.filter(|&have| have < count as u64)
                        && head.len() < HEAD_BYTES
                    {
                        let new = &out[have as usize..count];
                        let take = new.len().min(HEAD_BYTES - head.len());
                        head.extend_from_slice(&new[..take]);
                    }
                }
                self.pos += count as u64;
                buffer.want = self.pos;
                let ahead = buffer.cache.need(self.pos).saturating_sub(self.pos);
                shared.count(|stats| stats.ahead = ahead);
                shared.changed.notify_all();
                return Ok(count);
            }
            if buffer.len.is_some_and(|len| self.pos >= len) {
                return Ok(0);
            }
            if let Some(error) = buffer.error.clone() {
                drop(buffer);
                return Err(self.set_failure(error));
            }
            buffer = shared.wait(buffer, WAITING);
        }
    }
}

impl Seek for RangedSource {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let new_pos = match from {
            SeekFrom::Start(pos) => pos as i128,
            SeekFrom::Current(delta) => self.pos as i128 + delta as i128,
            SeekFrom::End(delta) => {
                let Some(len) = self.ensure_len()? else {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "stream length unknown for SeekFrom::End",
                    ));
                };
                len as i128 + delta as i128
            }
        };
        if new_pos < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "negative seek"));
        }
        // The next read decides whether this needs a request.
        self.pos = new_pos as u64;
        Ok(self.pos)
    }
}

impl MediaSource for RangedSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.shared.lock().len
    }
}

/// Maps an IO/decode error to the typed failure the source recorded, if any.
pub fn take_stream_failure(
    failure: &Arc<Mutex<Option<NativeAudioError>>>,
    fallback_detail: impl FnOnce() -> String,
) -> NativeAudioError {
    if let Some(error) = failure.lock().unwrap_or_else(|p| p.into_inner()).take() {
        return error;
    }
    NativeAudioError::StreamNetwork { detail: fallback_detail() }
}

/// Convenience: rejects a response whose URL is not allowed (used before streaming).
pub fn reject_url(reason: impl Into<String>) -> NativeAudioError {
    NativeAudioError::Resolution(ResolutionError::MediaUrlRejected { reason: reason.into() })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Memory budget: a downloaded song costs its size plus one step, not the
    /// double that unchecked growth would keep.
    #[test]
    fn the_cache_holds_little_more_than_what_it_downloaded() {
        let mut cache = Cache::default();
        let chunk = [7u8; 16 * 1024];
        // 4.5 MiB, just past a doubling step.
        for index in 0..288u64 {
            assert!(cache.push(index * chunk.len() as u64, &chunk));
        }
        let held: usize = cache.parts.values().map(VecDeque::capacity).sum();
        assert!(held <= cache.bytes as usize + GROW_BYTES, "{held} for {}", cache.bytes);
    }

    /// A stop must end a read loop; one that retries it would spin for ever.
    #[test]
    fn a_stopped_source_ends_a_read_loop() {
        let http = Http::new(std::time::Duration::from_secs(1), 1024);
        let stop = Arc::new(AtomicBool::new(true));
        let (mut source, _, _) = RangedSource::new(
            http,
            "http://127.0.0.1:1/x".to_owned(),
            "test".to_owned(),
            Some(100),
            stop,
        );
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(source.read_exact(&mut [0; 8]).is_err()));
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(10)), Ok(true));
    }

    #[test]
    fn seek_bounds_are_checked() {
        let http = Http::new(std::time::Duration::from_secs(1), 1024);
        let stop = Arc::new(AtomicBool::new(false));
        let (mut source, _, _) = RangedSource::new(
            http,
            "http://127.0.0.1:1/none".to_owned(),
            "ua".to_owned(),
            Some(100),
            stop,
        );
        assert_eq!(source.seek(SeekFrom::Start(10)).unwrap(), 10);
        assert_eq!(source.seek(SeekFrom::Current(5)).unwrap(), 15);
        assert_eq!(source.seek(SeekFrom::End(-5)).unwrap(), 95);
        assert!(source.seek(SeekFrom::Current(-200)).is_err());
    }

    /// A server of `size` bytes and the number of ranges asked of it.
    fn bytes(size: usize) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::Write;
        use std::sync::atomic::AtomicUsize;
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}/x", listener.local_addr().unwrap());
        let asked: Arc<AtomicUsize> = Arc::default();
        let count = Arc::clone(&asked);
        std::thread::spawn(move || {
            let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buffer = [0u8; 2048];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_ascii_lowercase();
                let range = request.lines().find_map(|l| l.strip_prefix("range: bytes="));
                let (from, last) = range.and_then(|r| r.trim().split_once('-')).unwrap();
                let (from, last): (usize, usize) = (from.parse().unwrap(), last.parse().unwrap());
                count.fetch_add(1, Ordering::SeqCst);
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{last}/{size}\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    last + 1 - from
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&data[from..=last]);
            }
        });
        (url, asked)
    }

    #[test]
    fn a_first_connection_that_fails_is_tried_again_at_once() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}/x", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for (count, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { break };
                let _ = stream.read(&mut [0u8; 2048]);
                if count > 0 {
                    let _ = stream.write_all(
                        b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/4\r\n\
                          Content-Length: 4\r\nConnection: close\r\n\r\nsong",
                    );
                }
            }
        });
        let http = Http::new(Duration::from_secs(5), 1024);
        let stop = Arc::new(AtomicBool::new(false));
        let (source, _, _) = RangedSource::new(http, url, "ua".to_owned(), Some(4), stop);
        // With this delay between later tries, only an immediate one is quick.
        let mut source = source.with_reconnect(3, Duration::from_secs(20));
        let began = std::time::Instant::now();
        let mut all = [0u8; 4];
        source.read_exact(&mut all).unwrap();
        assert_eq!(&all, b"song");
        assert!(began.elapsed() < Duration::from_secs(3), "{:?}", began.elapsed());
    }

    #[test]
    fn seeking_within_what_was_downloaded_asks_nothing() {
        const SIZE: usize = 900 * 1024;
        let (url, asked) = bytes(SIZE);
        let http = Http::new(Duration::from_secs(5), 1024);
        let stop = Arc::new(AtomicBool::new(false));
        let (mut source, _, _) =
            RangedSource::new(http, url, "ua".to_owned(), Some(SIZE as u64), stop);
        let mut all = vec![0u8; SIZE];
        source.read_exact(&mut all).unwrap();
        let before = asked.load(Ordering::SeqCst);
        for at in [0, 500_000, 10, 800_000, 300_000, 0] {
            source.seek(SeekFrom::Start(at)).unwrap();
            let mut piece = [0u8; 100];
            source.read_exact(&mut piece).unwrap();
            assert_eq!(piece[0], (at % 251) as u8);
        }
        assert_eq!(asked.load(Ordering::SeqCst), before);
    }
}

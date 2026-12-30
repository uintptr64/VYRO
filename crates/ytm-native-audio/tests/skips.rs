//! Changing songs quickly, against a fake resolver and a generated tone served
//! from loopback: the latest choice wins, an old one is silent (unless it is
//! about the account), and only the song landed on is asked for.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ytm_api::testing::block_on;
use ytm_core::backend::PlayerBackend;
use ytm_core::command::{Command, NavigateTarget, QueueAddRequest};
use ytm_core::models::VideoState;
use ytm_native_audio::backend::NativeAudioBackend;
use ytm_native_audio::config::{NativeAudioConfig, OutputConfig, PolitenessConfig};
use ytm_native_audio::error::{NativeAudioError, ResolutionError};
use ytm_native_audio::fallback::RecordingHandoff;
use ytm_native_audio::resolver::{AudioCodec, ResolveRequest, ResolvedStream, StreamResolver};
use ytm_native_audio::sink::Capture;

const TONE: &[u8] = include_bytes!("fixtures/tone_1s.webm");

fn serve() -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/tone.webm", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buffer = [0u8; 2048];
            let read = stream.read(&mut buffer).unwrap_or(0);
            let start = String::from_utf8_lossy(&buffer[..read])
                .to_ascii_lowercase()
                .lines()
                .find_map(|line| {
                    line.strip_prefix("range: bytes=")?.split('-').next()?.parse().ok()
                })
                .unwrap_or(0usize)
                .min(TONE.len());
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                TONE.len() - 1,
                TONE.len(),
                TONE.len() - start
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&TONE[start..]);
        }
    });
    url
}

/// What asking for a song does. It ignores cancellation, so every answer
/// arrives however late.
#[derive(Clone)]
enum Answer {
    Plays,
    Fails(ResolutionError),
    /// Fails the first time only.
    FailsOnce(ResolutionError),
}

struct Fake {
    url: String,
    /// Ids starting with these letters are slow or fail.
    rules: Vec<(&'static str, Duration, Answer)>,
    asked: Mutex<Vec<String>>,
    running: AtomicUsize,
}

impl StreamResolver for Fake {
    fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError> {
        let id = request.video_id.clone();
        let before = {
            let mut asked = self.asked.lock().unwrap();
            let before = asked.iter().filter(|seen| **seen == id).count();
            asked.push(id.clone());
            before
        };
        let rule = self.rules.iter().find(|(start, ..)| id.starts_with(start));
        self.running.fetch_add(1, Ordering::SeqCst);
        if let Some((_, wait, _)) = rule {
            std::thread::sleep(*wait);
        }
        self.running.fetch_sub(1, Ordering::SeqCst);
        match rule.map(|(.., answer)| answer) {
            Some(Answer::Fails(error)) => return Err(error.clone().into()),
            Some(Answer::FailsOnce(error)) if before == 0 => return Err(error.clone().into()),
            _ => {}
        }
        Ok(ResolvedStream {
            video_id: id,
            url: self.url.clone(),
            itag: 251,
            mime_type: "audio/webm; codecs=\"opus\"".to_owned(),
            codec: AudioCodec::Opus,
            bitrate_bps: None,
            content_length: Some(TONE.len() as u64),
            duration_ms: Some(1_000),
            client_label: "test",
            user_agent: "test".to_owned(),
            signed_in: false,
            obtained_at: Instant::now(),
            audio: Default::default(),
            is_live: false,
            hls: false,
        })
    }
}

struct Rig {
    backend: NativeAudioBackend,
    fake: Arc<Fake>,
    errors: Arc<RecordingHandoff>,
}

impl Rig {
    fn new(
        rules: Vec<(&'static str, Duration, Answer)>,
        change: impl FnOnce(&mut PolitenessConfig),
    ) -> Self {
        let fake = Arc::new(Fake {
            url: serve(),
            rules,
            asked: Mutex::default(),
            running: AtomicUsize::new(0),
        });
        let errors = Arc::new(RecordingHandoff::new());
        let mut politeness = PolitenessConfig::for_tests();
        politeness.skip_debounce = Duration::from_millis(300);
        politeness.preload_delay = Duration::from_secs(60);
        change(&mut politeness);
        let config = NativeAudioConfig {
            output: OutputConfig::TestCapture(Capture::default()),
            allow_insecure_loopback_tests: true,
            politeness,
            fallback: Some(errors.clone()),
            ..Default::default()
        };
        let backend = NativeAudioBackend::with_resolver(config, fake.clone());
        block_on(backend.start()).unwrap();
        Self { backend, fake, errors }
    }

    fn run(&self, command: Command) {
        block_on(self.backend.execute(command)).unwrap();
    }

    fn click(&self, id: &str) {
        self.run(Command::Navigate(NavigateTarget::video(id)));
    }

    fn add(&self, id: &str) {
        self.run(Command::QueueAdd(QueueAddRequest {
            video_id: id.to_owned(),
            playlist_id: None,
            index: None,
        }));
    }

    fn current(&self) -> String {
        self.backend.state().track.map(|track| track.id).unwrap_or_default()
    }

    /// The song played to its end.
    fn played(&self, id: &str) -> bool {
        wait_until(|| self.current() == id && self.backend.metrics().ended)
    }

    fn asked(&self) -> Vec<String> {
        self.fake.asked.lock().unwrap().clone()
    }

    fn stop(self) {
        assert!(wait_until(|| self.fake.running.load(Ordering::SeqCst) == 0));
        let began = Instant::now();
        block_on(self.backend.shutdown()).unwrap();
        assert!(began.elapsed() < Duration::from_secs(2));
    }
}

fn wait_until(done: impl Fn() -> bool) -> bool {
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until && !done() {
        std::thread::sleep(Duration::from_millis(5));
    }
    done()
}

fn network() -> ResolutionError {
    ResolutionError::Network { detail: "fake".to_owned() }
}

const SOON: Duration = Duration::from_millis(400);

#[test]
fn twenty_next_presses_ask_for_the_first_and_the_last() {
    let rig = Rig::new(Vec::new(), |_| {});
    rig.click("s00");
    for index in 1..=20 {
        rig.add(&format!("s{index:02}"));
    }
    std::thread::sleep(Duration::from_millis(700));
    for press in 0..20 {
        rig.run(Command::Next);
        // The first press follows a rest, so it is asked at once. Wait for
        // that, or a busy machine lets the second press cancel it first.
        if press == 0 {
            assert!(wait_until(|| rig.asked().len() == 2));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(rig.played("s20"));
    assert_eq!(rig.asked(), ["s00", "s01", "s20"]);
    assert!(rig.errors.requests().is_empty());
    rig.stop();
}

#[test]
fn old_slow_and_failing_answers_are_silent() {
    let rig = Rig::new(
        vec![("slow", SOON * 2, Answer::Plays), ("late", SOON * 2, Answer::Fails(network()))],
        |_| {},
    );
    for id in ["slow", "late", "c"] {
        rig.click(id);
        std::thread::sleep(Duration::from_millis(350));
    }
    assert!(rig.played("c"));
    std::thread::sleep(SOON * 3);
    assert_eq!(rig.current(), "c");
    assert!(rig.errors.requests().is_empty());
    assert!(rig.backend.last_failure().is_none());
    rig.stop();
}

#[test]
fn an_old_bot_check_still_stops() {
    let check = ResolutionError::BotCheck { reason: "not a bot".to_owned() };
    let rig = Rig::new(vec![("a", SOON, Answer::Fails(check))], |_| {});
    rig.click("a");
    std::thread::sleep(Duration::from_millis(100));
    rig.click("b");
    assert!(wait_until(|| !rig.errors.requests().is_empty()));
    // The stop is recorded before the old playback thread has been joined.
    assert!(wait_until(|| rig.backend.state().track_state != VideoState::Playing));
    // And nothing that was still under way starts it again.
    std::thread::sleep(SOON);
    let events = rig.errors.requests();
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(events[0].stopped);
    assert_ne!(rig.backend.state().track_state, VideoState::Playing);
    rig.stop();
}

#[test]
fn the_song_landed_on_is_retried_once_and_then_says_why() {
    let rig = Rig::new(
        vec![
            ("once", Duration::ZERO, Answer::FailsOnce(network())),
            ("never", Duration::ZERO, Answer::Fails(network())),
        ],
        |politeness| politeness.transient_retry = Duration::from_millis(50),
    );
    rig.click("once");
    assert!(rig.played("once"));
    assert!(rig.errors.requests().is_empty());
    rig.click("never");
    assert!(wait_until(|| !rig.errors.requests().is_empty()));
    std::thread::sleep(SOON);
    assert_eq!(rig.errors.requests().len(), 1);
    assert_eq!(rig.asked(), ["once", "once", "never", "never"]);
    rig.stop();
}

#[test]
fn a_refusal_is_never_retried() {
    let age = ResolutionError::AgeRestricted { reason: "age".to_owned() };
    let rig = Rig::new(vec![("a", Duration::ZERO, Answer::Fails(age))], |politeness| {
        politeness.transient_retry = Duration::from_millis(50);
    });
    rig.click("a");
    assert!(wait_until(|| !rig.errors.requests().is_empty()));
    std::thread::sleep(SOON);
    assert_eq!(rig.asked(), ["a"]);
    rig.stop();
}

#[test]
fn going_back_reuses_the_address() {
    let rig = Rig::new(vec![("slow", SOON * 2, Answer::Plays)], |_| {});
    rig.click("a");
    rig.add("slow");
    assert!(wait_until(|| rig.backend.state().track_state == VideoState::Playing));
    rig.run(Command::Next);
    std::thread::sleep(Duration::from_millis(50));
    rig.run(Command::Previous);
    // Left in the queue, the next song would follow before "a" is seen ended.
    rig.run(Command::QueueRemove(1));
    assert!(rig.played("a"));
    assert_eq!(rig.asked().iter().filter(|id| *id == "a").count(), 1);
    std::thread::sleep(SOON * 2);
    assert_eq!(rig.current(), "a");
    assert!(rig.errors.requests().is_empty());
    rig.stop();
}

#[test]
fn next_takes_over_the_preparation_under_way() {
    let rig = Rig::new(vec![("slow", SOON * 2, Answer::Plays)], |politeness| {
        politeness.preload_delay = Duration::from_millis(10);
    });
    rig.click("a");
    rig.add("slow");
    assert!(wait_until(|| rig.asked().len() == 2));
    rig.run(Command::Next);
    assert!(rig.played("slow"));
    assert_eq!(rig.asked(), ["a", "slow"]);
    assert!(rig.errors.requests().is_empty());
    rig.stop();
}

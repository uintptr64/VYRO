//! Joins between tracks, measured on generated audio: tones encoded here to
//! Opus in WebM, served from loopback and played into a capture sink.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rusty_opus::{Application, OpusDecoder, OpusEncoder};
use ytm_api::testing::block_on;
use ytm_api::{DemoApi, MusicApi};
use ytm_core::backend::PlayerBackend;
use ytm_core::command::{Command, NavigateTarget, QueueAddRequest};
use ytm_core::models::{RepeatMode, VideoState};
use ytm_native_audio::backend::NativeAudioBackend;
use ytm_native_audio::config::{NativeAudioConfig, OutputConfig, PolitenessConfig};
use ytm_native_audio::decode::{DecodedAudio, StreamDecoder};
use ytm_native_audio::error::NativeAudioError;
use ytm_native_audio::http::Http;
use ytm_native_audio::resolver::{AudioCodec, ResolveRequest, ResolvedStream, StreamResolver};
use ytm_native_audio::sink::Capture;
use ytm_native_audio::source::RangedSource;
use ytm_native_audio::transition::{Mode, TransitionSetting};

const RATE: usize = 48_000;
const PACKET: usize = 960;

fn tone(hz: f32, from: usize, frames: usize) -> Vec<f32> {
    (from..from + frames)
        .map(|i| 0.5 * (std::f32::consts::TAU * hz * i as f32 / RATE as f32).sin())
        .collect()
}

fn element(id: u32, body: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = id.to_be_bytes().into_iter().skip_while(|&b| b == 0).collect();
    out.push(0x01);
    out.extend(&(body.len() as u64).to_be_bytes()[1..]);
    out.extend(body);
    out
}

fn number(id: u32, value: u64) -> Vec<u8> {
    element(id, &value.to_be_bytes())
}

fn encode(mono: &[f32]) -> Vec<Vec<u8>> {
    let mut encoder = OpusEncoder::new(48_000, 1, Application::Audio).unwrap();
    encoder.bitrate_bps = 128_000;
    mono.chunks(PACKET)
        .map(|chunk| {
            let mut frame = chunk.to_vec();
            frame.resize(PACKET, 0.0);
            let mut out = vec![0u8; 4_000];
            let size = encoder.encode(&frame, PACKET, &mut out).unwrap();
            out.truncate(size);
            out
        })
        .collect()
}

/// Samples by which this encoder's output lags its input, measured.
fn encoder_delay() -> usize {
    // A rising sweep matches itself at one lag only.
    let input: Vec<f32> = (0..PACKET * 20)
        .map(|i| {
            let t = i as f32 / RATE as f32;
            0.5 * (std::f32::consts::TAU * (200.0 * t + 4_500.0 * t * t)).sin()
        })
        .collect();
    let mut decoder = OpusDecoder::new(48_000, 1).unwrap();
    let mut output: Vec<f32> = Vec::new();
    for packet in encode(&input) {
        let mut pcm = vec![0.0f32; 5_760];
        let frames = decoder.decode(&packet, 5_760, &mut pcm).unwrap();
        output.extend(&pcm[..frames]);
    }
    let error = |lag: usize| -> f32 {
        (4_000usize..12_000).map(|i| (output[i + lag] - input[i]).powi(2)).sum::<f32>()
    };
    (0..PACKET).min_by(|&a, &b| error(a).total_cmp(&error(b))).unwrap()
}

/// One encode of `mono`: its packets, the encoder delay and the end padding.
fn packets(mono: &[f32]) -> (Vec<Vec<u8>>, usize, usize) {
    let delay = encoder_delay();
    let total = (mono.len() + delay).div_ceil(PACKET) * PACKET;
    let padding = total - delay - mono.len();
    let mut padded = mono.to_vec();
    padded.resize(total, 0.0);
    (encode(&padded), delay, padding)
}

/// A mono Opus WebM of `packets` that states its pre-skip and end padding.
fn webm(packets: &[Vec<u8>], pre_skip: usize, padding: usize) -> Vec<u8> {
    let mut head = b"OpusHead".to_vec();
    head.extend([1, 1]);
    head.extend((pre_skip as u16).to_le_bytes());
    head.extend(48_000u32.to_le_bytes());
    head.extend([0, 0, 0]);
    let audio = [element(0xB5, &48_000f64.to_be_bytes()), number(0x9F, 1)].concat();
    let entry = [
        number(0xD7, 1),
        number(0x73C5, 1),
        number(0x83, 2),
        element(0x86, b"A_OPUS"),
        element(0x63A2, &head),
        element(0xE1, &audio),
    ]
    .concat();
    let mut cluster = number(0xE7, 0);
    for (index, packet) in packets.iter().enumerate() {
        let mut block = vec![0x81];
        block.extend(((index * 20) as i16).to_be_bytes());
        if index + 1 < packets.len() {
            block.push(0x80);
            block.extend(packet);
            cluster.extend(element(0xA3, &block));
        } else {
            block.push(0);
            block.extend(packet);
            let nanos = (padding as u64 * 1_000_000_000 + 24_000) / 48_000;
            let group = [element(0xA1, &block), number(0x75A2, nanos)].concat();
            cluster.extend(element(0xA0, &group));
        }
    }
    let header = element(0x1A45_DFA3, &element(0x4282, b"webm"));
    let info = element(0x1549_A966, &number(0x2A_D7B1, 1_000_000));
    let tracks = element(0x1654_AE6B, &element(0xAE, &entry));
    // Without cues Symphonia can only seek forwards. One point: the cluster.
    // Its place counts from the start of the segment's content; every number
    // is eight bytes, so the cues' length does not depend on the value.
    let cues = |cluster_at: u64| {
        let place = [number(0xF7, 1), number(0xF1, cluster_at)].concat();
        let point = [number(0xB3, 0), element(0xB7, &place)].concat();
        element(0x1C53_BB6B, &element(0xBB, &point))
    };
    let cluster_at = (info.len() + tracks.len() + cues(0).len()) as u64;
    let segment = [info, tracks, cues(cluster_at), element(0x1F43_B675, &cluster)].concat();
    [header, element(0x1853_8067, &segment)].concat()
}

fn serve(data: Arc<Vec<u8>>) -> String {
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
                .min(data.len());
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                data.len() - 1,
                data.len(),
                data.len() - start
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&data[start..]);
        }
    });
    url
}

fn refusing_server() -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/tone.webm", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let _ = stream.read(&mut [0u8; 2048]);
            let _ = stream.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    url
}

#[derive(Clone)]
struct Song {
    url: String,
    bytes: u64,
    frames: usize,
    /// What the engine's decoder makes of it.
    decoded: Vec<f32>,
}

fn open(url: &str, bytes: u64) -> StreamDecoder {
    let (source, failure, stats) = RangedSource::new(
        Http::new(Duration::from_secs(5), 1 << 20),
        url.to_owned(),
        "test".to_owned(),
        Some(bytes),
        Arc::new(AtomicBool::new(false)),
    );
    StreamDecoder::open(source, failure, stats, Some("audio/webm")).unwrap()
}

/// `mono` encoded on its own, as a separate track.
fn song(mono: &[f32]) -> Song {
    let (packets, delay, padding) = packets(mono);
    served(webm(&packets, delay, padding), mono.len())
}

/// A file of `frames` frames, served and decoded once.
fn served(file: Vec<u8>, frames: usize) -> Song {
    let data = Arc::new(file);
    let bytes = data.len() as u64;
    let url = serve(data);
    let mut decoder = open(&url, bytes);
    let mut decoded = Vec::new();
    while let DecodedAudio::Pcm(samples) = decoder.decode_next().unwrap() {
        decoded.extend(samples);
    }
    Song { url, bytes, frames, decoded }
}

struct Songs {
    a: Song,
    b: Song,
    resolves: AtomicUsize,
    /// The hooks the Premium route depends on, as the engine called them.
    hooks: std::sync::Mutex<Vec<String>>,
    /// The media server answers 403 for "b".
    refuse_b: AtomicBool,
    /// The better stream of "a", and how long asking for it takes.
    better: std::sync::Mutex<Option<(Song, Duration)>>,
    upgrades: AtomicUsize,
}

impl StreamResolver for Songs {
    fn can_upgrade(&self, playing: &ResolvedStream) -> bool {
        playing.video_id == "a" && self.better.lock().unwrap().is_some()
    }

    fn upgrade(&self, video_id: &str, _: &Arc<AtomicBool>) -> Option<ResolvedStream> {
        self.upgrades.fetch_add(1, Ordering::SeqCst);
        let (song, wait) = self.better.lock().unwrap().clone()?;
        std::thread::sleep(wait);
        Some(ResolvedStream {
            video_id: video_id.to_owned(),
            url: song.url.clone(),
            itag: 774,
            mime_type: "audio/webm; codecs=\"opus\"".to_owned(),
            codec: AudioCodec::Opus,
            bitrate_bps: Some(256_000),
            content_length: Some(song.bytes),
            duration_ms: Some((song.frames * 1000 / RATE) as u64),
            client_label: "test",
            user_agent: "test".to_owned(),
            signed_in: true,
            obtained_at: Instant::now(),
            audio: Default::default(),
            is_live: false,
            hls: false,
        })
    }

    fn upcoming(&self, video_id: &str) {
        self.hooks.lock().unwrap().push(format!("upcoming {video_id}"));
    }

    fn media_refused(&self, video_id: &str) {
        self.hooks.lock().unwrap().push(format!("refused {video_id}"));
    }

    fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError> {
        self.resolves.fetch_add(1, Ordering::SeqCst);
        let song = if request.video_id == "a" { &self.a } else { &self.b };
        Ok(ResolvedStream {
            video_id: request.video_id.clone(),
            url: if request.video_id == "b" && self.refuse_b.load(Ordering::SeqCst) {
                refusing_server()
            } else {
                song.url.clone()
            },
            itag: 251,
            mime_type: "audio/webm; codecs=\"opus\"".to_owned(),
            codec: AudioCodec::Opus,
            bitrate_bps: None,
            content_length: Some(song.bytes),
            duration_ms: Some((song.frames * 1000 / RATE) as u64),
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

fn wait_until(seconds: u64, done: impl Fn() -> bool) -> bool {
    let until = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < until {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    done()
}

fn play(a: Song, b: Song, mode: Mode, seconds: u8) -> (NativeAudioBackend, Arc<Songs>, Capture) {
    play_with(None, a, b, mode, seconds)
}

fn play_with(
    api: Option<Arc<dyn MusicApi>>,
    a: Song,
    b: Song,
    mode: Mode,
    seconds: u8,
) -> (NativeAudioBackend, Arc<Songs>, Capture) {
    let capture = Capture::default();
    let config = NativeAudioConfig {
        output: OutputConfig::TestCapture(capture.clone()),
        allow_insecure_loopback_tests: true,
        politeness: PolitenessConfig::for_tests(),
        api,
        ..Default::default()
    };
    let songs = Arc::new(Songs {
        a,
        b,
        resolves: AtomicUsize::new(0),
        hooks: Default::default(),
        refuse_b: AtomicBool::new(false),
        better: Default::default(),
        upgrades: AtomicUsize::new(0),
    });
    let backend = NativeAudioBackend::with_resolver(config, songs.clone());
    backend.set_transition(TransitionSetting { mode, seconds });
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("a")))).unwrap();
    (backend, songs, capture)
}

fn add_b(backend: &NativeAudioBackend) {
    block_on(backend.execute(Command::QueueAdd(QueueAddRequest {
        video_id: "b".to_owned(),
        playlist_id: None,
        index: None,
    })))
    .unwrap();
}

fn current(backend: &NativeAudioBackend) -> String {
    backend.state().track.map(|track| track.id).unwrap_or_default()
}

/// Waits until nothing more is written.
fn settle(capture: &Capture, at_least: usize) {
    assert!(wait_until(30, || capture.frames() >= at_least), "{} frames", capture.frames());
    let mut last = 0;
    while capture.frames() != last {
        last = capture.frames();
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn left(samples: &[f32]) -> Vec<f32> {
    samples.iter().step_by(2).copied().collect()
}

fn largest_step(samples: &[f32]) -> f32 {
    samples.windows(2).fold(0.0, |worst, pair| worst.max((pair[1] - pair[0]).abs()))
}

/// Plays `a` then `b` gaplessly and returns the output, having checked that it
/// is exactly what the decoder makes of the two files, on one output.
fn gapless(a: Song, b: Song) -> Vec<f32> {
    let joined = [a.decoded.clone(), b.decoded.clone()].concat();
    let (backend, _, capture) = play(a, b, Mode::Gapless, 6);
    add_b(&backend);
    settle(&capture, joined.len() / 2);
    let out = capture.samples();
    // The engine adds, drops and changes nothing between the two decoders.
    assert_eq!(out.len(), joined.len());
    let pipeline = out.iter().zip(&joined).fold(0.0f32, |m, (x, y)| m.max((x - y).abs()));
    assert_eq!(pipeline, 0.0);
    assert_eq!(capture.opened(), 1, "one output stream");
    assert_eq!(backend.gapless_switches(), 1);
    block_on(backend.shutdown()).unwrap();
    left(&out)
}

/// Two tracks encoded on their own, as YouTube serves them. Each codec run
/// starts and ends without the other's audio, so the waveforms need not meet:
/// the step at the join belongs to the files, and the engine may not add to it.
#[test]
fn two_separately_encoded_halves_are_joined_as_decoded() {
    let split = 3 * RATE + 123;
    let whole = tone(440.0, 0, 6 * RATE);
    let (a, b) = (song(&whole[..split]), song(&whole[split..]));
    // The pre-skip and end padding leave exactly the frames that went in.
    assert_eq!(a.decoded.len() / 2, split);
    assert_eq!(b.decoded.len() / 2, whole.len() - split);
    let joined = left(&[a.decoded.clone(), b.decoded.clone()].concat());
    let out = gapless(a, b);
    let near = split - 480..split + 480;
    let at_join = near.clone().fold(0.0f32, |m, i| m.max((out[i] - whole[i]).abs()));
    let (step, of_files) = (largest_step(&out[near.clone()]), largest_step(&joined[near]));
    let across = (joined[split] - joined[split - 1]).abs();
    println!(
        "separate encodes: codec error at join {at_join}, step {step} (files {of_files}, \
         across the border {across})"
    );
    assert_eq!(step, of_files);
    // Loose: it only catches audio that is missing or in the wrong place.
    assert!(at_join < 0.05, "{at_join}");
}

/// One encode cut at a packet border, so that no codec edge lies at the join:
/// what is left is the trimming and the engine. The second file carries some
/// packets before the cut and skips them, as a decoder needs to settle.
#[test]
fn a_continuous_stream_cut_in_two_comes_out_in_one_piece() {
    const CUT: usize = 150;
    const PREROLL: usize = 8;
    let whole = tone(440.0, 0, 6 * RATE);
    let (packets, delay, padding) = packets(&whole);
    let split = CUT * PACKET - delay;
    let uncut = served(webm(&packets, delay, padding), whole.len());
    let a = served(webm(&packets[..CUT], delay, 0), split);
    let b = served(webm(&packets[CUT - PREROLL..], PREROLL * PACKET, padding), whole.len() - split);
    assert_eq!(a.decoded.len() / 2, split);
    assert_eq!(b.decoded.len() / 2, whole.len() - split);
    let uncut = left(&uncut.decoded);
    let out = gapless(a, b);
    assert_eq!(out.len(), uncut.len());
    let near = split - 480..split + 480;
    // One sample out of place would differ by about 0.029 here.
    let from_uncut = near.clone().fold(0.0f32, |m, i| m.max((out[i] - uncut[i]).abs()));
    let (step, of_uncut) = (largest_step(&out[near.clone()]), largest_step(&uncut[near]));
    println!("one stream: difference from uncut {from_uncut}, step {step} (uncut {of_uncut})");
    assert!(from_uncut < 0.02, "{from_uncut}");
    // The tone itself steps by 0.029.
    assert!(step < 0.045, "{step}");
}

#[test]
fn a_crossfade_overlaps_switches_once_at_the_middle_and_does_not_click() {
    let (a, b) = (song(&tone(440.0, 0, 4 * RATE)), song(&tone(660.0, 0, 4 * RATE)));
    let (backend, _, capture) = play(a, b, Mode::Crossfade, 1);
    add_b(&backend);
    assert!(wait_until(30, || current(&backend) == "b"));
    let switched_at = capture.frames();
    // The middle of the overlap is 3.5 s in.
    assert!(switched_at.abs_diff(7 * RATE / 2) < RATE / 4, "{switched_at}");
    settle(&capture, 7 * RATE);
    let out = left(&capture.samples());
    assert_eq!(out.len(), 7 * RATE);
    let step = largest_step(&out);
    let peak = out.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    println!("crossfade: largest step {step}, peak {peak}, switched at frame {switched_at}");
    assert!(step < 0.08, "{step}");
    assert!(peak <= 1.0);
    assert_eq!(current(&backend), "b");
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn removing_the_next_track_during_the_overlap_finishes_the_current_one() {
    let (a, b) = (song(&tone(440.0, 0, 4 * RATE)), song(&tone(660.0, 0, 4 * RATE)));
    let (backend, _, capture) = play(a, b, Mode::Crossfade, 2);
    add_b(&backend);
    assert!(wait_until(30, || capture.frames() > 2 * RATE + RATE / 5));
    block_on(backend.execute(Command::QueueRemove(1))).unwrap();
    settle(&capture, 4 * RATE);
    let out = left(&capture.samples());
    assert_eq!(out.len(), 4 * RATE);
    let step = largest_step(&out);
    println!("withdrawn overlap: largest step {step}");
    assert!(step < 0.08, "{step}");
    assert_eq!(current(&backend), "a");
    block_on(backend.shutdown()).unwrap();
}

/// The prepared next song, already fading in, is moved away: the song playing
/// goes on, and the one now next is the one that follows.
#[test]
fn moving_another_song_up_replaces_the_prepared_next_one() {
    let (a, b) = (song(&tone(440.0, 0, 4 * RATE)), song(&tone(660.0, 0, 4 * RATE)));
    let (backend, songs, capture) = play(a, b, Mode::Crossfade, 2);
    add_b(&backend);
    block_on(backend.execute(Command::QueueAdd(QueueAddRequest {
        video_id: "c".to_owned(),
        playlist_id: None,
        index: None,
    })))
    .unwrap();
    assert!(wait_until(30, || capture.frames() > 2 * RATE + RATE / 5));
    block_on(backend.execute(Command::QueueMove { from_index: 2, to_index: 1 })).unwrap();
    assert_eq!(current(&backend), "a");
    assert!(wait_until(30, || current(&backend) != "a"));
    assert_eq!(current(&backend), "c");
    assert!(songs.hooks.lock().unwrap().iter().any(|hook| hook == "upcoming c"));
    assert_eq!(capture.opened(), 1);
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn skip_and_quit_during_the_overlap_are_immediate() {
    let (a, b) = (song(&tone(440.0, 0, 4 * RATE)), song(&tone(660.0, 0, 6 * RATE)));
    let (backend, songs, capture) = play(a, b, Mode::Crossfade, 2);
    add_b(&backend);
    assert!(wait_until(30, || capture.frames() > 2 * RATE + RATE / 5));
    block_on(backend.execute(Command::Next)).unwrap();
    assert!(wait_until(2, || current(&backend) == "b"));
    // The prepared track is used again, from its start.
    assert_eq!(songs.resolves.load(Ordering::SeqCst), 2);
    assert!(wait_until(2, || backend.metrics().position_ms > 200));
    let began = Instant::now();
    block_on(backend.shutdown()).unwrap();
    assert!(began.elapsed() < Duration::from_secs(2));
}

#[test]
fn repeat_one_joins_the_track_to_itself_without_asking_again() {
    let split = 2 * RATE;
    let (a, b) = (song(&tone(440.0, 0, split)), song(&tone(660.0, 0, split)));
    let once = a.decoded.len();
    let (backend, songs, capture) = play(a, b, Mode::Smart, 6);
    block_on(backend.execute(Command::RepeatMode(RepeatMode::One))).unwrap();
    assert!(wait_until(30, || capture.frames() > split * 5 / 2));
    let out = capture.samples();
    assert_eq!(out[..once], out[once..2 * once]);
    assert_eq!(current(&backend), "a");
    assert_eq!(songs.resolves.load(Ordering::SeqCst), 1);
    assert_eq!(capture.opened(), 1);
    block_on(backend.shutdown()).unwrap();
}

/// Without `upcoming` every prepared song would play in normal quality; without
/// `media_refused` a refused Premium address would be kept.
#[test]
fn the_prepared_song_is_announced_and_its_refusal_reported() {
    let (a, b) = (song(&tone(440.0, 0, 4 * RATE)), song(&tone(660.0, 0, RATE)));
    let (backend, songs, _) = play(a, b, Mode::Smart, 6);
    songs.refuse_b.store(true, Ordering::SeqCst);
    add_b(&backend);
    let called = |hook: &str| songs.hooks.lock().unwrap().iter().any(|called| called == hook);
    assert!(wait_until(3, || called("upcoming b")), "upcoming was not called");
    assert!(wait_until(3, || called("refused b")), "the refused preload was not reported");
    block_on(backend.shutdown()).unwrap();
}

/// A radio of `pages` pages: "a", then "b", then "radio_1", "radio_2"…
fn radio(pages: usize) -> DemoApi {
    let api = DemoApi::new();
    api.radio(pages);
    api
}

fn infinite(backend: &NativeAudioBackend) -> bool {
    backend.state().queue.is_some_and(|queue| queue.is_infinite)
}

#[test]
fn the_next_page_is_still_asked_for_after_a_joined_change() {
    for mode in [Mode::Smart, Mode::Crossfade] {
        let (a, b) = (song(&tone(440.0, 0, 4 * RATE)), song(&tone(660.0, 0, 4 * RATE)));
        let api = radio(20);
        let (backend, _, capture) = play_with(Some(Arc::new(api.clone())), a, b, mode, 1);
        // Two pages to start the queue, then one because it is short.
        assert!(wait_until(30, || api.radio_asked() >= 3));
        assert!(wait_until(30, || current(&backend) == "b"));
        assert!(wait_until(10, || api.radio_asked() >= 4), "{}", api.radio_asked());
        assert_eq!(capture.opened(), 1, "the change was joined");
        block_on(backend.shutdown()).unwrap();
    }
}

#[test]
fn a_radio_is_marked_as_going_on_until_its_last_page() {
    let (a, b) = (song(&tone(440.0, 0, 30 * RATE)), song(&tone(660.0, 0, 30 * RATE)));
    let api = radio(5);
    let (backend, _, _) = play_with(Some(Arc::new(api.clone())), a, b, Mode::Gapless, 0);
    assert!(wait_until(30, || api.radio_asked() == 3 && infinite(&backend)));
    for asked in [4, 5] {
        block_on(backend.execute(Command::Next)).unwrap();
        assert!(wait_until(30, || api.radio_asked() == asked), "{}", api.radio_asked());
    }
    assert!(wait_until(10, || !infinite(&backend)));
    assert_eq!(backend.state().queue.map(|queue| queue.items.len()), Some(6));
    block_on(backend.shutdown()).unwrap();
}

fn state(backend: &NativeAudioBackend) -> VideoState {
    backend.state().track_state
}

#[test]
fn playing_publishes_about_twice_a_second() {
    let (a, b) = (song(&tone(440.0, 0, 8 * RATE)), song(&tone(660.0, 0, RATE)));
    let (backend, _, _) = play(a, b, Mode::Off, 6);
    assert!(wait_until(5, || backend.metrics().position_ms > 500));
    let count = Arc::new(AtomicUsize::new(0));
    let counter = count.clone();
    let _subscription = backend.state_events().subscribe(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    std::thread::sleep(Duration::from_secs(3));
    let published = count.load(Ordering::SeqCst);
    // At most 120 a minute, and the position still moves.
    assert!((3..=7).contains(&published), "{published}");
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn a_device_change_is_ridden_out_without_losing_audio() {
    let (a, b) = (song(&tone(440.0, 0, 2 * RATE)), song(&tone(660.0, 0, RATE)));
    let frames = a.decoded.len() / 2;
    let capture_of = |rate: u32, at: &[u32], refused: u32| {
        let (backend, _, capture) = play(a.clone(), b.clone(), Mode::Off, 6);
        capture.fail(at, refused, rate);
        assert!(wait_until(15, || state(&backend) == VideoState::Paused && capture.frames() > RATE));
        assert!(backend.last_failure().is_none(), "{:?}", backend.last_failure());
        block_on(backend.shutdown()).unwrap();
        capture
    };
    // Three failures, far apart, and a device that takes a while to come back.
    let same = capture_of(0, &[10, 40, 70], 3);
    assert_eq!(same.frames(), frames);
    // Another rate: the block that failed is decoded again, so no time is lost.
    let other = capture_of(44_100, &[10], 0);
    let seconds: f64 = other
        .log()
        .iter()
        .map(|&(sink, n)| n as f64 / if sink == 1 { 48_000.0 } else { 44_100.0 })
        .sum();
    assert!((seconds - 2.0).abs() < 0.008, "{seconds}");
}

#[test]
fn a_rate_change_during_a_crossfade_does_not_replay_the_next_track() {
    let (a, b) = (song(&tone(440.0, 0, 4 * RATE)), song(&tone(660.0, 0, 4 * RATE)));
    let (backend, _, capture) = play(a, b, Mode::Crossfade, 2);
    // The overlap starts at write 100 or so and switches at 150.
    capture.fail(&[110], 0, 44_100);
    add_b(&backend);
    let seconds = || -> f64 {
        capture
            .log()
            .iter()
            .map(|&(sink, n)| n as f64 / if sink == 1 { 48_000.0 } else { 44_100.0 })
            .sum()
    };
    assert!(wait_until(30, || state(&backend) == VideoState::Paused && seconds() > 5.0));
    assert!(backend.last_failure().is_none(), "{:?}", backend.last_failure());
    assert_eq!(capture.opened(), 2);
    // Two tracks of 4 s sharing 2 s.
    assert!((seconds() - 6.0).abs() < 0.03, "{}", seconds());
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn a_pause_during_the_retries_stays_silent_and_loses_nothing() {
    let (a, b) = (song(&tone(440.0, 0, 2 * RATE)), song(&tone(660.0, 0, RATE)));
    let frames = a.decoded.len() / 2;
    let (backend, _, capture) = play(a, b, Mode::Off, 6);
    // The device stays away until the pause is in.
    capture.fail(&[10], u32::MAX, 0);
    // Counted in writes: the first one is shorter than a packet (pre-skip).
    assert!(wait_until(5, || capture.log().len() >= 9));
    let heard = capture.frames();
    std::thread::sleep(Duration::from_millis(100));
    block_on(backend.execute(Command::Pause)).unwrap();
    assert!(wait_until(5, || state(&backend) == VideoState::Paused));
    capture.fail(&[10], 0, 0);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!((capture.opened(), capture.frames()), (1, heard));
    block_on(backend.execute(Command::Play)).unwrap();
    assert!(wait_until(10, || capture.frames() >= frames));
    assert_eq!(capture.frames(), frames);
    assert!(backend.last_failure().is_none(), "{:?}", backend.last_failure());
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn a_stop_during_the_retries_is_quick() {
    let (a, b) = (song(&tone(440.0, 0, 4 * RATE)), song(&tone(660.0, 0, RATE)));
    let (backend, _, capture) = play(a, b, Mode::Off, 6);
    capture.fail(&[10], u32::MAX, 0);
    assert!(wait_until(5, || capture.frames() >= 8 * PACKET));
    std::thread::sleep(Duration::from_millis(200));
    let began = Instant::now();
    block_on(backend.shutdown()).unwrap();
    assert!(began.elapsed() < Duration::from_millis(500), "{:?}", began.elapsed());
}

#[test]
fn a_seek_out_of_a_loud_overlap_leaves_no_dip_in_the_next_one() {
    let loud =
        |frames: usize| -> Vec<f32> { tone(440.0, 0, frames).iter().map(|v| v * 1.96).collect() };
    let (a, b) = (song(&loud(4 * RATE)), song(&loud(4 * RATE)));
    let (backend, _, capture) = play(a, b, Mode::Crossfade, 2);
    add_b(&backend);
    // Well inside the overlap, where the two together are limited.
    assert!(wait_until(30, || capture.frames() > 2 * RATE + RATE * 6 / 10));
    block_on(backend.execute(Command::SeekTo(0.0))).unwrap();
    assert!(wait_until(30, || current(&backend) == "b"));
    let out = left(&capture.samples());
    for (window, samples) in out[RATE / 10..].as_chunks::<480>().0.iter().enumerate() {
        let peak = samples.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(peak > 0.9, "dip to {peak} in window {window}");
    }
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn a_stop_found_elsewhere_ends_playback_and_every_request_until_reset() {
    let (a, b) = (song(&tone(440.0, 0, 30 * RATE)), song(&tone(660.0, 0, 30 * RATE)));
    let (backend, songs, _) = play(a, b, Mode::Gapless, 0);
    add_b(&backend);
    assert!(wait_until(30, || backend.engine().preloaded_video_id().is_some()));
    backend.halt("bot check");
    assert!(wait_until(10, || backend.state().track_state == VideoState::Paused));
    assert!(wait_until(10, || backend.engine().preloaded_video_id().is_none()));
    let resolved = songs.resolves.load(Ordering::SeqCst);
    block_on(backend.execute(Command::Next)).unwrap();
    assert!(wait_until(10, || current(&backend) == "b"));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(songs.resolves.load(Ordering::SeqCst), resolved);
    backend.clear_block();
    block_on(backend.execute(Command::Play)).unwrap();
    assert!(wait_until(30, || backend.state().track_state == VideoState::Playing));
    block_on(backend.shutdown()).unwrap();
}

/// Tones and a rising sweep: it matches itself at one moment only.
fn music(seconds: usize) -> Vec<f32> {
    (0..seconds * RATE)
        .map(|i| {
            let t = i as f32 / RATE as f32;
            let turn = std::f32::consts::TAU * t;
            0.2 * (turn * (150.0 + 20.0 * t)).sin()
                + 0.15 * (turn * 441.0).sin()
                + 0.1 * (turn * 1_013.0).sin()
        })
        .collect()
}

/// `mono` as a better stream whose decoder is `lag` frames late: that much
/// silence before it. (The encoder's delay can be smaller than `lag`.)
fn better(mono: &[f32], lag: usize) -> Song {
    song(&[vec![0.0; lag], mono.to_vec()].concat())
}

/// Plays a song that has a better stream, once it is set.
fn upgrading(
    source: &[f32],
    lag: usize,
    wait: Duration,
) -> (NativeAudioBackend, Arc<Songs>, Capture) {
    let a = song(source);
    let high = better(source, lag);
    let capture = Capture::default();
    let config = NativeAudioConfig {
        output: OutputConfig::TestCapture(capture.clone()),
        allow_insecure_loopback_tests: true,
        politeness: PolitenessConfig::for_tests(),
        ..Default::default()
    };
    let songs = Arc::new(Songs {
        a: a.clone(),
        b: a,
        resolves: AtomicUsize::new(0),
        hooks: Default::default(),
        refuse_b: AtomicBool::new(false),
        better: std::sync::Mutex::new(Some((high, wait))),
        upgrades: AtomicUsize::new(0),
    });
    let backend = NativeAudioBackend::with_resolver(config, songs.clone());
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("a")))).unwrap();
    (backend, songs, capture)
}

fn kbps(backend: &NativeAudioBackend) -> Option<u32> {
    backend.now_playing_audio().and_then(|playing| playing.kbps)
}

#[test]
fn the_better_stream_takes_over_without_a_gap_a_repeat_or_a_click() {
    let source = music(30);
    for lag in [0, 200] {
        let (backend, songs, capture) = upgrading(&source, lag, Duration::ZERO);
        let normal = songs.a.decoded.clone();
        assert!(wait_until(15, || kbps(&backend) == Some(256)), "lag {lag}");
        assert_eq!(state(&backend), VideoState::Playing);
        assert_eq!(current(&backend), "a");
        let swapped = capture.frames();
        assert!(wait_until(10, || capture.frames() > swapped + 2 * RATE));
        block_on(backend.execute(Command::Pause)).unwrap();
        let out = left(&capture.samples());
        block_on(backend.shutdown()).unwrap();
        // Frame for frame the same song at the same moment: nothing skipped,
        // repeated or added.
        let normal = left(&normal);
        let worst = out.iter().zip(&normal).fold(0.0f32, |m, (x, y)| m.max((x - y).abs()));
        assert!(worst < 0.1, "lag {lag}: {worst}");
        assert!(largest_step(&out) <= largest_step(&normal) * 1.2, "lag {lag}");
        assert_eq!(songs.upgrades.load(Ordering::SeqCst), 1);
        // One play: the song was asked for and announced once.
        assert_eq!(songs.resolves.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn a_seek_goes_on_with_the_better_stream() {
    // Under 32 s: the test files hold one cluster, with 16-bit block times.
    let (backend, _, capture) = upgrading(&music(30), 200, Duration::from_millis(300));
    // Asked for, and not yet there.
    assert!(wait_until(5, || capture.frames() > RATE / 2));
    block_on(backend.execute(Command::SeekTo(6.0))).unwrap();
    assert!(wait_until(15, || kbps(&backend) == Some(256)));
    assert_eq!(current(&backend), "a");
    assert!(wait_until(5, || backend.state().video_progress >= 6.0));
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn a_pause_holds_the_change_until_play() {
    let (backend, _, capture) = upgrading(&music(30), 0, Duration::from_millis(300));
    assert!(wait_until(5, || capture.frames() > 4_800));
    block_on(backend.execute(Command::Pause)).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let held = capture.frames();
    assert_ne!(kbps(&backend), Some(256));
    assert_eq!(capture.frames(), held);
    block_on(backend.execute(Command::Play)).unwrap();
    assert!(wait_until(15, || kbps(&backend) == Some(256)));
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn a_short_end_a_slow_answer_and_a_stop_leave_the_song_alone() {
    // Less than twenty seconds: never asked.
    let (backend, songs, capture) = upgrading(&music(10), 0, Duration::ZERO);
    assert!(wait_until(10, || capture.frames() > 2 * RATE));
    assert_eq!(songs.upgrades.load(Ordering::SeqCst), 0);
    block_on(backend.shutdown()).unwrap();
    // The answer comes when too little is left.
    let (backend, songs, capture) = upgrading(&music(23), 0, Duration::from_secs(4));
    assert!(wait_until(15, || capture.frames() > 6 * RATE));
    assert_eq!(songs.upgrades.load(Ordering::SeqCst), 1);
    assert_ne!(kbps(&backend), Some(256));
    assert_eq!(state(&backend), VideoState::Playing);
    let began = Instant::now();
    block_on(backend.shutdown()).unwrap();
    assert!(began.elapsed() < Duration::from_secs(2));
}

#[test]
fn a_skip_while_the_better_stream_is_fetched_drops_it() {
    let (backend, songs, capture) = upgrading(&music(30), 0, Duration::from_secs(1));
    assert!(wait_until(5, || songs.upgrades.load(Ordering::SeqCst) == 1));
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("c")))).unwrap();
    assert!(wait_until(5, || current(&backend) == "c"));
    let skipped = capture.frames();
    assert!(wait_until(10, || capture.frames() > skipped + 5 * RATE));
    assert_ne!(kbps(&backend), Some(256));
    assert_eq!(songs.upgrades.load(Ordering::SeqCst), 1);
    block_on(backend.shutdown()).unwrap();
}

/// What the speakers get when a loud low note is paused, resumed, sought,
/// skipped and stopped.
#[test]
fn controls_never_make_the_speakers_jump() {
    for (rate, buffer) in [(48_000u32, 480usize), (48_000, 4_096), (44_100, 441)] {
        let loud = |f: f32| {
            let wave: Vec<f32> = tone(f, 0, 12 * RATE);
            let peak = wave.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            song(&wave.iter().map(|v| v / peak * 0.8).collect::<Vec<_>>())
        };
        let capture = Capture::device(rate, buffer);
        let config = NativeAudioConfig {
            output: OutputConfig::TestCapture(capture.clone()),
            allow_insecure_loopback_tests: true,
            politeness: PolitenessConfig::for_tests(),
            ..Default::default()
        };
        let songs = Arc::new(Songs {
            a: loud(55.0),
            b: loud(80.0),
            resolves: AtomicUsize::new(0),
            hooks: Default::default(),
            refuse_b: AtomicBool::new(false),
            better: Default::default(),
            upgrades: AtomicUsize::new(0),
        });
        let backend = NativeAudioBackend::with_resolver(config, songs);
        block_on(backend.start()).unwrap();
        block_on(backend.execute(Command::Navigate(NavigateTarget::video("a")))).unwrap();
        add_b(&backend);
        let heard = |ms: u64| {
            let from = capture.frames();
            let frames = from + (ms * u64::from(rate) / 1000) as usize;
            assert!(wait_until(20, || capture.frames() >= frames), "no sound after {from}");
        };
        let run = |command| block_on(backend.execute(command)).unwrap();
        heard(800);
        run(Command::Pause);
        assert!(wait_until(2, || state(&backend) == VideoState::Paused));
        std::thread::sleep(Duration::from_millis(300));
        let held = (capture.frames(), backend.metrics().position_ms);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!((capture.frames(), backend.metrics().position_ms), held);
        run(Command::Play);
        heard(400);
        for _ in 0..4 {
            run(Command::Pause);
            run(Command::Play);
            std::thread::sleep(Duration::from_millis(30));
        }
        heard(300);
        run(Command::SeekTo(5.0));
        heard(500);
        run(Command::Next);
        assert!(wait_until(10, || current(&backend) == "b"));
        heard(800);
        block_on(backend.shutdown()).unwrap();
        let out = left(&capture.samples());
        assert_eq!(out.last(), Some(&0.0), "quitting fades out");
        assert!(out.iter().any(|v| v.abs() > 0.7), "it sounded");
        let worst = largest_step(&out);
        assert!(worst < 0.025, "{rate} {buffer}: step {worst}");
    }
}

/// What the speakers get when a loud low note is paused, resumed, skipped and
/// stopped through a device with output pipeline latency (stream latency and
/// endpoint buffer beyond the client buffer).
#[test]
fn pipeline_latency_pause_resume_next_and_stop_never_jump() {
    let (rate, buffer, latency) = (48_000u32, 480usize, 4_800usize);
    let loud = |f: f32| {
        let wave: Vec<f32> = tone(f, 0, 12 * RATE);
        let peak = wave.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        song(&wave.iter().map(|v| v / peak * 0.8).collect::<Vec<_>>())
    };
    let capture = Capture::device_with_latency(rate, buffer, latency);
    let config = NativeAudioConfig {
        output: OutputConfig::TestCapture(capture.clone()),
        allow_insecure_loopback_tests: true,
        politeness: PolitenessConfig::for_tests(),
        ..Default::default()
    };
    let songs = Arc::new(Songs {
        a: loud(55.0),
        b: loud(80.0),
        resolves: AtomicUsize::new(0),
        hooks: Default::default(),
        refuse_b: AtomicBool::new(false),
        better: Default::default(),
        upgrades: AtomicUsize::new(0),
    });
    let backend = NativeAudioBackend::with_resolver(config, songs);
    backend.set_transition(TransitionSetting { mode: Mode::Crossfade, seconds: 2 });
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("a")))).unwrap();
    add_b(&backend);
    let heard = |ms: u64| {
        let from = capture.frames();
        let frames = from + (ms * u64::from(rate) / 1000) as usize;
        assert!(wait_until(20, || capture.frames() >= frames), "no sound after {from}");
    };
    let run = |command| block_on(backend.execute(command)).unwrap();
    heard(700);
    assert!(wait_until(5, || backend.preloaded_video_id().as_deref() == Some("b")));
    run(Command::Pause);
    assert!(wait_until(2, || state(&backend) == VideoState::Paused));
    // Long enough for the fade to play out of the device pipeline.
    std::thread::sleep(Duration::from_millis(350));
    let held = (capture.frames(), backend.metrics().position_ms);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!((capture.frames(), backend.metrics().position_ms), held);
    run(Command::Play);
    heard(500);
    run(Command::Next);
    assert!(wait_until(10, || current(&backend) == "b"));
    heard(700);
    block_on(backend.shutdown()).unwrap();
    let out = left(&capture.samples());
    assert_eq!(out.last(), Some(&0.0), "stopping fades out");
    assert!(out.iter().any(|v| v.abs() > 0.7), "it sounded");
    let worst = largest_step(&out);
    assert!(worst < 0.03, "{rate} {buffer} {latency}: step {worst}");
}

/// Skipping while a crossfade is already sounding, through a device with
/// output pipeline latency: the old stream is faded and stopped only after the
/// fade has actually played out.
#[test]
fn pipeline_latency_skip_during_overlap_never_jumps() {
    let (rate, buffer, latency) = (48_000u32, 480usize, 2_400usize);
    let loud = |f: f32| {
        let wave: Vec<f32> = tone(f, 0, 4 * RATE);
        let peak = wave.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        song(&wave.iter().map(|v| v / peak * 0.8).collect::<Vec<_>>())
    };
    let capture = Capture::device_with_latency(rate, buffer, latency);
    let config = NativeAudioConfig {
        output: OutputConfig::TestCapture(capture.clone()),
        allow_insecure_loopback_tests: true,
        politeness: PolitenessConfig::for_tests(),
        ..Default::default()
    };
    let songs = Arc::new(Songs {
        a: loud(55.0),
        b: loud(80.0),
        resolves: AtomicUsize::new(0),
        hooks: Default::default(),
        refuse_b: AtomicBool::new(false),
        better: Default::default(),
        upgrades: AtomicUsize::new(0),
    });
    let backend = NativeAudioBackend::with_resolver(config, songs);
    backend.set_transition(TransitionSetting { mode: Mode::Crossfade, seconds: 2 });
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("a")))).unwrap();
    add_b(&backend);
    block_on(backend.execute(Command::QueueAdd(QueueAddRequest {
        video_id: "c".to_owned(),
        playlist_id: None,
        index: None,
    })))
    .unwrap();
    // The midpoint of the overlap switches to "b"; the second half is still
    // sounding when Next is pressed, and "c" is the next track.
    assert!(wait_until(30, || current(&backend) == "b"));
    block_on(backend.execute(Command::Next)).unwrap();
    assert!(wait_until(10, || current(&backend) == "c"));
    let from = capture.frames();
    let frames = from + 4 * RATE / 5;
    assert!(wait_until(20, || capture.frames() >= frames));
    block_on(backend.shutdown()).unwrap();
    let out = left(&capture.samples());
    assert_eq!(out.last(), Some(&0.0), "stopping fades out");
    assert!(out.iter().any(|v| v.abs() > 0.7), "it sounded");
    let worst = largest_step(&out);
    assert!(worst < 0.03, "{rate} {buffer} {latency}: step {worst}");
}

/// The ramps are for controls only: songs that follow on by themselves reach
/// the speakers as the decoder made them.
#[test]
fn a_gapless_join_reaches_the_speakers_untouched() {
    let whole = tone(440.0, 0, 6 * RATE);
    let split = 3 * RATE + 123;
    let (a, b) = (song(&whole[..split]), song(&whole[split..]));
    let joined = [a.decoded.clone(), b.decoded.clone()].concat();
    let capture = Capture::device(48_000, 480);
    let config = NativeAudioConfig {
        output: OutputConfig::TestCapture(capture.clone()),
        allow_insecure_loopback_tests: true,
        politeness: PolitenessConfig::for_tests(),
        ..Default::default()
    };
    let songs = Arc::new(Songs {
        a,
        b,
        resolves: AtomicUsize::new(0),
        hooks: Default::default(),
        refuse_b: AtomicBool::new(false),
        better: Default::default(),
        upgrades: AtomicUsize::new(0),
    });
    let backend = NativeAudioBackend::with_resolver(config, songs);
    backend.set_transition(TransitionSetting { mode: Mode::Gapless, seconds: 6 });
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("a")))).unwrap();
    add_b(&backend);
    settle(&capture, joined.len() / 2);
    block_on(backend.shutdown()).unwrap();
    let out = capture.samples();
    // Found by a stretch after the fade-in, then compared through the join.
    let (from, probe) = (9_600, 4_000);
    let start = (0..48_000 * 2)
        .step_by(2)
        .find(|shift| out[from + shift..from + shift + probe] == joined[from..from + probe])
        .expect("the song is in the output");
    assert_eq!(out[start + from..start + joined.len()], joined[from..]);
}

#[test]
fn clearing_the_queue_keeps_the_current_song_and_drops_the_preloaded_next() {
    let (a, b) = (song(&tone(440.0, 0, 2 * RATE)), song(&tone(660.0, 0, 2 * RATE)));
    let (backend, songs, _) = play(a, b, Mode::Smart, 2);
    add_b(&backend);
    assert!(wait_until(5, || backend.preloaded_video_id().as_deref() == Some("b")));
    block_on(backend.execute(Command::ClearQueue)).unwrap();
    assert!(
        wait_until(5, || backend.preloaded_video_id().is_none()),
        "preloaded next kept after clear"
    );
    let snapshot = backend.state();
    assert_eq!(current(&backend), "a");
    assert_eq!(snapshot.queue.as_ref().map(|q| q.items.len()), Some(1));
    assert_eq!(snapshot.track_state, VideoState::Playing);
    let position = backend.metrics().position_ms;
    std::thread::sleep(Duration::from_millis(150));
    assert!(backend.metrics().position_ms > position, "current song was interrupted");
    assert!(wait_until(6, || state(&backend) == VideoState::Paused), "song did not end");
    assert_eq!(current(&backend), "a", "the cleared next song played");
    assert_eq!(songs.resolves.load(Ordering::SeqCst), 2, "a new resolve ran after clear");
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn clearing_during_a_crossfade_aborts_the_overlap_cleanly() {
    let (a, b) = (song(&tone(440.0, 0, 4 * RATE)), song(&tone(660.0, 0, 4 * RATE)));
    let (backend, _, capture) = play(a, b, Mode::Crossfade, 2);
    add_b(&backend);
    assert!(wait_until(30, || capture.frames() > 2 * RATE + RATE / 5));
    block_on(backend.execute(Command::ClearQueue)).unwrap();
    settle(&capture, 4 * RATE);
    let out = left(&capture.samples());
    assert_eq!(out.len(), 4 * RATE);
    let step = largest_step(&out);
    assert!(step < 0.08, "clear left a click: {step}");
    assert_eq!(current(&backend), "a");
    assert_eq!(backend.state().queue.as_ref().map(|q| q.items.len()), Some(1));
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn play_next_replaces_the_preloaded_next_song() {
    let (a, b) = (song(&tone(440.0, 0, 4 * RATE)), song(&tone(660.0, 0, 4 * RATE)));
    let (backend, _, _) = play(a, b, Mode::Smart, 2);
    add_b(&backend);
    assert!(wait_until(5, || backend.preloaded_video_id().as_deref() == Some("b")));
    block_on(backend.execute(Command::QueueAdd(QueueAddRequest {
        video_id: "c".to_owned(),
        playlist_id: None,
        index: Some(1),
    })))
    .unwrap();
    assert!(wait_until(5, || backend.preloaded_video_id().as_deref() == Some("c")));
    let ids: Vec<String> =
        backend.state().queue.unwrap().items.into_iter().map(|item| item.video_id).collect();
    assert_eq!(ids, ["a", "c", "b"]);
    block_on(backend.execute(Command::Next)).unwrap();
    assert!(wait_until(5, || current(&backend) == "c"));
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn play_next_with_shuffle_on_plays_the_inserted_song() {
    let (a, b) = (song(&tone(440.0, 0, 4 * RATE)), song(&tone(660.0, 0, 4 * RATE)));
    let (backend, _, _) = play(a, b, Mode::Gapless, 0);
    for id in ["b", "d", "e"] {
        block_on(backend.execute(Command::QueueAdd(QueueAddRequest {
            video_id: id.to_owned(),
            playlist_id: None,
            index: None,
        })))
        .unwrap();
    }
    block_on(backend.execute(Command::Shuffle)).unwrap();
    block_on(backend.execute(Command::QueueAdd(QueueAddRequest {
        video_id: "x".to_owned(),
        playlist_id: None,
        index: Some(1),
    })))
    .unwrap();
    assert!(wait_until(5, || backend.preloaded_video_id().as_deref() == Some("x")));
    block_on(backend.execute(Command::Next)).unwrap();
    assert!(wait_until(5, || current(&backend) == "x"));
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn play_next_with_repeat_one_plays_when_skipped() {
    let (a, b) = (song(&tone(440.0, 0, 4 * RATE)), song(&tone(660.0, 0, 4 * RATE)));
    let (backend, _, _) = play(a, b, Mode::Smart, 2);
    block_on(backend.execute(Command::RepeatMode(RepeatMode::One))).unwrap();
    block_on(backend.execute(Command::QueueAdd(QueueAddRequest {
        video_id: "c".to_owned(),
        playlist_id: None,
        index: Some(1),
    })))
    .unwrap();
    block_on(backend.execute(Command::Next)).unwrap();
    assert!(wait_until(5, || current(&backend) == "c"));
    block_on(backend.shutdown()).unwrap();
}

fn loud_song(hz: f32, seconds: usize) -> Song {
    let wave: Vec<f32> = tone(hz, 0, seconds * RATE);
    let peak = wave.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    song(&wave.iter().map(|v| v / peak * 0.8).collect::<Vec<_>>())
}

fn latency_backend(
    capture: &Capture,
    a: Song,
    b: Song,
    transition: TransitionSetting,
) -> (NativeAudioBackend, Arc<Songs>) {
    let config = NativeAudioConfig {
        output: OutputConfig::TestCapture(capture.clone()),
        allow_insecure_loopback_tests: true,
        politeness: PolitenessConfig::for_tests(),
        ..Default::default()
    };
    let songs = Arc::new(Songs {
        a,
        b,
        resolves: AtomicUsize::new(0),
        hooks: Default::default(),
        refuse_b: AtomicBool::new(false),
        better: Default::default(),
        upgrades: AtomicUsize::new(0),
    });
    let backend = NativeAudioBackend::with_resolver(config, songs.clone());
    backend.set_transition(transition);
    block_on(backend.start()).unwrap();
    (backend, songs)
}

/// Skipping to the next/previous track, picking a queue entry and opening
/// another track through a device with output pipeline latency: every handover
/// fades to zero and starts again from zero, never jumping.
#[test]
fn pipeline_latency_skip_next_previous_queue_index_and_pick_never_jump() {
    let (rate, buffer, latency) = (48_000u32, 4_096usize, 4_800usize);
    let capture = Capture::device_with_latency(rate, buffer, latency);
    let (backend, _) = latency_backend(
        &capture,
        loud_song(55.0, 12),
        loud_song(80.0, 12),
        TransitionSetting { mode: Mode::Crossfade, seconds: 2 },
    );
    let run = |command| block_on(backend.execute(command)).unwrap();
    let heard = |ms: u64| {
        let from = capture.frames();
        let frames = from + (ms * u64::from(rate) / 1000) as usize;
        assert!(wait_until(20, || capture.frames() >= frames), "no sound after {from}");
    };
    run(Command::Navigate(NavigateTarget::video("a")));
    add_b(&backend);
    run(Command::QueueAdd(QueueAddRequest {
        video_id: "c".to_owned(),
        playlist_id: None,
        index: None,
    }));
    heard(700);
    run(Command::PlayQueueIndex(2));
    assert!(wait_until(10, || current(&backend) == "c"));
    heard(500);
    run(Command::Previous);
    assert!(wait_until(10, || current(&backend) == "b"));
    heard(500);
    run(Command::Next);
    assert!(wait_until(10, || current(&backend) == "c"));
    heard(500);
    run(Command::Navigate(NavigateTarget::video("a")));
    assert!(wait_until(10, || current(&backend) == "a"));
    heard(500);
    block_on(backend.shutdown()).unwrap();
    let out = left(&capture.samples());
    assert_eq!(out.last(), Some(&0.0), "quitting fades out");
    assert!(out.iter().any(|v| v.abs() > 0.7), "it sounded");
    let worst = largest_step(&out);
    assert!(worst < 0.03, "{rate} {buffer} {latency}: step {worst}");
}

/// Seeking forward and backward, seeking while paused and skipping while
/// paused through a device with output pipeline latency: no jump.
#[test]
fn pipeline_latency_seek_and_paused_skip_never_jump() {
    let (rate, buffer, latency) = (48_000u32, 480usize, 4_800usize);
    let capture = Capture::device_with_latency(rate, buffer, latency);
    let (backend, _) = latency_backend(
        &capture,
        loud_song(55.0, 12),
        loud_song(80.0, 12),
        TransitionSetting { mode: Mode::Off, seconds: 2 },
    );
    let run = |command| block_on(backend.execute(command)).unwrap();
    let heard = |ms: u64| {
        let from = capture.frames();
        let frames = from + (ms * u64::from(rate) / 1000) as usize;
        assert!(wait_until(20, || capture.frames() >= frames), "no sound after {from}");
    };
    run(Command::Navigate(NavigateTarget::video("a")));
    add_b(&backend);
    heard(700);
    run(Command::SeekTo(5.0));
    heard(500);
    run(Command::SeekTo(1.0));
    heard(500);
    run(Command::Pause);
    assert!(wait_until(2, || state(&backend) == VideoState::Paused));
    std::thread::sleep(Duration::from_millis(300));
    run(Command::SeekTo(4.0));
    std::thread::sleep(Duration::from_millis(100));
    run(Command::Play);
    heard(500);
    run(Command::Pause);
    assert!(wait_until(2, || state(&backend) == VideoState::Paused));
    std::thread::sleep(Duration::from_millis(300));
    run(Command::Next);
    assert!(wait_until(10, || current(&backend) == "b"));
    heard(400);
    block_on(backend.shutdown()).unwrap();
    let out = left(&capture.samples());
    assert_eq!(out.last(), Some(&0.0), "quitting fades out");
    assert!(out.iter().any(|v| v.abs() > 0.7), "it sounded");
    let worst = largest_step(&out);
    assert!(worst < 0.03, "{rate} {buffer} {latency}: step {worst}");
}

/// Skipping while the next track is preloaded and while playback speed is not
/// 1x, then skipping during the first half of an overlap, with pipeline latency.
#[test]
fn pipeline_latency_preload_speed_and_overlap_skip_never_jump() {
    let (rate, buffer, latency) = (48_000u32, 480usize, 4_800usize);
    let capture = Capture::device_with_latency(rate, buffer, latency);
    let (backend, _) = latency_backend(
        &capture,
        loud_song(55.0, 8),
        loud_song(80.0, 8),
        TransitionSetting { mode: Mode::Crossfade, seconds: 4 },
    );
    let run = |command| block_on(backend.execute(command)).unwrap();
    let heard = |ms: u64| {
        let from = capture.frames();
        let frames = from + (ms * u64::from(rate) / 1000) as usize;
        assert!(wait_until(20, || capture.frames() >= frames), "no sound after {from}");
    };
    run(Command::Navigate(NavigateTarget::video("a")));
    add_b(&backend);
    run(Command::QueueAdd(QueueAddRequest {
        video_id: "c".to_owned(),
        playlist_id: None,
        index: None,
    }));
    assert!(wait_until(5, || backend.preloaded_video_id().as_deref() == Some("b")));
    heard(400);
    backend.set_speed(1.5);
    heard(200);
    run(Command::Next);
    assert!(wait_until(10, || current(&backend) == "b"));
    heard(400);
    backend.set_speed(1.0);
    // b is 8 s with a 4 s crossfade: its overlap with c sounds from 4 s to
    // 6 s into the track. Skip while it is in its first half.
    assert!(wait_until(20, || backend.metrics().position_ms >= 4_300));
    assert_eq!(current(&backend), "b", "the overlap was not reached before the midpoint");
    run(Command::Next);
    assert!(wait_until(10, || current(&backend) == "c"));
    heard(400);
    block_on(backend.shutdown()).unwrap();
    let out = left(&capture.samples());
    assert_eq!(out.last(), Some(&0.0), "quitting fades out");
    assert!(out.iter().any(|v| v.abs() > 0.7), "it sounded");
    let worst = largest_step(&out);
    assert!(worst < 0.03, "{rate} {buffer} {latency}: step {worst}");
}

/// Holds the answers for "b" and "c" until the test lets them go; "b" fails.
struct Gated {
    song: Song,
    asked: std::sync::Mutex<Vec<String>>,
    released: std::sync::Mutex<Vec<String>>,
}

impl StreamResolver for Gated {
    fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError> {
        let id = request.video_id.clone();
        self.asked.lock().unwrap().push(id.clone());
        if id != "a" {
            wait_until(20, || self.released.lock().unwrap().contains(&id));
        }
        if id == "b" {
            let reason = "age".to_owned();
            return Err(ytm_native_audio::ResolutionError::AgeRestricted { reason }.into());
        }
        Ok(ResolvedStream {
            video_id: id,
            url: self.song.url.clone(),
            itag: 251,
            mime_type: "audio/webm; codecs=\"opus\"".to_owned(),
            codec: AudioCodec::Opus,
            bitrate_bps: None,
            content_length: Some(self.song.bytes),
            duration_ms: Some((self.song.frames * 1000 / RATE) as u64),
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

#[test]
fn a_late_error_of_an_abandoned_preload_leaves_the_chosen_song_alone() {
    let config = NativeAudioConfig {
        output: OutputConfig::TestCapture(Capture::default()),
        allow_insecure_loopback_tests: true,
        politeness: PolitenessConfig::for_tests(),
        ..Default::default()
    };
    let songs = Arc::new(Gated {
        song: song(&tone(440.0, 0, 20 * RATE)),
        asked: Default::default(),
        released: Default::default(),
    });
    let backend = NativeAudioBackend::with_resolver(config, songs.clone());
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("a")))).unwrap();
    let asked = |id: &str| songs.asked.lock().unwrap().iter().filter(|a| *a == id).count();
    let release = |id: &str| songs.released.lock().unwrap().push(id.to_owned());
    add_b(&backend);
    assert!(wait_until(10, || asked("b") == 1), "b was not prepared");
    // "c" goes ahead of "b" and is chosen while it is still being prepared.
    block_on(backend.execute(Command::QueueAdd(QueueAddRequest {
        video_id: "c".to_owned(),
        playlist_id: None,
        index: Some(1),
    })))
    .unwrap();
    assert!(wait_until(10, || asked("c") == 1), "c was not prepared");
    block_on(backend.execute(Command::Next)).unwrap();
    assert!(wait_until(10, || current(&backend) == "c"));
    release("b");
    std::thread::sleep(Duration::from_millis(300));
    assert!(backend.last_failure().is_none(), "{:?}", backend.last_failure());
    release("c");
    assert!(wait_until(10, || backend.state().track_state == VideoState::Playing));
    assert_eq!(current(&backend), "c");
    assert!(backend.last_failure().is_none(), "{:?}", backend.last_failure());
    assert_eq!(asked("c"), 1, "the preparation under way was kept");
    block_on(backend.shutdown()).unwrap();
}

/// Serves one tone for every id. An ask named in `held` (video id and which
/// ask, from 1) waits until it is released.
struct Steps {
    song: Song,
    asked: std::sync::Mutex<Vec<String>>,
    held: std::sync::Mutex<Vec<(&'static str, usize)>>,
    /// The first "a" is from the ordinary route; the next ask meets a bot check.
    bot_check_on_ask_again: bool,
}

impl Steps {
    fn count(&self, id: &str) -> usize {
        self.asked.lock().unwrap().iter().filter(|a| *a == id).count()
    }

    fn release(&self, id: &str, nth: usize) {
        self.held.lock().unwrap().retain(|&(held, n)| held != id || n != nth);
    }
}

impl StreamResolver for Steps {
    fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError> {
        let id = request.video_id.clone();
        let nth = {
            let mut asked = self.asked.lock().unwrap();
            asked.push(id.clone());
            asked.iter().filter(|a| **a == id).count()
        };
        wait_until(20, || !self.held.lock().unwrap().iter().any(|&(h, n)| h == id && n == nth));
        if self.bot_check_on_ask_again && id == "a" && nth == 2 {
            let reason = "bot".to_owned();
            return Err(ytm_native_audio::ResolutionError::BotCheck { reason }.into());
        }
        Ok(ResolvedStream {
            video_id: id,
            url: self.song.url.clone(),
            itag: 251,
            mime_type: "audio/webm; codecs=\"opus\"".to_owned(),
            codec: AudioCodec::Opus,
            bitrate_bps: None,
            content_length: Some(self.song.bytes),
            duration_ms: Some((self.song.frames * 1000 / RATE) as u64),
            client_label: if nth == 1 { "first" } else { "again" },
            user_agent: "test".to_owned(),
            signed_in: false,
            obtained_at: Instant::now(),
            audio: Default::default(),
            is_live: false,
            hls: false,
        })
    }

    fn lacks_account(&self, stream: &ResolvedStream) -> bool {
        self.bot_check_on_ask_again && stream.video_id == "a" && stream.client_label == "first"
    }
}

fn stepped(held: &[(&'static str, usize)], bot: bool) -> (NativeAudioBackend, Arc<Steps>) {
    let config = NativeAudioConfig {
        output: OutputConfig::TestCapture(Capture::default()),
        allow_insecure_loopback_tests: true,
        politeness: PolitenessConfig::for_tests(),
        ..Default::default()
    };
    let songs = Arc::new(Steps {
        song: song(&tone(440.0, 0, 20 * RATE)),
        asked: Default::default(),
        held: std::sync::Mutex::new(held.to_vec()),
        bot_check_on_ask_again: bot,
    });
    let backend = NativeAudioBackend::with_resolver(config, songs.clone());
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("a")))).unwrap();
    (backend, songs)
}

fn run(backend: &NativeAudioBackend, command: Command) {
    block_on(backend.execute(command)).unwrap();
}

#[test]
fn a_replaced_preparation_of_the_same_song_does_not_answer_for_the_new_one() {
    let (backend, songs) = stepped(&[("b", 1), ("b", 2)], false);
    add_b(&backend);
    assert!(wait_until(10, || songs.count("b") == 1));
    // Another transition: what was being prepared is dropped and asked again.
    backend.set_transition(TransitionSetting { mode: Mode::Crossfade, seconds: 3 });
    assert!(wait_until(10, || songs.count("b") == 2));
    songs.release("b", 1);
    std::thread::sleep(Duration::from_millis(300));
    songs.release("b", 2);
    assert!(wait_until(10, || backend.preloaded_video_id().as_deref() == Some("b")));
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn the_next_song_is_prepared_again_after_the_account_changed() {
    let (backend, songs) = stepped(&[], false);
    add_b(&backend);
    assert!(wait_until(10, || backend.preloaded_video_id().as_deref() == Some("b")));
    backend.set_account_mode(ytm_native_audio::config::AccountMode::SignedOut);
    std::thread::sleep(Duration::from_millis(200));
    assert!(wait_until(10, || backend.preloaded_video_id().as_deref() == Some("b")));
    assert!(songs.count("b") <= 2);
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn a_load_that_finishes_during_sleep_stays_silent_until_the_wake() {
    let (backend, songs) = stepped(&[("a", 1)], false);
    assert!(wait_until(10, || songs.count("a") == 1));
    backend.suspend();
    songs.release("a", 1);
    assert!(wait_until(10, || state(&backend) == VideoState::Paused), "{:?}", state(&backend));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(state(&backend), VideoState::Paused);
    assert!(backend.metrics().position_ms < 100);
    backend.resume_after_suspend();
    assert!(wait_until(10, || state(&backend) == VideoState::Playing));
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn a_pause_during_sleep_is_not_undone_by_the_wake() {
    let (backend, _) = stepped(&[], false);
    assert!(wait_until(10, || state(&backend) == VideoState::Playing));
    backend.suspend();
    assert!(wait_until(10, || state(&backend) == VideoState::Paused));
    run(&backend, Command::Pause);
    backend.resume_after_suspend();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(state(&backend), VideoState::Paused);
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn a_bot_check_met_by_a_replaced_playback_thread_still_stops_everything() {
    let (backend, songs) = stepped(&[("a", 2)], true);
    assert!(wait_until(10, || songs.count("a") == 2));
    // The skip waits for the old thread, which is waiting for this answer.
    add_b(&backend);
    run(&backend, Command::Next);
    std::thread::sleep(Duration::from_millis(100));
    songs.release("a", 2);
    assert!(wait_until(10, || backend.stop_message().is_some()), "the bot check was dropped");
    block_on(backend.shutdown()).unwrap();
}

/// Serves `data` up to `cut`; whatever lies beyond waits for `release`.
fn held_server(data: Arc<Vec<u8>>, cut: usize, release: Arc<AtomicBool>) -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/tone.webm", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let (data, release) = (data.clone(), release.clone());
            std::thread::spawn(move || {
                let mut buffer = [0u8; 2048];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_ascii_lowercase();
                let range = request.lines().find_map(|l| l.strip_prefix("range: bytes="));
                let mut ends = range.unwrap_or("0-").trim().split('-');
                let start: usize = ends.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                let end = ends.next().and_then(|v| v.parse().ok()).unwrap_or(data.len() - 1);
                let end = end.min(data.len() - 1);
                let start = start.min(end);
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len(),
                    end + 1 - start
                );
                let _ = stream.write_all(header.as_bytes());
                let open = cut.clamp(start, end + 1);
                let _ = stream.write_all(&data[start..open]);
                let _ = stream.flush();
                if open <= end {
                    wait_until(60, || release.load(Ordering::SeqCst));
                    let _ = stream.write_all(&data[open..=end]);
                }
            });
        }
    });
    url
}

#[test]
fn a_song_whose_bytes_stop_coming_shows_as_waiting_until_they_arrive() {
    let mono = tone(440.0, 0, 20 * RATE);
    let (packets, delay, padding) = packets(&mono);
    let file = Arc::new(webm(&packets, delay, padding));
    let release = Arc::new(AtomicBool::new(false));
    let mut a = served(file.to_vec(), mono.len());
    a.url = held_server(file.clone(), file.len() * 2 / 5, release.clone());
    let b = song(&tone(660.0, 0, RATE));
    let (backend, _, _) = play(a, b, Mode::Off, 2);
    let stalled = |backend: &NativeAudioBackend| {
        let state = backend.state();
        state.stalled && state.track_state == VideoState::Buffering
    };
    assert!(wait_until(25, || stalled(&backend)), "no stall shown: {:?}", backend.state());
    assert!(backend.metrics().position_ms > 0, "stalled before it played");
    let at = backend.metrics().position_ms;
    release.store(true, Ordering::SeqCst);
    assert!(
        wait_until(25, || !backend.state().stalled
            && backend.state().track_state == VideoState::Playing
            && backend.metrics().position_ms > at),
        "did not go on: {:?}",
        backend.state()
    );
    block_on(backend.shutdown()).unwrap();
}

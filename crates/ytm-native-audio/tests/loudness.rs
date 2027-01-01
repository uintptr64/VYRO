//! Loudness normalization at the engine seam: generated Opus WebM tracks,
//! loopback media server, capture sink. No YouTube requests.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rusty_opus::{Application, OpusDecoder, OpusEncoder};
use ytm_api::testing::block_on;
use ytm_core::backend::PlayerBackend;
use ytm_core::command::{Command, NavigateTarget, QueueAddRequest};
use ytm_core::models::VideoState;
use ytm_native_audio::backend::NativeAudioBackend;
use ytm_native_audio::config::{NativeAudioConfig, OutputConfig, PolitenessConfig};
use ytm_native_audio::decode::{DecodedAudio, StreamDecoder};
use ytm_native_audio::error::NativeAudioError;
use ytm_native_audio::http::Http;
use ytm_native_audio::loudness::{LoudnessSetting, boost_gain_db, linear_from_db, measure_samples};
use ytm_native_audio::resolver::{AudioCodec, ResolveRequest, ResolvedStream, StreamResolver};
use ytm_native_audio::sink::Capture;
use ytm_native_audio::source::RangedSource;
use ytm_native_audio::transition::{Mode, TransitionSetting};

const RATE: usize = 48_000;
const PACKET: usize = 960;

fn tone(hz: f32, peak: f32, seconds: f32) -> Vec<f32> {
    let frames = (seconds * RATE as f32) as usize;
    (0..frames)
        .map(|i| peak * (std::f32::consts::TAU * hz * i as f32 / RATE as f32).sin())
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

fn encoder_delay() -> usize {
    static DELAY: OnceLock<usize> = OnceLock::new();
    *DELAY.get_or_init(|| {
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
    })
}

fn packets(mono: &[f32]) -> (Vec<Vec<u8>>, usize, usize) {
    let delay = encoder_delay();
    let total = (mono.len() + delay).div_ceil(PACKET) * PACKET;
    let padding = total - delay - mono.len();
    let mut padded = mono.to_vec();
    padded.resize(total, 0.0);
    (encode(&padded), delay, padding)
}

fn webm_gain(packets: &[Vec<u8>], pre_skip: usize, padding: usize, output_gain_q8: i16) -> Vec<u8> {
    let mut head = b"OpusHead".to_vec();
    head.extend([1, 1]);
    head.extend((pre_skip as u16).to_le_bytes());
    head.extend(48_000u32.to_le_bytes());
    head.extend(output_gain_q8.to_le_bytes());
    head.push(0);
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
    // A block's time is 16 bits of milliseconds within its cluster: a cluster
    // for every 20 s.
    let mut clusters = Vec::new();
    let mut cluster = number(0xE7, 0);
    for (index, packet) in packets.iter().enumerate() {
        if index > 0 && index % 1_000 == 0 {
            let full = std::mem::replace(&mut cluster, number(0xE7, index as u64 * 20));
            clusters.extend(element(0x1F43_B675, &full));
        }
        let mut block = vec![0x81];
        block.extend(((index % 1_000 * 20) as i16).to_be_bytes());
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
    let cues = |cluster_at: u64| {
        let place = [number(0xF7, 1), number(0xF1, cluster_at)].concat();
        let point = [number(0xB3, 0), element(0xB7, &place)].concat();
        element(0x1C53_BB6B, &element(0xBB, &point))
    };
    let cluster_at = (info.len() + tracks.len() + cues(0).len()) as u64;
    clusters.extend(element(0x1F43_B675, &cluster));
    let segment = [info, tracks, cues(cluster_at), clusters].concat();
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

#[derive(Clone)]
struct Song {
    url: String,
    bytes: u64,
    frames: usize,
    decoded: Vec<f32>,
}

fn song(mono: &[f32]) -> Song {
    song_with_gain(mono, 0)
}

fn song_with_gain(mono: &[f32], output_gain_q8: i16) -> Song {
    let (packets, delay, padding) = packets(mono);
    let data = Arc::new(webm_gain(&packets, delay, padding, output_gain_q8));
    let bytes = data.len() as u64;
    let url = serve(data);
    let mut decoder = open(&url, bytes);
    let mut decoded = Vec::new();
    while let DecodedAudio::Pcm(samples) = decoder.decode_next().unwrap() {
        decoded.extend(samples);
    }
    Song { url, bytes, frames: mono.len(), decoded }
}

struct Resolver {
    songs: HashMap<String, Song>,
    live: bool,
}

impl StreamResolver for Resolver {
    fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError> {
        let song = self
            .songs
            .get(&request.video_id)
            .ok_or(NativeAudioError::Unavailable("unknown test song"))?;
        Ok(ResolvedStream {
            video_id: request.video_id.clone(),
            url: song.url.clone(),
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
            is_live: self.live,
            hls: false,
        })
    }
}

fn make_backend(
    songs: &[(&str, Song)],
    live: bool,
    setting: LoudnessSetting,
    capture: &Capture,
) -> NativeAudioBackend {
    let resolver = Arc::new(Resolver {
        songs: songs.iter().map(|(id, song)| ((*id).to_owned(), song.clone())).collect(),
        live,
    });
    let config = NativeAudioConfig {
        output: OutputConfig::TestCapture(capture.clone()),
        allow_insecure_loopback_tests: true,
        politeness: PolitenessConfig::for_tests(),
        loudness: setting,
        ..NativeAudioConfig::default()
    };
    let backend = NativeAudioBackend::with_resolver(config, resolver);
    block_on(backend.start()).unwrap();
    backend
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

fn play(backend: &NativeAudioBackend, id: &str) {
    block_on(backend.execute(Command::Navigate(NavigateTarget::video(id)))).unwrap();
}

fn ended(backend: &NativeAudioBackend) -> bool {
    wait_until(15, || backend.metrics().ended)
}

fn rms(samples: &[f32]) -> f32 {
    (samples.iter().map(|v| v * v).sum::<f32>() / samples.len().max(1) as f32).sqrt()
}

fn ratio(got: &[f32], want: &[f32]) -> f32 {
    rms(got) / rms(want).max(1e-9)
}

fn expected_gain(decoded: &[f32], setting: LoudnessSetting) -> f32 {
    if !setting.enabled {
        return 1.0;
    }
    let measured = measure_samples(decoded, RATE as u32);
    let peak = decoded.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()));
    linear_from_db(boost_gain_db(measured, setting.target_lufs, peak))
}

fn settle(capture: &Capture, at_least: usize) {
    assert!(wait_until(30, || capture.frames() >= at_least), "{} frames", capture.frames());
    let mut last = 0;
    while capture.frames() != last {
        last = capture.frames();
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Plays `a` once to its end, so that its whole measurement is known however
/// slow the machine is, then forgets what was heard. The next [`play`] of it
/// has to wait for `ended` to go back to false first.
fn prime(backend: &NativeAudioBackend, capture: &Capture, frames: usize) {
    play(backend, "a");
    assert!(ended(backend), "did not end: {:?}", backend.last_failure());
    settle(capture, frames);
    capture.clear();
}

fn replay(backend: &NativeAudioBackend) {
    play(backend, "a");
    assert!(wait_until(5, || !backend.metrics().ended));
}

#[test]
fn quiet_tracks_are_boosted_loud_tracks_are_unchanged_and_off_is_unity() {
    let quiet = song(&tone(997.0, 0.05, 1.5));
    let quiet_raw = quiet.decoded.clone();
    let on = LoudnessSetting::default();
    let gain = expected_gain(&quiet_raw, on);
    assert!(gain > 2.0, "quiet track should need a real boost, gain {gain}");

    // Default ON: quiet track is boosted by the measured amount.
    let capture = Capture::default();
    let backend = make_backend(&[("a", quiet.clone())], false, on, &capture);
    prime(&backend, &capture, quiet_raw.len() / 2);
    replay(&backend);
    assert!(ended(&backend), "did not end: {:?}", backend.last_failure());
    let out = capture.samples();
    assert_eq!(out.len(), quiet_raw.len());
    let got = ratio(&out, &quiet_raw);
    assert!((got - gain).abs() < gain * 0.02, "boost {got}, expected {gain}");
    let status = backend.loudness_status();
    assert!(status.enabled && status.complete && status.measured_lufs.is_some());
    assert!((linear_from_db(status.gain_db) - gain).abs() < gain * 0.05, "{status:?}");
    block_on(backend.shutdown()).unwrap();

    // OFF: the same track plays at unity.
    let capture = Capture::default();
    let off = LoudnessSetting::new(false, -14.0);
    let backend = make_backend(&[("a", quiet.clone())], false, off, &capture);
    play(&backend, "a");
    assert!(ended(&backend), "did not end: {:?}", backend.last_failure());
    let out = capture.samples();
    assert_eq!(out.len(), quiet_raw.len());
    let got = ratio(&out, &quiet_raw);
    assert!((got - 1.0).abs() < 0.02, "off gain {got}");
    block_on(backend.shutdown()).unwrap();

    // A track already louder than -14 LUFS is left unchanged (never turned down).
    let loud = song(&tone(997.0, 0.5, 1.5));
    let loud_raw = loud.decoded.clone();
    assert_eq!(expected_gain(&loud_raw, on), 1.0);
    let capture = Capture::default();
    let backend = make_backend(&[("a", loud.clone())], false, on, &capture);
    play(&backend, "a");
    assert!(ended(&backend), "did not end: {:?}", backend.last_failure());
    let out = capture.samples();
    assert_eq!(out.len(), loud_raw.len());
    let got = ratio(&out, &loud_raw);
    assert!((got - 1.0).abs() < 0.02, "loud track gain {got}");
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn opus_head_output_gain_feeds_the_loudness_measurement() {
    let plain = song(&tone(997.0, 0.05, 1.5));
    // -6 dB in the OpusHead Q7.8 output gain field.
    let gained = song_with_gain(&tone(997.0, 0.05, 1.5), -1536);
    let setting = LoudnessSetting::default();
    let plain_gain = expected_gain(&plain.decoded, setting);
    let gained_gain = expected_gain(&gained.decoded, setting);
    // The decoder applies OpusHead gain first, so the normalizer measures the
    // quieter decoded PCM and boosts it more to reach the same target.
    assert!(rms(&gained.decoded) < rms(&plain.decoded) * 0.65, "OpusHead gain not applied");
    assert!(
        gained_gain > plain_gain * 1.4,
        "head gain should feed the measurement: {gained_gain} vs {plain_gain}"
    );

    let capture = Capture::default();
    let backend = make_backend(&[("a", gained.clone())], false, setting, &capture);
    prime(&backend, &capture, gained.decoded.len() / 2);
    replay(&backend);
    assert!(ended(&backend), "did not end: {:?}", backend.last_failure());
    let out = capture.samples();
    assert_eq!(out.len(), gained.decoded.len());
    let got = ratio(&out, &gained.decoded);
    assert!((got - gained_gain).abs() < gained_gain * 0.02, "boost {got}, expected {gained_gain}");
    let status = backend.loudness_status();
    assert!(status.enabled && status.complete && status.measured_lufs.is_some());
    assert!(
        (linear_from_db(status.gain_db) - gained_gain).abs() < gained_gain * 0.05,
        "{status:?}"
    );
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn speed_changes_keep_the_same_normalization_gain() {
    let quiet = song(&tone(997.0, 0.05, 1.2));
    let raw = quiet.decoded.clone();
    let setting = LoudnessSetting::default();
    let gain = expected_gain(&raw, setting);
    for speed in [0.5, 2.0] {
        let capture = Capture::default();
        let backend = make_backend(&[("a", quiet.clone())], false, setting, &capture);
        prime(&backend, &capture, raw.len() / 2);
        backend.set_speed(speed);
        replay(&backend);
        assert!(ended(&backend), "{speed}x did not end: {:?}", backend.last_failure());
        let out = capture.samples();
        let got = ratio(&out, &raw);
        assert!((got - gain).abs() < gain * 0.12, "{speed}x gain {got}, expected {gain}");
        block_on(backend.shutdown()).unwrap();
    }
}

#[test]
fn seek_reuses_the_track_gain() {
    let quiet = song(&tone(997.0, 0.05, 1.2));
    let raw = quiet.decoded.clone();
    let setting = LoudnessSetting::default();
    let gain = expected_gain(&raw, setting);
    let capture = Capture::default();
    let backend = make_backend(&[("a", quiet.clone())], false, setting, &capture);
    prime(&backend, &capture, raw.len() / 2);
    replay(&backend);
    assert!(wait_until(5, || backend.metrics().position_ms > 150));
    block_on(backend.execute(Command::Pause)).unwrap();
    assert!(wait_until(5, || backend.state().track_state == VideoState::Paused));
    capture.clear();
    block_on(backend.execute(Command::SeekTo(0.5))).unwrap();
    assert!(wait_until(5, || {
        let position = backend.metrics().position_ms;
        (400..=650).contains(&position)
    }));
    block_on(backend.execute(Command::Play)).unwrap();
    assert!(ended(&backend), "did not end after seek: {:?}", backend.last_failure());
    let out = capture.samples();
    let start = (0.45 * RATE as f32) as usize * 2;
    let want = &raw[start.min(raw.len())..];
    let got = ratio(&out, want);
    assert!((got - gain).abs() < gain * 0.15, "after seek gain {got}, expected {gain}");
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn gapless_and_crossfade_use_each_tracks_own_gain() {
    let a = song(&tone(997.0, 0.05, 1.5));
    let b = song(&tone(997.0, 0.5, 1.5));
    let setting = LoudnessSetting::default();
    let gain_a = expected_gain(&a.decoded, setting);
    let gain_b = expected_gain(&b.decoded, setting);
    assert!(gain_a > 2.0 && gain_b == 1.0);

    // Gapless: outgoing and incoming each keep their own gain, sample-exact join.
    let capture = Capture::default();
    let backend = make_backend(&[("a", a.clone()), ("b", b.clone())], false, setting, &capture);
    prime(&backend, &capture, a.decoded.len() / 2);
    backend.set_transition(TransitionSetting { mode: Mode::Gapless, seconds: 6 });
    replay(&backend);
    block_on(backend.execute(Command::QueueAdd(QueueAddRequest {
        video_id: "b".to_owned(),
        playlist_id: None,
        index: None,
    })))
    .unwrap();
    assert!(ended(&backend), "gapless did not end: {:?}", backend.last_failure());
    settle(&capture, a.decoded.len() / 2 + b.decoded.len() / 2);
    let out = capture.samples();
    assert_eq!(out.len(), a.decoded.len() + b.decoded.len());
    let got_a = ratio(&out[..a.decoded.len()], &a.decoded);
    let got_b = ratio(&out[a.decoded.len()..], &b.decoded);
    assert!((got_a - gain_a).abs() < gain_a * 0.02, "gapless A {got_a} vs {gain_a}");
    assert!((got_b - gain_b).abs() < 0.02, "gapless B {got_b} vs {gain_b}");
    block_on(backend.shutdown()).unwrap();

    // Crossfade: first track boosted, second unchanged, no clipping at the join.
    let capture = Capture::default();
    let backend = make_backend(&[("a", a.clone()), ("b", b.clone())], false, setting, &capture);
    prime(&backend, &capture, a.decoded.len() / 2);
    backend.set_transition(TransitionSetting { mode: Mode::Crossfade, seconds: 1 });
    replay(&backend);
    block_on(backend.execute(Command::QueueAdd(QueueAddRequest {
        video_id: "b".to_owned(),
        playlist_id: None,
        index: None,
    })))
    .unwrap();
    assert!(ended(&backend), "crossfade did not end: {:?}", backend.last_failure());
    settle(&capture, (a.decoded.len() + b.decoded.len()) / 2 - RATE);
    let out = capture.samples();
    let head = RATE / 2 * 2;
    let tail = RATE / 2 * 2;
    let got_head = ratio(&out[..head], &a.decoded[..head]);
    let got_tail = ratio(&out[out.len() - tail..], &b.decoded[b.decoded.len() - tail..]);
    assert!((got_head - gain_a).abs() < gain_a * 0.05, "crossfade A {got_head} vs {gain_a}");
    assert!((got_tail - gain_b).abs() < 0.05, "crossfade B {got_tail} vs {gain_b}");
    let peak = out.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()));
    assert!(peak <= 1.0, "crossfade clipped: {peak}");
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn live_streams_are_measured_but_never_boosted() {
    let quiet = song(&tone(997.0, 0.05, 1.5));
    let capture = Capture::default();
    let backend = make_backend(&[("a", quiet.clone())], true, LoudnessSetting::default(), &capture);
    play(&backend, "a");
    assert!(ended(&backend), "live did not end: {:?}", backend.last_failure());
    // A stream without an end has no known peak, so no gain can be safe.
    assert_eq!(capture.samples(), quiet.decoded);
    let status = backend.loudness_status();
    assert!(status.live && !status.complete && status.gain_db == 0.0, "{status:?}");
    assert!(status.measured_lufs.is_some());
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn normalization_off_at_full_volume_is_bit_identical_down_to_the_bass() {
    let mono: Vec<f32> = [(25.0, 0.3), (50.0, 0.3), (997.0, 0.3)]
        .iter()
        .map(|&(hz, peak)| tone(hz, peak, 1.5))
        .reduce(|sum, next| sum.iter().zip(next).map(|(a, b)| a + b).collect())
        .unwrap();
    let bass = song(&mono);
    let capture = Capture::default();
    let off = LoudnessSetting::new(false, -14.0);
    let backend = make_backend(&[("a", bass.clone())], false, off, &capture);
    play(&backend, "a");
    assert!(ended(&backend), "did not end: {:?}", backend.last_failure());
    let out = capture.samples();
    assert_eq!(out.len(), bass.decoded.len());
    // Every bit: so no level change and no phase shift at any frequency.
    let differing =
        out.iter().zip(&bass.decoded).filter(|(a, b)| a.to_bits() != b.to_bits()).count();
    assert_eq!(differing, 0);
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn first_sound_latency_stays_prompt_with_normalization() {
    let quiet = song(&tone(997.0, 0.05, 2.0));
    let capture = Capture::default();
    let backend = make_backend(&[("a", quiet)], false, LoudnessSetting::default(), &capture);
    play(&backend, "a");
    assert!(wait_until(5, || backend.metrics().first_sound_ms.is_some()));
    let first = backend.metrics().first_sound_ms.unwrap_or(u64::MAX);
    assert!(first < 1500, "first sound took {first} ms");
    assert!(ended(&backend));
    block_on(backend.shutdown()).unwrap();
}

/// The owner's report on 0.8.2: a song whose quiet opening started loud and
/// dropped while that same opening was still playing, because the meter runs
/// seconds ahead of what is heard. Runs in real time for 40 s per mode.
#[test]
fn a_loud_section_ahead_does_not_change_the_level_of_what_is_heard() {
    let mut mono = tone(997.0, 0.0708, 30.0);
    mono.extend(tone(997.0, 0.1585, 30.0));
    let song = song(&mono);
    let mut moved = Vec::new();
    for (name, mode) in [("gapless", Mode::Gapless), ("off", Mode::Off)] {
        let capture = Capture::device(48_000, 960);
        let setting = LoudnessSetting::new(true, -10.0);
        let backend = make_backend(&[("a", song.clone())], false, setting, &capture);
        backend.set_transition(TransitionSetting { mode, seconds: 6 });
        play(&backend, "a");
        assert!(wait_until(90, || capture.frames() >= 40 * RATE));
        let out = capture.samples();
        block_on(backend.shutdown()).unwrap();
        let first =
            |s: &[f32]| s.as_chunks::<2>().0.iter().position(|f| f[0].abs() > 0.001).unwrap();
        let (a, b) = (first(&out), first(&song.decoded));
        let gains: Vec<f32> = out[a * 2..]
            .as_chunks::<9_600>()
            .0
            .iter()
            .zip(song.decoded[b * 2..].as_chunks::<9_600>().0)
            .take(390)
            .map(|(o, d)| 20.0 * ratio(o, d).log10())
            .collect();
        // The first window holds the 15 ms fade in.
        let start = gains[1];
        let at = gains.iter().skip(1).position(|g| (g - start).abs() > 0.2);
        let at = at.map(|index| (index + 1) as f32 / 10.0);
        println!(
            "HEARD transitions {name}: gain at start {start:+.2} dB, first change at {at:?} s, \
             at 20 s {:+.2} dB, at 29 s {:+.2} dB, at 35 s {:+.2} dB",
            gains[200], gains[290], gains[350]
        );
        moved.extend(at.map(|at| (name, at)));
    }
    assert!(moved.is_empty(), "the level moved during the song: {moved:?}");
}

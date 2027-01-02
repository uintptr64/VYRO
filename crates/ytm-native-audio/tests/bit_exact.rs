//! Nothing changes the level: at 1x and 100% volume the output is the decoded
//! song, sample for sample. Generated Opus WebM tracks, loopback media server,
//! capture sink. No YouTube requests.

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

fn webm(packets: &[Vec<u8>], pre_skip: usize, padding: usize) -> Vec<u8> {
    let mut head = b"OpusHead".to_vec();
    head.extend([1, 1]);
    head.extend((pre_skip as u16).to_le_bytes());
    head.extend(48_000u32.to_le_bytes());
    head.extend(0i16.to_le_bytes());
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
    let (packets, delay, padding) = packets(mono);
    let data = Arc::new(webm(&packets, delay, padding));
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

fn make_backend(songs: &[(&str, Song)], live: bool, capture: &Capture) -> NativeAudioBackend {
    let resolver = Arc::new(Resolver {
        songs: songs.iter().map(|(id, song)| ((*id).to_owned(), song.clone())).collect(),
        live,
    });
    let config = NativeAudioConfig {
        output: OutputConfig::TestCapture(capture.clone()),
        allow_insecure_loopback_tests: true,
        politeness: PolitenessConfig::for_tests(),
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

/// Several tones from the deep bass up, so a level or phase change at any
/// frequency shows.
fn mix_of(tones: &[(f32, f32)], seconds: f32) -> Vec<f32> {
    tones
        .iter()
        .map(|&(hz, peak)| tone(hz, peak, seconds))
        .reduce(|sum, next| sum.iter().zip(next).map(|(a, b)| a + b).collect())
        .unwrap()
}

#[track_caller]
fn assert_same_bits(got: &[f32], want: &[f32]) {
    assert_eq!(got.len(), want.len(), "length");
    let first = got.iter().zip(want).position(|(a, b)| a.to_bits() != b.to_bits());
    assert_eq!(first, None, "first differing sample");
}

/// Waits for the capture to hold `at_least` frames and to stop growing.
fn settle(capture: &Capture, at_least: usize) {
    assert!(wait_until(30, || capture.frames() >= at_least), "{} frames", capture.frames());
    let mut last = 0;
    while capture.frames() != last {
        last = capture.frames();
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[test]
fn a_song_is_played_bit_for_bit_down_to_the_bass() {
    let bass = song(&mix_of(&[(25.0, 0.3), (50.0, 0.3), (997.0, 0.3)], 1.5));
    for live in [false, true] {
        let capture = Capture::default();
        let backend = make_backend(&[("a", bass.clone())], live, &capture);
        play(&backend, "a");
        assert!(ended(&backend), "did not end: {:?}", backend.last_failure());
        assert_same_bits(&capture.samples(), &bass.decoded);
        block_on(backend.shutdown()).unwrap();
    }
}

#[test]
fn a_gapless_join_is_both_songs_bit_for_bit() {
    // One quiet and one near full scale: neither is moved towards the other.
    let a = song(&mix_of(&[(50.0, 0.02), (997.0, 0.03)], 1.5));
    let b = song(&mix_of(&[(50.0, 0.45), (997.0, 0.45)], 1.5));
    let capture = Capture::default();
    let backend = make_backend(&[("a", a.clone()), ("b", b.clone())], false, &capture);
    backend.set_transition(TransitionSetting { mode: Mode::Gapless, seconds: 6 });
    play(&backend, "a");
    block_on(backend.execute(Command::QueueAdd(QueueAddRequest {
        video_id: "b".to_owned(),
        playlist_id: None,
        index: None,
    })))
    .unwrap();
    assert!(ended(&backend), "did not end: {:?}", backend.last_failure());
    settle(&capture, (a.decoded.len() + b.decoded.len()) / 2);
    assert_same_bits(&capture.samples(), &[a.decoded.clone(), b.decoded.clone()].concat());
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn after_a_seek_the_song_is_still_bit_for_bit() {
    let song = song(&mix_of(&[(50.0, 0.2), (997.0, 0.2)], 3.0));
    let capture = Capture::default();
    let backend = make_backend(&[("a", song.clone())], false, &capture);
    play(&backend, "a");
    assert!(wait_until(5, || backend.metrics().position_ms > 150));
    block_on(backend.execute(Command::Pause)).unwrap();
    assert!(wait_until(5, || backend.state().track_state == VideoState::Paused));
    capture.clear();
    block_on(backend.execute(Command::SeekTo(1.5))).unwrap();
    assert!(wait_until(5, || (1_400..=1_650).contains(&backend.metrics().position_ms)));
    block_on(backend.execute(Command::Play)).unwrap();
    assert!(ended(&backend), "did not end after seek: {:?}", backend.last_failure());

    // What a decoder gives from the same place.
    let mut decoder = open(&song.url, song.bytes);
    decoder.seek(1.5).unwrap();
    let mut want = Vec::new();
    while let DecodedAudio::Pcm(samples) = decoder.decode_next().unwrap() {
        want.extend(samples);
    }
    assert_same_bits(&capture.samples(), &want);
    block_on(backend.shutdown()).unwrap();
}

#[test]
fn first_sound_comes_promptly() {
    let short = song(&tone(997.0, 0.05, 2.0));
    let capture = Capture::default();
    let backend = make_backend(&[("a", short)], false, &capture);
    play(&backend, "a");
    assert!(wait_until(5, || backend.metrics().first_sound_ms.is_some()));
    let first = backend.metrics().first_sound_ms.unwrap_or(u64::MAX);
    assert!(first < 1500, "first sound took {first} ms");
    assert!(ended(&backend));
    block_on(backend.shutdown()).unwrap();
}

/// The decoder does not cut peaks above full scale: volume control gets them
/// whole. No gain, normalisation or limiter is involved.
#[test]
fn a_loud_song_keeps_its_peaks_above_full_scale() {
    let mut decoder = OpusDecoder::new(48_000, 1).unwrap();
    let mut peak = 0.0f32;
    for packet in encode(&tone(440.0, 1.4, 1.0)) {
        let mut pcm = vec![0.0f32; 5_760];
        let frames = decoder.decode(&packet, 5_760, &mut pcm).unwrap();
        peak = pcm[..frames].iter().fold(peak, |peak, s| peak.max(s.abs()));
    }
    assert!((1.2..1.6).contains(&peak), "{peak}");
}

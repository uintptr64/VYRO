//! Hours-long media, made here: a WebM with cues and a fragmented MP4 with a
//! segment index, served in ranges from loopback. Silence but for short
//! markers, padded so that the files have the shape of real ones.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusty_opus::{Application, OpusEncoder};
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use ytm_api::testing::block_on;
use ytm_core::backend::PlayerBackend;
use ytm_core::command::{Command, NavigateTarget};
use ytm_core::models::VideoState;
use ytm_native_audio::backend::NativeAudioBackend;
use ytm_native_audio::config::{NativeAudioConfig, OutputConfig, PolitenessConfig};
use ytm_native_audio::decode::{DecodedAudio, StreamDecoder};
use ytm_native_audio::error::NativeAudioError;
use ytm_native_audio::http::Http;
use ytm_native_audio::resolver::{AudioCodec, ResolveRequest, ResolvedStream, StreamResolver};
use ytm_native_audio::source::RangedSource;

const SECONDS: usize = 3 * 3600;
/// Where the markers sound.
const MARKS: [usize; 3] = [100, 5_000, 10_000];
const WEBM: &str = "audio/webm";
const MP4: &str = "audio/mp4";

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

/// Clusters of ten seconds with a cue each, `padding` bytes of void in each.
fn long_webm(seconds: usize, padding: usize) -> Vec<u8> {
    let mut encoder = OpusEncoder::new(48_000, 1, Application::Audio).unwrap();
    let mut encode = |frame: &[f32]| {
        let mut out = vec![0u8; 4_000];
        let size = encoder.encode(frame, 960, &mut out).unwrap();
        out.truncate(size);
        out
    };
    let silence = encode(&[0.0; 960]);
    let tone: Vec<Vec<u8>> = (0..50)
        .map(|n| {
            let frame: Vec<f32> = (n * 960..(n + 1) * 960)
                .map(|i| 0.8 * (std::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin())
                .collect();
            encode(&frame)
        })
        .collect();
    let mut head = b"OpusHead".to_vec();
    head.extend([1, 1, 0, 0]);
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
    let void = element(0xEC, &vec![0u8; padding]);
    let clusters: Vec<Vec<u8>> = (0..seconds / 10)
        .map(|n| {
            let mut cluster = number(0xE7, n as u64 * 10_000);
            for index in 0..500 {
                let second = n * 10 + index / 50;
                let packet = if MARKS.contains(&second) { &tone[index % 50] } else { &silence };
                let mut block = vec![0x81];
                block.extend(((index * 20) as i16).to_be_bytes());
                block.push(0x80);
                block.extend(packet);
                cluster.extend(element(0xA3, &block));
            }
            cluster.extend(&void);
            element(0x1F43_B675, &cluster)
        })
        .collect();
    let info = element(0x1549_A966, &number(0x2A_D7B1, 1_000_000));
    let tracks = element(0x1654_AE6B, &element(0xAE, &entry));
    // Every number is eight bytes: the cues' length is the same either way.
    let cues = |first: u64| {
        let mut at = first;
        let points: Vec<u8> = clusters
            .iter()
            .enumerate()
            .flat_map(|(n, cluster)| {
                let place = [number(0xF7, 1), number(0xF1, at)].concat();
                at += cluster.len() as u64;
                let point = [number(0xB3, n as u64 * 10_000), element(0xB7, &place)].concat();
                element(0xBB, &point)
            })
            .collect();
        element(0x1C53_BB6B, &points)
    };
    let first = (info.len() + tracks.len() + cues(0).len()) as u64;
    let segment = [info, tracks, cues(first), clusters.concat()].concat();
    let header = element(0x1A45_DFA3, &element(0x4282, b"webm"));
    [header, element(0x1853_8067, &segment)].concat()
}

fn atom(kind: &str, body: &[u8]) -> Vec<u8> {
    let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    out.extend(kind.as_bytes());
    out.extend(body);
    out
}

fn words(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|value| value.to_be_bytes()).collect()
}

/// The AAC packets of the short tone file, and what describes them.
fn aac_tone() -> (Vec<Vec<u8>>, Vec<u8>, u32, u16) {
    let data = std::io::Cursor::new(include_bytes!("fixtures/tone_1s.m4a").to_vec());
    let mss = MediaSourceStream::new(Box::new(data), MediaSourceStreamOptions::default());
    let mut format = symphonia::default::get_probe()
        .format(&Hint::new(), mss, &FormatOptions::default(), &MetadataOptions::default())
        .unwrap()
        .format;
    let params = format.tracks()[0].codec_params.clone();
    let mut packets = Vec::new();
    while let Ok(packet) = format.next_packet() {
        packets.push(packet.data.to_vec());
    }
    let config = params.extra_data.unwrap().to_vec();
    // What the AAC data itself says; the sample entry may claim two.
    let channels = u16::from((config[1] >> 3) & 0x0f);
    (packets, config, params.sample_rate.unwrap(), channels)
}

/// A fragmented MP4 with a `sidx`, in fragments of about ten seconds with
/// `padding` unused bytes in each.
fn long_mp4(seconds: usize, padding: usize) -> Vec<u8> {
    let (tone, config, rate, channels) = aac_tone();
    // One element with no spectral bands, then the end marker.
    let silence: &[u8] =
        if channels == 1 { &[0, 0, 0, 0x07] } else { &[0x20, 0, 0, 0, 0, 0, 0x0e] };
    let descriptor = |tag: u8, body: &[u8]| [&[tag, body.len() as u8][..], body].concat();
    let decoder = [&[0x40, 0x15, 0, 0, 0][..], &words(&[0, 0]), &descriptor(5, &config)].concat();
    let stream = [&[0, 1, 0][..], &descriptor(4, &decoder), &descriptor(6, &[2])].concat();
    let esds = atom("esds", &[words(&[0]), descriptor(3, &stream)].concat());
    let mut entry = vec![0, 0, 0, 0, 0, 0, 0, 1];
    entry.extend([0u8; 8]);
    entry.extend(channels.to_be_bytes());
    entry.extend(16u16.to_be_bytes());
    entry.extend(words(&[0, rate << 16]));
    entry.extend(esds);
    let stbl = [
        atom("stsd", &[words(&[0, 1]), atom("mp4a", &entry)].concat()),
        atom("stts", &words(&[0, 0])),
        atom("stsc", &words(&[0, 0])),
        atom("stsz", &words(&[0, 0, 0])),
        atom("stco", &words(&[0, 0])),
    ]
    .concat();
    let dref = atom("dref", &[words(&[0, 1]), atom("url ", &words(&[1]))].concat());
    let minf = [atom("smhd", &[0; 8]), atom("dinf", &dref), atom("stbl", &stbl)].concat();
    let mdia = [
        atom("mdhd", &words(&[0, 0, 0, rate, 0, 0x55c4_0000])),
        atom("hdlr", &[&words(&[0, 0])[..], b"soun", &[0; 13]].concat()),
        atom("minf", &minf),
    ]
    .concat();
    let matrix = words(&[0x1_0000, 0, 0, 0, 0x1_0000, 0, 0, 0, 0x4000_0000]);
    let tkhd = [words(&[7, 0, 0, 1, 0, 0, 0, 0, 0, 0x0100_0000]), matrix.clone(), words(&[0, 0])];
    let mvhd = [
        words(&[0, 0, 0, 1000, 0, 0x1_0000, 0x0100_0000, 0, 0]),
        matrix,
        words(&[0; 6]),
        words(&[2]),
    ];
    let trak = [atom("tkhd", &tkhd.concat()), atom("mdia", &mdia)].concat();
    let moov = [
        atom("mvhd", &mvhd.concat()),
        atom("trak", &trak),
        atom("mvex", &atom("trex", &words(&[0, 1, 1, 1024, 0, 0]))),
    ]
    .concat();
    let per = (10 * rate as usize).div_ceil(1024);
    let total = seconds * rate as usize / 1024;
    let marks: Vec<usize> = MARKS.iter().map(|&mark| mark * rate as usize / 1024).collect();
    let fragments: Vec<(Vec<u8>, u32)> = (0..total.div_ceil(per))
        .map(|n| {
            let first = n * per;
            let samples: Vec<&[u8]> = (first..total.min(first + per))
                .map(|index| {
                    marks
                        .iter()
                        .find(|&&mark| (mark..mark + tone.len()).contains(&index))
                        .map_or(silence, |&mark| &tone[index - mark][..])
                })
                .collect();
            let moof = |offset: u32| {
                let mut run = words(&[0x201, samples.len() as u32, offset]);
                run.extend(samples.iter().flat_map(|s| (s.len() as u32).to_be_bytes()));
                let traf = [
                    atom("tfhd", &words(&[0x02_0000, 1])),
                    atom("tfdt", &words(&[0, (first * 1024) as u32])),
                    atom("trun", &run),
                ]
                .concat();
                let mfhd = atom("mfhd", &words(&[0, n as u32 + 1]));
                atom("moof", &[mfhd, atom("traf", &traf)].concat())
            };
            let offset = moof(0).len() as u32 + 8;
            let mut data = samples.concat();
            data.resize(data.len() + padding, 0);
            ([moof(offset), atom("mdat", &data)].concat(), samples.len() as u32 * 1024)
        })
        .collect();
    let mut sidx = words(&[0, 1, rate, 0, 0, fragments.len() as u32]);
    for (fragment, duration) in &fragments {
        sidx.extend(words(&[fragment.len() as u32, *duration, 0x9000_0000]));
    }
    let mut file = atom("ftyp", b"dash\0\0\0\0iso6mp41");
    file.extend(atom("moov", &moov));
    file.extend(atom("sidx", &sidx));
    for (fragment, _) in fragments {
        file.extend(fragment);
    }
    file
}

#[derive(Default)]
struct Served {
    requests: AtomicUsize,
    bytes: AtomicUsize,
    /// Addresses of an earlier generation are refused.
    generation: AtomicUsize,
}

fn serve(data: Vec<u8>) -> (String, Arc<Served>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/media", listener.local_addr().unwrap());
    let served: Arc<Served> = Arc::default();
    let count = Arc::clone(&served);
    let data = Arc::new(data);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let (data, count) = (Arc::clone(&data), Arc::clone(&count));
            std::thread::spawn(move || {
                let mut buffer = [0u8; 2048];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_ascii_lowercase();
                let generation: usize = request
                    .split_once("?g=")
                    .and_then(|(_, rest)| rest.split_whitespace().next()?.parse().ok())
                    .unwrap_or(0);
                if generation < count.generation.load(Ordering::SeqCst) {
                    let _ = stream.write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    return;
                }
                let range = request.lines().find_map(|l| l.strip_prefix("range: bytes="));
                let Some((from, last)) = range.and_then(|r| r.trim().split_once('-')) else {
                    return;
                };
                let from: usize = from.parse().unwrap();
                let last = last.parse().unwrap_or(usize::MAX).min(data.len() - 1);
                count.requests.fetch_add(1, Ordering::SeqCst);
                count.bytes.fetch_add(last + 1 - from, Ordering::SeqCst);
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{last}/{}\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len(),
                    last + 1 - from
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&data[from..=last]);
            });
        }
    });
    (url, served)
}

/// Seconds after the seek target at which the first marker sounds.
fn marker(decoder: &mut StreamDecoder) -> f64 {
    let mut frames = 0usize;
    while frames < 6 * 48_000 {
        let DecodedAudio::Pcm(samples) = decoder.decode_next().unwrap() else { break };
        if let Some(at) = samples.chunks(2).position(|frame| frame[0].abs() > 0.05) {
            return (frames + at) as f64 / 48_000.0;
        }
        frames += samples.len() / 2;
    }
    f64::NAN
}

fn seeks_across_hours(file: Vec<u8>, mime: &str) {
    let size = file.len();
    let (url, served) = serve(file);
    let began = Instant::now();
    let (source, failure, stats) = RangedSource::new(
        Http::new(Duration::from_secs(5), 1 << 20),
        url,
        "test".to_owned(),
        Some(size as u64),
        Arc::new(AtomicBool::new(false)),
    );
    let mut decoder = StreamDecoder::open(source, failure, stats, Some(mime)).unwrap();
    assert!(matches!(decoder.decode_next().unwrap(), DecodedAudio::Pcm(_)));
    let opened = (served.requests.load(Ordering::SeqCst), served.bytes.load(Ordering::SeqCst));
    println!("{mime}: {size} bytes; open: {opened:?} in {:?}", began.elapsed());
    assert!(opened.0 <= 2 && opened.1 <= 3 << 20, "{opened:?}");
    // Far ahead, back to near the start, ahead again.
    for mark in [10_000, 100, 5_000] {
        let before = (served.requests.load(Ordering::SeqCst), served.bytes.load(Ordering::SeqCst));
        let began = Instant::now();
        let target = mark as f64 - 2.0;
        let at = decoder.seek(target).unwrap();
        let heard = marker(&mut decoder);
        let requests = served.requests.load(Ordering::SeqCst) - before.0;
        let bytes = served.bytes.load(Ordering::SeqCst) - before.1;
        println!("  seek {target}: {requests} ranges, {bytes} bytes, {:?}", began.elapsed());
        assert!((at - target).abs() < 0.1, "{at}");
        assert!((heard - 2.0).abs() < 0.1, "marker {heard} s after {target}");
        assert!(requests <= 4 && bytes <= 4 << 20, "{requests} ranges, {bytes} bytes");
    }
}

#[test]
fn a_three_hour_webm_seeks_by_its_cues() {
    seeks_across_hours(long_webm(SECONDS, 40 * 1024), WEBM);
}

#[test]
fn a_three_hour_fragmented_mp4_seeks_by_its_segment_index() {
    seeks_across_hours(long_mp4(SECONDS, 40 * 1024), MP4);
}

struct Episode {
    url: String,
    bytes: u64,
    served: Arc<Served>,
    resolves: AtomicUsize,
    positions: Mutex<Vec<String>>,
}

impl StreamResolver for Episode {
    fn resolve(&self, request: &ResolveRequest) -> Result<ResolvedStream, NativeAudioError> {
        self.resolves.fetch_add(1, Ordering::SeqCst);
        self.positions.lock().unwrap().push(request.video_id.clone());
        let generation = self.served.generation.load(Ordering::SeqCst);
        Ok(ResolvedStream {
            video_id: request.video_id.clone(),
            url: format!("{}?g={generation}", self.url),
            itag: 251,
            mime_type: WEBM.to_owned(),
            codec: AudioCodec::Opus,
            bitrate_bps: None,
            content_length: Some(self.bytes),
            duration_ms: Some(SECONDS as u64 * 1000),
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

fn wait_until(done: impl Fn() -> bool) -> bool {
    let until = Instant::now() + Duration::from_secs(20);
    while !done() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    done()
}

#[test]
fn a_long_episode_shows_hours_and_goes_on_from_its_place_on_a_fresh_address() {
    let file = long_webm(SECONDS, 40 * 1024);
    let bytes = file.len() as u64;
    let (url, served) = serve(file);
    let episode = Arc::new(Episode {
        url,
        bytes,
        served: Arc::clone(&served),
        resolves: AtomicUsize::new(0),
        positions: Mutex::default(),
    });
    let config = NativeAudioConfig {
        output: OutputConfig::Null,
        allow_insecure_loopback_tests: true,
        politeness: PolitenessConfig::for_tests(),
        ..Default::default()
    };
    let backend = NativeAudioBackend::with_resolver(config, episode.clone());
    block_on(backend.start()).unwrap();
    block_on(backend.execute(Command::Navigate(NavigateTarget::video("episode")))).unwrap();
    let position = || backend.metrics().position_ms;
    assert!(wait_until(|| position() > 300));
    assert_eq!(backend.state().track.map(|track| track.duration_seconds), Some(10_800));
    block_on(backend.execute(Command::SeekTo(4_000.0))).unwrap();
    assert!(wait_until(|| position() > 4_000_500));
    block_on(backend.execute(Command::Pause)).unwrap();
    assert!(wait_until(|| backend.state().track_state == VideoState::Paused));
    // The pause was long: the address is no longer accepted.
    served.generation.store(1, Ordering::SeqCst);
    // Into a part not yet downloaded, so that it has to be asked for at once.
    block_on(backend.execute(Command::SeekTo(7_500.0))).unwrap();
    block_on(backend.execute(Command::Play)).unwrap();
    assert!(wait_until(|| position() > 7_501_000), "at {}", position());
    assert!(position() < 7_520_000, "at {}", position());
    assert_eq!(episode.resolves.load(Ordering::SeqCst), 2, "one fresh address");
    assert!((backend.state().video_progress - position() as f64 / 1000.0).abs() < 2.0);
    block_on(backend.shutdown()).unwrap();
}

//! Bass/low-frequency regression tests through the real decode and output
//! chain: Opus stereo/mono/surround, OpusHead gain and channel metadata, AAC
//! 44.1 kHz resampling, and the engine-to-capture path.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use rusty_opus::multistream::{ChannelLayout, OpusMSEncoder};
use rusty_opus::{Application, OpusEncoder};
use ytm_core::command::{Command, NavigateTarget};
use ytm_native_audio::NativeAudioEngine;
use ytm_native_audio::config::{NativeAudioConfig, OutputConfig, PolitenessConfig};
use ytm_native_audio::decode::{DecodedAudio, StreamDecoder};
use ytm_native_audio::http::Http;
use ytm_native_audio::resolver::{AudioCodec, ResolvedStream, StaticResolver};
use ytm_native_audio::sink::{Capture, DeviceFormat};
use ytm_native_audio::source::RangedSource;

const RATE: usize = 48_000;
const PACKET: usize = 960;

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

/// Opus-encode interleaved `channels`-channel PCM in 20 ms packets. `family` is
/// the OpusHead mapping family; family 1 uses Vorbis channel order.
fn encode_opus(channels: usize, family: u8, pcm: &[f32]) -> Vec<Vec<u8>> {
    let frames = pcm.len() / channels;
    let packets = frames.div_ceil(PACKET);
    let mut out = Vec::with_capacity(packets);
    if channels <= 2 && family == 0 {
        let mut encoder = OpusEncoder::new(RATE as i32, channels, Application::Audio).unwrap();
        encoder.bitrate_bps = 160_000;
        for index in 0..packets {
            let mut chunk = vec![0.0f32; PACKET * channels];
            let from = index * PACKET;
            let take = frames.saturating_sub(from).min(PACKET);
            chunk[..take * channels]
                .copy_from_slice(&pcm[from * channels..(from + take) * channels]);
            let mut buffer = vec![0u8; 4_000];
            let size = encoder.encode(&chunk, PACKET, &mut buffer).unwrap();
            buffer.truncate(size);
            out.push(buffer);
        }
    } else {
        let mut encoder =
            OpusMSEncoder::new(RATE as i32, channels, i32::from(family), Application::Audio)
                .unwrap();
        encoder.set_bitrate(160_000 * channels as i32 / 2);
        for index in 0..packets {
            let mut chunk = vec![0.0f32; PACKET * channels];
            let from = index * PACKET;
            let take = frames.saturating_sub(from).min(PACKET);
            chunk[..take * channels]
                .copy_from_slice(&pcm[from * channels..(from + take) * channels]);
            out.push(encoder.encode(&chunk, PACKET).unwrap());
        }
    }
    out
}

fn opus_head(
    channels: u8,
    pre_skip: u16,
    gain_q8: i16,
    family: u8,
    layout: Option<&ChannelLayout>,
) -> Vec<u8> {
    let mut head = b"OpusHead".to_vec();
    head.extend([1, channels]);
    head.extend(pre_skip.to_le_bytes());
    head.extend((RATE as u32).to_le_bytes());
    head.extend(gain_q8.to_le_bytes());
    head.push(family);
    if family != 0 {
        let layout = layout.expect("layout for non-zero mapping family");
        head.push(layout.nb_streams as u8);
        head.push(layout.nb_coupled_streams as u8);
        head.extend(&layout.mapping);
    }
    head
}

/// A WebM of Opus `packets`. `container_channels` is what the Matroska track
/// says (which can differ from OpusHead in a bad mux).
fn webm(packets: &[Vec<u8>], head: &[u8], container_channels: u64) -> Vec<u8> {
    let audio =
        [element(0xB5, &(RATE as f64).to_be_bytes()), number(0x9F, container_channels)].concat();
    let entry = [
        number(0xD7, 1),
        number(0x73C5, 1),
        number(0x83, 2),
        element(0x86, b"A_OPUS"),
        element(0x63A2, head),
        element(0xE1, &audio),
    ]
    .concat();
    let mut cluster = number(0xE7, 0);
    for (index, packet) in packets.iter().enumerate() {
        let mut block = vec![0x81];
        block.extend(((index * 20) as i16).to_be_bytes());
        block.push(0x80);
        block.extend(packet);
        cluster.extend(element(0xA3, &block));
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
    let segment = [info, tracks, cues(cluster_at), element(0x1F43_B675, &cluster)].concat();
    [header, element(0x1853_8067, &segment)].concat()
}

fn serve(data: Vec<u8>) -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/tone.webm", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buffer = [0u8; 4096];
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
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                data.len() - 1,
                data.len() - start
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&data[start..]);
        }
    });
    url
}

fn decode(data: Vec<u8>, mime: &str, output_rate: u32) -> Vec<f32> {
    let length = data.len() as u64;
    let url = serve(data);
    let (source, failure, stats) = RangedSource::new(
        Http::new(Duration::from_secs(5), 1 << 20),
        url,
        "test".to_owned(),
        Some(length),
        Arc::new(AtomicBool::new(false)),
    );
    let mut decoder = StreamDecoder::open(source, failure, stats, Some(mime)).unwrap();
    decoder.set_output_rate(output_rate);
    let mut all = Vec::new();
    loop {
        match decoder.decode_next().unwrap() {
            DecodedAudio::Pcm(samples) => all.extend(samples),
            DecodedAudio::EndOfStream => return all,
        }
    }
}

/// Amplitude of `hz` in the left and right channels, skipping the edges.
fn amplitudes(samples: &[f32], rate: u32, hz: f32) -> (f64, f64) {
    let edge = (rate as usize / 4).min(samples.len() / 4);
    let frames = samples.len() / 2;
    let start = edge.min(frames / 2);
    let end = frames.saturating_sub(edge);
    let amp = |channel: usize| {
        let (mut re, mut im) = (0.0f64, 0.0f64);
        for frame in start..end {
            let value = f64::from(samples[frame * 2 + channel]);
            let angle = 2.0 * std::f64::consts::PI * f64::from(hz) * (frame - start) as f64
                / f64::from(rate);
            re += value * angle.cos();
            im += value * angle.sin();
        }
        2.0 * (re * re + im * im).sqrt() / (end - start).max(1) as f64
    };
    (amp(0), amp(1))
}

fn stereo_tone(left_hz: f32, right_hz: f32, seconds: f32) -> Vec<f32> {
    let frames = (seconds * RATE as f32) as usize;
    (0..frames)
        .flat_map(|i| {
            let t = i as f32 / RATE as f32;
            let left = 0.5 * (std::f32::consts::TAU * left_hz * t).sin();
            let right = 0.5 * (std::f32::consts::TAU * right_hz * t).sin();
            [left, right]
        })
        .collect()
}

fn assert_near(got: f64, want: f64, tolerance: f64, what: &str) {
    assert!((got - want).abs() <= tolerance, "{what}: got {got:.4}, want {want:.4}");
}

#[test]
fn opus_stereo_keeps_bass_and_trusts_opus_head_channels() {
    let pcm = stereo_tone(60.0, 440.0, 1.2);
    let packets = encode_opus(2, 0, &pcm);
    // A bad mux says one channel in Matroska, while OpusHead correctly says 2.
    let file = webm(&packets, &opus_head(2, 0, 0, 0, None), 1);
    let decoded = decode(file, "audio/webm", 48_000);
    let (l60, r60) = amplitudes(&decoded, 48_000, 60.0);
    let (l440, r440) = amplitudes(&decoded, 48_000, 440.0);
    assert_near(l60, 0.5, 0.03, "left 60 Hz");
    assert_near(r440, 0.5, 0.03, "right 440 Hz");
    assert!(r60 < 0.03, "right 60 Hz leaked: {r60}");
    assert!(l440 < 0.03, "left 440 Hz leaked: {l440}");
}

#[test]
fn opus_head_output_gain_is_applied() {
    let pcm = stereo_tone(60.0, 60.0, 1.2);
    let packets = encode_opus(2, 0, &pcm);
    // -6 dB in RFC 7845 Q7.8 dB.
    let file = webm(&packets, &opus_head(2, 0, -1536, 0, None), 2);
    let decoded = decode(file, "audio/webm", 48_000);
    let (l60, r60) = amplitudes(&decoded, 48_000, 60.0);
    assert_near(l60, 0.25, 0.02, "left 60 Hz at -6 dB");
    assert_near(r60, 0.25, 0.02, "right 60 Hz at -6 dB");
}

#[test]
fn opus_surround_downmix_keeps_lfe_and_front_level() {
    // Opus mapping family 1, 5.1 in Vorbis order: FL FC FR BL BR LFE.
    let layout = ChannelLayout::surround(6, 1).unwrap();
    let frames = (1.2 * RATE as f32) as usize;
    let mut lfe = vec![0.0f32; frames * 6];
    let mut front = vec![0.0f32; frames * 6];
    for i in 0..frames {
        let value = 0.5 * (std::f32::consts::TAU * 60.0 * i as f32 / RATE as f32).sin();
        lfe[i * 6 + 5] = value; // LFE
        front[i * 6] = value; // FL
    }
    let lfe_file = webm(&encode_opus(6, 1, &lfe), &opus_head(6, 0, 0, 1, Some(&layout)), 6);
    let decoded = decode(lfe_file, "audio/webm", 48_000);
    let (l60, r60) = amplitudes(&decoded, 48_000, 60.0);
    let half = f64::from(std::f32::consts::FRAC_1_SQRT_2);
    assert_near(l60, 0.5 * half, 0.04, "LFE left");
    assert_near(r60, 0.5 * half, 0.04, "LFE right");

    let front_file = webm(&encode_opus(6, 1, &front), &opus_head(6, 0, 0, 1, Some(&layout)), 6);
    let decoded = decode(front_file, "audio/webm", 48_000);
    let (l60, r60) = amplitudes(&decoded, 48_000, 60.0);
    // Front-left stays at its original level (no blanket downmix weight).
    assert_near(l60, 0.5, 0.04, "front left");
    assert!(r60 < 0.04, "front left leaked into right: {r60}");
}

fn capture_chain(file: Vec<u8>, mime: &str, codec: AudioCodec, device_rate: u32) -> Vec<f32> {
    capture_chain_with_format(file, mime, codec, device_rate, DeviceFormat::F32)
}

fn capture_chain_with_format(
    file: Vec<u8>,
    mime: &str,
    codec: AudioCodec,
    device_rate: u32,
    format: DeviceFormat,
) -> Vec<f32> {
    let length = file.len() as u64;
    let url = serve(file);
    let stream = ResolvedStream {
        video_id: "v".to_owned(),
        url,
        itag: if codec == AudioCodec::Opus { 251 } else { 140 },
        mime_type: mime.to_owned(),
        codec,
        bitrate_bps: Some(160_000),
        content_length: Some(length),
        duration_ms: Some(1500),
        client_label: "test",
        user_agent: "test".to_owned(),
        signed_in: false,
        obtained_at: Instant::now(),
        audio: Default::default(),
        is_live: false,
        hls: false,
    };
    let capture = Capture::device_with_format(device_rate, 960, format);
    let config = NativeAudioConfig {
        output: OutputConfig::TestCapture(capture.clone()),
        allow_insecure_loopback_tests: true,
        politeness: PolitenessConfig::for_tests(),
        ..NativeAudioConfig::default()
    };
    let engine = NativeAudioEngine::with_resolver(config, Arc::new(StaticResolver::ok(stream)));
    engine.start().unwrap();
    engine.execute(Command::Navigate(NavigateTarget::video("v"))).unwrap();
    let wanted = device_rate as usize;
    let deadline = Instant::now() + Duration::from_secs(4);
    while capture.frames() < wanted && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let samples = capture.samples();
    engine.shutdown().unwrap();
    samples
}

#[test]
fn full_chain_keeps_bass_for_opus_and_aac_at_both_device_rates() {
    let opus_pcm = stereo_tone(60.0, 60.0, 1.5);
    let opus = webm(&encode_opus(2, 0, &opus_pcm), &opus_head(2, 0, 0, 0, None), 2);
    let aac = include_bytes!("fixtures/bass_60hz_stereo.m4a").to_vec();
    for device_rate in [48_000u32, 44_100] {
        for (label, file, mime, codec) in [
            ("opus", opus.clone(), "audio/webm", AudioCodec::Opus),
            ("aac", aac.clone(), "audio/mp4", AudioCodec::Aac),
        ] {
            let samples = capture_chain(file, mime, codec, device_rate);
            let (left, right) = amplitudes(&samples, device_rate, 60.0);
            assert_near(left, 0.5, 0.05, &format!("{label} left at {device_rate}"));
            assert_near(right, 0.5, 0.05, &format!("{label} right at {device_rate}"));
        }
    }
}

#[test]
fn full_chain_on_an_i16_device_keeps_bass_at_both_rates() {
    let opus_pcm = stereo_tone(60.0, 60.0, 1.5);
    let opus = webm(&encode_opus(2, 0, &opus_pcm), &opus_head(2, 0, 0, 0, None), 2);
    let aac = include_bytes!("fixtures/bass_60hz_stereo.m4a").to_vec();
    for device_rate in [48_000u32, 44_100] {
        for (label, file, mime, codec) in [
            ("opus", opus.clone(), "audio/webm", AudioCodec::Opus),
            ("aac", aac.clone(), "audio/mp4", AudioCodec::Aac),
        ] {
            let samples =
                capture_chain_with_format(file, mime, codec, device_rate, DeviceFormat::I16);
            let (left, right) = amplitudes(&samples, device_rate, 60.0);
            assert_near(left, 0.5, 0.05, &format!("{label} i16 left at {device_rate}"));
            assert_near(right, 0.5, 0.05, &format!("{label} i16 right at {device_rate}"));
            assert!(samples.iter().all(|value| value.abs() <= 1.0), "i16 overflowed");
        }
    }
}

#[test]
fn mono_device_keeps_out_of_phase_bass() {
    let mut anti = Vec::new();
    let mut normal = Vec::new();
    for i in 0..RATE {
        let value = 0.5 * (std::f32::consts::TAU * 60.0 * i as f32 / RATE as f32).sin();
        anti.extend([value, -value]);
        normal.extend([value, value]);
    }
    for (label, input) in [("anti", anti), ("normal", normal)] {
        let mono = ytm_native_audio::sink::map_channels(&input, 1);
        let (amp, _) =
            amplitudes(&mono.iter().flat_map(|&v| [v, v]).collect::<Vec<_>>(), RATE as u32, 60.0);
        assert_near(amp, 0.5, 0.05, label);
    }
}

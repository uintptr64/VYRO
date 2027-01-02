//! The decode path on the two 1 s fixtures: exact lengths after encoder-delay
//! trimming, one resample to the output rate, and seeking.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use ytm_native_audio::decode::{DecodedAudio, StreamDecoder};
use ytm_native_audio::http::Http;
use ytm_native_audio::source::RangedSource;

const WEBM: &[u8] = include_bytes!("fixtures/tone_1s.webm");
const M4A: &[u8] = include_bytes!("fixtures/tone_1s.m4a");

fn serve(data: &'static [u8]) -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}/tone", listener.local_addr().unwrap());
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

fn open(data: &'static [u8], mime: &str) -> StreamDecoder {
    let (source, failure, stats) = RangedSource::new(
        Http::new(Duration::from_secs(5), 1 << 20),
        serve(data),
        "test".to_owned(),
        Some(data.len() as u64),
        Arc::new(AtomicBool::new(false)),
    );
    StreamDecoder::open(source, failure, stats, Some(mime)).unwrap()
}

/// Every remaining stereo frame.
fn rest(decoder: &mut StreamDecoder) -> Vec<f32> {
    let mut all = Vec::new();
    loop {
        match decoder.decode_next().unwrap() {
            DecodedAudio::Pcm(samples) => all.extend(samples),
            DecodedAudio::EndOfStream => return all,
        }
    }
}

#[test]
fn aac_priming_and_padding_are_trimmed_exactly() {
    for (rate, want) in [(44_100, 44_100), (48_000, 48_000), (96_000, 96_000)] {
        let mut decoder = open(M4A, "audio/mp4");
        decoder.set_output_rate(rate);
        let frames = rest(&mut decoder).len() / 2;
        println!("AAC at {rate}: {frames} frames");
        assert!(frames.abs_diff(want) <= 1, "{rate}: {frames}");
    }
}

#[test]
fn opus_pre_skip_is_trimmed() {
    let mut decoder = open(WEBM, "audio/webm");
    let frames = rest(&mut decoder).len() / 2;
    println!("Opus at 48000: {frames} frames");
    // 1 s plus at most one packet of end padding, which Symphonia does not expose.
    assert!((48_000..48_960).contains(&frames), "{frames}");
}

#[test]
fn seeking_lands_on_the_requested_sample() {
    for (data, mime) in [(WEBM, "audio/webm"), (M4A, "audio/mp4")] {
        let whole = rest(&mut open(data, mime));
        let mut decoder = open(data, mime);
        let at = decoder.seek(0.5).unwrap();
        assert!((at - 0.5).abs() < 0.001, "{mime}: {at}");
        let tail = rest(&mut decoder);
        // WebM timestamps are whole milliseconds, so allow one (96 samples).
        assert!(tail.len().abs_diff(whole.len() - 48_000) <= 96, "{mime}: {}", tail.len());
        // Same audio as straight decoding once the codec has converged.
        let from = whole.len() - tail.len();
        let worst = whole[from + 2_000..from + 20_000]
            .iter()
            .zip(&tail[2_000..20_000])
            .fold(0.0f32, |worst, (a, b)| worst.max((a - b).abs()));
        println!("{mime}: worst difference after seek {worst}");
        assert!(worst < 0.02, "{mime}: {worst}");
        // Seeking back to the start trims the encoder delay again.
        decoder.seek(0.0).unwrap();
        assert!(rest(&mut decoder).len().abs_diff(whole.len()) <= 4, "{mime}");
    }
}

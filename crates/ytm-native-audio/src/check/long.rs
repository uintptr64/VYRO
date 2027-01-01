//! Playback check 4: one complete song, then the next one prepared ahead the way
//! the app does it, with a seek. Signed out, same stop and privacy rules, and no
//! other client or route: a track whose first range is refused with HTTP 403 is
//! asked for once more from the same client, and any further failure ends the run.
//!
//! It uses the app's media source, decoder and sound output with its own loop,
//! not the app's engine and queue.

use std::sync::atomic::AtomicU64;
use std::thread::JoinHandle;

use super::*;
use crate::decode::StreamDecoder;
use crate::error::url_host_for_diag;
use crate::http::trace_address;
use crate::sink::AudioSink;
use crate::source::CHUNK_BYTES;

/// First track of the long check (under four minutes).
pub const LONG_CHECK_VIDEO: &str = "y6120QOlsfU";
/// Track prepared while the first one plays.
const LONG_CHECK_SECOND: &str = "L_jWHffIx5E";

/// How long before the end the next track is prepared.
const PREPARE_AHEAD_SECONDS: f64 = 30.0;

/// Lengths of the long check.
#[derive(Debug, Clone, Copy)]
pub struct LongCheck {
    /// Seconds played from the start of the second track.
    pub head_seconds: f64,
    /// Seconds played after seeking to its middle.
    pub tail_seconds: f64,
    /// Cap on the first track (tests); `None` plays all of it.
    pub first_seconds: Option<f64>,
}

impl Default for LongCheck {
    fn default() -> Self {
        Self { head_seconds: 20.0, tail_seconds: 10.0, first_seconds: None }
    }
}

impl CheckOptions {
    /// Production defaults of the long check: six minutes in total.
    pub fn long(video_id: Option<&str>, report_dir: impl Into<std::path::PathBuf>) -> Self {
        let mut options = Self::new(video_id, report_dir);
        options.video_id = video_id.unwrap_or(LONG_CHECK_VIDEO).to_owned();
        options.second_video = Some(LONG_CHECK_SECOND.to_owned());
        options.total_limit = Duration::from_secs(360);
        options
    }
}

/// Runs the long check. The error is only for a report that cannot be written.
pub fn run_long_check(options: CheckOptions, plan: LongCheck) -> std::io::Result<CheckReport> {
    let underruns = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&underruns);
    run_report(
        options,
        "4",
        move |options, log, cancel| long_stages(options, plan, log, cancel, &counted),
        move |lines| {
            let requests = lines.iter().filter(|line| line.contains(" stage=media ")).count();
            vec![
                format!("media requests: {requests} (at most {CHUNK_BYTES} bytes each)"),
                format!("underruns: {}", underruns.load(Ordering::Relaxed)),
            ]
        },
    )
}

struct Track {
    stream: ResolvedStream,
    decoder: StreamDecoder,
    normalizer: crate::loudness::TrackNormalizer,
}

fn long_stages(
    options: &CheckOptions,
    plan: LongCheck,
    log: &Log,
    cancel: &Arc<AtomicBool>,
    underruns: &AtomicU64,
) {
    if !may_start(options, log) {
        return;
    }
    let Some(second) = options.second_video.clone() else {
        return log.stop("start", "no second track");
    };
    let politeness = PolitenessConfig::default();
    let http = Http::new(politeness.request_timeout, politeness.max_body_bytes);
    let loopback = options.test_api_base.is_some();
    let base =
        options.test_api_base.clone().unwrap_or_else(|| "https://www.youtube.com".to_owned());
    // The signed-out client needs no player script, so none is fetched.
    let resolver =
        Arc::new(InnerTubeResolver::new(base, loopback, politeness).with_first_client_only());

    log.line(format!("track 1: {}", options.video_id));
    log.begin("player-request", Duration::from_secs(45));
    let first = match prepare(&resolver, &http, &options.video_id, cancel, loopback) {
        Ok(track) => track,
        Err((stage, error)) => return fail(options, log, stage, &error),
    };
    log.pass("track-1-ready", describe_track(&first.stream));

    // Starts preparing the second track, once.
    let mut next: Option<JoinHandle<Result<Track, (&'static str, NativeAudioError)>>> = None;
    let mut start_next = |position: f64, duration: Option<f64>| {
        let due = duration.is_none_or(|duration| {
            position >= duration.min(plan.first_seconds.unwrap_or(duration)) - PREPARE_AHEAD_SECONDS
        });
        if next.is_none() && due && position >= 0.0 {
            log.shown(format!("preparing track 2 at {position:.0} s of track 1"));
            let (resolver, http) = (Arc::clone(&resolver), http.clone());
            let (id, cancel) = (second.clone(), Arc::clone(cancel));
            next = std::thread::Builder::new()
                .name("ytm-check-next".to_owned())
                .spawn(move || {
                    with_cancel_token(Some(Arc::clone(&cancel)), || {
                        prepare(&resolver, &http, &id, &cancel, loopback)
                    })
                })
                .ok();
        }
    };

    let mut first = first;
    let duration = first.stream.duration_ms.map(|ms| ms as f64 / 1000.0);
    let limit = plan.first_seconds.or(duration.map(|seconds| seconds + 10.0));
    let played = match play_part(options, log, cancel, &mut first, "track-1", limit, |position| {
        start_next(position, duration);
    }) {
        Ok(played) => played,
        Err(()) => return,
    };
    underruns.fetch_add(played.underruns, Ordering::Relaxed);
    let expected = duration.map(|d| d.min(plan.first_seconds.unwrap_or(d)));
    if expected.is_some_and(|expected| played.seconds < expected - 3.0) {
        return log.stop(
            "track-1",
            &format!(
                "the stream ended early at {:.1} s of {:.1} s",
                played.seconds,
                duration.unwrap_or_default()
            ),
        );
    }
    log.pass("track-1", played.text());
    // A very short track can end before the preparation was due.
    start_next(f64::MAX, duration);

    log.line(format!("track 2: {second}"));
    log.begin("next-track", Duration::from_secs(45));
    let mut second_track = match next.map(JoinHandle::join) {
        Some(Ok(Ok(track))) => track,
        Some(Ok(Err((stage, error)))) => return fail(options, log, stage, &error),
        _ => return log.stop("next-track", "the program hit an internal error"),
    };
    log.pass("track-2-ready", describe_track(&second_track.stream));
    let head = Some(plan.head_seconds);
    let Ok(played) = play_part(options, log, cancel, &mut second_track, "track-2", head, |_| {})
    else {
        return;
    };
    underruns.fetch_add(played.underruns, Ordering::Relaxed);
    log.pass("track-2", played.text());

    let Some(duration) = second_track.stream.duration_ms else {
        return log.stop("seek", "the track has no duration");
    };
    let middle = duration as f64 / 2000.0;
    log.begin("seek", Duration::from_secs(20));
    let began = Instant::now();
    match second_track.decoder.seek(middle) {
        Ok(actual) => log.pass(
            "seek",
            format!(
                "to {middle:.1} s, landed at {actual:.1} s in {} ms",
                began.elapsed().as_millis()
            ),
        ),
        Err(error) => return fail(options, log, "seek", &error),
    }
    let tail = Some(plan.tail_seconds);
    let Ok(played) = play_part(options, log, cancel, &mut second_track, "after-seek", tail, |_| {})
    else {
        return;
    };
    underruns.fetch_add(played.underruns, Ordering::Relaxed);
    log.lock().played = true;
    log.pass("after-seek", played.text());
}

fn describe_track(stream: &ResolvedStream) -> String {
    format!(
        "client {}, itag {}, {:?}, {} bytes, {:.1} s",
        stream.client_label,
        stream.itag,
        stream.codec,
        stream.content_length.map_or("unknown".to_owned(), |n| n.to_string()),
        stream.duration_ms.unwrap_or(0) as f64 / 1000.0
    )
}

fn fail(options: &CheckOptions, log: &Log, stage: &str, error: &NativeAudioError) {
    if let Some(reason) = error.stop_signal() {
        write_stop(options, &reason);
    }
    log.stop(stage, &describe(error));
}

/// What the app does to make a track ready: resolve, then open the decoder.
/// A 403 while opening gets one fresh address from the same client, as the app
/// does, and no more.
fn prepare(
    resolver: &InnerTubeResolver,
    http: &Http,
    video_id: &str,
    cancel: &Arc<AtomicBool>,
    allow_loopback: bool,
) -> Result<Track, (&'static str, NativeAudioError)> {
    let request = ResolveRequest {
        video_id: video_id.to_owned(),
        mode: AccountMode::SignedOut,
        session: None,
        cancel: Some(Arc::clone(cancel)),
        quality: Default::default(),
    };
    let mut refused_host: Option<String> = None;
    loop {
        let stream = resolver.resolve(&request).map_err(|error| ("player-request", error))?;
        let host = url_host_for_diag(&stream.url);
        trace_address(&stream.url, refused_host.as_ref().map(|old| *old == host));
        let resolved = Instant::now();
        match crate::engine::open_stream_decoder(http, &stream, Arc::clone(cancel), allow_loopback)
        {
            Ok(decoder) => {
                return Ok(Track {
                    stream,
                    decoder,
                    normalizer: crate::loudness::TrackNormalizer::new(48_000),
                });
            }
            Err(error @ NativeAudioError::StreamRejected { status: 403, .. }) => {
                trace::stage(format_args!(
                    "stage=refused age_ms={} fresh_address={}",
                    resolved.elapsed().as_millis(),
                    if refused_host.is_none() { "asking-once" } else { "also-refused" }
                ));
                if refused_host.is_some() || cancel.load(Ordering::Relaxed) {
                    return Err(("media-request", error));
                }
                refused_host = Some(host);
            }
            Err(error) => return Err(("media-request", error)),
        }
    }
}

struct Played {
    seconds: f64,
    peak: f32,
    underruns: u64,
}

impl Played {
    fn text(&self) -> String {
        format!("{:.1} s, peak {:.2}, {} underrun(s)", self.seconds, self.peak, self.underruns)
    }
}

/// Plays up to `limit` seconds on a new sink, as the app does for each track.
/// `Err` means the run has ended and the report already says why.
fn play_part(
    options: &CheckOptions,
    log: &Log,
    cancel: &Arc<AtomicBool>,
    track: &mut Track,
    stage: &'static str,
    limit: Option<f64>,
    mut at: impl FnMut(f64),
) -> Result<Played, ()> {
    log.begin("sound-output", Duration::from_secs(10));
    let mut sink: Box<dyn AudioSink> = match create_sink(&options.output) {
        Ok(sink) => sink,
        Err(error) => {
            fail(options, log, "sound-output", &error);
            return Err(());
        }
    };
    // Decode at the device's own rate so a 44.1 kHz endpoint is played at the
    // right pitch instead of being fed 48 kHz samples.
    let rate = sink.rate().max(1);
    track.decoder.set_output_rate(rate);
    track.normalizer.reset_rate(rate);
    log.pass(
        "sound-output",
        format!(
            "output device opened: {rate} Hz, {} channel(s), {}",
            sink.channels(),
            sink.sample_format()
        ),
    );
    // Each chunk must arrive in time; a long stall ends the run.
    let stall = Duration::from_secs(30);
    log.begin(stage, stall);
    let wanted = limit.map_or(u64::MAX, |seconds| (seconds * f64::from(rate)) as u64);
    let setting = crate::loudness::LoudnessSetting::default();
    let (mut frames, mut peak, mut reported) = (0u64, 0f32, 0u64);
    let (mut next_level, mut seen_underruns) = (10 * u64::from(rate), 0u64);
    while frames < wanted {
        if cancel.load(Ordering::Relaxed) {
            return Err(());
        }
        let mut samples = match track.decoder.decode_next() {
            Ok(DecodedAudio::Pcm(samples)) => samples,
            Ok(DecodedAudio::EndOfStream) => break,
            Err(error) => {
                let seconds = frames as f64 / f64::from(rate);
                log.line(format!("{stage} stopped at {seconds:.1} s"));
                fail(options, log, stage, &error);
                return Err(());
            }
        };
        frames += (samples.len() / 2) as u64;
        track.normalizer.feed(&samples);
        track.normalizer.update(setting, rate);
        for frame in samples.chunks_exact_mut(2) {
            let (left, right) = track.normalizer.apply(frame[0], frame[1]);
            frame[0] = left;
            frame[1] = right;
        }
        peak = samples.iter().fold(peak, |peak, sample| peak.max(sample.abs()));
        if let Err(error) = sink.write(&samples) {
            fail(options, log, "sound-output", &error);
            return Err(());
        }
        trace::set_queued(sink.queued_seconds());
        log.begin(stage, stall);
        let seconds = frames as f64 / f64::from(rate);
        let now_underruns = sink.underruns();
        if now_underruns > seen_underruns {
            seen_underruns = now_underruns;
            trace::stage(format_args!("stage=underrun part={stage} at_s={seconds:.0}"));
        }
        if frames >= next_level {
            next_level += 10 * u64::from(rate);
            let ahead = track.decoder.stats().ahead;
            let per_second = track.stream.content_length.zip(track.stream.duration_ms);
            let read_ahead = per_second
                .map_or(0.0, |(bytes, ms)| ahead as f64 * ms as f64 / 1000.0 / bytes.max(1) as f64);
            trace::stage(format_args!(
                "stage=buffer part={stage} at_s={seconds:.0} read_ahead_bytes={ahead} read_ahead_s={read_ahead:.0}{}",
                trace::queued()
            ));
        }
        at(seconds);
        let thirty_seconds = u64::from(rate) * 30;
        if frames / thirty_seconds > reported {
            reported = frames / thirty_seconds;
            log.shown(format!("{stage}: {seconds:.0} s played"));
        }
    }
    // Underruns are counted before the device is allowed to run dry at the end.
    let underruns = sink.underruns();
    if let Some(queued) = sink.queued_seconds() {
        std::thread::sleep(Duration::from_secs_f64(queued.min(3.0)));
    }
    trace::set_queued(None);
    let _ = sink.finish();
    let played = Played { seconds: frames as f64 / f64::from(rate), peak, underruns };
    if played.peak < 0.000_1 {
        log.stop(stage, &format!("only silence was decoded ({})", played.text()));
        return Err(());
    }
    Ok(played)
}

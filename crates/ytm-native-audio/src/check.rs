//! The one-shot playback diagnostic (`ytm-playback-check`, `--native-check`).
//!
//! Runs every stage once against one public track, plays a few seconds and
//! writes a redacted text report saying which stage failed and why. No retries,
//! one client, a handful of requests, a second track only when the first failed
//! for a reason that belongs to that track, and an immediate stop at a bot check
//! or block. Signed out: no account data is read or sent.
//!
//! The report may quote YouTube's public player script and `iframe_api` (needed
//! to repair the lookup and the solver). It never contains media URLs, cookies,
//! addresses, visitor or account identifiers.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::{AccountMode, OutputConfig, PolitenessConfig};
use crate::decode::DecodedAudio;
use crate::error::{FailureReason, NativeAudioError, ResolutionError, clean_detail};
use crate::http::{Http, with_cancel_token};
use crate::loudness::{LoudnessSetting, TrackNormalizer};
use crate::resolver::{InnerTubeResolver, ResolveRequest, ResolvedStream, StreamResolver};
use crate::script::{
    PAGE_USER_AGENT, PlayerScript, QuickJsRunner, ScriptError, ScriptLimits, ScriptSolver,
    script_error_to_resolution,
};
use crate::sink::create_sink;
use crate::trace;

mod long;
pub use long::{LONG_CHECK_VIDEO, LongCheck, run_long_check};

/// A well-known public music video.
pub const DEFAULT_CHECK_VIDEO: &str = "dQw4w9WgXcQ";
/// Tried only when the first track itself cannot be played.
pub const SECOND_CHECK_VIDEO: &str = "9bZkp7q19f0";

/// What to check and where to write.
pub struct CheckOptions {
    /// Track to try.
    pub video_id: String,
    /// Second track for a failure that belongs to the first one.
    pub second_video: Option<String>,
    /// Folder the report is written to.
    pub report_dir: PathBuf,
    /// Report file name; default `native-check-<time>.txt`.
    pub report_name: Option<String>,
    /// STOP marker: nothing is requested while it exists, and a bot check or
    /// block writes it.
    pub stop_file: Option<PathBuf>,
    /// Another STOP marker that is respected but never written.
    pub other_stop_file: Option<PathBuf>,
    /// Seconds of audio to play.
    pub seconds: f64,
    /// Audio output.
    pub output: OutputConfig,
    /// Limit for the whole run.
    pub total_limit: Duration,
    /// Print each stage as it finishes.
    pub echo: bool,
    /// Loopback origin of a synthetic server (tests only).
    pub test_api_base: Option<String>,
    /// Replaces the production player-script solver (tests).
    pub solver: Option<Arc<dyn ScriptSolver>>,
    /// Set by the caller to end the run early; the report is still written.
    pub early_stop: Arc<AtomicBool>,
    /// Peak memory of this process in bytes, asked once for the report.
    pub peak_memory: Option<fn() -> Option<u64>>,
}

impl CheckOptions {
    /// Production defaults: 15 seconds on the default output, signed out.
    pub fn new(video_id: Option<&str>, report_dir: impl Into<PathBuf>) -> Self {
        Self {
            video_id: video_id.unwrap_or(DEFAULT_CHECK_VIDEO).to_owned(),
            second_video: video_id.is_none().then(|| SECOND_CHECK_VIDEO.to_owned()),
            report_dir: report_dir.into(),
            report_name: None,
            stop_file: None,
            other_stop_file: None,
            seconds: 15.0,
            output: OutputConfig::Default,
            total_limit: Duration::from_secs(90),
            echo: false,
            test_api_base: None,
            solver: None,
            early_stop: Arc::default(),
            peak_memory: None,
        }
    }
}

/// Where the report went and whether audio played.
#[derive(Debug, Clone)]
pub struct CheckReport {
    /// The text report.
    pub path: PathBuf,
    /// Its content.
    pub text: String,
    /// `PLAYED ...` or `STOPPED AT <stage>: <reason>`.
    pub verdict: String,
    /// `true` when the track played and every stage passed.
    pub ok: bool,
}

#[derive(Default)]
struct State {
    text: String,
    /// Stage now running and when it must be done.
    stage: Option<(&'static str, Instant)>,
    /// The failure that ended the run.
    stopped: Option<String>,
    /// A failed stage that playback did not depend on.
    warning: Option<String>,
    played: bool,
    closed: bool,
}

#[derive(Clone)]
struct Log {
    state: Arc<Mutex<State>>,
    echo: bool,
}

impl Log {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn line(&self, line: impl AsRef<str>) {
        let mut state = self.lock();
        if !state.closed {
            let _ = writeln!(state.text, "{}", line.as_ref());
        }
    }

    fn shown(&self, line: String) {
        if self.echo {
            println!("{line}");
        }
        self.line(line);
    }

    fn begin(&self, stage: &'static str, limit: Duration) {
        self.lock().stage = Some((stage, Instant::now() + limit));
        if self.echo {
            println!("... {stage}");
        }
    }

    fn pass(&self, stage: &str, detail: impl AsRef<str>) {
        self.shown(format!("[ok]      {stage}: {}", detail.as_ref()));
    }

    fn warn(&self, stage: &str, detail: &str) {
        let detail = clean_detail(detail);
        self.shown(format!("[FAILED]  {stage}: {detail}"));
        self.lock().warning.get_or_insert_with(|| format!("{stage}: {detail}"));
    }

    fn stop(&self, stage: &str, detail: &str) {
        let detail = clean_detail(detail);
        self.shown(format!("[FAILED]  {stage}: {detail}"));
        self.lock().stopped.get_or_insert_with(|| format!("STOPPED AT {stage}: {detail}"));
    }
}

fn describe(error: &NativeAudioError) -> String {
    format!("{} ({error})", error.reason().text())
}

/// Runs the diagnostic. The error is only for a report that cannot be written.
pub fn run_native_check(options: CheckOptions) -> std::io::Result<CheckReport> {
    run_report(options, env!("CARGO_PKG_VERSION"), stages, |_| Vec::new())
}

/// Runs `work` under the stage and total time limits and writes the report.
fn run_report(
    options: CheckOptions,
    version: &str,
    work: impl FnOnce(&CheckOptions, &Log, &Arc<AtomicBool>) + Send + 'static,
    summary: impl FnOnce(&[String]) -> Vec<String>,
) -> std::io::Result<CheckReport> {
    // The stage log is process-wide: one check at a time.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
    let log = Log { state: Arc::default(), echo: options.echo };
    log.line(format!(
        "VYRO playback check, version {version} ({} {})",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    log.line("account: signed out (no cookies read or sent)");
    trace::start_capture();
    let started = Instant::now();
    let deadline = started + options.total_limit;
    let report_dir = options.report_dir.clone();
    let name = options.report_name.clone().unwrap_or_else(|| {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        format!("native-check-{stamp}.txt")
    });
    let cancel = Arc::new(AtomicBool::new(false));
    let early_stop = Arc::clone(&options.early_stop);
    let peak_memory = options.peak_memory;
    let worker = {
        let (log, cancel) = (log.clone(), Arc::clone(&cancel));
        std::thread::Builder::new().name("ytm-check".to_owned()).spawn(move || {
            with_cancel_token(Some(Arc::clone(&cancel)), || work(&options, &log, &cancel));
        })?
    };
    loop {
        if worker.is_finished() {
            if worker.join().is_err() {
                let stage = log.lock().stage.map_or("start", |(stage, _)| stage);
                log.stop(stage, "the program hit an internal error (panic)");
            }
            break;
        }
        let stage = log.lock().stage;
        let now = Instant::now();
        let expired = stage.is_some_and(|(_, end)| now >= end);
        if early_stop.load(Ordering::Relaxed) {
            cancel.store(true, Ordering::Relaxed);
            log.stop(stage.map_or("start", |(stage, _)| stage), "stopped by a key press");
            break;
        }
        if expired || now >= deadline {
            let stage = stage.map_or("start", |(stage, _)| stage);
            cancel.store(true, Ordering::Relaxed);
            log.stop(
                stage,
                if expired { "stage time limit reached" } else { "total time limit reached" },
            );
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let captured = trace::take_capture();
    for line in summary(&captured) {
        log.shown(line);
    }
    if let Some(bytes) = peak_memory.and_then(|peak| peak()) {
        log.shown(format!("peak memory: {:.0} MB", bytes as f64 / 1_048_576.0));
    }
    let mut state = log.lock();
    let ok = state.stopped.is_none() && state.warning.is_none();
    let verdict = match (&state.stopped, &state.warning) {
        (Some(stopped), _) => stopped.clone(),
        (None, Some(warning)) if state.played => {
            format!("PLAYED (but a stage the signed-in player needs failed: {warning})")
        }
        (None, Some(warning)) => format!("STOPPED AT {warning}"),
        (None, None) => "PLAYED".to_owned(),
    };
    state.closed = true;
    let mut text = std::mem::take(&mut state.text);
    drop(state);
    let _ = writeln!(text, "\n--- stage log ---");
    for line in captured {
        let _ = writeln!(text, "{line}");
    }
    let _ = writeln!(text, "\ntotal: {:.1} s\nRESULT: {verdict}", started.elapsed().as_secs_f64());
    std::fs::create_dir_all(&report_dir)?;
    let path = report_dir.join(name);
    std::fs::write(&path, &text)?;
    Ok(CheckReport { path, text, verdict, ok })
}

/// Video id shape and STOP markers, before any request.
fn may_start(options: &CheckOptions, log: &Log) -> bool {
    log.begin("start", Duration::from_secs(5));
    let ids = std::iter::once(&options.video_id).chain(options.second_video.iter());
    if ids.clone().any(|id| {
        !(1..=64).contains(&id.len())
            || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    }) {
        log.stop("start", "not a video id");
        return false;
    }
    if let Some(marker) = [&options.stop_file, &options.other_stop_file]
        .into_iter()
        .flatten()
        .find(|path| path.exists())
    {
        log.stop(
            "stop-marker",
            &format!(
                "an earlier bot check or block left {}; nothing was requested. Delete that file to try again",
                marker.file_name().unwrap_or_default().to_string_lossy()
            ),
        );
        return false;
    }
    true
}

fn stages(options: &CheckOptions, log: &Log, cancel: &Arc<AtomicBool>) {
    if !may_start(options, log) {
        return;
    }
    let ids = std::iter::once(&options.video_id).chain(options.second_video.iter());
    let politeness = PolitenessConfig::default();
    let http = Http::new(politeness.request_timeout, politeness.max_body_bytes);
    let source: Arc<Mutex<Option<String>>> = Arc::default();
    let solver = options
        .solver
        .clone()
        .unwrap_or_else(|| recording_solver(&http, log.clone(), Arc::clone(&source)));
    if !script_stages(options, log, &*solver, &source) {
        return;
    }

    let loopback = options.test_api_base.is_some();
    let base =
        options.test_api_base.clone().unwrap_or_else(|| "https://www.youtube.com".to_owned());
    let resolver = InnerTubeResolver::new(base, loopback, politeness)
        .with_script_solver(Some(solver))
        .with_first_client_only();
    let mut ids = ids.peekable();
    while let Some(id) = ids.next() {
        log.line(format!("track: {id}"));
        log.begin("player-request", Duration::from_secs(45));
        let request = ResolveRequest {
            video_id: id.clone(),
            mode: AccountMode::SignedOut,
            session: None,
            cancel: Some(Arc::clone(cancel)),
            quality: Default::default(),
        };
        match resolver.resolve(&request) {
            Ok(stream) => {
                log.pass("player-request", format!("client {}", stream.client_label));
                log.pass(
                    "format-choice",
                    format!(
                        "itag {}, {:?}, {} bytes, url parameters: {}",
                        stream.itag,
                        stream.codec,
                        stream.content_length.map_or("unknown".to_owned(), |n| n.to_string()),
                        parameter_names(&stream.url)
                    ),
                );
                return play(options, log, http, &stream, cancel);
            }
            Err(error) => {
                let stage = match &error {
                    NativeAudioError::Resolution(
                        ResolutionError::NoAudioFormat { .. }
                        | ResolutionError::DrmProtected { .. }
                        | ResolutionError::PlayerScriptRequired { .. }
                        | ResolutionError::ScriptFailed { .. }
                        | ResolutionError::MediaUrlRejected { .. },
                    ) => "format-choice",
                    _ => "player-request",
                };
                if let Some(reason) = error.stop_signal() {
                    write_stop(options, &reason);
                } else if ids.peek().is_some() && belongs_to_track(error.reason()) {
                    log.shown(format!(
                        "[skip]    {stage}: {}; trying a second track",
                        clean_detail(&describe(&error))
                    ));
                    continue;
                }
                return log.stop(stage, &describe(&error));
            }
        }
    }
}

fn belongs_to_track(reason: FailureReason) -> bool {
    use FailureReason as Why;
    matches!(
        reason,
        Why::Protected
            | Why::AgeOrRegionRestricted
            | Why::PrivateOrSignIn
            | Why::MembersOrPaid
            | Why::LiveUnsupported
            | Why::Unavailable
    )
}

fn write_stop(options: &CheckOptions, reason: &str) {
    if let Some(path) = &options.stop_file {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, clean_detail(reason));
    }
}

/// The production solver, with every lookup request described in the report.
fn recording_solver(
    http: &Http,
    log: Log,
    player: Arc<Mutex<Option<String>>>,
) -> Arc<dyn ScriptSolver> {
    let http = http.clone();
    Arc::new(QuickJsRunner::with_fetch(
        move |url, max| {
            let result = http.get_text_as(url, max, PAGE_USER_AGENT);
            // Public, unsigned URLs: the path names the player version.
            let path = url.split_once("://").map_or(url, |(_, rest)| rest);
            match &result {
                Ok(text) => {
                    log.line(format!("fetch {path}: {} bytes", text.len()));
                    if url.ends_with(".js") {
                        *player.lock().unwrap_or_else(|p| p.into_inner()) = Some(text.clone());
                    } else if url.ends_with("/iframe_api") {
                        for extract in extracts(text, "player", 70, 4) {
                            log.line(format!("  iframe_api: {extract}"));
                        }
                    } else {
                        // A page can carry visitor data: markers only.
                        log.line(format!(
                            "  markers: jsUrl={} PLAYER_JS_URL={} /s/player={} consent={}",
                            text.contains("jsUrl"),
                            text.contains("PLAYER_JS_URL"),
                            text.contains("/s/player") || text.contains("\\/s\\/player"),
                            text.contains("consent.youtube.com")
                        ));
                    }
                }
                Err(error) => {
                    let what = match error {
                        crate::http::HttpError::Network(detail) => detail.clone(),
                        crate::http::HttpError::Status { status, .. } => format!("HTTP {status}"),
                    };
                    log.line(format!("fetch {path}: {}", clean_detail(&what)));
                }
            }
            result
        },
        ScriptLimits { time_limit: Duration::from_secs(40), ..ScriptLimits::default() },
    ))
}

/// Script lookup and solver. `false` ends the run (bot check or block).
fn script_stages(
    options: &CheckOptions,
    log: &Log,
    solver: &dyn ScriptSolver,
    source: &Mutex<Option<String>>,
) -> bool {
    // The signed-out client needs no player script; this proves the parts the
    // signed-in clients depend on, with made-up challenges.
    log.begin("player-script", Duration::from_secs(30));
    let script = match solver.ensure_script() {
        Ok(script) => script,
        Err(error) => {
            let error = script_error_to_resolution(error, "check");
            let detail = describe(&error.clone().into());
            if error.is_stop_signal() {
                write_stop(options, &error.to_string());
                log.stop("player-script", &detail);
                return false;
            }
            log.warn("player-script", &detail);
            if let Some(text) = source.lock().unwrap_or_else(|p| p.into_inner()).as_deref() {
                structure(log, text);
            }
            return true;
        }
    };
    log.pass(
        "player-script",
        format!(
            "version {}, {} bytes, signatureTimestamp {:?}",
            script.version,
            script.source.len(),
            script.signature_timestamp
        ),
    );
    if script.signature_timestamp.is_none() {
        log.warn("signature-timestamp", "not found in the player script");
        structure(log, &script.source);
    }
    log.begin("solver", Duration::from_secs(45));
    let sig: String = ('A'..='Z').chain('a'..='z').chain('0'..='9').cycle().take(104).collect();
    let started = Instant::now();
    match solver.solve(&script, Some(&sig), Some("Ab3_dE6-gH9jKl2m")) {
        Ok(_) => log.pass(
            "solver",
            format!(
                "both functions ran in {} ms (made-up input, result not verifiable)",
                started.elapsed().as_millis()
            ),
        ),
        Err(error) => {
            let quick = started.elapsed() < Duration::from_secs(8);
            solver_failed(log, solver, &script, &sig, &error, quick);
        }
    }
    true
}

fn solver_failed(
    log: &Log,
    solver: &dyn ScriptSolver,
    script: &PlayerScript,
    sig: &str,
    error: &ScriptError,
    quick: bool,
) {
    log.warn("solver", &format!("player version {}: {error}", script.version));
    // Which half fails narrows the repair (no request is made for this).
    // Only after a fast failure: playback still needs its share of the time.
    if quick && matches!(error, ScriptError::Execution { .. }) {
        for (name, sig, n) in [("sig", Some(sig), None), ("n", None, Some("Ab3_dE6-gH9jKl2m"))] {
            let outcome = match solver.solve(script, sig, n) {
                Ok(_) => "ran".to_owned(),
                Err(error) => clean_detail(&error.to_string()),
            };
            log.line(format!("  {name} alone: {outcome}"));
        }
    }
    structure(log, &script.source);
}

/// Short facts about the public player script around the patterns the solver
/// relies on.
fn structure(log: &Log, source: &str) {
    log.line(format!("  script bytes: {}", source.len()));
    log.line(format!("  head: {}", one_line(&source.chars().take(300).collect::<String>())));
    let count = source.chars().count();
    let tail: String = source.chars().skip(count.saturating_sub(200)).collect();
    log.line(format!("  tail: {}", one_line(&tail)));
    for marker in [
        "\"alr\",\"yes\"",
        "alr",
        "signatureTimestamp",
        "sts:",
        ".split(\";\")",
        ".split(\"{\")",
        "var _yt_player",
        "(function(g){",
        ".call(this)",
        ",!0)",
    ] {
        log.line(format!("  marker {marker}: {}", source.matches(marker).count()));
        if matches!(marker, "alr" | "signatureTimestamp" | ".split(\";\")") {
            for extract in extracts(source, marker, 160, 2) {
                log.line(format!("    {extract}"));
            }
        }
    }
}

fn extracts(text: &str, marker: &str, around: usize, limit: usize) -> Vec<String> {
    text.match_indices(marker)
        .take(limit)
        .map(|(at, _)| {
            let mut start = at.saturating_sub(around);
            while !text.is_char_boundary(start) {
                start -= 1;
            }
            let mut end = (at + marker.len() + around).min(text.len());
            while !text.is_char_boundary(end) {
                end += 1;
            }
            one_line(&text[start..end])
        })
        .collect()
}

/// One line of public script text with any URL removed.
fn one_line(text: &str) -> String {
    text.split_inclusive(['"', '\'', ' ', '\n', ';', ',', '('])
        .map(|part| if part.contains("http") || part.contains("//www.") { "[url]\"" } else { part })
        .collect::<String>()
        .replace(['\n', '\r'], " ")
}

/// Names (never values) of the media URL's query parameters.
fn parameter_names(url: &str) -> String {
    let Some((_, query)) = url.split_once('?') else { return "none".to_owned() };
    query
        .split('&')
        .filter_map(|pair| pair.split('=').next())
        .filter(|name| name.len() <= 24 && name.bytes().all(|b| b.is_ascii_alphanumeric()))
        .take(64)
        .collect::<Vec<_>>()
        .join(",")
}

fn play(
    options: &CheckOptions,
    log: &Log,
    http: Http,
    stream: &ResolvedStream,
    cancel: &Arc<AtomicBool>,
) {
    log.begin("media-request", Duration::from_secs(20));
    let mut decoder = match crate::engine::open_stream_decoder(
        &http,
        stream,
        Arc::clone(cancel),
        options.test_api_base.is_some(),
    ) {
        Ok(decoder) => decoder,
        Err(error) => {
            let stage = match error {
                NativeAudioError::Decode { .. } => "decode",
                _ => "media-request",
            };
            return log.stop(stage, &describe(&error));
        }
    };
    log.pass("media-request", format!("first bytes received ({})", stream.mime_type));
    log.begin("sound-output", Duration::from_secs(10));
    let mut sink = match create_sink(&options.output) {
        Ok(sink) => sink,
        Err(error) => return log.stop("sound-output", &describe(&error)),
    };
    // Decode at the device's own rate so a 44.1 kHz endpoint is played at the
    // right pitch instead of being fed 48 kHz samples.
    let rate = sink.rate().max(1);
    decoder.set_output_rate(rate);
    log.pass(
        "sound-output",
        format!(
            "output device opened: {rate} Hz, {} channel(s), {}",
            sink.channels(),
            sink.sample_format()
        ),
    );
    log.begin("decode", Duration::from_secs(15));
    let first = match decoder.decode_next() {
        Ok(DecodedAudio::Pcm(samples)) => samples,
        Ok(DecodedAudio::EndOfStream) => return log.stop("decode", "no audio in the stream"),
        Err(error) => return log.stop("decode", &describe(&error)),
    };
    log.pass("decode", "first audio samples decoded");
    let seconds = options.seconds.clamp(0.1, 30.0);
    log.begin("playback", Duration::from_secs_f64(seconds + 15.0));
    let wanted = (seconds * f64::from(rate)) as usize;
    let setting = LoudnessSetting::default();
    let mut normalizer = TrackNormalizer::new(rate);
    let (mut frames, mut peak, mut chunk) = (0usize, 0f32, Some(first));
    while frames < wanted && !cancel.load(Ordering::Relaxed) {
        let mut samples = match chunk.take() {
            Some(samples) => samples,
            None => match decoder.decode_next() {
                Ok(DecodedAudio::Pcm(samples)) => samples,
                Ok(DecodedAudio::EndOfStream) => break,
                Err(error) => return log.stop("playback", &describe(&error)),
            },
        };
        frames += samples.len() / 2;
        normalizer.feed(&samples);
        normalizer.update(setting, rate);
        for frame in samples.chunks_exact_mut(2) {
            let (left, right) = normalizer.apply(frame[0], frame[1]);
            frame[0] = left;
            frame[1] = right;
        }
        peak = samples.iter().fold(peak, |peak, sample| peak.max(sample.abs()));
        if let Err(error) = sink.write(&samples) {
            return log.stop("sound-output", &describe(&error));
        }
    }
    // The device still holds up to two seconds of audio.
    if options.output == OutputConfig::Default && cfg!(windows) {
        std::thread::sleep(Duration::from_millis(2100));
    }
    let _ = sink.finish();
    let stats = decoder.stats();
    let detail = format!(
        "{:.1} s, peak {peak:.2}, {} media request(s), {} bytes",
        frames as f64 / f64::from(rate),
        stats.requests,
        stats.bytes_fetched
    );
    // The default track is minutes long: ending early means a broken stream.
    let short = frames < wanted / 2 && stream.duration_ms.is_some_and(|ms| ms / 1000 > 30);
    if short {
        log.stop("playback", &format!("the stream ended early ({detail})"));
    } else if frames == 0 || peak < 0.000_1 {
        log.stop("playback", &format!("only silence was decoded ({detail})"));
    } else {
        log.lock().played = true;
        log.pass("playback", detail);
    }
}

//! Small test/diagnostic binary for the opt-in native audio engine.
//!
//! Subcommands:
//!   resolve <video_id> [--api-base URL] [--allow-loopback]
//!   play-url --url URL --mime MIME --seconds N
//!   play <video_id> --seconds N   (signed-out only)
//!   check-list FILE [--seconds N] [--api-base URL]
//!   serve-file FILE --port PORT   (tiny local Range server for tests)
//!   first-try [video_id] [--seconds N] [--ask-more]   (signed-out only)
//!
//! Live runs must be wrapped in the shared lock/scope by the caller. The binary
//! never logs cookies or media URLs.

#![allow(clippy::collapsible_if, clippy::field_reassign_with_default, clippy::useless_conversion)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ytm_native_audio::config::{NativeAudioConfig, OutputConfig, PolitenessConfig};
use ytm_native_audio::engine::NativeAudioEngine;
use ytm_native_audio::error::NativeAudioError;
use ytm_native_audio::resolver::{
    AudioCodec, ResolveRequest, ResolvedStream, StaticResolver, StreamResolver,
};

fn main() {
    // Tests start this program as the solver helper.
    if let Some(code) = ytm_native_audio::run_solver_helper_if_asked() {
        std::process::exit(i32::from(code));
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        eprintln!(
            "usage: ytm-native-audio-probe <resolve|play-url|play|check-list|serve-file|first-try> ..."
        );
        std::process::exit(2);
    }
    if args.iter().any(|arg| arg == "--session-stdin" || arg == "--account=session")
        || args.windows(2).any(|pair| pair[0] == "--account" && pair[1] != "signed-out")
    {
        println!(
            "{}",
            serde_json::json!({
                "ok": false,
                "error_label": "probe_signed_out_only",
                "error": "the probe is signed-out only; use the app's Test this engine button for the signed-in first try"
            })
        );
        std::process::exit(2);
    }
    let command = args[0].clone();
    let rest = &args[1..];
    let result = match command.as_str() {
        "resolve" => cmd_resolve(rest),
        "play-url" => cmd_play_url(rest),
        "play" => cmd_play(rest),
        "check-list" => cmd_check_list(rest),
        "serve-file" => cmd_serve_file(rest),
        "first-try" => cmd_first_try(rest),
        other => {
            eprintln!("unknown subcommand: {other}");
            std::process::exit(2);
        }
    };
    match result {
        Ok(code) => std::process::exit(code),
        Err(message) => {
            println!("{}", serde_json::json!({"ok": false, "error": message}));
            std::process::exit(2);
        }
    }
}

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.windows(2).find(|pair| pair[0] == name).map(|pair| pair[1].clone())
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg == name)
}

fn positional(args: &[String]) -> Option<String> {
    const VALUE_FLAGS: [&str; 9] = [
        "--max-seconds",
        "--url",
        "--mime",
        "--seconds",
        "--size",
        "--duration-ms",
        "--api-base",
        "--account",
        "--port",
    ];
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
            continue;
        }
        if arg.starts_with("--") {
            skip = VALUE_FLAGS.contains(&arg.as_str());
            continue;
        }
        return Some(arg.clone());
    }
    None
}

fn error_json(error: &NativeAudioError) -> serde_json::Value {
    let label = match error {
        NativeAudioError::Resolution(err) => err.label(),
        NativeAudioError::StreamRejected { .. } => "stream_rejected",
        NativeAudioError::StreamNetwork { .. } => "stream_network",
        NativeAudioError::Decode { .. } => "decode",
        NativeAudioError::Output { .. } => "output",
        NativeAudioError::Unavailable(_) => "unavailable",
        NativeAudioError::InvalidArgument { .. } => "invalid_argument",
        NativeAudioError::Unsupported { .. } => "unsupported",
        NativeAudioError::Cancelled => "cancelled",
    };
    serde_json::json!({
        "ok": false,
        "error_label": label,
        "error": ytm_native_audio::error::clean_detail(&error.to_string())
    })
}

fn build_config(args: &[String], output: OutputConfig) -> NativeAudioConfig {
    let mut config = NativeAudioConfig::default();
    config.output = output;
    config.politeness = PolitenessConfig::default();
    if let Some(base) = arg_value(args, "--api-base") {
        config.api_base_url = base;
        config.allow_insecure_loopback_tests = true;
    }
    if has_flag(args, "--allow-loopback") {
        config.allow_insecure_loopback_tests = true;
    }
    config
}

fn cmd_resolve(args: &[String]) -> Result<i32, String> {
    let video_id = positional(args).ok_or_else(|| "missing video id".to_owned())?;
    let config = build_config(args, OutputConfig::Null);
    let resolver = if config.allow_insecure_loopback_tests {
        Box::new(ytm_native_audio::resolver::InnerTubeResolver::new(
            config.api_base_url.clone(),
            true,
            config.politeness.clone(),
        )) as Box<dyn StreamResolver>
    } else {
        Box::new(ytm_native_audio::resolver::production_resolver(config.politeness.clone()))
            as Box<dyn StreamResolver>
    };
    let request = ResolveRequest {
        video_id: video_id.clone(),
        mode: config.account_mode,
        session: config.session.clone(),
        cancel: None,
        quality: Default::default(),
    };
    match resolver.resolve(&request) {
        Ok(stream) => {
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "video_id": stream.video_id,
                    "itag": stream.itag,
                    "codec": format!("{:?}", stream.codec),
                    "client": stream.client_label,
                    "signed_in": stream.signed_in,
                    "host": ytm_native_audio::error::url_host_for_diag(&stream.url),
                    "content_length": stream.content_length,
                    "duration_ms": stream.duration_ms,
                    "bitrate_bps": stream.bitrate_bps,
                })
            );
            Ok(0)
        }
        Err(error) => {
            println!("{}", error_json(&error));
            Ok(2)
        }
    }
}

fn cmd_play_url(args: &[String]) -> Result<i32, String> {
    let url = arg_value(args, "--url").ok_or_else(|| "missing --url".to_owned())?;
    let mime = arg_value(args, "--mime").unwrap_or_else(|| "audio/webm".to_owned());
    let seconds = arg_value(args, "--seconds").and_then(|v| v.parse::<f64>().ok()).unwrap_or(5.0);
    let output = parse_output(args);
    let duration_ms = arg_value(args, "--duration-ms").and_then(|v| v.parse::<u64>().ok());
    let stream = ResolvedStream {
        video_id: "local".to_owned(),
        url,
        itag: if mime.contains("mp4") { 140 } else { 251 },
        mime_type: mime.clone(),
        codec: if mime.contains("mp4") { AudioCodec::Aac } else { AudioCodec::Opus },
        bitrate_bps: None,
        content_length: arg_value(args, "--size").and_then(|v| v.parse::<u64>().ok()),
        duration_ms,
        client_label: "local",
        user_agent: "ytm-native-audio-probe".to_owned(),
        signed_in: false,
        obtained_at: Instant::now(),
        audio: Default::default(),
        is_live: false,
        hls: false,
    };
    let resolver = Arc::new(StaticResolver::ok(stream));
    let mut config = NativeAudioConfig::default();
    config.output = output;
    config.allow_insecure_loopback_tests = true;
    config.politeness = PolitenessConfig::for_tests();
    run_engine_play(config, resolver, "local", seconds)
}

fn cmd_play(args: &[String]) -> Result<i32, String> {
    let video_id = positional(args).ok_or_else(|| "missing video id".to_owned())?;
    let seconds = arg_value(args, "--seconds").and_then(|v| v.parse::<f64>().ok()).unwrap_or(10.0);
    let output = parse_output(args);
    let config = build_config(args, output);
    let engine = NativeAudioEngine::new(config);
    play_with_engine(engine, video_id, seconds)
}

fn parse_output(_args: &[String]) -> OutputConfig {
    // Playback output never writes decoded audio to a file.
    OutputConfig::Null
}

fn run_engine_play(
    config: NativeAudioConfig,
    resolver: Arc<dyn StreamResolver>,
    video_id: &str,
    seconds: f64,
) -> Result<i32, String> {
    let engine = NativeAudioEngine::with_resolver(config, resolver);
    play_with_engine(engine, video_id.to_owned(), seconds)
}

fn play_with_engine(
    engine: NativeAudioEngine,
    video_id: String,
    seconds: f64,
) -> Result<i32, String> {
    if let Err(error) = engine.start() {
        println!("{}", error_json(&error));
        return Ok(2);
    }
    if let Err(error) = engine.execute(ytm_core::Command::Navigate(
        ytm_core::command::NavigateTarget::video(video_id.clone()),
    )) {
        println!("{}", error_json(&NativeAudioError::from(error)));
        let _ = engine.shutdown();
        return Ok(2);
    }
    let started = Instant::now();
    let mut failure: Option<NativeAudioError> = None;
    while started.elapsed() < Duration::from_secs_f64(seconds) {
        std::thread::sleep(Duration::from_millis(50));
        if let Some(error) = engine.last_failure() {
            if engine.state().track_state == ytm_core::VideoState::Paused {
                failure = Some(error);
                break;
            }
        }
        if engine.metrics().ended {
            break;
        }
    }
    let metrics = engine.metrics();
    let notice = engine.stop_message();
    let fallback_count = engine.fallback_count();
    let preloaded = engine.preloaded_video_id();
    let state = engine.state();
    let _ = engine.shutdown();
    let ok = failure.is_none() && metrics.first_sound_ms.is_some();
    println!(
        "{}",
        serde_json::json!({
            "ok": ok,
            "video_id": video_id,
            "elapsed_secs": started.elapsed().as_secs_f64(),
            "first_sound_ms": metrics.first_sound_ms,
            "position_ms": metrics.position_ms,
            "pcm_frames": metrics.pcm_frames,
            "non_silent_frames": metrics.non_silent_frames,
            "peak": metrics.peak,
            "ended": metrics.ended,
            "track_state": format!("{:?}", state.track_state),
            "volume": state.volume,
            "preloaded": preloaded,
            "fallback_count": fallback_count,
            "notice": notice,
            "failure": failure.as_ref().map(error_json),
        })
    );
    Ok(if ok { 0 } else { 2 })
}

fn cmd_check_list(args: &[String]) -> Result<i32, String> {
    let file = positional(args).ok_or_else(|| "missing list file".to_owned())?;
    let seconds = arg_value(args, "--seconds").and_then(|v| v.parse::<f64>().ok()).unwrap_or(3.0);
    let text = std::fs::read_to_string(&file).map_err(|err| format!("list read: {err}"))?;
    let config = build_config(args, OutputConfig::Null);
    let engine = NativeAudioEngine::new(config);
    if let Err(error) = engine.start() {
        println!("{}", error_json(&error));
        return Ok(2);
    }
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut stopped = false;
    for (index, line) in text.lines().enumerate() {
        let video_id = line.trim();
        if video_id.is_empty() || video_id.starts_with('#') {
            continue;
        }
        if stopped {
            println!(
                "{}",
                serde_json::json!({"n": index + 1, "video_id": video_id, "ok": false, "error_label": "not_attempted", "error": "stopped after a block/account warning"})
            );
            continue;
        }
        let _ = engine.execute(ytm_core::Command::Navigate(
            ytm_core::command::NavigateTarget::video(video_id.to_owned()),
        ));
        let started = Instant::now();
        let mut outcome: Option<Result<(), NativeAudioError>> = None;
        while started.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(50));
            let metrics = engine.metrics();
            if metrics.first_sound_ms.is_some() {
                // Play for the requested proof window, then move on.
                std::thread::sleep(Duration::from_secs_f64(seconds.min(5.0)));
                outcome = Some(Ok(()));
                break;
            }
            if let Some(error) = engine.last_failure() {
                if engine.state().track_state == ytm_core::VideoState::Paused {
                    let stop = error.stop_signal().is_some();
                    outcome = Some(Err(error));
                    if stop {
                        stopped = true;
                    }
                    break;
                }
            }
            if engine.stop_message().is_some()
                && engine.state().track_state == ytm_core::VideoState::Paused
            {
                let error = engine.last_failure().unwrap_or(NativeAudioError::Resolution(
                    ytm_native_audio::error::ResolutionError::Stopped {
                        reason: engine.stop_message().unwrap_or_default(),
                    },
                ));
                stopped = true;
                outcome = Some(Err(error));
                break;
            }
        }
        match outcome {
            Some(Ok(())) => {
                passed += 1;
                let metrics = engine.metrics();
                println!(
                    "{}",
                    serde_json::json!({"n": index + 1, "video_id": video_id, "ok": true, "first_sound_ms": metrics.first_sound_ms, "peak": metrics.peak})
                );
            }
            Some(Err(error)) => {
                failed += 1;
                let mut value = error_json(&error);
                value["n"] = serde_json::json!(index + 1);
                value["video_id"] = serde_json::json!(video_id);
                println!("{value}");
            }
            None => {
                failed += 1;
                println!(
                    "{}",
                    serde_json::json!({"n": index + 1, "video_id": video_id, "ok": false, "error_label": "timeout", "error": "no first sound within 20 s"})
                );
            }
        }
    }
    let _ = engine.shutdown();
    eprintln!("passed={passed} failed={failed}");
    Ok(0)
}

const FIRST_TRY_TRACKS: [&str; 20] = [
    "fRyhqobl0sk",
    "l4L78W66kCI",
    "6xzN8Nt0Pok",
    "Do8oqR2TR1M",
    "uk7cRLaF66s",
    "U4kYXWcd4d8",
    "bpOSxM0rNPM",
    "MmZexg8sxyk",
    "opeETnB8m8w",
    "5MDhUi-pBXc",
    "iB9akTOC_-Q",
    "WwAzsoZ84cU",
    "8VKD-IlvibI",
    "6QbI1oey75w",
    "Z1Mm27q_a9I",
    "X0JEduvW0hQ",
    "sGvQLEPRAnA",
    "EIRrN0G-rQA",
    "na1TXJfPVMM",
    "j-V6TxIzVSQ",
];

fn app_data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("YTMD_USER_DATA").filter(|value| !value.is_empty()) {
        return PathBuf::from(dir);
    }
    ytm_core::identity::config_dir().unwrap_or_else(std::env::temp_dir)
}

fn first_try_stop_file() -> PathBuf {
    app_data_dir().join("native-audio-STOP")
}

fn cmd_first_try(args: &[String]) -> Result<i32, String> {
    let stop_file = first_try_stop_file();
    if stop_file.exists() {
        println!(
            "{}",
            serde_json::json!({
                "ok": false,
                "error_label": "stopped_for_good",
                "error": "first-try stopped earlier at a block/account warning; reset it deliberately in the app Settings after review"
            })
        );
        return Ok(2);
    }
    let first_id = positional(args).unwrap_or_else(|| FIRST_TRY_TRACKS[0].to_owned());
    let seconds = arg_value(args, "--seconds").and_then(|v| v.parse::<f64>().ok()).unwrap_or(10.0);
    let output = parse_output(args);
    let config = build_config(args, output);
    let engine = NativeAudioEngine::new(config);
    if let Err(error) = engine.start() {
        println!("{}", error_json(&NativeAudioError::from(error)));
        return Ok(2);
    }
    let mut ids: Vec<String> = vec![first_id];
    for id in FIRST_TRY_TRACKS.iter() {
        if ids.iter().any(|existing| existing == id) {
            continue;
        }
        ids.push((*id).to_owned());
    }
    let ask_more = has_flag(args, "--ask-more");
    let stdin = std::io::stdin();
    let mut index = 0usize;
    loop {
        let video_id = ids[index].clone();
        let _ = engine.execute(ytm_core::Command::Navigate(
            ytm_core::command::NavigateTarget::video(video_id.clone()),
        ));
        let started = Instant::now();
        let mut failure: Option<NativeAudioError> = None;
        while started.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(50));
            if let Some(error) = engine.last_failure()
                && engine.state().track_state == ytm_core::VideoState::Paused
            {
                failure = Some(error);
                break;
            }
            if engine.metrics().first_sound_ms.is_some() {
                break;
            }
        }
        let metrics = engine.metrics();
        let ok = failure.is_none() && metrics.first_sound_ms.is_some();
        if ok {
            let remaining = seconds.min(20.0);
            let started = Instant::now();
            while started.elapsed() < Duration::from_secs_f64(remaining) && !engine.metrics().ended
            {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        let metrics_after = engine.metrics();
        let state = engine.state();
        let notice = engine.stop_message();
        let result = serde_json::json!({
            "ok": ok,
            "video_id": video_id,
            "first_sound_ms": metrics_after.first_sound_ms,
            "position_ms": metrics_after.position_ms,
            "peak": metrics_after.peak,
            "non_silent_frames": metrics_after.non_silent_frames,
            "track_state": format!("{:?}", state.track_state),
            "fallback_count": engine.fallback_count(),
            "notice": notice,
            "failure": failure.as_ref().map(error_json),
        });
        println!("{result}");
        let stop_signal = failure.as_ref().is_some_and(|error| error.stop_signal().is_some())
            || engine.last_failure().is_some_and(|error| error.stop_signal().is_some());
        if stop_signal {
            if let Some(parent) = stop_file.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let mut file = std::fs::File::create(&stop_file).map_err(|e| e.to_string())?;
            use std::io::Write;
            let _ = writeln!(file, "stopped at {video_id}");
            let _ = engine.shutdown();
            return Ok(2);
        }
        // Stop the current playback before asking anything.
        let _ = engine.execute(ytm_core::Command::Pause);
        index += 1;
        if index >= ids.len() {
            let _ = engine.shutdown();
            return Ok(if ok { 0 } else { 2 });
        }
        if !ask_more {
            let _ = engine.shutdown();
            return Ok(if ok { 0 } else { 2 });
        }
        print!("Try next track {} ? [y/N] ", ids[index]);
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        if stdin.read_line(&mut answer).is_err() || answer.trim().eq_ignore_ascii_case("n") {
            let _ = engine.shutdown();
            return Ok(if ok { 0 } else { 2 });
        }
        if answer.trim().is_empty() {
            let _ = engine.shutdown();
            return Ok(if ok { 0 } else { 2 });
        }
    }
}

/// Tiny local HTTP Range server for tests (reads the file on demand).
fn cmd_serve_file(args: &[String]) -> Result<i32, String> {
    let file = positional(args).ok_or_else(|| "missing file".to_owned())?;
    let port = arg_value(args, "--port").and_then(|v| v.parse::<u16>().ok()).unwrap_or(0);
    let listener =
        std::net::TcpListener::bind(("127.0.0.1", port)).map_err(|err| format!("bind: {err}"))?;
    let addr = listener.local_addr().map_err(|err| format!("addr: {err}"))?;
    println!("listening on http://{addr}");
    let _ = std::io::stdout().flush();
    let path = Arc::new(PathBuf::from(file));
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let path = Arc::clone(&path);
        std::thread::spawn(move || {
            let _ = handle_range_connection(stream, &path);
        });
    }
    Ok(0)
}

fn handle_range_connection(mut stream: std::net::TcpStream, path: &Path) -> std::io::Result<()> {
    use std::io::{BufRead, BufReader, Seek, SeekFrom};
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut range_start: u64 = 0;
    let mut range_end: Option<u64> = None;
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some(value) = line.strip_prefix("Range: bytes=").or_else(|| {
            line.get(..13).filter(|p| p.eq_ignore_ascii_case("range: bytes=")).map(|_| &line[13..])
        }) {
            let value = value.trim();
            let (start, end) = value.split_once('-').unwrap_or((value, ""));
            range_start = start.parse().unwrap_or(0);
            if !end.is_empty() {
                range_end = end.parse().ok();
            }
        }
    }
    let file = std::fs::File::open(path)?;
    let total = file.metadata()?.len();
    let end = range_end.unwrap_or(total.saturating_sub(1)).min(total.saturating_sub(1));
    if range_start >= total {
        stream.write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n")?;
        return Ok(());
    }
    let length = end.saturating_sub(range_start) + 1;
    let header = format!(
        "HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {range_start}-{end}/{total}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(header.as_bytes())?;
    let mut file = file;
    file.seek(SeekFrom::Start(range_start))?;
    let mut remaining = length;
    let mut buffer = [0u8; 32 * 1024];
    while remaining > 0 {
        let want = remaining.min(buffer.len() as u64) as usize;
        let read = file.read(&mut buffer[..want])?;
        if read == 0 {
            break;
        }
        stream.write_all(&buffer[..read])?;
        remaining -= read as u64;
    }
    Ok(())
}

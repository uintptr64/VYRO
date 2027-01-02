//! YouTube player script: discovery, disk cache and the sandboxed solver.
//!
//! Ciphered formats carry a signature (`s`) and an `n` challenge that only
//! YouTube's own player script can answer. The vendored yt-dlp-ejs solver
//! (`vendor/yt-dlp-ejs`, see its NOTICE.md) parses that script and runs the two
//! functions inside QuickJS. Only plain ECMAScript builtins exist in the
//! context: no file, network, process or module APIs are registered, and each run
//! has memory, stack and wall-clock limits.
//!
//! The player script is the only code downloaded at run time. It is accepted
//! only from an exact YouTube host over HTTPS, without cookies. Nothing here
//! generates or replays attestation/PO tokens.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use crate::error::{ResolutionError, clean_detail};
use crate::http::{Http, HttpError};
use crate::trace;

/// Version of the vendored solver scripts (part of the cache file names).
pub const SOLVER_VERSION: &str = "0.9.0";
const SOLVER_LIB: &str = include_str!("../vendor/yt-dlp-ejs/yt.solver.lib.min.js");
const SOLVER_CORE: &str = include_str!("../vendor/yt-dlp-ejs/yt.solver.core.min.js");

/// Exact HTTPS hosts allowed to serve a player script.
pub const SCRIPT_HOSTS: [&str; 2] = ["www.youtube.com", "music.youtube.com"];

/// Ordinary desktop browser User-Agent for the public pages fetched here.
pub(crate) const PAGE_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36";

/// Player builds to try, smallest and best supported first (as yt-dlp does).
const PLAYER_VARIANTS: [(&str, &str); 2] =
    [("tv", "tv-player-ias.vflset/tv-player-ias.js"), ("main", "player_ias.vflset/en_US/base.js")];

/// Total size of the on-disk script cache.
const CACHE_MAX_BYTES: u64 = 24 * 1024 * 1024;
/// How long the current player version is trusted before asking again.
const VERSION_TTL: Duration = Duration::from_secs(6 * 3600);
/// How long a failed discovery is remembered, so tracks do not repeat it.
const FAILURE_TTL: Duration = Duration::from_secs(300);
/// Largest preprocessed player accepted from the solver.
const MAX_PREPARED_BYTES: usize = 8 * 1024 * 1024;

/// Limits for one sandboxed evaluation.
#[derive(Debug, Clone, Copy)]
pub struct ScriptLimits {
    /// Maximum script source size in bytes.
    pub max_script_bytes: usize,
    /// Maximum memory the QuickJS runtime may allocate.
    pub max_memory_bytes: usize,
    /// Maximum JavaScript stack size.
    pub max_stack_bytes: usize,
    /// Wall-clock execution limit for one solve.
    pub time_limit: Duration,
    /// Maximum accepted answer length in bytes.
    pub max_output_bytes: usize,
}

impl Default for ScriptLimits {
    fn default() -> Self {
        // Parsing a ~3 MB player into a syntax tree is the expensive step.
        Self {
            max_script_bytes: 8 * 1024 * 1024,
            max_memory_bytes: 768 * 1024 * 1024,
            max_stack_bytes: 16 * 1024 * 1024,
            time_limit: Duration::from_secs(90),
            max_output_bytes: 4096,
        }
    }
}

/// A player script ready for solving.
#[derive(Clone)]
pub struct PlayerScript {
    /// `<player id>-<variant>`.
    pub version: String,
    /// Script source.
    pub source: Arc<str>,
    /// `signatureTimestamp` sent with `/player` so the answer matches this script.
    pub signature_timestamp: Option<u32>,
}

impl std::fmt::Debug for PlayerScript {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlayerScript")
            .field("version", &self.version)
            .field("bytes", &self.source.len())
            .field("signature_timestamp", &self.signature_timestamp)
            .finish()
    }
}

impl PlayerScript {
    /// Builds a script value, reading `signatureTimestamp` from the source.
    pub fn new(version: impl Into<String>, source: impl Into<Arc<str>>) -> Self {
        let source = source.into();
        let signature_timestamp = find_signature_timestamp(&source);
        Self { version: version.into(), source, signature_timestamp }
    }
}

/// Answers for one format.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Solutions {
    /// Transformed signature, when one was asked for.
    pub sig: Option<String>,
    /// Transformed `n` value, when one was asked for.
    pub n: Option<String>,
}

/// Typed failures from the player-script sandbox.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScriptError {
    /// The script URL was not an exact HTTPS YouTube host.
    #[error("player script host not allowed: {reason}")]
    HostNotAllowed {
        /// Why the URL was rejected.
        reason: String,
    },
    /// The script was larger than the configured cap.
    #[error("player script too large ({bytes} bytes)")]
    TooLarge {
        /// Size seen.
        bytes: usize,
    },
    /// The wall-clock deadline expired inside the sandbox.
    #[error("player script timed out after {ms} ms")]
    Timeout {
        /// Deadline in milliseconds.
        ms: u64,
    },
    /// The sandbox hit its memory or stack limit.
    #[error("player script hit the sandbox limit: {detail}")]
    Limit {
        /// Short detail.
        detail: String,
    },
    /// The script threw or produced an unusable value.
    #[error("player script failed: {detail}")]
    Execution {
        /// Short detail (no script source, no cookies).
        detail: String,
    },
    /// Fetching the script failed.
    #[error("player script fetch failed: {detail}")]
    Fetch {
        /// Short detail.
        detail: String,
    },
    /// The response demanded an attestation / PO token; never generated here.
    #[error("attestation token required: {reason}")]
    AttestationRequired {
        /// Why.
        reason: String,
    },
}

/// A ciphered or `n`-challenged audio format selected by the resolver.
#[derive(Debug, Clone)]
pub struct CipherCandidate {
    /// Plain URL when only the `n` parameter needs solving.
    pub url: Option<String>,
    /// `signatureCipher` value when the URL needs a signature transformation.
    pub signature_cipher: Option<String>,
}

/// Result of solving a candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolvedUrl {
    /// Rewritten URL ready for a ranged request.
    pub url: String,
}

/// The solver seam used by the resolver.
pub trait ScriptSolver: Send + Sync {
    /// Fetches/derives the player script (cached by implementations).
    fn ensure_script(&self) -> Result<PlayerScript, ScriptError>;

    /// Answers the signature and/or `n` challenge with `script`.
    fn solve(
        &self,
        script: &PlayerScript,
        sig: Option<&str>,
        n: Option<&str>,
    ) -> Result<Solutions, ScriptError>;

    /// Solves a ciphered/`n` candidate. Returns a typed error if no solver can.
    fn solve_candidate(&self, candidate: &CipherCandidate) -> Result<SolvedUrl, ScriptError> {
        let script = self.ensure_script()?;
        let mut url = if let Some(url) = &candidate.url {
            url.clone()
        } else if let Some(cipher) = &candidate.signature_cipher {
            decode_signature_cipher(cipher)?
        } else {
            return Err(ScriptError::Execution {
                detail: "candidate has neither url nor signatureCipher".to_owned(),
            });
        };
        let n = query_param(&url, "n");
        let cipher = candidate.signature_cipher.as_deref().map(cipher_parts).transpose()?;
        let sig = cipher.as_ref().map(|(s, _)| s.as_str());
        let solved = self.solve(&script, sig, n.as_deref())?;
        if n.is_some() {
            let value = solved.n.ok_or_else(|| missing("n"))?;
            url = replace_query_param(&url, "n", &value);
        }
        if let Some((_, sp)) = &cipher {
            let value = solved.sig.ok_or_else(|| missing("signature"))?;
            url = replace_or_append_query_param(&url, sp, &value);
        }
        Ok(SolvedUrl { url })
    }
}

fn missing(what: &str) -> ScriptError {
    ScriptError::Execution { detail: format!("solver returned no {what}") }
}

/// Validates that a player script URL is HTTPS on an exact YouTube host.
pub fn validate_script_url(url: &str) -> Result<(), ScriptError> {
    let Some((scheme, host, port)) = crate::session::parse_origin(url) else {
        return Err(ScriptError::HostNotAllowed { reason: "malformed URL".to_owned() });
    };
    if scheme != "https" || port != 443 {
        return Err(ScriptError::HostNotAllowed {
            reason: "player script URL must be HTTPS on port 443".to_owned(),
        });
    }
    if !SCRIPT_HOSTS.contains(&host.as_str()) {
        return Err(ScriptError::HostNotAllowed {
            reason: format!("host {host} is not an exact YouTube host"),
        });
    }
    Ok(())
}

type Fetch = Arc<dyn Fn(&str, usize) -> Result<String, HttpError> + Send + Sync>;

#[derive(Default)]
struct Cached {
    script: Option<(Instant, PlayerScript)>,
    failure: Option<(Instant, ScriptError)>,
    /// Preprocessed player of one version: much cheaper to run again.
    prepared: Option<(String, Arc<str>)>,
}

/// The QuickJS-backed runner.
pub struct QuickJsRunner {
    fetch: Fetch,
    limits: ScriptLimits,
    script_url: Option<String>,
    cache_dir: Option<PathBuf>,
    /// Only this player variant; `None` takes the first that exists.
    variant: Option<&'static str>,
    cached: Mutex<Cached>,
}

impl QuickJsRunner {
    /// Creates a runner that fetches the player script from an exact YouTube host.
    pub fn new(http: Http, limits: ScriptLimits) -> Self {
        Self::with_fetch(move |url, max| http.get_text_as(url, max, PAGE_USER_AGENT), limits)
    }

    /// Creates a runner with a replaceable fetcher (tests use synthetic pages).
    pub fn with_fetch(
        fetch: impl Fn(&str, usize) -> Result<String, HttpError> + Send + Sync + 'static,
        limits: ScriptLimits,
    ) -> Self {
        Self {
            fetch: Arc::new(fetch),
            limits,
            script_url: None,
            cache_dir: None,
            variant: None,
            cached: Mutex::new(Cached::default()),
        }
    }

    /// Fixes the script URL (still validated on fetch).
    pub fn with_script_url(mut self, url: impl Into<String>) -> Self {
        self.script_url = Some(url.into());
        self
    }

    /// Caches scripts by version in `dir`, bounded in total size.
    pub fn with_cache_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.cache_dir = dir;
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Cached> {
        self.cached.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn get(&self, url: &str, max: usize) -> Result<String, ScriptError> {
        validate_script_url(url)?;
        let started = Instant::now();
        let result = (self.fetch)(url, max);
        let status = match &result {
            Ok(_) => "200".to_owned(),
            Err(HttpError::Status { status, .. }) => status.to_string(),
            Err(HttpError::Network(_)) => "network error".to_owned(),
        };
        // Path only: these are public, unsigned URLs, but keep the log uniform.
        trace::stage(format_args!(
            "stage=script-fetch status={status} ms={}",
            started.elapsed().as_millis()
        ));
        let text = result.map_err(|err| ScriptError::Fetch { detail: format_http_error(&err) })?;
        if text.len() > max {
            return Err(ScriptError::TooLarge { bytes: text.len() });
        }
        Ok(text)
    }

    /// Current player id from `iframe_api`, or from the YouTube Music page.
    fn player_id(&self) -> Result<String, ScriptError> {
        let max = 4 * 1024 * 1024;
        let first = self.get("https://www.youtube.com/iframe_api", max);
        if let Ok(text) = &first
            && let Some(id) = find_player_id(text)
        {
            return Ok(id);
        }
        // A refusal is final; only an unreadable answer is worth a second page.
        if let Err(error) = &first
            && is_refusal(error)
        {
            return Err(error.clone());
        }
        let page = self.get("https://music.youtube.com/", max)?;
        find_player_id(&page).ok_or_else(|| ScriptError::Fetch {
            detail: "no player script version in iframe_api or the music page".to_owned(),
        })
    }

    fn discover_and_fetch(&self) -> Result<PlayerScript, ScriptError> {
        let max = self.limits.max_script_bytes;
        if let Some(url) = &self.script_url {
            let version = find_player_id(url).unwrap_or_else(|| "fixed".to_owned());
            return Ok(PlayerScript::new(version, self.get(url, max)?));
        }
        let id = self.player_id()?;
        let wanted = |variant: &str| self.variant.is_none_or(|only| only == variant);
        for (variant, _) in PLAYER_VARIANTS.iter().filter(|entry| wanted(entry.0)) {
            let version = format!("{id}-{variant}");
            if let Some(source) = self.read_cache(&format!("{version}.js")) {
                return Ok(PlayerScript::new(version, source));
            }
        }
        let mut last = missing("player script");
        for (variant, path) in PLAYER_VARIANTS.into_iter().filter(|entry| wanted(entry.0)) {
            let version = format!("{id}-{variant}");
            match self.get(&format!("https://www.youtube.com/s/player/{id}/{path}"), max) {
                Ok(source) => {
                    self.write_cache(&format!("{version}.js"), &source);
                    return Ok(PlayerScript::new(version, source));
                }
                Err(error) if matches!(&error, ScriptError::Fetch { detail } if detail == "HTTP 404") =>
                {
                    last = error;
                }
                Err(error) => return Err(error),
            }
        }
        Err(last)
    }

    fn read_cache(&self, name: &str) -> Option<String> {
        let path = self.cache_dir.as_ref()?.join(name);
        let size = std::fs::metadata(&path).ok()?.len();
        if size == 0 || size > self.limits.max_script_bytes as u64 {
            return None;
        }
        std::fs::read_to_string(path).ok()
    }

    fn write_cache(&self, name: &str, text: &str) {
        let Some(dir) = &self.cache_dir else { return };
        let temp = dir.join(format!("{name}.tmp"));
        let written = std::fs::create_dir_all(dir)
            .and_then(|()| std::fs::write(&temp, text))
            .and_then(|()| std::fs::rename(&temp, dir.join(name)));
        if let Err(error) = written {
            trace::stage(format_args!("stage=script-cache write failed: {}", error.kind()));
            let _ = std::fs::remove_file(temp);
            return;
        }
        prune_cache(dir, CACHE_MAX_BYTES);
    }

    /// Uses the web player (`main`), whose timestamp belongs to the web clients.
    pub fn with_web_player(mut self) -> Self {
        self.variant = Some("main");
        self
    }

    /// Whether the current player version is already looked up and preprocessed.
    pub fn is_prepared(&self) -> bool {
        let version = self
            .lock()
            .script
            .as_ref()
            .filter(|(at, _)| at.elapsed() < VERSION_TTL)
            .map(|(_, script)| script.version.clone());
        version.is_some_and(|version| self.prepared(&version).is_some())
    }

    /// Looks the player up and preprocesses it (once per player version).
    pub fn prepare_player(&self) -> Result<(), ScriptError> {
        let script = self.ensure_script()?;
        // Also when it is prepared already: this loads it into the helper, so
        // the first song does not pay for that.
        if self.prepared(&script.version).is_some() {
            let (sig, n) = ("A".repeat(104), "Ab3_dE6-gH9jKl2m");
            self.solve(&script, Some(&sig), Some(n))?;
        } else {
            // Made-up challenges: only the preprocessed result is wanted.
            let sig = "A".repeat(104);
            self.solve(&script, Some(&sig), Some("Ab3_dE6-gH9jKl2m"))?;
        }
        Ok(())
    }

    fn prepared(&self, version: &str) -> Option<Arc<str>> {
        if let Some((cached, source)) = &self.lock().prepared
            && cached == version
        {
            return Some(Arc::clone(source));
        }
        let file = self.read_cache(&format!("{version}.ejs-{SOLVER_VERSION}.js"))?;
        unseal(&file).map(Into::into)
    }
}

/// A first line with the hash of the rest, so a damaged or altered file is
/// prepared again instead of being run.
fn seal(text: &str) -> String {
    format!("//{}\n{text}", digest(text))
}

fn unseal(file: &str) -> Option<&str> {
    let (head, text) = file.strip_prefix("//")?.split_once('\n')?;
    (head == digest(text)).then_some(text)
}

fn digest(text: &str) -> String {
    let hash = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    hash.as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Removes the oldest files until the cache fits `max_bytes`.
fn prune_cache(dir: &Path, max_bytes: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            let path = entry.path();
            let ours = path.extension().is_some_and(|ext| ext == "js" || ext == "tmp");
            (meta.is_file() && ours)
                .then(|| (meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len(), path))
        })
        .collect();
    files.sort_by_key(|file| std::cmp::Reverse(file.0));
    let mut total = 0u64;
    for (_, size, path) in files {
        total = total.saturating_add(size);
        if total > max_bytes {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn is_refusal(error: &ScriptError) -> bool {
    matches!(error, ScriptError::Fetch { detail }
        if matches!(detail.as_str(), "HTTP 401" | "HTTP 403" | "HTTP 429"))
}

impl ScriptSolver for QuickJsRunner {
    fn ensure_script(&self) -> Result<PlayerScript, ScriptError> {
        {
            let cached = self.lock();
            if let Some((at, script)) = &cached.script
                && at.elapsed() < VERSION_TTL
            {
                return Ok(script.clone());
            }
            if let Some((at, error)) = &cached.failure
                && at.elapsed() < FAILURE_TTL
            {
                return Err(error.clone());
            }
        }
        let result = self.discover_and_fetch();
        let mut cached = self.lock();
        match &result {
            Ok(script) => {
                trace::stage(format_args!(
                    "stage=script version={} bytes={} sts={:?}",
                    script.version,
                    script.source.len(),
                    script.signature_timestamp
                ));
                cached.script = Some((Instant::now(), script.clone()));
                cached.failure = None;
            }
            Err(error) => {
                trace::stage(format_args!("stage=script failed: {error}"));
                // A network failure may only be a cancelled request (track
                // skipped during the download): never remember it.
                let network = matches!(error, ScriptError::Fetch { detail }
                    if detail.starts_with("network"));
                cached.failure = (!network).then(|| (Instant::now(), error.clone()));
            }
        }
        result
    }

    fn solve(
        &self,
        script: &PlayerScript,
        sig: Option<&str>,
        n: Option<&str>,
    ) -> Result<Solutions, ScriptError> {
        if sig.is_none() && n.is_none() {
            return Ok(Solutions::default());
        }
        if script.source.len() > self.limits.max_script_bytes {
            return Err(ScriptError::TooLarge { bytes: script.source.len() });
        }
        for challenge in [sig, n].into_iter().flatten() {
            if challenge.len() > self.limits.max_output_bytes {
                return Err(ScriptError::Execution { detail: "challenge too long".to_owned() });
            }
        }
        let started = Instant::now();
        let prepared = self.prepared(&script.version);
        let cached = prepared.is_some();
        let source = prepared.unwrap_or_else(|| Arc::clone(&script.source));
        let (limits, sig_in, n_in) = (self.limits, sig.map(str::to_owned), n.map(str::to_owned));
        let result = crate::solver_helper::solve(
            source,
            cached,
            cached.then_some(script.version.as_str()),
            sig_in,
            n_in,
            limits,
            self.cache_dir.as_ref().map(|dir| {
                dir.join(format!("{}.nocompact-{}", script.version, env!("CARGO_PKG_VERSION")))
            }),
        );
        let outcome = match &result {
            Ok(_) => "ok".to_owned(),
            Err(error) => format!("failed: {error}"),
        };
        trace::stage(format_args!(
            "stage=solve version={} sig={} n={} preprocessed={cached} ms={} {outcome}",
            script.version,
            sig.is_some(),
            n.is_some(),
            started.elapsed().as_millis()
        ));
        let (solutions, fresh) = result?;
        if let Some(fresh) = fresh {
            self.write_cache(&format!("{}.ejs-{SOLVER_VERSION}.js", script.version), &seal(&fresh));
            self.lock().prepared = Some((script.version.clone(), fresh.into()));
        }
        Ok(solutions)
    }
}

/// One solve in this process (the helper's work, or the fallback without one).
pub(crate) fn solve_here(
    source: Arc<str>,
    preprocessed: bool,
    sig: Option<String>,
    n: Option<String>,
    limits: ScriptLimits,
) -> Result<(Solutions, Option<String>), ScriptError> {
    on_solver_thread(limits, move || solve_in_sandbox(&source, preprocessed, sig, n, limits))
}

/// Runs `work` on a thread whose stack is larger than the QuickJS stack limit
/// (parsing a player recurses deeply).
fn on_solver_thread<T: Send + 'static>(
    limits: ScriptLimits,
    work: impl FnOnce() -> Result<T, ScriptError> + Send + 'static,
) -> Result<T, ScriptError> {
    std::thread::Builder::new()
        .name("ytm-native-solver".to_owned())
        .stack_size(limits.max_stack_bytes.saturating_mul(2).max(4 * 1024 * 1024))
        .spawn(work)
        .map_err(|err| ScriptError::Execution { detail: format!("solver thread: {}", err.kind()) })?
        .join()
        .map_err(|_| ScriptError::Execution { detail: "solver thread failed".to_owned() })?
}

/// Only one solver runs at a time in the process; each needs a lot of memory.
static SOLVER_GATE: Mutex<()> = Mutex::new(());

fn solve_in_sandbox(
    source: &str,
    preprocessed: bool,
    sig: Option<String>,
    n: Option<String>,
    limits: ScriptLimits,
) -> Result<(Solutions, Option<String>), ScriptError> {
    let requests: Vec<Value> = [("sig", &sig), ("n", &n)]
        .into_iter()
        .filter_map(|(kind, value)| {
            value.as_ref().map(|value| json!({"type": kind, "challenges": [value]}))
        })
        .collect();
    let requests = Value::Array(requests);
    let field = if preprocessed { "preprocessed_player" } else { "player" };
    let kind = if preprocessed { "preprocessed" } else { "player" };
    let call = format!(
        "var __out = jsc.default({{type: '{kind}', {field}: __player, output_preprocessed: true, requests: {requests}}});"
    );
    let _one_at_a_time = SOLVER_GATE.lock().unwrap_or_else(|p| p.into_inner());
    let (responses, fresh) = with_sandbox(limits, "solver", |ctx| {
        ctx.globals().set("__player", source)?;
        eval_sloppy::<()>(ctx, SOLVER_LIB)?;
        eval_sloppy::<()>(
            ctx,
            "function require(name){var r=(lib.lib||lib)[name];if(!r)throw new Error('missing library');return r;} if(typeof structuredClone!=='function'){globalThis.structuredClone=function(x){return JSON.parse(JSON.stringify(x))}}",
        )?;
        eval_sloppy::<()>(ctx, SOLVER_CORE)?;
        eval_sloppy::<()>(ctx, &call)?;
        let responses: String = eval_sloppy(ctx, "JSON.stringify(__out.responses)")?;
        let fresh: String = eval_sloppy(ctx, "__out.preprocessed_player || ''")?;
        Ok((responses, fresh))
    })?;
    if responses.len() > 64 * 1024 || fresh.len() > MAX_PREPARED_BYTES {
        return Err(ScriptError::Execution { detail: "solver output too long".to_owned() });
    }
    let responses: Vec<Value> = serde_json::from_str(&responses)
        .map_err(|_| ScriptError::Execution { detail: "solver answer unreadable".to_owned() })?;
    let mut answers = responses.iter();
    let mut take = |kind: &str,
                    challenge: &Option<String>|
     -> Result<Option<String>, ScriptError> {
        let Some(challenge) = challenge else { return Ok(None) };
        let answer = answers.next().ok_or_else(|| missing(kind))?;
        if answer["type"] != "result" {
            let why = answer["error"].as_str().unwrap_or("unknown").lines().next().unwrap_or("");
            return Err(ScriptError::Execution {
                detail: format!("{kind}: {}", clean_detail(why)),
            });
        }
        let value = answer["data"][challenge.as_str()].as_str().ok_or_else(|| missing(kind))?;
        checked(kind, challenge, value, limits).map(Some)
    };
    let sig = take("sig", &sig)?;
    let n = take("n", &n)?;
    Ok((Solutions { sig, n }, (!preprocessed && !fresh.is_empty()).then_some(fresh)))
}

/// An answer is taken only if it looks like one.
fn checked(
    kind: &str,
    challenge: &str,
    value: &str,
    limits: ScriptLimits,
) -> Result<String, ScriptError> {
    let plain = value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '=' | '.' | '%' | '+' | '/'));
    if value.is_empty() || value == challenge || value.len() > limits.max_output_bytes || !plain {
        return Err(ScriptError::Execution { detail: format!("{kind} output failed validation") });
    }
    Ok(value.to_owned())
}

/// A prepared player kept loaded in its own sandbox, ready to be called.
pub(crate) struct Loaded {
    context: rquickjs::Context,
    runtime: rquickjs::Runtime,
    /// When the running call is interrupted, in ms after `born`.
    deadline: Arc<std::sync::atomic::AtomicU64>,
    born: Instant,
    /// Loaded from bytecode a process of its own compiled.
    pub(crate) compact: bool,
}

impl Loaded {
    /// With `compiler` (the argument that makes this executable compile), the
    /// player is parsed in a process that ends afterwards, and only its
    /// bytecode is loaded here: the parser's memory is not kept. Whatever goes
    /// wrong with that, it is loaded from source as before.
    pub(crate) fn new(
        source: &str,
        limits: ScriptLimits,
        compiler: Option<&str>,
    ) -> Result<Self, ScriptError> {
        if let Some(argument) = compiler
            && let Ok(code) = ytm_jsbytecode::compile_in_child(
                argument,
                &["(function(_result){\n", source, "\n})"],
            )
        {
            let loaded = Self::with(limits, true, |ctx| {
                ytm_jsbytecode::define(ctx, c"__make", &code)?;
                eval_sloppy::<()>(
                    ctx,
                    "var __solvers={n:null,sig:null}; __make(__solvers); delete globalThis.__make;",
                )
            });
            if loaded.is_ok() {
                return loaded;
            }
        }
        Self::with(limits, false, |ctx| {
            ctx.globals().set("__player", source)?;
            eval_sloppy::<()>(
                ctx,
                "var __solvers={n:null,sig:null}; Function('_result', __player)(__solvers); delete globalThis.__player;",
            )
        })
    }

    fn with(
        limits: ScriptLimits,
        compact: bool,
        load: impl for<'js> FnOnce(&rquickjs::Ctx<'js>) -> rquickjs::Result<()>,
    ) -> Result<Self, ScriptError> {
        let failed = |detail: String| ScriptError::Execution { detail };
        let runtime = rquickjs::Runtime::new().map_err(|err| failed(format!("runtime: {err}")))?;
        runtime.set_memory_limit(limits.max_memory_bytes);
        runtime.set_max_stack_size(limits.max_stack_bytes);
        let born = Instant::now();
        let deadline = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
        let until = Arc::clone(&deadline);
        runtime.set_interrupt_handler(Some(Box::new(move || {
            born.elapsed().as_millis() as u64 >= until.load(std::sync::atomic::Ordering::Relaxed)
        })));
        let context =
            rquickjs::Context::full(&runtime).map_err(|err| failed(format!("context: {err}")))?;
        let loaded = Self { context, runtime, deadline, born, compact };
        loaded.run(limits, load)?;
        loaded.runtime.run_gc();
        Ok(loaded)
    }

    fn run<T>(
        &self,
        limits: ScriptLimits,
        work: impl for<'js> FnOnce(&rquickjs::Ctx<'js>) -> rquickjs::Result<T>,
    ) -> Result<T, ScriptError> {
        let until = self.born.elapsed() + limits.time_limit;
        self.deadline.store(until.as_millis() as u64, std::sync::atomic::Ordering::Relaxed);
        self.context.with(|ctx| {
            work(&ctx).map_err(|error| {
                let _ = ctx.catch();
                ScriptError::Execution { detail: format!("loaded player: {error}") }
            })
        })
    }

    pub(crate) fn solve(
        &self,
        sig: Option<String>,
        n: Option<String>,
        limits: ScriptLimits,
    ) -> Result<Solutions, ScriptError> {
        let call = |kind: &str, challenge: Option<String>| {
            let Some(challenge) = challenge else { return Ok(None) };
            let value: String = self.run(limits, |ctx| {
                ctx.globals().set("__c", challenge.as_str())?;
                eval_sloppy(ctx, &format!("String(__solvers.{kind}(__c))"))
            })?;
            checked(kind, &challenge, &value, limits).map(Some)
        };
        Ok(Solutions { sig: call("sig", sig)?, n: call("n", n)? })
    }

    pub(crate) fn heap_kb(&self) -> i64 {
        self.runtime.memory_usage().malloc_size / 1024
    }
}

fn format_http_error(error: &HttpError) -> String {
    match error {
        HttpError::Network(detail) => format!("network: {detail}"),
        HttpError::Status { status, .. } => format!("HTTP {status}"),
    }
}

/// Test/fixture solver holding a synthetic player script in memory.
pub struct StaticScriptSolver {
    /// Script source returned by `ensure_script`.
    pub script: String,
    /// Evaluations run (for tests).
    pub calls: Mutex<usize>,
}

impl StaticScriptSolver {
    /// Wraps a synthetic script.
    pub fn new(script: impl Into<String>) -> Self {
        Self { script: script.into(), calls: Mutex::new(0) }
    }
}

impl ScriptSolver for StaticScriptSolver {
    fn ensure_script(&self) -> Result<PlayerScript, ScriptError> {
        Ok(PlayerScript::new("static", self.script.as_str()))
    }

    fn solve(
        &self,
        script: &PlayerScript,
        sig: Option<&str>,
        n: Option<&str>,
    ) -> Result<Solutions, ScriptError> {
        *self.calls.lock().unwrap_or_else(|p| p.into_inner()) += 1;
        QuickJsRunner::with_fetch(
            |_, _| Err(HttpError::network("static solver does not fetch")),
            ScriptLimits::default(),
        )
        .solve(script, sig, n)
    }
}

fn eval_sloppy<'js, T: rquickjs::FromJs<'js>>(
    ctx: &rquickjs::Ctx<'js>,
    code: &str,
) -> rquickjs::Result<T> {
    let mut options = rquickjs::context::EvalOptions::default();
    options.strict = false;
    ctx.eval_with_options(code, options)
}

/// Runs `code` in a fresh QuickJS context with memory/stack/time limits.
pub fn run_sandbox(
    code: &str,
    limits: ScriptLimits,
    kind: &'static str,
) -> Result<String, ScriptError> {
    let code = code.to_owned();
    let value = on_solver_thread(limits, move || {
        with_sandbox(limits, kind, |ctx| ctx.eval::<String, _>(code))
    })?;
    if value.len() > limits.max_output_bytes {
        return Err(ScriptError::Execution { detail: "output too long".to_owned() });
    }
    Ok(value)
}

fn with_sandbox<T>(
    limits: ScriptLimits,
    kind: &'static str,
    run: impl for<'js> FnOnce(&rquickjs::Ctx<'js>) -> rquickjs::Result<T>,
) -> Result<T, ScriptError> {
    let timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let deadline = Instant::now() + limits.time_limit;
    let timeout_flag = Arc::clone(&timed_out);
    let runtime = rquickjs::Runtime::new()
        .map_err(|err| ScriptError::Execution { detail: format!("runtime: {err}") })?;
    runtime.set_memory_limit(limits.max_memory_bytes);
    runtime.set_max_stack_size(limits.max_stack_bytes);
    runtime.set_interrupt_handler(Some(Box::new(move || {
        if Instant::now() >= deadline {
            timeout_flag.store(true, std::sync::atomic::Ordering::Relaxed);
            true
        } else {
            false
        }
    })));
    let context = rquickjs::Context::full(&runtime).map_err(|err| match err {
        rquickjs::Error::Allocation => {
            ScriptError::Limit { detail: "context allocation failed".to_owned() }
        }
        other => ScriptError::Execution { detail: format!("context: {other}") },
    })?;
    let (result, exception_text): (Result<T, rquickjs::Error>, Option<String>) =
        context.with(|ctx| {
            let result = run(&ctx);
            let exception = if result.is_err() {
                let value = ctx.catch();
                let message = value
                    .as_object()
                    .and_then(|object| object.get::<_, rquickjs::String<'_>>("message").ok())
                    .and_then(|s| s.to_string().ok());
                message.or_else(|| value.as_string().and_then(|s| s.to_string().ok())).or_else(
                    || {
                        ctx.json_stringify(value.clone())
                            .ok()
                            .flatten()
                            .and_then(|s| s.to_string().ok())
                    },
                )
            } else {
                None
            };
            (result, exception)
        });
    if timed_out.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(ScriptError::Timeout { ms: limits.time_limit.as_millis() as u64 });
    }
    match result {
        Ok(value) => Ok(value),
        Err(err) => {
            let mut text = err.to_string();
            if let Some(exception) = exception_text {
                text.push_str(&exception);
            }
            let lower = text.to_ascii_lowercase();
            if lower.contains("out of memory")
                || lower.contains("allocation")
                || lower.contains("memory limit")
            {
                return Err(ScriptError::Limit { detail: format!("{kind}: memory limit") });
            }
            if lower.contains("stack") {
                return Err(ScriptError::Limit { detail: format!("{kind}: stack limit") });
            }
            Err(ScriptError::Execution { detail: clean_detail(&format!("{kind}: {text}")) })
        }
    }
}

/// The player id (8+ hex digits) in any documented form of the script URL:
/// plain, JSON-escaped (`\\/`) or `\\u002F`.
fn find_player_id(text: &str) -> Option<String> {
    let text = text.replace("\\/", "/").replace("\\u002F", "/").replace("\\u002f", "/");
    text.match_indices("/s/player/").find_map(|(at, marker)| {
        let rest = &text[at + marker.len()..];
        let end = rest.find('/')?;
        let id = &rest[..end];
        ((8..=16).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| id.to_owned())
    })
}

/// `signatureTimestamp:20123` (or `sts:20123`) in the player source.
fn find_signature_timestamp(source: &str) -> Option<u32> {
    ["signatureTimestamp", "sts"].into_iter().find_map(|key| {
        source.match_indices(key).find_map(|(at, _)| {
            let inside_word = source[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
            if inside_word {
                return None;
            }
            let rest = source[at + key.len()..].trim_start().strip_prefix(':')?.trim_start();
            let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
            (5..=8).contains(&end).then(|| rest[..end].parse().ok()).flatten()
        })
    })
}

fn query_pairs(url: &str) -> Vec<(String, String)> {
    let Some((_, query)) = url.split_once('?') else { return Vec::new() };
    query
        .split('&')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            Some((percent_decode(key), percent_decode(value)))
        })
        .collect()
}

fn query_param(url: &str, name: &str) -> Option<String> {
    query_pairs(url)
        .into_iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
        .filter(|value| !value.is_empty())
}

fn replace_query_param(url: &str, name: &str, value: &str) -> String {
    let Some((base, query)) = url.split_once('?') else { return url.to_owned() };
    let pairs: Vec<String> = query
        .split('&')
        .map(|pair| {
            let key = pair.split_once('=').map(|(k, _)| k).unwrap_or(pair);
            if percent_decode(key) == name {
                format!("{key}={}", percent_encode(value))
            } else {
                pair.to_owned()
            }
        })
        .collect();
    format!("{base}?{}", pairs.join("&"))
}

fn replace_or_append_query_param(url: &str, name: &str, value: &str) -> String {
    let pair = format!("{}={}", percent_encode(name), percent_encode(value));
    if url.contains(&format!("?{name}=")) || url.contains(&format!("&{name}=")) {
        replace_query_param(url, name, value)
    } else if url.contains('?') {
        format!("{url}&{pair}")
    } else {
        format!("{url}?{pair}")
    }
}

fn cipher_parts(cipher: &str) -> Result<(String, String), ScriptError> {
    let mut s = None;
    let mut sp = "signature".to_owned();
    for pair in cipher.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match key {
            "s" => s = Some(percent_decode(value)),
            "sp" => sp = percent_decode(value),
            _ => {}
        }
    }
    let s = s.ok_or_else(|| ScriptError::Execution {
        detail: "signatureCipher has no s parameter".to_owned(),
    })?;
    Ok((s, sp))
}

fn decode_signature_cipher(cipher: &str) -> Result<String, ScriptError> {
    for pair in cipher.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "url" {
            let url = percent_decode(value);
            if url.starts_with("https://") || url.starts_with("http://") {
                return Ok(url);
            }
        }
    }
    Err(ScriptError::Execution { detail: "signatureCipher has no url".to_owned() })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hi = hex(bytes[i + 1]);
                let lo = hex(bytes[i + 2]);
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    out.push(hi * 16 + lo);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push_str(&format!("{byte:02X}"));
        }
    }
    out
}

/// Maps a script failure to a typed resolution error.
pub fn script_error_to_resolution(error: ScriptError, client: &'static str) -> ResolutionError {
    match error {
        ScriptError::AttestationRequired { reason } => {
            ResolutionError::AttestationRequired { reason }
        }
        ScriptError::HostNotAllowed { reason } => ResolutionError::ScriptFailed {
            client,
            detail: clean_detail(&format!("script host rejected: {reason}")),
        },
        ScriptError::Timeout { ms } => {
            ResolutionError::ScriptFailed { client, detail: format!("script time limit ({ms} ms)") }
        }
        ScriptError::Limit { detail } => ResolutionError::ScriptFailed {
            client,
            detail: clean_detail(&format!("script limit: {detail}")),
        },
        ScriptError::TooLarge { bytes } => ResolutionError::ScriptFailed {
            client,
            detail: format!("script too large ({bytes} bytes)"),
        },
        ScriptError::Fetch { detail } => {
            let status = detail.strip_prefix("HTTP ").and_then(|text| text.parse::<u16>().ok());
            match status {
                Some(401) => ResolutionError::LoginRequired {
                    reason: "player script fetch required login".to_owned(),
                },
                Some(403) => ResolutionError::Blocked {
                    reason: "player script fetch was refused (HTTP 403)".to_owned(),
                },
                Some(429) => ResolutionError::RateLimited { retry_after_secs: None },
                _ => ResolutionError::ScriptFailed {
                    client,
                    detail: clean_detail(&format!("script fetch: {detail}")),
                },
            }
        }
        ScriptError::Execution { detail } => ResolutionError::ScriptFailed {
            client,
            detail: clean_detail(&format!("script execution: {detail}")),
        },
    }
}

/// Extracts an `n` challenge from a response reason or script metadata, if any.
pub fn attestation_reason(response: &Value) -> Option<String> {
    let reason = response
        .get("playabilityStatus")
        .and_then(|value| value.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let lower = reason.to_ascii_lowercase();
    if lower.contains("attestation")
        || lower.contains("po token")
        || lower.contains("proof of origin")
        || lower.contains("stream protection")
    {
        return Some(reason.to_owned());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Single `(function(){..}).call(this)` wrapper, literal `"alr","yes"`.
    const GEN_IIFE: &str = include_str!("../tests/fixtures/player_iife.js");
    /// `var _yt_player={};(function(g){..})(_yt_player)` form.
    const GEN_NAMESPACE: &str = include_str!("../tests/fixtures/player_namespace.js");
    /// Strings hidden in a `split` pool (newer obfuscation).
    const GEN_POOL: &str = include_str!("../tests/fixtures/player_pool.js");

    #[test]
    fn script_urls_only_accept_exact_youtube_https_hosts() {
        assert!(validate_script_url("https://www.youtube.com/s/player/abc/base.js").is_ok());
        assert!(validate_script_url("https://music.youtube.com/s/player/abc/base.js").is_ok());
        assert!(validate_script_url("http://www.youtube.com/s/player/abc/base.js").is_err());
        assert!(validate_script_url("https://www.youtube.com:8443/x.js").is_err());
        assert!(validate_script_url("https://evil.youtube.com/x.js").is_err());
        assert!(validate_script_url("https://www.youtube.com.evil.test/x.js").is_err());
        assert!(validate_script_url("https://www.youtube.com@evil.test/x.js").is_err());
        assert!(validate_script_url("https://www.youtube.com/iframe_api").is_ok());
    }

    #[test]
    fn solver_handles_several_script_generations() {
        for (name, source, sts) in [
            ("iife", GEN_IIFE, 20100),
            ("namespace", GEN_NAMESPACE, 20200),
            ("pool", GEN_POOL, 20300),
        ] {
            let solver = StaticScriptSolver::new(source);
            let script = solver.ensure_script().unwrap();
            assert_eq!(script.signature_timestamp, Some(sts), "{name}");
            let solved = solver.solve(&script, Some("abcdef"), Some("xyz123")).unwrap();
            assert_eq!(solved.sig.as_deref(), Some("edcba"), "{name}");
            assert_eq!(solved.n.as_deref(), Some("321zyx_n"), "{name}");
        }
    }

    /// Cost of a player-sized script (about 2.8 MB). Run by hand:
    /// `cargo test -p ytm-native-audio -- --ignored --nocapture player_sized`.
    #[test]
    #[ignore = "measurement"]
    fn player_sized_script_cost() {
        let mut filler = String::new();
        let mut index = 0;
        while filler.len() < 2_800_000 {
            filler.push_str(&format!(
                "var q{index}=function(a,b){{var c=[a,b,{index},\"s{index}\"];for(var d=0;d<c.length;d++){{if(c[d]&&b>d)c[d]=c[d]+a.x(d)}}return c.join(\"\")}};\n"
            ));
            index += 1;
        }
        let source = GEN_IIFE.replacen("(function(){", &format!("(function(){{\n{filler}"), 1);
        let solver = StaticScriptSolver::new(source);
        let script = solver.ensure_script().unwrap();
        let started = Instant::now();
        solver.solve(&script, Some("abcdef"), Some("xyz123")).unwrap();
        println!("bytes {} solve {:?}", script.source.len(), started.elapsed());
        for line in std::fs::read_to_string("/proc/self/status").unwrap_or_default().lines() {
            if line.starts_with("VmHWM") {
                println!("{line}");
            }
        }
    }

    #[test]
    fn candidate_rewriting_builds_a_playable_url() {
        let solver = StaticScriptSolver::new(GEN_IIFE);
        let candidate = CipherCandidate {
            url: None,
            signature_cipher: Some(
                "s=abc&sp=sig&url=https%3A%2F%2Frr1.googlevideo.com%2Fvideoplayback%3Fn%3Dxy"
                    .to_owned(),
            ),
        };
        let solved = solver.solve_candidate(&candidate).unwrap();
        assert_eq!(solved.url, "https://rr1.googlevideo.com/videoplayback?n=yx_n&sig=ba");
    }

    #[test]
    fn unreadable_script_is_a_typed_failure() {
        let solver = StaticScriptSolver::new("var nothing = 1;");
        let script = solver.ensure_script().unwrap();
        let error = solver.solve(&script, Some("abc"), None).unwrap_err();
        assert!(matches!(error, ScriptError::Execution { .. }), "{error:?}");
    }

    #[test]
    fn discovery_uses_the_escaped_iframe_api_and_caches_by_version() {
        let dir = std::env::temp_dir().join(format!("ytm-script-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let runner = |seen: Arc<Mutex<Vec<String>>>| {
            QuickJsRunner::with_fetch(
                move |url, _| {
                    seen.lock().unwrap().push(url.to_owned());
                    if url.ends_with("/iframe_api") {
                        Ok(r"'https:\/\/www.youtube.com\/s\/player\/0f1e2d3c\/www-widgetapi.js'"
                            .to_owned())
                    } else {
                        Ok(GEN_IIFE.to_owned())
                    }
                },
                ScriptLimits::default(),
            )
            .with_cache_dir(Some(dir.clone()))
        };
        let first = runner(Arc::clone(&seen));
        let script = first.ensure_script().unwrap();
        assert_eq!(script.version, "0f1e2d3c-tv");
        first.solve(&script, Some("abc"), None).unwrap();
        assert!(dir.join("0f1e2d3c-tv.js").is_file());
        assert!(dir.join(format!("0f1e2d3c-tv.ejs-{SOLVER_VERSION}.js")).is_file());
        assert_eq!(
            seen.lock().unwrap().last().unwrap(),
            "https://www.youtube.com/s/player/0f1e2d3c/tv-player-ias.vflset/tv-player-ias.js"
        );
        // A new process asks only for the version and reuses both files.
        seen.lock().unwrap().clear();
        let second = runner(Arc::clone(&seen));
        let script = second.ensure_script().unwrap();
        assert_eq!(second.solve(&script, Some("abc"), None).unwrap().sig.as_deref(), Some("ba"));
        assert_eq!(seen.lock().unwrap().len(), 1);
        prune_cache(&dir, 0);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn player_id_shapes() {
        for text in [
            r#"{"jsUrl":"/s/player/0f1e2d3c/player_ias.vflset/en_US/base.js"}"#,
            r#""PLAYER_JS_URL":"\/s\/player\/0f1e2d3c\/tv-player-ias.vflset\/tv-player-ias.js""#,
            r#"https:\u002F\u002Fwww.youtube.com\u002Fs\u002Fplayer\u002F0f1e2d3c\u002Fx.js"#,
        ] {
            assert_eq!(find_player_id(text).as_deref(), Some("0f1e2d3c"), "{text}");
        }
        assert_eq!(find_player_id("/s/player/../../x/"), None);
        assert_eq!(find_signature_timestamp("a={costs:12345,sts:20555}"), Some(20555));
    }

    #[test]
    fn a_network_failure_is_not_remembered() {
        let count = Arc::new(Mutex::new(0));
        let seen = Arc::clone(&count);
        let runner = QuickJsRunner::with_fetch(
            move |_, _| {
                *seen.lock().unwrap() += 1;
                Err(HttpError::network("request cancelled"))
            },
            ScriptLimits::default(),
        );
        assert!(runner.ensure_script().is_err());
        let first = *count.lock().unwrap();
        assert!(runner.ensure_script().is_err());
        assert_eq!(*count.lock().unwrap(), first * 2);
    }

    #[test]
    fn a_refused_version_lookup_makes_no_second_request() {
        let count = Arc::new(Mutex::new(0));
        let seen = Arc::clone(&count);
        let runner = QuickJsRunner::with_fetch(
            move |_, _| {
                *seen.lock().unwrap() += 1;
                Err(HttpError::Status { status: 429, retry_after: None, detail: String::new() })
            },
            ScriptLimits::default(),
        );
        assert!(is_refusal(&runner.ensure_script().unwrap_err()));
        assert!(runner.ensure_script().is_err());
        assert_eq!(*count.lock().unwrap(), 1);
    }

    #[test]
    fn sandbox_enforces_time_and_memory_limits() {
        let limits =
            ScriptLimits { time_limit: Duration::from_millis(80), ..ScriptLimits::default() };
        let function = "function(a){while(true){}}";
        let code = format!("(function(){{ const f = {function}; f(\"x\"); }})()");
        let error = run_sandbox(&code, limits, "sig").unwrap_err();
        assert!(matches!(error, ScriptError::Timeout { .. }), "{error:?}");

        let limits = ScriptLimits {
            max_memory_bytes: 2 * 1024 * 1024,
            time_limit: Duration::from_secs(2),
            ..ScriptLimits::default()
        };
        let alloc =
            "(function(){ var s=[]; while(true){ s.push(new Array(100000).join('x')); } })()";
        let error = run_sandbox(alloc, limits, "n").unwrap_err();
        assert!(matches!(error, ScriptError::Limit { .. }), "{error:?}");
    }

    #[test]
    fn sandbox_has_no_host_io_apis() {
        let limits =
            ScriptLimits { time_limit: Duration::from_millis(100), ..ScriptLimits::default() };
        for probe in [
            "typeof require",
            "typeof fetch",
            "typeof process",
            "typeof Deno",
            "typeof XMLHttpRequest",
        ] {
            let code = format!(
                "(function(){{ if ({probe} !== 'undefined') throw new Error('host api'); return 'ok'; }})()"
            );
            assert_eq!(run_sandbox(&code, limits, "n").unwrap(), "ok", "{probe}");
        }
    }

    #[test]
    fn sandbox_limits_recursion_and_has_no_host_io_apis() {
        let limits =
            ScriptLimits { time_limit: Duration::from_millis(200), ..ScriptLimits::default() };
        let recurse = "(function(){ function f(){ return f(); } return f(); })()";
        let error = run_sandbox(recurse, limits, "n").unwrap_err();
        assert!(
            matches!(error, ScriptError::Limit { .. } | ScriptError::Timeout { .. }),
            "{error:?}"
        );
        for probe in [
            "typeof WebAssembly",
            "typeof importScripts",
            "typeof console !== 'undefined' ? typeof console.log : 'undefined'",
        ] {
            let code = format!(
                "(function(){{ if ({probe} === 'function') throw new Error('host api'); return 'ok'; }})()"
            );
            assert_eq!(run_sandbox(&code, limits, "n").unwrap(), "ok", "{probe}");
        }
    }

    #[test]
    fn sandbox_limits_hostile_native_work() {
        let limits = ScriptLimits {
            max_memory_bytes: 4 * 1024 * 1024,
            time_limit: Duration::from_millis(100),
            ..ScriptLimits::default()
        };
        let started = Instant::now();
        let huge = "(function(){ return 'x'.repeat(1000000000); })()";
        let error = run_sandbox(huge, limits, "n").unwrap_err();
        assert!(
            matches!(error, ScriptError::Limit { .. } | ScriptError::Timeout { .. }),
            "{error:?}"
        );
        let regex = "(function(){ return new RegExp('(a+)+$').test('a'.repeat(35)+'b'); })()";
        let error = run_sandbox(regex, limits, "n").unwrap_err();
        assert!(
            matches!(
                error,
                ScriptError::Timeout { .. }
                    | ScriptError::Limit { .. }
                    | ScriptError::Execution { .. }
            ),
            "{error:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "hostile work ignored limits: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn blocked_or_rate_limited_script_fetch_is_a_stop_signal() {
        for (detail, stop) in [
            ("HTTP 403", true),
            ("HTTP 429", true),
            ("HTTP 401", false),
            ("HTTP 404", false),
            ("network: transport error", false),
        ] {
            let error = script_error_to_resolution(
                ScriptError::Fetch { detail: detail.to_owned() },
                "test",
            );
            assert_eq!(error.is_stop_signal(), stop, "{detail}: {error:?}");
        }
    }

    #[test]
    fn attestation_reason_is_detected() {
        let value = serde_json::json!({
            "playabilityStatus": {"status": "LOGIN_REQUIRED", "reason": "Attestation token required"}
        });
        assert!(attestation_reason(&value).is_some());
        let ok = serde_json::json!({"playabilityStatus": {"status": "OK"}});
        assert!(attestation_reason(&ok).is_none());
    }

    #[test]
    fn an_altered_cache_file_is_not_used() {
        let sealed = seal("var a = 1;");
        assert_eq!(unseal(&sealed), Some("var a = 1;"));
        assert_eq!(unseal(&sealed.replace('1', "2")), None);
        assert_eq!(unseal("var a = 1;"), None);
    }
}

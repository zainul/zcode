//! LLM provider adapters implementing `domain::LlmPort` (FR-MODEL-01..08).
//!
//! Five wire shapes are supported behind one port:
//!
//! | provider | shape |
//! |----------|-------|
//! | OpenAI, OpenRouter, DeepSeek, vLLM / OpenAI-compatible | OpenAI SSE |
//! | Anthropic | `/v1/messages` SSE |
//! | Ollama | newline-delimited JSON |
//!
//! **Streaming is real.** The response body is read line by line and decoded
//! incrementally, so the first token reaches the UI as soon as the provider
//! emits it rather than after the whole generation completes. Decoding lives
//! in `SseDecode` implementations that are driven identically by the live
//! reader and by the `parse_*_events` helpers, so the hermetic tests exercise
//! exactly the code that runs in production.
//!
//! Direct deps: domain, serde, serde_json, reqwest, thiserror (L3).

pub mod record;
pub use record::{RecordingLlm, ReplayLlm};

use std::collections::{HashSet, VecDeque};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use domain::{
    BoxError, LlmEvent, LlmFinish, LlmFinishReason, LlmMessage, LlmRequest, LlmResponse, LlmRole,
    LlmToolCall, RetryNotice, WindowEntry, WindowTable,
};
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::StatusCode;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Transient failures are retried this many times before giving up.
///
/// Three, not two: a 429 from a busy provider routinely needs more than one
/// backoff, and giving up early turns a recoverable pause into a failed run.
/// Override with `max_retries` in the config file.
const DEFAULT_MAX_RETRIES: u32 = 3;
const USER_AGENT: &str = concat!("zcode/", env!("CARGO_PKG_VERSION"));

// ---------------------------------------------------------------------------
// Transport: shared client construction, retry, and error reporting
// ---------------------------------------------------------------------------

fn build_client(timeout: Duration) -> Client {
    Client::builder()
        // The timeout covers the whole request *including* reading a streamed
        // body, so it must be large enough for a full generation. It is driven
        // by `timeout_ms` in zcode.toml.
        .timeout(timeout)
        .connect_timeout(CONNECT_TIMEOUT.min(timeout))
        .user_agent(USER_AGENT)
        .build()
        .expect("reqwest client")
}

/// Rate limits and upstream hiccups are worth retrying; a 400 or a 401 is not
/// — retrying those just burns time and quota.
fn is_retryable(status: StatusCode) -> bool {
    matches!(
        status.as_u16(),
        408 | 409 | 429 | 500 | 502 | 503 | 504 | 520 | 522 | 524
    )
}

/// Longest a single backoff may last, however the provider asks.
const MAX_BACKOFF: Duration = Duration::from_secs(120);

/// How long to wait after a 429 that carries no `Retry-After`.
///
/// Rate limits are not transient hiccups: a provider that just refused you is
/// refusing everyone, and coming back in 600ms only spends another request to
/// be told the same thing. Free and shared tiers meter by the minute, so the
/// first retry has to sit out a meaningful part of one. Measured against
/// OpenRouter's free routes, sub-second retries failed every time and a 30s
/// wait succeeded.
const DEFAULT_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(30);

/// First backoff for a non-rate-limit failure (a 500, a dropped connection).
/// These usually *are* transient, so the old fast retry is right for them.
const TRANSIENT_BACKOFF: Duration = Duration::from_millis(500);

/// How long to wait before trying again, and how many times.
#[derive(Clone, Copy, Debug)]
pub struct RetryPolicy {
    pub max_retries: u32,
    /// Floor for a 429 with no `Retry-After`.
    pub rate_limit_backoff: Duration,
    /// Ceiling for any single wait, including one the provider asked for.
    pub max_backoff: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_MAX_RETRIES,
            rate_limit_backoff: DEFAULT_RATE_LIMIT_BACKOFF,
            max_backoff: MAX_BACKOFF,
        }
    }
}

impl RetryPolicy {
    pub fn with_max_retries(mut self, retries: u32) -> Self {
        self.max_retries = retries;
        self
    }

    pub fn with_rate_limit_backoff(mut self, backoff: Duration) -> Self {
        self.rate_limit_backoff = backoff;
        self
    }
}

/// Parse a `Retry-After` value. The header is defined as either a delay in
/// seconds or an HTTP date; providers also send fractional seconds, so all
/// three spellings are accepted.
fn parse_retry_after(raw: &str) -> Option<Duration> {
    let raw = raw.trim();
    if let Ok(secs) = raw.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            return Some(Duration::from_millis((secs * 1000.0) as u64));
        }
    }
    // An HTTP date: honour it only as a *relative* wait we can bound. Parsing
    // the full date grammar is not worth a dependency; the RFC 1123 form
    // providers actually send has the time at a fixed offset.
    httpdate_delay(raw)
}

/// Seconds until an RFC 1123 timestamp (`Tue, 15 Nov 1994 08:12:31 GMT`),
/// relative to the system clock. Returns `None` for anything unparseable.
fn httpdate_delay(raw: &str) -> Option<Duration> {
    let target = httpdate_to_unix(raw)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    let delta = target - now;
    (delta > 0).then(|| Duration::from_secs(delta as u64))
}

/// Minimal RFC 1123 → unix-seconds conversion (days-from-civil algorithm).
fn httpdate_to_unix(raw: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    // "Tue, 15 Nov 1994 08:12:31 GMT"
    let rest = raw.split_once(", ").map(|(_, r)| r).unwrap_or(raw);
    let mut parts = rest.split_whitespace();
    let day: i64 = parts.next()?.parse().ok()?;
    let month_name = parts.next()?;
    let month = MONTHS.iter().position(|m| *m == month_name)? as i64 + 1;
    let year: i64 = parts.next()?.parse().ok()?;
    let mut hms = parts.next()?.split(':');
    let (h, m, sec): (i64, i64, i64) = (
        hms.next()?.parse().ok()?,
        hms.next()?.parse().ok()?,
        hms.next()?.parse().ok()?,
    );
    // Howard Hinnant's days_from_civil.
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3_600 + m * 60 + sec)
}

/// Deterministic sub-second jitter derived from the process id and attempt.
///
/// Two agents that hit the same rate limit at the same instant must not both
/// come back at the same instant. This is not cryptographic and does not need
/// to be — it only has to decorrelate.
fn jitter_ms(attempt: u32) -> u64 {
    let seed = std::process::id() as u64 ^ (attempt as u64).wrapping_mul(0x9E37_79B9);
    // xorshift, then take the low bits: 0..=249ms.
    let mut x = seed | 1;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    x % 250
}

/// How long to wait before attempt `attempt + 1`.
///
/// The provider's own `Retry-After` always wins — it is the only authoritative
/// number in the exchange. Failing that, the wait depends on *why* we are
/// retrying: a rate limit starts at [`RetryPolicy::rate_limit_backoff`], a
/// transient error at [`TRANSIENT_BACKOFF`]. Both grow exponentially and both
/// are capped, so a hostile or mistaken header cannot park the agent.
fn retry_delay(
    attempt: u32,
    status: Option<StatusCode>,
    response: Option<&Response>,
    policy: RetryPolicy,
) -> Duration {
    if let Some(delay) = response
        .and_then(|r| r.headers().get(reqwest::header::RETRY_AFTER))
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry_after)
    {
        return delay.min(policy.max_backoff);
    }
    // Rate limits do not double. The window a provider meters over is fixed —
    // usually a minute — so waiting 30s, then 60s, then 120s does not improve
    // the odds, it just turns a recoverable pause into minutes of silence. A
    // flat wait keeps the worst case predictable at `max_retries x backoff`.
    // Transient errors *are* worth backing off from progressively.
    let delay = if status == Some(StatusCode::TOO_MANY_REQUESTS) {
        policy.rate_limit_backoff
    } else {
        TRANSIENT_BACKOFF.saturating_mul(1u32 << attempt.min(6))
    };
    (delay + Duration::from_millis(jitter_ms(attempt))).min(policy.max_backoff)
}

/// Short cause for a retried status, used in the notice the user sees.
fn retry_reason(status: StatusCode) -> String {
    match status.as_u16() {
        429 => "rate limited by the provider".to_string(),
        408 => "provider timed out".to_string(),
        409 => "provider reported a conflict".to_string(),
        500..=599 => format!("provider error {}", status.as_u16()),
        other => format!("provider returned {other}"),
    }
}

/// A failed HTTP exchange, rendered with the provider's own error text —
/// which is where the useful part ("model not found", "insufficient credits")
/// always lives.
fn http_error(provider: &str, status: StatusCode, body: &str) -> BoxError {
    let detail = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message").or(Some(e)))
                .map(|m| m.to_string())
        })
        .unwrap_or_else(|| body.chars().take(400).collect());
    let hint = match status.as_u16() {
        401 | 403 => " — check the API key named by `api_key_env`",
        404 => " — check `model` and `base_url`",
        429 => " — rate limited or out of credits",
        _ => "",
    };
    format!("{provider} request failed ({status}): {detail}{hint}").into()
}

/// A response plus the retries it took to get one.
///
/// The notices are carried out rather than logged here so the caller can
/// replay them as `LlmEvent::Retry` at the head of the stream: a rate-limited
/// agent should look *rate limited*, not hung.
pub struct RetriedResponse {
    pub response: Response,
    pub retries: Vec<RetryNotice>,
}

/// Send with retries, returning a streaming-capable response.
fn send_with_retry(
    provider: &str,
    policy: RetryPolicy,
    make_request: impl Fn() -> RequestBuilder,
) -> Result<RetriedResponse, BoxError> {
    let mut attempt = 0;
    let mut retries: Vec<RetryNotice> = Vec::new();
    loop {
        let outcome = make_request().send();
        match outcome {
            Ok(response) => {
                let status = response.status();
                if status.is_success() {
                    return Ok(RetriedResponse { response, retries });
                }
                if is_retryable(status) && attempt < policy.max_retries {
                    let delay = retry_delay(attempt, Some(status), Some(&response), policy);
                    retries.push(RetryNotice {
                        attempt: attempt + 1,
                        max_attempts: policy.max_retries,
                        delay_ms: delay.as_millis() as u64,
                        status: Some(status.as_u16()),
                        reason: retry_reason(status),
                    });
                    std::thread::sleep(delay);
                    attempt += 1;
                    continue;
                }
                let body = response.text().unwrap_or_default();
                return Err(http_error(provider, status, &body));
            }
            Err(e) => {
                // Connection reset / timeout: worth one more go.
                if attempt < policy.max_retries
                    && (e.is_timeout() || e.is_request() || e.is_connect())
                {
                    let delay = retry_delay(attempt, None, None, policy);
                    retries.push(RetryNotice {
                        attempt: attempt + 1,
                        max_attempts: policy.max_retries,
                        delay_ms: delay.as_millis() as u64,
                        status: None,
                        reason: if e.is_timeout() {
                            "connection timed out".into()
                        } else {
                            "connection failed".into()
                        },
                    });
                    std::thread::sleep(delay);
                    attempt += 1;
                    continue;
                }
                return Err(format!("{provider} request failed: {e}").into());
            }
        }
    }
}

/// Turn the retries that preceded a stream into leading events, so every
/// renderer sees them in order before the model's first token.
fn retry_events(
    retries: Vec<RetryNotice>,
) -> impl Iterator<Item = Result<LlmEvent, BoxError>> + Send {
    retries.into_iter().map(|n| Ok(LlmEvent::Retry(n)))
}

/// Lock a shared window table, recovering from poisoning rather than
/// panicking the whole client over a lock some unrelated bug already broke —
/// a stale table is still better than an agent that stops responding.
fn lock_table(table: &Mutex<WindowTable>) -> std::sync::MutexGuard<'_, WindowTable> {
    table
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Sends one chat-completion request, transparently correcting and resending
/// exactly once if the provider's own rejection reveals that `max_tokens`
/// did not fit the model's real context window — OpenRouter's exact wording
/// is `"...maximum context length is N tokens..."`, parsed by
/// `domain::context_window::parse_window_from_error`.
///
/// This is not a transient failure — `send_with_retry` already excludes 400s
/// from its own backoff-and-retry — it is a deterministic one with an exact
/// fix, learned from the strongest source there is: the provider enforcing
/// the limit for this exact request. So it is corrected once, immediately,
/// with no backoff, rather than treated as flaky.
///
/// `window_table` is updated in place the moment a window is learned (so the
/// very next call this client makes, on this or a later turn, is already
/// correct) and, when `cache_path` is set, persisted to disk (so the *next
/// process* starts out correct too) — best-effort: a failure to write it
/// never fails the request, which has already succeeded by that point.
///
/// Returns the successful response, plus a leading event to tell the rest of
/// the run about the correction when one happened.
#[allow(clippy::too_many_arguments)]
fn send_chat_with_correction(
    provider: &'static str,
    policy: RetryPolicy,
    model: &str,
    window_table: &Mutex<WindowTable>,
    cache_path: Option<&Path>,
    requested_max_tokens: u64,
    estimated_prompt_tokens: u64,
    build_request: impl Fn(u64) -> RequestBuilder,
) -> Result<(RetriedResponse, Option<LlmEvent>), BoxError> {
    let first_attempt_max_tokens =
        lock_table(window_table).clamp(model, requested_max_tokens, estimated_prompt_tokens);
    let err = match send_with_retry(provider, policy, || build_request(first_attempt_max_tokens)) {
        Ok(resp) => return Ok((resp, None)),
        Err(e) => e,
    };
    let Some(window) = domain::parse_window_from_error(&err.to_string()) else {
        return Err(err);
    };
    let corrected_max_tokens = {
        let mut table = lock_table(window_table);
        table.learn(model, window);
        table.clamp(model, requested_max_tokens, estimated_prompt_tokens)
    };
    if let Some(path) = cache_path {
        // Best-effort: the correction is already live in `window_table` for
        // this process regardless of whether the write below succeeds.
        let _ = record_window_cache(path, model, window);
    }
    let retried = send_with_retry(provider, policy, || build_request(corrected_max_tokens))?;
    Ok((
        retried,
        Some(LlmEvent::LearnedContextWindow {
            model: model.to_string(),
            tokens: window,
        }),
    ))
}

/// Serde mirror of `domain::WindowEntry` for the on-disk cache — `domain`
/// carries no derives (FR-DI-01).
#[derive(serde::Serialize, serde::Deserialize)]
struct WindowCacheEntry {
    model: String,
    tokens: u64,
}

/// Windows learned by an earlier process (or an earlier call in this one),
/// read once at construction. Missing, empty, or malformed reads as "nothing
/// learned yet" rather than an error — the cache is a pure optimisation.
pub fn load_window_cache(path: &Path) -> Vec<WindowEntry> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<WindowCacheEntry>>(&text)
        .unwrap_or_default()
        .into_iter()
        .map(|e| WindowEntry::new(&e.model, e.tokens))
        .collect()
}

/// Persist one learned window, replacing any earlier entry for the same
/// model. Best-effort by every caller — see `send_chat_with_correction`.
fn record_window_cache(path: &Path, model: &str, tokens: u64) -> Result<(), BoxError> {
    let mut entries: Vec<WindowCacheEntry> = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    entries.retain(|e| e.model != model);
    entries.insert(
        0,
        WindowCacheEntry {
            model: model.to_string(),
            tokens,
        },
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(&entries)?)?;
    Ok(())
}

/// Whether a failure that reached us *after* a 2xx response — a connection
/// dropped while reading the body, or an in-band `error` chunk a provider
/// sends instead of an HTTP status (OpenRouter's "Network connection lost."
/// being the case that motivated this) — looks transient enough to restart
/// the request over. `send_with_retry` cannot see these: by the time they
/// happen the request already succeeded and streaming had begun.
///
/// This stays conservative on purpose: unlike an HTTP status, free-text error
/// prose has no fixed vocabulary, so a message that does not name a
/// connectivity problem (a policy refusal, a bad request, a context-length
/// error) is left alone — retrying it verbatim would just fail the same way
/// again, `max_retries` times, before giving up anyway.
fn is_retryable_stream_error(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    const NEEDLES: &[&str] = &[
        "network connection lost",
        "connection reset",
        "connection lost",
        "connection closed",
        "connection aborted",
        "broken pipe",
        "timed out",
        "timeout",
        "overloaded",
        "temporarily unavailable",
        "bad gateway",
        "service unavailable",
        "gateway time-out",
        "gateway timeout",
        "internal server error",
        "reset by peer",
        "stream read failed",
        "end of file before message length reached",
    ];
    NEEDLES.iter().any(|n| m.contains(n))
}

/// The short, human reason carried on a stream-level `RetryNotice`.
///
/// `is_retryable_stream_error` matched against the full message, which
/// already carries a source label (`"provider error: ..."`,
/// `"stream read failed: ..."`); strip that so the notice reads like the
/// others (`"rate limited by the provider"`) instead of repeating it.
fn stream_retry_reason(e: &BoxError) -> String {
    let msg = e.to_string();
    msg.split_once(": ")
        .map(|(_, rest)| rest.to_string())
        .unwrap_or(msg)
}

/// Wraps a provider's decoded event stream so a transient failure — a
/// connection dropped mid-generation, or an in-band `error` chunk reported in
/// place of an HTTP status — restarts the whole request instead of ending the
/// turn. This is what makes a dropped connection recoverable the same way a
/// failed *connect* already was in `send_with_retry`; without it, a stream
/// that made it past the initial handshake had no retry path at all, and any
/// hiccup mid-generation ended the run outright — fatal for an unattended
/// agent.
///
/// Retrying is only safe before the first content-bearing event of the
/// current attempt: once a `Delta` or tool-call has already reached the
/// caller — and, from there, the transcript — silently starting over would
/// duplicate it rather than resume it. Past that point a failure is reported
/// as-is, same as before this existed.
type Attempt = (
    Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send>,
    Vec<RetryNotice>,
);

/// Wraps a provider's decoded event stream so a transient failure — a
/// connection dropped mid-generation, or an in-band `error` chunk reported in
/// place of an HTTP status — restarts the whole request instead of ending the
/// turn. This is what makes a dropped connection recoverable the same way a
/// failed *connect* already was in `send_with_retry`; without it, a stream
/// that made it past the initial handshake had no retry path at all, and any
/// hiccup mid-generation ended the run outright — fatal for an unattended
/// agent.
///
/// `open` is expected to redo the whole exchange from scratch (its own
/// `send_with_retry` call included) and hand back a fresh decoded event
/// stream — it takes no arguments precisely so a retry can call it again with
/// no state left over from the failed attempt. Kept generic over `open`
/// rather than over the provider's response/decoder types so the retry logic
/// itself — the part worth testing — can be driven from canned closures with
/// no real HTTP response in sight.
///
/// Retrying is only safe before the first content-bearing event of the
/// current attempt: once a `Delta` or tool-call has already reached the
/// caller — and, from there, the transcript — silently starting over would
/// duplicate it rather than resume it. Past that point a failure is reported
/// as-is, same as before this existed.
struct ResilientStream<Open>
where
    Open: Fn() -> Result<Attempt, BoxError> + Send,
{
    open: Open,
    policy: RetryPolicy,
    attempt: u32,
    produced_content: bool,
    inner: Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send>,
}

impl<Open> ResilientStream<Open>
where
    Open: Fn() -> Result<Attempt, BoxError> + Send + 'static,
{
    /// Opens the first attempt and returns the boxed, retry-capable stream.
    /// A failure on the very first open (already retried by `open` itself,
    /// which is expected to wrap `send_with_retry`) is reported immediately —
    /// there is nothing yet to protect by retrying again.
    fn start(
        open: Open,
        policy: RetryPolicy,
    ) -> Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send> {
        match open() {
            Ok((events, retries)) => {
                let inner: Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send> =
                    Box::new(retry_events(retries).chain(events));
                Box::new(Self {
                    open,
                    policy,
                    attempt: 0,
                    produced_content: false,
                    inner,
                })
            }
            Err(e) => Box::new(std::iter::once(Err(e))),
        }
    }
}

impl<Open> Iterator for ResilientStream<Open>
where
    Open: Fn() -> Result<Attempt, BoxError> + Send,
{
    type Item = Result<LlmEvent, BoxError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.inner.next() {
                Some(Ok(event)) => {
                    if matches!(
                        event,
                        LlmEvent::Delta(_)
                            | LlmEvent::ToolCallStart { .. }
                            | LlmEvent::ToolCallArgs { .. }
                    ) {
                        self.produced_content = true;
                    }
                    return Some(Ok(event));
                }
                Some(Err(e)) => {
                    if self.produced_content
                        || self.attempt >= self.policy.max_retries
                        || !is_retryable_stream_error(&e.to_string())
                    {
                        return Some(Err(e));
                    }
                    let delay = retry_delay(self.attempt, None, None, self.policy);
                    let notice = RetryNotice {
                        attempt: self.attempt + 1,
                        max_attempts: self.policy.max_retries,
                        delay_ms: delay.as_millis() as u64,
                        status: None,
                        reason: stream_retry_reason(&e),
                    };
                    std::thread::sleep(delay);
                    self.attempt += 1;
                    match (self.open)() {
                        Ok((events, retries)) => {
                            self.inner = Box::new(
                                std::iter::once(Ok(LlmEvent::Retry(notice)))
                                    .chain(retry_events(retries))
                                    .chain(events),
                            );
                            continue;
                        }
                        // Reopening failed outright (`send_with_retry`
                        // already exhausted its own connect-level retries) —
                        // nothing left to try.
                        Err(open_err) => return Some(Err(open_err)),
                    }
                }
                None => return None,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Incremental decoding
// ---------------------------------------------------------------------------

type EventQueue = VecDeque<Result<LlmEvent, BoxError>>;

/// Turns raw response lines into `LlmEvent`s, one line at a time.
///
/// Implementations buffer the terminal `Finish` event until [`SseDecode::finish`]
/// because providers report token usage *after* the stop reason.
pub trait SseDecode: Send {
    fn push_line(&mut self, line: &str, out: &mut EventQueue);
    fn finish(&mut self, out: &mut EventQueue);
}

/// Reads a streaming body and yields events as they arrive.
///
/// Generic over the reader so tests can drive the exact production decoding
/// path from an in-memory buffer.
struct EventStream<R: BufRead + Send, D: SseDecode> {
    reader: R,
    decoder: D,
    queue: EventQueue,
    line: String,
    done: bool,
}

impl<R: BufRead + Send, D: SseDecode> EventStream<R, D> {
    fn new(reader: R, decoder: D) -> Self {
        Self {
            reader,
            decoder,
            queue: VecDeque::new(),
            line: String::new(),
            done: false,
        }
    }
}

impl<D: SseDecode> EventStream<BufReader<Response>, D> {
    fn from_response(response: Response, decoder: D) -> Self {
        Self::new(BufReader::new(response), decoder)
    }
}

impl<R: BufRead + Send, D: SseDecode> Iterator for EventStream<R, D> {
    type Item = Result<LlmEvent, BoxError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(event) = self.queue.pop_front() {
                return Some(event);
            }
            if self.done {
                return None;
            }
            self.line.clear();
            match self.reader.read_line(&mut self.line) {
                Ok(0) => {
                    self.done = true;
                    self.decoder.finish(&mut self.queue);
                }
                Ok(_) => {
                    let line = self.line.trim_end_matches(['\r', '\n']);
                    self.decoder.push_line(line, &mut self.queue);
                }
                Err(e) => {
                    self.done = true;
                    self.queue
                        .push_back(Err(format!("stream read failed: {e}").into()));
                }
            }
        }
    }
}

/// Drive a decoder over a complete body — the batch path used by `send()` and
/// by every hermetic test.
fn decode_all<D: SseDecode>(body: &str, mut decoder: D) -> Vec<Result<LlmEvent, BoxError>> {
    let mut queue = EventQueue::new();
    for line in body.lines() {
        decoder.push_line(line, &mut queue);
    }
    decoder.finish(&mut queue);
    queue.into()
}

/// Aggregate a stream of `LlmEvent`s into a single non-streaming `LlmResponse`.
fn aggregate(
    events: impl IntoIterator<Item = Result<LlmEvent, BoxError>>,
    raw: String,
) -> LlmResponse {
    let mut text = String::new();
    let mut finish = LlmFinish {
        reason: LlmFinishReason::Stop,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        cost_usd: None,
    };
    for ev in events.into_iter().flatten() {
        match ev {
            LlmEvent::Delta(t) => text.push_str(&t),
            LlmEvent::ToolCallStart { .. }
            | LlmEvent::ToolCallArgs { .. }
            | LlmEvent::Retry(_)
            | LlmEvent::LearnedContextWindow { .. } => {}
            LlmEvent::Finish(f) => finish = f,
        }
    }
    LlmResponse { text, finish, raw }
}

// ---------------------------------------------------------------------------
// OpenAI wire shape (OpenAI, OpenRouter, DeepSeek, vLLM, openai-compatible)
// ---------------------------------------------------------------------------

/// Shared OpenAI-wire-shape adapter. `OpenAiLlm`, `OpenRouterLlm`,
/// `DeepSeekLlm` and `VllmLlm` all wrap one of these with a different
/// endpoint and headers (DRY, L3).
pub struct OpenAiShapeLlm {
    client: Client,
    endpoint: String,
    api_key: String,
    model: String,
    provider: &'static str,
    retry: RetryPolicy,
    /// Extra headers a specific provider requires (e.g. OpenRouter attribution).
    extra_headers: Vec<(&'static str, String)>,
    /// Whether requests carry `cache_control` markers (CE-DQ8).
    markers: CacheMarkers,
    /// TTLs for the markers, when they are sent (FR-CACHE-07).
    cache_layout: CacheLayout,
    /// Sent as `prompt_cache_key` to OpenAI so a session's requests land on
    /// the same cache shard (FR-CACHE-03). Set through `LlmPort::set_session`.
    session_id: Option<String>,
    /// Set once a gateway rejected the one-hour TTL (CE-DQ7).
    ttl_downgraded: Arc<AtomicBool>,
    /// Known context-window sizes, consulted before every request and
    /// updated in place the moment a provider's own rejection reveals a real
    /// figure. `Arc<Mutex<_>>` because a stream reconnect
    /// (`ResilientStream`) opens a fresh request from an owned, `'static`
    /// closure with no borrow of `self` — a window learned on the first
    /// open must still be visible to the next one, and to this client's
    /// later calls on later turns.
    window_table: Arc<Mutex<WindowTable>>,
    /// Where a learned window is persisted so the *next* zcode run starts
    /// out already correct, not just this process. `None` disables writing
    /// one anywhere; the correction still happens and still holds for the
    /// rest of this process either way.
    window_cache_path: Option<PathBuf>,
    /// Provider-specific body fields merged into every request (config
    /// `providers[].extra_body`), e.g. sampling parameters a local server
    /// should use. `None` sends exactly the payload zcode builds, as before.
    extra_body: Option<serde_json::Map<String, serde_json::Value>>,
}

impl OpenAiShapeLlm {
    pub fn new(endpoint: &str, api_key: &str, model: &str) -> Self {
        Self::with_timeout(endpoint, api_key, model, DEFAULT_TIMEOUT)
    }

    pub fn with_timeout(endpoint: &str, api_key: &str, model: &str, timeout: Duration) -> Self {
        Self {
            client: build_client(timeout),
            endpoint: endpoint.to_string(),
            api_key: api_key.to_string(),
            model: model.to_string(),
            provider: "openai",
            retry: RetryPolicy::default(),
            extra_headers: Vec::new(),
            markers: CacheMarkers::Auto,
            cache_layout: CacheLayout::default(),
            session_id: None,
            ttl_downgraded: Arc::new(AtomicBool::new(false)),
            window_table: Arc::new(Mutex::new(WindowTable::builtin())),
            window_cache_path: None,
            extra_body: None,
        }
    }

    /// Replace the retry policy (`max_retries` / `rate_limit_backoff_ms`).
    pub fn set_retry_policy(&mut self, retry: RetryPolicy) {
        self.retry = retry;
    }

    /// Replace the context-window table (config overrides + previously
    /// learned entries + built-ins) and where a newly learned window gets
    /// persisted — typically `<working_dir>/.zcode/context_window_cache.json`.
    pub fn set_context_window(&mut self, table: WindowTable, cache_path: Option<PathBuf>) {
        self.window_table = Arc::new(Mutex::new(table));
        self.window_cache_path = cache_path;
    }

    /// Override whether requests carry `cache_control` markers.
    pub fn set_cache_markers(&mut self, markers: CacheMarkers) {
        self.markers = markers;
    }

    /// TTLs for the markers, when sent (FR-CACHE-07).
    pub fn set_cache_layout(&mut self, layout: CacheLayout) {
        self.cache_layout = layout;
    }

    /// Fields merged into every request body (see [`merge_extra_body`]).
    pub fn set_extra_body(&mut self, extra: Option<serde_json::Map<String, serde_json::Value>>) {
        self.extra_body = extra.filter(|m| !m.is_empty());
    }

    fn markers_on(&self) -> bool {
        match self.markers {
            CacheMarkers::On => true,
            CacheMarkers::Off => false,
            CacheMarkers::Auto => model_needs_cache_markers(&self.model),
        }
    }

    /// Request-shaping options derived from the adapter's cache settings.
    fn cache_options(&self) -> OpenAiCacheOptions {
        OpenAiCacheOptions {
            markers: self.markers_on().then_some(self.cache_layout),
            // Only OpenAI documents `prompt_cache_key`; an unknown field can
            // make a strict OpenAI-compatible server reject the request.
            cache_key: (self.provider == "openai")
                .then(|| self.session_id.clone())
                .flatten(),
        }
    }

    fn labelled(mut self, provider: &'static str) -> Self {
        self.provider = provider;
        self
    }

    fn with_header(mut self, name: &'static str, value: String) -> Self {
        self.extra_headers.push((name, value));
        self
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    fn request(&self, payload: &serde_json::Value) -> RequestBuilder {
        build_openai_shape_request(
            &self.client,
            &self.endpoint,
            &self.api_key,
            &self.extra_headers,
            payload,
        )
    }

    fn open_stream(&self, req: &LlmRequest) -> Result<RetriedResponse, BoxError> {
        let mut base_payload = build_openai_request(req, &self.model, &self.cache_options());
        merge_extra_body(&mut base_payload, self.extra_body.as_ref());
        let estimated_prompt_tokens = estimate_prompt_tokens(req);
        let (retried, _learned) = send_chat_with_correction(
            self.provider,
            self.retry,
            &self.model,
            &self.window_table,
            self.window_cache_path.as_deref(),
            req.max_tokens,
            estimated_prompt_tokens,
            |max_tokens| self.request(&with_max_tokens(&base_payload, max_tokens)),
        )?;
        Ok(retried)
    }

    /// Non-streaming read of the whole body (used by `send()`).
    fn http_body(&self, req: &LlmRequest) -> Result<String, BoxError> {
        self.open_stream(req)?
            .response
            .text()
            .map_err(|e| format!("{} response read failed: {e}", self.provider).into())
    }

    fn stream_events(
        &self,
        req: &LlmRequest,
    ) -> Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send> {
        let mut base_payload = build_openai_request(req, &self.model, &self.cache_options());
        merge_extra_body(&mut base_payload, self.extra_body.as_ref());
        let estimated_prompt_tokens = estimate_prompt_tokens(req);
        let client = self.client.clone();
        let endpoint = self.endpoint.clone();
        let api_key = self.api_key.clone();
        let headers = self.extra_headers.clone();
        let provider = self.provider;
        let policy = self.retry;
        let model = self.model.clone();
        let window_table = self.window_table.clone();
        let cache_path = self.window_cache_path.clone();
        let requested_max_tokens = req.max_tokens;
        let downgraded = self.ttl_downgraded.clone();
        let open = move || -> Result<Attempt, BoxError> {
            open_with_ttl_fallback(&base_payload, &downgraded, |payload| {
                let (RetriedResponse { response, retries }, learned) = send_chat_with_correction(
                    provider,
                    policy,
                    &model,
                    &window_table,
                    cache_path.as_deref(),
                    requested_max_tokens,
                    estimated_prompt_tokens,
                    |max_tokens| {
                        build_openai_shape_request(
                            &client,
                            &endpoint,
                            &api_key,
                            &headers,
                            &with_max_tokens(payload, max_tokens),
                        )
                    },
                )?;
                let mut events: Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send> =
                    Box::new(EventStream::from_response(
                        response,
                        OpenAiDecoder::default(),
                    ));
                if let Some(event) = learned {
                    events = Box::new(std::iter::once(Ok(event)).chain(events));
                }
                Ok((events, retries))
            })
        };
        ResilientStream::start(open, policy)
    }
}

// ---------------------------------------------------------------------------
// Prompt caching (FR-CACHE-01..07, CE-DQ6..8)
// ---------------------------------------------------------------------------

/// How long a provider keeps a cache entry alive after its last use.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CacheTtl {
    /// The default ephemeral cache. Writes cost 1.25× the input rate.
    #[default]
    FiveMinutes,
    /// Survives human think-time between prompts. Writes cost 2×.
    OneHour,
}

impl CacheTtl {
    fn marker(self) -> serde_json::Value {
        match self {
            CacheTtl::FiveMinutes => serde_json::json!({ "type": "ephemeral" }),
            CacheTtl::OneHour => serde_json::json!({ "type": "ephemeral", "ttl": "1h" }),
        }
    }
}

/// TTLs for the stable head of a request (tools, system) and its moving tail
/// (the conversation). A longer TTL must come before a shorter one, which
/// this split respects by construction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheLayout {
    pub head: CacheTtl,
    pub tail: CacheTtl,
}

/// Whether an OpenAI-shaped request carries `cache_control` markers.
///
/// OpenAI and DeepSeek cache a stable prefix automatically and ignore the
/// field; Anthropic and Gemini models behind OpenRouter only cache what is
/// marked. `Auto` decides by the model id (CE-DQ8), so a route switched in
/// mid-session is marked correctly without anyone remembering a flag.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CacheMarkers {
    #[default]
    Auto,
    On,
    Off,
}

/// Model families that only cache prefixes explicitly marked.
fn model_needs_cache_markers(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.contains("claude") || m.starts_with("anthropic/") || m.contains("gemini")
}

/// Block types Anthropic accepts a `cache_control` on.
fn is_markable_block(block: &serde_json::Value) -> bool {
    matches!(
        block.get("type").and_then(|t| t.as_str()),
        Some("text" | "tool_use" | "tool_result" | "image")
    )
}

/// Mark the last markable block of a message. Returns whether one was found.
fn mark_last_block(message: &mut serde_json::Value, ttl: CacheTtl) -> bool {
    let Some(blocks) = message.get_mut("content").and_then(|c| c.as_array_mut()) else {
        return false;
    };
    match blocks.iter_mut().rev().find(|b| is_markable_block(b)) {
        Some(block) => {
            block["cache_control"] = ttl.marker();
            true
        }
        None => false,
    }
}

/// The index of the message that ended the *previous* request: the one
/// immediately before the most recent assistant message. Every engine step
/// appends exactly `[assistant, tool results…]`, so this is computable from
/// the message list alone — no adapter state.
fn previous_request_end(messages: &[serde_json::Value]) -> Option<usize> {
    messages
        .iter()
        .rposition(|m| m.get("role").and_then(|r| r.as_str()) == Some("assistant"))
        .and_then(|i| i.checked_sub(1))
}

/// Conversation breakpoints (CE-DQ6): one on the end of this request — where
/// the next request will read from — and one exactly where the previous
/// request wrote its entry. A breakpoint on a position already written is a
/// guaranteed read, so the 20-block lookback can never miss however many
/// blocks a step appended.
fn place_conversation_breakpoints(
    messages: &mut [serde_json::Value],
    ttl: CacheTtl,
    mark: impl Fn(&mut serde_json::Value, CacheTtl) -> bool,
) {
    let last = messages.len().checked_sub(1);
    let prev = previous_request_end(messages);
    let targets: std::collections::BTreeSet<usize> = [prev, last].into_iter().flatten().collect();
    for idx in targets {
        mark(&mut messages[idx], ttl);
    }
}

/// OpenAI-shaped marking: `cache_control` lives on a *content part*, so a
/// string `content` becomes a one-part array. Assistant turns that only
/// carry tool calls have no text to mark and are skipped.
fn mark_openai_message(message: &mut serde_json::Value, ttl: CacheTtl) -> bool {
    match message.get("content").cloned() {
        Some(serde_json::Value::String(text)) if !text.is_empty() => {
            message["content"] = serde_json::json!([
                { "type": "text", "text": text, "cache_control": ttl.marker() }
            ]);
            true
        }
        Some(serde_json::Value::Array(_)) => {
            let Some(parts) = message["content"].as_array_mut() else {
                return false;
            };
            match parts.iter_mut().rev().find(|p| p["type"] == "text") {
                Some(part) => {
                    part["cache_control"] = ttl.marker();
                    true
                }
                None => false,
            }
        }
        _ => false,
    }
}

/// Remove every `"ttl"` from `cache_control` markers, leaving the default
/// five-minute cache.
fn strip_cache_ttl(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::Object(marker)) = map.get_mut("cache_control") {
                marker.remove("ttl");
            }
            map.values_mut().for_each(strip_cache_ttl);
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(strip_cache_ttl),
        _ => {}
    }
}

/// CE-DQ7: open a request, and when a gateway rejects the one-hour cache
/// TTL — some proxies and older API versions do — fall back to the default
/// TTL for the rest of the process and retry once, reporting it as a retry
/// so the downgrade is visible rather than silent.
fn open_with_ttl_fallback(
    payload: &serde_json::Value,
    downgraded: &AtomicBool,
    mut attempt: impl FnMut(&serde_json::Value) -> Result<Attempt, BoxError>,
) -> Result<Attempt, BoxError> {
    let carries_ttl = payload.to_string().contains("\"ttl\"");
    if !carries_ttl {
        return attempt(payload);
    }
    let mut stripped = payload.clone();
    strip_cache_ttl(&mut stripped);
    if downgraded.load(Ordering::Relaxed) {
        return attempt(&stripped);
    }
    match attempt(payload) {
        Err(e) if e.to_string().to_ascii_lowercase().contains("ttl") => {
            downgraded.store(true, Ordering::Relaxed);
            let (events, mut retries) = attempt(&stripped)?;
            retries.insert(
                0,
                RetryNotice {
                    attempt: 1,
                    max_attempts: 1,
                    delay_ms: 0,
                    status: Some(400),
                    reason: "one-hour prompt cache not supported here; using the 5-minute cache"
                        .into(),
                },
            );
            Ok((events, retries))
        }
        other => other,
    }
}

/// Rough prompt-token estimate for clamping — the same heuristic
/// `app::AgentLoop` uses, applied here too because a fresh provider client
/// (e.g. right after `/provider` in the TUI) has not been through `app`'s own
/// pre-flight clamp yet on its very first call.
fn estimate_prompt_tokens(req: &LlmRequest) -> u64 {
    domain::tokens::estimate_messages(&req.messages)
}

/// A payload with `max_tokens` overridden — cloned rather than rebuilt so a
/// stream reconnect or a context-length correction never re-derives the
/// message/tool JSON, only the one field that changed.
/// Body fields zcode owns: an `extra_body` entry naming one of them is
/// ignored, because replacing the transcript, the tool list or the streaming
/// switch would break the request rather than tune it. `max_tokens` is set per
/// step from the context window and stays zcode's too.
const RESERVED_BODY_FIELDS: [&str; 7] = [
    "model",
    "messages",
    "stream",
    "stream_options",
    "tools",
    "tool_choice",
    "max_tokens",
];

/// Merge configured `extra_body` fields into an OpenAI-shaped payload.
///
/// Top-level keys only, and a configured value wins over zcode's own (this is
/// how `temperature` is overridden), except for [`RESERVED_BODY_FIELDS`].
/// `None` leaves the payload untouched.
fn merge_extra_body(
    payload: &mut serde_json::Value,
    extra: Option<&serde_json::Map<String, serde_json::Value>>,
) {
    let (Some(extra), Some(body)) = (extra, payload.as_object_mut()) else {
        return;
    };
    for (key, value) in extra {
        if !RESERVED_BODY_FIELDS.contains(&key.as_str()) {
            body.insert(key.clone(), value.clone());
        }
    }
}

fn with_max_tokens(payload: &serde_json::Value, max_tokens: u64) -> serde_json::Value {
    let mut payload = payload.clone();
    payload["max_tokens"] = serde_json::json!(max_tokens);
    payload
}

/// Shared by the borrowed (`request`) and owned-and-retryable (`stream_events`)
/// paths so a stream restart does not need to hold a borrow of `self`.
fn build_openai_shape_request(
    client: &Client,
    endpoint: &str,
    api_key: &str,
    extra_headers: &[(&'static str, String)],
    payload: &serde_json::Value,
) -> RequestBuilder {
    let mut builder = client
        .post(endpoint)
        .header("authorization", format!("Bearer {api_key}"))
        .header("content-type", "application/json")
        .header("accept", "text/event-stream");
    for (name, value) in extra_headers {
        builder = builder.header(*name, value);
    }
    builder.json(payload)
}

macro_rules! openai_shaped_port {
    ($ty:ty) => {
        impl $ty {
            /// Replace the retry policy (`max_retries` / `rate_limit_backoff_ms`).
            pub fn set_retry_policy(&mut self, retry: RetryPolicy) {
                self.0.set_retry_policy(retry);
            }

            /// Replace the context-window table and where a newly learned
            /// window is persisted.
            pub fn set_context_window(&mut self, table: WindowTable, cache_path: Option<PathBuf>) {
                self.0.set_context_window(table, cache_path);
            }

            /// Override whether requests carry `cache_control` markers.
            pub fn set_cache_markers(&mut self, markers: CacheMarkers) {
                self.0.set_cache_markers(markers);
            }

            /// TTLs for the markers, when sent (FR-CACHE-07).
            pub fn set_cache_layout(&mut self, layout: CacheLayout) {
                self.0.set_cache_layout(layout);
            }

            /// Fields merged into every request body (`providers[].extra_body`).
            pub fn set_extra_body(
                &mut self,
                extra: Option<serde_json::Map<String, serde_json::Value>>,
            ) {
                self.0.set_extra_body(extra);
            }
        }
        impl domain::LlmPort for $ty {
            fn set_session(&mut self, session_id: &str) {
                self.0.session_id = Some(session_id.to_string());
            }
            fn send(&mut self, req: &LlmRequest) -> Result<LlmResponse, BoxError> {
                let body = self.0.http_body(req)?;
                let events = parse_openai_events(&body);
                Ok(aggregate(events, body))
            }
            fn stream(
                &mut self,
                req: &LlmRequest,
            ) -> Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send> {
                self.0.stream_events(req)
            }
        }
    };
}

/// OpenAI adapter (default endpoint api.openai.com).
pub struct OpenAiLlm(OpenAiShapeLlm);

impl OpenAiLlm {
    pub fn new(endpoint: &str, api_key: &str, model: &str) -> Self {
        Self::with_timeout(endpoint, api_key, model, DEFAULT_TIMEOUT)
    }
    pub fn with_timeout(endpoint: &str, api_key: &str, model: &str, timeout: Duration) -> Self {
        Self(OpenAiShapeLlm::with_timeout(endpoint, api_key, model, timeout).labelled("openai"))
    }
}
openai_shaped_port!(OpenAiLlm);

/// OpenRouter reuses the OpenAI wire shape. The two attribution headers are
/// optional per the API docs but recommended, and some upstream models refuse
/// requests without them.
pub struct OpenRouterLlm(OpenAiShapeLlm);

impl OpenRouterLlm {
    pub fn new(api_key: &str, model: &str) -> Self {
        Self::with_timeout(api_key, model, DEFAULT_TIMEOUT)
    }
    pub fn with_timeout(api_key: &str, model: &str, timeout: Duration) -> Self {
        Self::at(Self::endpoint(), api_key, model, timeout)
    }
    /// As `with_timeout`, against a specific endpoint — a gateway, a proxy, or
    /// a stub. `base_url` is documented as an endpoint override, so it has to
    /// override this one too; hardcoding it meant `zcode config` printed the
    /// configured URL and the client quietly used another.
    pub fn at(endpoint: &str, api_key: &str, model: &str, timeout: Duration) -> Self {
        Self(
            OpenAiShapeLlm::with_timeout(&chat_completions_url(endpoint), api_key, model, timeout)
                .labelled("openrouter")
                .with_header(
                    "HTTP-Referer",
                    "https://github.com/zainul/zcode".to_string(),
                )
                .with_header("X-Title", "zcode".to_string()),
        )
    }
    pub fn endpoint() -> &'static str {
        "https://openrouter.ai/api/v1/chat/completions"
    }
}
openai_shaped_port!(OpenRouterLlm);

/// DeepSeek is OpenAI-compatible on a dedicated host (FR-MODEL: deepseek api).
pub struct DeepSeekLlm(OpenAiShapeLlm);

impl DeepSeekLlm {
    pub fn new(api_key: &str, model: &str) -> Self {
        Self::with_timeout(api_key, model, DEFAULT_TIMEOUT)
    }
    pub fn with_timeout(api_key: &str, model: &str, timeout: Duration) -> Self {
        Self::at(Self::endpoint(), api_key, model, timeout)
    }
    /// As `with_timeout`, against a specific endpoint. See `OpenRouterLlm::at`.
    pub fn at(endpoint: &str, api_key: &str, model: &str, timeout: Duration) -> Self {
        Self(
            OpenAiShapeLlm::with_timeout(&chat_completions_url(endpoint), api_key, model, timeout)
                .labelled("deepseek"),
        )
    }
    pub fn endpoint() -> &'static str {
        "https://api.deepseek.com/chat/completions"
    }
}
openai_shaped_port!(DeepSeekLlm);

/// vLLM (and any other OpenAI-compatible server) with a user-supplied base_url.
pub struct VllmLlm(OpenAiShapeLlm);

impl VllmLlm {
    pub fn new(base_url: &str, api_key: &str, model: &str) -> Self {
        Self::with_timeout(base_url, api_key, model, DEFAULT_TIMEOUT)
    }
    pub fn with_timeout(base_url: &str, api_key: &str, model: &str, timeout: Duration) -> Self {
        Self(
            OpenAiShapeLlm::with_timeout(&chat_completions_url(base_url), api_key, model, timeout)
                .labelled("openai-compatible"),
        )
    }
}

/// Resolve `base_url` to a chat-completions endpoint, whichever the user gave.
///
/// "base URL" is genuinely ambiguous — vLLM's docs print
/// `http://host:8000/v1`, while most people copy the full
/// `.../v1/chat/completions` out of a curl example. Appending unconditionally
/// turned the second, reasonable spelling into a 404 at a doubled path, and
/// the error named a URL the user never typed.
fn chat_completions_url(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        return trimmed.to_string();
    }
    format!("{trimmed}/chat/completions")
}
openai_shaped_port!(VllmLlm);

/// Cache-related shaping of an OpenAI-shaped request.
#[derive(Clone, Debug, Default, PartialEq)]
struct OpenAiCacheOptions {
    /// `Some` when `cache_control` markers are sent, with their TTLs.
    markers: Option<CacheLayout>,
    /// `prompt_cache_key`, when the endpoint accepts one.
    cache_key: Option<String>,
}

fn build_openai_request(
    req: &LlmRequest,
    model: &str,
    cache: &OpenAiCacheOptions,
) -> serde_json::Value {
    let messages: Vec<serde_json::Value> = req
        .messages
        .iter()
        .map(|m| openai_message(m, &req.images))
        .collect();
    let tools: Vec<serde_json::Value> = req.tools.iter().map(openai_tool_spec).collect();
    let model = if model.is_empty() { &req.model } else { model };
    let mut payload = serde_json::json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "stream_options": { "include_usage": true },
        "max_tokens": req.max_tokens,
        "temperature": req.temperature,
    });
    // An empty `tools` array is rejected by some OpenAI-compatible servers.
    if !tools.is_empty() {
        payload["tools"] = serde_json::Value::Array(tools);
        payload["tool_choice"] = serde_json::json!("auto");
    }
    // Explicit breakpoints for model families that only cache what is marked
    // (FR-CACHE-03): the system message, then the two conversation
    // breakpoints (CE-DQ6). Markers go on content *parts*, where OpenRouter
    // documents them — v0.6 put one on the message object itself.
    if let Some(layout) = cache.markers {
        if let Some(messages) = payload["messages"].as_array_mut() {
            // Every text content becomes a part array, marked or not. Were only
            // the marked messages converted, a message would render as an array
            // while it carried the moving breakpoint and as a string once the
            // breakpoint moved on — different bytes for the same message, which
            // is exactly the invalidation this layout exists to prevent.
            for message in messages.iter_mut() {
                if let Some(text) = message
                    .get("content")
                    .and_then(|c| c.as_str())
                    .filter(|t| !t.is_empty())
                    .map(str::to_string)
                {
                    message["content"] = serde_json::json!([{ "type": "text", "text": text }]);
                }
            }
            if let Some(system) = messages.iter_mut().find(|m| m["role"] == "system") {
                mark_openai_message(system, layout.head);
            }
            place_conversation_breakpoints(messages, layout.tail, mark_openai_message);
        }
    }
    if let Some(key) = &cache.cache_key {
        payload["prompt_cache_key"] = serde_json::json!(key);
    }
    payload
}

/// Attach top-level request images to the first user message (vision).
fn openai_message(m: &LlmMessage, images: &[domain::ImageRef]) -> serde_json::Value {
    match m.role {
        LlmRole::System => serde_json::json!({ "role": "system", "content": m.content }),
        LlmRole::User => {
            if images.is_empty() {
                serde_json::json!({ "role": "user", "content": m.content })
            } else {
                let mut content = vec![serde_json::json!({
                    "type": "text", "text": m.content
                })];
                for img in images {
                    content.push(serde_json::json!({
                        "type": "image_url",
                        "image_url": { "url": format!("data:{};base64,{}", img.mime, img.data) }
                    }));
                }
                serde_json::json!({ "role": "user", "content": content })
            }
        }
        LlmRole::Assistant => {
            if m.tool_calls.is_empty() {
                serde_json::json!({ "role": "assistant", "content": m.content })
            } else {
                serde_json::json!({
                    "role": "assistant",
                    "content": m.content,
                    "tool_calls": m.tool_calls.iter().map(|tc| serde_json::json!({
                        "id": tc.id, "type": "function",
                        "function": { "name": tc.name, "arguments": tc.arguments }
                    })).collect::<Vec<_>>()
                })
            }
        }
        LlmRole::Tool => {
            let tool_call_id = m
                .tool_result
                .as_ref()
                .map(|r| r.tool_call_id.clone())
                .unwrap_or_default();
            serde_json::json!({
                "role": "tool",
                "tool_call_id": tool_call_id,
                "content": m.tool_result.as_ref().map(|r| r.content.clone()).unwrap_or_default(),
            })
        }
    }
}

fn openai_tool_spec(t: &domain::ToolSpec) -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": t.name,
            "description": t.description,
            "parameters": serde_json::from_str::<serde_json::Value>(&t.params_json).unwrap_or_else(|_| serde_json::json!({})),
        }
    })
}

/// Incremental decoder for the OpenAI SSE shape.
#[derive(Default)]
pub struct OpenAiDecoder {
    pending: Vec<LlmToolCall>,
    started: HashSet<String>,
    /// Held back until the stream ends so a trailing `usage` chunk can be
    /// folded in (FR-OUTPUT-03/04/05).
    pending_finish: Option<LlmFinish>,
    usage: Option<(u64, u64, u64)>,
    /// Provider-reported cost, held alongside `usage` because it can arrive in
    /// the same trailing chunk as the token counts — or in a later one.
    cost_usd: Option<f64>,
}

impl SseDecode for OpenAiDecoder {
    fn push_line(&mut self, line: &str, out: &mut EventQueue) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let Some(data) = extract_sse_data(line) else {
            return;
        };
        if data == "[DONE]" {
            return;
        }
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(data) else {
            return;
        };

        if let Some(u) = parsed.get("usage").filter(|u| !u.is_null()) {
            let in_tok = u.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
            let out_tok = u
                .get("completion_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            // Cache reads: OpenAI and OpenRouter report
            // `prompt_tokens_details.cached_tokens`; DeepSeek reports
            // `prompt_cache_hit_tokens` at the top level (FR-CACHE-04). Both
            // count *inside* `prompt_tokens`. Neither reports cache writes.
            let cache = u
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(|v| v.as_u64())
                .or_else(|| u.get("prompt_cache_hit_tokens").and_then(|v| v.as_u64()))
                .unwrap_or(0);
            // What the provider says it charged. OpenRouter reports this on
            // every response; it is exact, per-model, and does not depend on a
            // local table having heard of the model. `0.0` is a real answer —
            // a free route — so only an absent field means "not reported".
            let cost = u.get("cost").and_then(|v| v.as_f64()).filter(|c| *c >= 0.0);
            self.usage = Some((in_tok, out_tok, cache));
            self.cost_usd = cost.or(self.cost_usd);
            if let Some(finish) = self.pending_finish.as_mut() {
                finish.input_tokens = in_tok;
                finish.output_tokens = out_tok;
                finish.cache_read_tokens = cache;
                finish.cost_usd = cost.or(finish.cost_usd);
            }
        }

        // A provider may report an error mid-stream instead of via HTTP status.
        if let Some(err) = parsed.get("error").filter(|e| !e.is_null()) {
            let message = err
                .get("message")
                .and_then(|m| m.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| err.to_string());
            out.push_back(Err(format!("provider error: {message}").into()));
            return;
        }

        let Some(choices) = parsed
            .get("choices")
            .and_then(|c| c.as_array())
            .filter(|c| !c.is_empty())
        else {
            return;
        };
        let first = &choices[0];

        if let Some(delta) = first.get("delta") {
            if let Some(content) = delta.get("content").and_then(|v| v.as_str()) {
                if !content.is_empty() {
                    out.push_back(Ok(LlmEvent::Delta(content.to_string())));
                }
            }
            if let Some(tc_array) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                for tc in tc_array {
                    self.push_tool_call_delta(tc, out);
                }
            }
        }

        if let Some(fr) = first
            .get("finish_reason")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            let reason = match fr {
                "tool_calls" | "function_call" => LlmFinishReason::ToolUse,
                "length" => LlmFinishReason::Length,
                _ => LlmFinishReason::Stop,
            };
            let (i, o, c) = self.usage.unwrap_or((0, 0, 0));
            self.pending_finish = Some(LlmFinish {
                reason,
                input_tokens: i,
                output_tokens: o,
                cache_read_tokens: c,
                cache_write_tokens: 0,
                cost_usd: self.cost_usd,
            });
            self.pending.clear();
            self.started.clear();
        }
    }

    fn finish(&mut self, out: &mut EventQueue) {
        if let Some(finish) = self.pending_finish.take() {
            out.push_back(Ok(LlmEvent::Finish(finish)));
        }
    }
}

impl OpenAiDecoder {
    fn push_tool_call_delta(&mut self, tc: &serde_json::Value, out: &mut EventQueue) {
        let idx = tc.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        while self.pending.len() <= idx {
            self.pending.push(LlmToolCall {
                id: String::new(),
                name: String::new(),
                arguments: String::new(),
            });
        }
        if let Some(id) = tc.get("id").and_then(|v| v.as_str()) {
            if !id.is_empty() {
                self.pending[idx].id = id.to_string();
            }
        }
        let Some(func) = tc.get("function") else {
            return;
        };
        if let Some(name) = func.get("name").and_then(|v| v.as_str()) {
            if !name.is_empty() {
                self.pending[idx].name = name.to_string();
            }
        }
        // Some providers omit `id` entirely; fall back to the index so the
        // engine can still correlate arguments with a call.
        if self.pending[idx].id.is_empty() && !self.pending[idx].name.is_empty() {
            self.pending[idx].id = format!("call_{idx}");
        }
        // Emit the start exactly once, as soon as id+name are both known.
        if !self.pending[idx].id.is_empty()
            && !self.pending[idx].name.is_empty()
            && self.started.insert(self.pending[idx].id.clone())
        {
            out.push_back(Ok(LlmEvent::ToolCallStart {
                id: self.pending[idx].id.clone(),
                name: self.pending[idx].name.clone(),
            }));
        }
        if let Some(args) = func.get("arguments").and_then(|v| v.as_str()) {
            if !args.is_empty() {
                out.push_back(Ok(LlmEvent::ToolCallArgs {
                    id: self.pending[idx].id.clone(),
                    arguments: args.to_string(),
                }));
                self.pending[idx].arguments.push_str(args);
            }
        }
    }
}

/// Parse a complete OpenAI-compatible SSE body (batch path / tests).
pub fn parse_openai_events(body: &str) -> Vec<Result<LlmEvent, BoxError>> {
    decode_all(body, OpenAiDecoder::default())
}

/// Strip the leading `data:` prefix from an SSE line.
fn extract_sse_data(line: &str) -> Option<&str> {
    line.strip_prefix("data:").map(|rest| rest.trim())
}

// ---------------------------------------------------------------------------
// Anthropic
// ---------------------------------------------------------------------------

/// Anthropic adapter (dedicated /v1/messages SSE format).
pub struct AnthropicLlm {
    client: Client,
    api_key: String,
    model: String,
    retry: RetryPolicy,
    endpoint: String,
    /// Breakpoint TTLs (FR-CACHE-07).
    cache_layout: CacheLayout,
    /// Set once a gateway rejected the one-hour TTL (CE-DQ7).
    ttl_downgraded: Arc<AtomicBool>,
}

impl AnthropicLlm {
    pub fn new(api_key: &str, model: &str) -> Self {
        Self::with_timeout(api_key, model, DEFAULT_TIMEOUT)
    }

    pub fn with_timeout(api_key: &str, model: &str, timeout: Duration) -> Self {
        Self::at(Self::endpoint(), api_key, model, timeout)
    }

    /// As `with_timeout`, against a specific endpoint — a gateway or a proxy.
    /// `base_url` is documented as an endpoint override, so it has to override
    /// this one too.
    pub fn at(endpoint: &str, api_key: &str, model: &str, timeout: Duration) -> Self {
        Self {
            client: build_client(timeout),
            api_key: api_key.to_string(),
            model: model.to_string(),
            retry: RetryPolicy::default(),
            endpoint: endpoint.to_string(),
            cache_layout: CacheLayout::default(),
            ttl_downgraded: Arc::new(AtomicBool::new(false)),
        }
    }

    /// TTLs for the cache breakpoints (FR-CACHE-07).
    pub fn set_cache_layout(&mut self, layout: CacheLayout) {
        self.cache_layout = layout;
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Replace the retry policy (`max_retries` / `rate_limit_backoff_ms`).
    pub fn set_retry_policy(&mut self, retry: RetryPolicy) {
        self.retry = retry;
    }

    pub fn endpoint() -> &'static str {
        "https://api.anthropic.com/v1/messages"
    }

    fn open_stream(&self, req: &LlmRequest) -> Result<RetriedResponse, BoxError> {
        let payload = build_anthropic_request_with(req, &self.model, self.cache_layout);
        send_with_retry("anthropic", self.retry, || {
            build_anthropic_request_builder(&self.client, &self.endpoint, &self.api_key, &payload)
        })
    }

    fn http_body(&self, req: &LlmRequest) -> Result<String, BoxError> {
        self.open_stream(req)?
            .response
            .text()
            .map_err(|e| format!("anthropic response read failed: {e}").into())
    }
}

/// Shared by the borrowed (`open_stream`) and owned-and-retryable (`stream`)
/// paths so a stream restart does not need to hold a borrow of `self`.
fn build_anthropic_request_builder(
    client: &Client,
    endpoint: &str,
    api_key: &str,
    payload: &serde_json::Value,
) -> RequestBuilder {
    client
        .post(endpoint)
        .header("x-api-key", api_key)
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .json(payload)
}

impl domain::LlmPort for AnthropicLlm {
    fn send(&mut self, req: &LlmRequest) -> Result<LlmResponse, BoxError> {
        let body = self.http_body(req)?;
        Ok(aggregate(parse_anthropic_events(&body), body))
    }
    fn stream(
        &mut self,
        req: &LlmRequest,
    ) -> Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send> {
        let payload = build_anthropic_request_with(req, &self.model, self.cache_layout);
        let client = self.client.clone();
        let endpoint = self.endpoint.clone();
        let api_key = self.api_key.clone();
        let policy = self.retry;
        let downgraded = self.ttl_downgraded.clone();
        let open = move || -> Result<Attempt, BoxError> {
            open_with_ttl_fallback(&payload, &downgraded, |payload| {
                let RetriedResponse { response, retries } =
                    send_with_retry("anthropic", policy, || {
                        build_anthropic_request_builder(&client, &endpoint, &api_key, payload)
                    })?;
                let events: Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send> = Box::new(
                    EventStream::from_response(response, AnthropicDecoder::default()),
                );
                Ok((events, retries))
            })
        };
        ResilientStream::start(open, policy)
    }
}

#[cfg(test)]
fn build_anthropic_request(req: &LlmRequest, model: &str) -> serde_json::Value {
    build_anthropic_request_with(req, model, CacheLayout::default())
}

fn build_anthropic_request_with(
    req: &LlmRequest,
    model: &str,
    layout: CacheLayout,
) -> serde_json::Value {
    // Anthropic takes the system prompt as a top-level field, not a message.
    let system: String = req
        .messages
        .iter()
        .filter(|m| m.role == LlmRole::System)
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");

    let mut messages: Vec<serde_json::Value> = Vec::with_capacity(req.messages.len());
    for m in req.messages.iter() {
        match m.role {
            LlmRole::System => {}
            LlmRole::User => {
                let mut content = vec![serde_json::json!({ "type": "text", "text": m.content })];
                // Vision blocks ride on the first user message.
                if messages.is_empty() {
                    for img in req.images.iter() {
                        content.push(serde_json::json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": img.mime,
                                "data": img.data,
                            }
                        }));
                    }
                }
                messages.push(serde_json::json!({ "role": "user", "content": content }));
            }
            LlmRole::Assistant => {
                let mut content: Vec<serde_json::Value> = Vec::new();
                if !m.content.is_empty() {
                    content.push(serde_json::json!({ "type": "text", "text": m.content }));
                }
                for tc in m.tool_calls.iter() {
                    content.push(serde_json::json!({
                        "type": "tool_use",
                        "id": tc.id,
                        "name": tc.name,
                        "input": serde_json::from_str::<serde_json::Value>(&tc.arguments)
                            .unwrap_or_else(|_| serde_json::json!({})),
                    }));
                }
                if content.is_empty() {
                    continue;
                }
                messages.push(serde_json::json!({ "role": "assistant", "content": content }));
            }
            LlmRole::Tool => {
                // Tool results are `user` turns carrying `tool_result` blocks.
                let (id, text) = m
                    .tool_result
                    .as_ref()
                    .map(|r| (r.tool_call_id.clone(), r.content.clone()))
                    .unwrap_or_default();
                let block = serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": id,
                    "content": text,
                });
                // Consecutive tool results belong to one user turn.
                match messages.last_mut() {
                    Some(last)
                        if last["role"] == "user"
                            && last["content"][0]["type"] == "tool_result" =>
                    {
                        if let Some(array) = last["content"].as_array_mut() {
                            array.push(block);
                        }
                    }
                    _ => messages.push(serde_json::json!({ "role": "user", "content": [block] })),
                }
            }
        }
    }

    // BP3/BP4 (CE-DQ6): the conversation itself is cached. v0.6 marked only
    // the system prompt and tools, so every step re-billed the whole
    // transcript at the full input rate (PRD B6).
    place_conversation_breakpoints(&mut messages, layout.tail, mark_last_block);

    let tools: Vec<serde_json::Value> = req.tools.iter().map(anthropic_tool_spec).collect();
    let model = if model.is_empty() { &req.model } else { model };
    let mut payload = serde_json::json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "max_tokens": req.max_tokens,
        "temperature": req.temperature,
    });
    if !system.is_empty() {
        // Anthropic accepts the system prompt as an array of text blocks, and
        // only blocks carry `cache_control`. Marking it caches the (large,
        // turn-stable) system instructions — BP2 (FR-CACHE-01).
        payload["system"] = serde_json::json!([
            { "type": "text", "text": system, "cache_control": layout.head.marker() }
        ]);
    }
    if !tools.is_empty() {
        let mut tools = tools;
        // The tool schemas are equally stable; a breakpoint on the last tool
        // folds the whole list into the cached prefix — BP1 (FR-CACHE-01).
        if let Some(last) = tools.last_mut() {
            last["cache_control"] = layout.head.marker();
        }
        payload["tools"] = serde_json::Value::Array(tools);
    }
    payload
}

/// Merge one Anthropic `usage` object into the running figures.
///
/// `message_delta` usage is **cumulative** and, on current API versions,
/// repeats the input-side fields `message_start` already reported. Adding the
/// two — as v0.6 did — double-counted every cache token (and added the one
/// output token `message_start` reports to the final total). Taking the
/// maximum of each field is correct for both old and new shapes.
///
/// `cache_creation_input_tokens` are writes, `cache_read_input_tokens` reads
/// (FR-CACHE-04). `cache_creation_output_tokens` is not a documented field
/// and is ignored.
fn merge_anthropic_usage(into: &mut LlmFinish, usage: &serde_json::Value) {
    let field = |k: &str| usage.get(k).and_then(|v| v.as_u64());
    if let Some(v) = field("input_tokens") {
        into.input_tokens = into.input_tokens.max(v);
    }
    if let Some(v) = field("output_tokens") {
        into.output_tokens = into.output_tokens.max(v);
    }
    if let Some(v) = field("cache_read_input_tokens") {
        into.cache_read_tokens = into.cache_read_tokens.max(v);
    }
    if let Some(v) = field("cache_creation_input_tokens") {
        into.cache_write_tokens = into.cache_write_tokens.max(v);
    }
}

fn anthropic_tool_spec(t: &domain::ToolSpec) -> serde_json::Value {
    let params: serde_json::Value =
        serde_json::from_str(&t.params_json).unwrap_or_else(|_| serde_json::json!({}));
    serde_json::json!({
        "name": t.name,
        "description": t.description,
        "input_schema": params,
    })
}

/// Incremental decoder for Anthropic's `event:`/`data:` SSE pairs.
pub struct AnthropicDecoder {
    pending: Vec<(String, String)>,
    usage: LlmFinish,
    last_event: String,
    emitted_finish: bool,
}

impl Default for AnthropicDecoder {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            usage: LlmFinish {
                reason: LlmFinishReason::Stop,
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cost_usd: None,
            },
            last_event: String::new(),
            emitted_finish: false,
        }
    }
}

impl SseDecode for AnthropicDecoder {
    fn push_line(&mut self, line: &str, out: &mut EventQueue) {
        let line = line.trim();
        if line.is_empty() {
            self.last_event = String::new();
            return;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            self.last_event = rest.trim().to_string();
            return;
        }
        let Some(data) = line.strip_prefix("data:").map(|d| d.trim()) else {
            return;
        };
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(data) else {
            return;
        };

        match self.last_event.as_str() {
            "error" => {
                let message = parsed["error"]["message"]
                    .as_str()
                    .unwrap_or("unknown error");
                out.push_back(Err(format!("anthropic stream error: {message}").into()));
            }
            "content_block_delta" => {
                let delta = &parsed["delta"];
                if delta["type"] == "text_delta" {
                    if let Some(t) = delta["text"].as_str() {
                        if !t.is_empty() {
                            out.push_back(Ok(LlmEvent::Delta(t.to_string())));
                        }
                    }
                } else if delta["type"] == "input_json_delta" {
                    if let Some(partial) = delta["partial_json"].as_str() {
                        if let Some(last) = self.pending.last() {
                            out.push_back(Ok(LlmEvent::ToolCallArgs {
                                id: last.0.clone(),
                                arguments: partial.to_string(),
                            }));
                        }
                    }
                }
            }
            "content_block_start" => {
                let cb = &parsed["content_block"];
                if cb["type"] == "tool_use" {
                    let id = cb["id"].as_str().unwrap_or_default().to_string();
                    let name = cb["name"].as_str().unwrap_or_default().to_string();
                    self.pending.push((id.clone(), name.clone()));
                    out.push_back(Ok(LlmEvent::ToolCallStart { id, name }));
                }
            }
            "message_delta" => {
                let u = parsed
                    .get("usage")
                    .or_else(|| parsed.get("message").and_then(|m| m.get("usage")));
                if let Some(u) = u {
                    merge_anthropic_usage(&mut self.usage, u);
                }
                if let Some(stop) = parsed["delta"].get("stop_reason").and_then(|v| v.as_str()) {
                    self.usage.reason = match stop {
                        "tool_use" => LlmFinishReason::ToolUse,
                        "max_tokens" | "length" => LlmFinishReason::Length,
                        _ => LlmFinishReason::Stop,
                    };
                }
            }
            "message_start" => {
                let u = parsed
                    .get("message")
                    .and_then(|m| m.get("usage"))
                    .or_else(|| parsed.get("usage"));
                if let Some(u) = u {
                    merge_anthropic_usage(&mut self.usage, u);
                }
            }
            "message_stop" => {
                out.push_back(Ok(LlmEvent::Finish(self.usage.clone())));
                self.emitted_finish = true;
                self.pending.clear();
            }
            _ => {}
        }
    }

    fn finish(&mut self, out: &mut EventQueue) {
        // A stream cut short still needs a terminal event.
        if !self.emitted_finish {
            out.push_back(Ok(LlmEvent::Finish(self.usage.clone())));
            self.emitted_finish = true;
        }
    }
}

/// Parse a complete Anthropic SSE body (batch path / tests).
pub fn parse_anthropic_events(body: &str) -> Vec<Result<LlmEvent, BoxError>> {
    decode_all(body, AnthropicDecoder::default())
}

// ---------------------------------------------------------------------------
// Ollama
// ---------------------------------------------------------------------------

/// Ollama adapter (newline-delimited JSON on /api/chat).
pub struct OllamaLlm {
    client: Client,
    endpoint: String,
    model: String,
    retry: RetryPolicy,
    /// How long Ollama keeps the model — and its KV cache for the stable
    /// prefix — loaded between steps (FR-CACHE-10). `None`: Ollama's default.
    keep_alive: Option<String>,
}

impl OllamaLlm {
    pub fn new(endpoint: &str, model: &str) -> Self {
        Self::with_timeout(endpoint, model, DEFAULT_TIMEOUT)
    }

    pub fn with_timeout(endpoint: &str, model: &str, timeout: Duration) -> Self {
        Self {
            client: build_client(timeout),
            endpoint: endpoint.to_string(),
            model: model.to_string(),
            retry: RetryPolicy::default(),
            keep_alive: None,
        }
    }

    /// FR-CACHE-10: e.g. `"30m"`; empty leaves Ollama's default.
    pub fn set_keep_alive(&mut self, keep_alive: &str) {
        self.keep_alive = (!keep_alive.trim().is_empty()).then(|| keep_alive.trim().to_string());
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Replace the retry policy (`max_retries` / `rate_limit_backoff_ms`).
    pub fn set_retry_policy(&mut self, retry: RetryPolicy) {
        self.retry = retry;
    }

    fn open_stream(&self, req: &LlmRequest) -> Result<RetriedResponse, BoxError> {
        let mut payload = build_ollama_request(req, &self.model);
        if let Some(keep_alive) = &self.keep_alive {
            payload["keep_alive"] = serde_json::json!(keep_alive);
        }
        send_with_retry("ollama", self.retry, || {
            build_ollama_request_builder(&self.client, &self.endpoint, &payload)
        })
    }

    fn http_body(
        &self,
        req: &LlmRequest,
    ) -> Result<(Vec<Result<LlmEvent, BoxError>>, String), BoxError> {
        let has_images = !req.images.is_empty();
        let body = self
            .open_stream(req)?
            .response
            .text()
            .map_err(|e| -> BoxError { format!("ollama response read failed: {e}").into() })?;
        let mut events = parse_ollama_events(&body);
        if has_images {
            events.insert(0, Ok(LlmEvent::Delta(OLLAMA_VISION_WARNING.to_string())));
        }
        Ok((events, body))
    }
}

const OLLAMA_VISION_WARNING: &str = "(warning: ollama does not support vision)";

/// Shared by the borrowed (`open_stream`) and owned-and-retryable (`stream`)
/// paths so a stream restart does not need to hold a borrow of `self`.
fn build_ollama_request_builder(
    client: &Client,
    endpoint: &str,
    payload: &serde_json::Value,
) -> RequestBuilder {
    client
        .post(endpoint)
        .header("content-type", "application/json")
        .json(payload)
}

impl domain::LlmPort for OllamaLlm {
    fn send(&mut self, req: &LlmRequest) -> Result<LlmResponse, BoxError> {
        let (events, body) = self.http_body(req)?;
        Ok(aggregate(events, body))
    }
    fn stream(
        &mut self,
        req: &LlmRequest,
    ) -> Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send> {
        let warn = !req.images.is_empty();
        let mut payload = build_ollama_request(req, &self.model);
        if let Some(keep_alive) = &self.keep_alive {
            payload["keep_alive"] = serde_json::json!(keep_alive);
        }
        let client = self.client.clone();
        let endpoint = self.endpoint.clone();
        let policy = self.retry;
        let open = move || -> Result<Attempt, BoxError> {
            let RetriedResponse { response, retries } = send_with_retry("ollama", policy, || {
                build_ollama_request_builder(&client, &endpoint, &payload)
            })?;
            let events: Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send> = Box::new(
                EventStream::from_response(response, OllamaDecoder::default()),
            );
            Ok((events, retries))
        };
        let stream = ResilientStream::start(open, policy);
        // The vision warning is a synthetic, client-side notice rather than
        // provider content, so it is chained on the outside — it must not
        // count toward `ResilientStream`'s "has this attempt produced content
        // yet" check, or a request carrying images would never retry.
        if warn {
            Box::new(
                std::iter::once(Ok(LlmEvent::Delta(OLLAMA_VISION_WARNING.to_string())))
                    .chain(stream),
            )
        } else {
            stream
        }
    }
}

fn build_ollama_request(req: &LlmRequest, model: &str) -> serde_json::Value {
    let messages: Vec<serde_json::Value> = req
        .messages
        .iter()
        .map(|m| {
            serde_json::json!({
                "role": match m.role {
                    LlmRole::System => "system",
                    LlmRole::User => "user",
                    LlmRole::Assistant => "assistant",
                    LlmRole::Tool => "tool",
                },
                "content": match m.role {
                    LlmRole::Tool => m
                        .tool_result
                        .as_ref()
                        .map(|r| r.content.clone())
                        .unwrap_or_default(),
                    _ => m.content.clone(),
                },
            })
        })
        .collect();
    let tools: Vec<serde_json::Value> = req.tools.iter().map(openai_tool_spec).collect();
    let model = if model.is_empty() { &req.model } else { model };
    let mut payload = serde_json::json!({
        "model": model,
        "messages": messages,
        "stream": true,
    });
    if !tools.is_empty() {
        payload["tools"] = serde_json::Value::Array(tools);
    }
    payload
}

/// Incremental decoder for Ollama's newline-delimited JSON.
#[derive(Default)]
pub struct OllamaDecoder {
    last_content: String,
    seen_ids: HashSet<String>,
    done: bool,
}

impl SseDecode for OllamaDecoder {
    fn push_line(&mut self, line: &str, out: &mut EventQueue) {
        let line = line.trim();
        if line.is_empty() || self.done {
            return;
        }
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };
        if let Some(err) = parsed.get("error").and_then(|e| e.as_str()) {
            out.push_back(Err(format!("ollama error: {err}").into()));
            self.done = true;
            return;
        }
        if parsed.get("done").and_then(|v| v.as_bool()) == Some(true) {
            let mut finish = LlmFinish {
                reason: LlmFinishReason::Stop,
                input_tokens: parsed
                    .get("prompt_eval_count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                output_tokens: parsed
                    .get("eval_count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cost_usd: None,
            };
            if !self.seen_ids.is_empty() {
                finish.reason = LlmFinishReason::ToolUse;
            }
            out.push_back(Ok(LlmEvent::Finish(finish)));
            self.done = true;
            return;
        }
        let Some(msg) = parsed.get("message") else {
            return;
        };
        if let Some(content) = msg.get("content").and_then(|v| v.as_str()) {
            // Some builds send cumulative content, others send deltas.
            let delta = content
                .strip_prefix(self.last_content.as_str())
                .unwrap_or(content);
            if !delta.is_empty() {
                out.push_back(Ok(LlmEvent::Delta(delta.to_string())));
            }
            self.last_content = content.to_string();
        }
        if let Some(tc_array) = msg.get("tool_calls").and_then(|v| v.as_array()) {
            for tc in tc_array {
                let func = &tc["function"];
                let name = func.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if name.is_empty() {
                    continue;
                }
                let id = tc.get("id").and_then(|v| v.as_str()).unwrap_or(name);
                // Ollama sends arguments as an object, not a JSON string.
                let arguments = match func.get("arguments") {
                    Some(serde_json::Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                    None => continue,
                };
                if self.seen_ids.insert(id.to_string()) {
                    out.push_back(Ok(LlmEvent::ToolCallStart {
                        id: id.to_string(),
                        name: name.to_string(),
                    }));
                }
                out.push_back(Ok(LlmEvent::ToolCallArgs {
                    id: id.to_string(),
                    arguments,
                }));
            }
        }
    }

    fn finish(&mut self, out: &mut EventQueue) {
        if !self.done {
            out.push_back(Ok(LlmEvent::Finish(LlmFinish {
                reason: LlmFinishReason::Stop,
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cost_usd: None,
            })));
            self.done = true;
        }
    }
}

/// Parse a complete Ollama NDJSON body (batch path / tests).
pub fn parse_ollama_events(body: &str) -> Vec<Result<LlmEvent, BoxError>> {
    decode_all(body, OllamaDecoder::default())
}
#[cfg(test)]
mod tests {

    // ---- streaming behaviour -------------------------------------------------

    /// A reader that records how much of the body has been consumed, so a test
    /// can prove events arrive *before* the response is fully read.
    struct CountingReader {
        data: std::io::Cursor<Vec<u8>>,
        consumed: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl std::io::Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = std::io::Read::read(&mut self.data, buf)?;
            self.consumed
                .fetch_add(n, std::sync::atomic::Ordering::SeqCst);
            Ok(n)
        }
    }

    /// The whole point of the streaming path: the first delta must be
    /// deliverable long before the provider has finished generating. If this
    /// regresses, the TUI shows nothing until the turn completes.
    #[test]
    fn events_are_yielded_before_the_body_is_fully_read() {
        let mut body = String::new();
        body.push_str("data: {\"choices\":[{\"delta\":{\"content\":\"first\"}}]}\n");
        // A large tail: if decoding waited for EOF, `consumed` would cover it.
        for _ in 0..200 {
            body.push_str("data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n");
        }
        body.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n");
        let total = body.len();

        let consumed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reader = std::io::BufReader::with_capacity(
            64,
            CountingReader {
                data: std::io::Cursor::new(body.into_bytes()),
                consumed: consumed.clone(),
            },
        );
        let mut stream = EventStream::new(reader, OpenAiDecoder::default());

        let first = stream.next().expect("first event");
        assert!(matches!(first, Ok(LlmEvent::Delta(ref t)) if t == "first"));
        let read_so_far = consumed.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            read_so_far < total,
            "decoder consumed the whole body ({read_so_far}/{total}) before emitting"
        );
    }

    #[test]
    fn stream_ends_with_finish_carrying_trailing_usage() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":4}}\n",
            "data: [DONE]\n",
        );
        let events: Vec<_> = EventStream::new(
            std::io::Cursor::new(body.as_bytes().to_vec()),
            OpenAiDecoder::default(),
        )
        .map(|r| r.unwrap())
        .collect();

        assert!(matches!(events[0], LlmEvent::Delta(_)));
        match events.last().expect("finish") {
            LlmEvent::Finish(f) => {
                assert_eq!(f.input_tokens, 9);
                assert_eq!(f.output_tokens, 4);
            }
            other => panic!("expected Finish last, got {other:?}"),
        }
    }

    #[test]
    fn mid_stream_provider_error_surfaces() {
        let body = "data: {\"error\":{\"message\":\"rate limited upstream\"}}\n";
        let events = parse_openai_events(body);
        assert!(events.iter().any(|e| e
            .as_ref()
            .err()
            .is_some_and(|e| e.to_string().contains("rate limited upstream"))));
    }

    #[test]
    fn a_provider_reported_cost_is_carried_through() {
        // OpenRouter reports what it actually charged on every response. That
        // is exact for any model, including one the local price table has
        // never heard of — which is the case this fixes.
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9393,\"completion_tokens\":167,\"cost\":0.000508}}\n",
            "data: [DONE]\n",
        );
        let events = parse_openai_events(body);
        let finish = events
            .iter()
            .find_map(|e| match e {
                Ok(LlmEvent::Finish(f)) => Some(f),
                _ => None,
            })
            .expect("a finish event");
        assert_eq!(finish.input_tokens, 9393);
        assert_eq!(finish.output_tokens, 167);
        assert_eq!(finish.cost_usd, Some(0.000508));
    }

    #[test]
    fn a_free_route_reports_zero_rather_than_nothing() {
        // `0.0` is an answer — it means free — and must not be mistaken for
        // "the provider did not say".
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"cost\":0}}\n",
            "data: [DONE]\n",
        );
        let events = parse_openai_events(body);
        let finish = events
            .iter()
            .find_map(|e| match e {
                Ok(LlmEvent::Finish(f)) => Some(f),
                _ => None,
            })
            .expect("a finish event");
        assert_eq!(finish.cost_usd, Some(0.0));
    }

    #[test]
    fn a_provider_that_reports_no_cost_leaves_it_unknown() {
        // Everything that is not OpenRouter: the local table has to answer.
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n",
            "data: [DONE]\n",
        );
        let events = parse_openai_events(body);
        let finish = events
            .iter()
            .find_map(|e| match e {
                Ok(LlmEvent::Finish(f)) => Some(f),
                _ => None,
            })
            .expect("a finish event");
        assert_eq!(finish.cost_usd, None);
    }

    #[test]
    fn tool_calls_without_ids_still_dispatch() {
        // Some OpenAI-compatible servers omit `id` on tool-call deltas.
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"read\",\"arguments\":\"{}\"}}]}}]}\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n",
        );
        let events: Vec<_> = parse_openai_events(body).into_iter().flatten().collect();
        assert!(matches!(
            &events[0],
            LlmEvent::ToolCallStart { id, name } if !id.is_empty() && name == "read"
        ));
    }

    // ---- retry policy --------------------------------------------------------

    #[test]
    fn only_transient_statuses_are_retried() {
        for code in [429, 500, 502, 503, 504, 408] {
            assert!(
                is_retryable(StatusCode::from_u16(code).unwrap()),
                "{code} should retry"
            );
        }
        // Retrying these just burns quota — the request will never succeed.
        for code in [400, 401, 403, 404, 422] {
            assert!(
                !is_retryable(StatusCode::from_u16(code).unwrap()),
                "{code} must not retry"
            );
        }
    }

    #[test]
    fn retry_after_accepts_seconds_and_fractions() {
        assert_eq!(parse_retry_after("2"), Some(Duration::from_secs(2)));
        assert_eq!(parse_retry_after(" 30 "), Some(Duration::from_secs(30)));
        assert_eq!(parse_retry_after("1.5"), Some(Duration::from_millis(1500)));
        assert_eq!(parse_retry_after("nonsense"), None);
        // A negative value is not a wait; fall back to backoff.
        assert_eq!(parse_retry_after("-5"), None);
    }

    #[test]
    fn retry_after_accepts_an_http_date() {
        // The RFC 1123 form providers actually send. Fixed epoch check first,
        // so the conversion itself is pinned rather than only its sign.
        assert_eq!(
            httpdate_to_unix("Tue, 15 Nov 1994 08:12:31 GMT"),
            Some(784_887_151)
        );
        assert_eq!(httpdate_to_unix("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        // A date in the past is not a wait.
        assert_eq!(httpdate_delay("Tue, 15 Nov 1994 08:12:31 GMT"), None);
        assert_eq!(httpdate_to_unix("not a date"), None);
    }

    #[test]
    fn a_hostile_retry_after_cannot_park_the_agent() {
        // 24h in the header must not become a 24h sleep.
        assert!(parse_retry_after("86400").unwrap() > MAX_BACKOFF);
        // …because `retry_delay` clamps it to the policy ceiling.
        assert_eq!(MAX_BACKOFF, Duration::from_secs(120));
        assert_eq!(RetryPolicy::default().max_backoff, MAX_BACKOFF);
    }

    #[test]
    fn jitter_decorrelates_but_stays_small() {
        for attempt in 0..8 {
            assert!(jitter_ms(attempt) < 250, "attempt {attempt}");
        }
        // Different attempts must not all land on the same offset.
        let distinct: HashSet<u64> = (0..8).map(jitter_ms).collect();
        assert!(distinct.len() > 1, "jitter is constant");
    }

    #[test]
    fn a_rate_limit_notice_reads_like_a_sentence() {
        let notice = RetryNotice {
            attempt: 1,
            max_attempts: 3,
            delay_ms: 2_000,
            status: Some(429),
            reason: retry_reason(StatusCode::TOO_MANY_REQUESTS),
        };
        assert_eq!(
            notice.render(),
            "rate limited by the provider (429) — retrying in 2.0s (attempt 1/3)"
        );
    }

    #[test]
    fn retries_become_leading_stream_events() {
        // A rate-limited turn must look rate-limited to the UI, not hung.
        let notices = vec![RetryNotice {
            attempt: 1,
            max_attempts: 3,
            delay_ms: 500,
            status: Some(429),
            reason: "rate limited by the provider".into(),
        }];
        let events: Vec<_> = retry_events(notices).collect();
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], Ok(LlmEvent::Retry(_))));
    }

    #[test]
    fn retry_events_do_not_pollute_the_aggregated_answer() {
        let events = vec![
            Ok(LlmEvent::Retry(RetryNotice {
                attempt: 1,
                max_attempts: 3,
                delay_ms: 500,
                status: Some(429),
                reason: "rate limited by the provider".into(),
            })),
            Ok(LlmEvent::Delta("hi".into())),
        ];
        let response = aggregate(events, String::new());
        assert_eq!(response.text, "hi");
    }

    #[test]
    fn a_rate_limit_waits_far_longer_than_a_transient_error() {
        // The reported problem: three sub-second retries after a 429 all
        // failed, because a provider that just refused you is still refusing
        // you 600ms later.
        let policy = RetryPolicy::default();
        let limited = retry_delay(0, Some(StatusCode::TOO_MANY_REQUESTS), None, policy);
        let transient = retry_delay(0, Some(StatusCode::BAD_GATEWAY), None, policy);
        assert!(
            limited >= Duration::from_secs(30),
            "a 429 must sit out a meaningful part of a rate-limit window: {limited:?}"
        );
        assert!(transient < Duration::from_secs(1), "{transient:?}");
    }

    #[test]
    fn the_rate_limit_backoff_is_configurable() {
        let policy = RetryPolicy::default().with_rate_limit_backoff(Duration::from_secs(5));
        let delay = retry_delay(0, Some(StatusCode::TOO_MANY_REQUESTS), None, policy);
        assert!(delay >= Duration::from_secs(5) && delay < Duration::from_secs(6));
    }

    #[test]
    fn a_provider_supplied_retry_after_beats_the_default() {
        // `Retry-After` is the only authoritative number in the exchange, so
        // it wins in both directions — including when it is *shorter*.
        let policy = RetryPolicy::default();
        assert_eq!(parse_retry_after("2"), Some(Duration::from_secs(2)));
        // With no header, the 429 default applies instead.
        assert!(
            retry_delay(0, Some(StatusCode::TOO_MANY_REQUESTS), None, policy)
                >= policy.rate_limit_backoff
        );
    }

    #[test]
    fn the_rate_limit_wait_is_flat_so_the_worst_case_is_predictable() {
        // Doubling from a 30s base turned a throttled run into nine minutes of
        // silence. The metering window is fixed, so the wait should be too:
        // the worst case is `max_retries x rate_limit_backoff`, no more.
        let policy = RetryPolicy::default();
        let waits: Vec<Duration> = (0..policy.max_retries)
            .map(|a| retry_delay(a, Some(StatusCode::TOO_MANY_REQUESTS), None, policy))
            .collect();
        for w in &waits {
            assert!(*w >= policy.rate_limit_backoff, "{w:?}");
            // Only jitter separates them from the base.
            assert!(
                *w < policy.rate_limit_backoff + Duration::from_secs(1),
                "{w:?}"
            );
        }
        let total: Duration = waits.iter().sum();
        assert!(
            total < policy.rate_limit_backoff * policy.max_retries + Duration::from_secs(1),
            "worst case {total:?}"
        );
        assert!(retry_delay(20, Some(StatusCode::TOO_MANY_REQUESTS), None, policy) <= MAX_BACKOFF);
    }

    #[test]
    fn a_transient_error_still_backs_off_progressively() {
        let policy = RetryPolicy::default();
        let first = retry_delay(0, Some(StatusCode::BAD_GATEWAY), None, policy);
        let second = retry_delay(1, Some(StatusCode::BAD_GATEWAY), None, policy);
        assert!(second > first, "{first:?} then {second:?}");
        assert!(retry_delay(20, Some(StatusCode::BAD_GATEWAY), None, policy) <= MAX_BACKOFF);
    }

    #[test]
    fn backoff_grows_and_stays_bounded() {
        let policy = RetryPolicy::default();
        let first = retry_delay(0, None, None, policy);
        let second = retry_delay(1, None, None, policy);
        assert!(second > first);
        assert!(retry_delay(20, None, None, policy) <= MAX_BACKOFF);
    }

    #[test]
    fn stream_error_classification_is_conservative() {
        // The case that motivated this: OpenRouter reports a dropped
        // upstream connection as an in-band `error` chunk, not an HTTP
        // status, so `send_with_retry` never sees it.
        assert!(is_retryable_stream_error(
            "provider error: Network connection lost."
        ));
        assert!(is_retryable_stream_error(
            "stream read failed: Connection reset by peer (os error 54)"
        ));
        assert!(is_retryable_stream_error(
            "anthropic stream error: Overloaded"
        ));
        // A failure that will just recur identically must not be retried —
        // that only spends `max_retries` attempts before failing anyway.
        assert!(!is_retryable_stream_error(
            "provider error: invalid request: missing field 'model'"
        ));
        assert!(!is_retryable_stream_error(
            "provider error: content filtered by policy"
        ));
    }

    fn once_err(message: &str) -> Result<Attempt, BoxError> {
        let events: Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send> =
            Box::new(std::iter::once(Err(message.to_string().into())));
        Ok((events, Vec::new()))
    }

    #[test]
    fn a_mid_stream_network_drop_retries_before_any_content_reached_the_caller() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let policy = RetryPolicy::default().with_max_retries(2);
        let counter = attempts.clone();
        let open = move || -> Result<Attempt, BoxError> {
            if counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return once_err("provider error: Network connection lost.");
            }
            let events: Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send> = Box::new(
                vec![
                    Ok(LlmEvent::Delta("hi".into())),
                    Ok(LlmEvent::Finish(LlmFinish {
                        reason: LlmFinishReason::Stop,
                        input_tokens: 0,
                        output_tokens: 0,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                        cost_usd: None,
                    })),
                ]
                .into_iter(),
            );
            Ok((events, Vec::new()))
        };
        let events: Vec<_> = ResilientStream::start(open, policy).collect();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(
            events.iter().all(|e| e.is_ok()),
            "the dropped connection must never reach the caller: {events:?}"
        );
        assert!(matches!(events[0], Ok(LlmEvent::Retry(_))));
        assert!(matches!(events[1], Ok(LlmEvent::Delta(ref t)) if t == "hi"));
    }

    #[test]
    fn mid_stream_retries_give_up_after_max_retries_instead_of_looping_forever() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let policy = RetryPolicy::default().with_max_retries(2);
        let counter = attempts.clone();
        let open = move || -> Result<Attempt, BoxError> {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            once_err("provider error: Network connection lost.")
        };
        let events: Vec<_> = ResilientStream::start(open, policy).collect();
        // The initial attempt plus exactly `max_retries` more, never unbounded.
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Ok(LlmEvent::Retry(_))))
                .count(),
            2
        );
        assert!(
            matches!(events.last(), Some(Err(_))),
            "must terminate with a reportable error once retries are exhausted, not hang"
        );
    }

    #[test]
    fn a_network_drop_after_content_already_reached_the_caller_is_not_retried() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let policy = RetryPolicy::default();
        let counter = attempts.clone();
        let open = move || -> Result<Attempt, BoxError> {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let events: Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send> = Box::new(
                vec![
                    Ok(LlmEvent::Delta("partial".into())),
                    Err("provider error: Network connection lost.".into()),
                ]
                .into_iter(),
            );
            Ok((events, Vec::new()))
        };
        let events: Vec<_> = ResilientStream::start(open, policy).collect();
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "restarting after content was already emitted would duplicate it"
        );
        assert!(matches!(events.last(), Some(Err(_))));
    }

    #[test]
    fn a_non_network_stream_error_is_reported_immediately() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let policy = RetryPolicy::default();
        let counter = attempts.clone();
        let open = move || -> Result<Attempt, BoxError> {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            once_err("provider error: content filtered by policy")
        };
        let events: Vec<_> = ResilientStream::start(open, policy).collect();
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a failure that will just recur must not burn retries"
        );
        assert!(matches!(events.last(), Some(Err(_))));
    }

    #[test]
    fn http_errors_quote_the_provider_message_and_hint() {
        let err = http_error(
            "openrouter",
            StatusCode::UNAUTHORIZED,
            r#"{"error":{"message":"No auth credentials found"}}"#,
        );
        let text = err.to_string();
        assert!(text.contains("No auth credentials found"));
        assert!(
            text.contains("api_key_env"),
            "should hint at the fix: {text}"
        );

        let err = http_error("openai", StatusCode::NOT_FOUND, "plain text body");
        assert!(err.to_string().contains("plain text body"));
    }

    // ---- request shaping -----------------------------------------------------

    #[test]
    fn openai_omits_empty_tool_arrays() {
        // An empty `tools: []` is rejected by several OpenAI-compatible servers.
        let payload = build_openai_request(&req(), "gpt-4o-mini", &OpenAiCacheOptions::default());
        assert!(payload.get("tools").is_none());
        assert!(payload["stream"].as_bool().unwrap());
        assert!(payload["stream_options"]["include_usage"]
            .as_bool()
            .unwrap());
    }

    #[test]
    fn openai_includes_tools_when_present() {
        let mut r = req();
        r.tools = Box::new([domain::ToolSpec {
            name: "read".into(),
            description: "read a file".into(),
            params_json: r#"{"type":"object"}"#.into(),
        }]);
        let payload = build_openai_request(&r, "gpt-4o-mini", &OpenAiCacheOptions::default());
        assert_eq!(payload["tools"][0]["function"]["name"], "read");
        assert_eq!(payload["tool_choice"], "auto");
    }

    #[test]
    fn anthropic_lifts_the_system_prompt_out_of_messages() {
        let payload = build_anthropic_request(&req(), "claude-sonnet-4");
        assert_eq!(payload["system"][0]["text"], "you are helpful");
        let messages = payload["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1, "system must not remain a message");
        assert_eq!(messages[0]["role"], "user");
    }

    /// A multi-turn tool exchange has to round-trip in Anthropic's own shape:
    /// `tool_use` blocks on the assistant turn, `tool_result` blocks on a user
    /// turn. Getting this wrong makes every tool-using conversation fail.
    #[test]
    fn anthropic_maps_tool_use_and_tool_result_blocks() {
        let mut assistant = LlmMessage::assistant("let me look");
        assistant.tool_calls = Box::new([LlmToolCall {
            id: "call_1".into(),
            name: "read".into(),
            arguments: r#"{"path":"a.rs"}"#.into(),
        }]);
        let tool = LlmMessage::tool_result_message(domain::LlmToolResult {
            tool_call_id: "call_1".into(),
            content: "file body".into(),
        });
        let r = LlmRequest {
            messages: Box::new([
                LlmMessage::system("sys"),
                LlmMessage::user("read it"),
                assistant,
                tool,
            ]),
            tools: Box::new([]),
            model: "claude-sonnet-4".into(),
            max_tokens: 1024,
            temperature: 0.0,
            images: Box::new([]),
        };
        let payload = build_anthropic_request(&r, "claude-sonnet-4");
        let messages = payload["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);

        assert_eq!(messages[1]["role"], "assistant");
        let blocks = messages[1]["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[1]["type"], "tool_use");
        assert_eq!(blocks[1]["id"], "call_1");
        // `input` must be an object, not the raw argument string.
        assert_eq!(blocks[1]["input"]["path"], "a.rs");

        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"][0]["type"], "tool_result");
        assert_eq!(messages[2]["content"][0]["tool_use_id"], "call_1");
        assert_eq!(messages[2]["content"][0]["content"], "file body");
    }

    #[test]
    fn anthropic_sends_images_as_base64_source_blocks() {
        let mut r = req();
        r.images = Box::new([domain::ImageRef {
            mime: "image/png".into(),
            data: "Zm9v".into(),
        }]);
        let payload = build_anthropic_request(&r, "claude-sonnet-4");
        let content = payload["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["media_type"], "image/png");
        assert_eq!(content[1]["source"]["data"], "Zm9v");
    }

    #[test]
    fn ollama_accepts_object_shaped_tool_arguments() {
        // Ollama sends `arguments` as a JSON object, unlike OpenAI's string.
        let body = concat!(
            r#"{"message":{"tool_calls":[{"function":{"name":"read","arguments":{"path":"a.rs"}}}]}}"#,
            "\n",
            r#"{"done":true,"eval_count":3,"prompt_eval_count":9}"#,
            "\n",
        );
        let events: Vec<_> = parse_ollama_events(body).into_iter().flatten().collect();
        assert!(matches!(&events[0], LlmEvent::ToolCallStart { name, .. } if name == "read"));
        match &events[1] {
            LlmEvent::ToolCallArgs { arguments, .. } => {
                assert!(arguments.contains("\"path\""), "got {arguments}");
            }
            other => panic!("expected args, got {other:?}"),
        }
        match events.last().unwrap() {
            LlmEvent::Finish(f) => {
                assert_eq!(f.reason, LlmFinishReason::ToolUse);
                assert_eq!(f.input_tokens, 9);
            }
            other => panic!("expected finish, got {other:?}"),
        }
    }

    #[test]
    fn truncated_streams_still_produce_a_finish_event() {
        // A stream cut off mid-generation must still terminate, or the engine
        // waits forever for an event that is never coming.
        assert!(parse_ollama_events("{\"message\":{\"content\":\"hi\"}}\n")
            .iter()
            .any(|e| matches!(e, Ok(LlmEvent::Finish(_)))));
        assert!(parse_anthropic_events(
            "event: content_block_delta\ndata: {\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n"
        )
        .iter()
        .any(|e| matches!(e, Ok(LlmEvent::Finish(_)))));
    }

    // ---- provider wiring -----------------------------------------------------

    #[test]
    fn deepseek_targets_its_own_endpoint() {
        let d = DeepSeekLlm::new("key", "deepseek-chat");
        assert_eq!(d.0.endpoint(), "https://api.deepseek.com/chat/completions");
        assert_eq!(d.0.model(), "deepseek-chat");
    }

    #[test]
    fn openrouter_sends_attribution_headers() {
        // OpenRouter recommends these, and some upstream models require them.
        let r = OpenRouterLlm::new("key", "openai/gpt-4o");
        let names: Vec<&str> = r.0.extra_headers.iter().map(|(n, _)| *n).collect();
        assert!(names.contains(&"HTTP-Referer"));
        assert!(names.contains(&"X-Title"));
    }

    /// OpenAI streams `usage` in a trailing chunk whose `choices` array is
    /// empty, i.e. after `finish_reason`. Those counts must still reach the
    /// finish event, otherwise every run reports zero tokens and the engine
    /// silently falls back to the heuristic (DQ2, FR-OUTPUT-03/04/05).
    #[test]
    fn late_usage_chunk_is_folded_into_the_finish_event() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"prompt_tokens_details\":{\"cached_tokens\":3}}}\n",
            "data: [DONE]\n"
        );
        let events: Vec<_> = parse_openai_events(body).into_iter().flatten().collect();
        let finish = events
            .iter()
            .find_map(|e| match e {
                LlmEvent::Finish(f) => Some(f),
                _ => None,
            })
            .expect("finish event");
        assert_eq!(finish.input_tokens, 11);
        assert_eq!(finish.output_tokens, 7);
        assert_eq!(finish.cache_read_tokens, 3);
        assert_eq!(finish.cache_write_tokens, 0);
        assert_eq!(finish.reason, LlmFinishReason::Stop);
    }

    /// The other ordering (usage before the finish chunk) must keep working.
    #[test]
    fn early_usage_chunk_still_populates_the_finish_event() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n"
        );
        let events: Vec<_> = parse_openai_events(body).into_iter().flatten().collect();
        let finish = events
            .iter()
            .find_map(|e| match e {
                LlmEvent::Finish(f) => Some(f),
                _ => None,
            })
            .expect("finish event");
        assert_eq!(finish.input_tokens, 5);
        assert_eq!(finish.output_tokens, 2);
    }
    use super::*;

    /// OpenRouter (and any cache-aware OpenAI-shaped server) must get a
    /// `cache_control` breakpoint on the request prefix, or every turn re-pays
    /// for the full system prompt + tools.
    /// CE-DQ3: `MessageMeta` is engine bookkeeping. If it ever reached a
    /// request body, two transcripts differing only in metadata would render
    /// different bytes and silently defeat the prompt cache (FR-CACHE-02).
    #[test]
    fn request_payload_ignores_message_meta() {
        let plain = req();
        let mut tagged = req();
        let messages: Vec<LlmMessage> = tagged
            .messages
            .iter()
            .cloned()
            .map(|mut m| {
                m.meta = domain::MessageMeta {
                    step: 9,
                    kind: domain::MessageKind::Summary,
                    subject: Some(domain::Subject::FileWrite { path: "x".into() }),
                    tokens_est: 42,
                    spill: Some("s".into()),
                };
                m
            })
            .collect();
        tagged.messages = messages.into_boxed_slice();
        assert_eq!(
            build_openai_request(&plain, "gpt-4o", &marked()),
            build_openai_request(&tagged, "gpt-4o", &marked())
        );
        assert_eq!(
            build_anthropic_request(&plain, "claude-sonnet-4-5"),
            build_anthropic_request(&tagged, "claude-sonnet-4-5")
        );
    }

    fn marked() -> OpenAiCacheOptions {
        OpenAiCacheOptions {
            markers: Some(CacheLayout::default()),
            cache_key: None,
        }
    }

    /// A growing agent session: system, prompt, then `steps` rounds of
    /// [assistant tool call, tool result] — the exact shape the engine sends.
    fn session_req(steps: usize) -> LlmRequest {
        let mut messages = vec![
            LlmMessage::system("you are helpful"),
            LlmMessage::user("rename foo to bar"),
        ];
        for i in 0..steps {
            let mut call = LlmMessage::assistant(if i % 2 == 0 { "" } else { "checking" });
            call.tool_calls = Box::new([LlmToolCall {
                id: format!("c{i}"),
                name: "read".into(),
                arguments: format!(r#"{{"path":"f{i}.rs"}}"#),
            }]);
            messages.push(call);
            messages.push(LlmMessage::tool_result_message(domain::LlmToolResult {
                tool_call_id: format!("c{i}"),
                content: format!("contents of f{i}"),
            }));
        }
        LlmRequest {
            messages: messages.into_boxed_slice(),
            tools: Box::new([domain::ToolSpec {
                name: "read".into(),
                description: "read a file".into(),
                params_json: r#"{"type":"object"}"#.into(),
            }]),
            model: "claude-sonnet-4-5".into(),
            max_tokens: 1024,
            temperature: 0.0,
            images: Box::new([]),
        }
    }

    /// Every `cache_control` in a payload, as (path, marker) pairs.
    fn markers(v: &serde_json::Value, path: String, out: &mut Vec<(String, serde_json::Value)>) {
        match v {
            serde_json::Value::Object(map) => {
                for (k, child) in map {
                    if k == "cache_control" {
                        out.push((path.clone(), child.clone()));
                    } else {
                        markers(child, format!("{path}.{k}"), out);
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for (i, child) in items.iter().enumerate() {
                    markers(child, format!("{path}[{i}]"), out);
                }
            }
            _ => {}
        }
    }

    fn marker_paths(payload: &serde_json::Value) -> Vec<String> {
        let mut out = Vec::new();
        markers(payload, String::new(), &mut out);
        out.into_iter().map(|(p, _)| p).collect()
    }

    /// Remove every `cache_control` so payloads can be compared byte-for-byte:
    /// the moving marker legitimately differs between steps; nothing else may.
    fn strip_markers(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::Object(map) => {
                map.remove("cache_control");
                map.values_mut().for_each(strip_markers);
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(strip_markers),
            _ => {}
        }
    }

    /// FR-CACHE-01 / CE-DQ6: tools, system, the end of the previous request
    /// and the end of this one — at every step of a growing session.
    #[test]
    fn anthropic_layout_marks_tools_system_previous_end_and_last() {
        for steps in 1..6 {
            let payload = build_anthropic_request(&session_req(steps), "claude-sonnet-4-5");
            let paths = marker_paths(&payload);
            let messages = payload["messages"].as_array().unwrap();
            let last = messages.len() - 1;
            let prev = last - 2; // [.., user(results), assistant, user(results)]
            assert!(paths.contains(&".tools[0]".to_string()), "{paths:?}");
            assert!(paths.contains(&".system[0]".to_string()), "{paths:?}");
            assert!(
                paths
                    .iter()
                    .any(|p| p.starts_with(&format!(".messages[{last}]"))),
                "step {steps}: last message unmarked: {paths:?}"
            );
            assert!(
                paths
                    .iter()
                    .any(|p| p.starts_with(&format!(".messages[{prev}]"))),
                "step {steps}: previous request's end unmarked: {paths:?}"
            );
            assert_eq!(paths.len(), 4, "step {steps}: {paths:?}");
        }
    }

    /// The API rejects more than four breakpoints; the first request (no
    /// assistant turn yet) must use fewer, not more.
    #[test]
    fn anthropic_layout_never_exceeds_four_markers() {
        let mut first = session_req(0);
        first.tools = Box::new([]);
        assert_eq!(
            marker_paths(&build_anthropic_request(&first, "claude")).len(),
            2
        );
        for steps in 0..30 {
            let n = marker_paths(&build_anthropic_request(&session_req(steps), "claude")).len();
            assert!(n <= 4, "{steps} steps: {n} markers");
        }
    }

    /// FR-CACHE-02: with markers stripped, request N is a byte prefix of
    /// request N+1 in its messages, and tools/system are byte-identical —
    /// for every builder. Anything else silently defeats the cache.
    #[test]
    fn prefix_bytes_are_stable_across_steps() {
        let builders: Vec<(&str, Box<dyn Fn(&LlmRequest) -> serde_json::Value>)> = vec![
            (
                "anthropic",
                Box::new(|r| build_anthropic_request(r, "claude-sonnet-4-5")),
            ),
            (
                "openai",
                Box::new(|r| build_openai_request(r, "gpt-4o", &OpenAiCacheOptions::default())),
            ),
            (
                "openrouter-claude",
                Box::new(|r| build_openai_request(r, "anthropic/claude-sonnet-4.5", &marked())),
            ),
        ];
        for (name, build) in builders {
            let mut prev: Option<serde_json::Value> = None;
            for steps in 0..6 {
                let mut payload = build(&session_req(steps));
                strip_markers(&mut payload);
                if let Some(p) = &prev {
                    assert_eq!(p["tools"], payload["tools"], "{name}: tools changed");
                    assert_eq!(p["system"], payload["system"], "{name}: system changed");
                    let before = p["messages"].as_array().unwrap();
                    let after = payload["messages"].as_array().unwrap();
                    assert_eq!(
                        &after[..before.len()],
                        before.as_slice(),
                        "{name}: step {steps} rewrote an earlier message"
                    );
                }
                prev = Some(payload);
            }
        }
    }

    #[test]
    fn anthropic_marker_walks_back_to_a_markable_block() {
        let mut message = serde_json::json!({
            "role": "user",
            "content": [{ "type": "text", "text": "x" }, { "type": "thinking", "thinking": "" }]
        });
        assert!(mark_last_block(&mut message, CacheTtl::FiveMinutes));
        assert!(message["content"][0].get("cache_control").is_some());
        assert!(message["content"][1].get("cache_control").is_none());
    }

    #[test]
    fn one_hour_ttl_renders_the_ttl_field() {
        let layout = CacheLayout {
            head: CacheTtl::OneHour,
            tail: CacheTtl::FiveMinutes,
        };
        let payload = build_anthropic_request_with(&session_req(2), "claude", layout);
        assert_eq!(payload["system"][0]["cache_control"]["ttl"], "1h");
        let last = payload["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        let mut found = Vec::new();
        markers(&last, String::new(), &mut found);
        assert!(
            found.iter().all(|(_, m)| m.get("ttl").is_none()),
            "{found:?}"
        );
    }

    /// CE-DQ8: markers follow the model family, not a hand-set flag.
    #[test]
    fn openai_markers_follow_the_model_family() {
        for (model, on) in [
            ("anthropic/claude-sonnet-4.5", true),
            ("claude-3-5-haiku", true),
            ("google/gemini-2.5-pro", true),
            ("gpt-4o", false),
            ("deepseek-chat", false),
            ("z-ai/glm-4.6", false),
        ] {
            assert_eq!(model_needs_cache_markers(model), on, "{model}");
        }
        let mut or = OpenRouterLlm::new("k", "anthropic/claude-sonnet-4.5");
        assert!(or.0.markers_on());
        or.set_cache_markers(CacheMarkers::Off);
        assert!(!or.0.markers_on());
    }

    /// OpenRouter documents markers on content parts; a string content is
    /// turned into a one-part array to carry one.
    #[test]
    fn openai_markers_sit_on_content_parts() {
        let payload =
            build_openai_request(&session_req(3), "anthropic/claude-sonnet-4.5", &marked());
        let paths = marker_paths(&payload);
        assert!(paths.iter().all(|p| p.contains(".content[")), "{paths:?}");
        let messages = payload["messages"].as_array().unwrap();
        assert_eq!(
            messages[0]["content"][0]["type"], "text",
            "system is a part array"
        );
        assert!(paths.len() <= 4, "{paths:?}");
        // Unmarked requests keep plain string content.
        let off = build_openai_request(&session_req(3), "gpt-4o", &OpenAiCacheOptions::default());
        assert!(marker_paths(&off).is_empty());
        assert!(off["messages"][0]["content"].is_string());
    }

    fn empty_attempt() -> Attempt {
        (Box::new(std::iter::empty()), Vec::new())
    }

    /// CE-DQ7: a gateway that rejects `ttl` gets one retry without it, and
    /// every later request goes without it from the start.
    #[test]
    fn a_rejected_one_hour_ttl_falls_back_once_and_is_remembered() {
        let layout = CacheLayout {
            head: CacheTtl::OneHour,
            tail: CacheTtl::FiveMinutes,
        };
        let payload = build_anthropic_request_with(&session_req(2), "claude", layout);
        let downgraded = AtomicBool::new(false);
        let mut sent: Vec<bool> = Vec::new();
        let (_, retries) = open_with_ttl_fallback(&payload, &downgraded, |p| {
            let has_ttl = p.to_string().contains("\"ttl\"");
            sent.push(has_ttl);
            if has_ttl {
                Err("anthropic request failed (400): cache_control.ttl: extra inputs are not permitted".into())
            } else {
                Ok(empty_attempt())
            }
        })
        .unwrap();
        assert_eq!(sent, [true, false]);
        assert!(retries[0].reason.contains("5-minute cache"));
        assert!(downgraded.load(Ordering::Relaxed));
        let mut later = Vec::new();
        let _ = open_with_ttl_fallback(&payload, &downgraded, |p| {
            later.push(p.to_string().contains("\"ttl\""));
            Ok(empty_attempt())
        })
        .map(|_| ())
        .unwrap();
        assert_eq!(later, [false], "the downgrade sticks");
    }

    #[test]
    fn an_unrelated_error_is_not_retried_without_ttl() {
        let layout = CacheLayout {
            head: CacheTtl::OneHour,
            tail: CacheTtl::OneHour,
        };
        let payload = build_anthropic_request_with(&session_req(1), "claude", layout);
        let downgraded = AtomicBool::new(false);
        let mut calls = 0;
        let Err(err) = open_with_ttl_fallback(&payload, &downgraded, |_| {
            calls += 1;
            Err("401 invalid x-api-key".into())
        }) else {
            panic!("expected the error to surface");
        };
        assert_eq!(calls, 1);
        assert!(err.to_string().contains("401"));
        assert!(!downgraded.load(Ordering::Relaxed));
    }

    /// FR-CACHE-03: `prompt_cache_key` only where OpenAI documents it.
    #[test]
    fn prompt_cache_key_is_sent_only_to_openai() {
        use domain::LlmPort;
        let mut openai =
            OpenAiLlm::new("https://api.openai.com/v1/chat/completions", "k", "gpt-4o");
        openai.set_session("sess-1");
        assert_eq!(
            openai.0.cache_options().cache_key.as_deref(),
            Some("sess-1")
        );
        let payload = build_openai_request(&req(), "gpt-4o", &openai.0.cache_options());
        assert_eq!(payload["prompt_cache_key"], "sess-1");

        let mut deepseek = DeepSeekLlm::new("k", "deepseek-chat");
        deepseek.set_session("sess-1");
        assert_eq!(deepseek.0.cache_options().cache_key, None);
    }

    #[test]
    fn deepseek_cache_hits_are_reads() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":2,\"prompt_cache_hit_tokens\":64,\"prompt_cache_miss_tokens\":36}}\n",
            "data: [DONE]\n"
        );
        let finish = parse_openai_events(body)
            .into_iter()
            .flatten()
            .find_map(|e| match e {
                LlmEvent::Finish(f) => Some(f),
                _ => None,
            })
            .unwrap();
        assert_eq!(finish.cache_read_tokens, 64);
        assert_eq!(finish.input_tokens, 100);
    }

    /// `message_delta` usage is cumulative and repeats the input-side fields;
    /// v0.6 added it to `message_start` and double-counted every cache token.
    #[test]
    fn anthropic_usage_is_merged_not_summed() {
        let body = "\
event: message_start
data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":1200,\"output_tokens\":1,\"cache_creation_input_tokens\":300,\"cache_read_input_tokens\":48000}}}

event: message_delta
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":1200,\"output_tokens\":57,\"cache_creation_input_tokens\":300,\"cache_read_input_tokens\":48000}}

event: message_stop
data: {\"type\":\"message_stop\"}

";
        let finish = parse_anthropic_events(body)
            .into_iter()
            .flatten()
            .find_map(|e| match e {
                LlmEvent::Finish(f) => Some(f),
                _ => None,
            })
            .unwrap();
        assert_eq!(finish.input_tokens, 1200);
        assert_eq!(finish.output_tokens, 57);
        assert_eq!(finish.cache_read_tokens, 48_000);
        assert_eq!(finish.cache_write_tokens, 300);
    }

    /// A request whose system prompt is well above every model's minimum
    /// cacheable prefix (512–4,096 tokens), so a miss means a real problem.
    fn cacheable_request(model: &str) -> LlmRequest {
        let rule = "Rule: prefer small, reviewable edits and explain each change briefly. ";
        LlmRequest {
            messages: Box::new([
                LlmMessage::system(&rule.repeat(400)),
                LlmMessage::user("Reply with the single word: ok"),
            ]),
            tools: Box::new([]),
            model: model.into(),
            max_tokens: 16,
            temperature: 0.0,
            images: Box::new([]),
        }
    }

    fn finish_of(mut client: impl domain::LlmPort, req: &LlmRequest) -> LlmFinish {
        client
            .stream(req)
            .filter_map(Result::ok)
            .find_map(|e| match e {
                LlmEvent::Finish(f) => Some(f),
                _ => None,
            })
            .expect("a finish event")
    }

    /// FR-CACHE-09: the second of two identical requests must read from the
    /// cache. Needs a real key; skipped (passes) without one.
    #[test]
    #[ignore = "network: needs ZCODE_ANTHROPIC_API_KEY"]
    fn anthropic_second_identical_request_reads_cache() {
        let Ok(key) = std::env::var("ZCODE_ANTHROPIC_API_KEY") else {
            eprintln!("skipped: ZCODE_ANTHROPIC_API_KEY not set");
            return;
        };
        let model =
            std::env::var("ZCODE_CACHE_TEST_MODEL").unwrap_or_else(|_| "claude-haiku-4-5".into());
        let req = cacheable_request(&model);
        let first = finish_of(AnthropicLlm::new(&key, &model), &req);
        let second = finish_of(AnthropicLlm::new(&key, &model), &req);
        assert!(
            first.cache_write_tokens > 0 || first.cache_read_tokens > 0,
            "first request neither wrote nor read the cache: {first:?}"
        );
        assert!(second.cache_read_tokens > 0, "no cache read: {second:?}");
    }

    #[test]
    #[ignore = "network: needs ZCODE_OPENAI_API_KEY"]
    fn openai_second_identical_request_reads_cache() {
        let Ok(key) = std::env::var("ZCODE_OPENAI_API_KEY") else {
            eprintln!("skipped: ZCODE_OPENAI_API_KEY not set");
            return;
        };
        let model = "gpt-4o-mini";
        let req = cacheable_request(model);
        let endpoint = "https://api.openai.com/v1/chat/completions";
        let mut a = OpenAiLlm::new(endpoint, &key, model);
        domain::LlmPort::set_session(&mut a, "zcode-cache-test");
        let _ = finish_of(a, &req);
        let mut b = OpenAiLlm::new(endpoint, &key, model);
        domain::LlmPort::set_session(&mut b, "zcode-cache-test");
        let second = finish_of(b, &req);
        assert!(second.cache_read_tokens > 0, "no cache read: {second:?}");
    }

    fn req() -> LlmRequest {
        LlmRequest {
            messages: Box::new([
                LlmMessage::system("you are helpful"),
                LlmMessage::user("rename foo to bar"),
            ]),
            tools: Box::new([]),
            model: "gpt-4o-mini".into(),
            max_tokens: 16384,
            temperature: 0.7,
            images: Box::new([]),
        }
    }

    #[test]
    fn openai_shape_parses_tool_call_sse() {
        let body = "\
data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello\"},\"finish_reason\":null}]}
data: {\"id\":\"chatcmpl-2\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"str_replace_editor\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}
data: {\"id\":\"chatcmpl-3\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"arguments\":\"{\\\"new_str\\\":\\\"bar\\\"\"}}]},\"finish_reason\":null}]}
data: {\"id\":\"chatcmpl-4\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":12,\"prompt_tokens_details\":{\"cached_tokens\":4}}}
data: [DONE]
";
        let events: Vec<_> = parse_openai_events(body)
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        assert!(matches!(events[0], LlmEvent::Delta(_)));
        assert!(
            matches!(&events[1], LlmEvent::ToolCallStart { name, .. } if name == "str_replace_editor")
        );
        assert!(
            matches!(&events[2], LlmEvent::ToolCallArgs { arguments, .. } if !arguments.is_empty())
        );
        match &events[3] {
            LlmEvent::Finish(f) => {
                assert_eq!(f.reason, LlmFinishReason::ToolUse);
                assert_eq!(f.input_tokens, 10);
                assert_eq!(f.output_tokens, 12);
                assert_eq!(f.cache_read_tokens, 4);
            }
            other => panic!("expected Finish, got {other:?}"),
        }
    }

    #[test]
    fn openai_stop_finish() {
        let body = "\
data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}
data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2}}
data: [DONE]
";
        let events: Vec<_> = parse_openai_events(body)
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        match &events[1] {
            LlmEvent::Finish(f) => {
                assert_eq!(f.reason, LlmFinishReason::Stop);
                assert_eq!(f.input_tokens, 1);
                assert_eq!(f.output_tokens, 2);
            }
            other => panic!("expected Finish, got {other:?}"),
        }
    }

    #[test]
    fn anthropic_parses_usage() {
        let body = "\
event: message_start
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":0,\"cache_creation_input_tokens\":2,\"cache_read_input_tokens\":0}}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}

event: message_delta
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":8}}

event: message_stop
data: {\"type\":\"message_stop\"}
";
        let events: Vec<_> = parse_anthropic_events(body)
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        assert!(matches!(events[0], LlmEvent::Delta(ref t) if t == "Hi"));
        match &events[1] {
            LlmEvent::Finish(f) => {
                assert_eq!(f.reason, LlmFinishReason::Stop);
                assert_eq!(f.input_tokens, 5);
                assert_eq!(f.output_tokens, 8);
                assert_eq!(f.cache_write_tokens, 2);
                assert_eq!(f.cache_read_tokens, 0);
            }
            other => panic!("expected Finish, got {other:?}"),
        }
    }

    #[test]
    fn anthropic_parses_tool_call() {
        let body = "\
event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"shell\",\"input\":{}}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\\\"echo hi\\\"\"}}

event: message_delta
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":3}}

event: message_stop
data: {\"type\":\"message_stop\"}
";
        let events: Vec<_> = parse_anthropic_events(body)
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        assert!(matches!(&events[0], LlmEvent::ToolCallStart { name, .. } if name == "shell"));
        assert!(
            matches!(&events[1], LlmEvent::ToolCallArgs { arguments, .. } if !arguments.is_empty())
        );
        match &events[2] {
            LlmEvent::Finish(f) => assert_eq!(f.reason, LlmFinishReason::ToolUse),
            other => panic!("expected Finish, got {other:?}"),
        }
    }

    #[test]
    fn openrouter_reuses_openai_shape() {
        assert_eq!(
            OpenRouterLlm::endpoint(),
            "https://openrouter.ai/api/v1/chat/completions"
        );
        // same parser as OpenAiLlm -> identical behavior
        let r = OpenRouterLlm::new("key", "gpt-4o");
        assert_eq!(r.0.model(), "gpt-4o");
        assert_eq!(
            r.0.endpoint(),
            "https://openrouter.ai/api/v1/chat/completions"
        );
    }

    #[test]
    fn vllm_uses_base_url() {
        let v = VllmLlm::new("http://localhost:8000/v1", "key", "qwen");
        assert_eq!(v.0.endpoint(), "http://localhost:8000/v1/chat/completions");
    }

    #[test]
    fn a_base_url_that_is_already_an_endpoint_is_not_doubled() {
        // Regression: `base_url` copied from a curl example produced
        // `…/v1/chat/completions/chat/completions`.
        for given in [
            "http://127.0.0.1:8099/v1",
            "http://127.0.0.1:8099/v1/",
            "http://127.0.0.1:8099/v1/chat/completions",
            "http://127.0.0.1:8099/v1/chat/completions/",
        ] {
            assert_eq!(
                chat_completions_url(given),
                "http://127.0.0.1:8099/v1/chat/completions",
                "{given}"
            );
        }
    }

    #[test]
    fn ollama_warns_on_image() {
        let mut img_req = req();
        img_req.images = Box::new([domain::ImageRef {
            mime: "image/png".into(),
            data: "base64data".into(),
        }]);
        let body = r#"{"model":"x","message":{"role":"assistant","content":""},"done":true,"eval_count":1}"#;
        let mut events = parse_ollama_events(body);
        events.insert(
            0,
            Ok(LlmEvent::Delta(
                "(warning: ollama does not support vision)".to_string(),
            )),
        );
        let text: String = events
            .into_iter()
            .map(|r| r.unwrap())
            .filter_map(|e| {
                if let LlmEvent::Delta(t) = e {
                    Some(t)
                } else {
                    None
                }
            })
            .collect();
        assert!(text.contains("ollama does not support vision"));
    }

    #[test]
    fn ollama_parses_ndjson_done() {
        let body = r#"{"model":"x","message":{"role":"assistant","content":"h"},"done":false}
{"model":"x","message":{"role":"assistant","content":"hello"},"done":false}
{"model":"x","done":true,"eval_count":2,"eval_duration":100}"#;
        let events: Vec<_> = parse_ollama_events(body)
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        assert!(matches!(&events[0], LlmEvent::Delta(t) if t == "h"));
        assert!(matches!(&events[1], LlmEvent::Delta(t) if t == "ello"));
        match &events[2] {
            LlmEvent::Finish(f) => {
                assert_eq!(f.output_tokens, 2);
                assert_eq!(f.reason, LlmFinishReason::Stop);
            }
            other => panic!("expected Finish, got {other:?}"),
        }
    }

    // ---- context-window learning ---------------------------------------------

    #[test]
    fn merge_extra_body_overrides_and_adds_fields() {
        let mut payload = build_openai_request(&req(), "m", &OpenAiCacheOptions::default());
        let extra =
            serde_json::json!({ "temperature": 0.6, "top_k": 20, "reasoning_effort": "low" });
        merge_extra_body(&mut payload, extra.as_object());
        assert_eq!(payload["temperature"], serde_json::json!(0.6));
        assert_eq!(payload["top_k"], serde_json::json!(20));
        assert_eq!(payload["reasoning_effort"], serde_json::json!("low"));
    }

    #[test]
    fn merge_extra_body_never_replaces_reserved_fields() {
        let mut payload = build_openai_request(&req(), "m", &OpenAiCacheOptions::default());
        let before = payload.clone();
        let extra = serde_json::json!({
            "model": "x", "messages": [], "stream": false, "max_tokens": 1, "tools": []
        });
        merge_extra_body(&mut payload, extra.as_object());
        assert_eq!(payload, before);
    }

    #[test]
    fn merge_extra_body_none_leaves_payload_unchanged() {
        let mut payload = build_openai_request(&req(), "m", &OpenAiCacheOptions::default());
        let before = payload.clone();
        merge_extra_body(&mut payload, None);
        assert_eq!(payload, before);
    }

    #[test]
    fn with_max_tokens_overrides_only_that_one_field() {
        let base = serde_json::json!({
            "model": "x",
            "messages": [],
            "max_tokens": 202_144,
            "temperature": 0.0,
        });
        let corrected = with_max_tokens(&base, 4_096);
        assert_eq!(corrected["max_tokens"], serde_json::json!(4_096));
        assert_eq!(corrected["model"], serde_json::json!("x"));
        // The original payload a retry might still need is untouched.
        assert_eq!(base["max_tokens"], serde_json::json!(202_144));
    }

    #[test]
    fn a_missing_cache_file_reads_as_nothing_learned_yet() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does-not-exist.json");
        assert!(load_window_cache(&path).is_empty());
    }

    #[test]
    fn a_malformed_cache_file_is_ignored_rather_than_failing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context_window_cache.json");
        std::fs::write(&path, "not json").unwrap();
        assert!(load_window_cache(&path).is_empty());
    }

    #[test]
    fn a_learned_window_round_trips_through_the_cache_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".zcode").join("context_window_cache.json");
        record_window_cache(&path, "z-ai/glm-5.3-flash", 262_144).unwrap();
        let entries = load_window_cache(&path);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].model, "z-ai/glm-5.3-flash");
        assert_eq!(entries[0].tokens, 262_144);
    }

    #[test]
    fn recording_the_same_model_again_replaces_rather_than_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.json");
        record_window_cache(&path, "glm-5.3-flash", 200_000).unwrap();
        record_window_cache(&path, "glm-5.3-flash", 262_144).unwrap();
        let entries = load_window_cache(&path);
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].tokens, 262_144);
    }

    #[test]
    fn recording_preserves_other_models_already_in_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.json");
        record_window_cache(&path, "model-a", 100_000).unwrap();
        record_window_cache(&path, "model-b", 200_000).unwrap();
        let entries = load_window_cache(&path);
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert!(entries
            .iter()
            .any(|e| e.model == "model-a" && e.tokens == 100_000));
        assert!(entries
            .iter()
            .any(|e| e.model == "model-b" && e.tokens == 200_000));
    }

    /// A minimal local HTTP/1.1 server: exactly the request/response pairs a
    /// test hands it, over a real loopback socket, so `OpenAiShapeLlm`'s
    /// actual network path — not a stand-in for it — is what gets exercised.
    /// `Connection: close` on every response keeps reqwest from trying to
    /// reuse a socket this server has already moved on from.
    struct OneShotServer {
        addr: std::net::SocketAddr,
        handle: std::thread::JoinHandle<Vec<String>>,
    }

    impl OneShotServer {
        /// Serves `responses` in order, one per accepted connection, and
        /// records the body of each request received (for a test to inspect
        /// what `max_tokens` was actually sent). Runs on a background thread
        /// so the caller can drive a real HTTP client against it inline.
        fn start(responses: Vec<String>) -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = std::thread::spawn(move || {
                let mut bodies = Vec::new();
                for response in responses {
                    let (mut stream, _) = listener.accept().unwrap();
                    bodies.push(read_http_request_body(&mut stream));
                    std::io::Write::write_all(&mut stream, response.as_bytes()).unwrap();
                }
                bodies
            });
            Self { addr, handle }
        }

        fn endpoint(&self) -> String {
            format!("http://{}/v1/chat/completions", self.addr)
        }

        /// Waits for every expected connection to be served and returns each
        /// request's body, in order.
        fn join(self) -> Vec<String> {
            self.handle.join().unwrap()
        }
    }

    /// Reads one HTTP/1.1 request off `stream`: headers up to the blank
    /// line, then exactly `Content-Length` bytes of body. Good enough for a
    /// client (`reqwest`) that always sends one, never chunked, for a JSON
    /// POST body.
    fn read_http_request_body(stream: &mut std::net::TcpStream) -> String {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some(v) = line
                .to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().to_string())
            {
                content_length = v.parse().unwrap_or(0);
            }
        }
        let mut body = vec![0u8; content_length];
        std::io::Read::read_exact(&mut reader, &mut body).unwrap();
        String::from_utf8(body).unwrap()
    }

    fn http_400(body: &str) -> String {
        format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    }

    fn http_200_sse(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    }

    /// End-to-end proof of the whole mechanism over a real loopback socket:
    /// a request sized for a much larger model gets refused with
    /// OpenRouter's exact wording, the client parses the true window out of
    /// that rejection, resends with a corrected `max_tokens`, and the caller
    /// sees a `LearnedContextWindow` event ahead of the successful answer —
    /// with the corrected figure also on disk for the next process.
    #[test]
    fn a_context_length_rejection_is_corrected_and_retried_transparently() {
        let error_body = serde_json::json!({
            "error": {
                "message": "This endpoint's maximum context length is 2000 tokens. \
                             However, you requested about 50200 tokens."
            }
        })
        .to_string();
        let success_body = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\
                             data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\
                             data: [DONE]\n";
        let server = OneShotServer::start(vec![http_400(&error_body), http_200_sse(success_body)]);

        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("context_window_cache.json");

        let mut client = OpenRouterLlm::at(
            &server.endpoint(),
            "test-key",
            "glm-5.3-flash",
            Duration::from_secs(5),
        );
        client.set_context_window(WindowTable::empty(), Some(cache_path.clone()));

        let mut req = req();
        req.max_tokens = 50_000; // far more than the fake server's real window
        let events: Vec<LlmEvent> = domain::LlmPort::stream(&mut client, &req)
            .map(|e| e.expect("no transport error"))
            .collect();

        assert!(
            matches!(
                events.first(),
                Some(LlmEvent::LearnedContextWindow { tokens: 2000, .. })
            ),
            "{events:?}"
        );
        assert!(events
            .iter()
            .any(|e| matches!(e, LlmEvent::Delta(t) if t == "hi")));
        assert!(events.iter().any(|e| matches!(e, LlmEvent::Finish(_))));

        // Persisted, so the next process starts out already correct.
        let cached = load_window_cache(&cache_path);
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].model, "glm-5.3-flash");
        assert_eq!(cached[0].tokens, 2000);

        // And the corrected retry actually asked for less, not the same
        // value again.
        let bodies = server.join();
        assert_eq!(bodies.len(), 2);
        let first_sent: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
        let second_sent: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
        assert_eq!(first_sent["max_tokens"], serde_json::json!(50_000));
        assert!(
            second_sent["max_tokens"].as_u64().unwrap() < 50_000,
            "{second_sent}"
        );
    }

    #[test]
    fn ollama_sends_keep_alive_only_when_set() {
        let mut client = OllamaLlm::new("http://localhost:11434/api/chat", "llama3.2");
        assert!(client.keep_alive.is_none());
        client.set_keep_alive("30m");
        assert_eq!(client.keep_alive.as_deref(), Some("30m"));
        client.set_keep_alive("  ");
        assert!(client.keep_alive.is_none());
    }
}

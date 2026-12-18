//! CLI surface and composition root (FR-IFACE-01..06, FR-MODEL-06, §3.9).
//!
//! This module owns every concrete choice: which provider client to build,
//! which tools exist, where sessions and reports are written. Nothing below
//! the interface layer knows any of it — `app` sees port trait objects only.

mod checks;
pub mod clipboard;
pub mod emit;
pub mod out;

use crate::outln;
pub mod logging;
pub mod tui;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use clap::{Parser, Subcommand};

use app::{AgentLoop, App, AppError, ExecutionRequest, NullEmitter};
use domain::{AgentMode, CancelFlag, ImageRef, LogLevel, LoggerPort, SessionStorePort};
use infra_config::{user_config_candidates, which_on_path, Config, LayerKind, Loader, Provider};
use infra_llm::{
    AnthropicLlm, CacheLayout, CacheMarkers, CacheTtl, DeepSeekLlm, OllamaLlm, OpenAiLlm,
    OpenRouterLlm, RetryPolicy, VllmLlm,
};
use infra_session::UuidSessionStore;
use infra_telemetry::{JsonTelemetry, OpencodeTelemetry};
use tools::ToolRegistry;

use emit::PrettyEmitter;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const GIT_SHA: &str = env!("VERGEN_GIX_SHA", "unknown");
pub const BUILD_PROFILE: &str = env!("VERGEN_BUILD_PROFILE", "unknown");
pub const BUILD_TIME: &str = env!("ZCODE_BUILD_TIME", "unknown");

/// What `-V`/`--version` prints. Plain clap `version` only echoes
/// `CARGO_PKG_VERSION`, which is identical for every build of a given
/// release — useless for telling a downloaded binary apart from a stale one
/// on `$PATH`. Folding the commit in here means `zcode --version` alone (no
/// subcommand) is enough to check a binary against a specific release/commit.
pub const VERSION_STRING: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("VERGEN_GIX_SHA", "unknown"),
    ")"
);

/// Exit code for a run stopped by Ctrl-C, per shell convention.
const EXIT_INTERRUPTED: u8 = 130;
/// Exit code for a command-line usage error, per convention.
const EXIT_USAGE: u8 = 2;

type CliResult = Result<ExitCode, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Parser)]
#[command(
    name = "zcode",
    version = VERSION_STRING,
    about = "zcode — a lean terminal coding agent",
    long_about = "zcode runs coding tasks against an LLM with native file, \
shell, MCP and LSP tools.\n\nConfigure it with zcode.json or zcode.toml; API keys are read from the environment \
by the name given in `api_key_env`."
)]
pub struct Cli {
    // FR-IFACE-02: no subcommand launches the TUI.
    /// Run without a subcommand to open the interactive TUI.
    #[command(subcommand)]
    pub command: Option<Commands>,
    /// The flags of the bare invocation, which is `zcode repl` by another
    /// name — `zcode --model openrouter/z-ai/glm-4.6` has to mean what
    /// `zcode repl --model …` means, since the bare form is how the TUI is
    /// normally started. A subcommand parses its own copy; see
    /// [`ReplArgs::first_set`] for the one case the two can be confused.
    #[command(flatten)]
    pub repl: ReplArgs,
}

#[derive(Subcommand)]
pub enum Commands {
    // FR-CLI-01
    /// Print the version, git commit, and build profile.
    Version,
    // FR-IFACE-01
    /// Run a single task and exit.
    Run(RunArgs),
    // FR-IFACE-02
    /// Open the interactive TUI.
    Repl(ReplArgs),
    // FR-SESSION-01..05
    /// Create, resume, fork, import, or export saved sessions.
    Session {
        #[command(subcommand)]
        command: SessionCmd,
    },
    /// Inspect the tool registry.
    Tools {
        #[command(subcommand)]
        command: ListCmd,
    },
    /// Show where configuration is read from and what it resolves to.
    Config(ConfigArgs),
    // FR-OUTPUT-09
    /// List the markdown skills the agent can load.
    Skills {
        #[command(subcommand)]
        command: ListCmd,
    },
    /// Explain what discovery (grep, glob, list_dir, the index) skips.
    Ignore {
        #[command(subcommand)]
        command: IgnoreCmd,
    },
    // FR-INDEX-10
    /// Inspect, rebuild or clear the code index under .zcode/index.
    Index {
        #[command(subcommand)]
        command: IndexCmd,
        /// Config file to use instead of ./zcode.json or ./zcode.toml.
        #[arg(long, value_name = "FILE", global = true)]
        config: Option<PathBuf>,
    },
}

#[derive(Subcommand, Clone, Copy)]
pub enum IndexCmd {
    /// What the stored index holds, without building it.
    Status,
    /// Delete the stored index and build it again in the foreground.
    Rebuild,
    /// Delete the stored index; the next run rebuilds it in the background.
    Clear,
}

#[derive(clap::Args)]
pub struct RunArgs {
    /// The task, in natural language.
    pub prompt: String,
    // FR-MODEL-08
    /// Attach an image for vision-capable models. Repeatable.
    #[arg(long = "image", value_name = "FILE")]
    pub images: Vec<PathBuf>,
    /// planning (read-only) | editing (edits files) | auto (edits and runs shell).
    #[arg(long, value_parser = parse_mode)]
    pub mode: Option<AgentMode>,
    /// Which provider to use: a name from the `providers` array, or a
    /// built-in kind (openai, anthropic, openrouter, ollama, …).
    #[arg(long, value_name = "NAME")]
    pub provider: Option<String>,
    // Beyond FR-IFACE-01's flag set: the model was settable only in the
    // config file and `ZCODE_MODEL`, so trying one meant editing a file.
    /// Model as `<provider>/<model>`, e.g. `openrouter/z-ai/glm-4.6` — split
    /// at the first slash. A value with no slash is an id on the current
    /// provider.
    #[arg(long, short = 'm', value_name = "PROVIDER/MODEL")]
    pub model: Option<String>,
    /// Resume an existing session id.
    #[arg(long)]
    pub session: Option<String>,
    // FR-OUTPUT-01
    /// Stream one JSON object per event to stdout (JSONL).
    #[arg(long)]
    pub json: bool,
    /// Event schema for `--json`: zcode's own flat log, or opencode's
    /// `session.next.*` envelopes for consumers written against opencode.
    #[arg(long = "json-format", value_name = "FORMAT", default_value = "zcode")]
    pub json_format: JsonFormat,
    /// Config file to use instead of ./zcode.json or ./zcode.toml.
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,
    // FR-IFACE-05
    /// Give up after this many seconds and checkpoint the session.
    #[arg(long, value_name = "SECS")]
    pub timeout: Option<u64>,
    /// Do not build or use the code index for this run (FR-INDEX-10).
    #[arg(long)]
    pub no_index: bool,
    /// Never compact the conversation — not even to retry a prompt the
    /// provider refused as too long (FR-CTX-12).
    #[arg(long)]
    pub no_compact: bool,
    /// After every step that changes a file, run this shell command in the
    /// workspace and append its result to that step's tool output
    /// (overrides `[checks] after_edit`).
    #[arg(long = "after-edit", value_name = "CMD")]
    pub after_edit: Option<String>,
    /// When the model ends its turn, run this shell command in the
    /// workspace; if it fails, its output goes back to the model and the run
    /// continues (overrides `[checks] on_finish`).
    #[arg(long = "check", value_name = "CMD")]
    pub check: Option<String>,
    /// How many failed `--check` runs go back to the model before the run
    /// ends anyway (overrides `[checks] finish_attempts`).
    #[arg(long = "check-attempts", value_name = "N")]
    pub check_attempts: Option<u32>,
}

#[derive(clap::Args)]
pub struct ConfigArgs {
    /// Config file to use instead of ./zcode.json or ./zcode.toml.
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,
}

#[derive(clap::Args)]
pub struct ReplArgs {
    /// planning (read-only) | editing (edits files) | auto (edits and runs shell).
    #[arg(long, value_parser = parse_mode)]
    pub mode: Option<AgentMode>,
    /// Which provider to start on: a name from the `providers` array, or a
    /// built-in kind. Switch again in the TUI with `/provider <name>`.
    #[arg(long, value_name = "NAME")]
    pub provider: Option<String>,
    /// Model to start on, as `<provider>/<model>`, e.g.
    /// `openrouter/z-ai/glm-4.6` — split at the first slash. A value with no
    /// slash is an id on the current provider.
    #[arg(long, short = 'm', value_name = "PROVIDER/MODEL")]
    pub model: Option<String>,
    /// Config file to use instead of ./zcode.json or ./zcode.toml.
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,
    /// Resume an existing session id.
    #[arg(long)]
    pub session: Option<String>,
    /// Do not build or use the code index for this session (FR-INDEX-10).
    #[arg(long)]
    pub no_index: bool,
    /// Never compact automatically — `/compact` still works (FR-CTX-12).
    #[arg(long)]
    pub no_compact: bool,
}

impl ReplArgs {
    /// The first flag that was given, or `None` when the struct is untouched.
    ///
    /// These flags exist twice — once on `Cli` for the bare invocation and
    /// once on every subcommand that takes them — so `zcode --mode planning
    /// run "…"` parses cleanly and then does nothing with the mode. Reporting
    /// it beats honouring a flag the user cannot see was dropped.
    fn first_set(&self) -> Option<&'static str> {
        if self.mode.is_some() {
            return Some("--mode");
        }
        if self.provider.is_some() {
            return Some("--provider");
        }
        if self.model.is_some() {
            return Some("--model");
        }
        if self.session.is_some() {
            return Some("--session");
        }
        if self.config.is_some() {
            return Some("--config");
        }
        if self.no_index {
            return Some("--no-index");
        }
        if self.no_compact {
            return Some("--no-compact");
        }
        None
    }
}

#[derive(Subcommand)]
pub enum SessionCmd {
    // FR-SESSION-01
    /// Allocate a new session id.
    Create,
    // FR-SESSION-02
    /// Continue a session. With a prompt it runs headless; without one it
    /// opens the TUI on that session.
    Continue {
        /// The session id to resume.
        id: String,
        /// The next task. Omit it to open the TUI on this session instead.
        prompt: Option<String>,
        /// Stream one JSON object per event to stdout (JSONL).
        #[arg(long)]
        json: bool,
        /// Event schema for `--json`: `zcode` or `opencode`.
        #[arg(long = "json-format", value_name = "FORMAT", default_value = "zcode")]
        json_format: JsonFormat,
    },
    // FR-SESSION-03
    /// Branch a session into an independent copy.
    Fork {
        /// The session id to branch from.
        id: String,
        /// Id for the copy. Omit it to allocate a fresh one.
        #[arg(long = "as", value_name = "NEW_ID")]
        new_id: Option<String>,
    },
    // FR-SESSION-04
    /// Import a session JSON file under a fresh id.
    Import {
        /// Path to a session JSON file, e.g. one produced by `session export`.
        file: PathBuf,
    },
    // FR-SESSION-05
    /// Write a session transcript to a file.
    Export {
        /// The session id to write out.
        id: String,
        /// Destination file.
        #[arg(long = "to", value_name = "FILE")]
        to: PathBuf,
        /// Include the messages compaction replaced (the session's archive),
        /// so the whole conversation travels with the file.
        #[arg(long)]
        full: bool,
    },
    // FR-CTX-12
    /// Compact a session now: stale results dropped, old output elided,
    /// older steps summarised.
    Compact {
        /// The session to compact.
        id: String,
        /// What the summary must keep, e.g. "the failing parser test".
        #[arg(long, value_name = "TEXT")]
        focus: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum IgnoreCmd {
    // FR-FILTER-07
    /// Say whether search, listing and the index see a path, and if not,
    /// which rule hides it and where that rule is written.
    Check {
        /// A file or directory.
        path: PathBuf,
    },
}

#[derive(Subcommand)]
pub enum ListCmd {
    /// List everything available.
    List,
}

/// Which event schema `--json` writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum JsonFormat {
    /// zcode's own flat JSONL: one object per event, documented in the guide.
    Zcode,
    /// opencode's event envelopes (`session.next.*`), for tools written
    /// against opencode's bus.
    Opencode,
}

fn parse_mode(raw: &str) -> Result<AgentMode, String> {
    raw.parse::<AgentMode>()
}

// ---------------------------------------------------------------------------
// Composition root
// ---------------------------------------------------------------------------

/// Bridges `LoggerPort` onto the `log` crate so `RUST_LOG` controls verbosity.
struct StdLogger {
    fields: Vec<(String, String)>,
}

impl StdLogger {
    fn new() -> Self {
        Self { fields: Vec::new() }
    }
}

impl LoggerPort for StdLogger {
    fn log(&self, level: LogLevel, msg: &str) {
        let mut line = String::with_capacity(msg.len() + 16 * self.fields.len());
        line.push_str(msg);
        for (k, v) in &self.fields {
            line.push_str(&format!(" {k}={v}"));
        }
        match level {
            LogLevel::Trace => log::trace!("{line}"),
            LogLevel::Debug => log::debug!("{line}"),
            LogLevel::Info => log::info!("{line}"),
            LogLevel::Warn => log::warn!("{line}"),
            LogLevel::Error => log::error!("{line}"),
        }
    }

    fn with_field(&self, key: &str, value: &str) -> Box<dyn LoggerPort + Send + Sync> {
        let mut fields = self.fields.clone();
        fields.push((key.to_string(), value.to_string()));
        Box::new(StdLogger { fields })
    }
}

/// Build the provider client named by the configuration (FR-MODEL-01..06).
/// An unusable combination is a typed error, never a panic (NFR-REL-02).
/// The context-window table used both to pre-clamp a step's `max_tokens`
/// (`App`, via [`Config::context_window_table`]) and to seed a provider
/// client's own copy (`build_llm`) — the same precedence, with one more
/// layer beneath the config's `[[context_window]]` and above the built-ins:
/// windows this project already learned directly from a provider's own
/// rejection, on this or an earlier run.
///
/// Also returns the cache file path, so a freshly learned window has
/// somewhere to be written back to.
pub(crate) fn resolve_context_window(cfg: &Config) -> (domain::WindowTable, PathBuf) {
    let cache_path = cfg
        .working_dir
        .join(".zcode")
        .join("context_window_cache.json");
    let mut entries = cfg.context_window.clone();
    entries.extend(infra_llm::load_window_cache(&cache_path));
    (domain::WindowTable::with_overrides(entries), cache_path)
}

/// `ZCODE_LLM_REPLAY=<dir>` serves a recorded session instead of calling a
/// provider; `ZCODE_LLM_RECORD=<dir>` records every call made through the
/// real client (FR-BUDGET-07, CE-DQ23). Testing aids for the evaluation
/// harness: replay needs no network and no API key.
pub const ENV_LLM_REPLAY: &str = "ZCODE_LLM_REPLAY";
pub const ENV_LLM_RECORD: &str = "ZCODE_LLM_RECORD";

/// Where a client will be used — it decides the prompt-cache TTL policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Surface {
    /// `zcode run`: requests follow each other within seconds.
    #[default]
    Headless,
    /// The TUI: a person reads and types between requests, often for
    /// longer than the five-minute cache lives.
    Interactive,
}

/// FR-CACHE-07 / CE-DQ7: `auto` keeps the stable head (tools, system) for an
/// hour in the TUI and uses the five-minute cache everywhere else.
pub(crate) fn cache_layout(cfg: &Config, surface: Surface) -> CacheLayout {
    use infra_config::CacheTtlSetting as T;
    let (head, tail) = match (cfg.cache.ttl, surface) {
        (T::FiveMinutes, _) | (T::Auto, Surface::Headless) => {
            (CacheTtl::FiveMinutes, CacheTtl::FiveMinutes)
        }
        (T::OneHour, _) => (CacheTtl::OneHour, CacheTtl::OneHour),
        (T::Auto, Surface::Interactive) => (CacheTtl::OneHour, CacheTtl::FiveMinutes),
    };
    CacheLayout { head, tail }
}

fn cache_markers(cfg: &Config) -> CacheMarkers {
    match cfg.cache.markers {
        infra_config::CacheMarkerSetting::Auto => CacheMarkers::Auto,
        infra_config::CacheMarkerSetting::On => CacheMarkers::On,
        infra_config::CacheMarkerSetting::Off => CacheMarkers::Off,
    }
}

/// The `[loop_guard]` the agent loop should apply, or `None` when it is off.
pub(crate) fn loop_guard(cfg: &Config) -> Option<app::LoopGuard> {
    cfg.loop_guard.enabled.then_some(app::LoopGuard {
        warn_after: cfg.loop_guard.warn_after,
        stop_after: cfg.loop_guard.stop_after,
        near_repeats: cfg.loop_guard.near_repeats,
    })
}

/// The `[checks]` the agent loop should run.
pub(crate) fn checks(cfg: &Config) -> app::Checks {
    app::Checks {
        after_edit: cfg.checks.after_edit.clone(),
        on_finish: cfg.checks.on_finish.clone(),
        finish_attempts: cfg.checks.finish_attempts,
    }
}

/// What runs the `[checks]`, or `None` when none is set.
pub(crate) fn check_runner(cfg: &Config) -> Option<Box<dyn app::CheckRunnerPort + Send>> {
    if cfg.checks.after_edit.is_none() && cfg.checks.on_finish.is_none() {
        return None;
    }
    Some(Box::new(checks::ProcessChecks::new(
        cfg.working_dir.clone(),
        cfg.checks.timeout_ms,
    )))
}

/// The selected provider's `extra_body` as a JSON object, if it has one.
fn extra_body(
    cfg: &Config,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>, AppError> {
    let Some(text) = cfg.extra_body.as_deref() else {
        return Ok(None);
    };
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Object(map)) => Ok(Some(map)),
        _ => Err(AppError::Config(format!(
            "provider `{}`: `extra_body` must be an object",
            cfg.provider_name
        ))),
    }
}

pub(crate) fn build_llm(cfg: &Config) -> Result<Box<dyn domain::LlmPort + Send>, AppError> {
    build_llm_on(cfg, Surface::Headless)
}

pub(crate) fn build_llm_on(
    cfg: &Config,
    surface: Surface,
) -> Result<Box<dyn domain::LlmPort + Send>, AppError> {
    if let Some(dir) = std::env::var_os(ENV_LLM_REPLAY).filter(|d| !d.is_empty()) {
        return Ok(Box::new(infra_llm::ReplayLlm::new(PathBuf::from(dir))));
    }
    let client = build_provider_llm(cfg, surface)?;
    match std::env::var_os(ENV_LLM_RECORD).filter(|d| !d.is_empty()) {
        Some(dir) => Ok(Box::new(
            infra_llm::RecordingLlm::new(client, PathBuf::from(dir))
                .map_err(|e| AppError::Config(format!("{ENV_LLM_RECORD}: {e}")))?,
        )),
        None => Ok(client),
    }
}

fn build_provider_llm(
    cfg: &Config,
    surface: Surface,
) -> Result<Box<dyn domain::LlmPort + Send>, AppError> {
    let layout = cache_layout(cfg, surface);
    let markers = cache_markers(cfg);
    // Local/self-hosted providers are keyless; hosted ones fail fast so the
    // user learns about a missing key before a request is attempted.
    let api_key = if cfg.provider.requires_api_key() {
        cfg.resolve_api_key()
            .map_err(|e| AppError::Config(e.to_string()))?
    } else {
        cfg.resolve_api_key().unwrap_or_default()
    };

    // The HTTP timeout must cover a whole streamed generation.
    let timeout = cfg.timeout();

    let base_url = || -> Result<String, AppError> {
        cfg.base_url.clone().ok_or_else(|| {
            AppError::Config(format!(
                "provider `{}` requires `base_url` in the config file (or ZCODE_BASE_URL)",
                cfg.provider.as_str()
            ))
        })
    };
    let endpoint_or_default = |provider: Provider| -> String {
        cfg.base_url
            .clone()
            .unwrap_or_else(|| provider.default_endpoint().unwrap_or_default().to_string())
    };

    // Every client gets the same retry policy, so a 429 behaves the same way
    // whichever provider issued it.
    let retries = RetryPolicy::default()
        .with_max_retries(cfg.max_retries)
        .with_rate_limit_backoff(cfg.rate_limit_backoff());
    // Likewise the same context-window table: a `max_tokens` reservation
    // must be clamped the same way regardless of which OpenAI-shaped
    // provider is actually issuing the request.
    let (window_table, window_cache_path) = resolve_context_window(cfg);
    // Only the OpenAI-shaped clients merge it; the others speak a different
    // body and ignore it.
    let extra = extra_body(cfg)?;
    let llm: Box<dyn domain::LlmPort + Send> = match cfg.provider {
        Provider::Openai => {
            let mut client = OpenAiLlm::with_timeout(
                &endpoint_or_default(Provider::Openai),
                &api_key,
                &cfg.model,
                timeout,
            );
            client.set_retry_policy(retries);
            client.set_context_window(window_table.clone(), Some(window_cache_path.clone()));
            client.set_cache_layout(layout);
            client.set_cache_markers(markers);
            client.set_extra_body(extra.clone());
            Box::new(client)
        }
        // These three have their own hosts, but `base_url` is documented as an
        // endpoint override and has to work here too — for a gateway, a proxy,
        // or a stub. Hardcoding them meant `zcode config` printed the
        // configured URL while the client quietly used another.
        //
        // Meridian (github.com/rynfar/meridian) speaks the identical
        // Anthropic `/v1/messages` SSE wire format — it is a local proxy in
        // front of it, not a different API — so it shares `AnthropicLlm`
        // rather than growing a client of its own; only the default endpoint
        // and key requirement (`Provider::default_endpoint` /
        // `requires_api_key`) differ.
        Provider::Anthropic | Provider::Meridian => {
            let mut client = AnthropicLlm::at(
                &endpoint_or_default(cfg.provider),
                &api_key,
                &cfg.model,
                timeout,
            );
            client.set_retry_policy(retries);
            client.set_cache_layout(layout);
            Box::new(client)
        }
        Provider::Openrouter => {
            let mut client = OpenRouterLlm::at(
                &endpoint_or_default(Provider::Openrouter),
                &api_key,
                &cfg.model,
                timeout,
            );
            client.set_retry_policy(retries);
            client.set_context_window(window_table.clone(), Some(window_cache_path.clone()));
            client.set_cache_layout(layout);
            client.set_cache_markers(markers);
            client.set_extra_body(extra.clone());
            Box::new(client)
        }
        Provider::Deepseek => {
            let mut client = DeepSeekLlm::at(
                &endpoint_or_default(Provider::Deepseek),
                &api_key,
                &cfg.model,
                timeout,
            );
            client.set_retry_policy(retries);
            client.set_context_window(window_table.clone(), Some(window_cache_path.clone()));
            client.set_cache_layout(layout);
            client.set_cache_markers(markers);
            client.set_extra_body(extra.clone());
            Box::new(client)
        }
        Provider::Ollama => {
            let mut client = OllamaLlm::with_timeout(
                &endpoint_or_default(Provider::Ollama),
                &cfg.model,
                timeout,
            );
            client.set_retry_policy(retries);
            client.set_keep_alive(&cfg.cache.ollama_keep_alive);
            Box::new(client)
        }
        // LM Studio speaks the OpenAI wire format, so it shares the client;
        // only its default endpoint differs.
        Provider::Vllm | Provider::OpenaiCompatible | Provider::LmStudio => {
            let mut client = VllmLlm::with_timeout(&base_url()?, &api_key, &cfg.model, timeout);
            client.set_retry_policy(retries);
            client.set_context_window(window_table.clone(), Some(window_cache_path.clone()));
            client.set_cache_layout(layout);
            client.set_cache_markers(markers);
            client.set_extra_body(extra.clone());
            Box::new(client)
        }
    };
    Ok(llm)
}

/// Wire the whole agent: provider client, tool registry (native + MCP + LSP),
/// session store, and telemetry.
///
/// `telemetry_out` is stdout for `--json` and a sink otherwise; the report
/// file is written either way (FR-OUTPUT-02).
pub fn wire(cfg: &Config, telemetry_out: Box<dyn Write + Send>) -> Result<App, AppError> {
    wire_with_format(cfg, telemetry_out, JsonFormat::Zcode)
}

/// As [`wire`], choosing which event schema is written to `telemetry_out`.
///
/// The run report is written either way: it is a record of what happened, not
/// a rendering choice, so it does not follow `--json-format`.
pub fn wire_with_format(
    cfg: &Config,
    telemetry_out: Box<dyn Write + Send>,
    format: JsonFormat,
) -> Result<App, AppError> {
    wire_on(cfg, telemetry_out, format, Surface::Headless)
}

/// As [`wire_with_format`], for a given surface (the TUI is interactive).
pub fn wire_on(
    cfg: &Config,
    telemetry_out: Box<dyn Write + Send>,
    format: JsonFormat,
    surface: Surface,
) -> Result<App, AppError> {
    let llm = build_llm_on(cfg, surface)?;

    let registry = ToolRegistry::from_config(cfg).map_err(|e| AppError::Config(e.to_string()))?;
    // MCP/LSP servers that would not start are reported, not fatal (FR-MCP-05).
    for warning in registry.warnings() {
        log::warn!("{warning}");
    }
    let registry = attach_code_index(cfg, registry);
    let code_index = registry.code_index().cloned();

    let ag_dir = cfg.working_dir.join(".zcode");
    let sessions = UuidSessionStore::new(ag_dir.join("sessions"));
    let telemetry: Box<dyn domain::TelemetryPort + Send> = match format {
        JsonFormat::Zcode => Box::new(JsonTelemetry::new(telemetry_out, ag_dir.join("reports"))),
        // opencode's stream goes to stdout; the report still needs writing, so
        // the standard emitter runs alongside it over a sink.
        JsonFormat::Opencode => Box::new(TeeTelemetry {
            stream: Box::new(OpencodeTelemetry::new(telemetry_out)),
            report: Box::new(JsonTelemetry::new(
                Box::new(std::io::sink()),
                ag_dir.join("reports"),
            )),
        }),
    };

    let mut app = App::new(
        llm,
        Box::new(registry),
        Box::new(sessions),
        telemetry,
        Box::new(StdLogger::new()),
    )
    .with_pricing(cfg.price_table())
    .with_context_window(resolve_context_window(cfg).0);
    // FR-CTX-*: the context manager's settings.
    app.set_context_config(app::ContextConfig {
        enabled: cfg.context.compaction,
        reactive: cfg.context.reactive,
        compact_at: cfg.context.compact_at,
        compact_target: cfg.context.compact_target,
        compact_at_tokens: cfg.context.compact_at_tokens,
        keep_recent_steps: cfg.context.keep_recent_steps,
        summary_max_tokens: cfg.context.summary_max_tokens,
        ..app::ContextConfig::default()
    });
    // FR-CTX-08: a cheaper model for Tier 3 summaries, resolved exactly like
    // `--model` so a bad value fails here, at startup, not mid-session.
    if !cfg.context.compaction_model.trim().is_empty() {
        let mut summariser = cfg.clone();
        summariser
            .select_model(&cfg.context.compaction_model)
            .map_err(|e| AppError::Config(format!("context.compaction_model: {e}")))?;
        app.set_compaction_llm(build_llm(&summariser)?);
    }
    // FR-READ-06: per-tool output budgets, configured entries over defaults.
    app.set_tool_budgets(app::ToolBudgets::default().with_overrides(&cfg.context.tool_budgets));
    // FR-READ-07: over-budget tool output is kept in full under .zcode/spill.
    app.set_spill(Box::new(infra_filesystem::SpillStore::new(
        &cfg.working_dir,
        cfg.context.spill_ttl_days,
    )));
    if let Some(index) = code_index {
        app.set_code_index(index, cfg.index.repo_map_tokens);
    }
    Ok(app)
}

/// Start the code index in the background (FR-INDEX-01) and hand it to the
/// registry. Returns at once: the build never delays the first request.
#[cfg(feature = "code-index")]
fn attach_code_index(cfg: &Config, registry: ToolRegistry) -> ToolRegistry {
    if !cfg.index.enabled {
        return registry;
    }
    let Some(search) = registry.search().cloned() else {
        return registry;
    };
    let index = infra_index::spawn(index_options(cfg), search, None);
    registry.with_code_index(index)
}

#[cfg(not(feature = "code-index"))]
fn attach_code_index(_cfg: &Config, registry: ToolRegistry) -> ToolRegistry {
    registry
}

#[cfg(feature = "code-index")]
fn index_options(cfg: &Config) -> infra_index::IndexOptions {
    infra_index::IndexOptions {
        max_file_bytes: cfg.index.max_file_bytes,
        ..infra_index::IndexOptions::new(&cfg.working_dir)
    }
}

/// `zcode index status|rebuild|clear` (FR-INDEX-10).
#[cfg(feature = "code-index")]
fn cmd_index(command: IndexCmd, config: Option<&Path>) -> CliResult {
    use domain::{CodeIndexPort, IndexState};

    let cfg = load_config(config, Overrides::default())?;
    let store = infra_index::default_store_path(&cfg.working_dir);
    match command {
        IndexCmd::Status => {
            if !cfg.index.enabled {
                outln!("code index: off (index.enabled = false)");
            }
            match infra_index::stored_stats(&store) {
                Some(stats) => {
                    let meta = std::fs::metadata(&store).ok();
                    let size = meta.as_ref().map_or(0, |m| m.len());
                    let age = meta
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.elapsed().ok())
                        .map_or_else(|| "unknown".to_string(), |d| render_age(d.as_secs()));
                    outln!(
                        "store:     {} ({} KiB, updated {age} ago)",
                        store.display(),
                        size / 1024
                    );
                    print_index_stats(&stats);
                }
                None => outln!(
                    "no index at {} — it is built in the background on the next run",
                    store.display()
                ),
            }
        }
        IndexCmd::Clear => {
            remove_index_store(&store)?;
            outln!("cleared {}", store.display());
        }
        IndexCmd::Rebuild => {
            remove_index_store(&store)?;
            let search: tools::Search = Arc::new(infra_search::RipgrepSearch::new(
                &cfg.working_dir,
                &infra_search::FilterConfig {
                    exclude: cfg.context.exclude.clone(),
                    include: cfg.context.include.clone(),
                },
            )?);
            let index = infra_index::CodeIndex::open(index_options(&cfg), search);
            let worker = index.clone();
            let build = std::thread::spawn(move || worker.build());
            while !build.is_finished() {
                if let IndexState::Building { done, total } = index.state() {
                    eprint!("\rindexing {done}/{total} files");
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            let report = build.join().map_err(|_| "index build failed")?;
            eprintln!(
                "\rindexed {} files in {}ms          ",
                report.files, report.elapsed_ms
            );
            print_index_stats(&index.stats());
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(feature = "code-index"))]
fn cmd_index(_command: IndexCmd, _config: Option<&Path>) -> CliResult {
    outln!("this zcode was built without the code index (feature `code-index`)");
    Ok(ExitCode::from(EXIT_USAGE))
}

#[cfg(feature = "code-index")]
fn print_index_stats(stats: &infra_index::IndexStats) {
    outln!("files:     {}", stats.files);
    outln!("symbols:   {}", stats.symbols);
    let langs: Vec<String> = stats
        .languages
        .iter()
        .map(|(l, n)| format!("{l} {n}"))
        .collect();
    outln!(
        "languages: {}",
        if langs.is_empty() {
            "none".into()
        } else {
            langs.join(", ")
        }
    );
    let skipped: Vec<String> = stats
        .skipped
        .iter()
        .map(|(r, n)| format!("{r} {n}"))
        .collect();
    outln!(
        "skipped:   {}",
        if skipped.is_empty() {
            "none".into()
        } else {
            skipped.join(", ")
        }
    );
}

/// Remove the store file (and its temporary sibling), not the directory
/// around it: nothing else lives there today, but nothing says it never will.
#[cfg(feature = "code-index")]
fn remove_index_store(store: &Path) -> Result<(), std::io::Error> {
    for path in [store.to_path_buf(), store.with_extension("zcix.tmp")] {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(feature = "code-index")]
fn render_age(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// Sends every event to two ports. Only `report` writes the report file, so
/// the run leaves exactly one on disk however the stream is rendered.
struct TeeTelemetry {
    stream: Box<dyn domain::TelemetryPort + Send>,
    report: Box<dyn domain::TelemetryPort + Send>,
}

impl domain::TelemetryPort for TeeTelemetry {
    fn emit(&mut self, ev: domain::TelemetryEvent) {
        self.stream.emit(ev.clone());
        self.report.emit(ev);
    }

    fn flush_report(
        &mut self,
        session_id: &str,
        total: domain::TelemetryTotals,
    ) -> Result<PathBuf, domain::BoxError> {
        self.report.flush_report(session_id, total)
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub fn run() -> CliResult {
    logging::init();
    // `--help` and `--version` arrive as clap "errors". They are successful
    // output, not failures: print them as clap intends and exit 0, rather than
    // routing them through the error handler with a `zcode:` prefix and exit 1.
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            return Ok(if e.use_stderr() {
                ExitCode::from(EXIT_USAGE)
            } else {
                ExitCode::SUCCESS
            });
        }
    };
    // A flag written before the subcommand landed on `Cli`'s copy, where
    // nothing will read it. Say so rather than run with it silently dropped.
    if cli.command.is_some() {
        if let Some(flag) = cli.repl.first_set() {
            eprintln!(
                "zcode: `{flag}` was given before the subcommand, where it does \
                 not apply — write it after instead"
            );
            return Ok(ExitCode::from(EXIT_USAGE));
        }
    }
    match cli.command {
        None => cmd_repl(cli.repl),
        Some(Commands::Version) => {
            outln!("zcode v{VERSION} (git: {GIT_SHA}, built: {BUILD_TIME}, {BUILD_PROFILE})");
            Ok(ExitCode::SUCCESS)
        }
        Some(Commands::Run(args)) => cmd_run(args),
        Some(Commands::Repl(args)) => cmd_repl(args),
        Some(Commands::Session { command }) => cmd_session(command),
        Some(Commands::Config(args)) => cmd_config(args),
        Some(Commands::Tools { command: _ }) => cmd_tools_list(),
        Some(Commands::Skills { command: _ }) => cmd_skills_list(),
        Some(Commands::Index { command, config }) => cmd_index(command, config.as_deref()),
        Some(Commands::Ignore { command }) => cmd_ignore(command),
    }
}

/// One line on rtk for `zcode config`: what it found, or why it did not.
fn describe_rtk(cfg: &infra_config::RtkConfig) -> String {
    if !cfg.enabled {
        return "off (rtk.enabled = false)".to_string();
    }
    match tools::Rtk::detect(cfg.path.as_deref()) {
        Some(found) => format!(
            "{} — shell output is token-optimised  [{}]",
            found.version(),
            found.path().display()
        ),
        None if cfg.path.is_some() => {
            format!(
                "NOT FOUND at the configured rtk.path — {}",
                tools::rtk::MANUAL_INSTALL_HINT
            )
        }
        None if cfg.auto_install => "not installed — will be installed on the next run".to_string(),
        None => format!("not installed — {}", tools::rtk::MANUAL_INSTALL_HINT),
    }
}

/// The command-line overrides that outrank the config file and the
/// environment, kept together so a call site cannot transpose two `&str`
/// arguments that mean different things.
#[derive(Default, Clone, Copy)]
struct Overrides<'a> {
    mode: Option<AgentMode>,
    provider: Option<&'a str>,
    model: Option<&'a str>,
}

fn load_config(
    path: Option<&Path>,
    over: Overrides<'_>,
) -> Result<Config, Box<dyn std::error::Error + Send + Sync>> {
    let mut cfg = Loader::with_default().load_with_override(path)?;
    // A CLI flag beats both the file and the environment (FR-MODE-01/02).
    if let Some(mode) = over.mode {
        cfg.mode = mode;
    }
    // Re-resolves model, key variable and URL from the chosen profile, so
    // `--provider local` is one word rather than four overrides.
    if let Some(name) = over.provider {
        cfg.select_provider(name)?;
    }
    // Last, so it beats the model the profile just resolved — stating both is
    // exactly the case where the flag has to win.
    if let Some(spec) = over.model {
        if over.provider.is_some() {
            check_provider_agreement(&cfg, spec)?;
        }
        cfg.select_model(spec)?;
    }
    Ok(cfg)
}

/// Refuse `--provider a --model b/...` when `a` and `b` are different
/// providers.
///
/// Both name one, so one of them has to lose, and whichever rule we picked
/// would be invisible at the call site. Saying so costs a line and removes the
/// question. Agreeing is fine and common — `--provider openrouter --model
/// openrouter/z-ai/glm-4.6` is what a shell history plus a copied model id
/// looks like.
fn check_provider_agreement(
    cfg: &Config,
    spec: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let Some((named, _)) = spec.trim().split_once('/') else {
        return Ok(());
    };
    if !cfg.knows_provider(named) {
        // Not a provider at all: `select_model` reports that, with the fix.
        return Ok(());
    }
    // Compare what each *resolves* to, not what was typed: `lm-studio` and
    // `lmstudio` are the same endpoint and must not read as a disagreement.
    let resolved = cfg.with_provider(named)?.provider_name;
    if resolved != cfg.provider_name {
        return Err(format!(
            "--provider selected `{}` but --model names `{named}` — \
             give the provider once",
            cfg.provider_name
        )
        .into());
    }
    Ok(())
}

/// Flip a shared flag on SIGINT so the engine can checkpoint and exit cleanly
/// instead of dying mid-write (FR-IFACE-05, DQ12).
fn install_signal_handler() -> CancelFlag {
    let flag = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    {
        if let Err(e) = signal_hook::flag::register(signal_hook::consts::SIGINT, flag.clone()) {
            log::warn!("could not install SIGINT handler: {e}");
        }
    }
    CancelFlag::from_shared(flag)
}

/// The TUI, however it was reached: `zcode`, or `zcode repl`.
fn cmd_repl(args: ReplArgs) -> CliResult {
    let mut cfg = load_config(
        args.config.as_deref(),
        Overrides {
            mode: args.mode,
            provider: args.provider.as_deref(),
            model: args.model.as_deref(),
        },
    )?;
    if args.no_index {
        cfg.index.enabled = false;
    }
    if args.no_compact {
        cfg.context.compaction = false;
        cfg.context.reactive = false;
    }
    let cancel = install_signal_handler();
    tui::run_tui(cfg, cancel, args.session)?;
    Ok(ExitCode::SUCCESS)
}

fn cmd_run(args: RunArgs) -> CliResult {
    let mut cfg = load_config(
        args.config.as_deref(),
        Overrides {
            mode: args.mode,
            provider: args.provider.as_deref(),
            model: args.model.as_deref(),
        },
    )?;
    if args.no_index {
        cfg.index.enabled = false;
    }
    if args.no_compact {
        cfg.context.compaction = false;
        cfg.context.reactive = false;
    }
    if let Some(command) = args.after_edit {
        cfg.checks.after_edit = (!command.trim().is_empty()).then_some(command);
    }
    if let Some(command) = args.check {
        cfg.checks.on_finish = (!command.trim().is_empty()).then_some(command);
    }
    if let Some(n) = args.check_attempts {
        cfg.checks.finish_attempts = n;
    }
    let cancel = install_signal_handler();

    let telemetry_out: Box<dyn Write + Send> = if args.json {
        Box::new(std::io::stdout())
    } else {
        Box::new(std::io::sink())
    };
    let mut app = wire_with_format(&cfg, telemetry_out, args.json_format)?;
    app.set_cancel(cancel);
    if let Some(runner) = check_runner(&cfg) {
        app.set_check_runner(runner);
    }
    if args.json {
        // JSONL is the output; a second pretty layer would corrupt it.
        app.set_emitter(Box::new(NullEmitter));
    } else {
        app.set_emitter(Box::new(PrettyEmitter::new(std::io::stdout())));
    }

    let mut images = Vec::with_capacity(args.images.len());
    for path in &args.images {
        images.push(load_image(path)?);
    }

    let mut req = ExecutionRequest::new(args.prompt);
    req.mode = cfg.mode;
    req.session_id = args.session;
    req.images = images.into_boxed_slice();
    req.max_turns = cfg.max_turns;
    req.max_tokens = cfg.max_tokens;
    req.max_tool_output_chars = cfg.max_tool_output_chars;
    req.timeout_ms = args.timeout.map(|s| s.saturating_mul(1_000));
    req.loop_guard = loop_guard(&cfg);
    req.checks = checks(&cfg);

    let ctx = cfg.to_agent_context();
    match app.execute(&ctx, req) {
        Ok(result) => {
            if !args.json {
                // Summary on stderr keeps stdout to the model's answer.
                eprintln!(
                    "\n[{} step(s) · {} in / {} out / {} cached tokens · {} · session {}]",
                    result.steps,
                    result.input_tokens,
                    result.output_tokens,
                    result.cache_tokens(),
                    result.cost.render(),
                    result.session_id
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Err(AppError::Interrupted) => {
            eprintln!("\ninterrupted — session checkpointed");
            Ok(ExitCode::from(EXIT_INTERRUPTED))
        }
        Err(e) => Err(Box::new(e)),
    }
}

fn cmd_session(command: SessionCmd) -> CliResult {
    let cfg = load_config(None, Overrides::default())?;
    let mut store = UuidSessionStore::new(cfg.working_dir.join(".zcode").join("sessions"));

    match command {
        SessionCmd::Create => {
            outln!("{}", store.create()?);
        }
        SessionCmd::Continue {
            id,
            prompt,
            json,
            json_format,
        } => {
            return match prompt {
                Some(prompt) => cmd_run(RunArgs {
                    prompt,
                    images: Vec::new(),
                    mode: None,
                    provider: None,
                    model: None,
                    session: Some(id),
                    json,
                    json_format,
                    config: None,
                    timeout: None,
                    no_index: false,
                    no_compact: false,
                    after_edit: None,
                    check: None,
                    check_attempts: None,
                }),
                None => {
                    let cancel = install_signal_handler();
                    tui::run_tui(cfg, cancel, Some(id))?;
                    Ok(ExitCode::SUCCESS)
                }
            };
        }
        SessionCmd::Fork { id, new_id } => {
            // Without an explicit id, allocate a fresh one so the child is a
            // real, loadable session rather than a name the store rejects.
            let new_id = match new_id {
                Some(id) => id,
                None => store.create()?,
            };
            store.fork(&id, &new_id)?;
            outln!("{new_id}");
        }
        SessionCmd::Import { file } => {
            outln!("{}", store.import_from(&file)?);
        }
        SessionCmd::Export { id, to, full } => {
            if full {
                store.export_full(&id, &to)?;
            } else {
                store.export_to(&id, &to)?;
            }
            outln!("{}", to.display());
        }
        SessionCmd::Compact { id, focus } => {
            // The summariser is a model call; nothing here needs the index.
            let mut cfg = cfg;
            cfg.index.enabled = false;
            let mut app = wire_with_format(&cfg, Box::new(std::io::sink()), JsonFormat::Zcode)?;
            match app.compact_session(&id, focus.as_deref())? {
                Some(r) => {
                    let mut line =
                        domain::describe_compaction(r.tier, r.tokens_before, r.tokens_after);
                    // The headless form has no next request to speak of.
                    if let Some(i) = line.find("; the prompt cache") {
                        line.truncate(i);
                    }
                    outln!("{line}");
                }
                None => outln!("nothing to compact in {id}"),
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `zcode ignore check <path>` (FR-FILTER-07). Exit 0 either way: it is an
/// inspection, not a test.
fn cmd_ignore(command: IgnoreCmd) -> CliResult {
    let IgnoreCmd::Check { path } = command;
    let cfg = load_config(None, Overrides::default())?;
    let root = cfg
        .working_dir
        .canonicalize()
        .unwrap_or_else(|_| cfg.working_dir.clone());
    let filter = infra_search::DiscoveryFilter::new(
        &root,
        &infra_search::FilterConfig {
            exclude: cfg.context.exclude.clone(),
            include: cfg.context.include.clone(),
        },
    )?;
    // Relative to where the command was typed, which may be a subdirectory
    // of the project.
    let abs = if path.is_absolute() {
        path.clone()
    } else {
        std::env::current_dir()?.join(&path)
    };
    let abs = abs.canonicalize().unwrap_or(abs);
    if !abs.starts_with(&root) {
        outln!(
            "{}: outside the project ({})",
            path.display(),
            root.display()
        );
        return Ok(ExitCode::SUCCESS);
    }
    // A directory-only rule (`build/`) cannot match a path that does not
    // exist, so say that the answer is for a file of that name.
    let missing = if abs.exists() {
        ""
    } else {
        "  (no such path — judged as a file)"
    };
    match filter.explain(&abs) {
        Some(e) => outln!(
            "{}: excluded by {} ({}){missing}",
            path.display(),
            e.rule,
            e.source
        ),
        None => outln!("{}: included{missing}", path.display()),
    }
    Ok(ExitCode::SUCCESS)
}

/// The PRD-CTX-EFF-003 settings, grouped the way `zcode.toml` spells them.
fn print_efficiency(cfg: &Config) {
    let c = &cfg.context;
    let on_off = |b: bool| if b { "on" } else { "off" };
    outln!(
        "  {:<22} {}  (at {:.0}% of the window → {:.0}%; {} tokens when the window is unknown; keeps the last {} steps)",
        "context.compaction",
        on_off(c.compaction),
        c.compact_at * 100.0,
        c.compact_target * 100.0,
        c.compact_at_tokens,
        c.keep_recent_steps
    );
    outln!(
        "  {:<22} {}",
        "context.summariser",
        if c.compaction_model.is_empty() {
            "(the session's model)".to_string()
        } else {
            c.compaction_model.clone()
        }
    );
    let list = |v: &[String]| {
        if v.is_empty() {
            "(none)".to_string()
        } else {
            v.join(", ")
        }
    };
    outln!(
        "  {:<22} {}  (added to the built-in excludes)",
        "context.exclude",
        list(&c.exclude)
    );
    outln!("  {:<22} {}", "context.include", list(&c.include));
    if !c.tool_budgets.is_empty() {
        let budgets: Vec<String> = c
            .tool_budgets
            .iter()
            .map(|(t, n)| format!("{t}={n}"))
            .collect();
        outln!("  {:<22} {}", "context.tool_budgets", budgets.join(", "));
    }
    outln!(
        "  {:<22} {}  (repo map {} tokens)",
        "index",
        on_off(cfg.index.enabled),
        cfg.index.repo_map_tokens
    );
    outln!(
        "  {:<22} {} lines",
        "read.default_limit",
        cfg.read.default_limit
    );
    outln!(
        "  {:<22} ttl {:?}, markers {:?}",
        "cache",
        cfg.cache.ttl,
        cfg.cache.markers
    );
}

/// `zcode config` — which files were consulted, and what they add up to.
/// Secrets are never printed: only whether the named variable resolves.
fn cmd_config(args: ConfigArgs) -> CliResult {
    let loader = Loader::with_default();
    let cfg = loader.load_with_override(args.config.as_deref())?;

    outln!("Config sources (later overrides earlier)");
    let layers = loader.layers();
    if args.config.is_some() {
        // `load_with_override` builds its own chain; show what it used.
        for path in user_config_candidates().into_iter().filter(|p| p.exists()) {
            outln!("  {:<9} {}", "user", path.display());
        }
        if let Some(path) = &args.config {
            outln!("  {:<9} {}  (--config)", "explicit", path.display());
        }
    } else if layers.is_empty() {
        outln!("  (none found — built-in defaults are in use)");
    } else {
        for layer in layers {
            let kind = match layer.kind {
                LayerKind::User => "user",
                LayerKind::Project => "project",
                LayerKind::Explicit => "explicit",
            };
            outln!("  {:<9} {}", kind, layer.path.display());
        }
    }

    outln!("\nSearch paths");
    let candidates = user_config_candidates();
    if candidates.is_empty() {
        outln!("  user      (no HOME or XDG_CONFIG_HOME set)");
    } else {
        for path in &candidates {
            let mark = if path.exists() { "found" } else { "not found" };
            outln!("  user      {}  [{mark}]", path.display());
        }
    }
    outln!("  project   zcode.json, then zcode.toml — searched upward from the");
    outln!("            current directory to the filesystem root");

    let key_state = match cfg.resolve_api_key() {
        Ok(_) => "set",
        Err(_) => "NOT SET",
    };
    let base_url = cfg.base_url.clone().unwrap_or_else(|| {
        cfg.provider
            .default_endpoint()
            .map(|e| format!("{e} (provider default)"))
            .unwrap_or_else(|| "(required for this provider)".to_string())
    });

    outln!("\nEffective configuration");
    // When a profile was selected, its name is what the user typed and the
    // kind is what it speaks — showing only one of them would leave them
    // guessing which endpoint they are actually pointed at.
    if cfg.provider_name == cfg.provider.as_str() {
        outln!("  {:<22} {}", "provider", cfg.provider.as_str());
    } else {
        outln!(
            "  {:<22} {}  ({})",
            "provider",
            cfg.provider_name,
            cfg.provider.as_str()
        );
    }
    outln!("  {:<22} {}", "model", cfg.model);
    outln!("  {:<22} {}  [{key_state}]", "api_key_env", cfg.api_key_env);
    outln!("  {:<22} {}", "endpoint", base_url);
    // Every endpoint the user can switch to, in the same shape as the LSP
    // list below: the key, then one indented row each.
    if !cfg.providers.is_empty() {
        outln!(
            "  {:<22} {}  (--provider NAME, or /provider NAME in the TUI)",
            "providers",
            cfg.providers.len()
        );
        for profile in cfg.providers.iter() {
            let marker = if profile.name == cfg.provider_name {
                "▸"
            } else {
                " "
            };
            let model = profile
                .settings
                .model
                .clone()
                .unwrap_or_else(|| profile.kind.default_model().to_string());
            let endpoint = profile
                .settings
                .base_url
                .clone()
                .or_else(|| profile.kind.default_endpoint().map(str::to_string))
                .unwrap_or_else(|| "NO ENDPOINT — set base_url".to_string());
            outln!(
                "    {marker} {:<12} {:<18} {}",
                profile.name,
                profile.kind.as_str(),
                if model.is_empty() {
                    "(no default model)"
                } else {
                    &model
                }
            );
            outln!("      {:<12} {endpoint}", "");
        }
    }
    outln!("  {:<22} {}", "working_dir", cfg.working_dir.display());
    outln!("  {:<22} {}", "mode", cfg.mode.as_str());
    outln!("  {:<22} {}", "timeout_ms", cfg.timeout_ms);
    outln!("  {:<22} {}", "max_turns", cfg.max_turns);
    outln!("  {:<22} {}", "max_tokens", cfg.max_tokens);
    outln!(
        "  {:<22} {}",
        "max_tool_output_chars",
        cfg.max_tool_output_chars
    );
    outln!("  {:<22} {}", "max_retries", cfg.max_retries);
    outln!(
        "  {:<22} {}ms  (after a 429 with no Retry-After)",
        "rate_limit_backoff_ms",
        cfg.rate_limit_backoff_ms
    );
    outln!("  {:<22} {}", "skills_dir", cfg.skills_dir().display());
    outln!(
        "  {:<22} {} pattern(s){}",
        "shell_allowed",
        cfg.shell_allowed.len(),
        if cfg.shell_allowed.is_empty() {
            " — every shell command is denied"
        } else if tools::allowlist_is_unrestricted(&cfg.shell_allowed) {
            " — unrestricted: anything the denylist permits, pipes and `&&` included"
        } else {
            ""
        }
    );
    outln!(
        "  {:<22} {} built-in + {} from config",
        "shell_denied",
        tools::builtin_deny_rule_count(),
        cfg.shell_denied.len()
    );
    // Whether shell output is being shrunk before it reaches the model is a
    // fact about every future token bill, so it is stated rather than implied.
    outln!("  {:<22} {}", "rtk", describe_rtk(&cfg.rtk));
    print_efficiency(&cfg);
    outln!("  {:<22} {}", "mcp servers", cfg.mcp_servers.len());

    // LSP is on by default, so say which servers that actually resolved to —
    // "2 configured" is useless when the interesting number is what starts.
    let lsp = cfg.effective_lsp_servers();
    let detected = cfg.detected_language();
    outln!(
        "  {:<22} {} — each starts on first use, at most {} at once, stopped after {}s idle{}",
        "lsp servers",
        lsp.len(),
        cfg.lsp_tuning.max_servers,
        cfg.lsp_tuning.idle_shutdown_s,
        match &detected {
            Some(language) => format!("  (project looks like {language})"),
            None => String::new(),
        }
    );
    for (i, server) in lsp.iter().enumerate() {
        let marker = if i == 0 { "▸" } else { " " };
        let source = if cfg
            .lsp_servers
            .iter()
            .any(|s| s.language == server.language && s.command == server.command)
        {
            "config"
        } else {
            "default"
        };
        let path = which_on_path(&server.command)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| format!("{} — NOT on PATH", server.command));
        outln!("    {marker} {:<12} {path}  [{source}]", server.language);
    }
    if lsp.is_empty() && cfg.lsp_defaults {
        outln!("    (none — no language server for this project is installed)");
    }

    let rates = cfg.price_table();
    match rates.lookup(&cfg.model) {
        Some(entry) => outln!(
            "  {:<22} ${}/${} per Mtok in/out (matched `{}`)",
            "pricing",
            entry.input_per_mtok,
            entry.output_per_mtok,
            entry.model
        ),
        // Ask the table rather than assuming: a `:free` route has no entry but
        // is still priced, and reporting it as unknown here would contradict
        // the `$0.00` every run prints.
        None if rates.knows(&cfg.model) => {
            outln!("  {:<22} free route — cost will show as $0.00", "pricing")
        }
        None => outln!(
            "  {:<22} no rate for `{}` — cost will show as n/a",
            "pricing",
            cfg.model
        ),
    }

    // Whether a step's max_tokens can actually be clamped to fit the window
    // is worth stating up front — an unmatched model silently keeps sending
    // whatever `max_tokens` says, which is the failure this table exists to
    // prevent.
    match resolve_context_window(&cfg).0.lookup(&cfg.model) {
        Some(tokens) => outln!(
            "  {:<22} {tokens} tokens (max_tokens is clamped to fit)",
            "context_window"
        ),
        None => outln!(
            "  {:<22} unknown for `{}` — max_tokens is sent as configured, unclamped",
            "context_window",
            cfg.model
        ),
    }

    // Catch the mistakes that would otherwise only surface on the first run.
    let mut problems: Vec<String> = Vec::new();
    for (name, reason) in &cfg.invalid_providers {
        problems.push(format!(
            "provider entry `{name}` is unusable and was skipped: {reason}"
        ));
    }
    if let Err(e) = tools::GuardedShell::with_denylist(
        infra_shell::StdShell::new(),
        &cfg.shell_allowed,
        &cfg.shell_denied,
    ) {
        problems.push(e.to_string());
    }
    if cfg.provider.requires_api_key() && cfg.resolve_api_key().is_err() {
        problems.push(format!(
            "{} is not set — export it, or point `api_key_env` at the variable you use",
            cfg.api_key_env
        ));
    }
    if cfg.model.is_empty() {
        problems.push(format!(
            "no model set, and provider `{}` has no default — add \"model\" to your config",
            cfg.provider.as_str()
        ));
    }
    let skills = cfg.skills_dir();
    if !cfg.skills_dir.as_os_str().is_empty() && !skills.exists() {
        problems.push(format!("skills_dir does not exist: {}", skills.display()));
    }

    if problems.is_empty() {
        return Ok(ExitCode::SUCCESS);
    }
    outln!("\nProblems");
    for problem in &problems {
        for (i, line) in problem.lines().enumerate() {
            if i == 0 {
                outln!("  - {line}");
            } else {
                outln!("    {line}");
            }
        }
    }
    // Non-zero so CI notices a config that cannot run.
    Ok(ExitCode::FAILURE)
}

fn cmd_tools_list() -> CliResult {
    let cfg = load_config(None, Overrides::default())?;
    // No LLM is constructed here, so `zcode tools list` works without an API key.
    let registry = ToolRegistry::from_config(&cfg)?;
    for warning in registry.warnings() {
        eprintln!("warning: {warning}");
    }
    for spec in domain::ToolRegistryPort::list(&registry).iter() {
        // A description may run to several lines (the skill tool lists its
        // catalogue); keep this listing to one line per tool.
        let summary = spec
            .description
            .lines()
            .next()
            .unwrap_or_default()
            .trim_end();
        outln!("{:<28} {}", spec.name, summary);
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_skills_list() -> CliResult {
    let cfg = load_config(None, Overrides::default())?;
    let roots = cfg.skills_dirs();
    let index = tools::SkillIndex::discover(&roots);

    outln!("Searched");
    for root in &roots {
        let mark = if root.is_dir() { "" } else { "  (missing)" };
        outln!("  {}{}", root.display(), mark);
    }

    if index.is_empty() {
        outln!("\nNo skills found.");
        outln!("A skill is a markdown file in one of those directories, either");
        outln!("`<name>.md` or `<name>/SKILL.md`. Create one and the agent can load it:");
        outln!("\n  mkdir -p {}", roots[0].display());
        outln!(
            "  printf '# House style\\n\\nUse doc comments.\\n' > {}/style.md",
            roots[0].display()
        );
        return Ok(ExitCode::SUCCESS);
    }

    outln!("\n{} skill(s) offered to the model", index.entries().len());
    let width = index
        .entries()
        .iter()
        .map(|e| e.name.len())
        .max()
        .unwrap_or(0)
        .min(32);
    for entry in index.entries() {
        outln!("  {:<width$}  {}", entry.name, entry.summary, width = width);
    }
    Ok(ExitCode::SUCCESS)
}

// ---------------------------------------------------------------------------
// Vision input
// ---------------------------------------------------------------------------

fn load_image(path: &Path) -> Result<ImageRef, Box<dyn std::error::Error + Send + Sync>> {
    let bytes = std::fs::read(path)?;
    Ok(ImageRef {
        mime: mime_for(path).to_string(),
        data: base64_encode(&bytes),
    })
}

fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => "image/jpeg",
    }
}

/// Standard base64 with padding. Hand-rolled to keep the dependency budget
/// intact — this is the only place the agent needs it.
fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(triple >> 18) as usize & 0x3F] as char);
        out.push(ALPHABET[(triple >> 12) as usize & 0x3F] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(triple >> 6) as usize & 0x3F] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[triple as usize & 0x3F] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn efficiency_commands_parse() {
        let cli = Cli::try_parse_from(["zcode", "session", "compact", "abc", "--focus", "the bug"])
            .unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Session {
                command: SessionCmd::Compact { ref id, focus: Some(ref f) }
            }) if id == "abc" && f == "the bug"
        ));
        let cli = Cli::try_parse_from(["zcode", "ignore", "check", "dist/app.js"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Ignore {
                command: IgnoreCmd::Check { ref path }
            }) if path == Path::new("dist/app.js")
        ));
        for sub in ["status", "rebuild", "clear"] {
            assert!(
                Cli::try_parse_from(["zcode", "index", sub]).is_ok(),
                "{sub}"
            );
        }
        let cli = Cli::try_parse_from(["zcode", "run", "--no-index", "task"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Run(ref a)) if a.no_index));
    }

    #[test]
    fn version_command_parses() {
        let cli = Cli::try_parse_from(["zcode", "version"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Version)));
    }

    #[test]
    fn version_flag_reports_the_commit() {
        // clap prints to stdout and exits(0) via `DisplayVersion` error kind
        // rather than returning normally — assert on the rendered string
        // directly instead of trying to capture process exit/stdout.
        let err = match Cli::try_parse_from(["zcode", "--version"]) {
            Ok(_) => panic!("--version should short-circuit parsing"),
            Err(e) => e,
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
        let rendered = err.render().to_string();
        assert!(
            rendered.contains(VERSION),
            "missing crate version: {rendered}"
        );
        assert!(rendered.contains(GIT_SHA), "missing commit sha: {rendered}");
    }

    #[test]
    fn bare_command_opens_the_tui() {
        let cli = Cli::try_parse_from(["zcode"]).unwrap();
        assert!(cli.command.is_none());
        assert!(cli.repl.first_set().is_none(), "no flag was given");
    }

    /// The bare invocation is how the TUI is normally started, so it takes the
    /// same starting flags as `zcode repl`.
    #[test]
    fn bare_command_takes_the_repl_flags() {
        let cli = Cli::try_parse_from([
            "zcode",
            "--provider",
            "local",
            "--model",
            "llama3.2",
            "--mode",
            "planning",
        ])
        .unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.repl.provider.as_deref(), Some("local"));
        assert_eq!(cli.repl.model.as_deref(), Some("llama3.2"));
        assert_eq!(cli.repl.mode, Some(AgentMode::Planning));
    }

    /// Those flags exist on `Cli` *and* on the subcommands, so a flag written
    /// on the wrong side of the subcommand parses and is then ignored. `run()`
    /// refuses that; this pins the detection it uses.
    #[test]
    fn a_flag_before_a_subcommand_is_detected() {
        let cli = Cli::try_parse_from(["zcode", "--model", "gpt-4o", "run", "hi"]).unwrap();
        assert!(cli.command.is_some());
        assert_eq!(cli.repl.first_set(), Some("--model"));

        // The same flag written after the subcommand is the one that works.
        let cli = Cli::try_parse_from(["zcode", "run", "hi", "--model", "gpt-4o"]).unwrap();
        assert_eq!(cli.repl.first_set(), None);
        let Some(Commands::Run(args)) = cli.command else {
            panic!("expected run");
        };
        assert_eq!(args.model.as_deref(), Some("gpt-4o"));
    }

    #[test]
    fn run_parses_every_flag() {
        let cli = Cli::try_parse_from([
            "zcode",
            "run",
            "rename foo to bar",
            "--mode",
            "planning",
            "--json",
            "--timeout",
            "10",
            "--session",
            "abc",
            "--image",
            "a.png",
            "--image",
            "b.png",
        ])
        .unwrap();
        let Some(Commands::Run(args)) = cli.command else {
            panic!("expected run");
        };
        assert_eq!(args.prompt, "rename foo to bar");
        assert_eq!(args.mode, Some(AgentMode::Planning));
        assert!(args.json);
        assert_eq!(args.timeout, Some(10));
        assert_eq!(args.session.as_deref(), Some("abc"));
        assert_eq!(args.images.len(), 2);
    }

    #[test]
    fn run_takes_a_model() {
        let cli = Cli::try_parse_from(["zcode", "run", "hi", "--model", "openrouter/z-ai/glm-4.6"])
            .unwrap();
        let Some(Commands::Run(args)) = cli.command else {
            panic!("expected run");
        };
        assert_eq!(args.model.as_deref(), Some("openrouter/z-ai/glm-4.6"));
        assert!(args.provider.is_none());
    }

    #[test]
    fn repl_takes_a_model() {
        let cli = Cli::try_parse_from([
            "zcode",
            "repl",
            "--provider",
            "local",
            "--model",
            "llama3.2",
        ])
        .unwrap();
        let Some(Commands::Repl(args)) = cli.command else {
            panic!("expected repl");
        };
        assert_eq!(args.provider.as_deref(), Some("local"));
        assert_eq!(args.model.as_deref(), Some("llama3.2"));
    }

    /// `--model` with no value is a usage error, not an empty model id.
    #[test]
    fn model_requires_a_value() {
        assert!(Cli::try_parse_from(["zcode", "run", "hi", "--model"]).is_err());
    }

    /// The precedence `load_config` implements, exercised without touching the
    /// filesystem or the environment: `--model` is applied after the provider,
    /// and is read as an id verbatim once a provider has been named.
    #[test]
    fn model_override_outranks_the_selected_provider_profile() {
        let mut cfg = Config::default();
        cfg.select_provider("deepseek").unwrap();
        assert_eq!(cfg.model, "deepseek-chat", "the profile default");

        cfg.select_model("openrouter/deepseek/deepseek-chat")
            .unwrap();
        assert_eq!(cfg.provider_name, "openrouter");
        assert_eq!(cfg.model, "deepseek/deepseek-chat");
    }

    #[test]
    fn a_provider_named_twice_must_agree() {
        let mut cfg = Config::default();
        cfg.select_provider("openrouter").unwrap();

        // Agreeing is a shell history plus a copied model id — allow it.
        check_provider_agreement(&cfg, "openrouter/z-ai/glm-4.6").unwrap();
        // No slash: nothing is claimed, so nothing can disagree.
        check_provider_agreement(&cfg, "gpt-4o-mini").unwrap();
        // Not a provider: `select_model` owns that error, with the fix in it.
        check_provider_agreement(&cfg, "z-ai/glm-4.6").unwrap();

        let err = check_provider_agreement(&cfg, "anthropic/claude-haiku-4-5")
            .expect_err("two different providers");
        let msg = err.to_string();
        assert!(msg.contains("openrouter"), "{msg}");
        assert!(msg.contains("anthropic"), "{msg}");
    }

    /// `lm-studio` and `lmstudio` are one endpoint spelled two ways; comparing
    /// the typed strings would report a disagreement that does not exist.
    #[test]
    fn provider_agreement_compares_resolved_names_not_spellings() {
        let mut cfg = Config::default();
        cfg.select_provider("lm-studio").unwrap();
        check_provider_agreement(&cfg, "lmstudio/some-model").unwrap();
    }

    #[test]
    fn run_defaults_leave_mode_to_the_config() {
        let cli = Cli::try_parse_from(["zcode", "run", "hello"]).unwrap();
        let Some(Commands::Run(args)) = cli.command else {
            panic!("expected run");
        };
        assert!(args.mode.is_none());
        assert!(!args.json);
    }

    #[test]
    fn invalid_mode_is_rejected() {
        assert!(Cli::try_parse_from(["zcode", "run", "x", "--mode", "wat"]).is_err());
    }

    /// `--help`/`--version` are successful output, and clap reports them as
    /// errors; they must not be printed as failures or exit non-zero.
    #[test]
    fn help_and_version_are_not_failures() {
        for args in [
            vec!["zcode", "--help"],
            vec!["zcode", "--version"],
            vec!["zcode", "run", "--help"],
        ] {
            let Err(err) = Cli::try_parse_from(&args) else {
                panic!("clap reports {args:?} as an error");
            };
            assert!(
                !err.use_stderr(),
                "{args:?} should print to stdout as success"
            );
        }
        // A genuine usage error still goes to stderr.
        let Err(err) = Cli::try_parse_from(["zcode", "run"]) else {
            panic!("a missing prompt must be rejected");
        };
        assert!(err.use_stderr());
    }

    #[test]
    fn session_subcommands_parse() {
        let cli = Cli::try_parse_from(["zcode", "session", "create"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Session {
                command: SessionCmd::Create
            })
        ));

        let cli = Cli::try_parse_from(["zcode", "session", "fork", "id1", "--as", "id2"]).unwrap();
        let Some(Commands::Session {
            command: SessionCmd::Fork { id, new_id },
        }) = cli.command
        else {
            panic!("expected fork");
        };
        assert_eq!(id, "id1");
        assert_eq!(new_id.as_deref(), Some("id2"));

        let cli =
            Cli::try_parse_from(["zcode", "session", "export", "id1", "--to", "out.json"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Session {
                command: SessionCmd::Export { .. }
            })
        ));
    }

    #[test]
    fn config_command_parses() {
        assert!(matches!(
            Cli::try_parse_from(["zcode", "config"]).unwrap().command,
            Some(Commands::Config(_))
        ));
        let cli = Cli::try_parse_from(["zcode", "config", "--config", "other.json"]).unwrap();
        let Some(Commands::Config(args)) = cli.command else {
            panic!("expected config");
        };
        assert_eq!(args.config.as_deref(), Some(Path::new("other.json")));
    }

    #[test]
    fn tools_and_skills_list_parse() {
        assert!(matches!(
            Cli::try_parse_from(["zcode", "tools", "list"])
                .unwrap()
                .command,
            Some(Commands::Tools { .. })
        ));
        assert!(matches!(
            Cli::try_parse_from(["zcode", "skills", "list"])
                .unwrap()
                .command,
            Some(Commands::Skills { .. })
        ));
    }

    #[test]
    fn build_metadata_is_embedded() {
        // The values are compile-time constants; this asserts they exist and
        // that the `version` line can be formatted from them (FR-CLI-01/03).
        let line =
            format!("zcode v{VERSION} (git: {GIT_SHA}, built: {BUILD_TIME}, {BUILD_PROFILE})");
        assert!(line.starts_with("zcode v"));
        assert!(line.contains("git: "));
        assert!(line.contains("built: "));
    }

    /// FR-MODEL-06: every known provider constructs; a missing key is a typed
    /// error rather than a panic.
    /// FR-CACHE-07: `auto` pays the one-hour write only where a person pauses
    /// between prompts, and only on the stable head.
    #[test]
    fn the_cache_ttl_policy_follows_the_surface() {
        let mut cfg = Config::default();
        let five = CacheTtl::FiveMinutes;
        let hour = CacheTtl::OneHour;
        assert_eq!(
            cache_layout(&cfg, Surface::Headless),
            CacheLayout {
                head: five,
                tail: five
            }
        );
        assert_eq!(
            cache_layout(&cfg, Surface::Interactive),
            CacheLayout {
                head: hour,
                tail: five
            }
        );
        cfg.cache.ttl = infra_config::CacheTtlSetting::OneHour;
        assert_eq!(
            cache_layout(&cfg, Surface::Headless),
            CacheLayout {
                head: hour,
                tail: hour
            }
        );
        cfg.cache.ttl = infra_config::CacheTtlSetting::FiveMinutes;
        assert_eq!(
            cache_layout(&cfg, Surface::Interactive),
            CacheLayout {
                head: five,
                tail: five
            }
        );
    }

    #[test]
    fn wire_dispatches_each_provider() {
        let dir = tempfile::tempdir().unwrap();
        for provider in [
            Provider::Openai,
            Provider::Anthropic,
            Provider::Openrouter,
            Provider::Deepseek,
            Provider::Ollama,
            Provider::Vllm,
            Provider::OpenaiCompatible,
            Provider::Meridian,
        ] {
            let cfg = Config {
                provider,
                working_dir: dir.path().to_path_buf(),
                // A name that exists so no test depends on ambient env vars.
                api_key_env: "PATH".into(),
                base_url: Some("http://localhost:9999/v1".into()),
                ..Default::default()
            };
            assert!(
                wire(&cfg, Box::new(std::io::sink())).is_ok(),
                "provider {} failed to wire",
                provider.as_str()
            );
        }
    }

    #[test]
    fn missing_api_key_is_a_typed_config_error() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            provider: Provider::Openai,
            working_dir: dir.path().to_path_buf(),
            api_key_env: "ZCODE_DEFINITELY_NOT_SET_XYZ".into(),
            ..Default::default()
        };
        let Err(err) = wire(&cfg, Box::new(std::io::sink())) else {
            panic!("expected a config error");
        };
        assert!(matches!(err, AppError::Config(_)), "got {err:?}");
    }

    #[test]
    fn base_url_providers_require_a_base_url() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            provider: Provider::Vllm,
            working_dir: dir.path().to_path_buf(),
            base_url: None,
            ..Default::default()
        };
        let Err(err) = wire(&cfg, Box::new(std::io::sink())) else {
            panic!("expected a config error");
        };
        assert!(err.to_string().contains("base_url"), "got {err}");
    }

    #[test]
    fn wire_rejects_an_invalid_shell_allowlist() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            provider: Provider::Ollama,
            working_dir: dir.path().to_path_buf(),
            shell_allowed: Box::new(["(unclosed".into()]),
            ..Default::default()
        };
        assert!(wire(&cfg, Box::new(std::io::sink())).is_err());
    }

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(&[0xff, 0xfe, 0xfd]), "//79");
    }

    #[test]
    fn image_mime_is_derived_from_the_extension() {
        assert_eq!(mime_for(Path::new("a.PNG")), "image/png");
        assert_eq!(mime_for(Path::new("a.webp")), "image/webp");
        assert_eq!(mime_for(Path::new("a.jpg")), "image/jpeg");
        assert_eq!(mime_for(Path::new("noext")), "image/jpeg");
    }

    #[test]
    fn images_load_as_base64_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shot.png");
        std::fs::write(&path, b"foo").unwrap();
        let image = load_image(&path).unwrap();
        assert_eq!(image.mime, "image/png");
        assert_eq!(image.data, "Zm9v");
    }
}

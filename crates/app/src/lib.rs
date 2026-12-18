//! Application layer — the agent orchestration loop (FR-LOOP-01..04).
//!
//! Depends on `domain` only (FR-DI-02): every capability arrives as a port
//! trait object, so this crate has no idea whether it is talking to OpenAI or
//! a fake, to a real filesystem or a temp dir. The loop is **synchronous**
//! (DQ4) — the TUI runs it on a worker thread, headless `zcode run` runs it
//! inline — which is what keeps `domain`/`app` free of an async runtime.

use std::time::Instant;

pub mod context;
use context::{CompactDeps, ContextManager};
pub use context::{CompactionRecord, ContextConfig};

use domain::{
    modes, AgentContext, AgentMode, CancelFlag, Emitter, ExtraField, ImageRef, LlmEvent, LlmFinish,
    LlmFinishReason, LlmMessage, LlmPort, LlmRequest, LlmRole, LlmToolCall, LlmToolResult,
    LogLevel, LoggerPort, MessageMeta, Session, SessionStorePort, SpillPort, TelemetryEvent,
    TelemetryPort, TelemetryTotals, ToolRegistryPort, ToolSpec, UiEvent,
};

#[derive(thiserror::Error, Debug)]
pub enum AppError {
    #[error("port resolution failed: {0}")]
    Port(String),
    #[error("configuration error: {0}")]
    Config(String),
    #[error("llm error: {0}")]
    Llm(String),
    #[error("tool error: {0}")]
    Tool(String),
    #[error("session error: {0}")]
    Session(String),
    /// Ctrl-C / `CancelFlag`: the partial session is checkpointed first.
    #[error("interrupted")]
    Interrupted,
    #[error("timed out after {0}ms")]
    Timeout(u64),
    #[error("{0}")]
    Domain(#[from] domain::DomainError),
}

/// One agent run: a prompt plus the caps it must respect.
#[derive(Clone, Debug)]
pub struct ExecutionRequest {
    pub prompt: String,
    pub mode: AgentMode,
    /// Resume an existing session, or `None` to start a new one.
    pub session_id: Option<String>,
    pub images: Box<[ImageRef]>,
    pub max_turns: u64,
    pub max_tokens: u64,
    pub max_tool_output_chars: usize,
    pub temperature: f32,
    /// Wall-clock cap for the whole loop (FR-IFACE-05).
    pub timeout_ms: Option<u64>,
    /// Notice a run that keeps making the same call (see [`LoopGuard`]).
    /// `None`, the default, leaves the loop exactly as it was.
    pub loop_guard: Option<LoopGuard>,
    /// Commands that check the model's work (see [`Checks`]). The default
    /// sets none, which leaves the loop exactly as it was.
    pub checks: Checks,
}

/// What to do when the model makes the same tool call and gets the same
/// result several times in a row (config `[loop_guard]`).
///
/// Calls and results are compared with every run of digits folded together,
/// so a loop that only bumps a counter, a line number or a timing is still
/// recognised as one loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoopGuard {
    /// From this many identical calls in a row, the tool result carries a
    /// note that repeating the call will not change anything.
    pub warn_after: u32,
    /// At this many identical calls in a row the run stops, with stop cause
    /// `loop_guard` (`0` = never stop).
    pub stop_after: u32,
    /// Also count a call that reads or writes no file (a shell command, say)
    /// whose arguments are at least 90% the same as the previous call's,
    /// whatever its result: a loop that tweaks one word of the same command
    /// each time is still one loop.
    pub near_repeats: bool,
}

/// Counts how many times in a row the same call returned the same result.
#[derive(Default)]
struct RepeatTracker {
    last: Option<(String, String)>,
    run: u32,
    /// The current run includes a near repeat, not only exact ones.
    near: bool,
}

impl RepeatTracker {
    /// Record one call and its result; returns the length of the current run.
    #[cfg(test)]
    fn observe(&mut self, call: &str, result: &str) -> u32 {
        self.observe_near(call, result, false).0
    }

    /// Like `observe`, and when `near` is set a call nearly the same as the
    /// previous one (see [`similar_calls`]) also continues the run, whatever
    /// its result. Returns the run length and whether it holds a near repeat.
    fn observe_near(&mut self, call: &str, result: &str, near: bool) -> (u32, bool) {
        let signature = (fold_digits(call), fold_digits(result));
        let (exact, close) = match &self.last {
            Some(prev) => (
                *prev == signature,
                near && similar_calls(&prev.0, &signature.0),
            ),
            None => (false, false),
        };
        if exact || close {
            self.run = self.run.saturating_add(1);
            self.near |= !exact;
        } else {
            self.run = 1;
            self.near = false;
        }
        self.last = Some(signature);
        (self.run, self.near)
    }
}

/// Whether two `name\0arguments` calls are the same tool with arguments at
/// least 90% alike: their common prefix and suffix cover nine tenths of the
/// longer one.
fn similar_calls(a: &str, b: &str) -> bool {
    let (tool_a, args_a) = a.split_once('\u{0}').unwrap_or(("", a));
    let (tool_b, args_b) = b.split_once('\u{0}').unwrap_or(("", b));
    if tool_a != tool_b {
        return false;
    }
    let (x, y) = (args_a.as_bytes(), args_b.as_bytes());
    let longest = x.len().max(y.len());
    if longest == 0 {
        return true;
    }
    let prefix = x.iter().zip(y).take_while(|(p, q)| p == q).count();
    let room = x.len().min(y.len()) - prefix;
    let suffix = x
        .iter()
        .rev()
        .zip(y.iter().rev())
        .take(room)
        .take_while(|(p, q)| p == q)
        .count();
    (prefix + suffix) * 10 >= longest * 9
}

/// `text` with every run of ASCII digits replaced by a single `#`.
fn fold_digits(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_digits = false;
    for c in text.chars() {
        if c.is_ascii_digit() {
            if !in_digits {
                out.push('#');
            }
            in_digits = true;
        } else {
            out.push(c);
            in_digits = false;
        }
    }
    out
}

/// The note appended to a repeated tool result.
fn loop_guard_note(run: u32, stopping: bool) -> String {
    let mut note = format!(
        "\n\n[zcode loop guard] This same call has now returned the same result {run} times \
         in a row. Running it again will not change the result: change the code or the \
         input first, or take a different approach."
    );
    if stopping {
        note.push_str(" The run stops here so it can be restarted with a fresh approach.");
    }
    note
}

/// The note appended when the run holds nearly identical calls.
fn near_repeat_note(run: u32, stopping: bool) -> String {
    let mut note = format!(
        "\n\n[zcode loop guard] This is call {run} in a row that is the same as, or nearly the \
         same as, the one before it, with no file changed in between. Another variation of it \
         will not tell you anything new: change the code first, or take a different approach."
    );
    if stopping {
        note.push_str(" The run stops here so it can be restarted with a fresh approach.");
    }
    note
}

/// Shell commands the user set to check the model's work (config
/// `[checks]`, `zcode run --after-edit/--check`). They run only when the app
/// has a [`CheckRunnerPort`]; with neither command set the loop is exactly
/// as it was.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Checks {
    /// Run after every step in which a tool changed a file. Its result is
    /// appended to that step's last tool result, so the model sees a broken
    /// build without spending a turn on running one.
    pub after_edit: Option<String>,
    /// Run when the model ends its turn without calling a tool. A failure
    /// goes back to the model as a user message and the loop continues, at
    /// most `finish_attempts` times; after that the run ends with stop cause
    /// `check_failed`.
    pub on_finish: Option<String>,
    pub finish_attempts: u32,
}

/// What one check command did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckOutcome {
    pub passed: bool,
    /// What the command printed, stdout and stderr in order, ending with its
    /// exit status when it failed.
    pub output: String,
}

/// Runs a check command in the workspace. The interface implements it, so
/// `app` stays free of process handling.
pub trait CheckRunnerPort {
    fn run(&mut self, command: &str) -> CheckOutcome;
}

/// The longest check output a note carries, in characters.
const AFTER_EDIT_CHECK_CHARS: usize = 3_000;
const FINISH_CHECK_CHARS: usize = 8_000;

/// The note appended to the last tool result of a step that changed files.
fn after_edit_note(command: &str, outcome: &CheckOutcome) -> String {
    if outcome.passed {
        return format!("\n\n[zcode after-edit check] `{command}` passed.");
    }
    let (output, _) = shape_tool_output(outcome.output.clone(), AFTER_EDIT_CHECK_CHARS, None);
    format!(
        "\n\n[zcode after-edit check] `{command}` failed:\n{}",
        output.trim_end()
    )
}

/// The user message that hands a failed completion check back to the model.
fn finish_check_message(command: &str, outcome: &CheckOutcome, attempt: u32, of: u32) -> String {
    let (output, _) = shape_tool_output(outcome.output.clone(), FINISH_CHECK_CHARS, None);
    format!(
        "[zcode check] You ended your turn, so zcode ran the completion check `{command}`. \
         It failed (attempt {attempt} of {of}):\n{}\n\nFix every problem it reports, then end \
         your turn again: zcode runs the check each time you stop.",
        output.trim_end()
    )
}

impl ExecutionRequest {
    /// A request carrying the PRD default caps (FR-LOOP-02/03/04).
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            prompt: prompt.into(),
            mode: AgentMode::default(),
            session_id: None,
            images: Box::new([]),
            max_turns: 20,
            max_tokens: 16_384,
            max_tool_output_chars: 16_000,
            temperature: 0.0,
            timeout_ms: None,
            loop_guard: None,
            checks: Checks::default(),
        }
    }
}

/// What a run produced.
#[derive(Clone, Debug)]
pub struct ExecutionResult {
    pub session_id: String,
    pub final_text: String,
    pub steps: u64,
    pub finish_reason: LlmFinishReason,
    /// True when a cap (turns or tokens) stopped the loop before the model
    /// produced a final answer.
    pub truncated: bool,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Estimated spend for this run. `priced` is false when the model is not
    /// in the price table, so the UI can say "n/a" rather than "$0.00".
    pub cost: domain::Cost,
    /// The largest live context seen before any request in this run
    /// (FR-BUDGET-04, PRD M7), in calibrated tokens.
    pub peak_context_tokens: u64,
    /// How many times the transcript was compacted (FR-CTX-13).
    pub compactions: u32,
    /// Every prompt token sent, cached or not (FR-BUDGET-06): the
    /// denominator of the cache hit ratio.
    pub prompt_tokens: u64,
    /// What cache reads saved against the full input rate; `None` when the
    /// model is unpriced (FR-BUDGET-06).
    pub cache_saving_usd: Option<f64>,
}

impl ExecutionResult {
    /// Cache reads and writes together.
    pub fn cache_tokens(&self) -> u64 {
        self.cache_read_tokens + self.cache_write_tokens
    }
}

/// What fills a session's context, by part (FR-BUDGET-05). Estimated with
/// the same heuristic the engine uses before a provider reports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContextBreakdown {
    pub window: Option<u64>,
    pub system: u64,
    pub tool_schemas: u64,
    pub summaries: u64,
    /// User and assistant messages, tool-call arguments included.
    pub conversation: u64,
    pub tool_results: u64,
    /// The largest tool results: (what, tokens), biggest first, at most five.
    pub largest: Vec<(String, u64)>,
}

impl ContextBreakdown {
    pub fn total(&self) -> u64 {
        self.system + self.tool_schemas + self.summaries + self.conversation + self.tool_results
    }
}

/// Running token totals for one run (FR-CACHE-04: reads and writes apart).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RunUsage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl RunUsage {
    /// Every prompt token sent, whichever convention the provider reports in.
    pub fn prompt_tokens(&self, cache_within_input: bool) -> u64 {
        if cache_within_input {
            self.input + self.cache_write
        } else {
            self.input + self.cache_read + self.cache_write
        }
    }

    /// Cache reads as a share of all prompt tokens sent. `None` when the
    /// provider reported nothing about caching.
    pub fn cache_hit_ratio(&self, cache_within_input: bool) -> Option<f64> {
        if self.cache_read + self.cache_write == 0 {
            return None;
        }
        let prompt = if cache_within_input {
            self.input + self.cache_write
        } else {
            self.input + self.cache_read + self.cache_write
        };
        (prompt > 0).then(|| self.cache_read as f64 / prompt as f64)
    }

    /// For the price table. Writes are priced at the 5-minute rate: the
    /// provider reports them as one figure, and the 5-minute cache is the
    /// default TTL.
    fn token_usage(&self) -> domain::TokenUsage {
        domain::TokenUsage {
            input: self.input,
            output: self.output,
            cache_read: self.cache_read,
            cache_write_5m: self.cache_write,
            cache_write_1h: 0,
        }
    }
}

/// The engine contract both interfaces drive (FR-IFACE-03).
pub trait AgentLoop {
    fn execute(
        &mut self,
        ctx: &AgentContext,
        req: ExecutionRequest,
    ) -> Result<ExecutionResult, AppError>;
}

/// Drops every UI event: the default for headless runs, where the telemetry
/// port is the output channel.
pub struct NullEmitter;

impl Emitter for NullEmitter {
    fn emit(&mut self, _ev: UiEvent) {}
}

/// Discards log records. Used when no logger is wired.
pub struct NullLogger;

impl LoggerPort for NullLogger {
    fn log(&self, _level: LogLevel, _msg: &str) {}
    fn with_field(&self, _key: &str, _value: &str) -> Box<dyn LoggerPort + Send + Sync> {
        Box::new(NullLogger)
    }
}

/// The orchestrator. Owns its ports outright (`Box<dyn … + Send>`, DQ5): the
/// loop needs `&mut` access to the LLM and the tool registry, and the whole
/// `App` moves onto a worker thread in the TUI.
pub struct App {
    llm: Box<dyn LlmPort + Send>,
    tools: Box<dyn ToolRegistryPort + Send>,
    sessions: Box<dyn SessionStorePort + Send>,
    telemetry: Box<dyn TelemetryPort + Send>,
    /// Rates behind the cost figure the UI shows. Defaults to the built-in
    /// table; the CLI replaces it with one carrying the config's overrides.
    pricing: domain::PriceTable,
    /// Known context-window sizes, used to keep a step's `max_tokens` request
    /// from reserving more of the window than the running transcript leaves
    /// room for. Defaults to the built-in table; the CLI replaces it with one
    /// carrying the config's `[[context_window]]` overrides.
    context_window: domain::WindowTable,
    logger: Box<dyn LoggerPort + Send>,
    emitter: Box<dyn Emitter + Send>,
    cancel: CancelFlag,
    /// Where over-budget tool output is kept in full (FR-READ-07). Optional:
    /// without it, a cut result says to re-run the call instead.
    spill: Option<Box<dyn SpillPort + Send>>,
    /// Compaction settings (`[context]`, FR-CTX-*).
    context_cfg: ContextConfig,
    /// The code index (FR-INDEX-*), when one is running. The engine only
    /// tells it a turn is starting; the tools query it.
    code_index: Option<std::sync::Arc<dyn domain::CodeIndexPort>>,
    /// Token budget of the repo map in the system message; 0 = none
    /// (`index.repo_map_tokens`, FR-INDEX-08).
    repo_map_tokens: u32,
    /// A cheaper model for Tier 3 summaries (`context.compaction_model`,
    /// FR-CTX-08); `None` uses the session's own client.
    compaction_llm: Option<Box<dyn LlmPort + Send>>,
    /// Output budgets per tool, in tokens (FR-READ-06).
    tool_budgets: ToolBudgets,
    /// The client was replaced since the last run: the next request
    /// re-writes the provider's prompt cache (FR-CACHE-08).
    llm_switched: bool,
    /// Runs the request's [`Checks`]; `None` runs none.
    check_runner: Option<Box<dyn CheckRunnerPort + Send>>,
}

/// Per-tool output budgets in tokens (FR-READ-06). A tool gets the entry
/// that names it, else the longest matching prefix (`mcp__`, `lsp__`), else
/// the default; `max_tool_output_chars` stays a hard ceiling over all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolBudgets {
    pub default_tokens: u32,
    pub per_tool: Vec<(String, u32)>,
}

impl Default for ToolBudgets {
    fn default() -> Self {
        let per_tool = [
            ("shell", 6_000),
            ("read", 8_000),
            ("grep", 3_000),
            ("glob", 1_500),
            ("list_dir", 1_500),
            ("outline", 2_000),
            ("symbols", 1_500),
            ("related", 1_500),
            ("lsp__", 2_000),
            ("mcp__", 6_000),
        ]
        .into_iter()
        .map(|(t, n)| (t.to_string(), n))
        .collect();
        Self {
            default_tokens: 6_000,
            per_tool,
        }
    }
}

impl ToolBudgets {
    /// Layer configured entries over the defaults, key by key.
    pub fn with_overrides(mut self, overrides: &[(String, u32)]) -> Self {
        for (tool, tokens) in overrides {
            self.per_tool.retain(|(t, _)| t != tool);
            self.per_tool.push((tool.clone(), *tokens));
        }
        self
    }

    pub fn tokens_for(&self, tool: &str) -> u32 {
        let name = domain::canonical_tool_name(tool);
        self.per_tool
            .iter()
            .filter(|(t, _)| name == *t || (t.ends_with("__") && name.starts_with(t.as_str())))
            .max_by_key(|(t, _)| t.len())
            .map_or(self.default_tokens, |(_, n)| *n)
    }

    /// The character cap for `tool`: its token budget at the code divisor
    /// (≈3.6 chars/token), never above `ceiling` (0 = no ceiling).
    pub fn chars_for(&self, tool: &str, ceiling: usize) -> usize {
        let chars = (f64::from(self.tokens_for(tool)) * 3.6) as usize;
        if ceiling == 0 {
            chars
        } else {
            chars.min(ceiling)
        }
    }
}

impl App {
    pub fn new(
        llm: Box<dyn LlmPort + Send>,
        tools: Box<dyn ToolRegistryPort + Send>,
        sessions: Box<dyn SessionStorePort + Send>,
        telemetry: Box<dyn TelemetryPort + Send>,
        logger: Box<dyn LoggerPort + Send>,
    ) -> Self {
        Self {
            llm,
            tools,
            sessions,
            telemetry,
            pricing: domain::PriceTable::builtin(),
            context_window: domain::WindowTable::builtin(),
            logger,
            emitter: Box::new(NullEmitter),
            cancel: CancelFlag::default(),
            spill: None,
            code_index: None,
            repo_map_tokens: 0,
            context_cfg: ContextConfig::default(),
            compaction_llm: None,
            tool_budgets: ToolBudgets::default(),
            llm_switched: false,
            check_runner: None,
        }
    }

    /// Run the request's [`Checks`] with this runner.
    pub fn set_check_runner(&mut self, runner: Box<dyn CheckRunnerPort + Send>) {
        self.check_runner = Some(runner);
    }

    /// Per-tool output budgets (`[context.tool_budgets]`, FR-READ-06).
    pub fn set_tool_budgets(&mut self, budgets: ToolBudgets) {
        self.tool_budgets = budgets;
    }

    /// Summarise with this client instead of the session's (FR-CTX-08).
    pub fn set_compaction_llm(&mut self, llm: Box<dyn LlmPort + Send>) {
        self.compaction_llm = Some(llm);
    }

    /// Compaction settings (`[context]`).
    pub fn set_context_config(&mut self, cfg: ContextConfig) {
        self.context_cfg = cfg;
    }

    /// Keep the full text of over-budget tool output (FR-READ-07).
    pub fn set_spill(&mut self, spill: Box<dyn SpillPort + Send>) {
        self.spill = Some(spill);
    }

    /// The code index, so each turn starts with a cheap freshness check
    /// for edits made outside zcode (FR-INDEX-04).
    /// `repo_map_tokens` sizes the repository map a new session carries in
    /// its system message (FR-INDEX-08); 0 turns the map off.
    pub fn set_code_index(
        &mut self,
        index: std::sync::Arc<dyn domain::CodeIndexPort>,
        repo_map_tokens: u32,
    ) {
        self.code_index = Some(index);
        self.repo_map_tokens = repo_map_tokens;
    }

    /// Point the loop at a different provider client.
    ///
    /// Only the client is replaced: the tool registry, and with it every MCP
    /// and LSP child process, is left running. Restarting those to change
    /// endpoint would cost seconds and lose their warm state, and none of them
    /// has anything to do with which model is answering.
    ///
    /// The session is untouched too, so the transcript carries across the
    /// switch — which is the point of switching mid-conversation.
    pub fn set_llm(&mut self, llm: Box<dyn LlmPort + Send>) {
        self.llm = llm;
        self.llm_switched = true;
    }

    /// Replace the price table, e.g. with the config's `[[pricing]]`
    /// overrides layered ahead of the built-ins.
    pub fn set_pricing(&mut self, pricing: domain::PriceTable) {
        self.pricing = pricing;
    }

    pub fn with_pricing(mut self, pricing: domain::PriceTable) -> Self {
        self.set_pricing(pricing);
        self
    }

    /// Replace the context-window table, e.g. with the config's
    /// `[[context_window]]` overrides layered ahead of the built-ins.
    pub fn set_context_window(&mut self, context_window: domain::WindowTable) {
        self.context_window = context_window;
    }

    pub fn with_context_window(mut self, context_window: domain::WindowTable) -> Self {
        self.set_context_window(context_window);
        self
    }

    /// Attach a rendering sink (the TUI's channel bridge, or a pretty stdout
    /// printer). Keeps `app` dep-free while letting the interface render.
    pub fn set_emitter(&mut self, emitter: Box<dyn Emitter + Send>) {
        self.emitter = emitter;
    }

    pub fn with_emitter(mut self, emitter: Box<dyn Emitter + Send>) -> Self {
        self.set_emitter(emitter);
        self
    }

    /// Share the flag the CLI's SIGINT handler flips (FR-IFACE-05).
    pub fn set_cancel(&mut self, cancel: CancelFlag) {
        self.tools.set_cancel(cancel.clone());
        self.cancel = cancel;
    }

    pub fn with_cancel(mut self, cancel: CancelFlag) -> Self {
        self.set_cancel(cancel);
        self
    }

    /// The tools the model may see this turn. Anything the mode would refuse
    /// is withheld entirely, so the model is never even tempted to call it
    /// (FR-MODE-01). The filter and the dispatch gate share
    /// `modes::denies`, so the list shown can never disagree with the list
    /// allowed.
    pub fn tool_specs_for(&self, mode: AgentMode) -> Box<[ToolSpec]> {
        let all = self.tools.list();
        if mode == AgentMode::Auto {
            return all;
        }
        all.into_vec()
            .into_iter()
            .filter(|spec| !modes::denies(mode, &spec.name))
            .collect::<Vec<_>>()
            .into_boxed_slice()
    }

    /// What fills `session_id`'s context right now (FR-BUDGET-05).
    pub fn context_breakdown(&self, session_id: &str) -> Result<ContextBreakdown, AppError> {
        let session = self
            .sessions
            .load(session_id)
            .map_err(|e| AppError::Session(e.to_string()))?;
        let est = |m: &LlmMessage| domain::estimate_messages(std::slice::from_ref(m));
        let mut b = ContextBreakdown {
            window: self.context_window.lookup(&session.model),
            tool_schemas: self
                .tool_specs_for(session.mode)
                .iter()
                .map(|t| {
                    domain::estimate_tokens(&t.name)
                        + domain::estimate_tokens(&t.description)
                        + domain::estimate_tokens(&t.params_json)
                })
                .sum(),
            ..ContextBreakdown::default()
        };
        let mut results: Vec<(String, u64)> = Vec::new();
        let messages = &session.messages;
        for (i, m) in messages.iter().enumerate() {
            let n = est(m);
            match (m.role, m.meta.kind) {
                (LlmRole::System, _) => b.system += n,
                (_, domain::MessageKind::Summary) => b.summaries += n,
                (LlmRole::Tool, _) => {
                    b.tool_results += n;
                    let tool = domain::context::call_for(messages, i)
                        .map_or("tool".to_string(), |c| c.name.clone());
                    let what = match &m.meta.subject {
                        Some(domain::Subject::FileRange { path, .. })
                        | Some(domain::Subject::FileWrite { path })
                        | Some(domain::Subject::Listing { path }) => format!("{tool} {path}"),
                        _ => tool,
                    };
                    results.push((format!("{what} (s{})", m.meta.step), n));
                }
                _ => b.conversation += n,
            }
        }
        results.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        results.truncate(5);
        b.largest = results;
        Ok(b)
    }

    /// Enumerate every tool, unfiltered (`zcode tools list`).
    pub fn tool_specs(&self) -> Box<[ToolSpec]> {
        self.tools.list()
    }

    /// Direct access to the session store for the `zcode session …` subcommands.
    pub fn sessions_mut(&mut self) -> &mut (dyn SessionStorePort + Send) {
        self.sessions.as_mut()
    }

    fn open_session(
        &mut self,
        req: &ExecutionRequest,
        ctx: &AgentContext,
    ) -> Result<Session, AppError> {
        let id = match &req.session_id {
            Some(id) => id.clone(),
            None => self
                .sessions
                .create()
                .map_err(|e| AppError::Session(e.to_string()))?,
        };
        let mut session = self
            .sessions
            .load(&id)
            .map_err(|e| AppError::Session(format!("cannot load session {id}: {e}")))?;
        // A resumed session in another mode gets another system prompt and
        // tool list — both at the front of every request, so the provider's
        // prompt cache starts over (FR-CACHE-08). Accepted on purpose:
        // advertising tools the mode refuses would break the gating rule.
        if !session.messages.is_empty() && session.mode != req.mode {
            self.emitter.emit(UiEvent::CacheReset {
                reason: format!("mode changed to {}", req.mode.as_str()),
            });
        }
        // Mode and model are per-run properties recorded on the session
        // (FR-MODE-04, FR-SESSION-07).
        session.mode = req.mode;
        session.model = ctx.model.clone();
        Ok(session)
    }

    /// Persist the transcript without deep-copying it: the history vector is
    /// moved into the session for the write and moved straight back out
    /// (FR-SESSION-06; keeps the 20-step memory ceiling, NFR-PERF-03).
    fn checkpoint(
        &mut self,
        session: &mut Session,
        history: &mut Vec<LlmMessage>,
        steps: u64,
    ) -> Result<(), AppError> {
        session.step_count = steps;
        session.messages = std::mem::take(history).into_boxed_slice();
        let outcome = self.sessions.checkpoint(&session.id, session);
        *history = std::mem::replace(&mut session.messages, Box::new([])).into_vec();
        outcome.map_err(|e| AppError::Session(e.to_string()))
    }

    fn emit_telemetry(
        &mut self,
        kind: &str,
        session: &Session,
        steps: u64,
        extra: Vec<(String, ExtraField)>,
    ) {
        self.telemetry.emit(TelemetryEvent {
            kind: kind.to_string(),
            model: session.model.clone(),
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            steps,
            execution_time_ms: 0,
            session_id: session.id.clone(),
            extra: extra.into_boxed_slice(),
        });
    }

    /// Report and persist a compaction's outcome: archive what was
    /// replaced, tell the UI and telemetry, and note the prompt-cache reset
    /// it causes (FR-CTX-11/13, FR-CACHE-08). A failed compaction is a
    /// warning, never a failed run (FR-CTX-09).
    /// Run one compaction with every collaborator it needs: the spill store,
    /// the registry's argument shrinker, and a summariser on the compaction
    /// model (or the session's model when none is configured). `forced`
    /// ignores the trigger — a provider already refused the prompt.
    fn compact_now(
        &mut self,
        ctx_mgr: &mut ContextManager,
        history: &mut Vec<LlmMessage>,
        session: &Session,
        trigger: Trigger,
        focus: Option<&str>,
    ) -> (Result<Option<CompactionRecord>, String>, Vec<LlmMessage>) {
        let window = self.context_window.lookup(&session.model);
        let mut archived = Vec::new();
        let tools = &self.tools;
        let elide = |name: &str, args: &str| tools.elide_args(name, args);
        let llm: &mut (dyn LlmPort + Send) = match self.compaction_llm.as_mut() {
            Some(l) => l.as_mut(),
            None => self.llm.as_mut(),
        };
        let max_tokens = u64::from(self.context_cfg.summary_max_tokens) * 2;
        let model = session.model.clone();
        let focus = focus.map(str::to_string);
        let mut summarise = move |span: &str| -> Result<(String, LlmFinish), String> {
            let mut prompt = String::from("Summarise this part of the session.\n\n");
            prompt.push_str(span);
            if let Some(f) = &focus {
                prompt.push_str(&format!("\n\nPay special attention to: {f}"));
            }
            let request = LlmRequest {
                messages: Box::new([
                    LlmMessage::system(context::SUMMARY_PROMPT),
                    LlmMessage::user(&prompt),
                ]),
                tools: Box::new([]),
                model: model.clone(),
                max_tokens,
                temperature: 0.0,
                images: Box::new([]),
            };
            let (mut text, mut finish) = (String::new(), None);
            for event in llm.stream(&request) {
                match event.map_err(|e| e.to_string())? {
                    LlmEvent::Delta(t) => text.push_str(&t),
                    LlmEvent::Finish(f) => finish = Some(f),
                    _ => {}
                }
            }
            let finish = finish.unwrap_or(LlmFinish {
                reason: LlmFinishReason::Stop,
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cost_usd: None,
            });
            Ok((text, finish))
        };
        let mut deps = CompactDeps {
            session_id: &session.id,
            spill: self
                .spill
                .as_deref_mut()
                .map(|s| s as &mut (dyn SpillPort + Send)),
            elide_args: &elide,
            archived: &mut archived,
            summarise: Some(&mut summarise),
        };
        let result = match trigger {
            Trigger::Automatic => ctx_mgr.maybe_compact(history, window, &mut deps),
            Trigger::Rejected => ctx_mgr.force_compact(history, window, &mut deps),
            Trigger::Manual => ctx_mgr.compact_fully(history, window, &mut deps),
        };
        (result, archived)
    }

    /// FR-CTX-12: compact a saved session now, all tiers, optionally with a
    /// focus for the summary — `/compact [focus]` and `zcode session
    /// compact`. Emits the same events as automatic compaction, archives
    /// what it replaced, and checkpoints. `Ok(None)`: nothing to compact.
    pub fn compact_session(
        &mut self,
        session_id: &str,
        focus: Option<&str>,
    ) -> Result<Option<CompactionRecord>, AppError> {
        let mut session = self
            .sessions
            .load(session_id)
            .map_err(|e| AppError::Session(format!("cannot load session {session_id}: {e}")))?;
        let mut history: Vec<LlmMessage> =
            std::mem::replace(&mut session.messages, Box::new([])).into_vec();
        let step = context::step_base(&history);
        let mut ctx_mgr = ContextManager::new(ContextConfig {
            enabled: true,
            ..self.context_cfg
        });
        let outcome =
            self.compact_now(&mut ctx_mgr, &mut history, &session, Trigger::Manual, focus);
        let result = match &outcome.0 {
            Ok(record) => Ok(record.clone()),
            Err(e) => Err(AppError::Session(format!("compaction failed: {e}"))),
        };
        let (mut compactions, mut usage) = (0, RunUsage::default());
        self.after_compaction(&mut session, step, outcome, &mut compactions, &mut usage);
        let steps = session.step_count;
        self.checkpoint(&mut session, &mut history, steps)?;
        result
    }

    fn after_compaction(
        &mut self,
        session: &mut Session,
        step: u32,
        outcome: (Result<Option<CompactionRecord>, String>, Vec<LlmMessage>),
        compactions: &mut u32,
        usage: &mut RunUsage,
    ) {
        let step_u64 = u64::from(step);
        let (result, archived) = outcome;
        let record = match result {
            Ok(Some(record)) => record,
            Ok(None) => return,
            Err(problem) => {
                self.emitter.emit(UiEvent::Notice(problem.clone()));
                self.emit_telemetry(
                    "context_compaction_failed",
                    session,
                    step_u64,
                    vec![("reason".into(), ExtraField::Text(problem))],
                );
                return;
            }
        };
        *compactions += 1;
        // The summariser call was billed like any other.
        if let Some(u) = &record.summary_usage {
            usage.input += u.input_tokens;
            usage.output += u.output_tokens;
            usage.cache_read += u.cache_read_tokens;
            usage.cache_write += u.cache_write_tokens;
            self.emit_telemetry(
                "llm_finish",
                session,
                step_u64,
                vec![
                    ("purpose".into(), ExtraField::Text("compaction".into())),
                    (
                        "input_tokens".into(),
                        ExtraField::Number(u.input_tokens as f64),
                    ),
                    (
                        "output_tokens".into(),
                        ExtraField::Number(u.output_tokens as f64),
                    ),
                ],
            );
        }
        if let Some(problem) = &record.summary_error {
            self.emitter.emit(UiEvent::Notice(format!(
                "could not summarise older steps ({problem}); kept the other compactions"
            )));
        }
        session.compactions.push(domain::CompactionEntry {
            step,
            tier: record.tier,
            tokens_before: record.tokens_before,
            tokens_after: record.tokens_after,
            archived: u32::try_from(archived.len()).unwrap_or(u32::MAX),
        });
        if let Err(e) = self.sessions.archive(&session.id, &archived) {
            self.logger.log(
                LogLevel::Warn,
                &format!("could not archive compacted messages: {e}"),
            );
        }
        self.emitter.emit(UiEvent::Compacted {
            tier: record.tier,
            tokens_before: record.tokens_before,
            tokens_after: record.tokens_after,
        });
        self.emitter.emit(UiEvent::CacheReset {
            reason: "compaction".into(),
        });
        self.emit_telemetry(
            "context_compacted",
            session,
            step_u64,
            vec![
                ("tier".into(), ExtraField::Number(f64::from(record.tier))),
                (
                    "tokens_before".into(),
                    ExtraField::Number(record.tokens_before as f64),
                ),
                (
                    "tokens_after".into(),
                    ExtraField::Number(record.tokens_after as f64),
                ),
                (
                    "superseded".into(),
                    ExtraField::Number(record.superseded as f64),
                ),
                ("elided".into(), ExtraField::Number(record.elided as f64)),
                ("emergency".into(), ExtraField::Bool(record.emergency)),
                (
                    "archived_messages".into(),
                    ExtraField::Number(archived.len() as f64),
                ),
            ],
        );
        self.emit_telemetry(
            "cache_reset",
            session,
            step_u64,
            vec![("reason".into(), ExtraField::Text("compaction".into()))],
        );
    }

    /// Flush the run report and hand back the result. Called on the happy
    /// path *and* on abort, so a killed run still leaves telemetry behind.
    #[allow(clippy::too_many_arguments)]
    fn finish_run(
        &mut self,
        session: &Session,
        steps: u64,
        reason: LlmFinishReason,
        truncated: bool,
        stop_cause: Option<&'static str>,
        totals: RunUsage,
        reported_cost_usd: Option<f64>,
        started: Instant,
        peak_context_tokens: u64,
    ) {
        let window = self.context_window.lookup(&session.model);
        let elapsed_ms = started.elapsed().as_millis() as u64;
        // What the provider charged beats what the table guesses: it covers
        // models the table has never seen, which is the case that otherwise
        // reports `n/a` while real money is being spent.
        let cost = match reported_cost_usd {
            Some(reported) => domain::Cost::from_reported_usd(reported),
            None => self
                .pricing
                .estimate_usage(&session.model, &totals.token_usage()),
        };
        self.telemetry.emit(TelemetryEvent {
            kind: "finish".into(),
            model: session.model.clone(),
            input_tokens: totals.input,
            output_tokens: totals.output,
            cache_read_tokens: totals.cache_read,
            cache_write_tokens: totals.cache_write,
            steps,
            execution_time_ms: elapsed_ms,
            session_id: session.id.clone(),
            extra: Box::new([
                ("reason".into(), ExtraField::Text(reason_str(reason).into())),
                ("truncated".into(), ExtraField::Bool(truncated)),
                // Distinguishes *why* the run stopped early: `truncated` alone
                // cannot tell a consumer whether a turn cap, the model's own
                // token budget, a request timeout, or a user cancellation was
                // responsible, and those need different, honest messages
                // (opencode's translation used to report all four as "stopped
                // at the turn or token cap", which is simply wrong for a
                // timeout or a cancellation).
                (
                    "stop_cause".into(),
                    match stop_cause {
                        Some(cause) => ExtraField::Text(cause.into()),
                        None => ExtraField::Null,
                    },
                ),
                (
                    "mode".into(),
                    ExtraField::Text(session.mode.as_str().into()),
                ),
                (
                    "cost_usd".into(),
                    match cost.priced {
                        true => ExtraField::Number(cost.total_usd()),
                        false => ExtraField::Null,
                    },
                ),
                // FR-CACHE-04: the share of the prompt served from cache. The
                // engine computes it because only it knows whether this
                // provider counts cached tokens inside `input_tokens`.
                (
                    "cache_hit_ratio".into(),
                    match totals.cache_hit_ratio(self.pricing.cache_within_input(&session.model)) {
                        Some(r) => ExtraField::Number(r),
                        None => ExtraField::Null,
                    },
                ),
                // FR-BUDGET-04 / PRD M7: how full the context got.
                (
                    "peak_context_tokens".into(),
                    ExtraField::Number(peak_context_tokens as f64),
                ),
                (
                    "context_window".into(),
                    match window {
                        Some(w) => ExtraField::Number(w as f64),
                        None => ExtraField::Null,
                    },
                ),
            ]),
        });
        let totals = TelemetryTotals {
            model: session.model.clone(),
            input_tokens: totals.input,
            output_tokens: totals.output,
            cache_read_tokens: totals.cache_read,
            cache_write_tokens: totals.cache_write,
            steps,
            execution_time_ms: elapsed_ms,
            session_id: session.id.clone(),
            finish_reason: reason_str(reason).into(),
            truncated,
            cost_usd: cost.priced.then(|| cost.total_usd()),
        };
        if let Err(e) = self.telemetry.flush_report(&session.id, totals) {
            self.logger
                .log(LogLevel::Warn, &format!("could not write report: {e}"));
        }
    }
}

/// Why a compaction runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trigger {
    /// The transcript crossed `compact_at` (FR-CTX-01).
    Automatic,
    /// The provider refused the prompt as too long (FR-CTX-10).
    Rejected,
    /// Someone asked (FR-CTX-12).
    Manual,
}

/// The system message: the mode's policy, then the repo map if there is one.
fn system_text(mode: domain::AgentMode, repo_map: Option<&str>) -> String {
    match repo_map {
        Some(map) if !map.is_empty() => {
            format!("{}\n\n# Repository map\n{map}", modes::system_prompt(mode))
        }
        _ => modes::system_prompt(mode).to_string(),
    }
}

impl AgentLoop for App {
    fn execute(
        &mut self,
        ctx: &AgentContext,
        req: ExecutionRequest,
    ) -> Result<ExecutionResult, AppError> {
        let started = Instant::now();
        if let Some(index) = &self.code_index {
            index.notify_turn_start();
        }
        let mut session = self.open_session(&req, ctx)?;
        // FR-CACHE-03: cache routing is per session.
        self.llm.set_session(&session.id);
        if std::mem::take(&mut self.llm_switched) && !session.messages.is_empty() {
            self.emitter.emit(UiEvent::CacheReset {
                reason: "provider or model switched".into(),
            });
        }
        let mut history: Vec<LlmMessage> =
            std::mem::replace(&mut session.messages, Box::new([])).into_vec();

        // The system prompt encodes the mode policy (FR-MODE-03). A resumed
        // session gets its prompt rewritten so a mode switch takes effect.
        // FR-INDEX-08, CE-DQ22: the repo map is decided once per session and
        // frozen — `Some("")` records "decided: none" — so the system
        // message, the head of every cached prefix, never changes under a
        // resumed session.
        if session.repo_map.is_none() {
            if let Some(index) = &self.code_index {
                match index.repo_map(&req.prompt, self.repo_map_tokens) {
                    Ok(map) => session.repo_map = Some(map),
                    Err(e) => self
                        .logger
                        .log(LogLevel::Warn, &format!("repo map skipped: {e}")),
                }
            }
        }
        let system = LlmMessage::system(&system_text(req.mode, session.repo_map.as_deref()));
        match history.first_mut() {
            Some(first) if first.role == LlmRole::System => *first = system,
            _ => history.insert(0, system),
        }
        history.push(LlmMessage::user(&req.prompt));

        let specs = self.tool_specs_for(req.mode);
        let mut steps: u64 = 0;
        let mut usage = RunUsage::default();
        // Summed across the turn's calls, when the provider reports it. `None`
        // means no call reported one, so the local price table is the only
        // estimate available.
        let mut reported_cost_usd: Option<f64> = None;
        // Live-context accounting (FR-BUDGET-02/03, CE-DQ10): anchored on the
        // provider's last reported prompt size, with only the messages added
        // since then estimated — and that estimate corrected by what the
        // provider's reports have taught the calibrator.
        let cache_within_input = self.pricing.cache_within_input(&session.model);
        let mut ctx_mgr = ContextManager::new(self.context_cfg);
        let mut peak_context_tokens: u64 = 0;
        let mut compactions: u32 = 0;
        // Step numbers continue across runs of a session (stubs cite them).
        let step_base = context::step_base(&history);
        // FR-CTX-10: one reactive compact-and-retry per step, at most.
        let mut reactive_retry_used = false;
        let mut final_text = String::new();
        let finish_reason;
        let mut truncated = false;
        // Why the run stopped early, for a consumer that needs the real cause
        // rather than a guess (see `finish_run`). `None` until one of the
        // early-exit or cap branches below sets it.
        let mut stop_cause: Option<&'static str> = None;
        // Images ride along with the first turn only; re-sending them every
        // turn would re-bill the vision tokens (FR-MODEL-08).
        let mut pending_images = req.images.clone();
        let mut repeats = RepeatTracker::default();
        // Completion checks that failed and went back to the model.
        let mut finish_check_failures: u32 = 0;

        loop {
            if self.cancel.triggered() {
                self.checkpoint(&mut session, &mut history, steps)?;
                self.finish_run(
                    &session,
                    steps,
                    LlmFinishReason::Stop,
                    true,
                    Some("cancelled"),
                    usage,
                    reported_cost_usd,
                    started,
                    peak_context_tokens,
                );
                return Err(AppError::Interrupted);
            }
            if let Some(limit) = req.timeout_ms {
                if started.elapsed().as_millis() as u64 >= limit {
                    self.checkpoint(&mut session, &mut history, steps)?;
                    self.finish_run(
                        &session,
                        steps,
                        LlmFinishReason::Length,
                        true,
                        Some("timeout"),
                        usage,
                        reported_cost_usd,
                        started,
                        peak_context_tokens,
                    );
                    return Err(AppError::Timeout(limit));
                }
            }
            if steps >= req.max_turns {
                // FR-LOOP-02: the turn cap stops the loop and says so.
                truncated = true;
                stop_cause = Some("turn_cap");
                finish_reason = LlmFinishReason::Length;
                break;
            }

            self.emitter.emit(UiEvent::LoopStart {
                step: steps + 1,
                max_turns: req.max_turns,
            });
            self.emit_telemetry(
                "loop_start",
                &session,
                steps + 1,
                vec![("mode".into(), ExtraField::Text(req.mode.as_str().into()))],
            );

            // `max_tokens` is a reservation, not a target: a provider must fit
            // prompt + max_tokens inside the model's context window before it
            // will even accept the request. A value sized for a different
            // model (or for step one of a long-running session, sent
            // unchanged on step forty once the transcript has grown) can
            // reserve more than a smaller window has room for and turn an
            // ordinary tool result into a 400. Known models get their request
            // clamped to what is actually left; an unknown model is sent
            // exactly what was configured, as before.
            // FR-CTX-01: keep the transcript bounded before it is sent.
            let outcome = self.compact_now(
                &mut ctx_mgr,
                &mut history,
                &session,
                Trigger::Automatic,
                None,
            );
            self.after_compaction(
                &mut session,
                step_base + steps as u32 + 1,
                outcome,
                &mut compactions,
                &mut usage,
            );

            let estimated_prompt_tokens = ctx_mgr.live_tokens(&history);
            peak_context_tokens = peak_context_tokens.max(estimated_prompt_tokens);
            let max_tokens =
                self.context_window
                    .clamp(&session.model, req.max_tokens, estimated_prompt_tokens);
            let sent_len = history.len();

            let llm_request = LlmRequest {
                messages: history.clone().into_boxed_slice(),
                tools: specs.clone(),
                model: session.model.clone(),
                max_tokens,
                temperature: req.temperature,
                images: std::mem::replace(&mut pending_images, Box::new([])),
            };

            let mut assistant = LlmMessage::assistant("");
            let mut tool_calls: Vec<LlmToolCall> = Vec::new();
            let mut finish: Option<LlmFinish> = None;

            let mut stream_error: Option<String> = None;
            for event in self.llm.stream(&llm_request) {
                let event = match event {
                    Ok(e) => e,
                    Err(e) => {
                        stream_error = Some(e.to_string());
                        break;
                    }
                };
                match event {
                    LlmEvent::Delta(text) => {
                        assistant.append_content(&text);
                        self.emitter.emit(UiEvent::Delta(text.clone()));
                        self.emit_telemetry(
                            "llm_delta",
                            &session,
                            steps + 1,
                            vec![("text".into(), ExtraField::Text(text))],
                        );
                    }
                    LlmEvent::ToolCallStart { id, name } => {
                        self.emitter.emit(UiEvent::ToolCallStart {
                            id: id.clone(),
                            name: name.clone(),
                        });
                        tool_calls.push(LlmToolCall {
                            id,
                            name,
                            arguments: String::new(),
                        });
                    }
                    LlmEvent::ToolCallArgs { id, arguments } => {
                        self.emitter.emit(UiEvent::ToolCallArgs {
                            id: id.clone(),
                            arguments: arguments.clone(),
                        });
                        match tool_calls.iter_mut().find(|c| c.id == id) {
                            Some(call) => call.arguments.push_str(&arguments),
                            // Arguments before a start event: keep them rather
                            // than dropping the call on the floor.
                            None => tool_calls.push(LlmToolCall {
                                id,
                                name: String::new(),
                                arguments,
                            }),
                        }
                    }
                    LlmEvent::Retry(notice) => {
                        // A rate-limited turn must look rate-limited rather
                        // than hung; the client has already waited by now.
                        //
                        // Reported through the emitter and telemetry only, not
                        // the logger: in the TUI the log stream is rendered
                        // into the same pane, so logging here would print every
                        // retry twice.
                        self.emit_telemetry(
                            "llm_retry",
                            &session,
                            steps + 1,
                            vec![
                                ("attempt".into(), ExtraField::Number(notice.attempt as f64)),
                                (
                                    "max_attempts".into(),
                                    ExtraField::Number(notice.max_attempts as f64),
                                ),
                                (
                                    "delay_ms".into(),
                                    ExtraField::Number(notice.delay_ms as f64),
                                ),
                                (
                                    "status".into(),
                                    match notice.status {
                                        Some(code) => ExtraField::Number(code as f64),
                                        None => ExtraField::Null,
                                    },
                                ),
                                ("reason".into(), ExtraField::Text(notice.reason.clone())),
                            ],
                        );
                        self.emitter.emit(UiEvent::Retry(notice));
                    }
                    LlmEvent::LearnedContextWindow { model, tokens } => {
                        // The provider itself just corrected zcode: it refused
                        // `max_tokens` as too large for `model`'s real window,
                        // the client parsed the true figure out of that
                        // rejection and already retried with a corrected
                        // request. Recorded here so every remaining step of
                        // *this* run clamps against it too — the client's own
                        // copy only protects the calls it makes directly, and
                        // this session may have many steps left.
                        self.context_window.learn(&model, tokens);
                        self.emit_telemetry(
                            "context_window_learned",
                            &session,
                            steps + 1,
                            vec![
                                ("model".into(), ExtraField::Text(model.clone())),
                                ("tokens".into(), ExtraField::Number(tokens as f64)),
                            ],
                        );
                        self.emitter.emit(UiEvent::Notice(format!(
                            "learned {model}'s real context window ({tokens} tokens) from the \
                             provider and corrected the request"
                        )));
                    }
                    LlmEvent::Finish(f) => {
                        finish = Some(f);
                        break;
                    }
                }
            }

            if let Some(error) = stream_error {
                // FR-CTX-10: the provider refused the prompt for its size before
                // producing anything. Learn the real window if it named one,
                // compact to fit, and retry this step once.
                let nothing_yet = assistant.content.is_empty() && tool_calls.is_empty();
                if nothing_yet
                    && !reactive_retry_used
                    && self.context_cfg.reactive
                    && context::is_context_length_error(&error)
                {
                    reactive_retry_used = true;
                    if let Some(tokens) = domain::parse_window_from_error(&error) {
                        self.context_window.learn(&session.model, tokens);
                    }
                    let outcome = self.compact_now(
                        &mut ctx_mgr,
                        &mut history,
                        &session,
                        Trigger::Rejected,
                        None,
                    );
                    let changed = matches!(outcome.0, Ok(Some(_)));
                    self.after_compaction(
                        &mut session,
                        step_base + steps as u32 + 1,
                        outcome,
                        &mut compactions,
                        &mut usage,
                    );
                    if changed {
                        self.emitter.emit(UiEvent::Notice(
                            "the provider refused the prompt as too long — compacted the \
                             conversation and retrying this step"
                                .into(),
                        ));
                        continue;
                    }
                }
                return Err(AppError::Llm(error));
            }
            reactive_retry_used = false;

            steps += 1;
            let finish = finish.unwrap_or(LlmFinish {
                reason: if tool_calls.is_empty() {
                    LlmFinishReason::Stop
                } else {
                    LlmFinishReason::ToolUse
                },
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cost_usd: None,
            });

            // Provider-reported usage is authoritative; the heuristic is only
            // a fallback for providers that omit it (DQ2).
            usage.input += if finish.input_tokens > 0 {
                finish.input_tokens
            } else {
                estimated_prompt_tokens
            };
            ctx_mgr.observe(
                domain::prompt_size(&finish, cache_within_input),
                &history[..sent_len.min(history.len())],
            );
            usage.output += if finish.output_tokens > 0 {
                finish.output_tokens
            } else {
                domain::tokens::estimate_tokens(&assistant.content)
            };
            usage.cache_read += finish.cache_read_tokens;
            usage.cache_write += finish.cache_write_tokens;
            if let Some(step_cost) = finish.cost_usd {
                reported_cost_usd = Some(reported_cost_usd.unwrap_or(0.0) + step_cost);
            }

            // Report usage after *every* call, not only the one that ends the
            // turn. A tool-using turn can run for minutes across many steps,
            // and each one has already been billed — showing `0 in / 0 out`
            // until it finishes tells the user nothing about a cost they are
            // already incurring.
            self.emitter.emit(UiEvent::Context {
                live_tokens: ctx_mgr.live_tokens(&history),
                window: self.context_window.lookup(&session.model),
            });
            self.emitter.emit(UiEvent::Usage(LlmFinish {
                reason: finish.reason,
                input_tokens: usage.input,
                output_tokens: usage.output,
                cache_read_tokens: usage.cache_read,
                cache_write_tokens: usage.cache_write,
                cost_usd: reported_cost_usd,
            }));

            let step_no = step_base + u32::try_from(steps).unwrap_or(u32::MAX);
            assistant.meta.step = step_no;

            // Some providers report `Stop` while still emitting tool calls;
            // trust the calls over the label.
            let wants_tools = !tool_calls.is_empty();
            assistant.tool_calls = tool_calls.clone().into_boxed_slice();
            history.push(assistant.clone());

            if !wants_tools {
                // `[checks] on_finish`: the run ends only once the check
                // passes, or once its failures have gone back often enough.
                // A reply cut off by the token cap is not a claim of being
                // done, so it is not checked.
                let ran = match (
                    req.checks.on_finish.as_deref(),
                    self.check_runner.as_mut(),
                    finish.reason == LlmFinishReason::Length,
                ) {
                    (Some(command), Some(runner), false) => {
                        let check_started = std::time::Instant::now();
                        let outcome = runner.run(command);
                        Some((command, outcome, check_started.elapsed()))
                    }
                    _ => None,
                };
                if let Some((command, outcome, took)) = ran {
                    let retry =
                        !outcome.passed && finish_check_failures < req.checks.finish_attempts;
                    self.emit_telemetry(
                        "finish_check",
                        &session,
                        steps,
                        vec![
                            ("command".into(), ExtraField::Text(command.to_string())),
                            ("passed".into(), ExtraField::Bool(outcome.passed)),
                            (
                                "duration_ms".into(),
                                ExtraField::Number(took.as_millis() as f64),
                            ),
                            ("output".into(), ExtraField::Text(outcome.output.clone())),
                        ],
                    );
                    if outcome.passed {
                        self.emitter.emit(UiEvent::Notice(format!(
                            "completion check passed: `{command}`"
                        )));
                    } else if retry {
                        finish_check_failures += 1;
                        self.emitter.emit(UiEvent::Notice(format!(
                            "completion check failed ({finish_check_failures} of {}): `{command}`; \
                             its output goes back to the model",
                            req.checks.finish_attempts
                        )));
                        let mut note = LlmMessage::user(&finish_check_message(
                            command,
                            &outcome,
                            finish_check_failures,
                            req.checks.finish_attempts,
                        ));
                        note.meta.step = step_no;
                        note.meta.tokens_est =
                            u32::try_from(domain::estimate_tokens(&note.content))
                                .unwrap_or(u32::MAX);
                        history.push(note);
                        self.checkpoint(&mut session, &mut history, steps)?;
                        continue;
                    } else {
                        self.emitter.emit(UiEvent::Notice(format!(
                            "completion check still failing after {} attempts: `{command}`",
                            req.checks.finish_attempts
                        )));
                        stop_cause = Some("check_failed");
                    }
                }
                // Only a turn that ends the run decides the reported reason;
                // a tool round is never the final word.
                finish_reason = finish.reason;
                final_text = assistant.content;
                if finish.reason == LlmFinishReason::Length {
                    truncated = true;
                    stop_cause = Some("token_cap");
                }
                self.emitter.emit(UiEvent::Finish(finish));
                self.checkpoint(&mut session, &mut history, steps)?;
                break;
            }

            let mut loop_guard_stop = false;
            // Whether a call of this step changed a file (`[checks] after_edit`).
            let mut step_wrote = false;
            for call in &tool_calls {
                // FR-MODE-01: refuse tools the mode does not grant. The check
                // is by canonical name, so no alias slips past, and it uses
                // the same predicate as the spec filter above.
                if modes::denies(req.mode, &call.name) {
                    let message = format!(
                        "tool `{}` denied: {}",
                        call.name,
                        modes::denial_reason(req.mode)
                    );
                    self.emitter.emit(UiEvent::Error(message.clone()));
                    self.emit_telemetry(
                        "tool_denied",
                        &session,
                        steps,
                        vec![
                            ("tool".into(), ExtraField::Text(call.name.clone())),
                            ("tool_call_id".into(), ExtraField::Text(call.id.clone())),
                            (
                                "reason".into(),
                                ExtraField::Text(format!("{}_mode", req.mode.as_str())),
                            ),
                        ],
                    );
                    self.checkpoint(&mut session, &mut history, steps)?;
                    self.finish_run(
                        &session,
                        steps,
                        LlmFinishReason::Stop,
                        false,
                        None,
                        usage,
                        reported_cost_usd,
                        started,
                        peak_context_tokens,
                    );
                    return Err(AppError::Tool(message));
                }

                self.emit_telemetry(
                    "tool_call",
                    &session,
                    steps,
                    vec![
                        ("tool".into(), ExtraField::Text(call.name.clone())),
                        ("tool_call_id".into(), ExtraField::Text(call.id.clone())),
                        ("arguments".into(), ExtraField::Text(call.arguments.clone())),
                        (
                            "class".into(),
                            match self.tools.classify_call(&call.name, &call.arguments) {
                                Some(c) => ExtraField::Text(c.into()),
                                None => ExtraField::Null,
                            },
                        ),
                    ],
                );

                let call_started = std::time::Instant::now();
                let outcome = self.tools.call(&call.name, &call.arguments);
                let elapsed_ms = call_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                let (content, error, subject) = match outcome {
                    Ok(result) => (result.content, result.error, result.subject),
                    // A registry-level failure is reported to the model as a
                    // tool error so the loop can continue (NFR-REL-01).
                    Err(e) => (String::new(), Some(e.to_string()), None),
                };
                let payload = match &error {
                    Some(message) => format!("error: {message}"),
                    None => content.clone(),
                };
                // FR-LOOP-04: cap the result *before* it enters the history so
                // the transcript can never balloon past the configured budget.
                // What is cut is spilled first, so it stays reachable
                // (FR-READ-07); a spill failure costs only that pointer.
                let budget = self
                    .tool_budgets
                    .chars_for(&call.name, req.max_tool_output_chars);
                let over_budget = payload.chars().count() > budget;
                let spill_path = match (&mut self.spill, over_budget) {
                    (Some(store), true) => match store.spill(&session.id, &call.id, &payload) {
                        Ok(path) => Some(path),
                        Err(e) => {
                            self.logger
                                .log(LogLevel::Warn, &format!("could not spill tool output: {e}"));
                            None
                        }
                    },
                    _ => None,
                };
                let (payload, was_truncated) =
                    shape_tool_output(payload, budget, spill_path.as_deref());
                let payload = match req.loop_guard {
                    None => payload,
                    Some(guard) => {
                        // A call about a file (a read, a write, a search) is
                        // never a near repeat: reading `a.go` then `b.go` is
                        // not a loop.
                        let (run, near) = repeats.observe_near(
                            &format!("{}\u{0}{}", call.name, call.arguments),
                            &payload,
                            guard.near_repeats && subject.is_none(),
                        );
                        let stopping = guard.stop_after > 0 && run >= guard.stop_after;
                        if run >= guard.warn_after.max(1) || stopping {
                            loop_guard_stop |= stopping;
                            self.emitter.emit(UiEvent::Notice(format!(
                                "loop guard: `{}` returned the same result {run} times in a row{}",
                                call.name,
                                if stopping { "; stopping the run" } else { "" }
                            )));
                            self.emit_telemetry(
                                "loop_guard",
                                &session,
                                steps,
                                vec![
                                    ("tool".into(), ExtraField::Text(call.name.clone())),
                                    ("repeats".into(), ExtraField::Number(f64::from(run))),
                                    ("stopping".into(), ExtraField::Bool(stopping)),
                                ],
                            );
                            let note = if near {
                                near_repeat_note(run, stopping)
                            } else {
                                loop_guard_note(run, stopping)
                            };
                            format!("{payload}{note}")
                        } else {
                            payload
                        }
                    }
                };
                let payload_tokens = domain::estimate_tokens(&payload);
                let category = domain::tool_category_for_call(&call.name, &call.arguments);

                self.emitter.emit(UiEvent::ToolResult {
                    tool_call_id: call.id.clone(),
                    name: call.name.clone(),
                    content: payload.clone(),
                    error: error.clone(),
                    elapsed_ms,
                });
                self.emit_telemetry(
                    "tool_result",
                    &session,
                    steps,
                    vec![
                        ("tool".into(), ExtraField::Text(call.name.clone())),
                        ("tool_call_id".into(), ExtraField::Text(call.id.clone())),
                        (
                            "error".into(),
                            match &error {
                                Some(message) => ExtraField::Text(message.clone()),
                                None => ExtraField::Null,
                            },
                        ),
                        ("truncated".into(), ExtraField::Bool(was_truncated)),
                        ("duration_ms".into(), ExtraField::Number(elapsed_ms as f64)),
                        // FR-BUDGET-01: what this result costs in context.
                        (
                            "tokens_est".into(),
                            ExtraField::Number(payload_tokens as f64),
                        ),
                        ("chars".into(), ExtraField::Number(payload.len() as f64)),
                        ("category".into(), ExtraField::Text(category.into())),
                        ("spilled".into(), ExtraField::Bool(spill_path.is_some())),
                        ("output".into(), ExtraField::Text(payload.clone())),
                    ],
                );

                step_wrote |= error.is_none()
                    && matches!(
                        subject,
                        Some(
                            domain::Subject::FileWrite { .. } | domain::Subject::FileWrites { .. }
                        )
                    );
                let mut message = LlmMessage::tool_result_message(LlmToolResult {
                    tool_call_id: call.id.clone(),
                    content: payload,
                });
                message.meta = MessageMeta {
                    step: step_no,
                    subject,
                    tokens_est: u32::try_from(payload_tokens).unwrap_or(u32::MAX),
                    spill: spill_path,
                    ..MessageMeta::default()
                };
                history.push(message);
            }

            // `[checks] after_edit`: one run per step that changed files, its
            // result appended to the step's last tool result.
            let ran = match (
                step_wrote,
                req.checks.after_edit.as_deref(),
                self.check_runner.as_mut(),
            ) {
                (true, Some(command), Some(runner)) => {
                    let check_started = std::time::Instant::now();
                    let outcome = runner.run(command);
                    Some((command, outcome, check_started.elapsed()))
                }
                _ => None,
            };
            if let Some((command, outcome, took)) = ran {
                self.emit_telemetry(
                    "after_edit_check",
                    &session,
                    steps,
                    vec![
                        ("command".into(), ExtraField::Text(command.to_string())),
                        ("passed".into(), ExtraField::Bool(outcome.passed)),
                        (
                            "duration_ms".into(),
                            ExtraField::Number(took.as_millis() as f64),
                        ),
                    ],
                );
                if !outcome.passed {
                    self.emitter.emit(UiEvent::Notice(format!(
                        "after-edit check failed: `{command}`"
                    )));
                }
                if let Some(last) = history.last_mut() {
                    if let Some(result) = last.tool_result.as_mut() {
                        result.content.push_str(&after_edit_note(command, &outcome));
                        last.meta.tokens_est =
                            u32::try_from(domain::estimate_tokens(&result.content))
                                .unwrap_or(u32::MAX);
                    }
                }
            }

            // FR-SESSION-06: a crash after this point resumes from here.
            self.checkpoint(&mut session, &mut history, steps)?;

            // Every call of the step has its result by now, so the transcript
            // stays well formed for a resume.
            if loop_guard_stop {
                truncated = true;
                stop_cause = Some("loop_guard");
                finish_reason = LlmFinishReason::Length;
                break;
            }
        }

        if truncated && final_text.is_empty() {
            self.checkpoint(&mut session, &mut history, steps)?;
        }

        self.emitter.emit(UiEvent::LoopEnd {
            steps,
            finish_reason,
            truncated,
        });
        self.finish_run(
            &session,
            steps,
            finish_reason,
            truncated,
            stop_cause,
            usage,
            reported_cost_usd,
            started,
            peak_context_tokens,
        );

        let cost = match reported_cost_usd {
            Some(reported) => domain::Cost::from_reported_usd(reported),
            None => self
                .pricing
                .estimate_usage(&session.model, &usage.token_usage()),
        };
        Ok(ExecutionResult {
            session_id: session.id,
            final_text,
            steps,
            finish_reason,
            truncated,
            input_tokens: usage.input,
            output_tokens: usage.output,
            cache_read_tokens: usage.cache_read,
            cache_write_tokens: usage.cache_write,
            cost,
            peak_context_tokens,
            compactions,
            prompt_tokens: usage.prompt_tokens(cache_within_input),
            cache_saving_usd: self
                .pricing
                .cache_saving_usd(&session.model, usage.cache_read),
        })
    }
}

fn reason_str(reason: LlmFinishReason) -> &'static str {
    match reason {
        LlmFinishReason::Stop => "stop",
        LlmFinishReason::ToolUse => "tool_use",
        LlmFinishReason::Length => "length",
    }
}

/// Cap a tool result at `max_chars` characters, keeping the head **and** the
/// tail (FR-READ-05), and say whether anything was dropped (FR-LOOP-04).
pub fn truncate_tool_output(content: String, max_chars: usize) -> (String, bool) {
    shape_tool_output(content, max_chars, None)
}

/// Byte offset of the `n`th character (or the end).
fn char_offset(s: &str, n: usize) -> usize {
    s.char_indices().nth(n).map_or(s.len(), |(i, _)| i)
}

/// Cap `content` at `max_chars` characters: the first 40% and the last 60%
/// of the budget, joined by a marker saying what was omitted and — when the
/// full text was spilled — where it is (FR-READ-05/07).
///
/// v0.6 kept only the head. Compiler errors and test summaries come at the
/// *end* of long output, so the part the model needed was the part cut, and
/// it re-ran the command to see it. Cuts snap to a nearby line break so no
/// line is split mid-way.
pub fn shape_tool_output(
    content: String,
    max_chars: usize,
    spill_path: Option<&str>,
) -> (String, bool) {
    let total = content.chars().count();
    if max_chars == 0 || total <= max_chars {
        return (content, false);
    }
    const SNAP: usize = 200;
    let head_chars = max_chars * 2 / 5;
    let tail_chars = max_chars - head_chars;
    let mut head_end = char_offset(&content, head_chars);
    if let Some(nl) = content[..head_end].rfind('\n') {
        if head_end - nl <= SNAP {
            head_end = nl + 1;
        }
    }
    let mut tail_start = char_offset(&content, total - tail_chars);
    if let Some(nl) = content[tail_start..].find('\n') {
        if nl < SNAP {
            tail_start += nl + 1;
        }
    }
    let tail_start = tail_start.max(head_end);
    let omitted = &content[head_end..tail_start];
    let where_ = match spill_path {
        Some(p) => format!("; full output: {p} — grep or read it for the rest"),
        None => "; re-run the call to see it".to_string(),
    };
    let marker = format!(
        "…[omitted {} lines / {} chars{where_}]…\n",
        omitted.matches('\n').count(),
        omitted.chars().count()
    );
    let mut out = String::with_capacity(head_end + marker.len() + content.len() - tail_start + 1);
    out.push_str(&content[..head_end]);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&marker);
    out.push_str(&content[tail_start..]);
    (out, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use domain::{BoxError, LlmResponse, ToolResult, ToolSpec};

    /// Replays a canned script of events, one `Vec` per turn.
    struct FakeLlm {
        turns: Vec<Vec<LlmEvent>>,
        calls: usize,
        seen_tools: Arc<Mutex<Vec<Vec<String>>>>,
        seen_max_tokens: Arc<Mutex<Vec<u64>>>,
    }

    impl FakeLlm {
        fn new(turns: Vec<Vec<LlmEvent>>) -> Self {
            Self {
                turns,
                calls: 0,
                seen_tools: Arc::new(Mutex::new(Vec::new())),
                seen_max_tokens: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl LlmPort for FakeLlm {
        fn send(&mut self, _req: &LlmRequest) -> Result<LlmResponse, BoxError> {
            unimplemented!("the loop only streams")
        }

        fn stream(
            &mut self,
            req: &LlmRequest,
        ) -> Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send> {
            self.seen_tools
                .lock()
                .unwrap()
                .push(req.tools.iter().map(|t| t.name.clone()).collect());
            self.seen_max_tokens.lock().unwrap().push(req.max_tokens);
            // Past the script, keep answering with a plain stop so cap tests
            // terminate on the cap rather than on running out of script.
            let events = self
                .turns
                .get(self.calls)
                .cloned()
                .unwrap_or_else(|| vec![LlmEvent::Finish(finish(LlmFinishReason::Stop))]);
            self.calls += 1;
            Box::new(events.into_iter().map(Ok))
        }
    }

    fn finish(reason: LlmFinishReason) -> LlmFinish {
        LlmFinish {
            reason,
            input_tokens: 10,
            output_tokens: 5,
            cache_read_tokens: 1,
            cache_write_tokens: 0,
            cost_usd: None,
        }
    }

    fn tool_use_turn(id: &str, name: &str, args: &str) -> Vec<LlmEvent> {
        vec![
            LlmEvent::ToolCallStart {
                id: id.into(),
                name: name.into(),
            },
            LlmEvent::ToolCallArgs {
                id: id.into(),
                arguments: args.into(),
            },
            LlmEvent::Finish(finish(LlmFinishReason::ToolUse)),
        ]
    }

    #[derive(Clone, Default)]
    struct RecordedCalls(Arc<Mutex<Vec<(String, String)>>>);

    struct FakeTools {
        calls: RecordedCalls,
        response: String,
        subject: Option<domain::Subject>,
    }

    impl ToolRegistryPort for FakeTools {
        fn list(&self) -> Box<[ToolSpec]> {
            ["read", "write", "str_replace_editor", "shell", "lsp__hover"]
                .iter()
                .map(|name| ToolSpec {
                    name: (*name).into(),
                    description: String::new(),
                    params_json: "{}".into(),
                })
                .collect()
        }
        fn call(&mut self, name: &str, args_json: &str) -> Result<ToolResult, BoxError> {
            self.calls
                .0
                .lock()
                .unwrap()
                .push((name.to_string(), args_json.to_string()));
            let mut result = ToolResult::ok(&self.response);
            result.subject = self.subject.clone();
            Ok(result)
        }
        fn is_native(&self, name: &str) -> bool {
            !name.starts_with("mcp__") && !name.starts_with("lsp__")
        }
    }

    #[derive(Clone, Default)]
    struct FakeSessions {
        store: Arc<Mutex<HashMap<String, Session>>>,
        checkpoints: Arc<Mutex<usize>>,
        next_id: Arc<Mutex<u64>>,
    }

    impl SessionStorePort for FakeSessions {
        fn create(&mut self) -> Result<String, BoxError> {
            let mut next = self.next_id.lock().unwrap();
            *next += 1;
            let id = format!("session-{next}");
            self.store.lock().unwrap().insert(
                id.clone(),
                Session {
                    id: id.clone(),
                    created_at: "now".into(),
                    model: "fake-model".into(),
                    mode: AgentMode::Auto,
                    last_message_at: "now".into(),
                    step_count: 0,
                    messages: Box::new([]),
                    compactions: Vec::new(),
                    repo_map: None,
                },
            );
            Ok(id)
        }
        fn load(&self, id: &str) -> Result<Session, BoxError> {
            self.store
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .ok_or_else(|| format!("no session {id}").into())
        }
        fn checkpoint(&mut self, id: &str, session: &Session) -> Result<(), BoxError> {
            *self.checkpoints.lock().unwrap() += 1;
            self.store
                .lock()
                .unwrap()
                .insert(id.to_string(), session.clone());
            Ok(())
        }
        fn fork(&mut self, _id: &str, _new_id: &str) -> Result<(), BoxError> {
            Ok(())
        }
        fn import_from(&mut self, _path: &std::path::Path) -> Result<String, BoxError> {
            Ok("imported".into())
        }
        fn export_to(&self, _id: &str, _path: &std::path::Path) -> Result<(), BoxError> {
            Ok(())
        }
    }

    #[derive(Clone, Default)]
    struct FakeTelemetry {
        events: Arc<Mutex<Vec<TelemetryEvent>>>,
        reports: Arc<Mutex<Vec<TelemetryTotals>>>,
    }

    impl TelemetryPort for FakeTelemetry {
        fn emit(&mut self, ev: TelemetryEvent) {
            self.events.lock().unwrap().push(ev);
        }
        fn flush_report(
            &mut self,
            _session_id: &str,
            total: TelemetryTotals,
        ) -> Result<std::path::PathBuf, BoxError> {
            self.reports.lock().unwrap().push(total);
            Ok(std::path::PathBuf::from("report.json"))
        }
    }

    struct Harness {
        app: App,
        tool_calls: RecordedCalls,
        sessions: FakeSessions,
        telemetry: FakeTelemetry,
        llm_tools: Arc<Mutex<Vec<Vec<String>>>>,
        llm_max_tokens: Arc<Mutex<Vec<u64>>>,
    }

    fn harness(turns: Vec<Vec<LlmEvent>>, tool_response: &str) -> Harness {
        let llm = FakeLlm::new(turns);
        let llm_tools = llm.seen_tools.clone();
        let llm_max_tokens = llm.seen_max_tokens.clone();
        let tool_calls = RecordedCalls::default();
        let sessions = FakeSessions::default();
        let telemetry = FakeTelemetry::default();
        let app = App::new(
            Box::new(llm),
            Box::new(FakeTools {
                calls: tool_calls.clone(),
                response: tool_response.to_string(),
                subject: None,
            }),
            Box::new(sessions.clone()),
            Box::new(telemetry.clone()),
            Box::new(NullLogger),
        );
        Harness {
            app,
            tool_calls,
            sessions,
            telemetry,
            llm_tools,
            llm_max_tokens,
        }
    }

    fn ctx() -> AgentContext {
        AgentContext {
            working_dir: std::path::PathBuf::from("."),
            model: "fake-model".into(),
            env: Vec::new(),
        }
    }

    fn kinds(telemetry: &FakeTelemetry) -> Vec<String> {
        telemetry
            .events
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.kind.clone())
            .collect()
    }

    /// The text value of an extra field on the last event of `kind`, if any.
    fn last_extra_text(telemetry: &FakeTelemetry, kind: &str, key: &str) -> Option<String> {
        telemetry
            .events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|e| e.kind == kind)
            .and_then(|e| {
                e.extra
                    .iter()
                    .find_map(|(k, v)| match (k.as_str() == key, v) {
                        (true, ExtraField::Text(s)) => Some(s.clone()),
                        _ => None,
                    })
            })
    }

    #[test]
    fn dispatches_a_tool_call_then_finishes() {
        let mut h = harness(
            vec![
                tool_use_turn(
                    "c1",
                    "str_replace_editor",
                    r#"{"command":"view","path":"a.rs"}"#,
                ),
                vec![
                    LlmEvent::Delta("done".into()),
                    LlmEvent::Finish(finish(LlmFinishReason::Stop)),
                ],
            ],
            "file contents",
        );
        let result = h
            .app
            .execute(&ctx(), ExecutionRequest::new("edit it"))
            .unwrap();

        assert_eq!(result.steps, 2);
        assert_eq!(result.final_text, "done");
        assert!(!result.truncated);

        let calls = h.tool_calls.0.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "str_replace_editor");
        assert!(calls[0].1.contains("a.rs"));

        // The transcript is system + user + assistant(tool_calls) + tool + assistant.
        let session = h.sessions.load(&result.session_id).unwrap();
        let roles: Vec<LlmRole> = session.messages.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            vec![
                LlmRole::System,
                LlmRole::User,
                LlmRole::Assistant,
                LlmRole::Tool,
                LlmRole::Assistant
            ]
        );
    }

    #[test]
    fn checkpoints_every_round_and_writes_a_report() {
        let mut h = harness(
            vec![
                tool_use_turn("c1", "read", r#"{"path":"a.rs"}"#),
                vec![LlmEvent::Finish(finish(LlmFinishReason::Stop))],
            ],
            "ok",
        );
        h.app.execute(&ctx(), ExecutionRequest::new("go")).unwrap();
        // One checkpoint after the tool round, one on the final answer.
        assert_eq!(*h.sessions.checkpoints.lock().unwrap(), 2);
        assert_eq!(h.telemetry.reports.lock().unwrap().len(), 1);
    }

    #[test]
    fn planning_mode_hides_and_refuses_execute_tools() {
        let mut h = harness(vec![tool_use_turn("c1", "write", r#"{"path":"a"}"#)], "ok");
        let mut req = ExecutionRequest::new("plan it");
        req.mode = AgentMode::Planning;

        let err = h.app.execute(&ctx(), req).unwrap_err();
        assert!(matches!(err, AppError::Tool(_)), "got {err:?}");

        // The write never reached the registry…
        assert!(h.tool_calls.0.lock().unwrap().is_empty());
        // …and it was not even offered to the model (FR-MODE-01).
        let offered = &h.llm_tools.lock().unwrap()[0];
        assert!(offered.contains(&"read".to_string()));
        assert!(!offered.contains(&"write".to_string()));
        assert!(!offered.contains(&"shell".to_string()));
        // The refusal is recorded and a report still lands.
        assert!(kinds(&h.telemetry).contains(&"tool_denied".to_string()));
        assert_eq!(h.telemetry.reports.lock().unwrap().len(), 1);
    }

    #[test]
    fn build_mode_offers_and_runs_execute_tools() {
        let mut h = harness(
            vec![
                tool_use_turn("c1", "write", r#"{"path":"a","content":"x"}"#),
                vec![LlmEvent::Finish(finish(LlmFinishReason::Stop))],
            ],
            "written",
        );
        let mut req = ExecutionRequest::new("do it");
        req.mode = AgentMode::Auto;
        h.app.execute(&ctx(), req).unwrap();

        assert_eq!(h.tool_calls.0.lock().unwrap()[0].0, "write");
        assert!(h.llm_tools.lock().unwrap()[0].contains(&"write".to_string()));
    }

    #[test]
    fn turn_cap_stops_the_loop_and_reports_truncation() {
        // The model asks for a tool forever; the cap must win (FR-LOOP-02).
        let turns = (0..10)
            .map(|i| tool_use_turn(&format!("c{i}"), "read", "{}"))
            .collect();
        let mut h = harness(turns, "content");
        let mut req = ExecutionRequest::new("loop");
        req.max_turns = 3;

        let result = h.app.execute(&ctx(), req).unwrap();
        assert_eq!(result.steps, 3);
        assert!(result.truncated);
        assert_eq!(result.finish_reason, LlmFinishReason::Length);
        assert_eq!(h.tool_calls.0.lock().unwrap().len(), 3);
        // The turn cap and a genuine provider token cap both set
        // `finish_reason: Length`; `stop_cause` is what tells a consumer
        // (e.g. the opencode translation) which one actually happened.
        assert_eq!(
            last_extra_text(&h.telemetry, "finish", "stop_cause").as_deref(),
            Some("turn_cap")
        );
    }

    #[test]
    fn loop_guard_warns_then_stops_a_repeating_run() {
        let turns = (0..10)
            .map(|i| tool_use_turn(&format!("c{i}"), "read", "{}"))
            .collect();
        let mut h = harness(turns, "content");
        let mut req = ExecutionRequest::new("loop");
        req.max_turns = 10;
        req.loop_guard = Some(LoopGuard {
            warn_after: 2,
            stop_after: 3,
            near_repeats: false,
        });

        let result = h.app.execute(&ctx(), req).unwrap();
        assert_eq!(result.steps, 3);
        assert!(result.truncated);
        assert_eq!(
            last_extra_text(&h.telemetry, "finish", "stop_cause").as_deref(),
            Some("loop_guard")
        );
        let output = last_extra_text(&h.telemetry, "tool_result", "output").unwrap();
        assert!(output.starts_with("content"), "{output}");
        assert!(output.contains("[zcode loop guard]"), "{output}");
    }

    #[test]
    fn without_a_loop_guard_a_repeating_run_is_untouched() {
        let turns = (0..10)
            .map(|i| tool_use_turn(&format!("c{i}"), "read", "{}"))
            .collect();
        let mut h = harness(turns, "content");
        let mut req = ExecutionRequest::new("loop");
        req.max_turns = 4;

        let result = h.app.execute(&ctx(), req).unwrap();
        assert_eq!(result.steps, 4);
        assert_eq!(
            last_extra_text(&h.telemetry, "finish", "stop_cause").as_deref(),
            Some("turn_cap")
        );
        assert_eq!(
            last_extra_text(&h.telemetry, "tool_result", "output").as_deref(),
            Some("content")
        );
    }

    /// A check runner that plays back scripted outcomes, then passes.
    #[derive(Clone, Default)]
    struct ScriptedChecks {
        outcomes: Arc<Mutex<std::collections::VecDeque<CheckOutcome>>>,
        ran: Arc<Mutex<Vec<String>>>,
    }

    impl ScriptedChecks {
        fn new(outcomes: &[(bool, &str)]) -> Self {
            let checks = Self::default();
            checks
                .outcomes
                .lock()
                .unwrap()
                .extend(outcomes.iter().map(|(passed, output)| CheckOutcome {
                    passed: *passed,
                    output: (*output).to_string(),
                }));
            checks
        }
    }

    impl CheckRunnerPort for ScriptedChecks {
        fn run(&mut self, command: &str) -> CheckOutcome {
            self.ran.lock().unwrap().push(command.to_string());
            self.outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(CheckOutcome {
                    passed: true,
                    output: String::new(),
                })
        }
    }

    fn stop_turn() -> Vec<LlmEvent> {
        vec![LlmEvent::Finish(finish(LlmFinishReason::Stop))]
    }

    fn finish_check(attempts: u32) -> Checks {
        Checks {
            on_finish: Some("make check".into()),
            finish_attempts: attempts,
            ..Checks::default()
        }
    }

    #[test]
    fn a_failed_completion_check_goes_back_to_the_model_until_it_passes() {
        let mut h = harness(vec![stop_turn(), stop_turn()], "content");
        let checks = ScriptedChecks::new(&[(false, "--- FAIL: TestGolden"), (true, "")]);
        h.app.set_check_runner(Box::new(checks.clone()));
        let mut req = ExecutionRequest::new("build it");
        req.checks = finish_check(3);

        let result = h.app.execute(&ctx(), req).unwrap();
        assert_eq!(result.steps, 2);
        assert!(!result.truncated);
        assert_eq!(
            *checks.ran.lock().unwrap(),
            vec!["make check", "make check"]
        );
        let session = h.sessions.load(&result.session_id).unwrap();
        let note = session
            .messages
            .iter()
            .find(|m| m.role == LlmRole::User && m.content.starts_with("[zcode check]"))
            .expect("the failed check goes back as a user message");
        assert!(
            note.content.contains("--- FAIL: TestGolden"),
            "{}",
            note.content
        );
        assert!(note.content.contains("attempt 1 of 3"), "{}", note.content);
        assert_eq!(last_extra_text(&h.telemetry, "finish", "stop_cause"), None);
    }

    #[test]
    fn a_completion_check_that_keeps_failing_ends_the_run_after_its_attempts() {
        let mut h = harness(vec![stop_turn(), stop_turn(), stop_turn()], "content");
        let checks = ScriptedChecks::new(&[(false, "x"), (false, "x"), (false, "x")]);
        h.app.set_check_runner(Box::new(checks.clone()));
        let mut req = ExecutionRequest::new("build it");
        req.checks = finish_check(2);

        let result = h.app.execute(&ctx(), req).unwrap();
        assert_eq!(result.steps, 3);
        assert_eq!(checks.ran.lock().unwrap().len(), 3);
        assert_eq!(
            last_extra_text(&h.telemetry, "finish", "stop_cause").as_deref(),
            Some("check_failed")
        );
    }

    #[test]
    fn a_reply_cut_off_by_the_token_cap_is_not_checked() {
        let mut h = harness(
            vec![vec![LlmEvent::Finish(finish(LlmFinishReason::Length))]],
            "content",
        );
        let checks = ScriptedChecks::new(&[(false, "x")]);
        h.app.set_check_runner(Box::new(checks.clone()));
        let mut req = ExecutionRequest::new("build it");
        req.checks = finish_check(3);

        h.app.execute(&ctx(), req).unwrap();
        assert!(checks.ran.lock().unwrap().is_empty());
        assert_eq!(
            last_extra_text(&h.telemetry, "finish", "stop_cause").as_deref(),
            Some("token_cap")
        );
    }

    #[test]
    fn an_after_edit_check_result_is_appended_to_a_step_that_changed_a_file() {
        let sessions = FakeSessions::default();
        let telemetry = FakeTelemetry::default();
        let mut app = App::new(
            Box::new(FakeLlm::new(vec![
                tool_use_turn("c1", "write", r#"{"path":"a.go","content":"x"}"#),
                stop_turn(),
            ])),
            Box::new(FakeTools {
                calls: RecordedCalls::default(),
                response: "wrote a.go".into(),
                subject: Some(domain::Subject::FileWrite {
                    path: "a.go".into(),
                }),
            }),
            Box::new(sessions.clone()),
            Box::new(telemetry.clone()),
            Box::new(NullLogger),
        );
        let checks = ScriptedChecks::new(&[(false, "a.go:3:2: undefined: x")]);
        app.set_check_runner(Box::new(checks.clone()));
        let mut req = ExecutionRequest::new("go");
        req.checks.after_edit = Some("go vet ./...".into());

        let result = app.execute(&ctx(), req).unwrap();
        assert_eq!(*checks.ran.lock().unwrap(), vec!["go vet ./..."]);
        let session = sessions.load(&result.session_id).unwrap();
        let tool_msg = session
            .messages
            .iter()
            .find(|m| m.role == LlmRole::Tool)
            .unwrap();
        let content = &tool_msg.tool_result.as_ref().unwrap().content;
        assert!(content.starts_with("wrote a.go"), "{content}");
        assert!(
            content.contains(
                "[zcode after-edit check] `go vet ./...` failed:\na.go:3:2: undefined: x"
            ),
            "{content}"
        );
        assert!(kinds(&telemetry).contains(&"after_edit_check".to_string()));
    }

    #[test]
    fn checks_do_nothing_when_no_file_changed_or_no_runner_is_set() {
        // A read changes nothing: the after-edit check must not run.
        let mut h = harness(
            vec![
                tool_use_turn("c1", "read", r#"{"path":"a.go"}"#),
                stop_turn(),
            ],
            "content",
        );
        let checks = ScriptedChecks::new(&[(false, "x")]);
        h.app.set_check_runner(Box::new(checks.clone()));
        let mut req = ExecutionRequest::new("go");
        req.checks.after_edit = Some("go vet ./...".into());
        h.app.execute(&ctx(), req).unwrap();
        assert!(checks.ran.lock().unwrap().is_empty());
        assert_eq!(
            last_extra_text(&h.telemetry, "tool_result", "output").as_deref(),
            Some("content")
        );

        // Commands set but no runner attached: the run is the plain one.
        let mut h = harness(vec![stop_turn()], "content");
        let mut req = ExecutionRequest::new("go");
        req.checks = finish_check(3);
        let result = h.app.execute(&ctx(), req).unwrap();
        assert_eq!(result.steps, 1);
        assert!(!kinds(&h.telemetry).contains(&"finish_check".to_string()));
    }

    #[test]
    fn near_repeats_stop_a_run_that_tweaks_the_same_command() {
        let turns = (0..10)
            .map(|i| {
                let letter = char::from(b'a' + i as u8);
                tool_use_turn(
                    &format!("c{i}"),
                    "shell",
                    &format!(
                        r#"{{"command":"awk 'NR>=29' testdata/bad/maintainability.go | grep -c {letter}x"}}"#
                    ),
                )
            })
            .collect();
        // Results differ too: only the near-repeat rule can see this loop.
        let mut h = harness(turns, "content");
        let mut req = ExecutionRequest::new("loop");
        req.max_turns = 10;
        req.loop_guard = Some(LoopGuard {
            warn_after: 2,
            stop_after: 4,
            near_repeats: true,
        });

        let result = h.app.execute(&ctx(), req).unwrap();
        assert_eq!(result.steps, 4);
        assert_eq!(
            last_extra_text(&h.telemetry, "finish", "stop_cause").as_deref(),
            Some("loop_guard")
        );
        let output = last_extra_text(&h.telemetry, "tool_result", "output").unwrap();
        assert!(output.contains("nearly the same"), "{output}");
    }

    #[test]
    fn near_repeats_ignore_calls_about_files_and_are_off_by_default() {
        let tweaked = || {
            (0..6)
                .map(|i| {
                    tool_use_turn(
                        &format!("c{i}"),
                        "shell",
                        &format!(
                            r#"{{"command":"grep -c pattern{} internal/rules/rules.go"}}"#,
                            char::from(b'a' + i as u8)
                        ),
                    )
                })
                .collect::<Vec<_>>()
        };
        // Off by default: the tweaked commands are distinct calls.
        let mut h = harness(tweaked(), "content");
        let mut req = ExecutionRequest::new("loop");
        req.max_turns = 6;
        req.loop_guard = Some(LoopGuard {
            warn_after: 2,
            stop_after: 4,
            near_repeats: false,
        });
        let result = h.app.execute(&ctx(), req).unwrap();
        assert_eq!(result.steps, 6);

        // A call with a file subject is never a near repeat.
        let mut app = App::new(
            Box::new(FakeLlm::new(tweaked())),
            Box::new(FakeTools {
                calls: RecordedCalls::default(),
                response: "line".into(),
                subject: Some(domain::Subject::FileRange {
                    path: "a.go".into(),
                    start: 1,
                    end: 1,
                    hash: 1,
                }),
            }),
            Box::new(FakeSessions::default()),
            Box::new(FakeTelemetry::default()),
            Box::new(NullLogger),
        );
        let mut req = ExecutionRequest::new("loop");
        req.max_turns = 6;
        req.loop_guard = Some(LoopGuard {
            warn_after: 2,
            stop_after: 4,
            near_repeats: true,
        });
        let result = app.execute(&ctx(), req).unwrap();
        assert_eq!(result.steps, 6);
    }

    #[test]
    fn similar_calls_needs_the_same_tool_and_nine_tenths_in_common() {
        assert!(similar_calls(
            "shell\u{0}grep -c ax f.go",
            "shell\u{0}grep -c bx f.go"
        ));
        assert!(!similar_calls(
            "shell\u{0}grep -c ax f.go",
            "read\u{0}grep -c ax f.go"
        ));
        assert!(!similar_calls(
            "shell\u{0}go test ./internal/extract/",
            "shell\u{0}go test ./internal/rules/"
        ));
    }

    #[test]
    fn repeat_tracker_folds_digits_and_resets_on_change() {
        let mut t = RepeatTracker::default();
        assert_eq!(t.observe("run reached15", "reached15 ok 0.17s"), 1);
        assert_eq!(t.observe("run reached16", "reached16 ok 0.18s"), 2);
        assert_eq!(t.observe("edit file", "ok"), 1);
        assert_eq!(t.observe("run reached17", "reached17 ok 0.2s"), 1);
        assert_eq!(fold_digits("a12b3.45"), "a#b#.#");
    }

    #[test]
    fn a_provider_token_cap_is_a_distinct_stop_cause_from_the_turn_cap() {
        let mut h = harness(
            vec![vec![LlmEvent::Finish(finish(LlmFinishReason::Length))]],
            "unused",
        );
        let req = ExecutionRequest::new("write a lot");

        let result = h.app.execute(&ctx(), req).unwrap();
        assert!(result.truncated);
        assert_eq!(result.finish_reason, LlmFinishReason::Length);
        assert_eq!(
            last_extra_text(&h.telemetry, "finish", "stop_cause").as_deref(),
            Some("token_cap")
        );
    }

    #[test]
    fn tool_output_is_capped_before_entering_history() {
        let big = "x".repeat(20_000);
        let mut h = harness(
            vec![
                tool_use_turn("c1", "read", "{}"),
                vec![LlmEvent::Finish(finish(LlmFinishReason::Stop))],
            ],
            &big,
        );
        let mut req = ExecutionRequest::new("read it");
        req.max_tool_output_chars = 16_000;
        let result = h.app.execute(&ctx(), req).unwrap();

        let session = h.sessions.load(&result.session_id).unwrap();
        let tool_msg = session
            .messages
            .iter()
            .find(|m| m.role == LlmRole::Tool)
            .expect("tool message");
        let content = &tool_msg.tool_result.as_ref().unwrap().content;
        assert!(content.contains("…[omitted "), "{}", &content[..200]);
        assert!(content.chars().count() < 16_200, "cap not applied");
    }

    #[test]
    fn shaping_keeps_the_head_and_the_tail_with_a_marker() {
        let body: String = (1..=5_000).map(|i| format!("line {i}\n")).collect();
        let (out, cut) = shape_tool_output(body, 2_000, None);
        assert!(cut);
        assert!(out.starts_with("line 1\n"));
        assert!(out.ends_with("line 5000\n"));
        let marker = out.lines().find(|l| l.starts_with("…[omitted ")).unwrap();
        assert!(marker.contains(" lines / "), "{marker}");
        assert!(marker.contains("re-run the call"), "{marker}");
        // Cuts land on line breaks: every kept line is whole.
        for l in out.lines().filter(|l| !l.starts_with('…')) {
            assert!(l.starts_with("line "), "split line: {l:?}");
        }
    }

    /// The case that motivated head+tail: the error is at the end.
    #[test]
    fn a_compiler_error_at_the_end_of_long_output_survives() {
        let mut cargo: String = "   Compiling crate-x v0.1.0\n".repeat(3_000);
        cargo.push_str("error[E0308]: mismatched types\n --> src/lib.rs:4:18\n");
        let (out, cut) = shape_tool_output(cargo, 32_000, Some(".zcode/spill/s/c.txt"));
        assert!(cut);
        assert!(out.contains("error[E0308]: mismatched types"));
        assert!(out.contains("full output: .zcode/spill/s/c.txt"));
    }

    #[test]
    fn shaping_never_splits_a_character() {
        let s = "日本語のテキスト".repeat(500);
        for max in [7, 100, 333, 1_001] {
            let (out, _) = shape_tool_output(s.clone(), max, None);
            assert!(out.is_char_boundary(out.len()));
        }
        assert_eq!(
            shape_tool_output("short".into(), 100, None),
            ("short".into(), false)
        );
    }

    #[derive(Clone, Default)]
    struct RecordingSpill(Arc<Mutex<Vec<(String, String, usize)>>>, bool);
    impl SpillPort for RecordingSpill {
        fn spill(
            &mut self,
            session: &str,
            call_id: &str,
            content: &str,
        ) -> Result<String, BoxError> {
            if self.1 {
                return Err("disk full".into());
            }
            self.0
                .lock()
                .unwrap()
                .push((session.into(), call_id.into(), content.len()));
            Ok(format!(".zcode/spill/{session}/{call_id}.txt"))
        }
    }

    #[test]
    fn over_budget_output_is_spilled_and_the_marker_names_the_file() {
        let big = "x\n".repeat(20_000);
        let mut h = harness(
            vec![
                tool_use_turn("c1", "shell", "{}"),
                vec![LlmEvent::Finish(finish(LlmFinishReason::Stop))],
            ],
            &big,
        );
        let spill = RecordingSpill::default();
        h.app.set_spill(Box::new(spill.clone()));
        let mut req = ExecutionRequest::new("go");
        req.max_tool_output_chars = 1_000;
        let result = h.app.execute(&ctx(), req).unwrap();
        let recorded = spill.0.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].2, big.len(), "the *full* text is spilled");
        let session = h.sessions.load(&result.session_id).unwrap();
        let msg = session
            .messages
            .iter()
            .find(|m| m.role == LlmRole::Tool)
            .unwrap();
        let content = &msg.tool_result.as_ref().unwrap().content;
        assert!(content.contains("full output: .zcode/spill/"), "{content}");
        assert_eq!(
            msg.meta.spill.as_deref(),
            Some(&*format!(".zcode/spill/{}/c1.txt", result.session_id))
        );
    }

    #[test]
    fn a_spill_failure_does_not_fail_the_run() {
        let mut h = harness(
            vec![
                tool_use_turn("c1", "shell", "{}"),
                vec![LlmEvent::Finish(finish(LlmFinishReason::Stop))],
            ],
            &"y".repeat(5_000),
        );
        h.app
            .set_spill(Box::new(RecordingSpill(Default::default(), true)));
        let mut req = ExecutionRequest::new("go");
        req.max_tool_output_chars = 500;
        let result = h.app.execute(&ctx(), req).unwrap();
        let session = h.sessions.load(&result.session_id).unwrap();
        let msg = session
            .messages
            .iter()
            .find(|m| m.role == LlmRole::Tool)
            .unwrap();
        assert!(msg
            .tool_result
            .as_ref()
            .unwrap()
            .content
            .contains("re-run the call"));
        assert_eq!(msg.meta.spill, None);
    }

    #[test]
    fn truncate_helper_respects_char_boundaries() {
        let (out, cut) = truncate_tool_output("héllo wörld".into(), 5);
        assert!(cut);
        assert!(out.starts_with("hé"), "{out}");
        assert!(out.ends_with("rld"), "{out}");
        let (out, cut) = truncate_tool_output("short".into(), 100);
        assert!(!cut);
        assert_eq!(out, "short");
    }

    #[test]
    fn cancellation_checkpoints_reports_and_returns_interrupted() {
        let mut h = harness(vec![tool_use_turn("c1", "read", "{}")], "ok");
        let (flag, handle) = CancelFlag::new();
        h.app.set_cancel(flag);
        handle.trigger(); // as the SIGINT handler would

        let err = h
            .app
            .execute(&ctx(), ExecutionRequest::new("interrupt me"))
            .unwrap_err();
        assert!(matches!(err, AppError::Interrupted));
        // FR-IFACE-05: partial session persisted, telemetry flushed.
        assert!(*h.sessions.checkpoints.lock().unwrap() >= 1);
        assert_eq!(h.telemetry.reports.lock().unwrap().len(), 1);
    }

    #[test]
    fn zero_timeout_aborts_before_calling_the_model() {
        let mut h = harness(vec![tool_use_turn("c1", "read", "{}")], "ok");
        let mut req = ExecutionRequest::new("too slow");
        req.timeout_ms = Some(0);
        let err = h.app.execute(&ctx(), req).unwrap_err();
        assert!(matches!(err, AppError::Timeout(0)), "got {err:?}");
    }

    #[test]
    fn resumes_an_existing_session_transcript() {
        let mut h = harness(
            vec![vec![
                LlmEvent::Delta("second answer".into()),
                LlmEvent::Finish(finish(LlmFinishReason::Stop)),
            ]],
            "ok",
        );
        let first = h
            .app
            .execute(&ctx(), ExecutionRequest::new("first question"))
            .unwrap();

        let mut req = ExecutionRequest::new("second question");
        req.session_id = Some(first.session_id.clone());
        let second = h.app.execute(&ctx(), req).unwrap();
        assert_eq!(second.session_id, first.session_id);

        let session = h.sessions.load(&second.session_id).unwrap();
        let user_turns: Vec<&str> = session
            .messages
            .iter()
            .filter(|m| m.role == LlmRole::User)
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(user_turns, vec!["first question", "second question"]);
        // Exactly one system prompt survives the resume.
        assert_eq!(
            session
                .messages
                .iter()
                .filter(|m| m.role == LlmRole::System)
                .count(),
            1
        );
    }

    /// An index that answers only the repo map, and counts what it is asked.
    #[derive(Default)]
    struct MapIndex {
        maps: Mutex<Vec<String>>,
        turn_starts: Mutex<u32>,
    }

    impl domain::CodeIndexPort for MapIndex {
        fn state(&self) -> domain::IndexState {
            domain::IndexState::Ready
        }
        fn outline(&self, _: &str) -> Result<Option<Vec<domain::SymbolDef>>, BoxError> {
            Ok(None)
        }
        fn symbols(
            &self,
            _: &str,
            _: Option<domain::SymbolKind>,
            _: Option<&str>,
            _: usize,
        ) -> Result<Vec<domain::SymbolDef>, BoxError> {
            Ok(Vec::new())
        }
        fn locate(&self, _: Option<&str>, _: &str) -> Result<Vec<domain::SymbolDef>, BoxError> {
            Ok(Vec::new())
        }
        fn related(&self, _: &str) -> Result<domain::Related, BoxError> {
            Ok(domain::Related::default())
        }
        fn parse_text(&self, _: &str, _: &str) -> Result<Option<domain::ParsedFile>, BoxError> {
            Ok(None)
        }
        fn repo_map(&self, prompt: &str, budget: u32) -> Result<String, BoxError> {
            self.maps.lock().unwrap().push(prompt.to_string());
            Ok(format!(
                "src/lib.rs\n  fn about_{} ({budget})",
                prompt.replace(' ', "_")
            ))
        }
        fn notify_changed(&self, _: &str) {}
        fn notify_turn_start(&self) {
            *self.turn_starts.lock().unwrap() += 1;
        }
    }

    #[test]
    fn the_repo_map_is_computed_once_and_frozen_across_a_resume() {
        let mut h = harness(Vec::new(), "ok");
        let index = Arc::new(MapIndex::default());
        h.app.set_code_index(index.clone(), 512);
        let first = h
            .app
            .execute(&ctx(), ExecutionRequest::new("checkout page"))
            .unwrap();
        let system_after_first = h.sessions.load(&first.session_id).unwrap().messages[0]
            .content
            .clone();
        assert!(system_after_first
            .contains("# Repository map\nsrc/lib.rs\n  fn about_checkout_page (512)"));

        let mut req = ExecutionRequest::new("something else entirely");
        req.session_id = Some(first.session_id.clone());
        h.app.execute(&ctx(), req).unwrap();
        let session = h.sessions.load(&first.session_id).unwrap();
        // CE-DQ22: the same bytes at the head of the prefix, one map computed.
        assert_eq!(session.messages[0].content, system_after_first);
        assert_eq!(*index.maps.lock().unwrap(), ["checkout page"]);
        assert_eq!(*index.turn_starts.lock().unwrap(), 2);
    }

    #[test]
    fn an_empty_map_is_a_decision_and_leaves_the_system_prompt_plain() {
        struct NoMap;
        impl domain::CodeIndexPort for NoMap {
            fn state(&self) -> domain::IndexState {
                domain::IndexState::Ready
            }
            fn outline(&self, _: &str) -> Result<Option<Vec<domain::SymbolDef>>, BoxError> {
                Ok(None)
            }
            fn symbols(
                &self,
                _: &str,
                _: Option<domain::SymbolKind>,
                _: Option<&str>,
                _: usize,
            ) -> Result<Vec<domain::SymbolDef>, BoxError> {
                Ok(Vec::new())
            }
            fn locate(&self, _: Option<&str>, _: &str) -> Result<Vec<domain::SymbolDef>, BoxError> {
                Ok(Vec::new())
            }
            fn related(&self, _: &str) -> Result<domain::Related, BoxError> {
                Ok(domain::Related::default())
            }
            fn parse_text(&self, _: &str, _: &str) -> Result<Option<domain::ParsedFile>, BoxError> {
                Ok(None)
            }
            fn repo_map(&self, _: &str, _: u32) -> Result<String, BoxError> {
                Ok(String::new())
            }
            fn notify_changed(&self, _: &str) {}
        }
        let mut h = harness(Vec::new(), "ok");
        h.app.set_code_index(Arc::new(NoMap), 512);
        let r = h.app.execute(&ctx(), ExecutionRequest::new("q")).unwrap();
        let session = h.sessions.load(&r.session_id).unwrap();
        assert_eq!(session.repo_map.as_deref(), Some(""));
        assert_eq!(
            session.messages[0].content,
            modes::system_prompt(AgentMode::Auto)
        );
    }

    #[test]
    fn tool_failures_are_fed_back_instead_of_aborting() {
        struct FailingTools;
        impl ToolRegistryPort for FailingTools {
            fn list(&self) -> Box<[ToolSpec]> {
                Box::new([])
            }
            fn call(&mut self, _name: &str, _args: &str) -> Result<ToolResult, BoxError> {
                Err("registry exploded".into())
            }
            fn is_native(&self, _name: &str) -> bool {
                true
            }
        }
        let sessions = FakeSessions::default();
        let telemetry = FakeTelemetry::default();
        let mut app = App::new(
            Box::new(FakeLlm::new(vec![
                tool_use_turn("c1", "read", "{}"),
                vec![
                    LlmEvent::Delta("recovered".into()),
                    LlmEvent::Finish(finish(LlmFinishReason::Stop)),
                ],
            ])),
            Box::new(FailingTools),
            Box::new(sessions.clone()),
            Box::new(telemetry.clone()),
            Box::new(NullLogger),
        );

        let result = app.execute(&ctx(), ExecutionRequest::new("go")).unwrap();
        assert_eq!(result.final_text, "recovered");
        let session = sessions.load(&result.session_id).unwrap();
        let tool_msg = session
            .messages
            .iter()
            .find(|m| m.role == LlmRole::Tool)
            .unwrap();
        assert!(tool_msg
            .tool_result
            .as_ref()
            .unwrap()
            .content
            .contains("registry exploded"));
    }

    #[test]
    fn llm_transport_failure_surfaces_as_llm_error() {
        struct BrokenLlm;
        impl LlmPort for BrokenLlm {
            fn send(&mut self, _req: &LlmRequest) -> Result<LlmResponse, BoxError> {
                Err("no network".into())
            }
            fn stream(
                &mut self,
                _req: &LlmRequest,
            ) -> Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send> {
                Box::new(std::iter::once(Err("no network".into())))
            }
        }
        let mut app = App::new(
            Box::new(BrokenLlm),
            Box::new(FakeTools {
                calls: RecordedCalls::default(),
                response: String::new(),
                subject: None,
            }),
            Box::new(FakeSessions::default()),
            Box::new(FakeTelemetry::default()),
            Box::new(NullLogger),
        );
        let err = app
            .execute(&ctx(), ExecutionRequest::new("go"))
            .unwrap_err();
        assert!(matches!(err, AppError::Llm(_)), "got {err:?}");
    }

    #[test]
    fn emits_ui_and_telemetry_events_for_a_run() {
        #[derive(Clone, Default)]
        struct Recorder(Arc<Mutex<Vec<String>>>);
        impl Emitter for Recorder {
            fn emit(&mut self, ev: UiEvent) {
                let label = match ev {
                    UiEvent::Delta(_) => "delta",
                    UiEvent::ToolCallStart { .. } => "tool_call_start",
                    UiEvent::ToolCallArgs { .. } => "tool_call_args",
                    UiEvent::ToolResult { .. } => "tool_result",
                    UiEvent::Finish(_) => "finish",
                    UiEvent::Usage(_) => "usage",
                    UiEvent::LoopStart { .. } => "loop_start",
                    UiEvent::LoopEnd { .. } => "loop_end",
                    UiEvent::Error(_) => "error",
                    UiEvent::Retry(_) => "retry",
                    UiEvent::Notice(_) => "notice",
                    UiEvent::Compacted { .. } => "compacted",
                    UiEvent::CacheReset { .. } => "cache_reset",
                    UiEvent::Context { .. } => "context",
                };
                self.0.lock().unwrap().push(label.to_string());
            }
        }

        let mut h = harness(
            vec![
                tool_use_turn("c1", "read", "{}"),
                vec![
                    LlmEvent::Delta("hi".into()),
                    LlmEvent::Finish(finish(LlmFinishReason::Stop)),
                ],
            ],
            "ok",
        );
        let recorder = Recorder::default();
        h.app.set_emitter(Box::new(recorder.clone()));
        h.app.execute(&ctx(), ExecutionRequest::new("go")).unwrap();

        let seen = recorder.0.lock().unwrap();
        for expected in [
            "loop_start",
            "tool_call_start",
            "tool_result",
            "delta",
            "loop_end",
        ] {
            assert!(seen.contains(&expected.to_string()), "missing {expected}");
        }
        let telemetry_kinds = kinds(&h.telemetry);
        for expected in [
            "loop_start",
            "tool_call",
            "tool_result",
            "llm_delta",
            "finish",
        ] {
            assert!(
                telemetry_kinds.contains(&expected.to_string()),
                "missing telemetry {expected}"
            );
        }
    }

    #[test]
    fn token_usage_accumulates_across_turns() {
        let mut h = harness(
            vec![
                tool_use_turn("c1", "read", "{}"),
                vec![LlmEvent::Finish(finish(LlmFinishReason::Stop))],
            ],
            "ok",
        );
        let result = h.app.execute(&ctx(), ExecutionRequest::new("go")).unwrap();
        // Two turns, provider-reported 10/5/1 each (DQ2).
        assert_eq!(result.input_tokens, 20);
        assert_eq!(result.output_tokens, 10);
        assert_eq!(result.cache_tokens(), 2);
    }

    /// The number an extra field carries on the last event of `kind`.
    fn last_extra_number(telemetry: &FakeTelemetry, kind: &str, key: &str) -> Option<f64> {
        telemetry
            .events
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|e| e.kind == kind)
            .and_then(|e| {
                e.extra
                    .iter()
                    .find_map(|(k, v)| match (k.as_str() == key, v) {
                        (true, ExtraField::Number(n)) => Some(*n),
                        _ => None,
                    })
            })
    }

    #[test]
    fn tool_result_telemetry_carries_budget_fields() {
        let mut h = harness(
            vec![
                tool_use_turn("c1", "read", r#"{"path":"a.rs"}"#),
                vec![LlmEvent::Finish(finish(LlmFinishReason::Stop))],
            ],
            &"fn a() {}\n".repeat(50),
        );
        h.app.execute(&ctx(), ExecutionRequest::new("go")).unwrap();
        let tokens = last_extra_number(&h.telemetry, "tool_result", "tokens_est").unwrap();
        assert!(tokens > 50.0, "{tokens}");
        assert_eq!(
            last_extra_number(&h.telemetry, "tool_result", "chars"),
            Some(500.0)
        );
        assert_eq!(
            last_extra_text(&h.telemetry, "tool_result", "category").as_deref(),
            Some("inspect")
        );
    }

    #[test]
    fn tool_result_message_carries_subject_step_and_size() {
        let llm = FakeLlm::new(vec![
            tool_use_turn("c1", "read", r#"{"path":"a.rs"}"#),
            vec![LlmEvent::Finish(finish(LlmFinishReason::Stop))],
        ]);
        let sessions = FakeSessions::default();
        let subject = domain::Subject::FileRange {
            path: "a.rs".into(),
            start: 1,
            end: 2,
            hash: 7,
        };
        let mut app = App::new(
            Box::new(llm),
            Box::new(FakeTools {
                calls: RecordedCalls::default(),
                response: "line one\nline two".into(),
                subject: Some(subject.clone()),
            }),
            Box::new(sessions.clone()),
            Box::new(FakeTelemetry::default()),
            Box::new(NullLogger),
        );
        let result = app.execute(&ctx(), ExecutionRequest::new("go")).unwrap();
        let session = sessions.load(&result.session_id).unwrap();
        let tool_msg = session
            .messages
            .iter()
            .find(|m| m.role == LlmRole::Tool)
            .unwrap();
        assert_eq!(tool_msg.meta.subject, Some(subject));
        assert_eq!(tool_msg.meta.step, 1);
        assert!(tool_msg.meta.tokens_est > 0);
    }

    #[test]
    fn live_context_anchors_on_the_reported_prompt_size() {
        let mut budget = ContextManager::new(ContextConfig::default());
        let sent = vec![LlmMessage::user(&"word ".repeat(100))];
        // Before any report: a pure (uncalibrated) estimate.
        assert_eq!(budget.live_tokens(&sent), domain::estimate_messages(&sent));
        // The provider says that prompt was 10,000 tokens (a big system prompt
        // and tool schemas the transcript alone does not show).
        budget.observe(10_000, &sent);
        let mut grown = sent.clone();
        grown.push(LlmMessage::assistant("ok"));
        let live = budget.live_tokens(&grown);
        assert!(live >= 10_000, "{live}");
        assert!(live < 10_100, "only the new message is estimated: {live}");
    }

    #[test]
    fn peak_context_is_reported_on_finish_and_in_the_result() {
        let mut h = harness(
            vec![
                tool_use_turn("c1", "read", "{}"),
                vec![LlmEvent::Finish(finish(LlmFinishReason::Stop))],
            ],
            "ok",
        );
        let result = h.app.execute(&ctx(), ExecutionRequest::new("go")).unwrap();
        assert!(result.peak_context_tokens > 0);
        assert_eq!(
            last_extra_number(&h.telemetry, "finish", "peak_context_tokens"),
            Some(result.peak_context_tokens as f64)
        );
    }

    /// FR-CACHE-06: the hit ratio needs the provider's convention for
    /// `input_tokens`; Anthropic reports cached tokens outside it.
    #[test]
    fn cache_hit_ratio_respects_the_providers_input_convention() {
        let anthropic = RunUsage {
            input: 1_000,
            output: 0,
            cache_read: 9_000,
            cache_write: 0,
        };
        assert_eq!(anthropic.cache_hit_ratio(false), Some(0.9));
        let openai = RunUsage {
            input: 10_000,
            output: 0,
            cache_read: 9_000,
            cache_write: 0,
        };
        assert_eq!(openai.cache_hit_ratio(true), Some(0.9));
        assert_eq!(RunUsage::default().cache_hit_ratio(true), None);
    }

    #[test]
    fn the_llm_client_is_told_the_session_before_the_first_request() {
        struct SessionAware(Arc<Mutex<Vec<String>>>, FakeLlm);
        impl LlmPort for SessionAware {
            fn set_session(&mut self, id: &str) {
                self.0.lock().unwrap().push(format!("session:{id}"));
            }
            fn send(&mut self, req: &LlmRequest) -> Result<LlmResponse, BoxError> {
                self.1.send(req)
            }
            fn stream(
                &mut self,
                req: &LlmRequest,
            ) -> Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send> {
                self.0.lock().unwrap().push("request".into());
                self.1.stream(req)
            }
        }
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut app = App::new(
            Box::new(SessionAware(log.clone(), FakeLlm::new(vec![]))),
            Box::new(FakeTools {
                calls: RecordedCalls::default(),
                response: String::new(),
                subject: None,
            }),
            Box::new(FakeSessions::default()),
            Box::new(FakeTelemetry::default()),
            Box::new(NullLogger),
        );
        app.execute(&ctx(), ExecutionRequest::new("go")).unwrap();
        let log = log.lock().unwrap();
        assert!(log[0].starts_with("session:session-"), "{log:?}");
        assert_eq!(log[1], "request");
    }

    // ---- context manager in the loop (FR-CTX-01..10) ------------------------

    /// A scripted LLM: each call pops the next entry — events, or an error —
    /// and records the request's messages. Reports no usage, so the engine
    /// relies on its own (calibrated) estimate, as with a provider that
    /// omits `usage`.
    struct ScriptLlm {
        script: Vec<Result<Vec<LlmEvent>, String>>,
        calls: usize,
        seen: Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl ScriptLlm {
        fn new(script: Vec<Result<Vec<LlmEvent>, String>>) -> Self {
            Self {
                script,
                calls: 0,
                seen: Arc::default(),
            }
        }
    }

    impl LlmPort for ScriptLlm {
        fn send(&mut self, _req: &LlmRequest) -> Result<LlmResponse, BoxError> {
            unimplemented!()
        }
        fn stream(
            &mut self,
            req: &LlmRequest,
        ) -> Box<dyn Iterator<Item = Result<LlmEvent, BoxError>> + Send> {
            self.seen.lock().unwrap().push(
                req.messages
                    .iter()
                    .map(|m| {
                        format!(
                            "{:?}|{}|{:?}|{:?}",
                            m.role, m.content, m.tool_calls, m.tool_result
                        )
                    })
                    .collect(),
            );
            let next = self
                .script
                .get(self.calls)
                .cloned()
                .unwrap_or_else(|| Ok(vec![LlmEvent::Finish(no_usage(LlmFinishReason::Stop))]));
            self.calls += 1;
            match next {
                Ok(events) => Box::new(events.into_iter().map(Ok)),
                Err(e) => Box::new(std::iter::once(Err(e.into()))),
            }
        }
    }

    fn no_usage(reason: LlmFinishReason) -> LlmFinish {
        LlmFinish {
            reason,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cost_usd: None,
        }
    }

    fn read_turn(id: &str, path: &str) -> Result<Vec<LlmEvent>, String> {
        Ok(vec![
            LlmEvent::ToolCallStart {
                id: id.into(),
                name: "read".into(),
            },
            LlmEvent::ToolCallArgs {
                id: id.into(),
                arguments: format!(r#"{{"path":"{path}"}}"#),
            },
            LlmEvent::Finish(no_usage(LlmFinishReason::ToolUse)),
        ])
    }

    /// `steps` reads of distinct files, each result ~`words` words, then stop.
    fn long_session(
        script_extra: Vec<Result<Vec<LlmEvent>, String>>,
        steps: usize,
        words: usize,
        window: u64,
    ) -> (
        App,
        FakeTelemetry,
        Arc<Mutex<Vec<Vec<String>>>>,
        FakeSessions,
    ) {
        let mut script: Vec<Result<Vec<LlmEvent>, String>> = (0..steps)
            .map(|i| read_turn(&format!("c{i}"), &format!("f{i}.rs")))
            .collect();
        script.extend(script_extra);
        let llm = ScriptLlm::new(script);
        let seen = llm.seen.clone();
        let telemetry = FakeTelemetry::default();
        let sessions = FakeSessions::default();
        let app = App::new(
            Box::new(llm),
            Box::new(FakeTools {
                calls: RecordedCalls::default(),
                response: "word ".repeat(words),
                subject: None,
            }),
            Box::new(sessions.clone()),
            Box::new(telemetry.clone()),
            Box::new(NullLogger),
        )
        .with_context_window(domain::WindowTable::with_overrides(vec![
            domain::WindowEntry::new("fake-model", window),
        ]));
        (app, telemetry, seen, sessions)
    }

    fn long_request() -> ExecutionRequest {
        let mut req = ExecutionRequest::new("read everything");
        req.max_turns = 200;
        req.max_tool_output_chars = 1_000_000;
        req
    }

    #[test]
    fn a_long_run_is_compacted_before_it_outgrows_the_window() {
        // 40 reads of ~1.2k tokens against a 30k window: without compaction
        // the transcript would reach ~48k.
        let (mut app, telemetry, seen, _) = long_session(vec![], 40, 1_000, 30_000);
        let result = app.execute(&ctx(), long_request()).unwrap();
        assert!(result.compactions >= 1, "{result:?}");
        assert!(kinds(&telemetry).contains(&"context_compacted".to_string()));
        assert!(kinds(&telemetry).contains(&"cache_reset".to_string()));
        // No request ever carried a transcript past the window.
        let largest = seen
            .lock()
            .unwrap()
            .iter()
            .map(|msgs| msgs.iter().map(|m| domain::estimate_tokens(m)).sum::<u64>())
            .max()
            .unwrap();
        assert!(largest < 30_000, "largest request ~{largest} tokens");
    }

    #[test]
    fn compaction_can_be_turned_off() {
        let (mut app, telemetry, _, _) = long_session(vec![], 40, 1_000, 30_000);
        app.set_context_config(ContextConfig {
            enabled: false,
            ..ContextConfig::default()
        });
        let result = app.execute(&ctx(), long_request()).unwrap();
        assert_eq!(result.compactions, 0);
        assert!(!kinds(&telemetry).contains(&"context_compacted".to_string()));
    }

    /// FR-CTX-05: history bytes change only at a compaction — between two,
    /// each request's messages are a prefix of the next one's, which is what
    /// keeps the prompt cache warm.
    #[test]
    fn earlier_messages_never_change_between_compactions() {
        let (mut app, _, seen, _) = long_session(vec![], 12, 50, 1_000_000);
        app.execute(&ctx(), long_request()).unwrap();
        let requests = seen.lock().unwrap().clone();
        for pair in requests.windows(2) {
            assert_eq!(&pair[1][..pair[0].len()], pair[0].as_slice());
        }
    }

    #[test]
    fn a_context_length_rejection_compacts_and_retries_the_step_once() {
        let rejection = "openrouter request failed (400): This endpoint's maximum context \
                         length is 20000 tokens. However, you requested about 31000 tokens";
        // 15 big reads fit the (unknown to the table) real window only after
        // compaction; the provider refuses once, then accepts.
        let (mut app, telemetry, seen, _) =
            long_session(vec![Err(rejection.into())], 15, 1_000, 10_000_000);
        let result = app.execute(&ctx(), long_request()).unwrap();
        assert!(result.compactions >= 1, "{result:?}");
        assert!(kinds(&telemetry).contains(&"context_compacted".to_string()));
        let requests = seen.lock().unwrap();
        let refused = &requests[15];
        let retried = &requests[16];
        assert!(retried.len() <= refused.len());
        assert_ne!(retried, refused, "the retry sent a compacted transcript");
    }

    #[test]
    fn a_second_rejection_in_the_same_step_is_reported() {
        let rejection =
            "anthropic request failed (400): prompt is too long: 250000 tokens > 200000 maximum";
        let (mut app, _, _, _) = long_session(
            vec![Err(rejection.into()), Err(rejection.into())],
            15,
            1_000,
            10_000_000,
        );
        let err = app.execute(&ctx(), long_request()).unwrap_err();
        assert!(
            matches!(err, AppError::Llm(ref m) if m.contains("prompt is too long")),
            "{err}"
        );
    }

    #[test]
    fn an_unrelated_provider_error_is_not_retried() {
        let (mut app, _, seen, _) =
            long_session(vec![Err("401 invalid api key".into())], 2, 10, 1_000_000);
        assert!(app.execute(&ctx(), long_request()).is_err());
        assert_eq!(seen.lock().unwrap().len(), 3, "no retry");
    }

    /// FR-CTX-07/08/11: when elision cannot reach the target, older steps
    /// are summarised — through the compaction client when one is set — and
    /// the compaction is recorded on the session.
    #[test]
    fn tier3_runs_through_the_compaction_client_and_is_recorded() {
        // Tool results under the elision threshold force Tier 3.
        let (mut app, telemetry, _, sessions) = long_session(vec![], 60, 300, 20_000);
        app.set_context_config(ContextConfig {
            elide_over_tokens: u32::MAX,
            ..ContextConfig::default()
        });
        let summariser = ScriptLlm::new(vec![Ok(vec![
            LlmEvent::Delta("## Goal\n- read the files".into()),
            LlmEvent::Finish(LlmFinish {
                reason: LlmFinishReason::Stop,
                input_tokens: 4_000,
                output_tokens: 200,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cost_usd: None,
            }),
        ])]);
        let summariser_calls = summariser.seen.clone();
        app.set_compaction_llm(Box::new(summariser));
        let result = app.execute(&ctx(), long_request()).unwrap();
        assert!(result.compactions >= 1);
        assert_eq!(
            summariser_calls.lock().unwrap().len(),
            1,
            "one summary call"
        );
        assert!(result.input_tokens >= 4_000, "the summary call is billed");
        let session = sessions.load(&result.session_id).unwrap();
        assert!(
            session.compactions.iter().any(|c| c.tier == 3),
            "{:?}",
            session.compactions
        );
        let summary = session
            .messages
            .iter()
            .find(|m| m.meta.kind == domain::MessageKind::Summary)
            .expect("a summary message");
        assert!(summary.content.contains("## Goal"));
        assert!(summary
            .content
            .contains("## Files touched (from the tool ledger)"));
        assert!(kinds(&telemetry).contains(&"llm_finish".to_string()));
    }

    #[test]
    fn a_manual_compaction_runs_every_tier_with_the_focus() {
        // A small session far below any trigger: automatic compaction
        // would leave it alone; /compact does not.
        let (mut app, telemetry, _, sessions) = long_session(vec![], 12, 50, 1_000_000);
        let result = app.execute(&ctx(), long_request()).unwrap();
        assert_eq!(result.compactions, 0);
        let summariser = ScriptLlm::new(vec![Ok(vec![
            LlmEvent::Delta("## Goal\n- read".into()),
            LlmEvent::Finish(no_usage(LlmFinishReason::Stop)),
        ])]);
        let asked = summariser.seen.clone();
        app.set_compaction_llm(Box::new(summariser));
        let record = app
            .compact_session(&result.session_id, Some("the parser bug"))
            .unwrap()
            .expect("compacted");
        assert_eq!(record.tier, 3);
        assert!(record.tokens_after < record.tokens_before);
        let prompt = asked.lock().unwrap()[0].join("\n");
        assert!(prompt.contains("Pay special attention to: the parser bug"));
        let session = sessions.load(&result.session_id).unwrap();
        assert_eq!(session.compactions.len(), 1);
        assert!(session
            .messages
            .iter()
            .any(|m| m.meta.kind == domain::MessageKind::Summary));
        assert!(kinds(&telemetry).contains(&"context_compacted".to_string()));
        assert!(app.compact_session("no-such-session", None).is_err());
    }

    #[test]
    fn tool_budgets_match_by_name_then_prefix_under_a_ceiling() {
        let b = ToolBudgets::default()
            .with_overrides(&[("shell".into(), 100), ("mcp__db__".into(), 50)]);
        assert_eq!(b.tokens_for("shell"), 100);
        assert_eq!(b.tokens_for("lsp__hover"), 2_000);
        assert_eq!(b.tokens_for("mcp__db__query"), 50, "longest prefix wins");
        assert_eq!(b.tokens_for("mcp__other__x"), 6_000);
        assert_eq!(b.tokens_for("zcode_skill"), 6_000, "the default");
        assert_eq!(b.chars_for("shell", 0), 360);
        assert_eq!(
            b.chars_for("read", 1_000),
            1_000,
            "the global cap is a ceiling"
        );
    }

    #[test]
    fn a_tools_budget_caps_its_output() {
        let mut h = harness(
            vec![
                tool_use_turn("c1", "shell", "{}"),
                vec![LlmEvent::Finish(finish(LlmFinishReason::Stop))],
            ],
            &"line of shell output\n".repeat(5_000),
        );
        h.app
            .set_tool_budgets(ToolBudgets::default().with_overrides(&[("shell".into(), 100)]));
        let mut req = ExecutionRequest::new("go");
        req.max_tool_output_chars = 1_000_000;
        let result = h.app.execute(&ctx(), req).unwrap();
        let session = h.sessions.load(&result.session_id).unwrap();
        let msg = session
            .messages
            .iter()
            .find(|m| m.role == LlmRole::Tool)
            .unwrap();
        assert!(msg.tool_result.as_ref().unwrap().content.chars().count() < 600);
    }

    #[derive(Clone, Default)]
    struct Resets(Arc<Mutex<Vec<String>>>);
    impl Emitter for Resets {
        fn emit(&mut self, ev: UiEvent) {
            if let UiEvent::CacheReset { reason } = ev {
                self.0.lock().unwrap().push(reason);
            }
        }
    }

    #[test]
    fn a_mode_change_or_model_switch_on_a_resumed_session_reports_a_cache_reset() {
        let mut h = harness(vec![], "ok");
        let resets = Resets::default();
        h.app.set_emitter(Box::new(resets.clone()));
        let first = h.app.execute(&ctx(), ExecutionRequest::new("hi")).unwrap();
        assert!(
            resets.0.lock().unwrap().is_empty(),
            "a new session resets nothing"
        );

        let mut again = ExecutionRequest::new("more");
        again.session_id = Some(first.session_id.clone());
        again.mode = AgentMode::Planning;
        h.app.execute(&ctx(), again.clone()).unwrap();
        assert_eq!(
            resets.0.lock().unwrap().as_slice(),
            ["mode changed to planning"]
        );

        h.app.set_llm(Box::new(FakeLlm::new(vec![])));
        h.app.execute(&ctx(), again).unwrap();
        assert_eq!(
            resets.0.lock().unwrap().last().unwrap(),
            "provider or model switched"
        );
    }

    #[test]
    fn the_context_breakdown_names_its_parts_and_largest_results() {
        let (mut app, _, _, _) = long_session(vec![], 6, 300, 1_000_000);
        let result = app.execute(&ctx(), long_request()).unwrap();
        let b = app.context_breakdown(&result.session_id).unwrap();
        assert!(b.system > 0 && b.tool_schemas > 0 && b.conversation > 0);
        assert!(b.tool_results > b.conversation, "{b:?}");
        assert_eq!(b.largest.len(), 5);
        assert!(b.largest[0].0.starts_with("read"), "{:?}", b.largest);
        assert_eq!(b.window, Some(1_000_000));
        assert_eq!(
            b.total(),
            b.system + b.tool_schemas + b.summaries + b.conversation + b.tool_results
        );
    }

    #[test]
    fn step_numbers_continue_across_runs_of_one_session() {
        let (mut app, _, _, sessions) = long_session(vec![], 2, 10, 1_000_000);
        let first = app.execute(&ctx(), long_request()).unwrap();
        let mut again = long_request();
        again.session_id = Some(first.session_id.clone());
        app.execute(&ctx(), again).unwrap();
        let session = sessions.load(&first.session_id).unwrap();
        let steps: Vec<u32> = session
            .messages
            .iter()
            .filter(|m| m.role == LlmRole::Assistant)
            .map(|m| m.meta.step)
            .collect();
        let mut sorted = steps.clone();
        sorted.dedup();
        assert_eq!(
            steps.len(),
            sorted.len(),
            "no step number repeats: {steps:?}"
        );
    }

    #[test]
    fn falls_back_to_the_token_heuristic_when_usage_is_absent() {
        let mut h = harness(
            vec![vec![
                LlmEvent::Delta("some words here".into()),
                LlmEvent::Finish(LlmFinish {
                    reason: LlmFinishReason::Stop,
                    input_tokens: 0,
                    output_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    cost_usd: None,
                }),
            ]],
            "ok",
        );
        let result = h.app.execute(&ctx(), ExecutionRequest::new("go")).unwrap();
        assert!(result.output_tokens > 0, "heuristic should fill the gap");
        assert!(result.input_tokens > 0);
    }

    #[test]
    fn an_unknown_models_max_tokens_request_passes_through_unchanged() {
        let mut h = harness(
            vec![vec![LlmEvent::Finish(finish(LlmFinishReason::Stop))]],
            "ok",
        );
        let mut req = ExecutionRequest::new("go");
        req.max_tokens = 202_144;
        // "fake-model" matches nothing in the built-in context-window table,
        // so the configured value must reach the provider exactly as given —
        // the behaviour before clamping existed.
        h.app.execute(&ctx(), req).unwrap();
        assert_eq!(*h.llm_max_tokens.lock().unwrap(), vec![202_144]);
    }

    #[test]
    fn a_known_models_max_tokens_reservation_is_clamped_to_its_window() {
        // A request whose configured max_tokens leaves no room for even a
        // small prompt in the model's actual window — the shape of the bug
        // this exists to prevent, just with a tighter window so the test
        // does not need to fabricate a 60K-token transcript to trigger it.
        let mut h = harness(
            vec![vec![LlmEvent::Finish(finish(LlmFinishReason::Stop))]],
            "ok",
        );
        h.app
            .set_context_window(domain::WindowTable::with_overrides(vec![
                domain::WindowEntry::new("glm-5.3-flash", 2_000),
            ]));
        let ctx = AgentContext {
            working_dir: std::path::PathBuf::from("."),
            model: "glm-5.3-flash".into(),
            env: Vec::new(),
        };
        let mut req = ExecutionRequest::new("go");
        req.max_tokens = 100_000;
        h.app.execute(&ctx, req).unwrap();
        let sent = h.llm_max_tokens.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert!(sent[0] < 100_000, "{}", sent[0]);
    }
}

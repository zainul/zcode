# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.2] - 2026-12-29

### Added — opt-in sampling settings, a tool-call loop guard and agent-run checks

All of these are off unless configured, so existing behaviour is unchanged.

- `providers[].extra_body`: a JSON object merged into every request body of
  that provider, for sampling settings such as `temperature`, `top_p`,
  `top_k` or `reasoning_effort`. Reserved fields (`model`, `messages`,
  `stream`, `tools`, `tool_choice`, `max_tokens`, `stream_options`) are
  never replaced.
- `loop_guard`: a tool call that returns the same result several times in a
  row (digits folded) gets a note appended after `warn_after` repeats, and
  the run stops after `stop_after` repeats. `loop_guard.near_repeats` also
  counts consecutive calls with no file subject whose arguments are at least
  90% alike.
- `checks.after_edit` / `--after-edit` runs a command after each step that
  changes files and appends its result to that step's tool output.
- `checks.on_finish` / `--check` runs a command when the model ends its
  turn; a failure goes back to the model, up to `checks.finish_attempts`
  times.
- `shell_full_output` keeps a failed command's stdout and says when it
  printed nothing.

## [0.7.1] - 2026-09-30

### Fixed — tool arguments with small JSON slips were refused

A model that wrote `{'pattern': '*.rs'}`, `{"pattern": **/*.rs}`, an
unquoted key or a trailing comma got `arguments must be a JSON object:
expected value at line 1 column 13` and, unable to see what it had sent,
often repeated it. Native and LSP tool arguments that fail strict parsing
are now mended when the slip is unambiguous (single quotes, bare keys, bare
values, trailing commas); otherwise the error quotes what was sent and shows
a correct example.

## [0.7.0] - 2026-09-30

**Context efficiency (PRD-CTX-EFF-003).** The three phases the PRD planned
as v0.7–v0.9 ship together here: token accounting and prompt caching,
ripgrep search and discovery filtering, output shaping and safe edits,
automatic compaction, LSP addressing and diagnostics, the tree-sitter code
index with its tools and repo map, `edit_symbol`, and the lazy LSP pool.
What was measured, where the implementation departs from the task
documents, and what still needs provider keys (the live token evaluation)
is recorded in `docs/prd/context-efficiency/code-review.md`.

### Added — `/compact`, `zcode session compact`, `--no-compact`, `zcode ignore check` (FR-CTX-12, FR-FILTER-07)

`/compact [focus]` in the TUI and `zcode session compact <id> [--focus
TEXT]` compact a session now: every tier, down as far as the protected set
allows, with the focus passed to the summariser. They archive, record and
report exactly like automatic compaction. `/compact` waits for the running
turn. `--no-compact` on `run`/`repl` turns off automatic compaction *and*
the compact-and-retry after a context-length rejection;
`context.compaction = false` alone leaves the retry on. `zcode ignore check
<path>` says whether discovery sees a path and, if not, the rule and where
it is written — `excluded by *.log (.gitignore:2)`, now with the ignore
file's line.

### Changed — language servers are pooled and started on demand (FR-LSP-08, 10..12)

The "first server that starts wins" rule is gone. `LspPool` holds one server
per language (JS and TS share `typescript-language-server`), starts it the
first time a request names a file of that language, keeps at most
`lsp.max_servers` (3) running — the least recently used makes room — and
stops one after `lsp.idle_shutdown_s` (600 s) unused, replaying its open
documents from disk if it is needed again. Nothing starts at launch, so
every installed default server is now offered (the detected language goes
first); a monorepo gets one per language. Queries without a file
(`workspace/symbol`, all-document diagnostics) ask only running servers. A
server that fails to start is remembered and named in the error.

While a server reports indexing progress, `goto_definition`, `find_references`
and `hover` answer from the code index, labelled `(from code index —
language server still indexing: 43%)`, or say to retry — they no longer
wait out the request timeout. `lsp__rename_symbol` takes `apply: true`:
the edits are converted from UTF-16 columns to bytes, every file is staged
to a temporary sibling, and only then are they swapped in; a staging failure
changes nothing. After any edit (`write`, `str_replace_editor`,
`apply_patch`, `edit_symbol`, an applied rename) to a file a running server
covers, the result lists the errors the edit introduced — an error already
there, moved by the edit, is not repeated — waiting at most 3 s
(`lsp.diagnostics_on_edit`).

### Added — `edit_symbol` (FR-EDIT-01..05, 09)

Edit a definition by name — `replace` (including its doc comments,
attributes and decorators), `replace_body` (signature kept; bare statements
are wrapped in the file's braces), `insert_before`, `insert_after`,
`delete` — without reading or resending the rest of the file. The target is
found by parsing the file's current text, never the index's stored spans,
so an index that missed an outside change cannot misplace the edit. The
content is re-indented to the file's own style (tabs, or the space width
detected by GCD) and CRLF files stay CRLF. The edit is re-parsed and refused
— nothing written — if it adds syntax errors (`edit.syntax_check = "reject"
| "warn" | "off"`); a file that was already broken can still be edited. An
unknown name lists the nearest ones; an ambiguous one lists candidates and
takes `line`. The result is the header and the seams only. Write-class:
denied in `planning`, and offered only when the index is on.

### Added — `outline`, `symbols`, `related`, and the repo map (FR-INDEX-05..09)

Three read-only tools on the code index, registered after `grep` (the order
is pinned: it heads every cached prefix). `outline` lists a file's
definitions — signatures cut at the body, spans right-aligned — or the
top-level definitions of each file in a directory. Over this workspace's
larger sources and the eval fixtures an outline costs 12.4% of reading the
same files. `symbols` finds definitions by name (exact, prefix, substring,
subsequence; `Type::method` narrows to a container). `related` gives a
file's imports and importers, or a symbol's definitions and name-based
references, pointing at `lsp__find_references` for exact ones. Without an
index (or a grammar) they answer from a labelled regex/grep fallback; while
the index builds they say so.

The repo map: files ranked by a personalised PageRank over "mentions a name
defined there" (common names down-weighted, prompt words boosting matching
paths and definitions), rendered as top-level signatures within
`index.repo_map_tokens` (1,024; 0 = off). It is decided once per session
and frozen into the system message — `Some("")` records "none" — so a
resumed session's prefix never changes. Projects under 200 indexed files get
no map. A cold first session waits at most 1.5 s for the index and otherwise
takes a partial map, marked as such.

`read`'s large-file guard now appends an outline of the definitions it did
not show. LSP tools addressed by `symbol` resolve through the index first,
preferring a type over its `impl` block, and ask the server only when the
index does not know the name. The mode prompts mention the new tools.

### Added — code index (FR-INDEX-01..04, 10, 11; FR-FILTER-06)

New crate `infra-index`: a tree-sitter index of definitions, imports and
identifier occurrences for Rust, Go, TypeScript/TSX (and JS) and Python, each
grammar behind its own cargo feature. It builds on a `zcode-index` thread
and never delays the first request; queries answer from partial data while
`IndexState::Building`. The store is a small versioned binary file at
`.zcode/index/v1/index.zcix`, written atomically and discarded (then rebuilt)
on any corruption or extractor change. Rebuilds are incremental — a file is
re-read only when its mtime or size moved and re-parsed only when its FNV-1a
hash changed. Freshness: zcode's own writes re-index synchronously, a query
re-checks the files it is about to return, and each turn starts with a
stat-only rescan. Generated, minified, binary and oversized files are
recorded as skipped; a parse is cut off after 500 ms. `zcode index
status|rebuild|clear`, `--no-index` on `run`/`repl`, `index.enabled = false`.

Measured (release, 10k synthetic Rust files, 80k definitions): cold build
1.1 s, warm start 0.1 s, heap 20 MB (budget 25 MB), symbol query ≈ 3.5 ms.
Signatures are not stored — reading the name's line back from the file for
the few results a query returns took the heap from 30 MB to 20 MB.

The index reaches the tools through `domain::CodeIndexPort`, so `tools` does
not depend on `infra-index`; the `code-index` feature lives on the CLI,
which spawns it (a departure from task-32's `tools/code-index` feature).

### Added — prompt-cache TTL policy (FR-CACHE-07, 08, 10)

`[cache] ttl = "auto" | "5m" | "1h"` (default `auto`). In the TUI, where a
person reads and types between prompts for longer than the five-minute cache
lives, `auto` keeps the stable head — tools and system prompt — for an hour
and the moving conversation for five minutes; headless runs, whose requests
follow each other within seconds, use five minutes throughout (one-hour
writes cost 2× instead of 1.25×). If a gateway rejects the one-hour `ttl`,
the client drops it for the rest of the process and retries once, reporting
the downgrade as a retry. `[cache] markers = "auto" | "on" | "off"`
overrides the model-family rule for OpenAI-shaped routes. Switching mode on a
resumed session, or switching provider or model, now says the prompt cache
starts over. Ollama requests carry `keep_alive` (`[cache] ollama_keep_alive`,
default `30m`) so the model and its prefix cache stay loaded.

### Added — per-tool output budgets (FR-READ-06)

Each tool's output is capped by its own budget in tokens — `shell` 6k,
`read` 8k, `grep` 3k, `glob` and `list_dir` 1.5k, `lsp__*` 2k, `mcp__*` 6k,
6k otherwise — overridable per tool or prefix under `[context.tool_budgets]`.
`max_tool_output_chars` remains a hard ceiling over all of them.

### Added — `/context`, and cache figures in `/cost` (FR-BUDGET-05, 06)

`/context` breaks the live context down into system prompt, tool schemas,
summaries, conversation and tool results, names the five largest results and
the step they came from, and shows how much of the window is free. `/cost`
now shows cache reads and writes separately, the hit ratio, and what the cache
saved against sending the cached prompt at the full input rate (`n/a` for an
unpriced model). The run report counts shell commands that were searches —
how often search went around the `grep` tool.

### Changed — LSP tools take a symbol name or a 1-based position (FR-LSP-05, 06)

**Behaviour change for the model-facing schema.** `lsp__goto_definition`,
`lsp__find_references`, `lsp__hover` and `lsp__rename_symbol` now accept
`symbol: "AgentLoop::execute"` (resolved through `workspace/symbol`, landing
on the name itself), or `path` + `line` + `column`, both **1-based** — the
convention every other zcode tool uses; `character` is still accepted, as a
1-based alias. Asking for 0-based coordinates meant the model had to read the
file first, so the semantic tools cost *more* than reading and went unused.
A missing `line` used to default silently to 0; it is now an error saying to
give the symbol instead. An ambiguous name lists its candidates. Columns are
converted to and from UTF-16, as the protocol requires, so positions are
right on lines with non-ASCII text.

Results are compact: paths relative to the project with the source line
(`src/app.rs:386:8  fn execute(&mut self, …)`), references grouped by file
and capped at 50, hover text without markdown fences, rename advice as a
per-file count — instead of `file:///…` URIs.

### Added — `lsp__diagnostics` (FR-LSP-07)

A read-only tool returning the language server's errors (or warnings, or
all, with `severity`) for one file or every file touched this session, as
`path:line:col  error[E0308]  message` — much cheaper than a build log after
an edit. It uses pull diagnostics where the server supports them and
otherwise waits for published ones to settle, taking only a report newer than
the file's last change.

### Fixed — the LSP client ignored everything that was not its own response

Server→client requests (`workspace/configuration`, progress creation,
capability registration) were skipped, which can stall a server that waits
for the reply; they are now answered. Published diagnostics and `$/progress`
were discarded; they are now kept. Files the agent reads are opened on the
server, so references and diagnostics cover them.

### Added — older steps are summarised when eliding is not enough (FR-CTX-07, 08)

The third compaction tier: when superseding and eliding still leave the
context above target, the oldest unprotected run of steps (at least two, cut
only at step boundaries) is replaced by one session summary — Goal,
constraints, decisions, work done, current state, next steps, open questions —
written by the model from a plain-text rendering of those steps, which the
prompt tells it to treat as data. Its **Files touched** section is written by
the engine from the tool ledger, never by the model (a model's own version is
discarded), so the record of what was read and changed cannot be invented.
`context.compaction_model = "<provider>/<model>"` sends summaries to a
cheaper model (resolved like `--model`, so a bad value fails at startup); the
summary call is billed and reported like any other. A failed summary is a
note, never a failed run: the other tiers still apply.

### Added — compaction is durable and visible (FR-CTX-11, 13)

Session files move to **schema version 2**: each compaction is recorded
(step, tier, tokens before and after), and every message compaction replaced
is appended to `.zcode/sessions/<id>.archive.jsonl` *before* the checkpoint
that drops it, so a crash leaves the archive a superset. `zcode session
export --full` inlines the archive and `session import` restores it; a fork
keeps it. v1 files load unchanged; a file from a newer zcode is refused with
a message saying to upgrade rather than misread. The TUI status bar shows
how full the context is (`ctx 62%`, yellow from 60%, red from 75%, or
`ctx 84.0k` for an unknown window) and each compaction appears as a note.

### Added — the conversation is compacted before it outgrows the window (FR-CTX-01..06, 09, 10)

A transcript used to grow until the turn cap or a context-length error: every
file ever read stayed in it, re-sent on every step. A context manager now
runs before each provider call. When the live context reaches 75% of the
model's window (`context.compact_at`; 96k tokens when the window is unknown)
it compacts down to 45% (`compact_target`) — hysteresis, so compactions are
rare and the prompt-cache reset each one causes is paid for over many steps.
It works cheapest-first:

1. **Supersession** — a file read that was later read again (the same or a
   wider range), or later modified; a search or listing repeated verbatim;
   diagnostics followed by newer ones. The newer copy is already in context,
   so nothing is lost.
2. **Elision** — large old tool output becomes a one-line stub saying what it
   was, how big, how it began, and where its full text is (it is spilled to
   `.zcode/spill/` first); the file content of old `write`/`patch` calls
   becomes a line count, the arguments staying valid JSON.

The system prompt, the task, the latest message and the last
`keep_recent_steps` (6) steps are never touched, and every rewritten
transcript is validated — each tool call answered exactly once, in order —
before it is sent; a compaction that would break it is undone. When the
window is nearly full anyway, an emergency pass reaches into the recent steps,
sparing only the latest.

When a provider still refuses a prompt as too long, the engine learns the
window it named, compacts, and retries that step once instead of ending the
run. Compactions are reported (`context_compacted` and `cache_reset`
telemetry; a note in the TUI and headless output) and archived (the session
store's new `archive` hook; persisted in the next release step). On a
161k-token transcript tiers 1–2 take under a millisecond.

Step numbers now continue across runs of one session instead of restarting
at 1, so a stub that cites a step is unambiguous.

### Changed — `str_replace` refuses an ambiguous match instead of editing the first (FR-EDIT-06)

**Behaviour change.** When `old_str` matched several places, v0.6 edited the
first and mentioned the count afterwards — so an ambiguous edit could land in
the wrong place, and the model learned so only after the fact. It is now an
error listing the matching lines, and nothing is written. Pass
`replace_all: true` to replace every match, and `expected_replacements: N` to
refuse the edit unless exactly N matches were found.

### Added — forgiving matching, with disclosure, and a closest-region hint (FR-EDIT-07)

When `old_str` is not found exactly, one retry tolerates indentation and
trailing-whitespace drift (the same block, uniformly re-indented); the
replacement is re-indented to the file's and the result says
`(matched with whitespace normalisation)`. When nothing matches, the error
shows the most similar region of the file with line numbers, so the model
can retry without reading the whole file again.

### Changed — edit results never echo files (FR-EDIT-02/08)

`str_replace` returns the lines around each change (at most three seams),
`write` a line diffstat (`wrote f.rs: 412 → 430 lines (+31 −13)`, with a
nudge towards `str_replace_editor` when an existing file of more than 200
lines was rewritten whole), and `apply_patch` a per-file diffstat
(`M src/a.rs +12 −3`).

### Fixed — `apply_patch` edits were never synced to the language server

Only `write` and `str_replace` pushed new text to the language server, so
after an `apply_patch` it answered from stale contents. Every write path now
records what it wrote and the registry syncs each file, every file of a
multi-file patch included (FR-LSP-09).

### Changed — `read` returns line ranges with line numbers (FR-READ-01..04)

`read` takes `offset` (1-based) and `limit`, and every line it returns
carries its number (`  42│…`) — the same numbers `grep` reports, so a hit can
be read with `offset` and no counting. A file longer than `read.default_limit`
(400 lines) read without a range returns its first 400 lines and a footer
saying how to get the rest, instead of all of it; a range that stops short of
the end names the next offset. Binary files are refused with their size, lines
over 2 000 characters are clipped, and `str_replace_editor view` accepts
`view_range: [start, end]` (`-1` = end of file) through the same reader.

### Changed — long tool output keeps its end, and is kept in full on disk (FR-READ-05/07)

Output over `max_tool_output_chars` used to keep only its head — but compiler
errors and test summaries come *last*, so the part the model needed was the
part cut, and it re-ran the command to see it. Now the first 40% and last 60%
of the budget are kept, cut at line breaks, with a marker counting what was
omitted. The full output is written to `.zcode/spill/<session>/<call>.txt`
and the marker names that path, so the model can `grep` or `read` the rest;
spill directories are pruned after `context.spill_ttl_days` (7). A failed
spill never fails the run.

### Added — `grep` and `glob` tools on ripgrep's engine, in every mode (FR-SEARCH, FR-GLOB)

Until now the only way to search was `shell` — refused in `planning` and
`editing` mode, so two of the three modes could only find code by reading
files whole. `grep` and `glob` are native, read-only tools built on
ripgrep's own crates (`ignore`, `grep-searcher`, `grep-regex`, `globset`),
embedded rather than shelled out to: no install, not subject to the shell
allowlist, and deterministic output. `grep` starts cheap (`output: files` —
paths and counts) and pages (`offset`), shows matches with a 1-based line
gutter that `read` can address, windows minified lines around the match,
skips binary and oversized files and says so, and is interrupted by Ctrl-C.
On a 20 000-file tree it runs at 1.04× the `rg` binary's time.

### Changed — discovery never shows `node_modules`, build output or secrets (FR-FILTER)

`grep`, `glob`, `list_dir` and (later) the code index share one discovery
filter: built-in excludes (dependency trees, VCS metadata, build output,
caches, lockfiles, binaries), `.gitignore`/`.ignore`/global excludes — even
outside a git repository — `.zcodeignore`, and new `[context] exclude` /
`include` config (both accumulate across config layers). Secret-shaped files
(`.env`, `*.pem`, `id_rsa*`, …) are excluded from discovery; `.env.example`
is not. Filters shape discovery, never explicit access: naming a path inside
`node_modules` still works. A `glob` argument narrows a search and cannot
re-admit a gitignored file.

`list_dir` now renders a filtered tree (`depth` 1–4), shows excluded
directories collapsed as `node_modules/  (excluded)` so the model knows they
exist, summarises directories with more than 50 entries, and caps output at
200 lines. `str_replace_editor`'s `list_dir` command shares it.

### Added — configuration for the context-efficiency milestone

New `[context]`, `[search]`, `[index]`, `[read]`, `[edit]` and `[cache]`
sections and `[lsp] max_servers / idle_shutdown_s / diagnostics_on_edit`,
with `ZCODE_*` overrides and validation that names the offending key. `zcode
config` prints the effective values.

### Fixed — config tests raced on the process environment

Twenty-six `infra-config` tests read the `ZCODE_*` layer through `load()`
without taking the environment lock, and failed intermittently when a
concurrent test had set `ZCODE_PROVIDER`.

### Added — the whole conversation is now prompt-cached, not just the system prompt (FR-CACHE-01..06)

On Anthropic routes v0.6 placed `cache_control` on the system prompt and the
last tool only, so every step re-billed the *entire* transcript at the full
input rate — the part of the request that grows. Requests now carry four
breakpoints: tools, system, the end of this request, and exactly where the
previous request ended. A breakpoint on a position already written is a
guaranteed read, so the API's 20-block lookback can never miss however many
blocks a step appended (technical plan CE-DQ6). A golden test builds a
growing session through every request builder and asserts that, markers
aside, each request is a byte prefix of the next — the property caching
depends on and the one a later change is most likely to break silently.

OpenAI-shaped routes now decide whether to send markers from the model id
(`claude`/`anthropic/`/`gemini` need them; OpenAI and DeepSeek cache
automatically) instead of a flag hardwired on for OpenRouter. Markers now sit
on content parts, where OpenRouter documents them — v0.6 attached them to the
message object. On a marked route every message is rendered as a part array
from the start: converting only the marked one made the same message change
shape as the breakpoint moved on, which is itself a cache miss (caught by the
prefix test). OpenAI requests carry `prompt_cache_key` set to the session id.
MCP tools are listed sorted by name, so a server's discovery order cannot
change the cached prefix.

### Changed — cache reads and writes are reported separately (FR-CACHE-04/05)

`LlmFinish`, telemetry events and the run report split `cache_tokens` into
`cache_read_tokens` and `cache_write_tokens`. Reads bill at the model's cache
rate, writes at 1.25× the input rate (2× for the one-hour cache); the single
v0.6 figure made both the cost estimate and the hit rate unknowable. The
JSONL keeps a `cache_tokens` field (their sum) for one release; it is
deprecated. The `opencode` translation now fills `tokens.cache.write`
instead of hardcoding 0. DeepSeek's `prompt_cache_hit_tokens` is read.

### Fixed — Anthropic cache usage was double-counted

Anthropic's `message_delta` usage is cumulative and, on current API
versions, repeats the input-side fields `message_start` already reported.
v0.6 *added* the two, doubling every cache token (and adding one to the
output count). Each field is now the maximum of the two reports. The decoder
no longer reads `cache_creation_output_tokens`, which is not a documented
field.

### Added — a token ledger (FR-BUDGET-01..04)

Every `tool_result` event carries `tokens_est`, `chars`, `category` (which
stage of discover → locate → inspect → change → verify it belongs to) and
`spilled`. The run report gains `ledger` (tokens by tool and by category),
`context` (peak live context and its share of the window) and `cache` (reads,
writes, hit ratio) sections; every existing key is unchanged.

### Fixed — tool results were invisible to the context-window estimate

The prompt-size estimate summed each message's `content` — but tool results
live in `tool_result.content` and tool-call arguments in `tool_calls`, so the
one kind of message most likely to be large counted as zero. The window
clamp could therefore reserve output room the prompt had already used. The
estimate now covers all three, and is anchored on the provider's own report
of the last prompt's size with only newer messages estimated. The estimator
itself changed from `words × 4` to a character heuristic calibrated per
session against provider reports (MAPE ~15% against cl100k on the committed
fixtures, down from an undercount on code).

### Added — `zcode-evals`, a token-efficiency evaluation harness (FR-BUDGET-07)

`evals/` runs the built binary over a 24-task corpus (four repositories × six
task categories), grades each run, and compares result files against the
milestone's targets and guardrails; `make eval-tokens` is a hermetic replay
self-test. `ZCODE_LLM_RECORD=<dir>` / `ZCODE_LLM_REPLAY=<dir>` record and
replay provider traffic by call sequence. See `evals/README.md`.

## [0.6.0] - 2026-09-11

### Added — `meridian` provider: bridge a Claude Max/Team/Enterprise subscription

[Meridian](https://github.com/rynfar/meridian) is a local proxy that
translates Claude Agent SDK output into the standard Anthropic
`/v1/messages` wire format, letting a Claude subscription (not an API key)
back any tool that speaks that protocol. Since the wire format is identical
to `anthropic`'s, `Provider::Meridian` reuses `AnthropicLlm` outright rather
than growing a client of its own — it differs only in its default endpoint
(`http://127.0.0.1:3456/v1/messages`, Meridian's default bind address) and in
`requires_api_key` being `false`: Meridian authenticates through its own
OAuth session (`claude login` / `meridian setup`, run outside zcode) and does
not validate the `x-api-key` header's value. `ZCODE_MERIDIAN_API_KEY` is
still honoured if set, for parity with every other provider and for anyone
running Meridian behind something that does check the header. `--provider
meridian` (or a `[[providers]]` profile of that kind) is enough to switch —
no other configuration is required with Meridian running on its default port.

## [0.5.0] - 2026-09-07

### Added — `max_tokens` is now clamped to what the model's window actually has room for

`max_tokens` is a reservation, not a target: a provider requires prompt
tokens + `max_tokens` to fit inside the context window before it accepts the
request at all, regardless of how many tokens the model goes on to generate.
A value sized for one model — or left unchanged as a long session's
transcript grows — could silently reserve more of a smaller window than was
left, turning an ordinary tool result into a 400 that reads like the
codebase was too big to understand, when the actual cause was the
reservation itself.

`domain::context_window::WindowTable` (new, stdlib-only, same shape as
`domain::pricing::PriceTable`) carries known per-model window sizes and
clamps each step's `max_tokens` to `window - estimated prompt - safety
margin`, floored so a turn can never be asked for near-zero tokens. An
unknown model is sent exactly what was configured, unclamped — no data beats
guessed data. `[[context_window]]` in the config file overrides or extends
the built-in table, the same way `[[pricing]]` does; `zcode config` now
prints whether the active model's window is known. `domain::pricing` and
`domain::context_window` now share one model-id normaliser
(`domain::model_id::normalize`) so a model can never be priced under one
spelling and window-clamped under another.

### Added — a provider's own context-length rejection now self-corrects instead of failing

The static `WindowTable` above is a best-effort guess for models it
recognises and a pass-through for ones it does not — neither is a source of
truth. The provider enforcing the limit for the exact request is, and it
already says so in the 400 it sends back (OpenRouter: `"...maximum context
length is N tokens..."`).

`OpenAiShapeLlm` (the OpenAI-wire-shape client behind `openai`, `openrouter`,
`deepseek` and `vllm`/`openai-compatible`/`lm-studio`) now parses that figure
with the new `domain::context_window::parse_window_from_error`, learns it
into its own `WindowTable` (`WindowTable::learn`), resends the same request
once with a corrected `max_tokens` — no backoff, this is not a transient
failure — and reports it to the rest of the run as a new
`LlmEvent::LearnedContextWindow`, which `App::execute` folds into its own
table so every remaining step of a long session benefits, not just the call
that triggered it. The learned figure is also written to
`.zcode/context_window_cache.json` (`infra_llm::load_window_cache` /
`record_window_cache`, best-effort — a failed write never fails the
already-succeeded request) so the *next* process starts out correct too.
`cli::resolve_context_window` merges the three sources in one fixed order —
a hand-written `[[context_window]]` entry always outranks a learned one,
which always outranks the built-in table. Anthropic-direct and Ollama are
unchanged; nothing in the project's own `providers` list currently uses
either.

## [0.4.1] - 2026-09-02

### Fixed — the release workflow's Windows leg failed before it could build

Two independent breaks in `.github/workflows/release.yml`, both only visible
on `windows-latest`:

- The checksum step hardcoded `shasum` (macOS/system Perl) first, which does
  not exist on Windows' bash — `shasum: command not found`, exit 127, after
  the binary had already built. `scripts/package-release.sh` had the same
  ordering. Both now prefer `sha256sum` (coreutils, present on Linux and in
  Git-for-Windows' bash) and fall back to `shasum`, so no single runner's
  toolchain is assumed.
- `.zcode/reports/*.json` and `.zcode/sessions/*.json` were committed before
  `/.zcode/` was added to `.gitignore` and never removed from the index; the
  report filenames carry a `:` from their ISO8601 timestamp, which
  `actions/checkout@v4` cannot write on Windows — `git.exe` failed with
  "invalid path", exit 128, before checkout even finished. Untracked (not
  deleted locally); `.gitignore` already keeps new runtime state out.

### Fixed — `from_config_builds_the_native_tool_set` depended on host state

`Config::skills_dirs()` always includes the machine-wide
`~/.config/zcode/skills` root alongside the project one, and the test
registered no skill in its own tempdir — so it only passed on a machine that
happened to have skills installed there, and failed on every clean CI runner
(v0.4.0's own release workflow included). The test now plants a skill in its
own project directory, making the assertion independent of host state.

### Fixed — a network error dropped mid-stream ended the turn instead of retrying

`send_with_retry` only retries a failed *connect* — before a response body
starts streaming. Once a request got a `200` and streaming began, a dropped
connection (an I/O error reading the body) or a provider reporting failure
in-band instead of via HTTP status (OpenRouter's
`{"error":{"message":"Network connection lost."}}` mid-stream, the case that
surfaced this) had no retry path at all: the error reached
`AgentLoop::execute`'s `?` and ended the run outright — fatal for an
unattended agent. `ResilientStream` (`crates/infra/llm/src/lib.rs`) now wraps
each provider's decoded event stream and, on a message that looks like a
transient connectivity failure, reopens the whole request — same
backoff/`RetryNotice` machinery as a failed connect — as long as nothing from
the failed attempt has reached the caller yet; past that point, restarting
would duplicate already-emitted content, so a failure is still reported as
before.

## [0.4.0] - 2026-09-02

### Added — release workflow that builds and publishes platform binaries

`.github/workflows/release.yml` triggers on the `vX.Y.Z` tag that
`scripts/release.sh tag --push` creates, runs `make ci` against the tagged
commit, then builds `zcode` for Linux x86_64, macOS x86_64/aarch64, and
Windows x86_64 — every target native to its runner, so no `cross`/Docker
toolchain is needed — and uploads the packaged archives plus `.sha256`
checksums to the tag's GitHub release, creating it if `scripts/release.sh tag`
was run without `gh` on the releaser's `PATH`. The changelog-section extraction
used for release notes moved out of `scripts/release.sh` into
`scripts/changelog-notes.sh` so the workflow and the local script render the
same notes from one place instead of two copies of the same `awk` drifting
apart.

`scripts/package-release.sh` builds and packages the same archive shape
(staged dir → `.tar.gz`/`.zip` + `.sha256`) locally, without a tag push or a
CI wait: every target native to the host — both `apple-darwin` arches from
any Mac, the host's own arch on Linux — with no extra args, and falls back to
`cross` (Docker) for a non-native target when it's on `PATH`, or skips with a
pointer to the workflow when it isn't.

### Changed — `zcode --version`/`-V` now includes the commit

Previously `--version` (clap's built-in flag) printed only the crate version,
e.g. `zcode 0.3.0` — identical across every build of a release and useless for
telling a downloaded binary apart from a stale one already on `$PATH`. It now
renders `zcode 0.3.0 (5b73a2e)` (or `-dirty` for an uncommitted build, same
suffix `zcode version` already used), built at compile time from the same
`VERGEN_GIX_SHA` the `version` subcommand reads, so checking a binary against
a release no longer requires running `zcode version` specifically.

## [0.3.0] - 2026-09-02

### Fixed — `default_caps_match_prd` regression test out of sync with defaults

`DEFAULT_MAX_TURNS` (20 → 220) and `DEFAULT_MAX_TOOL_OUTPUT_CHARS` (16000 →
32000) changed in the same commit that raised `DEFAULT_TIMEOUT_MS`, but the
regression test pinning `Config::default()` was never updated, so
`cargo test -p infra-config` had been failing on `main` since. 220 turns gives
a long agentic run (edit, run tests, read the failure, edit again) room to
keep working instead of failing on turn count before the task is actually
stuck; the test and the docs (`02-configuration.md`, `03-first-task.md`,
`12-configuration-reference.md`, `07-tools-and-safety.md`) now match the real
defaults.

### Added — `cargo install --git` as a second rtk auto-installer, for Linux

Auto-install was Homebrew-only, which left every Ubuntu/Linux machine without
Homebrew failing with `no supported package manager` even when a Rust
toolchain (which zcode itself needs to build) was right there. `tools::rtk`
now also tries `cargo install --git https://github.com/rtk-ai/rtk rtk` when
`brew` is not on `PATH`. It must be `--git` at the upstream repository, never
plain `cargo install rtk`: that name on crates.io belongs to an unrelated
crate (Rust Type Kit), and `--git` compiles the pinned upstream source
directly rather than running an installer script, keeping the same "never
pipe the network into a shell" guarantee Homebrew-only install already gave.
`INSTALL_TIMEOUT` moved from 180s to 300s, since compiling from source is
legitimately slower than fetching a Homebrew bottle.

### Changed — default `timeout_ms` raised from 60s to 6 minutes

The provider HTTP timeout covers the *whole* streamed response, not just the
time to first byte (`infra-llm::build_client`). 60s was tight enough to clip a
long reasoning pass or a large tool-heavy turn on a slower model mid-stream,
which read as a hung request rather than the timeout it was. The new default,
`DEFAULT_TIMEOUT_MS` in `infra-config`, is 360000 (6 minutes); `timeout_ms` in
the config file and `ZCODE_TIMEOUT_MS` still override it either way.

### Added — `--model` / `-m`, as `<provider>/<model>`

The model was settable in the config file and through `ZCODE_MODEL`; trying one
for a single run meant editing a file or exporting a variable. It is now a flag
on `zcode run` and `zcode repl`, in the spelling opencode and most agent CLIs
use:

```sh
zcode run -m openrouter/z-ai/glm-4.6 "explain this"
zcode --model anthropic/claude-sonnet-4-5
```

**Split at the first `/`: the leading segment is the provider, everything after
it is the model id**, slashes and all — which is exactly how OpenRouter spells
`z-ai/glm-4.6`. The provider is either an entry in your `providers` array or a
built-in kind, and it is selected before the model is applied, so the flag
outranks the model that profile carries.

The split is unconditional. A leading segment that names no provider is an
error that spells out the fix rather than being folded back into the id:

```
zcode: unknown provider `z-ai` in `z-ai/glm-4.6` — a model is written
`<provider>/<model>`. If `z-ai/glm-4.6` is the model id, name the provider too:
`openrouter/z-ai/glm-4.6`. Configured: primary, backup, local; built in: …
```

Guessing was the alternative, and it was worse: reading the prefix as a
provider only when it happened to name one made an argument's meaning depend on
what the config declared, so adding a `providers` entry could silently redirect
a command that had worked for months.

The one shorthand is a value with **no** `/` at all — an id on the provider
already selected, which cannot be mistaken for a pair:

```sh
zcode run -m gpt-4o-mini "…"          # same endpoint, different model
```

`--provider` and `--model` may both name a provider. Agreeing is fine;
disagreeing is refused rather than letting one of them silently win.

The config's `model` key and `ZCODE_MODEL` are unchanged and never split — they
sit next to a `provider` key, and `providers` is where a file names an endpoint.

### Fixed — the bare invocation takes the flags it was documented to take

`zcode --provider local` was in the guide and had never parsed: the flags lived
on `zcode repl` only, while the bare command — the normal way to open the TUI —
accepted none. `--mode`, `--provider`, `--model`, `--session` and `--config`
now work on both spellings.

A flag written *before* a subcommand (`zcode --mode planning run "…"`) parses
onto the bare form, where nothing reads it. That is now a usage error rather
than a run with the mode silently dropped.

### Added — a run of tool calls folds into one line

A long session was mostly tool rows. A run of consecutive calls now collapses
once every call in it has settled:

```
11:14:33  zcode
  Running that for you now.
  ▸ tools used · 1 call · 58ms
```

Click the header to open it, click again to fold; `Ctrl-T` does every run at
once. **Work in flight is never folded** — hiding the only thing on screen that
is changing would be exactly the wrong moment to do it — so the calls behind
the answer being written are always visible, and fold themselves when done.

**A run that failed also stays open.** A header reading "1 failed" would say
something went wrong while hiding what — the worst of both. The error is the
text you have to act on, so it stays on screen; folding it is a choice you can
still make by hand, and the header then counts it and turns red.

A folded header carries what you need to decide whether to open it: the number
of calls, how long they took, and how many failed.

Dragging across a header selects it rather than folding, or it would be the one
line in the pane you could not copy.

Runs are identified by an id assigned when the call is recorded, not by
position, so folding survives entries dropping off the front of a long
timeline.

### Fixed — a drag across blank space no longer warns

Selecting a region with no text in it reported `could not copy: nothing
selected`. It now does nothing, quietly, because that is what happened.

### Fixed — `zcode … | head` panicked instead of exiting

```
thread 'main' panicked at library/std/src/io/stdio.rs:
failed printing to stdout: Broken pipe (os error 32)
```

Rust sets `SIGPIPE` to ignored at startup, so a write to a closed pipe returns
`EPIPE` and `println!` turns that into a panic. `zcode config | head -1`
reproduced it exactly — and when the agent ran such a pipeline through the
shell tool, the panic landed in the tool result, on top of whatever the command
had actually said.

Restoring the default signal disposition is the one-line fix and needs
`unsafe`, which this workspace forbids. Stdout is routed through `cli::out`
instead: a broken pipe ends the program quietly with status 0, which is what
every other Unix tool does — `head` exiting after one line is a completed
pipeline, not a failure. Anything else is still reported, on stderr, which may
still be a terminal when stdout is not.

### Changed — a tool row shows what ran, not what came back

A successful shell row read `total 32` — the first line of the output — where
it should say which command produced it. The row now keeps the invocation it
was annotated with:

```
  └ ✔ 11:01:09  ❯ shell  ls -lah                                          39ms
```

A **failure** still replaces it with the error, because that is the thing to
act on, and the row carries the tool name either way. A call that reports no
arguments still falls back to its result, so nothing is left blank.

### Changed — the caret follows the pointer

Clicking into the conversation now puts the cursor on the cell you clicked, so
the pane you are selecting from is the one showing a cursor. Typing, or Esc,
brings it back to the prompt. It used to blink in the prompt while you dragged
through the transcript, pointing at the wrong place entirely.

### Fixed — token and cost display read `0 in / 0 out · n/a` on a paid model

Three separate bugs, all visible in one status bar:

**Usage was only reported when the turn ended.** `UiEvent::Finish` is emitted
once, on the step that produces the final answer. A turn that calls tools runs
for many steps — each one already billed — so the bar read `0 in / 0 out`
through minutes of spending. There is now a `UiEvent::Usage` after *every*
provider call, carrying the turn's running totals. Mid-turn now reads
`2280 in / 71 out  │  $0.0002` where it used to read zero.

The totals are reconciled rather than accumulated: the engine sends running
totals, so adding each report whole would count step 1 seven times over by
step 7, and the final result would then count everything twice again.

**Cost came only from a local price table.** `z-ai/glm-5.3-flash` is not in it,
so a real charge rendered as `n/a`. OpenRouter reports `usage.cost` on every
response — exact, for the model actually served, at the rate actually charged —
and zcode now reads it and prefers it over the estimate. The table remains the
fallback for providers that report nothing. A reported `0.0` is kept as "free"
rather than mistaken for "not reported".

**`base_url` was ignored for `openrouter`, `anthropic` and `deepseek`.** Those
three clients hardcoded their endpoints, so a configured override did nothing —
while `zcode config` printed it back as the endpoint in use. Pointing OpenRouter
at a gateway, a proxy, or a local stub silently talked to `openrouter.ai`
instead. All providers now honour `base_url`, and a URL ending in `/v1` still
gets `/chat/completions` appended.

### Added — `lmstudio` provider kind

LM Studio's local server, as its own kind rather than an `openai-compatible`
entry that has to spell out the URL:

```json
{ "name": "local", "kind": "lmstudio", "model": "qwen/qwen3.5-9b" }
```

It is OpenAI-compatible on the wire; the kind exists so the default endpoint
(`http://localhost:1234/v1/chat/completions`) and the absence of an API key come
for free, the way they do for `ollama`. A `base_url` ending in `/v1` works —
`/chat/completions` is appended when missing. `lm-studio` and `lm_studio` are
accepted spellings.

### Fixed — one bad `providers` entry no longer breaks the whole config

A single mistyped `kind` made the entire configuration fail to load, so every
command stopped working — including `zcode config`, which is the command you
reach for to *find* the mistake. Every other provider went down with it.

An entry that cannot be understood is now recorded and skipped. `zcode config`
lists it under Problems and exits non-zero, but still prints everything else:

```
Problems
  - provider entry `mul.ai` is unusable and was skipped: unknown provider: lmstudo
```

Selecting that entry is still an error, and now says what is actually wrong
rather than claiming the name is unknown:

```
zcode: provider `mul.ai` is configured but unusable: unknown provider: lmstudo
```

### Fixed — the TUI acceptance suite no longer bets on startup timing

Every scenario opened with a fixed `pump(2.0)` before asserting on the screen.
That is a bet on how long startup takes, and a cold binary — the first run after
a build, with a language server to spawn — loses it: the suite passed on a warm
machine and failed on a fresh one, which is the least useful kind of test. They
now wait for the opening frame itself (`t.ready()`), verified against a
deliberately cold binary.

### Fixed — config unit tests no longer read the developer's own config

`Loader::discover_from` layers in `~/.config/zcode/`, so three tests were
loading whatever the person running them happened to have configured. They
passed or failed based on a file outside the repository — and did fail, with
`UnknownProvider`, the moment a real config named a provider they did not
expect. The tests now point `XDG_CONFIG_HOME` at an empty directory; verified by
running the suite with a deliberately broken user config in place.

### Fixed — a top-level TOML key written under a `[[providers]]` table is reported

TOML puts every bare key after a table header *inside* that table, so
`timeout_ms = 120000` written below `[[providers]]` silently became a field of
that provider and was dropped. `providers` entries now reject unknown fields, so
the mistake names its own line:

```
zcode: toml parse error: TOML parse error at line 5, column 1
  |
5 | timeout_ms = 120000
  | ^^^^^^^^^^
```

The shipped `zcode.example.toml` had exactly this bug — half its settings were
inert — and also told the reader to uncomment an `[env]` table that does not
parse (`env` is a list of pairs). Both are fixed, and both example configs now
cover every key.

### Added — shell output is token-optimised through rtk, by default

Every byte a shell command returns enters the transcript and is billed on every
later turn. [rtk](https://github.com/rtk-ai/rtk) is a CLI proxy that runs the
command and filters what comes back; zcode now uses it automatically.

Measured through zcode's own shell tool:

| Command | Bare | Through rtk |
|---------|------|-------------|
| `ls -la` | 438 B | 61 B (−87%) |
| `git status` | 234 B | 98 B (−59%) |

If rtk is installed it is used. If it is not, and Homebrew is present, zcode
installs it. Nothing needs configuring; `rtk.enabled = false` (or `ZCODE_RTK=0`)
turns it off.

**zcode reimplements none of rtk's filtering.** Before running a command it asks
`rtk rewrite "<command>"`, which rtk documents as the single source of truth its
own hooks use. A local table of "commands safe to rewrite" would duplicate rtk's
judgement and get it wrong — `test -f x` is not a test runner, `read` is a shell
builtin, `env FOO=1 make` must keep its prefix — so rtk is asked instead of
second-guessed. (The result is keyed on stdout, not the exit code: `rtk rewrite
--help` documents `0` for a rewrite, and rtk 0.36.0 exits `3`.)

**The guard still runs first.** The rewrite happens after the allowlist and
denylist have passed the original, because both are written against the commands
a person types: `git (status|diff)( .*)?` would stop matching the moment every
command grew an `rtk ` prefix. So the denylist judges what was *meant* —
`git push --force` is refused before rtk sees it — and the rewritten command is
re-checked against the denylist anyway, falling back to the original if it trips.

**Auto-install is Homebrew only, deliberately.** `rtk` is in homebrew-core rather
than a third-party tap, so what it installs is auditable. `cargo install rtk`
resolves to an unrelated crate (Rust Type Kit), and upstream's shell installer is
`curl … | sh` — the exact pattern zcode's own denylist refuses. A tool that
forbids the model from piping the network into a shell should not do it itself.
Installation only ever runs a package manager that is already present.

`zcode config` reports the state, and zcode is quiet when rtk works and loud when
it does not: a broken `rtk.path` or a failed install is a warning; a working
setup says nothing on every launch.

The install announces itself *before* it runs — `brew install` can take a minute,
and a first run that stalls without explanation reads as a hang — and a failure
is recorded machine-wide and not retried for 24 hours, so a machine with no
network does not pay the package manager's failure cost on every invocation. A
later success clears the record.

### Added — select text with the mouse, and copy it

Capturing the mouse to get wheel scrolling took the terminal's own selection
away. zcode now does the selection itself: **drag to select, release to copy.**
The highlight follows the drag, spanning whole rows in between the way a
terminal's does, and the text goes to the system clipboard.

It says which mechanism reached the clipboard:

```
· 3 line(s) copied (pbcopy)
```

That is not decoration. A clipboard is write-only — nothing can read it back to
confirm — so the alternative is announcing success and hoping. `/copy` and
`Ctrl-Y` previously did exactly that: they wrote an OSC 52 escape, discarded
the result, and reported "copied to the clipboard" even on terminals that
ignore the sequence, macOS Terminal.app among them. All three paths now go
through one `cli::clipboard` module that tries `pbcopy`, `wl-copy`, `xclip`,
`xsel` and `clip.exe` first — exact, the same clipboard everything else uses —
and falls back to OSC 52, which is the only thing that works over SSH.

`Esc` dismisses a highlight, and does so *before* it cancels a turn: cancelling
a running turn when you meant to clear a selection is an expensive
misunderstanding. The selection is in screen coordinates, so scrolling or new
output clears it rather than leaving a highlight over words that have moved.
**Shift-drag** still gives the terminal's own selection.

### Changed — tool rows are tighter, and say what was called

The name column was a flat 18 characters, which put fourteen blank cells
between `read` and what it read. It is now measured per frame — as wide as the
widest name actually on screen, floored so a lone `read` still reads as a
column and capped so one `mcp__some_server__some_tool` cannot push the detail
off the row.

Each row also opens with a glyph for the kind of work it did, beside the one
that says how it went:

```
  ├ ✔ 20:21:35  ◇ read      package main                          82ms
  ├ ✔ 20:21:35  ▪ list_dir  .zcode/                              823ms
  ├ ✔ 20:21:36  ❯ shell     go build ./...                        1.2s
  └ ✖ 20:21:38  ± apply_patch  hunk 2 does not match src/lib.rs
```

`◇` read · `▪` list_dir · `✎` write and str_replace_editor · `±` apply_patch ·
`❯` shell · `✦` zcode_skill · `⌖` any `lsp__*` · `⊞` any `mcp__*`. All are one
cell wide — a two-cell glyph would shift every column to its right, and a
timeline that lines up only sometimes is worse than one with no icons.

### Fixed — `rm -rf` could not delete anything

The denylist refused every recursive `rm`, so `rm -rf node_modules` was blocked
exactly as hard as `rm -rf /`:

```
command refused: it matches zcode's built-in denylist
(\brm\s+(-[a-zA-Z]*\s+)*-[a-zA-Z]*[rR]), which `shell_allowed` cannot
override: rm -rf node_modules
```

Cleaning a build directory is ordinary work, and a rule that blocks it is not
safety — it is a reason to switch the guard off, which is what people did.

The rule read the flag and never the path, because a regex cannot do otherwise.
It has been replaced by a structural check that judges the **target**, with the
bar being *can a reader tell what will be gone afterwards*:

| Allowed | Refused |
|---------|---------|
| `rm -rf node_modules`, `rm -rf ./target`, `rm -rf dist/` | `rm -rf /` |
| `rm -rf src/generated` | `rm -rf ~`, `rm -rf ~/Documents` |
| `rm -rf /tmp/build-123` (scratch, naming a path *in* it) | `rm -rf *`, `rm -rf build/*` |
| `rm -rf a b c` | `rm -rf $BUILD_DIR` |
| | `rm -rf .`, `rm -rf ..`, `rm -rf ../x` |
| | `rm -rf /usr`, `rm -rf /tmp` |
| | `rm -rf` with no target |

Globs and variables are refused because the shell expands them *after* the
check: `rm -rf $BUILD_DIR` is a request to delete something the guard cannot
see. The refusal names the offending word rather than the whole line, so the
model can correct it instead of retrying it.

The check scans every word, not just the start of each command, because the
regex it replaces matched anywhere — `cd /tmp && rm -rf /`,
`find . -exec rm -rf {} +`, `ls | xargs rm -rf /` and `/bin/rm -rf /` were all
caught before and still are. Quoting does not evade it either.

This is a default, not a policy: `{ "shell_denied": ["\\brm\\s+.*-[a-zA-Z]*[rR]"] }`
restores a blanket ban for a project that wants one.

### Added — several providers in one config

`providers` is an array of named endpoints; `provider` says which is active:

```json
{
  "provider": "free",
  "providers": [
    { "name": "free", "kind": "openrouter", "model": "poolside/laguna-s-2.1:free" },
    { "name": "fast", "kind": "openrouter", "model": "anthropic/claude-haiku-4.5" },
    { "name": "gateway", "kind": "openai-compatible", "model": "internal-1",
      "base_url": "https://gateway.internal/v1/chat/completions" },
    { "name": "local", "kind": "ollama" }
  ]
}
```

Each entry carries its own `model`, `api_key_env` and `base_url`, so an
endpoint is described in one place instead of four top-level keys that have to
be changed together. `name` and `kind` each default to the other, which makes
the one-line form work: an entry named after a built-in provider overrides that
provider's defaults, and is how you give OpenRouter — or any built-in — a URL
of your own.

Switch with `--provider NAME` for a run, or `/provider NAME` in the TUI, which
now also lists what is configured. A TUI switch replaces **only** the model
client: the conversation, the session, and every MCP and LSP child process stay
as they were, so you can start on a cheap model and finish on a better one
without losing the context that got you there. The new client is built before
the old one is dropped, so a bad name or a missing key reports itself and
leaves the working provider in place.

`zcode config` lists every endpoint with the active one marked, and an unknown
name says what it would have accepted rather than only what it did not.

**A declared profile is complete in itself.** What it omits comes from the
defaults for its `kind`, never from a top-level `model` / `api_key_env` /
`base_url` — those were written for whichever provider the config had at the
time, and letting an unrelated gateway inherit a key variable produces one that
reads `[set]` in `zcode config` and then fails on the first request. Top-level
keys still apply to a provider selected as a bare kind, so every config written
before this change behaves exactly as it did.

### Fixed — the conversation now scrolls with the mouse

The wheel did nothing. zcode never asked the terminal to report mouse events,
and the alternate screen has no scrollback of its own to fall back on, so the
pane simply did not move — `PageUp` worked, but nobody reaches for `PageUp`
first.

`EnableMouseCapture` fixes that (three rows a notch, as terminals themselves
scroll). `Ctrl-Home` / `Ctrl-End` jump to either end.

Scrolling up also **stopped at the top rather than counting past it**. The
offset saturated but the counter did not, so scrolling up a hundred notches in
a pane forty rows deep banked sixty invisible ones — and then swallowed the
first sixty scrolls back down. That is indistinguishable from a pane that will
not scroll at all, and was most of the reason this looked broken. The renderer
now records how far back the conversation actually goes, and the wheel and keys
clamp to it.

The cost of mouse capture is that a plain drag no longer selects text. Every
terminal keeps that on a modifier — Shift, or Option on macOS Terminal — and
`/help` now says so, because unexplained it reads as broken copy/paste.

### Fixed — `"shell_allowed": [".*"]` now actually allows everything

`cd /workspace && go build ./... 2>&1 | head` was refused with *command blocked
by the shell allowlist* even when `shell_allowed` was `[".*"]`. The structure
check — which refuses `` ` ``, `$(`, `${`, `>`, `<`, `&` — ran ahead of the
allowlist and unconditionally, so a config that permitted every command still
could not run one containing `&&` or a pipe.

The structure check exists to stop a *narrow* pattern being widened by text the
shell expands later: `echo hi $(rm -rf /)` matches `echo .*`, but what runs is
not what was checked. That reasoning does not apply once every command is
allowed — whatever the shell expands to is allowed too. So `guard::is_allowed`
now skips both the structure check and the segment split when
`guard::is_unrestricted` finds a pattern that already matches everything.

"Does this regex accept every string?" is not a question the regex crate
answers, so it is decided empirically: a pattern counts as unrestricted when it
matches all of `UNRESTRICTED_PROBES`, a set carrying every construct the
structure check exists to refuse. `".*"`, `"(?s).*"`, `"[\s\S]*"` and `".+"`
all qualify.

**The denylist is unchanged and still not overridable.** `rm -rf /`,
`curl … | sh` and the rest are refused under `[".*"]` exactly as before — that
is the invariant `shell_allowed` cannot touch. An empty allowlist still denies
everything, and an unrestricted one still requires a non-empty command.

`zcode config` now names the state, so an open allowlist is never a surprise:

```
shell_allowed          1 pattern(s) — unrestricted: anything the denylist
                                      permits, pipes and `&&` included
shell_denied           23 built-in + 0 from config
```

A command refused for its structure under a narrow allowlist now says so, and
points at the escape hatch instead of leaving you to guess:

```
  hint: shell metacharacters (`$(`, backticks, `>`, `<`, `&&`) are not allowed
        under a narrow allowlist; only `2>&1` and `>/dev/null` are. Run the
        command without them, or set `shell_allowed` to [".*"], which permits
        every command the built-in denylist does not refuse.
```

### Fixed — a tool failure is no longer truncated to fit its row

The message that mattered most was the one you could not read:

```
  └ ✖ 20:24:31  shell              command blocked by the shell allowlist (`sh…
```

Clipped there it names neither the rule that refused the command nor the
command itself — the two things you need to fix it.

Tool rows now clip only *successes*, which are index entries (the first line of
what came back) and are not what you are scanning for. A failure or a refusal
that does not fit is wrapped in full underneath its row:

```
  └ ✖ 20:24:31  shell                                               1.2s
      command blocked by the shell allowlist (`shell_allowed` in
      zcode.json/zcode.toml): cd /workspace && go build ./... 2>&1 | head
        hint: no pattern in `shell_allowed` matches `cd`; add one, e.g.
        "cd( .*)?"
```

Short failures stay on their row, so the extra lines are only spent when there
is no alternative. `MAX_DETAIL` rises from 200 to 400 characters so the guard's
refusal survives ingest with its hint attached — at 400 entries that still
bounds tool rows to ~160 KB, and the saturated-timeline budget test is
unchanged.

### Fixed — tool durations were measured in the wrong place, and stopped at minutes

Two problems with the number on the right of a tool row.

It was **timed by the UI**, from the interval between ingesting a
`ToolCallStart` and ingesting its `ToolResult`. Events are drained from the
channel in batches, so that interval describes the channel, not the tool: a
call the engine measured at 20ms rendered as `0ms`, which `render_duration`
draws as nothing at all. Against a live provider the gaps happened to be wide
enough to look plausible, which is worse — the number was believable and wrong.

`UiEvent::ToolResult` now carries `elapsed_ms`, measured in `AgentLoop` around
the dispatch itself, and the timeline uses it verbatim. The same figure is
emitted as `duration_ms` on the `tool_result` telemetry event. (The opencode
translation is unchanged: `session.next.tool.success` has no such field, and
inventing one would make it an emulation rather than a translation.)

And `render_duration` stopped at minutes, so an hour-long call read `73m20s`.
It now steps `82ms` → `1.2s` → `2m05s` → `1h25m`, carrying a unit at every
magnitude a `u32` of milliseconds can reach.

### Changed — the TUI is one timeline, not two panes

Tool calls now appear inline, under the message that made them, instead of in a
separate pane you had to correlate by eye:

```
20:21:35  zcode
  I'll read main.go and list the directory for you.
  tools used
  ├ ✔ 20:21:35  read               package main
  └ ✔ 20:21:35  list_dir           .zcode/
```

Every block carries a local wall-clock timestamp, every tool row a status icon
(`◐` running, `✔` ok, `✖` failed, `⊘` refused), what it acted on, and how long
it took. A run of calls is labelled and bracketed. A result settles its own row
rather than adding a second one, so a call is always exactly one line.

Engine notes are inline too, with their own markers: `↻` retry, `!` warning,
`·` information.

Dropping the tools pane gives the conversation eight more rows and removes the
parallel copy of every tool line from memory.

### Changed — rate limits back off for 30 seconds, not 600ms

A 429 was retried on the same fast exponential curve as a dropped connection —
0.6s, 1.2s, 2.2s — which on a busy or free tier failed all three times and
turned a recoverable pause into a failed run.

Backoff now depends on *why* we are retrying:

| Cause | Wait |
|-------|------|
| 429 with `Retry-After` | exactly what the provider asked |
| 429 without one | a flat **30s** (`rate_limit_backoff_ms`) |
| 5xx, timeout, dropped connection | 500ms, doubling |

The rate-limit wait is deliberately flat. The window a provider meters over is
fixed, so doubling does not improve the odds — it only turns a recoverable
pause into minutes of silence. The worst case stays predictable at
`max_retries × rate_limit_backoff_ms`, 90 seconds at the defaults. Transient
errors still back off progressively.

Both are jittered and capped at 120 seconds. The provider's own header always
wins. Verified against a live OpenRouter free route, where the old curve failed
every time.

### Added — opencode-compatible JSON output

`--json-format opencode` emits opencode's `session.next.*` event envelopes
instead of zcode's flat JSONL:

```json
{ "id": "evt_000000000002",
  "type": "session.next.tool.called",
  "data": { "timestamp": 1787749129711, "sessionID": "ses_…", "callID": "c1",
            "tool": "read", "input": { "path": "main.go" },
            "provider": { "executed": false } } }
```

The schema is transcribed from opencode's own
`packages/schema/src/session-event.ts`, not approximated: `model` is a
`{ id, providerID }` ref, `input` is an object, tokens use the nested
`{ input, output, reasoning, cache: { read, write } }` shape, and `callID`
correlates a call with its `tool.success` / `tool.failed`.

It is a **translation, not an emulation**, and the gaps are deliberate: zcode
has no message store or event bus, so there is no `durable` block, no sequence
numbers, and no `message.*` / `session.created` / `permission.*`. A client that
*reads the stream* will work; one that *synchronises state* by diffing whole
entities needs opencode itself. `docs/guide/15-events.md` says so plainly.

The run report is written either way.

### Fixed — tab-indented files corrupted the screen

Reading any Go file drew the interface over itself, permanently. ratatui writes
a tab into one terminal cell; the terminal advances the cursor to the next tab
stop. The two models disagree from that row on, and the diff renderer never
recovers. Tabs are now expanded to spaces at ingest and on the streaming
buffer, so they never reach the renderer.

### Fixed — the status bar dropped the cost on a narrow terminal

A long model id (`openrouter/poolside/laguna-s-2.1:free` is 39 characters)
pushed the cost off the right edge at 100 columns — the one field you cannot
recompute by looking at the screen. The bar now sheds detail to fit: the vendor
namespace first, then the model name, then the cache count, then the token
totals. State, mode, and cost always survive. Tested from 40 columns up.

### Fixed — a free route showed `n/a` until the first turn

The TUI seeded its cost from a price-table lookup, which an OpenRouter `:free`
route has no entry in — so it read `n/a` at startup and `$0.00` after the first
turn. Both paths now ask `PriceTable::knows`, which understands free routes.
`zcode config` reports them as "free route" rather than unpriced.

### Changed — memory

The timeline is the one structure that grows with a session, so it is built to
stay bounded:

- Text is stored as `Box<str>`, not `String`: no capacity field, no growth
  slack. A `String` built by `push_str` typically carries ~2x its length.
- **Every string is capped at ingest.** Previously only the *line count* was
  bounded, so a tool returning one 100 KB line retained all of it.
- Timestamps are `u32` seconds from session start (4 bytes) rather than
  `SystemTime` (16); durations are `u32` milliseconds.
- `/clear` and `/new` release the backing allocation instead of keeping its
  capacity.
- A large streamed answer no longer holds its peak buffer for the rest of the
  session.
- The renderer counts row heights without allocating (`wrap::height`) and
  builds only the rows inside the scroll window — previously every row of a
  400-entry timeline was materialised twelve times a second to show thirty.

`Timeline::heap_bytes()` exposes the accounting, and tests hold a saturated
timeline under 1 MB. Measured: 6.6 MB idle RSS, 7.6 MB after sustained churn.


### Added — a third agent mode

`editing` sits between `planning` and the mode formerly called `build`, now
`auto`. It may write files but not run shell commands, because *"may rewrite my
source"* and *"may execute arbitrary commands"* are different grants of trust:
an edit leaves a reviewable diff, a command does not.

`build` still parses as `auto` everywhere, and session files written by v0.1
still load. `domain::modes::denies` is now the single authority for gating —
both the tool-spec filter and the dispatch gate call it, so the set the model is
shown can never disagree with the set it may use.

### Added — cost estimates

`domain::pricing` carries published list prices for the common models. The TUI
shows a running total, `zcode run` prints one in its summary line, and `finish`
events and report files carry `cost_usd`.

It is an estimate, not a bill. An unknown model reports `n/a` rather than a
confident `$0.00`, and `cache_within_input` distinguishes OpenAI's accounting
(cached tokens inside `input_tokens`) from Anthropic's (reported separately) so
the figure is not double-counted. Override or extend the table with
`[[pricing]]` in the config.

### Added — language servers on by default

zcode now identifies the project from its marker files (`go.mod`,
`Cargo.toml`, `tsconfig.json`/`next.config.*`, `package.json`) and starts the
matching language server — gopls, rust-analyzer, or
typescript-language-server — if that binary is on `PATH`. Next.js is not a
separate entry: it is a TypeScript project, and the aliases `nextjs`, `next`,
`node`, `ts`, `tsx`, `golang` resolve accordingly.

Only a server for *this* project's language is started: a Go repo on a machine
that also has rust-analyzer installed does not get rust-analyzer. A directory
with no marker at all starts no default server. `lsp.defaults = false` opts out;
naming a server for a language replaces its default.

MCP and LSP are configured in the same file as everything else — there was never
a separate config, and the docs now say so plainly.

### Added — TUI slash commands, and a usable prompt

`/help`, `/exit` (`/quit`, `/q`), `/mode`, `/cost`, `/model`, `/session`,
`/tools`, `/new`, `/clear`, `/stop`. An unrecognised `/word` is reported rather
than sent to the model as a prompt; a path like `/usr/local/bin` still reaches
it.

The prompt is now a real editor: a **visible caret**, arrow and word motion,
`Home`/`End`, `Ctrl-A`/`E`/`W`/`U`/`K`, `Alt-Enter` for a newline, and a box
that grows with its content. `Shift-Tab` cycles mode; `PageUp`/`PageDown`
scroll.

### Fixed — the TUI

- **Paste was truncated.** Bracketed paste is now enabled, so the whole
  clipboard arrives at the caret in one piece. Previously a multi-line paste
  arrived as a burst of key events, which dropped characters under load and
  sent the prompt on the first embedded newline.
- **No cursor was drawn.** There is one now, and it tracks the caret across
  wrapped rows and explicit newlines.
- **Long text did not scroll correctly.** The scroll offset was computed from
  logical lines while the widget wrapped at draw time, so a long answer scrolled
  past its own tail. Wrapping now happens once, before rendering, and the offset
  is computed from the same rows that are drawn.
- **Progress was invisible.** The status bar now carries a spinner, the step
  count, an elapsed clock, the mode, provider/model, running token totals, and
  the estimated cost. A provider failure turns it red and stays until the next
  turn.
- **Log output painted over the interface.** `env_logger` writes to stderr,
  which under the alternate screen is the same terminal — a warning from a
  failing MCP or LSP server corrupted the display. `cli::logging` now installs a
  switchable logger that diverts records into the tools pane while the TUI is
  up, and restores stderr on every exit path.
- **A turn result could overtake its own trailing output.** Events and results
  travelled on separate channels; they now share one.

### Fixed — `go build ./... 2>&1` was refused

`2>&1` contains `&`, and the guard refused every command containing shell
metacharacters. Redirections that cannot introduce a command or write to a real
file — fd duplication among 0/1/2, and `/dev/null` — are now stripped before
that check. `echo hi > /etc/passwd 2>&1` is still refused.

The default allowlist was also `echo`, `ls`, `cd`, `cat`, which meant a fresh
install could not build anything, and the fix everyone reached for was
`"shell_allowed": ["*"]` — switching the safety net off. The default now covers
Go, Rust, Node/TypeScript, Python, and the common build tools, paired with a new
**denylist** that `shell_allowed` cannot override: `rm -rf`, `sudo`, `dd of=`,
`mkfs`, fetch-and-run pipelines, `shutdown`, `git push --force`,
`git reset --hard`, `npm publish`, and reads of `~/.ssh/id_*` or
`~/.aws/credentials`. `shell_denied` extends it and accumulates across config
layers, so a machine-wide ban cannot be dropped by a project file.

A blocked command now explains itself, so the model fixes the command instead of
retrying it verbatim.

### Fixed — rate limits looked like hangs

429s were already retried, but silently: the agent simply stopped for several
seconds. Retries are now first-class events (`LlmEvent::Retry` →
`UiEvent::Retry` → the `llm_retry` telemetry kind), rendered as
`↻ rate limited by the provider (429) — retrying in 2.0s (attempt 1/3)` in both
interfaces.

`Retry-After` is honoured in all three spellings the header allows (integer
seconds, fractional seconds, HTTP-date) and capped at 60s so a hostile or
mistaken value cannot park the agent. Backoff otherwise grows exponentially with
process-derived jitter, so two agents throttled at the same instant do not
return at the same instant. The default budget rose from 2 to 3 retries and is
configurable with `max_retries`.

### Fixed

- **`base_url` was doubled.** `openai-compatible` and `vllm` appended
  `/chat/completions` unconditionally, so a `base_url` copied from a curl
  example produced `…/v1/chat/completions/chat/completions` and a 404 naming a
  URL the user never typed. Either spelling is now accepted.
- **OpenRouter model ids went unpriced.** The price table only carried
  Anthropic's dashed spelling, so `anthropic/claude-3.5-haiku` showed `n/a`.
  Version dots and dashes are now folded together. An OpenRouter `:free` route
  is recognised as free.
- **A real charge rendered as `$0.00`.** Sub-$0.0001 totals now show
  `<$0.0001`; `$0.00` means free.

### Added — documentation

Two new chapters: [Command reference](docs/guide/14-commands.md) — every
subcommand, flag, slash command, key, and environment variable — and
[Event reference](docs/guide/15-events.md), which specifies every `--json` event
and states plainly that the schema is **not** 1:1 with opencode's, why, and what
matching it would involve.

`docs/guide/05-tui.md` is now illustrated with real screen captures, produced by
driving the binary on a pseudo-terminal.

### Added — acceptance tooling

`examples/` holds the harness used to verify the above against a live provider:

- `run-acceptance.sh` — 28 checks over the CLI surface, agent modes, shell
  safety, JSON output, and sessions, capturing real output to
  `examples/captures/`.
- `tui-screenshot.py` — drives the TUI on a pty and renders the escape-sequence
  stream, so a capture is the screen rather than a log. 38 checks.
- `fake-provider.py` — an OpenAI-compatible endpoint that answers the first N
  requests with 429, so the retry path is testable on demand.


### Changed — renamed to `zcode`

The project, binary, and every user-facing identifier moved from `ag` to
`zcode`. This is a breaking change for existing installs:

| Was | Now |
|-----|-----|
| `ag` binary and cargo package | `zcode` |
| `ag.json` / `ag.toml` | `zcode.json` / `zcode.toml` |
| `AG_*` environment variables | `ZCODE_*` (e.g. `ZCODE_OPENROUTER_API_KEY`) |
| `.ag/` state directory | `.zcode/` |
| `ag_skill` tool (alias `ag:skill`) | `zcode_skill` (alias `zcode:skill`) |
| `ag-benches` crate | `zcode-benches` |

To migrate an existing project: `mv ag.json zcode.json`, `mv .ag .zcode`, and
re-export your key under the new variable name.

Outbound identity changed with it: the HTTP `User-Agent` is now
`zcode/<version>`, and the MCP/LSP `clientInfo.name` and OpenRouter `X-Title`
report `zcode`.

### Added

- **Skills are discoverable by the model.** The `zcode_skill` tool description
  now lists every available skill with a one-line summary, so the agent can
  choose one unprompted. Previously it was told only "load a skill from the
  skills directory" and had to guess a filename, so in practice skills were
  never used.
- **`<name>/SKILL.md` layout supported** alongside `<name>.md`. A library using
  the Agent Skills convention was previously invisible: only top-level `*.md`
  was scanned.
- **Skills are searched across several roots** — the project's
  `.zcode/skills/`, any configured `skills_dir`, and the machine-wide
  `~/.config/zcode/skills/`. `skills_dir` now *adds* a root instead of
  replacing the project's, which had made per-project skills impossible
  whenever a global library was configured. Nearer roots shadow further ones.
- Skill summaries come from YAML front-matter `description:` when present,
  otherwise the first line of prose.
- `zcode skills list` shows the directories searched, each skill with its
  summary, and — when nothing is found — how to create one.

### Changed

- `zcode_skill` is no longer gated by planning mode. Loading a markdown note is
  read-only, and planning is exactly when house conventions should inform the
  proposal.
- The skill tool is not registered at all when no skills exist, so it costs no
  prompt budget and cannot invite a guessed name.
- An unknown skill name lists the available ones instead of failing opaquely.

### Added

- `scripts/update.sh`, and `install.sh` is now update-aware: it replaces an
  existing installation **in place** rather than installing a second copy to a
  different default prefix, prints the old and new build stamps, and warns when
  another copy earlier on `PATH` would shadow the one just installed.
- `zcode version` includes a build timestamp and marks a dirty working tree
  (`git: 9a99381-dirty, built: 2026-08-26T03:31:35Z`). Between releases the
  crate version and commit are identical, so without it there was no way to
  tell a stale installed binary from a fresh build — the cause of
  "`zcode config` says unrecognized subcommand".
- `zcode config` reports **problems** as well as values — an invalid
  `shell_allowed` regex, a missing API key variable, a `skills_dir` that does
  not exist — and exits non-zero, so it works as a CI preflight check.
- `~` is expanded in `working_dir` and `skills_dir`. A config saying
  `"skills_dir": "~/.config/zcode/skills"` previously resolved to a literal
  `./~/...` that never existed.
- An invalid `shell_allowed` pattern now reports the regex error and a hint.
  `"*"` (shell-glob thinking) failed every run with only
  `invalid shell_allowed pattern: *`; it now explains that these are regular
  expressions and suggests `.*`.
- **Layered configuration discovery.** A user-level
  `~/.config/zcode/config.{json,toml}` (honouring `$XDG_CONFIG_HOME`) now sits
  under the project config, so provider and key settings can be set once per
  machine. The project file is found by walking **up** from the current
  directory rather than only checking it, and `working_dir` anchors to the
  directory holding it — previously, running from a subdirectory silently fell
  back to built-in defaults with no warning.
- `zcode config` — prints which files were read, the full search path, and the
  effective settings, reporting only whether the API key variable resolves and
  never its value.
- `scripts/install.sh` — detects platform and architecture, builds the release
  binary, installs to `/usr/local/bin` or `~/.local/bin`, and prints the exact
  `PATH` line for the user's shell. Supports `--prefix`, `--no-build`,
  `ZCODE_INSTALL_DIR`. POSIX `sh`, so it runs under bash/zsh/dash/ash and in
  Git Bash, MSYS2 and WSL.
- `scripts/uninstall.sh` — finds every install on `PATH` plus the usual
  locations, confirms before deleting, and refuses to run unattended without
  `--yes`. Project data (`.zcode/`, `zcode.json`) is deliberately left alone
  and its location reported.
- `docs/guide/` — a 14-chapter user guide covering installation through MCP,
  LSP, multimodal input, and telemetry.

## [0.2.0] - 2026-08-24

### Added — core capability milestone

- **Agent loop** (`app::AgentLoop::execute`): streams the model, dispatches
  tool calls, feeds results back, checkpoints each round, and stops on the
  turn/token caps (FR-LOOP-01..04).
- **Two interfaces on one engine**: headless `zcode run` (with `--json` JSONL) and
  an interactive ratatui TUI (`zcode`/`zcode repl`) (FR-IFACE-01..06).
- **Tool registry** (`crates/tools`): native `read`, `write`,
  `str_replace_editor`, `list_dir`, `shell`, `zcode_skill`, merged with MCP and
  LSP tools into one namespace (FR-TOOL-*, DQ10).
- **Shell allowlist**: `GuardedShell` checks every command segment against the
  configured regexes before execution, and refuses substitution/redirection
  outright; an empty list denies everything (FR-CONFIG-04/05, NFR-SEC-02).
- **MCP client** (`crates/infra/mcp`): stdio JSON-RPC with deadlines; servers
  that fail to start are logged and skipped (FR-MCP-01..05).
- **LSP client** (`crates/infra/lsp`): stdio JSON-RPC with `Content-Length`
  framing, document mirroring, and `didChange` after edits (FR-LSP-01..04).
- **Session subcommands**: `create`, `continue`, `fork`, `import`, `export`
  (FR-SESSION-01..05).
- **Agent modes**: planning mode withholds every editing tool from the model
  and refuses one if requested anyway (FR-MODE-01..04).
- **Provider dispatch** in `wire()` for OpenAI, Anthropic, OpenRouter, Ollama,
  and vLLM/OpenAI-compatible endpoints (FR-MODEL-01..06).
- **Vision input**: `--image` files are base64-encoded into the request
  (FR-MODEL-08).
- `domain::canonical_tool_name`: `mcp::srv::tool` / `zcode:skill` map to
  provider-legal `mcp__srv__tool` / `zcode_skill`, with the `::` spellings kept as
  aliases so dispatch and mode-gating can never disagree.
- `make check-arch` and `make secrets-scan`.

- **Real incremental streaming**: response bodies are decoded line by line as
  they arrive, so the first token appears immediately instead of after the
  whole generation. Decoding lives in `SseDecode` implementations shared by the
  live reader and the batch parsers, so tests exercise the production path.
- **`apply_patch` tool**: unified diffs across multiple files, including
  creation and deletion. Hunks are located by context rather than by trusting
  `@@` line numbers, and nothing is written unless every hunk applies.
- **DeepSeek provider**, plus per-provider defaults for `model` and
  `api_key_env` so switching provider is a one-line change.
- **JSON configuration** (`zcode.json`), preferred over `zcode.toml` when both exist.
- HTTP hardening: retries with exponential backoff and `Retry-After` support
  for 429/5xx, immediate failure with the provider's own message for auth and
  model errors, and OpenRouter attribution headers.
- `timeout_ms` now reaches the provider clients instead of a hardcoded 30s.

### Changed

- `zcode session fork --as <name>` accepts any short, filesystem-safe name
  (letters, digits, `-`, `_`, `.`; max 64 chars). It previously demanded a
  UUIDv7, which no one can produce by hand, so the flag was unusable.
  Generated ids are still UUIDv7; traversal (`..`, separators, leading dots)
  is still refused.
- `mcp` and `lsp` are cargo features of the `zcode` binary, forwarded to `tools`,
  so `--no-default-features` genuinely drops those adapters. Previously the
  flag was silently ineffective.
- Tool results report paths relative to the working directory instead of
  repeating a long absolute prefix on every line.
- `--help` and `--version` exit 0 and print to stdout instead of being routed
  through the error handler with an `ag:` prefix and exit 1. Usage errors now
  exit 2.
- Help text no longer leaks internal requirement ids (`FR-IFACE-01`) into the
  product's `--help` output.

### Fixed

- Anthropic conversations with tool calls were malformed: the system prompt was
  sent as a user message, `tool_use` blocks were not emitted on assistant
  turns, and tool results used an invalid shape. Multi-turn tool use against
  Anthropic could not have worked.
- Anthropic cache accounting picked one usage field where writes and reads are
  reported separately; they are now summed.
- Ollama tool calls whose `arguments` are a JSON object (its actual wire shape,
  not OpenAI's string) were dropped.
- OpenAI streams `usage` in a trailing chunk *after* `finish_reason`; those
  token counts were dropped, so every run reported zero and silently fell back
  to the estimate heuristic. They are now folded into the finish event.
- The CLI ran its synchronous engine inside a `#[tokio::main]` runtime, which
  made `reqwest::blocking` panic on drop ("Cannot drop a runtime in a context
  where blocking is not allowed") — every real LLM call aborted. The runtime is
  gone; nothing in the agent is async.
- `UuidSessionStore::checkpoint` now stamps `last_message_at`.

### Changed

- `App` owns its ports as `Box<dyn Port + Send>` and exposes `AgentLoop`
  instead of the v0.1 `TaskRunner`/`EditPlanner` stubs (DQ5).
- `crates/cli` no longer depends on `tokio` or on `crossterm` directly
  (crossterm comes through ratatui's re-export, so the versions cannot skew).

### Added

- Workspace scaffolding for the zcode Rust coding agent.
- Domain crate with entities (`Task`, `FileEdit`, `ShellCommand`, `Plugin`, `AgentContext`), `DomainError`, and port traits.
- Application crate with `App` orchestrator and `TaskRunner`/`EditPlanner` use-case traits.
- Infrastructure crates: LLM adapter (stub), Filesystem adapter (std::fs), Shell adapter (std::process), Configuration loader (TOML + env).
- CLI crate with `version` subcommand, composition root (`wire()`), and single-threaded tokio runtime.
- Criterion smoke benchmark for domain entity construction.
- `Makefile` quality-gate runner with `ci`, `test`, `lint`, `fmt`, `bench`, `check-deps` targets.
- Documentation scaffold (README, architecture guide, CHANGELOG, CONTRIBUTING).

## [0.1.0] - 2026-08-24

### Scaffolding

- Initial project scaffolding milestone complete.
- No LLM calls, no chat loop, no PTY sessions — pure structural foundation.
- All quality gates green: `cargo build`, `cargo test`, `cargo clippy`, `cargo fmt`, `cargo doc`.

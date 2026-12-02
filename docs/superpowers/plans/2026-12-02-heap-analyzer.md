# Heap Analyzer (phase 1) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Show what is in one Claude Code session's context right now, entry by entry, in raw form: `agent-gc heap` and `H` in `agent-gc top`.

**Architecture:** A new core module `agent_gc_core::heap` walks a transcript once and produces a `Heap`: base entries (what loads before the conversation), conversation entries since the last compaction (each with its raw text), per-reply turns with exact context sizes, and what is configured but not loaded. The CLI renders it as a command and as a `top` overlay fed by a worker thread.

**Tech Stack:** Rust workspace (`crates/core`, `crates/cli`), serde_json, chrono, ratatui (TestBackend for render tests). No new dependencies.

**Spec:** `docs/superpowers/specs/2026-12-02-heap-analyzer-design.md` (phase 1 only).

## Global Constraints

- Work in the worktree `/private/tmp/claude-501/-Users-barrylarge-Personal/6e4abc34-adfc-4d1d-b541-c8497ebde96c/scratchpad/heap`, branch `feat/heap-analyzer`. Build with `CARGO_TARGET_DIR=/private/tmp/claude-501/-Users-barrylarge-Personal/6e4abc34-adfc-4d1d-b541-c8497ebde96c/scratchpad/target`.
- Read only: no file writes, no network, no MCP server started (`mcp_probe::cached` only).
- Exact numbers come only from `message.usage`; every other size is printed with `≈`.
- Raw text reaches only the person's terminal or stdout; control characters other than `\n` and `\t` are replaced with `�` before printing (CLI) or rendering (`top`).
- `top` never blocks: analysis runs on a worker thread, only when `H` is pressed.
- Only after the last compaction (`system` line whose `subtype` contains `compact`); earlier history appears as the compact-summary entry.
- `isSidechain: true` lines are ignored.
- Every task ends green on: `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`.
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Never push, never merge.

## Review Focus

1. A live transcript whose last line is half written → that line is skipped, no error (Task 1 test `half_written_last_line_is_skipped`).
2. One API reply written as several lines with the same `message.id` (text line, then tool_use line, each with `usage`) → one call, not two (Task 2 test `one_reply_over_many_lines_is_one_call`).
3. Context shrinking between replies (rewind, model switch: a real transcript dropped by 1M) → no negative sizes; those entries get `≈` estimates and the turn is left out of jumps (Task 2 test `shrink_gives_estimates_not_negative_sizes`).
4. Raw text with ANSI escapes (Bash output) or a 5 MB tool result → escapes neutralized; the list line stays one line; `top` stays responsive (Task 4 test `raw_escapes_are_neutralized`, Task 6 test `huge_entry_renders_only_visible_lines`).
5. A transcript with no `usage` at all (session just started) → entries listed with `≈` sizes, header says `ctx unknown`, no unreadable-base entry (Task 3 test `no_usage_means_estimates_only`).

---

### Task 1: Parse a transcript into entries

**Files:**
- Create: `crates/core/src/heap/mod.rs`, `crates/core/src/heap/parse.rs`
- Modify: `crates/core/src/lib.rs` (add `pub mod heap;`), `crates/core/src/claude/measure.rs` (make `hook_output_of` `pub(crate)`)

**Interfaces:**
- Produces (in `heap/mod.rs`, all `#[derive(Serialize, Clone, Debug, PartialEq)]`, `Kind` also `Copy, Eq, Hash` and `#[serde(rename_all = "snake_case")]`):

```rust
pub enum Kind {
    Unreadable, Instructions, Listing, McpServer, // base
    CompactSummary, User, Injected, Assistant, ToolCall, ToolResult, SubagentResult, Image,
}
pub struct Entry {
    pub id: usize,                 // 1-based, base first, then conversation in order
    pub kind: Kind,
    pub label: String,             // one line, ≤ 100 chars
    pub turn: Option<u32>,         // see Task 2
    pub at: Option<DateTime<Utc>>,
    pub raw: String,
    pub size: u32,                 // tokens
    pub size_exact: bool,
    pub origin: Option<String>,    // e.g. "Read src/a.rs (turn 4)", "~/.claude/settings.json"
}
pub struct Call { pub after: usize, pub at: DateTime<Utc>, pub ctx: u32, pub output: u32 }
                                   // after = conversation entries seen before this reply's own entries
pub struct Parsed {
    pub base: Vec<Entry>,          // standing attachments (see Step 3), ids unset (0)
    pub conversation: Vec<Entry>,  // ids unset (0)
    pub calls: Vec<Call>,          // filled in Task 2; Task 1 leaves it empty
    pub compacted_at: Option<DateTime<Utc>>,
    pub cwd: Option<PathBuf>,      // last "cwd" field seen
    pub hidden_attachments: BTreeMap<String, u32>, // attachment type -> count not shown
}
```
- `pub fn parse::read(path: &Path) -> std::io::Result<Parsed>` (one `BufReader` pass).
- `pub fn sanitize(s: &str) -> String` in `heap/mod.rs`: control chars except `\n`, `\t` → `'\u{FFFD}'`.

- [ ] **Step 1: Write failing tests in `parse.rs`** (build JSONL in a `tempfile` like `top/transcript.rs` tests do):
  - `blocks_become_entries_in_order`: user text "hi" → `User` label `hi`; assistant text → `Assistant`; `tool_use` Read `{"file_path":"/r/a.rs"}` → `ToolCall` label `Read /r/a.rs`, raw = pretty input JSON; its `tool_result` "abc" → `ToolResult` label `Read /r/a.rs`, raw `abc`, origin contains `Read /r/a.rs`.
  - `labels_per_tool`: Bash → first 60 chars of `command`; Grep/Glob → `pattern`; WebFetch → `url`; `Agent`/`Task` result → `SubagentResult` labelled by `description`; `mcp__github__get_issue` → `mcp:github/get_issue`.
  - `images_are_their_own_entries`: a `tool_result` whose content has a text block and an image block (base64 `"AAAA"`, `media_type` `image/png`) → one `ToolResult` (text only) and one `Image` with raw `[image image/png, 3 bytes, from Read /r/s.png]` and no base64 anywhere in any `raw`; a user `image` block → `Image` labelled `pasted`.
  - `system_reminder_text_is_injected`: a user text block containing `<system-reminder>` → `Injected`; a user line with `"isMeta":true` → `Injected`.
  - `restarts_at_last_compaction`: entries before a `{"type":"system","subtype":"compact_boundary"}` line are gone; the following `isCompactSummary` user line → `CompactSummary`, `compacted_at` = boundary timestamp.
  - `sidechain_lines_are_ignored`.
  - `thinking_is_skipped`: thinking blocks produce no entry.
  - `attachments`: `hook_success` with `hookEvent` `SessionStart` and `content` "ctx" → `Injected` (text from `measure::hook_output_of`); `edited_text_file` → `Injected`; `environment` → not an entry, `hidden_attachments["environment"] == 1`.
  - `standing_attachments_form_the_base`: `instructions` (`files: [{path, content}]`) → one `Instructions` entry per file, label = path, raw = content; `skill_listing` → `Listing` label `skills (N)`, raw = `content`; `agent_listing_delta`, `deferred_tools_delta` (raw = `addedLines` joined by `\n`), `mcp_instructions_delta` (raw = `addedBlocks`), `nested_memory` (raw = `content`), `session_context` → base, even when they appear *before* the last compaction; a later attachment of the same type and path replaces the earlier one.
  - `half_written_last_line_is_skipped`: file ends with `{"type":"user","mess` → no error, earlier entries intact.
- [ ] **Step 2: Run** `cargo test -p agent-gc-core heap::parse` — Expected: FAIL (module missing).
- [ ] **Step 3: Implement `parse::read` and `sanitize`.** Attachment types (my call; anything not listed is counted in `hidden_attachments`):
  - base (standing): `instructions`, `nested_memory`, `skill_listing`, `agent_listing_delta`, `deferred_tools_delta`, `mcp_instructions_delta`, `session_context`. Kind `Instructions` for the first two, `Listing` otherwise. Keyed by `(type, path or "")`, latest wins, collected over the whole file.
  - conversation `Injected`: `hook_success`, `hook_additional_context` (both via `hook_output_of`; `None` → hidden), `edited_text_file`, `file`, `total_tokens_reminder`, `silent_turn_reminder`, `queued_command`, `invoked_skills`, `compact_file_reference`, `read_truncation_notice`, `task_status`, `date`, `command_permissions`, `async_hook_response`, `auto_mode`, `auto_mode_exit`, `plan_mode_exit`. Raw: the first present of `content`, `text`, `context`, `snippet`; else pretty JSON of the attachment without `type`. Label: `<type>` plus `path`/`filename`/`hookName` when present.
  - `size` = `tokens::estimate_tokens(&raw)`, images 1600; `size_exact = false` (Task 2 refines).
- [ ] **Step 4: Run** `cargo test -p agent-gc-core heap::parse` — Expected: PASS.
- [ ] **Step 5: Commit** `feat(heap): parse a transcript into context entries`.

### Task 2: Calls, turns and sizes

**Files:**
- Create: `crates/core/src/heap/sizes.rs`
- Modify: `crates/core/src/heap/parse.rs` (fill `Parsed::calls`)

**Interfaces:**
- Consumes: `Parsed`, `Entry`, `Call` (Task 1).
- Produces: `pub struct Turn { pub index: u32, pub at: DateTime<Utc>, pub ctx_exact: u32, pub added: Option<i64>, pub entries: Vec<usize> }` (Serialize) in `heap/mod.rs`; `pub fn sizes::assign(conversation: &mut [Entry], calls: &[Call]) -> Vec<Turn>`.

Rules (index = 1-based position of the call after the last compaction):
- `ctx` = `input_tokens + cache_creation_input_tokens + cache_read_input_tokens`; lines sharing a `message.id` are one call (the last line's `usage` wins; `after` is taken at its first line).
- An assistant reply's own entries (`Assistant`, `ToolCall`) get `turn = index` of that call; they share its `output` tokens split by estimate (`≈`), or take it exactly when the reply has a single entry.
- Every other entry between call `n` and call `n+1` gets `turn = n+1`. `added(n+1) = ctx[n+1] − ctx[n] − output[n]`. If `added ≥ 0` and exactly one such entry → `size = added`, `size_exact = true`. If several → `added` split in proportion to their estimates, `≈`. If `added < 0` → estimates stay, `≈`, and `Turn.added = Some(added)` (negative).
- Entries before the first call get `turn = 1` and keep estimates (they are part of the first total; Task 3 uses them).
- Entries after the last call: `turn = None`, estimates.

- [ ] **Step 1: Write failing tests in `sizes.rs`**:
  - `single_result_gets_exact_size`: calls ctx 1000 (output 50) then 1650 with one `ToolResult` between → its size 600, exact; `turns[1].added == Some(600)`.
  - `several_entries_share_by_estimate`: two entries with estimates 100 and 300, added 800 → 200 and 600, not exact.
  - `one_reply_over_many_lines_is_one_call` (in `parse.rs`): two assistant lines with the same `message.id` and usage → one `Call`.
  - `shrink_gives_estimates_not_negative_sizes`: ctx 5000 → 2000 → entries keep estimates, `added == Some(-3000 - output)`.
  - `assistant_entries_take_the_reply_output`: reply with text + tool_use, output 90 → sizes sum to 90.
- [ ] **Step 2: Run** `cargo test -p agent-gc-core heap::` — Expected: FAIL.
- [ ] **Step 3: Implement** `assign` and call collection in `parse::read`.
- [ ] **Step 4: Run** `cargo test -p agent-gc-core heap::` — Expected: PASS.
- [ ] **Step 5: Commit** `feat(heap): exact per-entry sizes from usage deltas`.

### Task 3: Configuration base, not-loaded list, `analyze`

**Files:**
- Create: `crates/core/src/heap/base.rs`
- Modify: `crates/core/src/heap/mod.rs`

**Interfaces:**
- Consumes: `parse::read`, `sizes::assign`; `claude::sources::{sources_with, Depth}`, `claude::repo_sources::{repo_sources, McpApproval}`, `mcp_probe::cached`, `Store`, `Installation`.
- Produces:

```rust
pub struct NotLoaded { pub kind: SourceKind, pub name: String, pub reason: String, pub origin: String } // Serialize
pub struct Config { pub entries: Vec<Entry>, pub not_loaded: Vec<NotLoaded> }                      // Serialize
pub fn base::config(inst: &Installation, folder: &Path, store: &Store) -> Config;
pub struct Heap {                                                                                   // Serialize
    pub ctx_exact: Option<u32>, pub compacted_at: Option<DateTime<Utc>>, pub cwd: Option<PathBuf>,
    pub base: Vec<Entry>, pub conversation: Vec<Entry>, pub turns: Vec<Turn>,
    pub not_loaded: Vec<NotLoaded>, pub hidden_attachments: BTreeMap<String, u32>,
}
pub fn analyze(transcript: &Path, config: Option<Config>) -> std::io::Result<Heap>;
impl Heap { pub fn entry(&self, id: usize) -> Option<&Entry>; pub fn jumps(&self, n: usize) -> Vec<&Turn>; }
```

`base::config` (Depth::Cheap with `recent: &[]`): one `McpServer` entry per enabled MCP source (raw = its config JSON pretty-printed plus a line `tools: N (probe cache)` or `tools: unknown (never probed)`; size = source tokens, `≈`; origin = the settings file it came from); repo `.mcp.json` servers that `McpApproval::loads` refuses → `NotLoaded` with reason `folder not trusted in this install` when `!trusted`, else `not approved in settings (enabledMcpjsonServers)`; disabled sources (`enabled == false`) → `NotLoaded` reason `switched off in settings.json`. Instructions and listings are *not* added here when a transcript is analyzed (they come from the transcript); for `heap --config` without a session, `CLAUDE.md` files of the install and the folder become `Instructions` entries with the file content as raw.

`analyze`: base = transcript base entries + config entries; ids assigned 1.. over base then conversation; `ctx_exact` = last call's ctx. When at least one call exists, an `Unreadable` entry is prepended to base: label `Claude Code system prompt and built-in tools (not readable)`, raw explains that they are not in the transcript or on disk, size = first call ctx − all base sizes − sizes of entries before the first call, floored at 0, `≈`.

- [ ] **Step 1: Write failing tests** (reuse `sources::Fixture`/`write_server` for config):
  - `analyze_assigns_ids_base_first`.
  - `unreadable_is_the_remainder_of_the_first_total`: first ctx 10_000, base 1_000, pre-call entries 500 → unreadable size 8_500.
  - `no_usage_means_estimates_only`: no calls → `ctx_exact == None`, no `Unreadable` entry.
  - `untrusted_repo_mcp_is_not_loaded_with_reason`, `disabled_plugin_is_not_loaded_with_reason`.
  - `mcp_entry_says_tools_unknown_when_never_probed`.
  - `jumps_are_biggest_positive_added_first`.
- [ ] **Step 2: Run** `cargo test -p agent-gc-core heap::` — Expected: FAIL.
- [ ] **Step 3: Implement** `base::config`, `analyze`, `Heap::entry`, `Heap::jumps`.
- [ ] **Step 4: Run** `cargo test -p agent-gc-core heap::` — Expected: PASS. Also add `#[ignore] fn fifty_megabytes_under_a_second()` (generates a 50 MB transcript of tool results, asserts `analyze` < 1 s in release); run once with `cargo test --release -p agent-gc-core fifty_megabytes -- --ignored` and note the time in the commit body.
- [ ] **Step 5: Commit** `feat(heap): configuration base, not-loaded list and analyze`.

### Task 4: `agent-gc heap` command

**Files:**
- Create: `crates/cli/src/heap.rs`
- Modify: `crates/cli/src/main.rs` (dispatch `Some("heap") => heap::run(&engine, &args)`), `crates/cli/src/args.rs` (`COMMANDS` entry, `options("heap")`, overview line under `See:`), `crates/cli/src/top/mod.rs` (extract `pub(crate) fn live_rows(engine: &Engine) -> Vec<SessionRow>` from `json`, used by both)

**Interfaces:**
- Consumes: `heap::{analyze, base::config, Heap, Entry, sanitize}`, `live_rows`.
- Produces: `pub fn run(engine: &Engine, args: &[String]) -> anyhow::Result<()>`; `pub(crate) fn resolve(rows: &[SessionRow], sel: Option<&str>, cwd: &Path) -> Result<&SessionRow, String>`; `pub(crate) fn list_line(e: &Entry, width: usize) -> String`.

Forms (options: `--raw`, `--show`, `--grep`, `--jumps`, `--config`, `--json`):

```text
agent-gc heap [<session>]               list
agent-gc heap [<session>] --raw         every entry raw, in order
agent-gc heap [<session>] --show <id>   one entry raw
agent-gc heap [<session>] --grep <text> entries whose raw contains text (case-insensitive), as list lines
agent-gc heap [<session>] --jumps       10 biggest turns with their entries
agent-gc heap --config [<path>]         Config for the folder, per install
any form + --json                       the Heap / Config / selected entries as JSON
```

- `<session>`: a row name, a `session_id` prefix (≥ 4 chars), a pid, or a path to a `.jsonl` (then install = the one whose `config_dir` contains it, cwd from `Parsed::cwd`). No selector: most recent `last_activity` among rows whose `cwd` equals the current directory. Nothing found → error listing the live names; ambiguous prefix → error naming the matches.
- Header: `<name> · ctx 542,118 exact · compacted 14:02 · base ≈92k · <n> entries` (`ctx unknown` without usage).
- List: section lines `BASE` / `CONVERSATION`, then per entry `#id  turn  kind  label` with the size right-aligned (`60,214` exact, `≈1.2k` estimate), fit to terminal width (80 when unknown, like `log`). Footer when `hidden_attachments` is non-empty: `not shown (not sent to the model): environment ×3, …`.
- `--raw`/`--show`: per entry a rule `── #37 · turn 12 · tool_result · Read src/huge.json · 60,214 exact ──`, then the sanitized raw, then a blank line.
- Analysis wrapped in `progress::while_running("reading transcript", …)`.

- [ ] **Step 1: Write failing tests in `heap.rs` and `args.rs`**:
  - `resolve_by_name_prefix_pid_and_default_cwd`; `resolve_ambiguous_prefix_names_both`.
  - `list_line_fits_width_and_marks_estimates` (width 60, exact vs `≈`).
  - `raw_escapes_are_neutralized`: raw `"a\x1b[2Jb"` printed as `a�[2Jb`.
  - in `args.rs`: `heap --raw`, `heap x --show 3`, `heap --config /tmp/x`, `heap --json` pass; `heap --rwa` fails.
- [ ] **Step 2: Run** `cargo test -p agent-gc heap args` — Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test -p agent-gc` — Expected: PASS. Then by hand: `$TARGET/debug/agent-gc heap <a live session> | head -40` and `--jumps`; check the header ctx equals `agent-gc top --json` for that session.
- [ ] **Step 5: Docs** — create `site/src/content/docs/features/heap.md` (what it shows, the forms above, what "not readable" and `≈` mean, that raw text stays local), add `{ label: 'agent-gc heap', slug: 'features/heap' }` after `features/top` in `site/astro.config.*`, add the command to `site/src/content/docs/cli.md`.
- [ ] **Step 6: Commit** `feat(cli): agent-gc heap — a session's context, raw`.

### Task 5: `top` heap overlay — state and keys

**Files:**
- Create: `crates/cli/src/top/heap_view.rs`
- Modify: `crates/cli/src/top/screen.rs` (`pub heap: Option<HeapView>`, `TopAction::Heap(usize)`, `TopAction::HeapRefresh(usize)`, key `H` on a session or agent row, keys routed to the view while open, HELP line `heap       H what is in the selected session's context`)

**Interfaces:**
- Consumes: `Heap`, `Entry`, `Kind`.
- Produces:

```rust
pub enum Tab { List, Jumps, Config }
pub struct HeapView {
    pub name: String, pub row: usize,
    pub state: Result<Option<Heap>, String>,   // Ok(None) = analyzing
    pub since: Instant,
    pub tab: Tab, pub sel: usize, pub scroll: usize,
    pub filter: String, pub filtering: bool, pub kind: Option<Kind>, pub by_size: bool,
    pub open: Option<(usize, usize)>,          // (entry id, raw scroll)
}
impl HeapView {
    pub fn new(name: String, row: usize) -> HeapView;
    pub fn loaded(&mut self, r: Result<Heap, String>);
    pub fn visible(&self) -> Vec<&Entry>;       // base then conversation, filtered, sorted
    pub fn on_key(&mut self, key: KeyEvent) -> HeapKey;
}
pub enum HeapKey { Stay, Close, Refresh }
```

Keys: `↑↓ j k`, `PgUp PgDn`, `g G`; `enter` opens the selected entry raw (`↑↓ PgUp PgDn` scroll it, `esc` back to the list); `/` filter by text in raw (enter keep, esc clear); `f` cycles kind filter over the kinds present, then none (`k` stays "up"); `s` toggles order ↔ by size (desc); `n`/`N` select next/previous entry with size ≥ 5_000; `tab` cycles List → Jumps → Config; `r` → `Refresh`; `esc`/`q` with nothing open → `Close`.

- [ ] **Step 1: Write failing tests in `heap_view.rs`**: `filter_matches_raw_text_case_insensitive`, `f_cycles_through_present_kinds_then_off`, `by_size_sorts_descending`, `n_jumps_to_next_big_entry`, `enter_opens_and_esc_returns_to_list`, `esc_on_list_closes`, `r_refreshes`; in `screen.rs`: `H_on_session_and_agent_asks_for_heap`.
- [ ] **Step 2: Run** `cargo test -p agent-gc top::` — Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test -p agent-gc top::` — Expected: PASS.
- [ ] **Step 5: Commit** `feat(top): heap overlay state and keys`.

### Task 6: `top` heap overlay — worker and rendering

**Files:**
- Modify: `crates/cli/src/top/mod.rs` (worker thread + channel), `crates/cli/src/top/render.rs` (draw the view over the list area, like `tail`), `site/src/content/docs/features/top.md` (the `H` key)

**Interfaces:**
- Consumes: `HeapView`, `HeapKey`, `TopAction::Heap/HeapRefresh`, `heap::{analyze, base::config}`, `sanitize`.
- Produces: `fn render::draw_heap(f: &mut Frame, v: &HeapView, area: Rect)`.

Worker: on `Heap(si)`/`HeapRefresh(si)` take the row's `transcript`, install and `cwd`; spawn a thread that runs `analyze(path, Some(base::config(..)))` and sends `(row key, Result<Heap, String>)`; the loop drains it with `try_recv` and calls `HeapView::loaded` if the view is still open for that row. No transcript → view shows `no transcript found for this session`. While analyzing the view shows the spinner line from `crate::progress::FRAMES` with elapsed time.

Rendering, full list area: title line `heap · <name> · ctx 542,118 exact · base ≈92k · tab list/jumps/config · esc closes`; List tab: section headings, rows `#id turn kind label size` (size dim, `≈` for estimates), selected row reversed, filter/kind/order shown in the title when active; raw pane: rule line as in the CLI, then sanitized raw lines wrapped to width, only the visible slice built; Jumps: `turn  time  +added  ctx` then its entries indented; Config: `McpServer`/`Unreadable` entries and a `not loaded` section with reasons.

- [ ] **Step 1: Write failing render tests** (TestBackend 120×30): `heap_list_shows_sections_and_marks_estimates`, `raw_pane_shows_rule_and_text`, `analyzing_shows_spinner_line`, `huge_entry_renders_only_visible_lines` (5 MB raw, test asserts it draws and the frame has 30 lines; measure that the draw takes < 50 ms).
- [ ] **Step 2: Run** `cargo test -p agent-gc top::render` — Expected: FAIL.
- [ ] **Step 3: Implement** worker wiring and `draw_heap`.
- [ ] **Step 4: Run** the full gate (fmt, clippy, `cargo test --workspace`) — Expected: PASS. Then a pty snapshot with `snap_top.py` (scratchpad): open `top`, select a session, press `H`, wait, capture; check the title ctx matches the session's CTX column. Do not send messages or `/compact` to live sessions.
- [ ] **Step 5: Commit** `feat(top): H opens a session's heap`.

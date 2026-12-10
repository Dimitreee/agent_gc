# Token Waste Audit (Wave 1) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Ship a fast, zero-install, multi-agent token-waste audit (`npx agent-gc-cli` / bare `agc`) across Claude Code, Antigravity (`agy`), and Hermes, make `agc scan` stop spawning MCP subprocesses by default, and refocus `README.md` around the audit.

**Architecture:** Add a new read-only `crates/core/src/audit/` module with a shared intermediate representation (`AgentAuditInput`) fed by three independent adapters (`claude`, `agy`, `hermes`) and rolled up by one pure `aggregate` module with a bundled list-price table into a versioned `AuditReport` (`version: 1`). Wire bare `agc` and `agc audit` to render that report (moving the existing TUI to `agc tui`), switch `Engine::scan` to `Probing::Cached` by default (opt-in `--probe`), and add the missing `"agent-gc-cli"` bin entry in `npm/agent-gc-cli/package.json`.

**Tech Stack:** Rust (`agent_gc_core`, `agent_gc_cli`), `serde`/`serde_json`, `chrono`, `rusqlite` (read-only), Node.js (`npm/agent-gc-cli`).

**Spec:** `docs/superpowers/specs/2026-12-10-token-waste-audit-design.md`

## Global Constraints

- Strictly local-only and read-only: `agc audit` MUST NEVER spawn MCP servers, `git`, or any subprocess, and MUST NEVER modify agent files or SQLite DBs (`SQLITE_OPEN_READ_ONLY` + `busy_timeout`).
- `agc scan` MUST NOT spawn MCP subprocesses by default (`Probing::Cached`); live stdio probing is opt-in via `agc scan --probe`.
- Never fabricate data: missing fields, unknown models (`unpriced`), and unsupported metrics (Hermes `Bloated sessions`) must be explicitly flagged, never estimated silently.
- Preserve all existing subcommands (`scan`, `top`, `heap`, `run`, `hooks`, `clean`, `restore`, `log`, `toggle`, `budget`, `auto`, `notify`, `limits`, `sched`); only bare `agc` changes (runs `audit`, old TUI moves to `agc tui`) and `scan` defaults to cached MCP probes.
- Cross-platform macOS (`darwin`) and Linux (`linux-x64`); `npm/agent-gc-cli/package.json` must expose `"agent-gc-cli": "bin/agent-gc.js"` in `bin`.
- JSON output contract is `"version": 1` with full normalized breakdowns (`agents`, `models`, `mcp_servers`, `shell_commands`, `repeated_reads`, `bloated_sessions`, `top_leaks`, `next_actions`).

## Review Focus

1. **Zero sessions / no agents installed on machine:** Running `agc` on a fresh machine (no `~/.claude`, no `~/.gemini/antigravity*`, no `~/.hermes`) must exit `0` with a helpful "no agent sessions found in the last N days" message (and valid empty JSON for `--json`), never panic or divide by zero. *(Pinned in Task 1 & Task 5)*
2. **Malformed JSONL lines and missing/older Hermes SQLite tables:** Truncated JSON lines in Claude/Antigravity transcripts and a Hermes `state.db` missing `session_model_usage` or `actual_cost_usd` must be skipped gracefully without failing the audit. *(Pinned in Tasks 2, 3, 4)*
3. **Unknown / future model names:** A model not in the bundled price table (e.g., `claude-opus-9-9` or `custom-local-llm`) must still count in raw tokens/turns, be excluded from cost-weighted shares, and surface in `unpriced_models` rather than showing `$0.00` silently. *(Pinned in Task 1)*
4. **Subagent isolation for p90 context & repeated reads:** Short subagent transcripts must not pull down main-session `Bloated sessions` p90, and a subagent reading a file its parent already read must not be counted as an in-context duplicate read. *(Pinned in Tasks 1 & 2)*
5. **Bare `agc` with flags (`agc --days 30`, `agc --json`) vs unknown flags (`agc --bogus`):** Bare `agc` must accept audit flags directly without requiring the word `audit`, while unknown flags still fail via `args::check` before running. *(Pinned in Task 5)*

## File Structure

- Create: `crates/core/src/audit/mod.rs` — public types (`AuditOptions`, `AuditReport`, `AgentKind`, `AgentAuditInput`), top-level `run(&AuditOptions) -> AuditReport`.
- Create: `crates/core/src/audit/pricing.rs` — bundled per-1M token list-price table and cost-weight helper.
- Create: `crates/core/src/audit/aggregate.rs` — pure aggregation, cost-weighted bucket shares, dynamic leak ranking, `Next: Biggest win` selector.
- Create: `crates/core/src/audit/claude.rs` — Claude Code JSONL adapter (main + `/subagents/*.jsonl`).
- Create: `crates/core/src/audit/agy.rs` — Antigravity (`agy`) JSONL adapter (`~/.gemini/antigravity-cli/brain` + `~/.gemini/antigravity/brain`).
- Create: `crates/core/src/audit/hermes.rs` — Hermes read-only SQLite adapter (`state.db`).
- Modify: `crates/core/src/lib.rs` — export `pub mod audit;`.
- Modify: `crates/core/src/agent.rs`, `crates/core/src/engine.rs`, `crates/core/src/claude/sources.rs`, `crates/core/src/codex/mod.rs`, `crates/core/src/hermes/mod.rs` — allow `Probing` mode selection so `Engine::scan_here` defaults to `Probing::Cached` and supports `probe: bool`.
- Create: `crates/cli/src/audit.rs` — terminal renderer (respecting `NO_COLOR`/non-TTY) and CLI argument parser for `audit`.
- Modify: `crates/cli/src/args.rs` — add `audit` and `tui` commands, `--probe` on `scan`, allow audit options on bare `agc`.
- Modify: `crates/cli/src/main.rs` — route bare `agc` and `agc audit` to `audit::run`, `agc tui` to `tui::run`, `agc scan` to cached-by-default (`--probe` for live).
- Modify: `npm/agent-gc-cli/package.json` & `npm/agent-gc-cli/bin/platform.test.js` — add `"agent-gc-cli"` bin entry and test it.
- Modify: `README.md` — lead with `npx agent-gc-cli` and multi-agent audit output.

---

### Task 1: Core Audit Model, Pricing Table & Aggregator

**Files:**
- Create: `crates/core/src/audit/mod.rs`
- Create: `crates/core/src/audit/pricing.rs`
- Create: `crates/core/src/audit/aggregate.rs`
- Modify: `crates/core/src/lib.rs`

**Interfaces:**
- Produces:
  - `pub enum AgentKind { Claude, Agy, Hermes }` (with `as_str(&self) -> &'static str` returning `"claude" | "agy" | "hermes"`, `label(&self) -> &'static str`).
  - `pub struct AuditOptions { pub days: Option<u32>, pub agents: Vec<AgentKind>, pub now: DateTime<Utc> }`
  - `pub struct RawTurn { pub model: String, pub input_tokens: u64, pub cache_write_tokens: u64, pub cache_read_tokens: u64, pub output_tokens: u64, pub context_tokens: Option<u64>, pub explicit_cost_usd: Option<f64> }`
  - `pub struct RawToolResult { pub kind: ToolLeakKind, pub label: String, pub chars: usize, pub file_path: Option<String> }` where `ToolLeakKind { Mcp, Shell, Read, Other }`.
  - `pub struct RawSession { pub id: String, pub is_subagent: bool, pub turns: Vec<RawTurn>, pub tool_results: Vec<RawToolResult>, pub peak_context: Option<u64> }`
  - `pub struct AgentAuditInput { pub agent: AgentKind, pub sessions: Vec<RawSession>, pub supports_peak_context: bool, pub cross_window_cumulative: bool }`
  - `pub fn pricing::lookup(model: &str) -> Option<ModelPrice>`
  - `pub fn aggregate::build(inputs: Vec<AgentAuditInput>, window_days: Option<u32>) -> AuditReport`
  - `pub struct AuditReport` (`Serialize`, `version: u32` = `1`, `window_days`, `agents`, `models`, `mcp_servers`, `shell_commands`, `repeated_reads`, `bloated_sessions`, `cost_shares`, `total_cost_usd`, `unpriced_models`, `subagent_turn_pct`, `top_leaks`, `next_actions`).

- [ ] **Step 1: Write failing unit tests for pricing and aggregation**

In `crates/core/src/audit/pricing.rs` (`#[cfg(test)] mod tests`) and `crates/core/src/audit/aggregate.rs` (`#[cfg(test)] mod tests`):
- `pricing::matches_claude_gemini_openai_prefixes`: asserts `lookup("claude-opus-5-5-medium")`, `lookup("claude-sonnet-4-6")`, `lookup("claude-haiku-4-5")`, `lookup("gemini-2.5-pro")`, `lookup("gpt-5")` return `Some(_)`, and `lookup("custom-local-llm")` returns `None`.
- `aggregate::empty_inputs_produce_zero_report_without_nan`: passes `vec![]`, asserts `report.version == 1`, `report.total_cost_usd == 0.0`, `report.agents.is_empty()`, `report.top_leaks.is_empty()`.
- `aggregate::cost_weighted_shares_and_unpriced_models`: passes turns with `claude-opus-5-5` (high `cache_read`, moderate `cache_creation`, `output`) plus an unknown model `custom-llm`; asserts `cost_shares` reflect list-price weights (not raw token shares), `unpriced_models == vec!["custom-llm"]`, and `custom-llm` tokens are still counted in `models`.
- `aggregate::subagents_excluded_from_bloated_p90_and_cross_context_rereads`: passes 1 main session (`peak_context: Some(150_000)`, reads `a.rs` twice) + 3 short subagent sessions (`peak_context: Some(5_000)`, each reading `a.rs` once); asserts `bloated_sessions.p90_context == Some(150_000)`, `bloated_sessions.over_100k == 1`, `repeated_reads.files == 1`, and `subagent_turn_pct > 0.0`.
- `aggregate::ranks_tool_leaks_and_picks_biggest_win`: passes `Shell` (4.5M chars, top `git`, 9 calls >20k) and `Mcp` (3.8M chars, `mcp:atlassian` 3.2M + `mcp:gitlab` 0.6M, 57 calls >20k); asserts `top_leaks[0].category == "shell"` (4.5M), `top_leaks[1].category == "mcp"` (3.8M, top `mcp:atlassian`), and `next_actions[0]` names `mcp:atlassian` (or whichever single named offender has the most chars).
- `aggregate::hermes_unavailable_for_bloated_sessions`: passes an `AgentAuditInput` with `agent: Hermes, supports_peak_context: false`; asserts `bloated_sessions.unavailable_agents == vec!["hermes"]`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p agent-gc-core audit::`
Expected: FAIL (module/functions not yet defined)

- [ ] **Step 3: Implement `crates/core/src/audit/{mod.rs, pricing.rs, aggregate.rs}` and export `pub mod audit;` in `crates/core/src/lib.rs`**

Pin exact spec constants:
- `FAT_RESULT_CHARS: usize = 20_000`
- `BLOATED_CONTEXT_TOKENS: u64 = 100_000`
- `REPORT_VERSION: u32 = 1`
- Repeated reads keyed by `(session.id, file_path)` (since each subagent is its own `RawSession` with its own `id`), counting wasted chars as `total_chars_for_file * (count - 1) / count`.
- When `RawTurn.explicit_cost_usd` is `Some(c)`, use `c` for `total_cost_usd`, while computing `cost_shares` buckets from token counts × `pricing::lookup(model)` weights (skipping unpriced models from `cost_shares`).

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p agent-gc-core audit::`
Expected: PASS (all 6 tests pass)

- [ ] **Step 5: Commit**

```bash
git add crates/core/src/lib.rs crates/core/src/audit/
git commit -m "feat(audit): core report model, pricing table, and aggregator"
```

---

### Task 2: Claude Code Audit Adapter

**Files:**
- Create: `crates/core/src/audit/claude.rs`
- Modify: `crates/core/src/audit/mod.rs`

**Interfaces:**
- Consumes: `AgentAuditInput`, `RawSession`, `RawTurn`, `RawToolResult`, `ToolLeakKind` from `audit/mod.rs`; `claude::discover::discover_installs` from `crates/core/src/claude/discover.rs`.
- Produces:
  - `pub fn collect_from_roots(roots: &[PathBuf], cutoff: Option<DateTime<Utc>>) -> AgentAuditInput`
  - `pub fn collect(cutoff: Option<DateTime<Utc>>) -> AgentAuditInput`

- [ ] **Step 1: Write failing unit tests in `crates/core/src/audit/claude.rs`**

Tests using `tempfile::tempdir()`:
- `claude_parses_turns_mcp_bash_rereads_and_subagents`: writes a main transcript `projects/p/s1.jsonl` (with `assistant` usage + `tool_use` for `mcp__plugin_atlassian__search`, `Bash` with `cd /tmp && git status`, and two `Read` calls on `/tmp/foo.rs`, plus matching `user` `tool_result` entries) and a subagent transcript `projects/p/s1/subagents/agent-1.jsonl` (reading `/tmp/foo.rs` once); asserts 2 `RawSession`s (1 main `is_subagent: false`, 1 subagent `is_subagent: true`), `Mcp` label `"mcp:plugin_atlassian"`, `Shell` label `"git"`, and `Read` entries carry `file_path: Some("/tmp/foo.rs")`.
- `claude_filters_entries_by_cutoff_and_skips_malformed_lines`: writes a file containing 1 old entry (before cutoff), 1 malformed JSON line `"{broken"`, and 1 recent entry (after cutoff); asserts only the recent entry is collected and no error occurs.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p agent-gc-core audit::claude::`
Expected: FAIL

- [ ] **Step 3: Implement `crates/core/src/audit/claude.rs`**

Walk `root/projects/**/*.jsonl`, skip files with `mtime < cutoff` before opening, stream line-by-line with `BufReader`, filter entries by RFC3339 `timestamp >= cutoff`, map `mcp__<server>__*` → `ToolLeakKind::Mcp` (`mcp:<server>`), `Bash` → `ToolLeakKind::Shell` (extract command basename after leading `cd ... &&`), `Read` → `ToolLeakKind::Read` with `file_path`, set `supports_peak_context: true`, `cross_window_cumulative: false`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p agent-gc-core audit::claude::`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/core/src/audit/claude.rs crates/core/src/audit/mod.rs
git commit -m "feat(audit): Claude Code transcript adapter"
```

---

### Task 3: Antigravity (`agy`) Audit Adapter

**Files:**
- Create: `crates/core/src/audit/agy.rs`
- Modify: `crates/core/src/audit/mod.rs`

**Interfaces:**
- Consumes: `AgentAuditInput`, `RawSession`, `RawTurn`, `RawToolResult`, `ToolLeakKind` from `audit/mod.rs`.
- Produces:
  - `pub fn collect_from_roots(brain_dirs: &[PathBuf], cutoff: Option<DateTime<Utc>>) -> AgentAuditInput`
  - `pub fn collect(cutoff: Option<DateTime<Utc>>) -> AgentAuditInput`

- [ ] **Step 1: Write failing unit tests in `crates/core/src/audit/agy.rs`**

Tests using `tempfile::tempdir()` with real Antigravity `transcript.jsonl` shape (`PLANNER_RESPONSE` with `model`, `input_tokens`, `cache_read_tokens`, `output_tokens`, `tool_calls` + subsequent `GENERIC` tool-result steps with `content`):
- `agy_parses_planner_responses_and_links_tool_results`: writes `<conv>/.system_generated/logs/transcript.jsonl` with `PLANNER_RESPONSE` calling `call_mcp_tool` (`ServerName: "serena"`), `run_command` (`CommandLine: "cargo test"`), and `read_file` (`Path: "/a/b.rs"`), followed by 3 `GENERIC` result steps; asserts 1 `RawSession` with exact token counts, `peak_context = Some(input_tokens + cache_read_tokens)`, `Mcp` (`"mcp:serena"`), `Shell` (`"cargo"`), and `Read` (`file_path: Some("/a/b.rs")`).
- `agy_skips_malformed_lines_and_respects_cutoff`: writes old + malformed + recent entries; asserts only recent entry counted and no crash.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p agent-gc-core audit::agy::`
Expected: FAIL

- [ ] **Step 3: Implement `crates/core/src/audit/agy.rs`**

Discover `~/.gemini/antigravity-cli/brain` and `~/.gemini/antigravity/brain` (overridable via `AGY_BRAIN_DIRS` env var if set for testing/custom installs). For each `<conv>/.system_generated/logs/transcript.jsonl`, pre-filter by `mtime`, stream lines, filter by `created_at >= cutoff`, queue `tool_calls` from each `PLANNER_RESPONSE` and match subsequent non-user/non-planner result steps (`GENERIC` etc.) in order to attribute `content.chars().count()` to `Mcp` (`call_mcp_tool` → `ServerName`), `Shell` (`run_command` → first binary token), or `Read` (`read_file`/`view_file` → `Path`). Set `cache_write_tokens: 0`, `supports_peak_context: true`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p agent-gc-core audit::agy::`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/core/src/audit/agy.rs crates/core/src/audit/mod.rs
git commit -m "feat(audit): Antigravity (agy) transcript adapter"
```

---

### Task 4: Hermes Audit Adapter & Unified `audit::run`

**Files:**
- Create: `crates/core/src/audit/hermes.rs`
- Modify: `crates/core/src/audit/mod.rs`

**Interfaces:**
- Consumes: `AgentAuditInput`, `RawSession`, `RawTurn`, `RawToolResult`, `ToolLeakKind`, `aggregate::build`, `claude::collect`, `agy::collect`.
- Produces:
  - `pub fn hermes::collect_from_dir(dir: &Path, cutoff: Option<DateTime<Utc>>) -> AgentAuditInput`
  - `pub fn hermes::collect(cutoff: Option<DateTime<Utc>>) -> AgentAuditInput`
  - `pub fn audit::run(opts: &AuditOptions) -> AuditReport`

- [ ] **Step 1: Write failing unit tests in `crates/core/src/audit/hermes.rs`**

Tests creating a temporary SQLite `state.db` via `rusqlite::Connection`:
- `hermes_reads_usage_subagents_and_tool_messages`: creates `sessions`, `session_model_usage`, and `messages` tables with 1 top-level session + 1 child session (`parent_session_id` set), `actual_cost_usd` on one row and `NULL` (`estimated_cost_usd` set) on another, plus tool-role messages (`tool_name = "terminal"`, `tool_name = "mcp_atlassian_search"`); asserts `supports_peak_context == false`, `cross_window_cumulative == true`, subagent flag set on child session, explicit cost preferred, and tool messages classified.
- `hermes_tolerates_missing_tables_and_missing_db`: passes an empty tempdir and a SQLite DB with no tables; asserts empty `sessions` and no panic/error.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p agent-gc-core audit::hermes::`
Expected: FAIL

- [ ] **Step 3: Implement `crates/core/src/audit/hermes.rs` and `audit::run` in `crates/core/src/audit/mod.rs`**

Open `dir.join("state.db")` with `OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX` + `busy_timeout(500ms)`. Query `session_model_usage` joined with `sessions` (`last_seen >= cutoff_unix`), and `messages` (`role = 'tool'` or `tool_name IS NOT NULL`, `timestamp >= cutoff_unix`). Wire `audit::run(opts)` to call only the selected adapters in `opts.agents` (default: all three `[Claude, Agy, Hermes]`) and pass non-empty inputs to `aggregate::build`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p agent-gc-core audit::`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/core/src/audit/hermes.rs crates/core/src/audit/mod.rs
git commit -m "feat(audit): Hermes SQLite adapter and unified audit::run"
```

---

### Task 5: CLI `audit` Command, Default-Command Switch (`agc` → `audit`, `agc tui`), and `scan` Cached-by-Default (`--probe`)

**Files:**
- Create: `crates/cli/src/audit.rs`
- Modify: `crates/cli/src/args.rs`
- Modify: `crates/cli/src/main.rs`
- Modify: `crates/core/src/agent.rs`
- Modify: `crates/core/src/engine.rs`
- Modify: `crates/core/src/claude/sources.rs`
- Modify: `crates/core/src/codex/mod.rs`
- Modify: `crates/core/src/hermes/mod.rs`
- Test: `crates/cli/tests/audit.rs`

**Interfaces:**
- Consumes: `agent_gc_core::audit::{run, AuditOptions, AuditReport, AgentKind}`, `agent_gc_core::mcp_probe::Probing`.
- Produces:
  - `Engine::scan_with_probe(&self, here: Option<&Path>, probe: bool) -> (Report, Option<RepoBudget>)` (with `Engine::scan(&self)` and `Engine::scan_here(&self, here)` defaulting to `probe = false`).
  - `pub fn cli::audit::run(args: &[String]) -> anyhow::Result<()>`
  - `pub fn cli::audit::render(report: &AuditReport, color: bool) -> String`

- [ ] **Step 1: Write failing tests for CLI args, renderer, and `scan` cached default**

- In `crates/cli/src/args.rs` tests:
  - `bare_agc_accepts_audit_options`: asserts `check(&["--days".into(), "30".into()]) == Ok(Check::Run)`, `check(&["--json".into()]) == Ok(Check::Run)`, `check(&["--agent".into(), "claude,agy".into()]) == Ok(Check::Run)`, and `check(&["--bogus".into()])` returns `Err(_)`.
  - `tui_and_scan_probe_accepted`: asserts `check(&["tui".into()]) == Ok(Check::Run)` and `check(&["scan".into(), "--probe".into()]) == Ok(Check::Run)`.
- In `crates/cli/src/audit.rs` tests:
  - `render_empty_report_is_helpful`: asserts empty `AuditReport` renders a clear "No agent sessions found" message without panicking.
  - `render_populated_report_matches_spec_sections`: asserts rendered output contains `Agents:`, `Spend (API list-price equiv):`, `Cost share:`, `Top token leaks`, `hermes n/a`, and `Next:`.
- In `crates/cli/tests/audit.rs`:
  - Integration test invoking the `agent-gc` binary with `--json --days 14` against empty temp `HOME` / `CLAUDE_CONFIG_DIR` / `HERMES_HOME` / `AGY_BRAIN_DIRS`; asserts exit 0 and valid JSON with `"version": 1`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p agent-gc-cli audit`
Expected: FAIL

- [ ] **Step 3: Implement `scan` cached-by-default (`Probing::Cached` unless `--probe`) and CLI `audit` / `tui` routing**

- Add `sources_with(&self, install: &Install, probing: &Probing) -> Vec<Source>` on `Agent` trait (defaulting `sources(&self, install, store)` to `Probing::cached(store)` or wiring `Engine::scan_with_probe(here, probe)` to pass `Probing::Start(&self.store)` only when `probe == true`).
- Update `crates/cli/src/args.rs`: add `"audit"` (`--days`, `--all`, `--agent`, `--json`, `--no-color`), `"tui"` (no operands), add `"--probe"` to `"scan"`, allow audit options when `cmd` starts with `-` (treating bare `agc --days 30` as `audit`), update `HELP` so `agc` / `audit` is at the top and `tui` is listed.
- Update `crates/cli/src/main.rs`: route `None | Some("audit")` (and bare flag args) to `audit::run(&args)` **before** constructing `Engine::system()` so `audit` never touches `Engine` or spawns anything; route `Some("tui")` to `tui::run(&engine)`; route `Some("scan")` to `engine.scan_with_probe(..., has("--probe"))`.
- Implement `crates/cli/src/audit.rs` with clean formatting respecting `NO_COLOR` and `IsTerminal`.

- [ ] **Step 4: Run full workspace tests to verify everything passes**

Run: `cargo test --workspace`
Expected: PASS (no regressions in existing CLI/core tests)

- [ ] **Step 5: Commit**

```bash
git add crates/core/src/ crates/cli/src/ crates/cli/tests/
git commit -m "feat(cli): default to multi-agent token audit, move TUI to agc tui, cache scan probes by default"
```

---

### Task 6: Fix `npx agent-gc-cli` Zero-Install Bin Entry

**Files:**
- Modify: `npm/agent-gc-cli/package.json`
- Modify: `npm/agent-gc-cli/bin/platform.test.js`

**Interfaces:**
- Produces: `"bin": { "agent-gc-cli": "bin/agent-gc.js", "agent-gc": "bin/agent-gc.js", "agc": "bin/agent-gc.js" }` in `npm/agent-gc-cli/package.json`.

- [ ] **Step 1: Write failing test in `npm/agent-gc-cli/bin/platform.test.js`**

Add a test asserting `package.json`'s `bin` object has `"agent-gc-cli"`, `"agent-gc"`, and `"agc"` all pointing to `"bin/agent-gc.js"`.

- [ ] **Step 2: Run test to verify it fails**

Run: `node --test npm/agent-gc-cli/bin/platform.test.js`
Expected: FAIL (`bin["agent-gc-cli"]` is `undefined`)

- [ ] **Step 3: Update `npm/agent-gc-cli/package.json`**

Add `"agent-gc-cli": "bin/agent-gc.js"` to `bin` and update `description` to lead with multi-agent token-waste audit (`"Find where your coding agents waste tokens (Claude Code, Antigravity, Hermes), switch off unused sources, and clean up leftovers."`).

- [ ] **Step 4: Run test to verify it passes**

Run: `node --test npm/agent-gc-cli/bin/platform.test.js`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add npm/agent-gc-cli/package.json npm/agent-gc-cli/bin/platform.test.js
git commit -m "fix(npm): expose agent-gc-cli bin so npx agent-gc-cli works directly"
```

---

### Task 7: README Refocus for Wave 1

**Files:**
- Modify: `README.md`

**Interfaces:**
- Consumes: real output from running `cargo run -p agent-gc-cli -- --days 14` on the owner's machine (sanitized of any private repo/project names if needed).

- [ ] **Step 1: Run the built binary locally to verify real output and speed**

Run: `cargo build --release -p agent-gc-cli && time ./target/release/agent-gc`
Expected: exits 0 in <3s, prints multi-agent audit for Claude Code, Antigravity, and Hermes.

- [ ] **Step 2: Rewrite the top fold of `README.md`**

Lead with:
1. One-sentence pitch: find where your coding agents actually waste tokens (Claude Code, Antigravity, Hermes) — local-only, zero telemetry.
2. Zero-install command: `npx agent-gc-cli` (no install needed).
3. A real, clean terminal output block from `agc audit`.
4. Move `agc run`, `agc hooks`, `agc scan` (noting cached default + `--probe`), `agc tui`, and the tray app below the fold cleanly.

- [ ] **Step 3: Verify `cargo test --workspace` and check `git diff --stat`**

Run: `cargo test --workspace`
Expected: PASS

- [ ] **Step 4: Commit**

```bash
git add README.md
git commit -m "docs: lead README with npx agent-gc-cli multi-agent token audit"
```

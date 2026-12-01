# top: limit share and stall diagnosis Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Show each Claude Code session's estimated share of its account's 5-hour plan limit in `agent-gc top`, and explain what a stalled `busy` session is waiting on.

**Architecture:** An opt-in `agent-gc statusline` command (installed by `agent-gc limits on`) records Claude Code's `rate_limits` per install. The core gains a weighted-token log in the transcript reader, a limits module that splits each account's 5-hour percentage across its sessions, a CPU-aware process sampler and a stall diagnoser. The TUI and `top --json` show both.

**Tech Stack:** Rust 2021, ratatui 0.29, sysinfo 0.33, serde_json, chrono. No new dependencies.

**Spec:** `docs/superpowers/specs/2026-12-01-top-limits-stall-design.md`

## Global Constraints

- All user-facing text (TUI, CLI output, README) is English and contains no emoji.
- No network calls. Account ids from `.claude.json` (`oauthAccount.accountUuid`) are read for grouping only and never printed, logged or written to agent-gc files except as an opaque key in memory.
- Diagnosis only: nothing in this plan signals, kills or types into a process or session.
- Weights: `input + 1.25 * cache_creation + 0.1 * cache_read + 5 * output`.
- Stall threshold default `120` s (`top_stall_secs`); snapshot stale after `15` min or past `resets_at`; status line writes debounced to `10` s; agent-gc's own status line work under `50` ms; wrapped user command limit `5` s.
- Shares are labelled estimates (`~12%`); the fallback is labelled relative (`31% of usage`).
- Tests never touch the real HOME, real Claude Code, iTerm or tmux. Build with `CARGO_TARGET_DIR=$HOME/Personal/agent-gc/target-limits`. Before each commit: `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`.

## Review Focus

1. **Status line input without `rate_limits`** (API-key or Bedrock sessions, `rate_limits_available: false`): prints the wrapped output or nothing, never writes a snapshot, exits 0. Test in Task 3.
2. **Snapshot past `resets_at`** (a new block started, nobody ran the status line yet): the old percentage must not be split; fallback applies. Test in Task 5.
3. **Wrapped user status line that hangs or exits non-zero:** killed at 5 s, the last good output is reused, Claude Code still gets a line. Test in Task 3.
4. **A session with several MCP servers running at 0% CPU** while a tool runs: those children predate the tool call and must not produce "may be waiting for input". Test in Task 7.
5. **First frame of `top`** (no CPU sample yet): shows `CPU ?`, never `0% CPU`, and never "may be waiting for input". Test in Task 7.

---

### Task 1: Transcript reader: weighted-token log and pending tool details

**Files:**
- Modify: `crates/core/src/top/transcript.rs`

**Interfaces:**
- Produces:
  ```rust
  pub fn weight(u: &serde_json::Value) -> f64; // from a `usage` object, ratios above
  #[derive(Clone, Debug, PartialEq)]
  pub struct PendingTool { pub name: String, pub summary: String, pub at: DateTime<Utc>, pub id: String }
  // new TranscriptStats fields:
  pub usage_log: Vec<(DateTime<Utc>, f64)>,   // one entry per assistant message id (split lines counted once), last 7 h kept
  pub pending_tool: Option<PendingTool>,      // the open tool_use of the latest reply (first one if several)
  impl TranscriptReader { pub fn weight_since(&self, t: DateTime<Utc>) -> f64; }
  pub const USAGE_KEEP: chrono::Duration = chrono::Duration::hours(7);
  ```
  `summary`: first 60 chars of `input.command` (Bash), `input.file_path` (Edit/Write/Read), `input.url` (WebFetch), `input.description` (Agent/Task), else empty.
  First open: the adaptive tail window also keeps widening (same doubling, same 16 MB cap) until the oldest parsed timestamp is at least 5 h before the newest one, so `weight_since(now - 5h)` is complete for normal files.
  Split replies: Claude Code writes one line per content block sharing `message.id` and repeating `usage`; count each `message.id` once.

- [ ] **Step 1: tests** `weight_uses_price_ratios` (`{input 100, cache_creation 100, cache_read 1000, output 10}` → `100 + 125 + 100 + 50 = 375.0`), `split_reply_weighed_once` (two lines same `message.id` → one log entry), `weight_since_sums_window` (entries at now-6h, now-4h, now-1h → `weight_since(now-5h)` = sum of last two), `first_open_reaches_back_five_hours` (file whose last 256 KB covers only 1 h → log still contains the entry from 4 h ago), `pending_tool_summary_for_bash` (`tool_use Bash {command: "cargo test --workspace"}` without result → `PendingTool{name:"Bash", summary:"cargo test --workspace", ..}`; after its `tool_result` → `None`), `pending_agent_tool_uses_description`.
- [ ] **Step 2:** `cargo test -p agent-gc-core top::transcript` → FAIL (missing items).
- [ ] **Step 3:** implement; prune `usage_log` entries older than `USAGE_KEEP` relative to the newest entry.
- [ ] **Step 4:** tests → PASS.
- [ ] **Step 5:** commit `feat(top): weighted usage log and pending tool details in the transcript reader`.

---

### Task 2: Limits snapshot and account grouping

**Files:**
- Create: `crates/core/src/top/limits.rs` (add `pub mod limits;` to `top/mod.rs`)

**Interfaces:**
- Produces:
  ```rust
  #[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
  pub struct Window { pub used_percentage: f64, pub resets_at: i64 }
  #[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
  pub struct Snapshot { pub at: DateTime<Utc>, pub five_hour: Option<Window>, pub seven_day: Option<Window> }
  pub fn parse_status_input(json: &serde_json::Value) -> Option<(Option<Window>, Option<Window>)>; // None when rate_limits absent/null
  pub fn snapshot_path(data_dir: &Path, install_id: &str) -> PathBuf; // <data_dir>/limits/<slug>.json, slug = install_id with non [A-Za-z0-9._-] → '_'
  pub fn write_snapshot(path: &Path, s: &Snapshot, now: DateTime<Utc>) -> anyhow::Result<bool>; // false = debounced (same windows written < 10 s ago)
  pub fn read_snapshot(path: &Path) -> Option<Snapshot>;
  pub fn is_fresh(s: &Snapshot, now: DateTime<Utc>) -> bool; // at within 15 min and now < five_hour.resets_at
  pub fn account_key(inst: &Installation, home: &Path) -> Option<String>; // accountUuid, read with a one-field struct
  pub fn group_by_account(installs: &[Installation], home: &Path) -> Vec<Vec<String>>; // install ids per account; unknown account → own group
  ```
  Global config file: `home/.claude.json` when `inst.config_dir == home.join(".claude")`, else `inst.config_dir/.claude.json`.

- [ ] **Step 1: tests** `parses_rate_limits` (`{"rate_limits":{"five_hour":{"used_percentage":42.5,"resets_at":1796160000},"seven_day":{"used_percentage":18,"resets_at":1796500000}}}`), `no_rate_limits_is_none` (absent, `null`, and `rate_limits_available: false`), `write_is_atomic_and_debounced` (same windows within 10 s → `false`, file unchanged; changed percentage → `true`), `stale_after_15_minutes`, `stale_after_reset`, `installs_with_same_account_grouped`, `different_accounts_separate`, `unreadable_global_config_is_own_group`, `account_key_never_written_anywhere` (after `group_by_account` the data dir contains no file with the uuid string).
- [ ] **Step 2:** → FAIL. **Step 3:** implement (atomic write via `config_edit::write_atomic`). **Step 4:** → PASS.
- [ ] **Step 5:** commit `feat(top): plan limit snapshots per install, grouped by account`.

---

### Task 3: `agent-gc statusline`

**Files:**
- Create: `crates/cli/src/statusline.rs`
- Modify: `crates/cli/src/main.rs` (hidden subcommand `statusline --install <id>`, not in USAGE), `crates/core/src/store.rs` (`Settings.wrapped_status_line: BTreeMap<String, serde_json::Value>` with `#[serde(default)]`)

**Interfaces:**
- Consumes: Task 2 (`parse_status_input`, `snapshot_path`, `write_snapshot`).
- Produces: `pub fn render(input: &[u8], wrapped: Option<&str>, data_dir: &Path, install_id: &str, now: DateTime<Utc>, run: &dyn Fn(&str, &[u8]) -> Option<String>) -> String` (pure enough to test; `run` executes the wrapped command with stdin and the 5 s limit, `None` on timeout/failure); `pub fn main(install_id: &str)` reads stdin (at most 1 MB), loads the wrapped command from settings, prints `render(...)`, always exits 0.
  Line format: ours = `5h 42% · 7d 18%` (integer percent, omit a missing window, empty when no `rate_limits`). With wrapped output `W`: `W · 5h 42% · 7d 18%`; with no limits: `W`.
  Last good wrapped output cached at `<data_dir>/limits/<slug>.wrapped.txt`; used when `run` returns `None`.
  Reuse `top::terminal::output_within` for the 5 s limit (stdin piped).

- [ ] **Step 1: tests** `line_with_both_windows`, `line_without_rate_limits_is_empty_and_writes_nothing` (Review Focus 1), `malformed_input_prints_nothing`, `oversized_input_ignored` (2 MB stdin → empty line, no panic), `wrapped_output_joined`, `wrapped_failure_reuses_last_good` (Review Focus 3: first call `run` → `Some("main ok")`; second call `run` → `None` → line starts with `main ok`), `snapshot_written_for_install`.
- [ ] **Step 2:** → FAIL. **Step 3:** implement. **Step 4:** → PASS.
- [ ] **Step 5:** commit `feat(limits): statusline command that records plan limits`.

---

### Task 4: `agent-gc limits on|off|status`

**Files:**
- Create: `crates/cli/src/limits.rs`
- Modify: `crates/cli/src/main.rs` (dispatch, USAGE gains `agent-gc limits on|off|status`)

**Interfaces:**
- Consumes: Task 3 (`Settings.wrapped_status_line`), `config_edit::edit_json`, the `notice.rs` patterns (`current_exe`, quoting a path with spaces, refusal when run via `npx` — copy the check `notify` uses).
- Produces: `pub fn set_limits(engine: &Engine, exe: &Path, on: bool) -> anyhow::Result<usize>`; `pub fn status(engine: &Engine, now: DateTime<Utc>) -> Vec<String>` (one line per Claude install: `~/.claude: on, snapshot 2m old` / `on, wraps your status line` / `off`).
  `on` sets `statusLine = {"type":"command","command":"<exe> statusline --install <install-id>","refreshInterval":30}` per Claude install; an existing non-agent-gc `statusLine` is saved to `wrapped_status_line[install_id]` (its `command` string is what `statusline` runs) before being replaced. `off` restores the saved value exactly, or removes the key, and clears the saved entry. Idempotent both ways.

- [ ] **Step 1: tests** `on_then_off_restores_absent_key`, `on_then_off_restores_user_status_line_exactly` (fixture `{"statusLine":{"type":"command","command":"~/bin/line.sh","padding":1}}` → after on/off the `statusLine` value is equal), `on_twice_is_idempotent`, `status_reports_wrapped_and_age`, `backup_made_before_edit`.
- [ ] **Step 2:** → FAIL. **Step 3:** implement. **Step 4:** → PASS.
- [ ] **Step 5:** commit `feat(limits): limits on/off/status installs the status line`.

---

### Task 5: Share of the 5-hour window

**Files:**
- Modify: `crates/core/src/top/snapshot.rs` (wire-up), `crates/core/src/top/limits.rs` (computation)

**Interfaces:**
- Consumes: Task 1 (`weight_since`), Task 2 (snapshots, `group_by_account`, `is_fresh`).
- Produces:
  ```rust
  #[derive(Serialize, Clone, Debug, PartialEq)]
  pub enum Share { Estimated(f64), Relative(f64) } // percent points
  #[derive(Serialize, Clone, Debug)]
  pub struct AccountLimits { pub installs: Vec<String>, pub five_hour: Option<Window>, pub seven_day: Option<Window>, pub fresh: bool, pub other: Option<Share> }
  pub fn split(used_pct: Option<f64>, weights: &[(String, f64)], other_weight: f64) -> (Vec<(String, Share)>, Option<Share>);
  // SessionRow gains: pub share_5h: Option<Share>
  // Top::snapshot gains a data_dir/home input and returns (Vec<SessionRow>, Vec<AccountLimits>) via a new method `snapshot_with_limits(...)`; the existing `snapshot` keeps its signature.
  ```
  Window start per account: `five_hour.resets_at - 5h` when fresh, else `now - 5h`. Session weight = its transcript's `weight_since(start)` plus its subagents'. `other_weight` = weights of transcripts of the same account's installs modified since `start` that belong to no live row (closed sessions, read tail-only once and cached by path+mtime). `split`: fresh → `Estimated(used * w / total)`; not fresh or no snapshot → `Relative(100 * w / total)`; `total == 0` → no shares.

- [ ] **Step 1: tests** `split_estimated_proportional` (`used 40`, weights `a 300, b 100`, other `0` → `a 30.0, b 10.0`), `split_with_other` (other weight 100 → `a 24, b 8, other 8`), `stale_snapshot_falls_back_to_relative` (Review Focus 2: snapshot past `resets_at` → `Relative`), `window_starts_at_block_start` (usage at `resets_at - 6h` excluded), `subagent_weight_added_to_parent`, `accounts_split_separately` (two installs, different accounts, each gets its own percentages).
- [ ] **Step 2:** → FAIL. **Step 3:** implement. **Step 4:** → PASS.
- [ ] **Step 5:** commit `feat(top): estimated share of each account's 5-hour window`.

---

### Task 6: Process sampler with CPU

**Files:**
- Modify: `crates/core/src/procs.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct ProcSampler { /* persistent sysinfo::System */ }
  #[derive(Clone, Debug, PartialEq)]
  pub struct ProcInfo { pub pid: u32, pub ppid: u32, pub cmdline: String, pub start_time: u64, pub cpu: Option<f32> } // None until a second sample
  impl ProcSampler { pub fn new() -> Self; pub fn sample(&mut self) -> Vec<ProcInfo>; }
  pub fn descendants(all: &[ProcInfo], root: u32) -> Vec<&ProcInfo>;
  ```
  `SystemProcesses` and `Proc` stay as they are (other code uses them).

- [ ] **Step 1: tests** `descendants_walks_tree` (pure, fixture list incl. a grandchild and an unrelated process), `first_sample_has_no_cpu` (real `ProcSampler` on the test process itself: first `sample()` → `cpu == None` for our pid; second → `Some`).
- [ ] **Step 2:** → FAIL. **Step 3:** implement. **Step 4:** → PASS.
- [ ] **Step 5:** commit `feat(procs): sampler with CPU usage and process descendants`.

---

### Task 7: Stall diagnosis

**Files:**
- Create: `crates/core/src/top/stall.rs` (`pub mod stall;`)
- Modify: `crates/core/src/top/snapshot.rs` (`SessionRow.stall: Option<Stall>`), `crates/core/src/store.rs` (`Settings.top_stall_secs: Option<u64>`)

**Interfaces:**
- Consumes: Task 1 (`PendingTool`), Task 6 (`ProcInfo`, `descendants`), `engine` hook and MCP command lists (`claude::measure::hook_commands`, `engine::mcp_commands`).
- Produces:
  ```rust
  #[derive(Serialize, Clone, Debug, PartialEq)]
  pub enum Stall {
      Subagent { id: String, agent_type: String, last_write_secs: u64, stalled: bool },
      HookOrMcp { what: String },                 // "hook running: <cmd 40>" or "MCP <name> busy"
      Tool { name: String, summary: String, secs: u64, child: Option<ChildInfo> },
      NoLocalActivity { secs: u64 },
  }
  #[derive(Serialize, Clone, Debug, PartialEq)]
  pub struct ChildInfo { pub name: String, pub cpu: Option<f32>, pub idle_input_suspect: bool }
  pub fn diagnose(row: &SessionRow, children: &[&ProcInfo], hook_cmds: &[String], mcp_cmds: &[String], threshold: Duration, now: DateTime<Utc>) -> Option<Stall>;
  impl std::fmt::Display for Stall // the WAITING ON text, English, no emoji
  ```
  Order: pending tool is `Agent`/`Task`, or an agent row unfinished → `Subagent` (pick the most recently written; one level deep for `stalled`); a child matching a hook/MCP command with `cpu > 1%` → `HookOrMcp`; pending tool → `Tool` (child = busiest descendant started after `pending.at`; `idle_input_suspect` when its `cpu == Some(0.0..1.0)` for the whole time since `pending.at + 60 s` — track per pid in `Top`); else `NoLocalActivity`. `None` unless `status == "busy"` and own transcript silent ≥ threshold.
  Display examples (exact): `subagent a95598f5 (general-purpose): last write 10s ago` · `Bash: cargo test --workspace (8m) · child cargo 0% CPU, may be waiting for input` · `Bash: npm run build (3m) · child node CPU ?` · `waiting on model/API, no local activity (6m)`.

- [ ] **Step 1: tests** `not_busy_no_stall`, `recent_write_no_stall` (119 s → None, 120 s → Some), `agent_tool_reports_subagent`, `hook_child_busy_reported`, `tool_with_busy_child`, `idle_child_suspected_after_a_minute`, `mcp_children_before_tool_call_ignored` (Review Focus 4: three MCP children started before `pending.at` at 0% CPU → `Tool{child: None}`), `first_frame_cpu_unknown` (Review Focus 5: `cpu: None` → text contains `CPU ?` and not `waiting for input`), `nothing_local_is_model_or_api`, `display_texts_exact`.
- [ ] **Step 2:** → FAIL. **Step 3:** implement. **Step 4:** → PASS.
- [ ] **Step 5:** commit `feat(top): diagnose what a stalled session is waiting on`.

---

### Task 8: Screen, JSON and README

**Files:**
- Modify: `crates/cli/src/top/{mod,screen,render}.rs`, `README.md`

**Interfaces:**
- Consumes: Tasks 5 and 7 (`snapshot_with_limits`, `Share`, `AccountLimits`, `Stall`), Task 6 (`ProcSampler` kept in the run loop).
- Produces: header lines, one per account: `<install labels>  5h 42% resets 17:00 · 7d 18% resets Thu · other ~8%`; without a fresh snapshot: `<labels>  limits unknown: run agent-gc limits on` and rows show `31% of usage`. New columns `5h` (`~12%` / `31%u`) after CTX, and `WAITING ON` last (only text for stalled rows). Narrow terminals: `WAITING ON` replaces MODEL, then CMP; below that the selected row's diagnosis shows in the status line. `top --json`: top-level becomes `{ "limits": [AccountLimits…], "sessions": [SessionRow…] }`, rows include `share_5h` and `stall`.
  README: a "Limits" section (`agent-gc limits on|off|status`, what is measured, the weights, that shares are estimates assuming the account is used only from Claude Code on this machine) and a "Stalled sessions" section (each WAITING ON line; "waiting on model/API" is an inference).

- [ ] **Step 1: tests** (TestBackend text like existing render tests) `header_shows_limits_per_account`, `header_hint_without_snapshot`, `share_column_estimated_and_relative`, `waiting_on_shown_for_stalled_row_only`, `narrow_terminal_moves_diagnosis_to_status_line`, cli `top_json_has_limits_and_sessions` (update the existing CLI test to the new shape).
- [ ] **Step 2:** → FAIL. **Step 3:** implement. **Step 4:** → PASS.
- [ ] **Step 5:** commit `feat(top): limits header, share and waiting-on columns`.

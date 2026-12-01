# Agent GC v1 (Claude Code) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A tray app for macOS and Linux that measures what a Claude Code session start costs in tokens, lists the sources of that context with reversible on/off switches, and quietly removes safe agent garbage.

**Architecture:** Cargo workspace. `crates/core` is a plain Rust library: data model, `Agent` trait, safe config editing, GC store, cleanup, processes, worktrees, and the Claude Code module. `crates/cli` is a thin binary (`agent-gc scan|clean`). `app/` is a Tauri 2 shell (tray, popover window, autostart) with a Svelte + Vite UI that calls core through Tauri commands. No network, no local server.

**Tech Stack:** Rust stable ≥ 1.80, Tauri 2 (`tauri-plugin-autostart`, tray-icon feature), Svelte 5 + Vite + TypeScript, `serde_json` with `preserve_order`, `toml_edit`, `sysinfo`, `trash`, `dirs`, `tempfile` (tests), `git` CLI. Node 22, npm.

**Spec:** `docs/superpowers/specs/2026-12-01-agent-gc-design.md`

Scope: this plan is milestone 1 — Claude Code only. Codex, Cursor and Gemini each get their own plan against the same `Agent` trait.

## Global Constraints

- macOS and Linux only; no Windows code paths.
- No network access anywhere, no telemetry. The only child processes GC starts are `git` and the user's own stdio MCP servers (Task 6).
- Disable ≠ delete: every disable is reversible by the same switch; before every config edit, a timestamped backup of the file.
- Config edits are atomic (temp file + rename), keep unknown fields and key order, and retry if the file changed since it was read.
- Files outside the agent tmp root go to the system trash, never `rm`.
- GC never kills an agent process automatically; only orphans per Task 9.
- Agent memory (`memory/`, claude-mem, Codex memories) is never touched.
- Nothing is cleaned automatically until the user pressed "Clean automatically" once (`auto_clean_confirmed`).
- Thresholds: tmp session dirs untouched 3 days; plugin `temp_git_*`/`temp_subdir_*` older than 1 day; transcripts older than the agent's `cleanupPeriodDays` (default 30); idle session flag after 24 h without transcript writes; scan at launch and hourly.
- Headline number: median start cost over sessions of the last 7 days; trend by week.
- UI strings in English and Russian. License MIT.
- GC data dir: `~/Library/Application Support/agent-gc` (macOS), `$XDG_DATA_HOME/agent-gc` (Linux), via `dirs::data_dir()`.

## Review Focus

1. Claude Code rewrites `.claude.json` constantly while running → a toggle made mid-session must not lose the agent's concurrent write (Task 2 test `retries_when_file_changes_between_read_and_write`).
2. Malformed or half-written JSON/JSONL (agent crashed mid-write) → skip the bad line or file, report it, never crash or overwrite (Tasks 2, 5 tests `bad_json_is_never_overwritten`, `skips_truncated_last_line`).
3. Two Claude installations sharing one plugin cache or one tmp root → cleanup must consider every installation's enabled plugins and live sessions, not just one (Task 8 test `plugin_version_enabled_in_other_install_is_kept`).
4. A worktree on a branch that was merged but then got new local commits, or with untracked files → kept (Task 10 test `worktree_with_untracked_files_is_kept`).
5. A user's own long-running process whose parent is launchd/init and which happens to look like a node/python server → never killed unless it matches the registry or a configured MCP command exactly (Task 9 test `unrelated_orphan_is_ignored`).

---

## File Structure

```
Cargo.toml                       workspace
crates/core/src/lib.rs           re-exports
crates/core/src/model.rs         Installation, Source, SourceKind, Flag, Measurement, GarbageItem, Report
crates/core/src/agent.rs         trait Agent
crates/core/src/config_edit.rs   safe JSON edit with backup/atomic/retry
crates/core/src/store.rs         GC data dir: settings, stash, journal, history, process registry
crates/core/src/tokens.rs        approx token estimate
crates/core/src/claude/mod.rs    ClaudeAgent: impl Agent
crates/core/src/claude/discover.rs
crates/core/src/claude/measure.rs
crates/core/src/claude/sources.rs
crates/core/src/claude/toggle.rs
crates/core/src/mcp_probe.rs     stdio tools/list probe
crates/core/src/cleanup.rs       tmp, plugin cache, transcripts
crates/core/src/procs.rs         orphans, idle sessions
crates/core/src/worktrees.rs
crates/core/src/engine.rs        scan(), clean(), Report
crates/core/tests/fixtures/...   anonymised config/transcript fixtures
crates/cli/src/main.rs
app/src-tauri/...                Tauri shell
app/src/...                      Svelte UI
.github/workflows/release.yml
README.md, LICENSE
```

---

### Task 1: Workspace, model, trait, token estimate

**Files:**
- Create: `Cargo.toml`, `crates/core/Cargo.toml`, `crates/core/src/{lib,model,agent,tokens}.rs`, `LICENSE` (MIT), `README.md` (one paragraph + build commands)
- Test: `crates/core/src/tokens.rs` (unit tests)

**Interfaces — Produces:**
```rust
pub struct Installation { pub agent: AgentKind, pub id: String /* "claude:~/.claude-personal" */, pub config_dir: PathBuf, pub label: String }
pub enum AgentKind { Claude }
pub enum SourceKind { Plugin, Skill, McpServer, Hook, Instructions, Other }
pub enum Flag { Duplicate, NotConnecting, Unused { days: u32 }, LoadedWhileDisabled, Remote }
pub struct Source { pub id: String, pub kind: SourceKind, pub name: String, pub tokens: u32, pub approx: bool, pub enabled: bool, pub toggleable: bool, pub flags: Vec<Flag> }
pub struct Measurement { pub session_id: String, pub at: DateTime<Utc>, pub start_tokens: u32 }
pub enum GarbageKind { TmpDir, PluginTemp, PluginVersion, Transcript, OrphanProcess, IdleSession, Worktree }
pub struct GarbageItem { pub kind: GarbageKind, pub id: String, pub label: String, pub bytes: u64, pub auto: bool /* safe to clean silently */ }
pub trait Agent {
    fn discover(&self, home: &Path, env: &HashMap<String,String>) -> Vec<Installation>;
    fn measured(&self, inst: &Installation) -> Vec<Measurement>;
    fn sources(&self, inst: &Installation, store: &Store) -> Vec<Source>;
    fn set_enabled(&self, inst: &Installation, store: &Store, source_id: &str, on: bool) -> Result<()>;
    fn garbage(&self, inst: &Installation, ctx: &GarbageCtx) -> Vec<GarbageItem>;
}
pub fn estimate_tokens(text: &str) -> u32  // ceil(chars / 4)
```
All model types derive `Serialize, Deserialize, Clone, Debug`. `GarbageCtx` is defined in Task 8.

- [ ] **Step 1:** Test `estimate_tokens("")==0`, `estimate_tokens("abcd")==1`, `estimate_tokens("abcde")==2`, Cyrillic counts chars not bytes: `estimate_tokens("привет")==2`.
- [ ] **Step 2:** `cargo test -p agent-gc-core` → FAIL (not defined).
- [ ] **Step 3:** Implement the types and `estimate_tokens`.
- [ ] **Step 4:** `cargo test -p agent-gc-core` → PASS; `cargo clippy -- -D warnings` clean.
- [ ] **Step 5:** Commit `feat(core): model, Agent trait, token estimate`.

### Task 2: Safe config editing

**Files:** Create `crates/core/src/config_edit.rs`; tests inline with `tempfile`.

**Interfaces — Produces:**
```rust
pub fn edit_json(path: &Path, backups: &Path, f: impl Fn(&mut serde_json::Value) -> Result<()>) -> Result<()>
```
Reads file + its content hash; applies `f`; writes backup `backups/<file name>.<UTC yyyymmddTHHMMSS>.bak`; before rename re-reads and compares hash — if changed, restart from read (max 5 attempts, then `Err(ConfigBusy)`); writes temp file in the same dir and renames. `preserve_order` keeps key order.

- [ ] **Step 1:** Tests: `preserves_unknown_fields_and_order`; `writes_backup_before_change`; `retries_when_file_changes_between_read_and_write` (closure modifies the file on its first call; final file contains both the concurrent change and ours); `bad_json_is_never_overwritten` (returns Err, file bytes unchanged, no backup); `gives_up_after_five_conflicts`.
- [ ] **Step 2:** Run → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run → PASS.
- [ ] **Step 5:** Commit `feat(core): atomic config edits with backup and retry`.

### Task 3: GC store

**Files:** Create `crates/core/src/store.rs`.

**Interfaces — Produces:**
```rust
pub struct Store { root: PathBuf }
impl Store {
  pub fn open(root: PathBuf) -> Result<Store>;            // app uses dirs::data_dir()/agent-gc
  pub fn backups_dir(&self) -> PathBuf;
  pub fn settings(&self) -> Settings; pub fn save_settings(&self, s: &Settings) -> Result<()>;
  pub fn stash_put(&self, key: &str, value: serde_json::Value) -> Result<()>;   // key e.g. "claude:~/.claude|mcp|global|meshy"
  pub fn stash_take(&self, key: &str) -> Result<Option<serde_json::Value>>;
  pub fn stash_keys(&self, prefix: &str) -> Vec<String>;
  pub fn journal(&self, e: &JournalEntry) -> Result<()>;  // append JSONL
  pub fn journal_since(&self, t: DateTime<Utc>) -> Vec<JournalEntry>;
  pub fn registry(&self) -> ProcessRegistry; pub fn save_registry(&self, r: &ProcessRegistry) -> Result<()>;
}
pub struct Settings { pub auto_clean_confirmed: bool, pub language: Option<String> }
pub struct JournalEntry { pub at: DateTime<Utc>, pub action: String, pub target: String, pub bytes: u64 }
pub struct ProcessRegistry { pub children: HashMap<u32 /*pid*/, ProcessRecord> }
pub struct ProcessRecord { pub cmdline: String, pub start_time: u64, pub parent_agent_pid: u32 }
```
Files: `settings.json`, `stash.json`, `journal.jsonl`, `registry.json`, `backups/`. All writes atomic.

- [ ] **Step 1:** Tests: `stash_round_trip` (put/take returns same value, second take None); `journal_since_filters_by_time`; `settings_default_auto_clean_is_false`; `survives_corrupt_stash_file` (corrupt stash → opens, old file moved to `stash.json.corrupt`).
- [ ] **Step 2–4:** FAIL → implement → PASS.
- [ ] **Step 5:** Commit `feat(core): GC store`.

### Task 4: Claude discovery

**Files:** Create `crates/core/src/claude/{mod,discover}.rs`; fixtures `crates/core/tests/fixtures/home1/`.

**Interfaces — Produces:** `ClaudeAgent::discover` (trait). An installation dir qualifies if it contains `settings.json` or `projects/`. Candidates, deduplicated by canonical path: `~/.claude`; `$CLAUDE_CONFIG_DIR`; values of `CLAUDE_CONFIG_DIR=` found in `~/.zshrc`, `~/.bashrc`, `~/.bash_profile`, `~/.zprofile`, `~/.profile` (expand `$HOME` and `~`); `~/.claude-*` dirs. Each installation's user-level `.claude.json`: `~/.claude.json` for `~/.claude`, else `<dir>/.claude.json`. `label` = path with `~`.

- [ ] **Step 1:** Tests on a fixture home: `finds_default_dir`; `finds_dir_from_zshrc_alias` (line `alias claude-me='CLAUDE_CONFIG_DIR=$HOME/.claude-personal claude'`); `ignores_dir_without_markers`; `dedups_symlinked_dirs`.
- [ ] **Step 2–4:** FAIL → implement → PASS.
- [ ] **Step 5:** Commit `feat(claude): discover installations`.

### Task 5: Claude measurement

**Files:** Create `crates/core/src/claude/measure.rs`; fixture `tests/fixtures/transcripts/*.jsonl`.

**Interfaces — Produces:**
```rust
// trait measured(): one Measurement per session file in <config>/projects/**/*.jsonl
pub fn start_cost(lines: impl BufRead) -> Option<(String /*session*/, DateTime<Utc>, u32)>
pub fn headline(ms: &[Measurement], now: DateTime<Utc>) -> Option<u32>   // median of last 7 days
pub fn weekly_trend(ms: &[Measurement], now: DateTime<Utc>, weeks: usize) -> Vec<Option<u32>> // median per week, oldest first
pub fn hook_outputs(lines: impl BufRead) -> Vec<(String /*hookEvent*/, String /*hookName*/, usize /*chars*/)>
```
Start cost = first line with `type=="assistant"`: `usage.input_tokens + cache_creation_input_tokens + cache_read_input_tokens`. Hook outputs = lines with `attachment.type` in `hook_additional_context`, `hook_success`, content length. Skip sidechain/subagent files (`isSidechain: true`).

- [ ] **Step 1:** Tests: `start_cost_sums_three_fields` (fixture usage 2 / 29952 / 24768 → 54722); `skips_truncated_last_line`; `skips_sidechain`; `headline_is_median_of_last_7_days` (sessions 8 days old excluded); `weekly_trend_has_none_for_empty_week`; `hook_outputs_reads_session_start_context` (fixture 12684 chars).
- [ ] **Step 2–4:** FAIL → implement → PASS.
- [ ] **Step 5:** Commit `feat(claude): measure session start cost`.

### Task 6: MCP probe

**Files:** Create `crates/core/src/mcp_probe.rs`; test helper script `tests/fixtures/fake_mcp.sh` (answers `initialize` and `tools/list` with two tools); `tests/fixtures/dead_mcp.sh` (exits 1).

**Interfaces — Produces:**
```rust
pub enum Probe { Tools { schema_chars: usize, count: usize }, Failed(String), Remote }
pub fn probe_stdio(command: &str, args: &[String], env: &HashMap<String,String>, timeout: Duration) -> Probe
```
JSON-RPC over stdio: `initialize` (protocolVersion "2025-06-18"), `notifications/initialized`, `tools/list`; `schema_chars` = length of the serialized `tools` array. Kill the child (process group) on exit or timeout (10 s). Results cached in the store for 24 h keyed by command+args hash (add `Store::cache_get/cache_put(key, Value, ttl)` here). `http`/`sse` servers → `Remote` without connecting.

- [ ] **Step 1:** Tests: `fake_server_reports_two_tools`; `dead_server_is_failed`; `hanging_server_times_out_and_is_killed` (`sleep 60` command, 1 s timeout, child pid gone after return); `http_server_is_remote`.
- [ ] **Step 2–4:** FAIL → implement → PASS.
- [ ] **Step 5:** Commit `feat(core): MCP tools/list probe`.

### Task 7: Claude sources and toggles

**Files:** Create `crates/core/src/claude/{sources,toggle}.rs`; fixtures with `settings.json`, `.claude.json`, a plugin cache with two plugins (one with a SessionStart hook that injects the other's skill names), user skills.

**Interfaces — Consumes:** Tasks 2, 3, 5, 6. **Produces:** `sources()`, `set_enabled()` for `ClaudeAgent`. Source ids: `plugin:<name@marketplace>`, `skill:<name>`, `mcp:<scope>:<name>` (scope `global` or the project path), `hook:<event>:<index>`, `instructions:CLAUDE.md`, `other`.

Rules:
- Plugin tokens ≈ its skills' frontmatter `name`+`description` + its hook output chars seen in the latest transcript; skill sources list user skills and skills of enabled plugins.
- MCP tokens from `probe_stdio` `schema_chars`; `Failed` → `Flag::NotConnecting`; `Remote` → `Flag::Remote`, tokens 0, approx.
- Hook tokens from `hook_outputs` of the latest session (average across last 5 sessions).
- `Flag::Duplicate`: two enabled plugins whose skill name sets overlap ≥ 50 % (e.g. `superpowers` and `superpowers-ccg`).
- `Flag::LoadedWhileDisabled`: a disabled plugin whose skill names appear in hook output text of the latest session.
- `Flag::Unused{days}`: skill or MCP server with no `tool_use` naming it (`Skill` input `skill`, or tool name prefix `mcp__<server>__`) in transcripts of the last 30 days.
- `instructions:CLAUDE.md` tokens = `<config>/CLAUDE.md` plus files it imports with `@path` (recursive, max depth 5, cycles ignored); `toggleable: false`.
- `other` = `max(0, headline - sum(estimates))`, not toggleable. All estimates `approx: true`.
- Toggles: plugin → `enabledPlugins[name]=on` in `settings.json`; skill → `skillOverrides[name]="off"` / remove key; MCP → off: `stash_put` the server object and remove it from `.claude.json` (`mcpServers` or `projects[path].mcpServers`), on: `stash_take` and reinsert unchanged; hook → same stash approach on `settings.json` `hooks[event][index]`, stored with event. Every toggle journals.

- [ ] **Step 1:** Tests: `lists_plugins_skills_mcp_hooks_sorted_by_tokens_desc`; `flags_duplicate_superpowers`; `flags_plugin_loaded_while_disabled`; `flags_not_connecting_mcp`; `other_is_headline_minus_estimates`; `mcp_toggle_round_trip_restores_identical_json` (bytes of `.claude.json` after off→on equal original modulo backup); `skill_toggle_uses_skill_overrides`; `hook_toggle_round_trip`; `toggle_writes_backup_and_journal`.
- [ ] **Step 2–4:** FAIL → implement → PASS.
- [ ] **Step 5:** Commit `feat(claude): context sources and reversible toggles`.

### Task 8: File cleanup

**Files:** Create `crates/core/src/cleanup.rs`; extend `claude/mod.rs` `garbage()`.

**Interfaces — Produces:**
```rust
pub struct GarbageCtx { pub now: SystemTime, pub installs: Vec<Installation>, pub live_cwds: Vec<PathBuf>, pub tmp_root: PathBuf /* /tmp/claude-<uid> on both OSes, respecting $CLAUDE_CODE_TMPDIR if set */ }
pub fn apply(item: &GarbageItem, store: &Store) -> Result<u64 /*bytes freed*/>
```
- `TmpDir` (auto): each `tmp_root/<project>/<session>` whose newest mtime (recursive) ≥ 3 days and no `live_cwds` entry inside it; removed with `remove_dir_all`. Before removing, run `git worktree prune` in any repo whose worktree list points inside it (Task 10 helper `prune_worktrees_under(path)`).
- `PluginTemp` (auto): `plugins/cache/temp_git_*`, `temp_subdir_*` with mtime ≥ 1 day → trash.
- `PluginVersion` (auto): cache dirs of plugins enabled in **no** discovered installation, and non-latest versions of enabled ones → trash.
- `Transcript` (auto): `projects/**/*.jsonl` older than `cleanupPeriodDays` from that installation's `settings.json` (default 30) → trash.
- `apply` journals each action.

- [ ] **Step 1:** Tests: `old_tmp_session_is_auto`; `recent_tmp_session_is_kept`; `tmp_session_with_live_cwd_is_kept`; `plugin_temp_older_than_a_day_is_garbage`; `plugin_version_enabled_in_other_install_is_kept`; `transcript_respects_cleanup_period_days`; `apply_moves_to_trash_outside_tmp` (inject a `Trasher` trait; test double records calls).
- [ ] **Step 2–4:** FAIL → implement → PASS.
- [ ] **Step 5:** Commit `feat(core): file cleanup`.

### Task 9: Processes

**Files:** Create `crates/core/src/procs.rs`. Inject a `ProcessTable` trait (real impl over `sysinfo`) so tests use fakes.

**Interfaces — Produces:**
```rust
pub struct Proc { pub pid: u32, pub ppid: u32, pub cmdline: String, pub start_time: u64, pub cwd: Option<PathBuf>, pub rss: u64 }
pub fn is_agent(p: &Proc) -> bool                       // argv[0] basename == "claude", or node running @anthropic-ai/claude-code
pub fn update_registry(t: &[Proc], reg: &mut ProcessRegistry)   // record children of live agents; drop records whose pid+start_time no longer exist
pub fn orphans(t: &[Proc], reg: &ProcessRegistry, mcp_commands: &[String]) -> Vec<GarbageItem>   // auto
pub fn idle_sessions(t: &[Proc], last_write: impl Fn(&Proc) -> Option<SystemTime>, now: SystemTime) -> Vec<GarbageItem> // auto=false, ≥24 h
pub fn terminate(pid: u32, start_time: u64) -> Result<()>  // verify start_time, SIGTERM, SIGKILL after 5 s
```
Orphan = `ppid == 1` and not an agent and (registry has pid with equal `start_time`, or cmdline equals a configured MCP command line exactly). `last_write` = newest mtime among transcripts of the project dir matching the process `cwd`.

- [ ] **Step 1:** Tests: `child_of_dead_agent_is_orphan`; `unrelated_orphan_is_ignored`; `pid_reuse_is_ignored` (same pid, different start_time); `agent_process_is_never_orphan`; `idle_after_24h_is_flagged_not_auto`.
- [ ] **Step 2–4:** FAIL → implement → PASS.
- [ ] **Step 5:** Commit `feat(core): orphan processes and idle sessions`.

### Task 10: Worktrees

**Files:** Create `crates/core/src/worktrees.rs`. Tests create real repos with `git` in a temp dir.

**Interfaces — Produces:**
```rust
pub fn repos_from_installs(installs: &[Installation]) -> Vec<PathBuf>   // keys of `projects` in each .claude.json that are git repos (git rev-parse --show-toplevel), dedup
pub fn worktree_garbage(repo: &Path) -> Vec<GarbageItem>   // auto
pub fn prune_worktrees_under(path: &Path, repos: &[PathBuf]) -> Result<()>
```
Per repo: `git worktree prune` is itself an auto item when `git worktree list --porcelain` shows `prunable`. A non-main worktree is garbage only if `git status --porcelain --untracked-files=all` is empty, it has an upstream or its branch is in `git branch --merged <default>` (default = `origin/HEAD` target, else `main`, else `master`), and `git rev-list @{u}..HEAD` is empty when upstream exists. Removal: `git worktree remove <path>` (no `--force`).

- [ ] **Step 1:** Tests: `merged_clean_worktree_is_garbage`; `worktree_with_untracked_files_is_kept`; `merged_then_new_commit_is_kept`; `missing_dir_is_prunable`; `main_worktree_is_never_garbage`.
- [ ] **Step 2–4:** FAIL → implement → PASS.
- [ ] **Step 5:** Commit `feat(core): worktree cleanup`.

### Task 11: Engine and CLI

**Files:** Create `crates/core/src/engine.rs`, `crates/cli/{Cargo.toml,src/main.rs}`.

**Interfaces — Produces:**
```rust
pub struct InstallReport { pub install: Installation, pub headline: Option<u32>, pub week_ago: Option<u32>, pub trend: Vec<Option<u32>>, pub sources: Vec<Source> }
pub struct Report { pub installs: Vec<InstallReport>, pub garbage: Vec<GarbageItem>, pub cleaned_today: CleanedSummary, pub auto_clean_confirmed: bool }
pub struct CleanedSummary { pub bytes: u64, pub processes: u32, pub worktrees: u32 }
pub struct Engine { /* store, agents, process table, trasher */ }
impl Engine {
  pub fn scan(&self) -> Report;                 // installs sorted by headline desc
  pub fn clean_auto(&self) -> Result<CleanedSummary>;   // no-op unless auto_clean_confirmed
  pub fn confirm_auto_clean(&self) -> Result<CleanedSummary>;  // set flag, then clean_auto
  pub fn set_enabled(&self, install_id: &str, source_id: &str, on: bool) -> Result<()>;
  pub fn terminate_session(&self, pid: u32, start_time: u64) -> Result<()>;
}
```
CLI: `agent-gc scan [--json]` prints per install: headline, top 10 sources, garbage count/bytes; `agent-gc clean [--dry-run]` (without `--dry-run` requires confirmed flag or `--yes`).

- [ ] **Step 1:** Tests: `clean_auto_is_noop_before_confirmation`; `confirm_then_clean_journals_actions`; `scan_sorts_installs_by_cost`. CLI smoke test with `assert_cmd` on the fixture home (`HOME` override): `scan --json` parses.
- [ ] **Step 2–4:** FAIL → implement → PASS.
- [ ] **Step 5:** Run `cargo run -p agent-gc -- scan` on the real machine; expected: both `~/.claude` and `~/.claude-personal` listed, headline ≈ tens of thousands of tokens, `superpowers-ccg` flagged. Nothing is modified (scan is read-only — verify `git -C ~/.claude-personal status` irrelevant; check mtimes of `settings.json` and `.claude.json` unchanged by scan except `.claude.json` changes made by running sessions).
- [ ] **Step 6:** Commit `feat: engine and CLI`.

### Task 12: Tauri shell

**Files:** Create `app/` with `npm create tauri-app` (Svelte + TS template), `app/src-tauri/src/{main,commands,tray}.rs`, tray icons (template PNG for macOS).

**Interfaces — Consumes:** `Engine`. **Produces** Tauri commands (camelCase on the JS side): `get_report() -> Report`, `set_enabled(install_id, source_id, on)`, `confirm_auto_clean() -> CleanedSummary`, `terminate_session(pid, start_time)`, `journal_today() -> Vec<JournalEntry>`, `rescan() -> Report`. Event `report-updated` emitted after each scheduled scan.

Behaviour: tray icon only (macOS `ActivationPolicy::Accessory`, no Dock icon); left click toggles a 420×560 borderless window anchored under the icon (`tauri-plugin-positioner` `TrayCenter`), hidden on blur; tray menu: Open, Rescan, Launch at login (checkbox, `tauri-plugin-autostart`, enabled by default on first run), Quit. Background thread: scan at launch and every 60 min, then `clean_auto`. Linux: tray via libappindicator; document the dependency in README.

- [ ] **Step 1:** Rust unit test for the scheduler: `scheduler_runs_scan_then_clean` with a fake engine and a 0-length interval.
- [ ] **Step 2–4:** FAIL → implement → PASS.
- [ ] **Step 5:** `npm --prefix app run tauri dev`: tray icon appears, window opens on click and closes on blur, Launch at login appears in the menu. Note what you saw in the commit body.
- [ ] **Step 6:** Commit `feat(app): tray shell, autostart, scheduled scan`.

### Task 13: UI

**Files:** Create `app/src/{App.svelte,lib/api.ts,lib/i18n.ts,lib/format.ts,components/{InstallPicker,Headline,SourceList,SourceRow,CleanedLine,FirstRun,Journal}.svelte}`; tests `app/src/lib/*.test.ts` with Vitest.

Layout — per the approved mockup `budget-simple.html`:
- Top: `InstallPicker` (hidden when one install) — labels like `Claude · ~/.claude-personal`, default the costliest.
- `Headline`: big number `46k` + "tokens at session start" / «токенов на старте сессии», below "was 51k a week ago" / «было 51k неделю назад»; omitted if no week-ago data. No data → "Start a Claude session to measure" / «Запусти сессию Claude, чтобы измерить».
- `SourceList`: rows sorted by tokens desc, first 8 then "N more…" / «ещё N источников…» expander. Row: name, flag note in muted text (`duplicate`/«дубль», `not connecting`/«не подключается», `unused 30 days`/«не вызывался 30 дней», `loaded while disabled`/«грузится, хотя выключен», `remote`/«удалённый»), `≈12k`, switch. Toggle → `set_enabled` → rescan; footnote "Takes effect in new sessions" / «Сработает в новых сессиях» shown after any toggle.
- Idle sessions appear as rows at the top of the list with "End" / «Завершить» instead of a switch.
- `CleanedLine`: "Cleaned today: 3.1 GB, 1 process" / «Убрано сегодня: 3.1 ГБ, 1 процесс»; click opens `Journal`.
- `FirstRun` (when `!auto_clean_confirmed`): replaces `CleanedLine` with "Can clean 3.1 GB, 6 items" / «Можно убрать 3.1 ГБ, 6 объектов» + list on expand + button "Clean automatically" / «Убирать автоматически».
- Language from system locale; `ru*` → Russian, else English. Light and dark follow the system.

- [ ] **Step 1:** Vitest: `formatTokens(46000)=="46k"`, `formatTokens(950)=="950"`, `formatBytes(3_100_000_000)=="3.1 GB"`; i18n: every key in `en` exists in `ru` (`ru_has_all_keys`); `flagLabel` for each `Flag` variant.
- [ ] **Step 2–4:** FAIL → implement → PASS.
- [ ] **Step 5:** `npm --prefix app run tauri dev` on the real machine: headline shows, `superpowers-ccg` row flagged, toggling it off then on leaves `~/.claude-personal/settings.json` byte-identical to the original (compare with the backup), first-run panel shows before confirming.
- [ ] **Step 6:** Commit `feat(app): token budget screen`.

### Task 14: Release

**Files:** Create `.github/workflows/{ci,release}.yml`; update `README.md`.

- CI on push/PR: `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test --workspace` and `npm --prefix app test` on `macos-latest` and `ubuntu-22.04` (install `libwebkit2gtk-4.1-dev libappindicator3-dev librsvg2-dev`).
- Release on tag `v*`: `tauri-apps/tauri-action` builds universal macOS `.dmg`, Linux `.AppImage` and `.deb`, uploads to a draft GitHub Release.
- README: what it does (one screenshot), install, "macOS says the app can't be opened" → right-click Open / `xattr -dr com.apple.quarantine`, Linux tray dependency, privacy (no network), how to add an agent module (link to `agent.rs`), MIT.

- [ ] **Step 1:** Push a branch; CI green on both OSes.
- [ ] **Step 2:** Tag `v0.1.0-rc1` on a branch-only fork run or `workflow_dispatch`; artifacts present: `.dmg`, `.AppImage`, `.deb`.
- [ ] **Step 3:** Commit `ci: build and release`.

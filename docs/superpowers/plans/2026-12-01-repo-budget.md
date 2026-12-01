# Per-Repo Start-Up Budget Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A repository can declare a start-up token budget; Agent GC measures sessions in that repo, splits the cost into repo and machine parts, and warns in `scan`, the tray and at session start — never blocking or switching anything off.

**Architecture:** A `budget` module in core reads `.agent-gc.toml`, finds the repo's sessions by transcript `cwd`, measures repo-scoped sources (new `Scope` on `Source`) and builds a `RepoBudget` per installation. CLI `budget repo`, the `scan` line, the tray list and the existing `notice --hook` all read that one report.

**Tech Stack:** Rust workspace (`crates/core`, `crates/cli`), `toml` crate, Tauri + Svelte app (`app/`), vitest, `tests/e2e.sh`.

**Spec:** `docs/superpowers/specs/2026-12-01-repo-budget-design.md`

## Global Constraints

- The repo budget never blocks and never switches anything off; exit code 0 even when over.
- Repo sources are never toggleable and never objects of `ContextSourceHeap`.
- No network, no telemetry.
- `scan --json` backward compatible: every new field `#[serde(default)]`.
- `notice --hook` stays synchronous, exits 0, prints nothing on any error; the switch-off notice keeps its once-only behaviour.
- Budget file: `.agent-gc.toml`, `[budget] max_start_tokens = <u32>`; unknown keys ignored; unparsable → reported, otherwise ignored.
- Repo median: last 7 days; fewer than 3 sessions → last 10; none → no verdict. Top-level transcripts only.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

1. A session started in a subdirectory of the repo counts for the repo; a sibling repo whose encoded name shares the prefix (e.g. `/w/app` vs `/w/app-old`) does not → test in Task 2.
2. A repo `CLAUDE.md` that imports a file outside the repo, or imports in a cycle, is measured once and does not hang → test in Task 1.
3. A path that is not inside any git repo → `budget repo` says so, `scan` prints nothing, hook adds nothing → test in Task 3.
4. Hook stdin that is empty, not JSON, or names a `transcript_path` outside any config dir → no budget line, no output on error → test in Task 5.
5. The same repo used from two installations reports one repo part and two machine parts → test in Task 3 and e2e.

---

### Task 1: Repo-scoped sources

**Files:**
- Modify: `crates/core/src/model.rs` (`Scope`, `Source.scope`)
- Create: `crates/core/src/claude/repo_sources.rs` (register in `claude/mod.rs`)
- Modify: `crates/core/src/claude/source_heap.rs` (skip `Scope::Repo`)

**Interfaces:**
- Produces: `pub enum Scope { Machine, Repo }` (`Default` = `Machine`, serde snake_case) and `Source.scope: Scope` (`#[serde(default)]`).
- Produces: `pub fn repo_sources(repo: &Path) -> Vec<Source>` — repo root `CLAUDE.md` with imports (reuse `sources::instructions_chars`, make it `pub(crate)`), skills under `<repo>/.claude/skills` (reuse `skills_in`), MCP servers in `<repo>/.mcp.json` (static estimate like other MCP sources; no probing), hooks in `<repo>/.claude/settings.json` (0 tokens unless measured output exists — leave at 0 this round). All `scope: Repo`, `toggleable: false`, `enabled: true`. Ids prefixed `repo:`.

- [ ] **Step 1: Failing tests** in `repo_sources.rs`: `measures_claude_md_with_imports_once` (CLAUDE.md importing a file inside the repo, one outside, and a cycle → one source, finite, chars of all reachable files once); `lists_repo_skills_mcp_and_hooks_as_repo_scope`; `repo_sources_are_not_toggleable`. In `source_heap.rs`: `repo_scoped_sources_are_never_objects`.
- [ ] **Step 2:** run → FAIL.
- [ ] **Step 3:** implement.
- [ ] **Step 4:** `cargo test --workspace`, clippy `-D warnings`, fmt → PASS.
- [ ] **Step 5:** commit `feat: measure repository context sources`.

### Task 2: Sessions of a repository

**Files:**
- Modify: `crates/core/src/claude/measure.rs`

**Interfaces:**
- Produces: `pub fn encode_project_dir(path: &Path) -> String` (characters outside `[A-Za-z0-9]` → `-`).
- Produces: `pub fn repo_measurements(config_dir: &Path, repo: &Path) -> Vec<Measurement>` — reads only `projects/<dir>` whose name starts with `encode_project_dir(repo)`, keeps a transcript only if the `cwd` of its first line equals `repo` or is inside it (path components, not string prefix); top-level `*.jsonl` only.
- Produces: `pub fn repo_headline(ms: &[Measurement], now: DateTime<Utc>) -> Option<u32>` — 7-day median; fewer than 3 in window → median of the newest 10; none → `None`.

- [ ] **Step 1: Failing tests:** `encodes_like_claude_code` (`/Users/a/Personal` → `-Users-a-Personal`, `/w/my.app` → `-w-my-app`); `subdirectory_sessions_count_sibling_prefix_does_not` (`/w/app` vs `/w/app/sub` vs `/w/app-old`); `repo_headline_falls_back_to_last_ten`.
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** PASS (workspace, clippy, fmt).
- [ ] **Step 5:** commit `feat: find and measure sessions of one repository`.

### Task 3: Budget file and the repo budget report

**Files:**
- Create: `crates/core/src/budget.rs` (register in `lib.rs`); add `toml` to `crates/core/Cargo.toml`
- Modify: `crates/core/src/engine.rs`

**Interfaces:**
- Consumes: `repo_sources` (Task 1), `repo_measurements`, `repo_headline` (Task 2), `sources::sources` for machine sources.
- Produces: `pub fn repo_root(path: &Path) -> Option<PathBuf>` (nearest ancestor containing `.git`, file or dir).
- Produces: `pub enum BudgetFile { Missing, Bad(String), Budget(u32) }` and `pub fn read_budget(repo: &Path) -> BudgetFile`.
- Produces (serde, all `#[serde(default)]` where added to existing structs):
  `pub struct RepoBudget { pub repo: PathBuf, pub budget: BudgetFile-as-reported, pub installs: Vec<RepoInstallBudget>, pub repo_sources: Vec<Source> }`,
  `pub struct RepoInstallBudget { pub install_id: String, pub label: String, pub measured: Option<u32>, pub repo_part: u32, pub machine_part: Option<u32>, pub heaviest_machine: Vec<(String, u32)>, pub over: bool }` (top 3 enabled machine sources by tokens; `over` = measured > budget).
- Produces: `Engine::repo_budget(&self, path: &Path) -> Option<RepoBudget>` (`None` when not inside a repo).
- Produces: `pub fn budget_line(b: &RepoInstallBudget, budget: u32) -> String` — exact: `repo budget: {m}k of {b}k (repo {r}k, yours {y}k: {name} {t}k, {name} {t}k)` (k = round to nearest thousand; omit the list when empty).

- [ ] **Step 1: Failing tests:** `read_budget_missing_bad_unknown_keys`; `not_in_a_repo_is_none`; `two_installations_share_repo_part_differ_in_machine_part`; `budget_line_exact_text`.
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** PASS.
- [ ] **Step 5:** commit `feat: per-repo start-up budget report`.

### Task 4: CLI — `budget repo` and the scan line

**Files:**
- Modify: `crates/cli/src/main.rs`

**Interfaces:**
- Consumes: `Engine::repo_budget`, `budget_line` (Task 3).
- `agent-gc budget repo [path]`: prints repo path, budget (or "no budget file" / "budget file unreadable: …"), per installation the measured cost, repo part, machine part and heaviest machine sources, then every repo source heaviest first. Exit 0. Not in a repo → message `not inside a git repository`, exit 0. `agent-gc budget <install> <tokens>|off` unchanged.
- `scan` (text only): inside a repo with a budget, one `budget_line` per installation that has a measurement; `Bad` file → one line `repo budget file unreadable: …`.

- [ ] **Step 1: Failing tests** (CLI tests, throwaway HOME): `budget_repo_prints_breakdown_and_exits_zero_when_over`; `budget_repo_outside_git`; `scan_shows_repo_budget_line_only_with_budget_file`; existing `budget <install>` tests still pass.
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** PASS.
- [ ] **Step 5:** commit `feat: agent-gc budget repo and the scan line`.

### Task 5: Budget line at session start

**Files:**
- Modify: `crates/cli/src/notice.rs`, `crates/cli/src/main.rs` (pass stdin to the hook)

**Interfaces:**
- Produces: `pub struct HookInput { pub cwd: PathBuf, pub config_dir: PathBuf }` and `pub fn parse_hook_input(stdin: &str) -> Option<HookInput>` (`config_dir` = ancestor of `transcript_path` that contains a `projects` dir; `None` on anything missing).
- Produces: `hook_json(engine, input: Option<&HookInput>)` — combines the switch-off notice (once-only, unchanged) and, when the session's repo is over budget for the installation whose `config_dir` matches, a budget line. Exact budget text: `Sessions in this repo start at {m}k tokens (budget {b}k): repo {r}k, your setup {y}k — {name} {t}k, {name} {t}k. Run \`agent-gc budget repo\` for the breakdown.` Two parts joined by a blank line. Printed every session start while over. Only that repo's project folders are read (no full scan).

- [ ] **Step 1: Failing tests:** `parse_hook_input_cases` (valid; empty; not JSON; transcript outside config); `over_budget_adds_budget_line_every_time`; `under_budget_adds_nothing`; `switch_off_notice_still_once`; `both_parts_joined`.
- [ ] **Step 2:** FAIL. **Step 3:** implement. **Step 4:** PASS (workspace, clippy, fmt).
- [ ] **Step 5:** commit `feat: repo budget warning at session start`.

### Task 6: Tray, docs and e2e

**Files:**
- Modify: `crates/core/src/engine.rs` (`Report.repo_budgets: Vec<RepoBudgetLine>` `#[serde(default)]` — repos seen in transcript `cwd`s of the last 30 days, with a budget file, over budget: repo path, install label, line text)
- Modify: `app/src/lib/api.ts`, `app/src/lib/i18n.ts` (en + ru), `app/src/App.svelte`
- Modify: `README.md`, `docs/how-it-works.md`
- Modify: `tests/e2e.sh`

- [ ] **Step 1: Failing tests:** engine test `report_lists_over_budget_repos_only`; vitest for the row text; e2e: generated home, one repo with `.agent-gc.toml` (`max_start_tokens = 1000`), two installations with different plugin sets and sessions in that repo → `agent-gc budget repo` same repo part, different machine parts; `notice --hook` with stdin for the heavier one prints a budget line, for a lighter one under a raised budget prints nothing.
- [ ] **Step 2:** FAIL. **Step 3:** implement; docs: README section "Repository budget" (file format, where it shows, never blocks or switches off); how-it-works short section.
- [ ] **Step 4:** `cargo test --workspace`, clippy, fmt, `cd app && npm test`, `tests/e2e.sh` → PASS.
- [ ] **Step 5:** commit `feat: repo budgets in the app, docs and e2e`.

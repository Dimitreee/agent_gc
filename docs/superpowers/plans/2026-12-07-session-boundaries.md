# Session Boundaries Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Every Claude Code session is cleaned before and after by itself, through a `SessionStart`/`SessionEnd` hook pair and a detached worker that applies `agent-gc run`'s rules when the Claude Code process exits.

**Architecture:** A *watch* is one Claude Code process (id `<pid>-<start_time>`), kept under `<data dir>/watches/<id>/`. The `SessionStart` hook creates or extends the watch, marks Bash commands through `CLAUDE_ENV_FILE`, and makes sure one detached `agent-gc watch --run <id>` worker exists. The worker samples the process's descendants, does a partial cleanup on each `SessionEnd`, and the full cleanup on exit by calling the after-half of `run`, extracted into a shared function with a new `Recorded` boundary. The `auto` service skips processes a watch holds and finishes watches nobody finished.

**Deviation from the spec, the planner's call:** the spec hands the watch to `auto` when it runs; this plan always starts the worker and keeps `auto` as the backstop only (Task 8). One code path for acting, and the session is covered whether or not `auto` is on.

**Tech Stack:** Rust workspace (`crates/core`, `crates/cli`), sysinfo, serde_json, existing `run`, `live::exits`, `hooks_install`, journal.

**Spec:** `docs/superpowers/specs/2026-12-07-session-boundaries-design.md` (read it first; the `agent-gc run` design `docs/superpowers/specs/2026-12-05-agent-gc-run-design.md` defines the rules reused here).

## Global Constraints

- Claude Code only. Never install `WorktreeCreate` or `WorktreeRemove` hooks.
- The hook always exits 0, prints nothing on stdout, and returns fast (target under 100 ms); errors go to the journal (`action: "error"`), never to the session.
- A hook running with `AGENT_GC_RUN` already set in its environment does nothing.
- Nothing recorded by a watch is ended while its Claude Code process (pid **and** start time) is alive, except the partial cleanup: marked with the ended session's marker **and** no longer a descendant of the Claude Code process.
- Kept, never ended (reported `outcome: kept` with a reason): `!` commands the user typed; `tmux`/`screen` servers started by the watch and everything below them; GUI apps (`code`, `open`, anything whose executable is inside a `*.app/Contents/MacOS/`); any process with `AGENT_GC_KEEP=1` in a readable environment.
- Mode is always `clean`. Process ending is `run`'s: `SIGTERM`, `SIGKILL` after five seconds.
- A new worktree is the watch's only when a recorded descendant's cwd was inside it; "another run or live watch" means the same repository.
- Settings edits only through `hooks on --yes` or the prompt, with the backup-and-restore of `sched` (`edit_json`, `engine.store.backups_dir()`).
- Every test that edits agent settings runs with `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `HERMES_HOME` removed from the environment and `HOME`/`AGENT_GC_DATA_DIR` set to temp dirs.
- `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` pass after every task. macOS and Linux.

## Review Focus

1. **Claude Code itself runs inside tmux.** Every descendant then has a tmux ancestor; only a tmux/screen process the watch recorded or marked counts as "the user's multiplexer", never the one Claude Code runs in. Test in Task 4.
2. **Two hooks for one process at the same moment** (startup race, `/clear` right after start). Exactly one watch, one worker, distinct session numbers. Test in Task 5.
3. **`/clear` in a long-lived process.** The partial cleanup of session 1 ends only session-1-marked processes that have left the Claude Code tree; descendants still under Claude Code and session-2 processes stay. Test in Task 7.
4. **PID reuse.** A Claude Code pid that exited and was reused counts as exited; a recorded process whose pid now belongs to another start time is never signalled. Test in Task 7.
5. **The worker died or the machine rebooted.** The next `SessionStart` (any project) finishes watches whose process is gone and whose worker is not alive; their worktrees are decided, their processes are already gone, their temp dirs deleted. Test in Task 8.

---

### Task 1: Verify the facts the design rests on

No product code. Results go into the spec under a new section `## Measured before building (2026-12-07)`; each result says what it changes in Tasks 4–9, if anything.

**Files:**
- Create: `docs/superpowers/experiments/2026-12-07-session-hooks/` (scripts + a `settings.json` with a logging `SessionStart`/`SessionEnd` hook that dumps its input, `env`, `ps -o pid,ppid,command` of its ancestors, and the `CLAUDE_ENV_FILE` path)
- Modify: `docs/superpowers/specs/2026-12-07-session-boundaries-design.md`

- [ ] **Step 1:** Run Claude Code with the logging settings (`claude --settings <file>`) interactively, with `-p`, and inside tmux. Record for each: is the Claude Code process among the hook's ancestors, and how it is recognisable (`procs::is_agent` true and not Codex).
- [ ] **Step 2:** In the logging `SessionStart`, write `export AGENT_GC_PROBE=1` to `CLAUDE_ENV_FILE`. Ask the agent to run a foreground command, a `run_in_background` command, and a `nohup … &` command, each printing `$AGENT_GC_PROBE` and `$TMPDIR`; configure one stdio MCP server that writes its env to a file. Record which see the variable.
- [ ] **Step 3:** Same, with `export TMPDIR=<dir>` added. Confirm background-task output files still work (the agent can read its background task's output).
- [ ] **Step 4:** Type a `!sleep 300 &` command and let the agent run `sleep 301 &`. Record what tells them apart: process chain, environment (does `!` get `CLAUDE_ENV_FILE` exports?), transcript entry. Pick the reliable signal.
- [ ] **Step 5:** In the logging `SessionStart`, start `setsid sh -c 'sleep 600' &` (`/usr/bin/nohup` on macOS) and check it survives `/exit` and `-p` completion.
- [ ] **Step 6:** Trigger `/clear` and `/resume`: confirm `SessionEnd` then `SessionStart` from the same pid.
- [ ] **Step 7:** Note what Claude Code ends itself on normal exit and on `SIGTERM` (MCP servers, background tasks).
- [ ] **Step 8:** If the Claude Code desktop app or VS Code extension is installed, record whether each session is its own Claude Code process.
- [ ] **Step 9:** Write the results section. **Stop and report to the owner** if: the Claude Code process is not reliably an ancestor (Task 5 depends on it), or no reliable signal for `!` commands exists (the owner's keep rule then needs a decision). Otherwise commit.

```bash
git add docs/superpowers/experiments docs/superpowers/specs/2026-12-07-session-boundaries-design.md
git commit -m "docs: measured what the session hooks can rely on"
```

---

### Task 2: Extract the after-half of `run`

Behaviour-preserving refactor: the steps after the child exits move into one function both `run` and the watch call.

**Files:**
- Modify: `crates/core/src/run/mod.rs` (`run()` lines ~308–375 move out)
- Create: `crates/core/src/run/after.rs`
- Modify: `crates/core/src/run/files.rs` (`Before`: derive `Serialize, Deserialize, Clone, Debug`)

**Interfaces:**
- Produces:
  ```rust
  // run/after.rs
  pub struct Leftovers<'a> {
      pub table: &'a dyn boundary::RunTable,
      pub graveyard: &'a crate::gc::graveyard::Graveyard,
      pub home: &'a Path,
      pub base: &'a Path,
      pub before: &'a files::Before,
      pub processes_before: &'a HashSet<(u32, u64)>,
      pub rule: &'a boundary::Rule<'a>,
      pub act: bool,
      pub reap: bool,
      /// run: its one run directory; a watch: one per session (Task 6).
      pub temps: &'a [files::RunDir],
      pub wrapper: u32,
      /// None for run: every new worktree is a candidate.
      pub claimed: Option<&'a dyn Fn(&Path) -> bool>,
      /// Another run or live watch that may own a new worktree.
      pub busy: &'a dyn Fn(&Path) -> bool,
  }
  pub struct After {
      pub items: Vec<Item>,
      pub unattributed: usize,
      pub unknown: Vec<String>,
      pub checked: Vec<String>,
      pub not_checked: Vec<String>,
      pub kept_run_dir: Option<PathBuf>,
  }
  pub fn after(l: &Leftovers) -> After;
  ```
- `files::WorktreeContext` gains `claimed: Option<&'a dyn Fn(&Path) -> bool>` and `busy: &'a dyn Fn(&Path) -> bool` (argument: the project); `another_run_in_progress` becomes the `busy` that `run` passes (plus Task 3's live-watch check). `new_worktrees` skips (returns nothing for) a new worktree when `claimed` is `Some(f)` and `!f(path)`.

- [ ] **Step 1:** Run `cargo test -p agent-gc-core run::` and note the pass count (baseline).
- [ ] **Step 2:** Add tests in `files.rs`: `unclaimed_new_worktree_is_not_considered` (with `claimed: Some(&|_| false)` a new empty worktree yields no item and stays on disk) and `claimed_new_worktree_follows_the_rules` (`Some(&|_| true)` → quarantined as before). Run: fail to compile.
- [ ] **Step 3:** Implement `after()` and the `WorktreeContext` fields; `run()` calls `after()`; `run` passes `claimed: None`, `busy: &|_| another_run_in_progress(..)` and `temps: &[dir]` (Task 6 adds the live-watch check to `run`'s `busy`).
- [ ] **Step 4:** Run `cargo test --workspace`: same baseline count plus the two new tests pass; clippy and fmt clean.
- [ ] **Step 5:** Commit: `refactor(run): the after-half of a run is one shared function`.

---

### Task 3: The `Recorded` boundary and the keep rules

**Files:**
- Modify: `crates/core/src/run/mod.rs` (`Boundary::Recorded`, serialised `"recorded"`), `crates/core/src/run/boundary.rs`
- Create: `crates/core/src/run/keep.rs`

**Interfaces:**
- `Seen` gains `pub keep: bool` (true when the readable environment holds `AGENT_GC_KEEP=1`; read in the same pass as the marker).
- `Rule` gains `pub recorded: Option<&'a HashSet<(u32, u64)>>` (`None` for `run`).
- `classify` arm `Boundary::Recorded`: ours = rows whose `(pid, start_time)` is in `recorded`, or whose marker `owns(v, rule.run_id)`; excluded pids as today; kept ones (below) go to `Found::kept: Vec<(Proc, &'static str)>`, never to `ours`.
- `keep.rs`:
  ```rust
  /// Why a process is the user's on purpose, if it is.
  pub fn kept_reason(p: &Seen, table: &[Seen], ours: &dyn Fn(&Seen) -> bool) -> Option<&'static str>;
  ```
  Reasons, exact strings: `"started with AGENT_GC_KEEP=1"`, `"a terminal multiplexer the session started"`, `"runs inside a terminal multiplexer the session started"`, `"a GUI application"`, `"a command the user typed"` (the last per Task 1's signal). A multiplexer counts only when `ours(mux)` is true.
- `end_processes` reports kept processes as `Item { outcome: Outcome::Kept, reason: Some(..), .. }` and never signals them.

- [ ] **Step 1:** Write tests in `boundary.rs`: `recorded_boundary_takes_recorded_and_marked` (rows: recorded pid, marked pid, stranger → ours = first two), `recorded_boundary_ignores_reused_pid` (recorded `(10, 5)`, row `(10, 6)` → not ours), `keep_variable_is_kept` (marked row with `keep: true` → in `kept`, reason `"started with AGENT_GC_KEEP=1"`).
- [ ] **Step 2:** Write tests in `keep.rs`: `tmux_started_by_the_session_and_its_panes_are_kept`, `tmux_claude_runs_in_is_not_a_reason` (Review Focus 1: Claude Code's own ancestor is tmux, a marked `sleep` below Claude → `kept_reason` is `None`), `gui_app_is_kept` (cmdline `/Applications/Visual Studio Code.app/Contents/MacOS/Electron`, and name `code`).
- [ ] **Step 3:** Run: fail. Implement. Run: pass; existing `run` tests unchanged.
- [ ] **Step 4:** Commit: `feat(run): recorded boundary and what the user keeps on purpose`.

---

### Task 4: Watch state

**Files:**
- Create: `crates/core/src/watch/mod.rs`, `crates/core/src/watch/state.rs`
- Modify: `crates/core/src/lib.rs` (`pub mod watch;`)

**Interfaces:**
- Produces:
  ```rust
  // watch/state.rs
  #[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
  pub struct Watch {
      pub id: String,               // "<claude_pid>-<claude_start>"
      pub claude_pid: u32,
      pub claude_start: u64,
      pub cwd: PathBuf,
      pub before: crate::run::files::Before,
      pub sessions: Vec<Session>,
      pub created: DateTime<Utc>,
  }
  #[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
  pub struct Session { pub session_id: String, pub n: u32, pub ended: bool }
  #[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
  pub struct Recorded { pub pid: u32, pub start: u64, pub cwd: Option<PathBuf> }

  pub fn watches_dir(data_root: &Path) -> PathBuf;               // <root>/watches
  pub fn marker(id: &str) -> String;                              // "w-<id>"
  pub fn session_marker(id: &str, n: u32) -> String;              // "w-<id>/<n>"
  pub fn temp_dir(run_base: &Path, id: &str, n: u32) -> PathBuf;  // <run base>/w-<id>-<n>/tmp
  /// Creates the watch atomically (create_dir of its folder) or returns the
  /// existing one; bool = created now.
  pub fn open_or_create(dir: &Path, w: Watch) -> Result<(Watch, bool)>;
  /// Adds the session if new (same session_id → same n) and returns it; n is
  /// 1 + the highest so far, under a lock file in the watch folder.
  pub fn add_session(dir: &Path, id: &str, session_id: &str) -> Result<Session>;
  pub fn end_session(dir: &Path, id: &str, session_id: &str) -> Result<Option<Session>>;
  pub fn record(dir: &Path, id: &str, seen: &[Recorded]) -> Result<()>;  // merged, deduplicated
  pub fn recorded(dir: &Path, id: &str) -> Vec<Recorded>;
  pub fn list(dir: &Path) -> Vec<Watch>;          // unfinished only
  pub fn mark_done(dir: &Path, id: &str) -> Result<()>;  // folder renamed to done/<id>, pruned after 7 days
  /// "pid:start" of every process recorded by an unfinished watch.
  pub fn held_processes(dir: &Path) -> HashSet<String>;
  pub fn defer_worktree(dir: &Path, project: &Path, worktree: &Path) -> Result<()>;
  pub fn take_deferred(dir: &Path, project: &Path) -> Vec<PathBuf>;
  /// Another unfinished watch in this project whose Claude Code is alive.
  pub fn other_live_watch(dir: &Path, project: &Path, me: &str, alive: &dyn Fn(u32, u64) -> bool) -> bool;
  ```
- The worker's owner record reuses `run::files` owner format: `<watch folder>/owner` holding `"<pid> <start>"`.

- [ ] **Step 1:** Tests: `open_or_create_twice_gives_one_watch`, `concurrent_add_session_gives_distinct_numbers` (Review Focus 2: 8 threads, two session ids each repeated → exactly n = 1, 2), `same_session_id_keeps_its_number`, `held_processes_lists_unfinished_only`, `deferred_is_per_project_and_taken_once`, `other_live_watch_ignores_other_projects_and_dead_processes`, `corrupt_watch_file_is_skipped_by_list`.
- [ ] **Step 2:** Run: fail. Implement with JSON files (`watch.json`, `recorded.json`), writes through a temp file + rename. Run: pass.
- [ ] **Step 3:** Commit: `feat(watch): state of a watched Claude Code process`.

---

### Task 5: The hooks (`agent-gc hook session-start|session-end`)

**Files:**
- Create: `crates/core/src/watch/hook.rs`, `crates/cli/src/session_hook.rs`
- Modify: `crates/cli/src/main.rs` (early dispatch like `sched --hook`, before `args::check`), `crates/cli/src/args.rs` (`hook` accepted, hidden from help)

**Interfaces:**
- Consumes: Task 4 state; `files::before`; `procs::ancestors`, `procs::is_agent`.
- Produces:
  ```rust
  // watch/hook.rs
  #[derive(Deserialize)]
  pub struct HookInput { pub session_id: String, pub cwd: PathBuf, #[serde(default)] pub source: String }
  pub struct HookHost<'a> {
      pub table: &'a [crate::procs::Proc],
      pub me: u32,
      pub env: &'a HashMap<String, String>,   // AGENT_GC_RUN, CLAUDE_ENV_FILE
      pub data_root: &'a Path,
      pub run_base: &'a Path,
      pub home: &'a Path,
  }
  pub enum StartOutcome { Skipped(&'static str), Started { watch: String, n: u32, spawn_worker: bool } }
  /// First Claude Code process among `me`'s ancestors (is_agent, not Codex).
  pub fn claude_ancestor<'a>(t: &'a [Proc], me: u32) -> Option<&'a Proc>;
  pub fn session_start(i: &HookInput, h: &HookHost) -> Result<StartOutcome>;
  pub fn session_end(i: &HookInput, h: &HookHost) -> Result<Option<(String, u32)>>;
  ```
  `session_start`: skip with `"inside agent-gc run"` when `AGENT_GC_RUN` is set, `"no Claude Code process"` without an ancestor; otherwise `open_or_create` (taking `files::before(cwd, home)` only when creating), `add_session`, create `temp_dir(..)`, append to `CLAUDE_ENV_FILE`:
  ```
  export AGENT_GC_RUN='w-<id>/<n>'
  export TMPDIR='<run base>/w-<id>-<n>/tmp'
  ```
  `spawn_worker` = the watch folder has no live owner.
- CLI `session_hook::run(kind: &str)`: reads stdin (max 64 KiB), takes a light process table, calls the core function, spawns `agent-gc watch --run <id>` detached (`setsid` via `pre_exec`, stdio null) when asked, journals errors, always exits 0 with no stdout.

- [ ] **Step 1:** Core tests with a fake table: `skips_inside_run`, `skips_without_claude_ancestor`, `start_creates_watch_writes_env_file` (env file content exactly the two lines above), `clear_reuses_the_watch_with_next_number` (Review Focus 3 setup), `tmux_above_claude_is_fine` (ancestor chain tmux → zsh → claude → sh → hook finds claude), `end_marks_session_ended`.
- [ ] **Step 2:** CLI test in `crates/cli/tests/cli.rs`: `hook_with_garbage_stdin_exits_zero_silently` (stdin `not json` → status 0, empty stdout).
- [ ] **Step 3:** Run: fail. Implement. Run: pass.
- [ ] **Step 4:** Measure: `hyperfine`-style loop of 20 runs of `agent-gc hook session-start` with a sample input under a fake parent named `claude` (a copied `sleep` binary renamed `claude`): note median in the commit message; if over 100 ms, move `files::before` caches scan to the worker (worktree list stays in the hook).
- [ ] **Step 5:** Commit: `feat(watch): SessionStart and SessionEnd hooks`.

---

### Task 6: The worker

**Files:**
- Create: `crates/core/src/watch/worker.rs`, `crates/cli/src/watch_worker.rs`
- Modify: `crates/cli/src/main.rs` (`watch --run <id>` hidden)

**Interfaces:**
- Consumes: Tasks 2–4; `live::exits::ExitWatcher`; `run::exec::end_processes`.
- Produces:
  ```rust
  pub struct WorkerHost<'a> {
      pub table: &'a dyn crate::run::boundary::RunTable,
      pub graveyard: &'a crate::gc::graveyard::Graveyard,
      pub store: &'a crate::store::Store,
      pub home: &'a Path,
      pub run_base: &'a Path,
      pub alive: &'a dyn Fn(u32, u64) -> bool,
  }
  /// Descendants of the Claude Code process now, to be recorded.
  pub fn sample(rows: &[Seen], claude: (u32, u64)) -> Vec<Recorded>;
  /// SessionEnd: end processes marked with this session that are not
  /// descendants of Claude Code any more; delete the session's temp dir when
  /// nothing of the session is left. Never touches anything else.
  pub fn partial(w: &Watch, n: u32, h: &WorkerHost) -> Vec<Item>;
  /// Claude Code has exited: run::after with Boundary::Recorded.
  pub fn finish(w: &Watch, h: &WorkerHost) -> crate::run::Report;
  /// The loop: record every 5 s, partial on each newly ended session, finish
  /// on exit (+ 2 s grace), journal, mark done, then finish stale watches.
  pub fn work(id: &str, h: &WorkerHost, stop: &AtomicBool) -> Result<()>;
  ```
  `finish` builds `Rule { boundary: Recorded, run_id: &marker(id), recorded: Some(&set), wrapper: 0, places: [project, each session temp root], .. }`, `claimed: Some(|p| recorded cwd inside p)`, `busy: |project| other_live_watch(..) || another run in progress`; a worktree left for `busy` is passed to `defer_worktree`; if no other live watch remains in the project, `take_deferred` paths are decided by the same rules. Temp dirs of all sessions are deleted after processes. `report.command` = `["claude"]`, `report.run` = watch id. `run`'s own `busy` (Task 2) also returns true when `other_live_watch` holds the project, so a `run` never takes a worktree a live interactive session may own; test `run_leaves_worktree_while_a_watch_lives_in_the_project`.

- [ ] **Step 1:** Core tests using `run::testing` helpers (real child processes marked with a unique marker): `partial_ends_only_detached_processes_of_that_session` (Review Focus 3: session-1 marked orphan → ended; session-1 marked child still under a fake "claude" process → alive; session-2 marked orphan → alive), `finish_ends_recorded_leftovers` , `finish_never_signals_reused_pid` (Review Focus 4), `nothing_is_ended_while_claude_lives` (work loop with a live fake claude for 3 ticks → leftover alive), `worktree_without_evidence_is_left_alone`, `busy_worktree_is_deferred_then_decided_by_last_watch`.
- [ ] **Step 2:** Run: fail. Implement. Run: pass.
- [ ] **Step 3:** Commit: `feat(watch): the worker that cleans after a Claude Code process`.

---

### Task 7: Journal and `agent-gc log`

**Files:**
- Modify: `crates/core/src/watch/worker.rs` (journal calls), `crates/cli/src/log.rs` (`expand`)

**Interfaces:**
- One `JournalEntry` per item acted on or kept: `action` = `"end"` (process), `"delete"` (temp), `"quarantine-worktree"`, `"keep"` (kept); `target` = pid or path; `label` = `"session leftover · <command or kind>"`; `detail` = `"watch <id> · sessions <ids> · <reason>"`.
- One summary entry per partial/finish: `action: "session"`, `target: <watch id>`, `label: <verdict> (· partial)`, `detail`: checked / not checked.
- `log` filter `sessions` → `["session", "keep"]`; `processes` adds `"keep"`.

- [ ] **Step 1:** Tests: `finish_writes_one_entry_per_action_and_a_summary`, `log_sessions_filter_shows_session_entries`.
- [ ] **Step 2:** Fail, implement, pass. Commit: `feat(watch): what sessions left, in the journal`.

---

### Task 8: The background service as backstop

**Files:**
- Modify: `crates/core/src/engine.rs` (~line 489, where `s.held` is filled), `crates/core/src/live/mod.rs` (on start and on each agent exit)

**Interfaces:**
- Consumes: `watch::held_processes`, `watch::list`, `worker::finish`.
- Snapshot: `s.held.extend(watch::held_processes(&watches_dir(store.root())))` so `OrphanHeap` skips them.
- `pub fn finish_stale(h: &WorkerHost) -> usize` in `worker.rs`: every unfinished watch whose Claude Code is not alive and whose owner is not alive gets `finish` + journal + `mark_done`. Called by the worker at the end of `work`, by `session_start`'s worker spawn path (the spawned worker runs it first), and by the live loop after an agent exit.

- [ ] **Step 1:** Tests: `orphan_heap_skips_watch_held_process` (engine-level, with a held id), `stale_watch_is_finished_once` (Review Focus 5: watch with dead claude and dead owner → finished, done; second call → 0).
- [ ] **Step 2:** Fail, implement, pass. Commit: `feat(watch): auto leaves watched processes to the watch and finishes stale watches`.

---

### Task 9: `agent-gc hooks on|off|status`, docs

**Files:**
- Create: `crates/cli/src/hooks_cmd.rs`
- Modify: `crates/cli/src/main.rs`, `crates/cli/src/args.rs` (usage text), `crates/core/src/store.rs` (`Settings.session_hooks: bool`, serde default false), `README.md`, `site/src/content/docs/features/session-hooks.md` (new), `site/astro.config.mjs` sidebar if it lists features explicitly

**Interfaces:**
- `HOOKS: [("SessionStart", None, "hook session-start"), ("SessionEnd", None, "hook session-end")]`, installed with `set_hook` + `is_agent_gc_command`, `command_for(installable_exe()?, args)`, per `sched`'s `claude_installs`, `confirm`, `edit_json`.
- Confirmation line, exact: `adds SessionStart and SessionEnd hooks in <path>: Agent GC records each session and, when Claude Code exits, ends the processes it left, deletes its temp files and quarantines new empty worktrees it worked in`.
- `status` prints: per install `on`/`off`; live watches (`<id>  <project>  sessions <n>  since <time>`); last 5 `session` journal entries.
- `off` removes the hooks; live watches still finish.

- [ ] **Step 1:** CLI tests (temp HOME, env isolated per Global Constraints): `hooks_on_requires_yes`, `hooks_on_off_round_trip_leaves_settings_as_before`, `hooks_on_twice_installs_once`, `hooks_status_lists_live_watch`.
- [ ] **Step 2:** Fail, implement, pass.
- [ ] **Step 3:** Docs page: what it does, what is kept and how (`AGENT_GC_KEEP=1`), what is not looked at, how it relates to `run` and `auto`, `hooks off`. README: one line under the `run` paragraph.
- [ ] **Step 4:** `cd site && npm run build` passes (absolute `/agent_gc/...` links).
- [ ] **Step 5:** Commit: `feat: agent-gc hooks — clean before and after every Claude Code session`.

---

### Task 10: End-to-end on a real Claude Code

- [ ] **Step 1:** Build, `hooks on --yes` in an isolated `HOME` + `CLAUDE_CONFIG_DIR=<tmp>/.claude` with a logged-in copy only if the owner allows; otherwise on the owner's machine with the owner's go-ahead. Ask the agent to start `python3 -m http.server 8765 &`, write to `$TMPDIR`, and create a worktree; exit.
- [ ] **Step 2:** Expect within 10 s: the server ended, the temp dir gone, the worktree in quarantine, `agent-gc log sessions` shows the entries. Repeat with `!python3 -m http.server 8766 &` → kept. Repeat with `/clear` mid-way.
- [ ] **Step 3:** Record results in the spec's measured section; open the PR.

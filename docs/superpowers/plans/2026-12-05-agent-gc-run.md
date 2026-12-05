# `agent-gc run` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `agent-gc run -- <command>` runs an agent, finds what the run left (processes, temp files, worktrees, build caches), removes it according to a mode, reports in text and JSON, and exits with a status a job can act on.

**Architecture:** A new `run` module in `agent-gc-core` holds everything: pure decisions (which process is the run's, verdict, exit status) are separate from the parts that touch the system (starting the child, reading the process table, files). The CLI gets one thin file that parses options and prints. Tests drive the wrapper with small real `sh` children, never with an agent.

**Tech Stack:** Rust, existing crates only (`libc`, `sysinfo` 0.33, `toml`, `serde`, `serde_json`, `tempfile`, `assert_cmd`). No new dependency.

**Spec:** `docs/superpowers/specs/2026-12-05-agent-gc-run-design.md` (approved). Strategy: `docs/superpowers/specs/2026-12-05-strategy-design.md`.

## Global Constraints

- Nothing is written to standard output by the wrapper; the text report goes to standard error after the child has exited.
- A process is ended only when it is a descendant of the wrapper (Linux) or carries the run's marker. Never by name, never by working directory.
- Never removed: commits, branches, files in the project's working tree, a worktree for which `worktrees::holds_work` is true.
- Environment given to the child: `AGENT_GC_RUN=<id>`, `TMPDIR=<run dir>/tmp`, `CLAUDE_CODE_TMPDIR=<run dir>/agent-tmp`.
- Modes: `clean` (default), `strict`, `report`. Unknown: `fail` | `warn`; default `fail` when the `CI` environment variable is set and not empty, else `warn`.
- Exit statuses: agent's own; 128+signal; 90 left; 91 unknown; 124 timeout; 126 cannot run; 127 not found; **125 for the wrapper's own errors** (bad option, bad `[run]` table, run directory cannot be made) — the command is then not started.
- Leftover process: `SIGTERM`, `SIGKILL` after 5 seconds (`procs::terminate` already does this). `--timeout`: `SIGTERM`, `SIGKILL` 10 seconds later.
- JSON report: `"schema": 1`, field names exactly as in the spec.
- Wording rule of the repository: full words in user-facing text, no personal or company names anywhere.
- **Tests inside `agent-gc-core` never use the `Descendants` boundary with real processes and never call `become_reaper` or `waitpid(-1)`:** the test binary would then own, reap and end the children of every other test running beside it. In-process tests pass `Boundary::Marker` (it works on Linux too). The `Descendants` path with real processes is tested only through the built `agent-gc` binary (Task 6), which is a wrapper of its own.
- Unix only (`#[cfg(unix)]`), as the rest of the process code. Linux and macOS both pass `cargo test --workspace`.

## Decisions the spec left to the builder

- **Run directory:** `/tmp/agent-gc-<uid>/<id>/` (mode 0700, the parent too), not the data directory: tools put sockets under `TMPDIR`, a socket path is limited to about 100 bytes, and the data directory on macOS has a space in it. `AGENT_GC_RUN_DIR` overrides the base (tests use it).
- **Run id:** 8 lowercase hex characters. Inside another run (`AGENT_GC_RUN` already set) the marker is `<outer>/<id>`; a marker belongs to run `R` when it equals `R` or starts with `R/`.
- **Stale run directories:** each holds `owner` (`<wrapper pid> <start time>`). At the start of a run, a sibling directory whose owner is not alive and which is older than 24 hours is deleted. Nothing in it is ever a reason to end a process.
- **Signals:** `SIGTERM` and `SIGHUP` are passed to the child. `SIGINT` is passed only when the wrapper is not in the terminal's foreground process group (the terminal already delivered it to the child otherwise). The child stays in the wrapper's process group.
- **Worktree with work, in `clean`:** outcome `left`, but the run does not fail; only `strict` fails on it. `clean` returns 90 only for an item that has an `error`.
- **Boundary on macOS, unreadable environment:** as the spec says (reported by place, or counted as not attributed).
- **Ports** are a detail: any failure to read them gives an empty list.

## Review Focus

1. A leftover that ignores `SIGTERM`, or that starts another process while it is being ended: after the pass, nothing of the run is alive (Task 3 tests).
2. The command reads standard input or prints a lot: bytes pass through unchanged and the wrapper adds nothing to standard output (Task 6 test).
3. The current directory is not a git repository: the run works; `worktrees` and `caches` are in `not_checked` (Task 4 test).
4. `.agent-gc.toml` has a `[run]` table with an unknown mode: status 125, the command is not started (Task 6 test).
5. The wrapper is killed with `SIGKILL`: the next run deletes the stale directory after 24 hours and ends nothing (Task 4 test).

---

### Task 1: Types, modes, configuration, verdict and exit status

**Files:**
- Create: `crates/core/src/run/mod.rs`, `crates/core/src/run/config.rs`
- Modify: `crates/core/src/lib.rs` (add `pub mod run;`)

**Interfaces:**
- Produces (all `pub`, in `agent_gc_core::run`; serde names lowercase as in the spec):

```rust
pub enum Mode { Clean, Strict, Report }
pub enum OnUnknown { Fail, Warn }
pub enum Boundary { Descendants, Marker }
pub enum Kind { Process, Temp, Worktree, Cache }
pub enum Outcome { Removed, Left, Kept }
pub enum Verdict { Clean, Cleaned, Left, Unknown }
pub enum Ended { Exited(i32), Signaled(i32), TimedOut, NotStarted(i32) } // NotStarted: 126 or 127
pub struct Item {
    pub kind: Kind, pub outcome: Outcome,
    pub pid: Option<u32>, pub command: Option<String>, pub ports: Vec<u16>,
    pub attributed_by: Option<String>,          // "descendants" | "marker" | "place"
    pub path: Option<PathBuf>, pub bytes: Option<u64>, pub entries: Option<usize>,
    pub error: Option<String>,
}
pub struct Report {
    pub schema: u32, pub run: String, pub command: Vec<String>,
    pub started: DateTime<Utc>, pub seconds: f64,
    pub agent_status: Option<i32>, pub status: i32,
    pub mode: Mode, pub boundary: Boundary, pub verdict: Verdict,
    pub items: Vec<Item>, pub checked: Vec<String>, pub not_checked: Vec<String>,
    pub unattributed_processes: usize, pub unknown: Vec<String>,
}
pub fn verdict(items: &[Item], unattributed: usize, unknown: &[String]) -> Verdict;
pub fn exit_status(ended: &Ended, mode: Mode, on_unknown: OnUnknown, items: &[Item], verdict: Verdict) -> i32;
pub fn default_on_unknown(ci: Option<&str>) -> OnUnknown;
// config.rs
pub struct RunConfig { pub mode: Option<Mode>, pub unknown: Option<OnUnknown> }
pub fn read(repo: &Path) -> Result<RunConfig, String>;   // missing file or table: both None
```

- [ ] **Step 1: Write the failing tests** (in `mod.rs` and `config.rs`)

```rust
// verdict: Left beats Unknown beats Cleaned beats Clean; Kept never counts
fn verdict_orders_left_unknown_cleaned_clean()
//   [] ,0,[]                      -> Clean
//   [removed]                     -> Cleaned
//   [removed], unattributed 1     -> Unknown
//   [removed, left]               -> Left
//   [kept]                        -> Clean
fn exit_status_table()
//   Exited(3), any                              -> 3   (even with a left item)
//   Signaled(15)                                -> 143
//   TimedOut                                    -> 124
//   NotStarted(127)                             -> 127
//   Exited(0), Report, [left]                   -> 0
//   Exited(0), Clean,  [removed]                -> 0
//   Exited(0), Clean,  [left, error: None]      -> 0
//   Exited(0), Clean,  [left, error: Some]      -> 90
//   Exited(0), Strict, [removed]                -> 90
//   Exited(0), Strict, [kept]                   -> 0
//   Exited(0), Clean,  Verdict::Unknown, Fail   -> 91
//   Exited(0), Clean,  Verdict::Unknown, Warn   -> 0
//   Exited(0), Strict, [removed] + Unknown+Fail -> 90  (90 before 91)
fn default_on_unknown_follows_ci()        // Some("true") -> Fail; Some("") and None -> Warn
fn report_serializes_with_spec_names()    // json has "schema":1, "boundary":"marker", "verdict":"cleaned",
                                          // "outcome":"removed", "kind":"process", "agent_status":0
fn config_reads_run_table()               // "[run]\nmode = \"strict\"\nunknown = \"warn\"" -> Some(Strict), Some(Warn)
fn config_missing_file_or_table_is_empty() // no file; file with only [budget]
fn config_unknown_mode_is_an_error()      // mode = "fast" -> Err containing "fast"
```

- [ ] **Step 2: Run** `cargo test -p agent-gc-core run::` — Expected: does not compile (`run` not found).
- [ ] **Step 3: Implement** the types and the three functions. `Option` fields of `Item` are skipped in JSON when `None`; `ports` when empty. `config::read` parses the same file as `budget::read_budget` with its own `#[derive(Deserialize)]` structs.
- [ ] **Step 4: Run** `cargo test -p agent-gc-core run::` — Expected: PASS.
- [ ] **Step 5: Commit** `feat(run): modes, report shape, verdict and exit status`

### Task 2: Which processes are the run's

**Files:**
- Create: `crates/core/src/run/boundary.rs`

**Interfaces:**
- Consumes: `procs::Proc`, `run::Boundary`.
- Produces:

```rust
pub enum EnvRead { Value(String), Absent, Unreadable }
pub struct Seen { pub proc: Proc, pub uid: Option<u32>, pub marker: EnvRead }
pub trait RunTable { fn snapshot(&self) -> Vec<Seen>; }      // marker = value of AGENT_GC_RUN
pub struct SystemRunTable;                                    // impl RunTable
pub struct Rule<'a> {
    pub boundary: Boundary, pub wrapper: u32, pub run_id: &'a str,
    pub started: u64,            // seconds, as Proc::start_time
    pub uid: u32, pub places: &'a [PathBuf],   // project root and run directory
}
pub struct Found { pub ours: Vec<Proc>, pub by_place: Vec<Proc>, pub unattributed: usize }
pub fn owns(marker: &str, run_id: &str) -> bool;
pub fn classify(before: &HashSet<(u32, u64)>, after: &[Seen], rule: &Rule) -> Found;
pub fn platform_boundary() -> Boundary;   // Descendants on Linux, Marker elsewhere
```

- [ ] **Step 1: Write the failing tests** (a `seen(pid, ppid, start, marker, cwd)` helper builds rows)

```rust
fn owns_exact_and_nested()          // owns("ab12","ab12"), owns("ab12/cd34","ab12"); !owns("ab123","ab12"), !owns("cd34","ab12")
fn descendants_boundary_takes_the_whole_tree_and_nothing_else()
//   wrapper 100; rows 101(ppid 100), 102(ppid 101), 200(ppid 1, marker Value("ab12"))
//   -> ours pids [101,102]; 200 is not taken (boundary is Descendants); the wrapper itself is not in ours
fn marker_boundary_takes_marked_processes_wherever_they_hang()
//   200(ppid 1, Value("ab12")), 201(ppid 1, Value("ab12/ff00")), 202(ppid 1, Value("zz99")), 203(Absent)
//   -> ours [200,201]
fn marker_boundary_unreadable_new_process_is_placed_or_counted()
//   new, same uid, start >= started, Unreadable: cwd under places[0] -> by_place; cwd elsewhere -> unattributed += 1
//   same but present in `before`, or start < started, or other uid -> ignored
fn never_takes_the_wrapper_or_pid_1()
```

- [ ] **Step 2: Run** `cargo test -p agent-gc-core run::boundary` — Expected: FAIL (module missing).
- [ ] **Step 3: Implement.** `SystemRunTable::snapshot` refreshes `sysinfo` with command, cwd, user and environment for all processes. On Linux an environment that was read and has no `AGENT_GC_RUN` is `Absent`; a read error is `Unreadable`. On macOS an empty environment is `Unreadable`.
- [ ] **Step 4: Add one real-process test and run all.**

```rust
#[test] fn system_table_reads_the_marker_of_a_real_child()
//   spawn `sh -c "sleep 30"` with env AGENT_GC_RUN=t-<pid> (wrap in testchild-style kill on drop);
//   poll snapshot up to 2 s; some row with that pid has marker Value("t-<pid>").
//   On macOS, if the row is Unreadable for /bin/sh, spawn the test binary's own
//   path via std::env::current_exe() with a "--sleep" style helper instead; pick whichever is readable.
```

Run: `cargo test -p agent-gc-core run::boundary` — Expected: PASS on the local machine.
- [ ] **Step 5: Commit** `feat(run): attribute processes to a run by descent or by marker`

### Task 3: Start the command, wait, end what is left

**Files:**
- Create: `crates/core/src/run/exec.rs`
- Modify: `crates/core/src/procs.rs` (add `listening_ports`)

**Interfaces:**
- Consumes: Task 1 `Ended`, `Item`, `Outcome`, `Kind`; Task 2 `RunTable`, `Rule`, `classify`, `Found`.
- Produces:

```rust
pub struct Start<'a> {
    pub command: &'a [String], pub env: &'a [(String, String)],
    pub timeout: Option<Duration>,
    pub reap_adopted: bool,     // true only with Boundary::Descendants: wait with waitpid(-1) and discard adopted children;
                                // false: wait for the one child only (Child::try_wait)
}
pub fn become_reaper() -> bool;                       // prctl(PR_SET_CHILD_SUBREAPER) on Linux; false elsewhere
pub fn start_and_wait(s: &Start) -> Ended;            // stdio inherited; signals passed on; reaps adopted children
pub fn end_processes(table: &dyn RunTable, before: &HashSet<(u32, u64)>, rule: &Rule, act: bool) -> (Vec<Item>, usize);
//   act = false (mode report): items with outcome Left, nothing signalled.
//   Returns the items and the count of processes that could not be attributed.
// procs.rs
pub fn listening_ports(pid: u32) -> Vec<u16>;
```

- [ ] **Step 1: Write the failing tests** (in `exec.rs`; every test spawns only `sh`/`sleep`, with a unique marker, and kills its leftovers in a drop guard)

```rust
fn exit_status_of_the_child_is_returned()         // sh -c "exit 7" -> Exited(7)
fn missing_command_is_127_and_unrunnable_is_126() // "/no/such/cmd" -> NotStarted(127); a non-executable temp file -> NotStarted(126)
fn child_killed_by_signal_is_signaled()           // sh -c 'kill -TERM $$' -> Signaled(15)
fn timeout_ends_the_child()                       // sh -c "sleep 30", timeout 300 ms -> TimedOut, in under 5 s
fn environment_reaches_the_child()                // sh -c 'test "$AGENT_GC_RUN" = t1 && test -n "$TMPDIR"' -> Exited(0)
fn detached_leftover_is_found_and_ended()
//   sh -c 'nohup sleep 300 >/dev/null 2>&1 & exit 0'; then end_processes(act = true)
//   -> one Process item, outcome Removed, command contains "sleep 300",
//      attributed_by == Some("descendants") on Linux / Some("marker") on macOS; the pid is no longer alive
fn report_mode_ends_nothing()                     // same child, act = false -> outcome Left, pid still alive (guard kills it)
fn leftover_that_ignores_sigterm_is_killed()      // sh -c "(trap '' TERM; sleep 300) & exit 0" -> Removed, not alive
fn leftover_that_respawns_is_ended_too()
//   a leftover shell that on TERM starts another `sleep 300` before exiting; after end_processes
//   no process of the run is alive (classify again returns empty `ours`)
// every test above passes Boundary::Marker and reap_adopted = false (see Global Constraints)
```

- [ ] **Step 2: Run** `cargo test -p agent-gc-core run::exec` — Expected: FAIL (module missing).
- [ ] **Step 3: Implement.**
  - `start_and_wait`: `std::process::Command` with the extra environment; spawn errors map `NotFound` → 127, anything else → 126. Handlers for `SIGTERM`, `SIGHUP`, `SIGINT` only set flags; the wait loop polls every 50 ms (`waitpid(-1, WNOHANG)` keeping the main child's status and discarding the others when `reap_adopted`, else `Child::try_wait`), forwards flagged signals per the signal rule above, and applies the timeout (`SIGTERM`, then `SIGKILL` after 10 s).
  - `end_processes`: snapshot, `classify`, read `listening_ports` for each of `ours`, then `procs::terminate` each; repeat snapshot and classify until `ours` is empty, at most 5 rounds; a process still alive after that is `Left` with an `error`. `by_place` processes become `Left` items with `attributed_by: "place"` and are never signalled.
  - `listening_ports`: Linux — socket inodes from `/proc/<pid>/fd`, matched against listening rows of `/proc/net/tcp` and `/proc/net/tcp6`; macOS — `lsof -nP -a -p <pid> -iTCP -sTCP:LISTEN -Fn`. Any failure: empty.
  - Unit test for the two parsers with fixed text: `fn parses_listening_rows()` (Linux row with state `0A` and port hex `1F40` → 8000; `lsof` line `n*:8000` → 8000).
- [ ] **Step 4: Run** `cargo test -p agent-gc-core run::exec` and `cargo test -p agent-gc-core procs::` — Expected: PASS.
- [ ] **Step 5: Commit** `feat(run): start the command, hold its descendants, end what is left`

### Task 4: Files: run directory, worktrees, build caches

**Files:**
- Create: `crates/core/src/run/files.rs`

**Interfaces:**
- Consumes: `artifacts::{find_caches, disk_usage, in_linked_worktree}`, `worktrees::{list, holds_work}`, `budget::repo_root`, `gc::graveyard::Graveyard::put_path`, Task 1 `Item`.
- Produces:

```rust
pub struct RunDir { pub id: String, pub root: PathBuf, pub tmp: PathBuf, pub agent_tmp: PathBuf }
pub fn new_id() -> String;                                        // 8 lowercase hex
pub fn base_dir(env_override: Option<&str>, uid: u32) -> PathBuf; // /tmp/agent-gc-<uid> unless overridden
pub fn make(base: &Path, id: &str, wrapper_pid: u32, wrapper_start: u64) -> Result<RunDir>;
pub fn sweep_stale(base: &Path, alive: &dyn Fn(u32, u64) -> bool, now: SystemTime) -> usize;
pub struct Before { pub project: Option<PathBuf>, pub worktrees: BTreeSet<PathBuf>, pub caches: BTreeSet<PathBuf> }
pub fn before(cwd: &Path, home: &Path) -> Before;
pub fn temp_item(dir: &RunDir, act: bool) -> Option<Item>;        // None when both folders are empty
pub fn new_worktrees(b: &Before, graveyard: &Graveyard, ttl: Duration, act: bool) -> Vec<Item>;
pub fn new_caches(b: &Before, home: &Path) -> Vec<Item>;          // only caches not inside a new worktree; always Kept
pub fn checked(b: &Before) -> (Vec<String>, Vec<String>);         // (checked, not_checked)
```

- [ ] **Step 1: Write the failing tests** (temp directories; git repositories made with `worktrees::git`)

```rust
fn run_dir_is_private_and_has_both_folders()   // mode 0700; tmp/ and agent-tmp/ exist; `owner` holds "<pid> <start>"
fn temp_item_measures_and_deletes()
//   write tmp/a (10 bytes) and agent-tmp/s/b; act = true -> Item{kind Temp, entries 2, bytes > 0, outcome Removed}; root gone
fn temp_item_in_report_mode_keeps_the_directory()   // act = false -> outcome Left, files still there
fn empty_run_dir_is_deleted_and_gives_no_item()
fn sweep_deletes_only_dead_and_old()
//   three dirs: owner alive + old; owner dead + 1 hour old; owner dead + 25 hours old -> only the last is deleted, returns 1
fn new_clean_worktree_is_quarantined()
//   repo with one commit; before(); `git worktree add` on a branch at the same commit;
//   new_worktrees(act = true) -> one Item{kind Worktree, outcome Removed}; the path is gone; graveyard.list() has 1 entry
fn new_worktree_with_work_is_left_untouched()   // same, plus an uncommitted file -> outcome Left, error None, path exists
fn worktree_that_was_there_before_is_ignored()
fn new_cache_in_main_checkout_is_kept()
//   after before(): mkdir target/ with a valid CACHEDIR.TAG (artifacts::CACHE_SIGNATURE) -> one Item{kind Cache, outcome Kept}
fn outside_a_repository_worktrees_and_caches_are_not_checked()
//   before(plain temp dir): project None; checked() -> not_checked contains "worktrees" and "build caches"
```

`checked` always lists `"processes"` and `"temp files"`; `not_checked` always ends with `"files outside the project"` and `"shared stores (Docker, uv, npm)"`.

- [ ] **Step 2: Run** `cargo test -p agent-gc-core run::files` — Expected: FAIL (module missing).
- [ ] **Step 3: Implement.** Worktree quarantine uses `GarbageKind::Worktree` and the same lifetime constant `gc/heaps/worktree.rs` uses; a failed `put_path` (another file system included) gives outcome `Left` with `error`.
- [ ] **Step 4: Run** `cargo test -p agent-gc-core run::files` — Expected: PASS.
- [ ] **Step 5: Commit** `feat(run): run directory, new worktrees and build caches`

### Task 5: One run from start to report

**Files:**
- Create: `crates/core/src/run/report.rs`
- Modify: `crates/core/src/run/mod.rs`

**Interfaces:**
- Consumes: everything from Tasks 1–4.
- Produces:

```rust
pub struct Options { pub mode: Mode, pub on_unknown: OnUnknown, pub timeout: Option<Duration>, pub quiet: bool }
pub struct Host<'a> {
    pub table: &'a dyn RunTable, pub graveyard: &'a Graveyard,
    pub cwd: &'a Path, pub home: &'a Path, pub base: &'a Path,     // base of run directories
    pub outer_marker: Option<&'a str>,
    pub boundary: Boundary,     // the CLI passes platform_boundary(); core tests pass Marker
}
pub fn run(host: &Host, opts: &Options, command: &[String]) -> anyhow::Result<Report>;  // Err only before the command starts
// report.rs
pub fn text(r: &Report, run_dir_kept: Option<&Path>) -> String;
```

Order inside `run`: `become_reaper` (only when `host.boundary` is `Descendants`; if it returns false, fall back to `Marker`) → `sweep_stale` → `make` → `before` and process snapshot → `start_and_wait` → `end_processes` → `temp_item` (after the processes) → `new_worktrees` → `new_caches` → `verdict` → `exit_status` → `Report`.

- [ ] **Step 1: Write the failing tests**

```rust
// mod.rs, real children, AGENT_GC_RUN_DIR-style temp base
fn clean_run_reports_clean()                 // sh -c "exit 0" -> verdict Clean, status 0, items empty, run directory gone
fn leftover_process_and_temp_file_are_cleaned()
//   sh -c 'echo x > "$TMPDIR/f"; nohup sleep 300 >/dev/null 2>&1 & exit 0'
//   Clean  -> verdict Cleaned, status 0, kinds {Process, Temp}, all Removed
//   Strict -> same items, status 90
//   Report -> verdict Left, status 0, process alive and file present (guard cleans up)
fn failing_agent_keeps_its_status()          // sh -c 'nohup sleep 300 >/dev/null 2>&1 & exit 3' -> status 3, verdict Cleaned
fn nested_marker_is_outer_slash_inner()      // outer_marker Some("aa11"): child sees AGENT_GC_RUN matching ^aa11/[0-9a-f]{8}$
// report.rs
fn clean_text_is_one_line_plus_checked()
//   starts with "agent-gc run <id>: clean"; has a "checked: " line and a "not checked: " line
fn text_lists_each_item_with_what_was_done()
//   a process item with ports [8000] renders "listening on :8000" and "ended";
//   a temp item of 431_000_000 bytes renders "411 MB" and "deleted"; summary line "left 1 process, 1 directory — removed"
fn text_names_the_marker_limit()
//   boundary Marker -> a line containing "a process that clears its environment is not seen"
fn text_fits_80_columns_for_short_commands()
```

- [ ] **Step 2: Run** `cargo test -p agent-gc-core run::` — Expected: the new tests FAIL (`run` and `text` missing).
- [ ] **Step 3: Implement** `run` and `text`. Sizes use the formatter the CLI already uses for bytes if it lives in core; otherwise a local one giving `B`, `kB`, `MB`, `GB` with binary steps.
- [ ] **Step 4: Run** `cargo test -p agent-gc-core` — Expected: PASS, whole crate.
- [ ] **Step 5: Commit** `feat(run): one run from start to report`

### Task 6: The command, its help, the documentation

**Files:**
- Create: `crates/cli/src/run.rs`, `site/src/content/docs/features/run.md`
- Modify: `crates/cli/src/main.rs` (`mod run;` and an early branch in `main()`), `crates/cli/src/args.rs` (`HELP` and `command_help("run")`), `crates/cli/tests/cli.rs`, `site/src/content/docs/cli.md`, `README.md` (first line and a short section)

**Interfaces:**
- Consumes: `agent_gc_core::run::{run, Host, Options, config, report::text, SystemRunTable, default_on_unknown, files::base_dir}`.
- Produces: `pub fn main(args: &[String]) -> u8` in `crates/cli/src/run.rs`; `main()` returns `ExitCode::from(run::main(&args[1..]))` when the first word is `run`, before `args::check`.

Usage text (exact):

```
agent-gc run [options] -- <command> [arguments]

Run an agent and leave the place clean after it.

  --mode clean|strict|report   what to do with what the run left (default: clean)
  --unknown fail|warn          when something could not be checked (default: fail in CI)
  --timeout <duration>         end the command after this long: 90s, 15m, 2h
  --report <file>              write the report as JSON
  --quiet                      print nothing when the place is clean
```

Options are read only before `--`; everything after it is the command, untouched. `--help` before `--` prints the usage and exits 0. No `--`, an empty command, an unknown option or a bad value: usage on standard error, status 125. Mode and unknown come from the command line, else `[run]` of the repository's `.agent-gc.toml`, else the defaults.

- [ ] **Step 1: Write the failing tests** (`crates/cli/tests/cli.rs`, with `assert_cmd`, `AGENT_GC_DATA_DIR` and `AGENT_GC_RUN_DIR` pointing into a temp directory, `CI` removed from the environment unless the test sets it)

```rust
fn run_passes_output_and_status_through()
//   run -- sh -c 'cat; echo out; exit 4' with stdin "in\n" -> stdout == "in\nout\n", status 4
fn run_cleans_a_detached_process_and_reports_it()
//   run --report r.json -- sh -c 'nohup sleep 300 >/dev/null 2>&1 & exit 0'
//   -> status 0; stdout empty; stderr contains "left 1 process" and "sleep 300";
//      r.json: schema 1, verdict "cleaned", items[0].kind "process", items[0].outcome "removed"; no "sleep 300" process with our marker alive
fn run_strict_fails_with_90()                 // same child, --mode strict -> status 90
fn run_mode_from_repo_file_and_flag_wins()    // repo fixture with "[run]\nmode = \"strict\"" -> 90; with --mode clean -> 0
fn run_bad_repo_mode_is_125_and_starts_nothing()
//   "[run]\nmode = \"fast\"" and a command that would create a file -> status 125, the file does not exist
fn run_without_command_is_125()               // `run`, `run --`, `run --mode clean` -> 125, usage on stderr
fn run_unknown_command_is_127()
fn run_timeout_is_124()                       // run --timeout 1s -- sleep 30 -> 124 in under 15 s
fn run_quiet_clean_prints_nothing()           // run --quiet -- true -> stderr empty
#[cfg(target_os = "linux")]
fn run_ends_an_env_cleared_leftover_on_linux()
//   run --report r.json -- sh -c 'env -i sleep 300 >/dev/null 2>&1 & exit 0'
//   -> r.json: boundary "descendants", one process item, outcome "removed", attributed_by "descendants"
fn run_help_shows_usage()                     // run --help -> status 0, stdout contains "agent-gc run [options] -- <command>"
```

Also extend the existing `help_fits_80_columns` test in `args.rs` to cover the `run` help.

- [ ] **Step 2: Run** `cargo test -p agent-gc --test cli run_` — Expected: FAIL (`run` is an unknown command).
- [ ] **Step 3: Implement** `run.rs`, the `main()` branch and the help. A duration is digits followed by `s`, `m` or `h`.
- [ ] **Step 4: Run** `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings` — Expected: all PASS, no warnings.
- [ ] **Step 5: Write the documentation.**
  - `features/run.md`: what the command does in one paragraph; a CI example (one line in a job) and a local one; the table "what is found and what happens to it" and the modes and exit statuses from the spec; what is not checked, stated plainly; the marker limit on macOS; the example report (text and JSON) from the spec.
  - `cli.md`: the usage block above.
  - `README.md`: first line becomes "Agent GC cleans up after coding agents and shows that it did."; a short "Run an agent and leave the place clean" section with the one-line example, before the start-cost section; one sentence naming Mole as the tool for cleaning the rest of a Mac.
- [ ] **Step 6: Build the site** — Run: `cd site && npm run build` — Expected: build succeeds, no broken-link errors.
- [ ] **Step 7: Try it for real** — Run: `cargo run -q -p agent-gc -- run --report /tmp/agent-gc-try.json -- claude -p "Run this one Bash command: nohup sleep 600 >/dev/null 2>&1 &" --allowedTools Bash --model haiku` — Expected: the agent's answer on standard output; on standard error a report with at least one `process … sleep 600 … ended` line and a `temp` line; status 0; `pgrep -f "sleep 600"` finds nothing.
- [ ] **Step 8: Commit** `feat: agent-gc run, the guarantee for one run`

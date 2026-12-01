# GC Architecture Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Rebuild Agent GC's collector as one pipeline with these stages:
- Snapshot (roots)
- Heaps (enumerate)
- Mark (one set of rules)
- Plan (with a tick budget)
- Barrier
- Quarantine (graveyard with restore)
- Reclaim

Collection is driven by Young and Old generations and a pacer.

**Architecture:**
- A new module `crates/core/src/gc/` owns the decision "is this garbage".
- Each kind of garbage becomes a `Heap`. A heap only enumerates objects and reports facts about them.
- Heaps are migrated one at a time from the old `*_garbage` functions. Parity is proven by the existing v1 tests, which stay green with unchanged assertions.
- The graveyard makes every automatic action restorable.
- The tray app's scheduler moves from one hourly tick to `Pacer::due`.

**Tech Stack:** Rust stable (workspace `rust-toolchain.toml`), existing deps (`sysinfo`, `libc`, `trash`, `serde_json`, `chrono`), Tauri 2 + Svelte 5 for the restore list, ratatui TUI.

**Spec:** `docs/superpowers/specs/2026-12-01-gc-architecture-design.md`

## Global Constraints

- **Parity:**
  - Tasks 1–5 must not loosen any rule.
  - Every existing test in `cleanup.rs`, `worktrees.rs`, `procs.rs`, `engine.rs`, `crates/cli`, `app/src-tauri` keeps its assertions. Tests may move to the heap module or change how they obtain items.
  - Any tightening is written to the ledger as a Ruling.
- **Thresholds, verbatim from v1:**

  | Rule | Value |
  |---|---|
  | `TMP_IDLE` | 3 d |
  | `PLUGIN_TEMP_AGE` | 1 d |
  | `PLUGIN_VERSION_AGE` and plugin-version tenure | 7 d |
  | transcripts | `max(cleanupPeriodDays, 1)` d, default 30 |
  | `WORKTREE_IDLE` | 3 d |
  | `IDLE_AFTER` | 24 h |

- **Graveyard TTLs:**
  - tmp and plugin-temp: 1 d;
  - other files: 7 d;
  - processes: 1 h;
  - under disk pressure, files: 1 d.
- **Graveyard cap:** 10 % of free space.
- **Pacer:**
  - Young every 15 min;
  - Old every 24 h, and at start if the last Old run was more than 24 h ago;
  - an extra Old run when free space is under 10 % or under 5 GB on the `$HOME` volume, at most once per hour.
- **Tick budget:** at most 200 objects. A Young tick also stops after 5 s.
- `auto_clean_confirmed == false` means nothing is collected, quarantined or reclaimed automatically.
- No network.
- Manual actions (`terminate_session`, `toggle`) never use the graveyard.
- The tmp-root shape rule stays: only `<tmp_root>/-*/*`.

## Review Focus

1. **A tmp dir on a different filesystem from the data dir** (Linux `/tmp` on tmpfs).
   - Expected: it is deleted as before. Other heaps fall back to the system trash.
   - Never: a failed rename leaves a half-moved tree.
   - Test: `cross_device_falls_back` (Task 6).
2. **Restore after a newer object took the original path.**
   - Expected: restore refuses and the graveyard entry is kept.
   - Test: `restore_refuses_occupied_path` (Task 6).
3. **A process in quarantine is resumed by the user (SIGCONT outside the app) or its pid is reused.**
   - Expected: expiry does not kill it.
   - Test: `expired_process_not_stopped_is_left_alone` (Task 6).
4. **Tenure keys from v1 (`unreferenced:<path>`) already exist on the user's disk.**
   - Expected: the accumulated waiting time is kept.
   - Test: v1 test `unreferenced_plugin_version_waits_seven_days_from_first_sight`, unchanged (Task 3).
5. **A worktree restored from the graveyard.**
   - Expected: `git worktree list` shows it as a normal worktree again, because prune was deferred.
   - Test: `worktree_restore_round_trip` (Task 6).

---

## File Structure

```
crates/core/src/gc/
  mod.rs          Object, Anchor, Intrinsic, Policy, Generation, Heap trait, canonical_lenient
  snapshot.rs     Snapshot::take, Snapshot::refresh_procs
  mark.rs         mark, Verdict, tenure bookkeeping
  plan.rs         plan (order + budget)
  collector.rs    Collector::collect / Collector::garbage
  graveyard.rs    Graveyard (Task 6)
  pacer.rs        Pacer (Task 7)
  heaps/mod.rs    re-exports
  heaps/tmp.rs  heaps/transcript.rs  heaps/plugin.rs  heaps/worktree.rs  heaps/procs.rs
```

- `cleanup.rs`, `worktrees.rs` and `procs.rs` keep their helpers: `size_of`, `newest_mtime`, `Trasher`, `holds_work`, `git`, `list`, `is_agent`, `terminate`, `update_registry`.
- Their `*_garbage`/`apply` functions are deleted in the task that migrates them. Their tests move to the heap module.

## Interfaces (fixed in Task 1, used by every later task)

```rust
// gc/mod.rs
pub enum Generation { Young, Old }
pub enum Anchor { Path(PathBuf), Key(String), Process { pid: u32, start_time: u64 } }
pub enum Intrinsic { Garbage, Live(String), Unknown(String) }
pub struct Object { pub kind: GarbageKind, pub id: String, pub label: String, pub bytes: u64,
                    pub last_touch: Option<SystemTime>, pub anchors: Vec<Anchor>, pub intrinsic: Intrinsic }
pub struct Policy { pub min_idle: Duration, pub tenure: Duration, pub tenure_prefix: &'static str,
                    pub agent_epoch: bool, pub auto: bool }
pub struct ReclaimEnv<'a> { pub store: &'a Store, pub trasher: &'a dyn Trasher,
                            pub procs: &'a dyn ProcessTable, pub snap: &'a Snapshot /* + graveyard from Task 6 */ }
pub trait Heap: Send + Sync {
    fn kind(&self) -> GarbageKind;
    fn generation(&self) -> Generation;
    fn policy(&self) -> Policy;
    fn enumerate(&self, snap: &Snapshot) -> Vec<Object>;
    /// Barrier: re-derive the object's facts now; None = gone.
    fn refresh(&self, obj: &Object, snap: &Snapshot) -> Option<Object>;
    /// Act on a dead object; returns bytes freed/quarantined.
    fn reclaim(&self, obj: &Object, env: &ReclaimEnv) -> Result<u64>;
}
// gc/mark.rs
pub enum Verdict { Live(&'static str), Dead }
pub fn mark(obj: &Object, policy: &Policy, snap: &Snapshot, dead_since: Option<SystemTime>) -> Verdict;
// gc/collector.rs
pub struct Collector<'a> { pub heaps: Vec<Box<dyn Heap + 'a>>, pub store: &'a Store, ... }
impl Collector { pub fn garbage(&self, snap: &Snapshot) -> Vec<GarbageItem>;
                 pub fn collect(&self, gen: Option<Generation>, env) -> CleanedSummary; }
```

`mark` rules, in order. The first that holds returns `Live(reason)`.

1. `intrinsic` is not `Garbage`.
2. An anchor is reachable from the roots:
   - `Path(p)`: some live cwd (canonical) starts with `canonical_lenient(p)`;
   - `Key(k)`: `snap.referenced` is `None`, or it contains `k`;
   - `Process{pid,start}`: no process in `snap.procs` has that pid and start time. In that case the verdict is `Live("gone")`, meaning there is nothing to do.
3. `min_idle > 0`, and `last_touch` is `None` or `snap.taken_at - last_touch < min_idle`.
4. `agent_epoch`, and some agent start is `<= quiescent`. Here `quiescent = max(last_touch, dead_since)`; a missing `last_touch` with epoch on means `Live`.
5. `tenure > 0`, and `dead_since` is `None` or `taken_at - dead_since < tenure`.

Tenure bookkeeping lives in the collector:
- For each heap with `tenure > 0`, objects that pass rules 1–3 get `dead_since = store.first_seen(prefix + id)`.
- Then `store.retain_first_seen(prefix, &those_keys)`.

---

### Task 1: Skeleton + tmp heap

**Files:**
- Create: `gc/{mod,snapshot,mark,plan,collector}.rs`, `gc/heaps/{mod,tmp}.rs`.
- Modify: `lib.rs` (`pub mod gc`), `engine.rs` (`garbage`/`clean_auto` route tmp through the collector), `cleanup.rs` (delete `tmp_garbage`, the TmpDir branch of `apply`; move tmp tests).

**Interfaces:**
- Produces: everything in the Interfaces block.
- Produces: `Snapshot::take(engine: &Engine) -> Snapshot`. It updates and saves the process registry, as `Engine::garbage` does today.
- Produces: `Engine::heaps(&self) -> Vec<Box<dyn Heap + '_>>`.
- Produces: `TmpHeap { root: PathBuf }`.

- [ ] **Step 1: mark tests (`gc/mark.rs`).** One test per rule:
  - `garbage_when_every_rule_passes`;
  - `live_unknown_is_never_dead`;
  - `live_cwd_inside_path_anchor`;
  - `missing_referenced_keeps_every_key`;
  - `gone_process_is_not_collected`;
  - `younger_than_min_idle`;
  - `no_last_touch_with_min_idle_is_live`;
  - `touched_after_agent_start_is_live` (equal start counts as live);
  - `tenure_not_reached`.

  Run `cargo test -p agent-gc-core gc::mark`. Expected: FAIL (module missing).
- [ ] **Step 2: Implement the `gc/mod.rs` types and `mark`.** Run the same command. Expected: PASS.
- [ ] **Step 3: Move the five `tmp_*` tests from `cleanup.rs` into `gc/heaps/tmp.rs`.** They get items through `collector.garbage(&snap)` with a snapshot built from the same ctx values, through a test helper `Snapshot::for_test(...)`. Add `tmp_object_holding_git_work_is_intrinsic_live` (moved from the engine filter). Expected: FAIL.
- [ ] **Step 4: Implement `TmpHeap`.**
  - **Enumerate.** Use `<root>/-*/*` dirs that are not symlinks. For each object:
    - `last_touch = newest_mtime`;
    - `anchors = [Path]`;
    - `intrinsic`: `Live` if `holds_work`, otherwise `Garbage`;
    - label as today.
  - **Policy:** Young, `TMP_IDLE`, tenure 0, epoch on, auto on.
  - **`refresh`:** re-enumerate that single path.
  - **`reclaim`:** `remove_dir_all`, `prune_worktrees_under`, journal `delete`.
  - **Collector and plan.**
    - Implement `Collector::{garbage, collect}` and `plan` (order: processes first, then bytes descending; cap 200; Young stops at 5 s).
    - Barrier: run `refresh_procs` at most once per second, then `heap.refresh`, then `mark`. A barrier skip is silent; a reclaim error goes to `summary.errors` as `"{label}: {err:#}"`.
- [ ] **Step 5: Route through the collector in the engine.** `Engine::garbage` gets tmp items from the collector; `clean_auto` reclaims tmp items through it. Run `cargo test --workspace`. Expected: all pass. Commit `refactor(gc): collector skeleton and tmp heap`.

### Task 2: Transcript heap

**Files:**
- Create: `gc/heaps/transcript.rs`.
- Modify: `cleanup.rs` (delete `transcript_garbage`; move 2 tests), `claude/mod.rs` (new `Agent::heaps`; `garbage` keeps the plugin part only), `agent.rs` (add `fn heaps(&self, inst) -> Vec<Box<dyn Heap>>`, default empty).

**Heap rules:**
- One heap per installation. Policy: Old, `min_idle = max(cleanupPeriodDays,1)` d, epoch on.
- `last_touch = newest_mtime`, no anchors, intrinsic `Garbage`.
- `reclaim` goes to the trash and journals `trash`.

- [ ] Move `transcript_of_a_live_session_is_kept` and `transcript_respects_cleanup_period_days`. Expected: FAIL. Implement the heap. Run `cargo test --workspace`. Expected: PASS. Commit.

### Task 3: Plugin heaps

**Files:**
- Create: `gc/heaps/plugin.rs` (`PluginTempHeap`, `PluginVersionHeap`, per installation).
- Modify: `cleanup.rs` (delete `plugin_garbage`; `installed_paths` moves into `snapshot.rs` as `referenced`), `engine.rs` (delete `wait_for_unreferenced`; `Agent::garbage` is removed from the trait).

**Heap rules:**
- **PluginTempHeap:**
  - Old;
  - `PLUGIN_TEMP_AGE`, no epoch;
  - objects are `temp_*` entries.
- **PluginVersionHeap:**
  - Old;
  - `min_idle = PLUGIN_VERSION_AGE`;
  - `tenure = 7 d`, `tenure_prefix = "unreferenced:"`, epoch on;
  - anchor `Key(canonical(version).display())`.
- `snap.referenced` holds the `installPath`s of all installations as canonical path strings, or `None` per v1's fail-closed rule.

- [ ] Move the 6 plugin tests (cleanup.rs) and keep `unreferenced_plugin_version_waits_seven_days_from_first_sight` (engine.rs) unchanged. Expected: FAIL to compile. Implement. Run `cargo test --workspace`. Expected: PASS.
- [ ] Ledger Ruling: epoch now uses `max(last_touch, dead_since)` (tightening). Commit.

### Task 4: Worktree heaps

**Files:**
- Create: `gc/heaps/worktree.rs` (`WorktreeHeap`, `WorktreeRecordsHeap`, one per repo from `repos_from_installs`).
- Modify: `worktrees.rs` (delete `worktree_garbage` and `apply`; `last_activity`, `is_disposable`, `default_ref`, `canonical_lenient` become `pub(crate)`; move tests).

**Heap rules:**
- **WorktreeHeap:**
  - non-main, non-prunable, non-locked worktrees;
  - `last_touch = last_activity`, `min_idle = WORKTREE_IDLE`, no epoch;
  - anchor `Path`;
  - intrinsic: `Garbage` if `is_disposable`; `Unknown("no default branch")` if `default_ref` is `None`; otherwise `Live`.
  - `reclaim` = trash + `git worktree prune`, as in v1 for now.
- **WorktreeRecordsHeap:**
  - one object (id = repo) when some worktree is prunable and not locked;
  - no anchors, `min_idle` 0, intrinsic `Garbage`.

- [ ] Move all worktree tests. Each `garbage(repo)` helper now collects through the heap. Expected: FAIL. Implement. Run `cargo test --workspace`. Expected: PASS. Commit.

### Task 5: Process heaps

**Files:**
- Create: `gc/heaps/procs.rs` (`OrphanHeap`, `IdleSessionHeap`).
- Modify: `procs.rs` (delete `orphans`/`idle_sessions`; move tests), `engine.rs` (`garbage`/`clean_auto` are now only the collector; `kill` stays for `terminate_session`; `mcp_commands` and `last_write` move to `snapshot.rs`).

**Heap rules:**
- **OrphanHeap:**
  - Young, `min_idle` 0, auto;
  - candidates: not an agent, orphaned, and in the registry with the same start time or an exact MCP command match;
  - anchor `Process`, intrinsic `Garbage`;
  - `reclaim` = `procs::terminate` and journals `kill`.
- **IdleSessionHeap:**
  - Young, `min_idle = IDLE_AFTER`, `auto: false`;
  - agent processes without `--output-format`;
  - `last_touch = last_write`;
  - `reclaim` bails with `"sessions are ended by hand"`.

- [ ] Move the 6 procs tests (not `terminate_refuses_pid_reuse`, which stays in `procs.rs`). Expected: FAIL. Implement. Run `cargo test --workspace`. Expected: PASS. Commit.

### Task 6: Graveyard and restore

**Files:**
- Create: `gc/graveyard.rs`.
- Modify:
  - `procs.rs`: `Proc.stopped: bool` from `sysinfo::ProcessStatus::Stop`.
  - Every heap's `reclaim`.
  - `engine.rs`: `Report.restorable`, `CleanedSummary.quarantined`, `Engine::restore`, `cleaned_today` counts `quarantine`.
  - `crates/cli/src/{main,tui}.rs`: `restore [id]`; `u` restores the newest entry; a "restorable" line.
  - `app/src-tauri/src/lib.rs`: `restore` command.
  - `app/src/{App.svelte, lib/api.ts, lib/i18n.ts}`: list with a Restore button under "cleaned today".

**Interfaces:**

```rust
pub struct Entry { pub id: String, pub kind: GarbageKind, pub original: String, pub label: String,
                   pub bytes: u64, pub at: DateTime<Utc>, pub expires: DateTime<Utc>,
                   pub repo: Option<PathBuf>, pub pid: Option<(u32,u64)> }
pub struct Graveyard { root: PathBuf }   // <data>/graveyard
impl Graveyard {
  pub fn put_path(&self, kind, path: &Path, label, ttl: Duration, repo: Option<PathBuf>) -> Result<Entry, PutError>; // PutError::CrossDevice | Io
  pub fn put_process(&self, pid, start_time, label, ttl) -> Result<Entry>;   // SIGSTOP
  pub fn restore(&self, id: &str, procs: &dyn ProcessTable) -> Result<()>;
  pub fn expire(&self, now, disk_low: bool, procs: &dyn ProcessTable) -> Result<Vec<Entry>>; // incl. 10% cap
  pub fn list(&self) -> Vec<Entry>;
}
```

**Behaviour:**
- **Cross-device check:** `put_path` compares `st_dev` of the path and of the graveyard root before renaming. On a mismatch it returns `CrossDevice`, and nothing is moved.
- **Fallback on `CrossDevice`:** tmp is deleted, journalled as `delete`; everything else goes to `Trasher`, journalled as `trash`.
- **Worktree:** `put_path` with `repo`, and no prune. Expiry deletes the payload, then runs `git -C repo worktree prune`.
- **Process expiry:**
  - acts only if pid, start time and `stopped` all match;
  - sends `SIGTERM` then `SIGCONT`, waits up to 5 s, then sends `SIGKILL`;
  - otherwise drops the entry and leaves the process alone.
- **Journal:** quarantine writes `quarantine`, expiry writes `reclaim`.
- **Ids:** `{unix_nanos:x}-{pid:x}-{counter}`.

- [ ] Tests in `graveyard.rs`. Expected: FAIL first.
  - `put_then_restore_round_trip`;
  - `restore_refuses_occupied_path`;
  - `cross_device_falls_back` (inject the `st_dev` check through a `fn same_device` parameter);
  - `expire_deletes_after_ttl`;
  - `disk_low_shortens_file_ttl`;
  - `cap_expires_oldest_first`;
  - `process_stop_restore`;
  - `expired_process_is_terminated`;
  - `expired_process_not_stopped_is_left_alone`;
  - `worktree_restore_round_trip`.
- [ ] Implement. Switch heap `reclaim`s to the graveyard, with TTLs per Global Constraints. Engine test: `confirm_then_clean_journals_actions` still passes, because tmp moves to the graveyard and the source path no longer exists. Add `restore_brings_tmp_back`.
- [ ] CLI test `restore_lists_and_restores`; TUI test `u_restores_newest`; vitest `restorable list renders`. Run the full suite (cargo, npm test). Commit.

### Task 7: Pacer and generations

**Files:**
- Create: `gc/pacer.rs`.
- Modify: `engine.rs` (`collect(Generation)`, `pending()`, last-run times in store `pacer.json`, `disk_low()` via `libc::statvfs` on `$HOME`), `app/src-tauri/src/{scheduler.rs, lib.rs}` (tick every 60 s: `if let Some(g) = engine.pending() { collect(g); scan }`, plus a scan at least hourly; `INTERVAL` is replaced).

```rust
pub struct PacerState { pub last_young: Option<DateTime<Utc>>, pub last_old: Option<DateTime<Utc>> }
pub fn due(state: &PacerState, now: DateTime<Utc>, disk_low: bool) -> Option<Generation>; // Old wins over Young
```

- [ ] Table test `due_table`. Expected: FAIL first.

  | State | Result |
  |---|---|
  | never run | Old |
  | young 10 min ago, old 1 h ago | None |
  | young 16 min ago | Young |
  | old 25 h ago | Old |
  | disk low, old 2 h ago | Old |
  | disk low, old 30 min ago | Young-or-None by young |

- [ ] Scheduler test: a fake `Cycle` with `pending` returns Young, so it gets collected once. Implement. `clean_auto()` = collect Old (which includes the graveyard expiry) + collect Young. Run the full suite. Commit.

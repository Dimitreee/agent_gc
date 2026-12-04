# Session Artifacts Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build caches made by an agent session are shown per session in `agent-gc top` while it runs and go to a 24-hour quarantine when it ends; they are put back when the session returns.

**Architecture:** One attribution function (session → its tagged cache directories, by transcript `cwd`s and file birth time) lives in a new core module `artifacts`. A new heap `BuildCacheHeap` feeds it into the existing collector pipeline; the daemon restores a quarantined cache when its session or directory is live again; `top` calls the same function for a `DISK` column.

**Tech Stack:** Rust workspace (`agent-gc-core`, `agent-gc`), no new dependencies.

**Spec:** `docs/superpowers/specs/2026-12-03-session-artifacts-design.md`

## Global Constraints

- An artifact is a directory holding `CACHEDIR.TAG` whose content starts with `Signature: 8a477f597d28d172789f06886806bc55`. Nothing else is ever an artifact.
- A cache born before the session's first transcript timestamp is never that session's. A cache with no birth time or no claiming session is never collected.
- A cache is garbage only when every claiming session has ended and no live process works in the directory it sits in.
- `TTL_CACHE` = 24 hours.
- Caches in a repository's main checkout are report-only (`auto: false`); linked worktrees and non-git directories (session scratchpads) are automatic.
- Claude Code sessions only.
- No directory size is walked on `top`'s render path.
- Every task ends with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` green.
- Commits end with the attribution lines the session provides.

## Review Focus

1. A session whose `cwd` is the home directory, an ancestor of it, or `/`: that directory is not searched (Task 1 test).
2. `CACHEDIR.TAG` with a wrong signature, or a cache reached through a symlink: not an artifact, symlinks are not followed (Task 1 test).
3. A transcript with garbled lines, no timestamp, or no `cwd`: no session, no panic (Task 1 test).
4. A person builds by hand in the agent's worktree and still has a shell there when the session ends: the cache stays (Task 2 test, live cwd).
5. The cache was rebuilt in place before the daemon could restore the quarantined one: the new one is kept, the old one is left to expire, no error loop (Task 4 test).

## File Structure

- Create `crates/core/src/artifacts.rs`: sessions' directories, finding tagged caches, attribution. No I/O beyond reading transcripts and directory entries.
- Create `crates/core/src/gc/heaps/build_cache.rs`: the heap.
- Modify `crates/core/src/model.rs` (`GarbageKind::BuildCache`), `crates/core/src/gc/graveyard.rs` (`TTL_CACHE`, `Entry.sessions`, cap order), `crates/core/src/gc/collector.rs` (summary arm), `crates/core/src/engine.rs` (register heaps, `restore_returned`), `crates/core/src/live/mod.rs` (`Host::returned`), `crates/core/src/store.rs` (`Settings.build_cache_announced`).
- Modify `crates/core/src/top/snapshot.rs` (`SessionRow.disk`, background sizes), `crates/cli/src/top/render.rs` (`Col::Disk`).
- Modify `crates/cli/src/main.rs` (one-time announcement), `site/src/content/docs/features/cleaning.md`, `site/src/content/docs/features/top.md`.

---

### Task 1: Attribution module

**Files:**
- Create: `crates/core/src/artifacts.rs` (tests inside)
- Modify: `crates/core/src/lib.rs` (`pub mod artifacts;`)

**Interfaces — Produces:**

```rust
pub const CACHE_TAG: &str = "CACHEDIR.TAG";
pub const CACHE_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";
pub const MAX_DEPTH: usize = 4;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SessionDirs {
    pub session_id: String,       // transcript file stem
    pub started: SystemTime,      // first `timestamp` in the transcript
    pub dirs: Vec<PathBuf>,       // distinct `cwd` values, canonical_lenient, sorted
}

/// Reads a transcript's `cwd` set incrementally; `None` without a timestamp or a cwd.
#[derive(Default)]
pub struct DirsIndex { /* per transcript: (len, mtime, offset, SessionDirs) */ }
impl DirsIndex {
    pub fn get(&mut self, transcript: &Path) -> Option<SessionDirs>;
}

/// Adds `<tmp_root>/*/<session_id>` directories that exist to `s.dirs`.
pub fn with_scratchpad(s: SessionDirs, tmp_root: &Path) -> SessionDirs;

/// Tagged cache directories at most MAX_DEPTH levels below `dir`. Does not
/// descend into a found cache, `.git` or `node_modules`; never follows symlinks.
/// Returns nothing when `dir` is `/`, `home`, or an ancestor of `home`.
pub fn find_caches(dir: &Path, home: &Path) -> Vec<PathBuf>;

#[derive(Clone, Debug, PartialEq)]
pub struct Artifact {
    pub path: PathBuf,
    pub born: SystemTime,
    pub sessions: Vec<String>,    // claiming session ids, sorted
    pub main_checkout: bool,
}

/// The nearest ancestor holding `.git` has it as a directory.
pub fn in_main_checkout(path: &Path) -> bool;

/// Caches under the sessions' directories, each with the sessions it was born in
/// (`born(path) >= started`). Caches no session claims are left out.
pub fn attribute(
    sessions: &[SessionDirs],
    home: &Path,
    born: &dyn Fn(&Path) -> Option<SystemTime>,
) -> Vec<Artifact>;

/// `fs::metadata(p)?.created()`.
pub fn birth_time(p: &Path) -> Option<SystemTime>;
```

- [ ] **Step 1: Write failing tests** in `artifacts::tests` (tempdirs; a helper `cache(dir)` writes a valid tag; `born` is a closure over a `HashMap<PathBuf, SystemTime>`):
  - `dirs_come_from_every_cwd_in_the_transcript`: three lines with `cwd` a, b, a and timestamps → `dirs == [a, b]`, `started` = first timestamp, `session_id` = file stem.
  - `index_reads_only_the_new_tail`: `get`, append a line with a new `cwd`, `get` again → the new dir is present.
  - `garbled_or_empty_transcript_is_no_session`: garbage lines, a line without timestamp only → `None`.
  - `finds_tagged_caches_not_named_target`: `repo/target-limits/CACHEDIR.TAG` found; `repo/build/` without tag not; tag with `Signature: nope` not.
  - `does_not_descend`: a cache inside a cache, inside `.git`, inside `node_modules`, at depth 5, and behind a symlink are all absent.
  - `home_and_its_ancestors_are_not_searched`: `find_caches(home, home)` and `find_caches(home.parent(), home)` are empty.
  - `born_before_the_session_is_not_its`: cache born 1 s before `started` → not in the result; born after → `sessions == [id]`.
  - `shared_cache_lists_every_claiming_session`: two sessions with the same dir → both ids, sorted.
  - `no_birth_time_is_unclaimed`: `born` returns `None` → absent.
  - `main_checkout_is_told_from_a_linked_worktree`: `.git` directory → `true`; `.git` file → `false`; no `.git` up the tree → `false`.
  - `scratchpad_is_added`: `<tmp>/proj/<id>` exists → in `dirs`.
- [ ] **Step 2:** `cargo test -p agent-gc-core artifacts::` → fails to compile.
- [ ] **Step 3: Implement.** Transcript lines are JSON objects with optional string fields `cwd` and `timestamp` (RFC 3339); skip lines that do not parse. `DirsIndex` re-reads from offset 0 when the file shrank.
- [ ] **Step 4:** tests pass; fmt and clippy clean.
- [ ] **Step 5:** commit `feat(artifacts): which build caches a session made`.

### Task 2: The build-cache heap

**Files:**
- Create: `crates/core/src/gc/heaps/build_cache.rs`
- Modify: `crates/core/src/gc/heaps/mod.rs`, `crates/core/src/model.rs:88`, `crates/core/src/gc/graveyard.rs`, `crates/core/src/gc/collector.rs:157-170`, `crates/core/src/engine.rs:528` (`heaps()`), `crates/core/src/store.rs` (`Settings`), every `match` on `GarbageKind` the compiler reports

**Interfaces:**
- Consumes: Task 1.
- Produces:

```rust
// model.rs
GarbageKind::BuildCache
// graveyard.rs
pub const TTL_CACHE: Duration = Duration::from_secs(24 * 3600);
// Entry gains:  #[serde(default)] pub sessions: Vec<String>,
impl Graveyard { pub fn tag_sessions(&self, id: &str, sessions: &[String]) -> Result<()>; }
// store.rs, Settings gains:  #[serde(default)] pub build_cache_announced: bool,
// build_cache.rs
pub struct BuildCacheHeap {
    pub config_dirs: Vec<PathBuf>,   // Claude Code installations
    pub tmp_root: PathBuf,
    pub home: PathBuf,
    pub main_checkout: bool,         // which half of the caches this heap owns
    pub auto: bool,
    pub born: fn(&Path) -> Option<SystemTime>,
}
```

Behaviour the tests pin:
- Sessions = every transcript of every `config_dirs` entry (`claude::measure::transcripts`), through `with_scratchpad`. Live session ids = `top::sessions::read_sessions(config_dir, &snap.procs)`.
- One `Object` per `Artifact` with `main_checkout == self.main_checkout`: `kind: BuildCache`, `id` = path, `label` = `build cache · <path> · session <first 8 chars of each id, comma-separated>`, `anchors: [Anchor::Path(parent of the cache)]`, `last_touch: None`, `intrinsic: Live("session <id8> is running")` while any claiming session is live, else `Garbage`. `bytes` = `size_of` only when `Garbage`.
- `generation()` = `Young`; `policy()` = `Policy { auto: self.auto, ..Policy::new(Duration::ZERO) }`.
- `reclaim` = `quarantine_or_trash(obj, env, TTL_CACHE)`, then `tag_sessions` on the new entry with the claiming session ids (find the entry by `original == obj.id`).
- Engine registers two heaps: `main_checkout: false, auto: settings.build_cache_announced` and `main_checkout: true, auto: false`.
- `collector.rs` summary: `BuildCache` counts like other file kinds (no new counter).

- [ ] **Step 1: Write failing tests** in `build_cache::tests` using `gc::testkit` (`snap`, `garbage_of`, `store_and_trash`, `env`, `graveyard`) with a fake `born`:
  - `cache_of_an_ended_session_is_garbage`: transcript + cache born after start, no live session → one item, `auto == true`.
  - `cache_of_a_running_session_is_kept`: a session file for a live pid in `snap.procs` → no garbage.
  - `shared_cache_lives_until_the_last_session_ends`: two claimants, one live → kept.
  - `cache_from_before_the_session_is_never_listed`.
  - `a_shell_left_in_the_directory_keeps_the_cache`: `snap(vec![parent])` → no garbage (Review Focus 4).
  - `main_checkout_cache_is_listed_but_not_automatic`: heap with `main_checkout: true, auto: false` → item with `auto == false`; the other heap lists nothing for it.
  - `reclaim_quarantines_for_a_day_and_records_the_sessions`: after `Collector` runs, the graveyard entry has `kind == BuildCache`, `expires - at == 24h`, `sessions == [id]`, and the original path is gone.
- [ ] **Step 2:** `cargo test -p agent-gc-core build_cache::` fails.
- [ ] **Step 3:** implement; fix every non-exhaustive `match` (CLI labels use "build cache").
- [ ] **Step 4:** workspace tests, fmt, clippy pass.
- [ ] **Step 5:** commit `feat(gc): build caches die with the session that made them`.

### Task 3: A cache never evicts other quarantined files

**Files:**
- Modify: `crates/core/src/gc/graveyard.rs:387` (`expire`)

- [ ] **Step 1: Failing test** `over_the_cap_build_caches_go_first`: put an old `Worktree` entry (10 bytes) and a newer `BuildCache` entry (1000 bytes); `expire(now, false, Some(free))` with `free` such that the cap is 500 → only the cache entry is finished, the worktree entry remains. Second test `over_the_cap_without_caches_is_oldest_first_as_before`.
- [ ] **Step 2:** run, see it fail.
- [ ] **Step 3:** in `expire`, order entries so that, for the cap rule only, `BuildCache` entries come before others (oldest first within each group); `expires` and `disk_low` rules unchanged.
- [ ] **Step 4:** `cargo test -p agent-gc-core graveyard::` passes.
- [ ] **Step 5:** commit `fix(graveyard): build caches leave first when it is over its share`.

### Task 4: Put the cache back when the session returns

**Files:**
- Modify: `crates/core/src/engine.rs`, `crates/core/src/live/mod.rs:68` (`Host`), `crates/core/src/live/mod.rs:265` (poll branch)

**Interfaces:**
- Consumes: `Entry.sessions`, `Graveyard::restore`, `read_sessions`.
- Produces:

```rust
impl Engine {
    /// Restores quarantined build caches whose session is live again, or in
    /// whose directory (the cache's parent, or below) a live agent works.
    /// Returns the restored entries.
    pub fn restore_returned(&self) -> Vec<Entry>;
}
trait Host { fn returned(&self) {} }   // Engine: calls restore_returned
```

- An entry is skipped silently when its original path exists again (Review Focus 5).
- Each restore is journaled: `JournalEntry::new("restore-cache", original).bytes(..).label(..)`.
- `live::run` calls `host.returned()` once at start and on every `agent_poll` tick (10 s).

- [ ] **Step 1: Failing tests**
  - engine: `returning_session_gets_its_cache_back` (entry with `sessions: [id]`, live session file with that id → path restored, entry gone, journal has `restore-cache`);
  - engine: `an_agent_in_the_directory_gets_the_cache_back` (live session `cwd` = parent of the original);
  - engine: `a_rebuilt_cache_is_left_alone` (original exists → entry still in the graveyard, returns empty, no error);
  - engine: `other_kinds_are_never_auto_restored` (a `Worktree` entry stays);
  - live: `returned_is_called_on_the_poll` with the `Fake` host counting calls.
- [ ] **Step 2:** run, fail.
- [ ] **Step 3:** implement.
- [ ] **Step 4:** tests pass.
- [ ] **Step 5:** commit `feat(live): a returning session gets its build cache back`.

### Task 5: `DISK` in `top`

**Files:**
- Modify: `crates/core/src/top/snapshot.rs` (`SessionRow`, `Top`), `crates/cli/src/top/render.rs` (`Col`, header), `crates/cli/src/top/screen.rs` if sort keys are listed there

**Interfaces:**
- Consumes: `artifacts::{DirsIndex, with_scratchpad, attribute, birth_time}`.
- Produces: `SessionRow.disk: Option<u64>` (`None` = not measured yet, serialised as `null`); the snapshot's top-level value gains `disk_total: Option<u64>` (each cache once).

- `Top` keeps a `DirsIndex` and a size cache `HashMap<PathBuf, (u64, Instant)>`; sizes are measured on a background thread (pattern: `finish_counts` / the compaction counter at `snapshot.rs:255`), refreshed when older than 60 s. A snapshot only reads the cache.
- Row value = sum of cached sizes of artifacts the row's session claims; a shared cache counts in each claiming row.
- Render: column `DISK` right after `MEM`, formatted like `MEM` (`4.9G`), `…` while `None`, empty for Hermes rows; sortable through `<` `>`; header gains `disk 12G` after `mem`. The column is among the first dropped on a narrow terminal (same rule as `+10m`).

- [ ] **Step 1: Failing tests**
  - core: `disk_is_the_sessions_caches` (transcript with cwd, tagged cache of known size born after start; after the background measure finishes → `row.disk == Some(size)`), `disk_is_unknown_until_measured` (`None` on the first snapshot), `shared_cache_counts_once_in_the_total`.
  - cli render: `disk_column_is_shown` (`DISK` in the header row, `4.9G` in the session row, `…` when `None`), `header_sums_disk`.
- [ ] **Step 2:** run, fail.
- [ ] **Step 3:** implement.
- [ ] **Step 4:** tests pass; run `cargo run -p agent-gc -- top --json | head -c 600` and check `"disk"` is present.
- [ ] **Step 5:** commit `feat(top): DISK — what a session holds in build caches`.

### Task 6: Announcement and docs

**Files:**
- Modify: `crates/cli/src/main.rs`, `site/src/content/docs/features/cleaning.md`, `site/src/content/docs/features/top.md`

- While `settings.build_cache_announced` is false and `engine.garbage()` holds `BuildCache` items, any interactive command (`scan`, the TUI, `clean`, `auto on`) prints once, then sets the flag:

  `New: build caches (CACHEDIR.TAG) made by agent sessions that have ended are now quarantined for 24 hours, then deleted: <N> caches, <size> now. A cache comes back by itself when its session returns; agent-gc restore brings one back by hand. Caches in a repository's main checkout are only listed.`

  The daemon never sets the flag, so nothing is collected automatically before a person has seen the line.
- Docs: `cleaning.md` gets a "Build caches" section (what counts, before/after rule, 24 h, return, main checkout report-only, what is not covered: untagged caches, Codex and Hermes); `top.md` documents `DISK` and the header total.

- [ ] **Step 1: Failing test** in `main.rs` tests (or the module that holds the text): `announcement_is_shown_once` — a pure function `build_cache_announcement(items: &[GarbageItem], announced: bool) -> Option<String>` returns the text with count and size when not announced and items exist, `None` otherwise.
- [ ] **Step 2:** run, fail.
- [ ] **Step 3:** implement and wire in; write the docs.
- [ ] **Step 4:** workspace tests, fmt, clippy; `cargo run -p agent-gc -- scan` on this machine lists build caches with their sessions and prints the announcement once.
- [ ] **Step 5:** commit `feat(cli): announce build-cache collection; docs`.

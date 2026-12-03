# Session artifacts: build caches die with the session that made them

Date: 2026-12-03. Status: awaiting approval.

## Intent

Agents leave build caches behind. On the author's machine: ~56 GB in
directories tagged `CACHEDIR.TAG` (cargo `target/`, including ones with other
names such as `target-limits` and a shared `scratchpad/target`).

Agent GC must work with a session's artifacts **before and after**: what was
on disk before a session is not the session's; what the session created as a
by-product dies when the session ends. The question "will this be needed
again?" is answered by provenance (who made it, and is that session over),
not by guessing from the age of a directory.

## Goals

- One function, **session → its artifacts**, used in two places:
  - `agent-gc top` shows, live, how much disk each running session holds;
  - when a session ends, its by-product artifacts go to a short quarantine.
- A session that comes back (`--resume`, or any agent started in the same
  directory) gets its cache put back in place.
- Works retroactively: sessions that ended before this feature existed, or
  while the daemon was not running, are handled the same way.

## Non-goals

- Untagged caches (`node_modules`, `.next`, `.venv`). Phase 2; they need a
  "can be recreated" test (lock file) and a different cost of being wrong.
- Caches whose origin cannot be established (no transcript left, no birth
  time). They are left alone; no idle-time heuristics.
- Codex and Hermes sessions in the first version (see "Left to the builder").
- Learning thresholds from past mistakes. Provenance replaces thresholds.
- The language-server memory limit: a separate design, after this one.

## Anti-goals

- Taking a cache that existed before the session. Never.
- Taking anything that is the result of the work: commits, branches,
  worktrees with changes, files outside tagged cache directories.
- A build cache in quarantine pushing a quarantined worktree (which may hold
  `.env` or unpushed work) out of the graveyard.
- `top` and the collector disagreeing about what belongs to which session.

## Approaches

1. **Watch live.** The daemon notes an agent starting, remembers what its
   directory held, watches files while it works. Exact, but only while the
   daemon runs, and it loses a session that moves into a new worktree.
2. **Reconstruct from facts (chosen).** A session's start and every
   directory it worked in come from its transcript (each entry carries
   `cwd`); a cache in those directories whose birth time is after the session
   start is the session's. Independent of the daemon, works retroactively,
   and can be evaluated at any moment, so `top` uses it live.
3. **Claude Code hooks (SessionStart/SessionEnd).** Exact boundaries, but
   Claude Code only, and it means writing Agent GC into the agent's config.

Chosen by the user: 2. The existing `ExitWatcher` gives promptness at
session end without changing the source of truth.

## Design

### Attribution (decided with the user)

- **Session**: a Claude Code session, identified by its transcript. Start =
  the first timestamp in the transcript. Directories = the set of distinct
  `cwd` values in it (verified: one session here has three), plus the
  session's own scratchpad directory, whose path contains the session id.
  Running = a live agent process for it (`top`'s `LiveSession`); otherwise
  ended.
- **Artifact (by-product)**: a directory holding a valid `CACHEDIR.TAG`
  (the standard signature line), found under a session directory.
- **Belongs to the session** when its birth time is at or after the session
  start. Born earlier: it was there before, not the session's.
- **Shared cache**: several sessions may claim one cache. It is alive while
  any of them runs.
- **End** = the end of the agent session (user's decision): the cache is
  garbage once every session that claims it has ended.

### Collection

- A new heap, kind `BuildCache`, in the existing pipeline
  (enumerate → mark → plan → barrier → reclaim). Objects: caches claimed by
  at least one session. Anchors: `Anchor::Path` of the directory the cache
  sits in, so a live process working there (a person building by hand
  included) keeps it alive, as for worktrees.
- Young generation, so a pass follows a session's end within minutes; the
  daemon's exit watcher triggers a pass when an agent process exits.
- Reclaim = the existing quarantine (a rename on the same filesystem), with
  a new short lifetime `TTL_CACHE` = 24 hours. On another filesystem: the
  existing fallback (trash). With the disk low: the existing behaviour (free
  now instead of holding).
- The journal entry names the session(s) the cache belonged to.

### Coming back

- When an agent process appears whose working directory is the directory a
  quarantined cache came from (or below it), the daemon restores the cache
  at once and journals it.
- If a new cache already stands in its place (the build started first), the
  quarantined one is left to expire. Nothing is merged.
- `agent-gc restore` works for these entries as for any other.

### Graveyard cap

- When the graveyard is over its share of free space, `BuildCache` entries
  are finished first (oldest first), and only then other files. A cache
  never evicts a worktree.

### `top`

- A new column, `DISK`: bytes of the artifacts the session holds now, from
  the same attribution function. A shared cache counts in each session that
  claims it; the header total counts it once.
- Sizes are never walked on the render path: measured in the background,
  cached, refreshed at a slow cadence, `…` until the first measurement (the
  way compaction counts already work).
- `top --json` carries the same number.

### Consent and visibility

- Covered by the existing automatic-mode consent; the change is announced
  through the existing notice mechanism and documented in
  `features/cleaning.md` and `features/top.md`.
- `agent-gc scan` lists these caches with the session they belong to.

## Calls made by the author of this document (not agreed, check them)

1. **Main checkouts are report-only in the first version.** A cache in a
   repository's main checkout is shown (`top`, `scan`) and can be cleaned by
   hand, but is not collected automatically: the user is likely to build
   there by hand after the agent has gone. Linked worktrees and session
   scratchpads are collected automatically.
2. `TTL_CACHE` = 24 hours as the meaning of "short quarantine".
3. Only tagged caches in the first version (56 of ~64 GB measured).
4. No grace period after session end; the instant restore is the safety net.
5. Claude Code only in the first version.
6. First run collects caches of sessions that ended long ago (tens of GB on
   the author's machine); the notice says so before it happens.

## Left to the builder

- How deep to search a session directory for `CACHEDIR.TAG`, without
  descending into caches, `.git` or `node_modules`.
- Reading `cwd` sets from large transcripts cheaply (cache per transcript by
  size and mtime, read only the new tail); whether subagent transcripts add
  directories.
- Birth time: `Metadata::created()`; a filesystem without it makes the cache
  "origin unknown", which is never collected.
- How the daemon notices a returning agent fast enough to restore before a
  build starts; the residual race (the build wins) is accepted.
- An agent-neutral shape for "sessions and their directories" so Codex and
  Hermes can be added; verify whether their session records carry `cwd`.
- Tests: the collector over a fake session + cache (born before / after,
  shared, live cwd, return, cap order), and a `top` render test for `DISK`.

## Amendments after the whole-branch review (2026-12-04)

- **Automatic only in agents' own places.** A positive test replaces "not a
  main checkout": automatic collection needs a linked git worktree (`.git`
  file pointing into `worktrees/`) or the session's temp directory. A
  submodule or a directory outside any repository is report-only.
- **Upper bound on attribution.** A session that has ended owns only what
  was born between its first line and five minutes after its last; a session
  that runs (or may run) still owns what is made now.
- **Liveness fails closed.** A Claude Code process that no readable session
  file accounts for makes every session's caches "unknown", which is kept.
- **In use = someone in the cache's checkout**, not only in the directory it
  sits in (a nested `app/src-tauri/target` is kept by a shell at the
  worktree root).
- A virtual environment (`pyvenv.cfg`) is never a cache, tagged or not.
- The announcement counts only when printed to a terminal.
- Automatic restore never recreates a directory that is gone.
- Sizes are allocated blocks with hard links counted once; the graveyard's
  share of free space is counted from them. When caches exceed that share,
  the oldest are deleted before 24 hours: the notice and the docs say so.

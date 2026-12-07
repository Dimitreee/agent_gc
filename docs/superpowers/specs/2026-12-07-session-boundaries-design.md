# Cleaning before and after every Claude Code session, by itself

Date: 2026-12-07. Status: awaiting approval. Questions 1–2 below answered by the owner on 2026-12-07.

## Intent

`agent-gc run` gives the guarantee for one run, but only for an agent
started through it. The owner wants the same for every session, however it
was started (terminal, IDE, desktop app), with nothing asked of the agent:
in the owner's words, the agent does "almost nothing, only the garbage
before and after has to be cleaned up".

This is stage 2 of the strategy (2026-12-05, "the guarantee all the time"),
reached through the agent's own hooks instead of a wrapper.

## Goals

- Every Claude Code session on the machine gets the same "after" as
  `agent-gc run`: processes it left are ended, its temp files are deleted,
  new worktrees with no work in them go to quarantine, by the same rules.
- "Before": when a session starts, what earlier sessions left and nobody
  cleaned (the machine slept, Agent GC was not running) is cleaned then.
- The agent sees nothing, is told nothing, and is never slowed down.
- What was found and done is in the journal (`agent-gc log`), per session.

## Non-goals

- Telling the agent anything (the earlier "told before it starts" stage
  stays separate and later).
- Codex and Hermes. Claude Code only in this version.
- Context, tokens, compaction.
- A failing exit status or CI verdict: that remains `agent-gc run`'s job.

## Anti-goals

- Ending what the user started on purpose and wanted to keep.
- Ending anything while the Claude Code process that owns it is alive
  (its MCP servers, background tasks, a `/clear`ed session's processes).
- Taking over anything Claude Code does: no `WorktreeCreate` or
  `WorktreeRemove` hooks, since those replace Claude Code's own worktree
  handling instead of observing it.
- A slower session start: the hook returns at once, the work is elsewhere.
- Touching a session started through `agent-gc run`: the wrapper owns it.
- Removing the result of the work: commits, branches, files in the project,
  worktrees holding work that exists nowhere else.

## Approaches

1. **Hooks in the agent's settings, the background service as backstop
   (chosen by the owner).** A `SessionStart` hook records the session and
   marks its commands; the end is the exit of the Claude Code process.
   Covers every way of starting a session; Claude Code only.
2. **A shell shim** that sends `claude` through `agent-gc run`. Exact, any
   agent, but sessions started from an IDE or the desktop app go around it,
   and it edits the user's shell files.
3. **The background service alone**, noticing sessions by their processes.
   Nothing installed into the agent, but "before" is recorded late and
   processes that detach early are not attributable.

## Facts this rests on (Claude Code hooks reference, read 2026-12-07)

- `SessionStart` input: `session_id`, `transcript_path`, `cwd`, `source`
  (`startup`, `resume`, `clear`, `compact`, `fork`). No pid of Claude Code.
- `CLAUDE_ENV_FILE` (SessionStart only among the events used here):
  `export` lines written there run before every Bash tool command. Whether
  MCP servers or other children get them is not documented.
- `SessionEnd` also fires on `/clear` and `/resume` (the process goes on),
  shares a 1.5 s budget, and is not documented to run on kill or crash.
  So the end of a session is not the end of the work.
- `WorktreeCreate`/`WorktreeRemove` replace the default behaviour.
- Hooks may start a fully detached process that outlives Claude Code.

## Design

### The boundary

- **The unit is a Claude Code process, not a session id.** One process may
  hold several sessions in a row (`/clear`, `/resume`, `compact`); its work
  ends when the process exits. Called a *watch* below.
- **Start**: the first `SessionStart` from a Claude Code process. Later
  `SessionStart`s from the same process add their session ids to the same
  watch and change nothing else.
- **End**: the exit of that process, noticed by kqueue/pidfd as the live
  service does now (`live/exits.rs`). Kill and crash end it the same way.
- **Between sessions of a living process (owner's decision)**: a Claude
  Code process may live for days (desktop app, IDE, a long tmux session).
  On `SessionEnd` (`/clear`, `/resume`, exit) the watch does a partial
  cleanup of what has certainly come loose from that session: processes
  carrying the session's marker that are no longer descendants of the
  Claude Code process, and that session's temp directory. Everything else
  waits for the process to exit. This needs a `SessionEnd` hook that only
  records the event and returns (well inside the 1.5 s budget); the work is
  done by the worker or the service. Each `SessionStart` gets its own
  marker value and temp directory (`w-<watch>-<n>`), so a session's things
  are told apart from the next one's in the same process.
- **Finding the process**: the hook walks up its ancestors to the first
  Claude Code process (the same recognition `top` and `heap --self`-style
  lookups use). No such ancestor: the hook does nothing.
- **Already inside `agent-gc run`** (`AGENT_GC_RUN` set in the hook's
  environment): the hook does nothing.

### `SessionStart` hook: `agent-gc hook session-start`

Must return within ~100 ms and never fail the session (exit 0, no output,
errors only to the journal). It:

1. Reads the input, finds the Claude Code process (pid + start time).
2. If no watch exists for that process: creates `<state>/watches/<id>/`
   with the before record, the same as `run`'s: the process table, the
   project's worktree list, tagged build caches under the project (project
   = git repository containing `cwd`; without one, those checks are
   skipped and reported as not checked).
3. Writes to `CLAUDE_ENV_FILE`: `export AGENT_GC_RUN=w-<id>` and
   `export TMPDIR=<state>/watches/<id>/tmp`, so every Bash command, and what
   it starts, carries the marker and writes temp files where the watch
   holds them. Existing `AGENT_GC_RUN` (from an outer `run`) is never
   overwritten — the hook already stopped in that case.
4. Makes sure someone will act at the end: if the background service
   (`auto`) is running, it hands the watch to it (a file in the watch
   directory is enough; the service picks up new watches); otherwise it
   starts one detached `agent-gc watch <id>` worker (setsid, no terminal,
   stdio to /dev/null), at most one per watch, guarded by the same owner
   file `run` uses.
5. "Before": the worker (or service) also finishes any watch whose process
   is gone and that was never acted on (machine slept, worker killed).
   That is the "before" cleanup: leftovers of earlier sessions, found by
   their own record, never by guessing.

### While the process lives

- The worker samples the Claude Code process's descendants every few
  seconds (pid + start time, cheap: one process-table read) and adds new
  ones to the watch. This catches processes that later detach and lose
  their parent, including MCP servers and anything not started through
  Bash, which the marker may not reach.
- Nothing is ended while the process lives.

### What the user started on purpose (owner's decision)

In interactive use, a user may want something to outlive the session. Not
ended, only reported (`outcome: kept`, with the reason):

- processes started from a `!` command the user typed (recognised by the
  Bash command being the user's, as Claude Code marks it in the
  transcript, or by an ancestor chain that does not pass through a tool
  call — the builder picks the reliable one after an experiment);
- terminal multiplexers and what runs inside them (`tmux`, `screen`
  servers and their panes) and GUI applications (`code`, `open`, apps under
  `/Applications`);
- any process whose environment carries `AGENT_GC_KEEP=1`, the documented
  way to keep something on purpose (where the environment can be read;
  on macOS, by the same limits as the marker).

A server the agent started on its own initiative is still ended.

### At the end

When the Claude Code process exits, after a short grace (the live
service's existing grace for helpers to be re-parented), the worker does
`run`'s steps 4 to 6 with this watch as the run:

- processes: still alive, and either recorded as a descendant (pid and
  start time match) or carrying the watch's marker, and not kept by the
  rules above → ended (`SIGTERM`, then `SIGKILL` after five seconds). On macOS, the marker limits already found
  for `run` apply: system programs are found by place and reported.
- the watch's `tmp/` → deleted.
- worktrees of the project that were not in the before record **and**
  that a recorded descendant of the watch worked in (its current directory
  was inside the worktree when sampled) → `run`'s worktree rules, in the
  same order (locked, unique work, a live process that is not the watch's,
  another run or live watch in the same repository, …). A new worktree
  with no such evidence is not the watch's: a person or another tool may
  have made it in another terminal during a long session.
- tagged build caches → as in `run`.
- Claude Code's own per-session temp directory and state (transcripts,
  file history) are not this feature's: the existing collector keeps them.

Mode is always `clean`. Results go to the journal in its existing format:
one entry per action (`end`, `quarantine-worktree`, …) with the watch id
and session ids in the entry, so `agent-gc log processes` and `log files`
show them without change, plus one summary entry per watch (`run`'s
verdict and the checked / not checked lists).

### Concurrent sessions

Two Claude Code processes in one repository are two watches.

- "Another run or live watch" counts **only in the same repository**.
  (`run`'s `another_run_in_progress` today looks at the whole base on the
  machine; the shared code narrows it to the repository for watches.)
- A worktree left because another watch in the repository was alive is
  recorded as a **deferred decision** in the repository's state; the last
  watch in that repository to end decides every deferred worktree by the
  same rules. Without this, a worktree made by watch A while B was alive
  would be in nobody's "new" set once A ends.
- A process is ended only by the watch that recorded it or whose marker it
  carries.

### With the background service

The service already remembers agents' helper processes and ends orphaned
ones after an agent exits (`procs::update_registry`, the orphan heap). A
process recorded by a live or unfinished watch belongs to the watch: the
orphan heap skips it. Only one of them acts, so the journal does not count
twice and the session's summary is complete. The watch reuses the
service's exit watcher when it runs inside the service.

### Switching it on

- `agent-gc hooks on [--yes] | off | status`, per Claude Code install,
  with the consent prompt and backup-and-restore of settings that `sched`
  uses (`hooks_install.rs`, owner records). Two hooks, no matcher:
  `SessionStart` and `SessionEnd`.
- `status`: installs with the hook, live watches (process, project, age),
  and the last few ended watches with what was done.
- `off` removes the hook; live watches still finish.

### Reuse

The "find what is left / act / report" half of `run` becomes a library
function taking a before record, a boundary (recorded descendants + a
marker), and a place for temp files; `run` and the watch both call it.

## Calls made by the author of this document (not agreed, check them)

1. **The full end is the process exit**; `SessionEnd` only triggers the
   partial cleanup decided by the owner.
2. **`TMPDIR` is redirected** through `CLAUDE_ENV_FILE` for Bash commands,
   so their temp files are exactly attributable, as in `run`.
3. **Removal without asking**, like `run`: the consent is `hooks on`.
4. **A separate switch `agent-gc hooks`**, not folded into `auto on`, since
   it edits the agent's settings and `auto on` today does not.
5. **A detached worker per watch when the service is off**, so the
   feature works without `auto`; with `auto` running, the service does it.
6. Claude Code only; Codex and Hermes later if they have equivalent hooks.
7. **The watch owns what it recorded**; the orphan heap of `auto` skips it.
8. **Journal: one entry per action plus a summary**, in the existing format.
9. **A new worktree is the watch's only with evidence** (a recorded
   descendant worked in it); "another live watch" means the same
   repository; deferred worktrees are decided by the last watch to end.

Decided by the owner on 2026-12-07:

- Partial cleanup at `SessionEnd` for what has certainly come loose; the
  rest at process exit.
- What the user started on purpose (`!` commands, multiplexers, GUI
  apps, `AGENT_GC_KEEP=1`) is kept and reported, not ended.

## Left to the builder

- The exact shape of the watch directory and its cleanup after the journal
  entry is written; the sampling interval and its cost on a busy host.
- How the service discovers new watches (watching `<state>/watches/`, or
  the hook nudging it).
- Recognising the Claude Code ancestor reliably (node process with
  Claude Code's entry point, or the native binary), shared with `top`.
- **To verify before building**, each with a small experiment:
  - that the hook's ancestor chain always contains the Claude Code process
    (interactive, `-p`, IDE, inside tmux);
  - that `CLAUDE_ENV_FILE` exports reach Bash commands, background tasks
    (`run_in_background`) and their children, and whether MCP servers get
    them;
  - that redirecting `TMPDIR` for Bash commands does not break Claude
    Code's own background-task output files;
  - that a detached worker started from `SessionStart` survives the end of
    the session in interactive mode and with `-p`;
  - how a `!` command the user typed can be told from an agent's Bash call
    (transcript, process chain, or environment);
  - whether the desktop app and the IDE extension run one Claude Code
    process per session or one host for many;
  - what Claude Code ends by itself at exit (MCP servers, background
    tasks) on normal exit and on SIGTERM, so the report does not count
    Claude Code's own shutdown as leftovers.
- Tests: two sessions in one process (`/clear`) are one watch; a session
  inside `run` is ignored; descendants that detach are ended after exit;
  nothing is ended while the process lives; an unfinished watch is finished
  at the next start; two concurrent watches in one repository.

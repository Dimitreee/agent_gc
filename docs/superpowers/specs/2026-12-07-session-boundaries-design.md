# Cleaning before and after every Claude Code session, by itself

Date: 2026-12-07. Status: approved by the owner on 2026-12-07.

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
  environment to a run's marker, or to one nested in a watch's,
  `w-<id>/<n>/<run>`): the hook does nothing. The same when it is the
  found process's own watch marker.
- **Inside a watched session** (review round 2, I1): a Claude Code started
  from a watched session (in a kept `!tmux`, a terminal or editor the
  session opened) inherits that session's marker `w-<other>/<n>`. It gets
  its own watch, and its `CLAUDE_ENV_FILE` exports its own marker and
  `TMPDIR`, replacing the inherited ones for its Bash commands.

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
   holds them. Existing `AGENT_GC_RUN` from an outer `run` is never
   overwritten — the hook already stopped in that case; one from another
   Claude Code's watch is.
4. Makes sure someone will act at the end: the hook always starts one
   detached `agent-gc watch <id>` worker (setsid, no terminal, stdio to
   /dev/null), at most one per watch, guarded by the same owner file `run`
   uses. `auto` is only the backstop that finishes watches whose worker and
   Claude Code are both gone.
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
  (`run`'s `another_run_in_progress` looks at the whole base on the
  machine; watches use `another_run_in_project`, below.)
- A worktree left because another watch in the repository was alive is
  recorded as a **deferred decision** in the repository's state; the last
  watch in that repository to end decides every deferred worktree by the
  same rules. Without this, a worktree made by watch A while B was alive
  would be in nobody's "new" set once A ends.
- A process is ended only by the watch that recorded it or whose marker it
  carries.
- Never while another Claude Code owns it (review round 2, I1): a
  `partial` or finish leaves any other live Claude Code process, everything
  below one, and what another watch whose Claude Code lives has recorded,
  even when they carry this watch's marker (a Claude Code started inside
  the session, and what it starts outside Bash, inherit it). They count as
  strangers for worktrees, and a session temp dir one of them carries as
  `TMPDIR` is left.
- `run` records its repository in its run directory (`project`, empty for
  none). A watch counts a live run only when it records the same
  repository, none (it may work anywhere), or nothing (an older version).
  `run` itself still counts every other run on the machine.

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

## Measured before building (2026-12-07)

Claude Code 2.1.332 (native binary, Homebrew cask) on macOS 15 (Darwin
24.4), model haiku. Scripts, logging settings and the stdio MCP probe are in
`docs/superpowers/experiments/2026-12-07-session-hooks/`. Runs: two `-p`
sessions (one ended by `SIGTERM` from `timeout`), one interactive session
driven inside GNU `screen` (tmux is not installed on this machine) with
`/clear`, `/resume`, `!` commands and `/exit`. The interactive session was
started with a clean environment (`env -i`), so nothing was inherited from
the outer Claude Code.

1. **Claude Code is the hook's parent.** In `-p` and interactive (inside
   `screen`), the hook's direct parent was the `claude` process, for
   `SessionStart` and `SessionEnd` alike (pid, start time and command line
   logged). It is recognised by `is_agent` (argv0 `claude`, `ps` comm
   `claude`), not Codex. Better still, Claude Code puts `CLAUDE_PID=<its
   pid>` into the hook's environment and into every Bash command's.
   Caveat: MCP servers inherit Claude Code's own environment, so a nested
   Claude Code's MCP server carried the *outer* session's `CLAUDE_PID`;
   hooks got the right one. Also seen: other tools on this machine start
   `claude` processes themselves (a memory plugin's worker runs
   `claude --output-format stream-json …`); they load the user's hooks too.
   *Changes Task 5:* `claude_ancestor` uses `CLAUDE_PID` when that pid is
   among the hook's ancestors and `is_agent`, else the walk; test for a
   stale `CLAUDE_PID` that is not an ancestor (nested launch). Nothing else.
2. **`CLAUDE_ENV_FILE` reaches every Bash command, not MCP servers.**
   Exports reached foreground commands, `run_in_background` tasks, a
   `nohup … &` child, and `!` commands the user typed. Claude Code inlines
   the file's lines into the wrapper's argv (`/bin/zsh -c "source
   <snapshot> && export AGENT_GC_PROBE=1 … && eval '<cmd>'"`), so the
   wrapper shows them in `ps` even where the environment is hidden. The
   stdio MCP server did not get them (it starts with the session, before
   the hook's exports apply). The file is
   `<config dir>/session-env/<session_id>/sessionstart-hook-<n>.sh`, one per
   session id; it stays on disk after exit. Bash commands also carry
   `CLAUDE_CODE_SESSION_ID` and `CLAUDE_PID` natively. *Changes:* none to
   the design (MCP servers are caught by descendant sampling, Task 6, as
   planned). Task 3 may treat `CLAUDE_PID=<watch's pid>` as a second marker
   where the environment is readable (same macOS limits as the marker).
3. **Redirecting `TMPDIR` is safe but not complete.** With
   `export TMPDIR=<dir>` the agent still read its background task's output
   (Claude Code keeps it under its own `/private/tmp/claude-<uid>/…/tasks/`),
   in `-p` and interactive. But macOS `/usr/bin/mktemp` ignores `TMPDIR`
   (writes to `/var/folders/…/T/`); Python's `tempfile` honours it.
   *Changes Task 6/9:* none to the code; the docs and the "not checked"
   list say temp files made by programs that ignore `TMPDIR` (macOS
   `mktemp`) are not attributed.
4. **A `!` command cannot be told from an agent's Bash call by process or
   environment.** Both run as `claude → /bin/zsh -c "source <snapshot> …
   eval '<cmd>'" → cmd`, and the two environment dumps were byte-identical
   (same exports, `CLAUDE_CODE_SESSION_ID`, `CLAUDE_PID`). `!sleep 300 &`
   and the agent's `sh -c '…; exec sleep 301' &` were both re-parented to
   pid 1 within a second, with the wrapper gone. The only signal is the
   transcript: a `!` command is a `type: "user"` entry whose content is the
   string `<bash-input>CMD</bash-input>`; an agent call is a
   `type: "assistant"` `tool_use` named `Bash` with `input.command`. Tying
   a process to one of them means matching command text: the wrapper's
   `eval '<cmd>'` (alive only while the command runs, usually missed by a
   5 s sampler) or the leaf's command line (need not equal what was typed).
   **No reliable per-process signal; owner decision needed** for the keep
   rule "a command the user typed". Options: (a) drop that reason and
   document `!AGENT_GC_KEEP=1 cmd &` (readable only where the environment
   is: not for macOS system binaries); (b) keep a leftover whose command
   line equals, or is the tail of, a `<bash-input>` of its session (text
   match, can keep an agent's identical command or miss a typed one);
   (c) keep every leftover of an interactive session whose transcript has
   any `<bash-input>` with `&`. *Changes Task 3* (the reason and its test)
   and Task 6 (finish reads the transcript if (b) or (c)).
5. **A detached worker started from `SessionStart` survives.** A
   `nohup perl -e 'POSIX::setsid(); exec sleep 600'` started by the hook
   (stdio to `/dev/null`, hook returned at once) survived `-p` completion,
   `-p` killed by `SIGTERM`, `/clear`, `/resume` and interactive `/exit`.
   macOS has no `setsid(1)`; Rust's `pre_exec(setsid)` is equivalent.
   *Changes:* none.
6. **`/clear` and `/resume` stay in one process.** `/clear`: `SessionEnd`
   (`reason: "clear"`) then `SessionStart` (`source: "clear"`, new
   session id), same Claude Code pid, same second. `/resume`: `SessionEnd`
   (`reason: "resume"`) then `SessionStart` (`source: "resume"`) carrying
   the **earlier** session id again. Background tasks and the MCP server
   lived on through both. Other `SessionEnd` reasons seen: `other` (`-p`
   finished, and `-p` killed by `SIGTERM`), `prompt_input_exit`
   (interactive `/exit`). *Changes Task 4:* `add_session` with a known
   session id keeps its number **and re-opens it** (`ended = false`); test
   `resumed_session_is_open_again`. Not measured: whether Bash commands
   after `/clear` get the new session's env file only (both files held the
   same values) — Task 10 checks it with distinct markers.
7. **What Claude Code ends itself.** On `-p` completion and interactive
   `/exit` ("Exit and stop tasks"): its MCP server and its
   `run_in_background` tasks (with their wrapper shell) are ended;
   processes started with `&`/`nohup` from Bash or `!`, and the hook's
   detached process, survive. On `SIGTERM` (`-p`): the same, and the
   `SessionEnd` hook still ran. `-p` does not exit while a
   `run_in_background` task runs: it printed its answer and waited.
   Interactive `/exit` with a background task running asks: "Exit and stop
   tasks / Move to background and exit / Stay"; "Move to background" was
   not measured (the process may outlive the terminal; still one process,
   so the boundary holds). Interactive `SIGTERM` and `SIGKILL` not measured
   (kill/crash leave background tasks to the watch, which the design
   already covers). *Changes Task 6:* MCP servers and background tasks
   gone within the 2 s grace are Claude Code's own shutdown and are not
   reported as leftovers; nothing else.
8. **Desktop app and IDE: not measured.** The desktop app (Claude.app) is
   installed and ships its own Claude Code binary at
   `~/Library/Application Support/Claude/claude-code/<ver>/claude.app/Contents/MacOS/claude`
   (argv0 basename `claude`, so `is_agent` matches), but it was not
   running and starting sessions needs the GUI. No Claude Code extension in
   VS Code or Cursor. Whether one process serves one session or many
   stays open; Task 10 or a later check covers it. *Changes:* none now.

## End to end on real Claude Code (2026-12-07, 2.1.332, macOS)

Hooks in the test project's `.claude/settings.json`, agent-gc data in a temporary
folder, Haiku, an interactive session driven through a pty.

| What the session did | After exit (≤ 3 s) |
|---|---|
| agent: `python3 -m http.server 8765 &` | ended |
| agent: `git worktree add ../wt`, then a server started inside it | server ended, worktree in quarantine |
| user: `!python3 -m http.server 8766 &` | kept, "a command you typed" |
| agent: write to `$TMPDIR` | session temp dir removed; left while a kept process lives in it |
| `/clear` mid-way | the next session gets `AGENT_GC_RUN=…/2` and its own `TMPDIR` |

Found and fixed during the run:
- A server started with `&` leaves Claude Code's tree before the 5 s sample, so it
  is never recorded. Its cwd now counts as evidence for a worktree when it still
  carries the session's marker at exit.

Learned:
- Claude Code does not save the transcript of a session started from another
  session's shell (`CLAUDE_CODE_CHILD_SESSION`). The `!` rule then has nothing to
  read, and the report says so.
- A worktree made with `git worktree add` from the project root, with nothing ever
  running inside it, is not taken (rule 9). The journal does not mention it.

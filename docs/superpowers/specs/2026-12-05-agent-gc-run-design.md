# `agent-gc run`: the guarantee for one run

Date: 2026-12-05. Status: approved by the owner on 2026-12-05.
Stage 1 of `2026-12-05-strategy-design.md`.

## Intent

A team that runs an agent with nobody watching adds one word in front of
the agent's command:

    agent-gc run -- claude -p "fix the failing test"

and gets, for that run, a statement of what the agent left behind, the
leftovers removed, and an exit status a job can act on. The same command
works on a laptop, as a linter does.

Why: an agent that finishes successfully and a place that is clean
afterwards are two different facts, and today nobody checks the second.
Measured on 2026-12-05: `claude -p` exited with status 0 after 16 seconds
and both processes it had detached were still running.

## Goals

- Everything the run started that is still alive after it is found,
  ended and reported, for any agent, without reading transcripts.
- Temporary files of the run are held in one directory the wrapper owns
  and removed with it.
- The report never says "clean" about a place it did not look at.
- Nothing is added to what the agent prints on standard output, so
  `agent-gc run -- claude -p … | jq` keeps working.

## Non-goals

- Files the run wrote to an arbitrary place outside the project
  (`~/Downloads`, another repository). Not looked at; the report says so.
- Shared stores (Docker, uv, pnpm, npx). Not looked at; the report says so.
- Stopping the agent from doing something. This is not a sandbox.
- Sessions not started through the wrapper. That is stage 2.
- Sending the report anywhere. That is stage 4.

## Anti-goals

- Removing the result of the work: commits, branches, tracked or untracked
  files in the project's working tree, a worktree with work in it that
  exists nowhere else.
- A run that fails because of something that was there before it started.
- Ending a process that only looks like the run's. A process is ended only
  when it is a descendant of the wrapper (Linux) or carries the run's
  marker.

## Approaches

What counts as "left":

- **A. Processes only.** Exact and quick, but a guarantee of cleanliness
  that ignores files is half a guarantee.
- **B. Processes, and files in places the wrapper holds itself (chosen by
  the owner on 2026-12-05).** Exact where the wrapper owns the place; a
  before/after comparison for a short list of known places; an honest
  "not checked" for the rest.
- **C. Everything the run wrote anywhere**, by watching the file system in
  the kernel. The only complete answer for files; heavy, different per
  system, needs rights CI usually does not give. Later, if asked for.

## How a run goes

1. **Prepare.**
   - Make a run id (short, unique on the host) and a run directory
     `<state dir>/runs/<id>/` holding `tmp/` and `agent-tmp/`.
   - Record the before state: the process table (pid and start time), the
     project's worktree list, the tagged build caches under the project.
   - The project is the git repository that contains the current
     directory. Without one there is no project: the worktree and cache
     checks are skipped and listed as not checked, and only the run
     directory is a place for attributing a process by where it works
     (the current directory could be the home folder, where strangers
     work too).
2. **Start the command** as a child, with standard input, output and error
   passed through untouched, and with these added to its environment:
   - `AGENT_GC_RUN=<id>`: the marker every descendant inherits.
   - `TMPDIR=<run dir>/tmp`.
   - `CLAUDE_CODE_TMPDIR=<run dir>/agent-tmp`: Claude Code keeps its
     per-session temp directory there instead of its usual root.
   - On Linux the wrapper first declares itself the reaper of its orphaned
     descendants (`PR_SET_CHILD_SUBREAPER`): a process that detaches is
     re-parented to the wrapper instead of to pid 1, so after the run every
     descendant of the wrapper is the run's. No rights are needed. A
     process that was already a child of the wrapper's process before the
     run (in the snapshot taken before the start: `service & exec agent-gc
     run …`) is not the run's, and the walk does not descend through it.
     When the wrapper's process had such children, a new direct child of
     the wrapper that does not carry the run's marker may be an orphan of
     one of them: it is reported as left (`attributed_by: "descent"`,
     reason `may belong to a process that ran before the run started`),
     never ended, and the walk does not descend through it.
   - When the wrapper is pid 1 (a container's first process), every orphan
     of the container is its descendant: it uses the marker boundary
     (environments are readable on Linux) and still reaps the orphans it
     adopts while it waits and before each look.
3. **Wait.** `SIGINT`, `SIGTERM` and `SIGHUP` received by the wrapper are
   passed to the child; the wrapper then waits for it and still does steps
   4 to 6. With `--timeout <duration>` the wrapper sends `SIGTERM` itself
   when the time is up, and `SIGKILL` ten seconds later.
4. **Find what is left**, after the child has exited:
   - processes: on Linux every descendant of the wrapper; elsewhere every
     process carrying the marker; for each, the ports it listens on;
   - the run directory: what is in `tmp/` and `agent-tmp/`, with sizes;
   - worktrees of the project that were not there before;
   - tagged build caches under the project that were not there before.
5. **Act**, according to the mode (below).
6. **Report and exit.**

## What is found, and what happens to it

| Found | Whose it is | In `clean` and `strict` |
|---|---|---|
| Descendant of the wrapper (Linux), or process carrying the marker | the run's, exactly | `SIGTERM`, then `SIGKILL` after five seconds |
| Run directory (`tmp/`, `agent-tmp/`) | the run's, exactly | deleted outright, after the processes are gone |
| New worktree, no work in it that exists nowhere else | the run's (it was not there before) | removed by the existing worktree rules, into quarantine |
| New worktree with uncommitted or unpushed work | the run's, and a result | left |
| New tagged build cache in a worktree the run made | the run's | goes with its worktree |
| New tagged build cache in the main checkout | the run's, but the project may want it | listed; not removed, not counted as left |

A new worktree is decided by these rules, in this order: locked, left;
holding work that exists nowhere else, left; a live process that is not
the run's working in it, left; another run in progress in the same base
(a run directory whose owner is a live process other than this wrapper,
and not the directory of a run this one runs inside: the ids before the
last `/` of its marker), left, since it may be that run's: it counts for
the verdict and for `strict`, without an error; `report` mode, left; on
another file system than the quarantine, left without an error; any
other failed move, left with the error; otherwise moved into quarantine.
Each left worktree says why in its `reason`. An `owner` file is read only
when it is a regular file of at most 64 bytes; anything else is no
readable owner.

Where the boundary is the marker (not on Linux): a new process that
started during the run, belongs to the same user, and whose environment
cannot be read is not ended. If its working directory is
inside the project or the run directory it is reported as left (attributed
by place); otherwise it is counted under "could not be attributed".

That count is information only: it does not make the verdict `unknown` and
never fails a run. Found while building (2026-12-05): macOS hides the
environment of every system program, so on a working machine strangers
start during nearly every run, and counting them as unknown would fail
runs because of things that are not theirs. For the same reason, on macOS
what an agent starts through the system shell (`/bin/zsh`, `/bin/sleep`)
is found by place and reported, not ended; programs outside the system
folders (node, python, anything installed by the user) carry the marker
and are ended. Linux has neither limit.

`unknown` is for real failures to look: the first one is a project whose
worktree list could not be read.

## Modes

One setting, `mode`:

- **`clean`** (default): remove what is the run's, report, exit with the
  agent's status. The run fails only when something could not be removed.
- **`strict`**: as `clean`, and the run fails when the agent left
  anything at all, removed or not. The linter behaviour.
- **`report`**: change nothing, report, exit with the agent's status. The
  run directory is kept and its path printed when the agent left files in
  it or a process is reported as left; otherwise the empty directory is
  removed.

A second setting, `unknown`, says what happens when something could not be
inspected or attributed: `fail` or `warn`. Default: `fail` when the `CI`
environment variable is set, `warn` otherwise.

Both come from the command line (`--mode`, `--unknown`) or from a `[run]`
table in the repository's `.agent-gc.toml`; the command line wins.

## Exit status

| Situation | Status |
|---|---|
| Place is clean by the mode's rule | the agent's own |
| The agent exited non-zero | the agent's own, whatever was left |
| The agent was ended by a signal | 128 + the signal's number |
| Agent exited 0; something was left (`strict`), or could not be removed | 90 |
| Agent exited 0; something unknown, and `unknown = fail` | 91 |
| `--timeout` reached | 124 |
| The command could not be run / was not found | 126 / 127 |

## Report

Text goes to standard error, after the agent's own output. A clean run
prints the verdict line and what was and was not checked (and, under the
marker boundary, the marker's limit): the tool does not say clean about a
place without saying what it did not look at. `--quiet` prints nothing
for a clean run.

    agent-gc run 7f3a: left 2 processes, 1 directory — removed
      process  48211  python3 -m http.server 8000   listening on :8000   ended
      process  48230  node watch.js                                     ended
      temp     412 MB in 3 entries (node-compile-cache, …)              deleted
    checked: processes (by marker), temp files, worktrees, build caches
    not checked: files outside the project, shared stores (Docker, uv, npm)
    could not be attributed: 0 processes

JSON goes to the file named by `--report <path>`:

    {
      "schema": 1,
      "run": "7f3a",
      "command": ["claude", "-p", "…"],
      "started": "2026-12-05T18:20:01Z",
      "seconds": 16.2,
      "agent_status": 0,
      "status": 0,
      "mode": "clean",
      "boundary": "marker",
      "verdict": "cleaned",
      "items": [
        {"kind": "process", "pid": 48211, "command": "python3 -m http.server 8000",
         "ports": [8000], "attributed_by": "marker", "outcome": "removed"},
        {"kind": "temp", "path": "…/runs/7f3a/tmp", "bytes": 431000000,
         "entries": 3, "outcome": "removed"}
      ],
      "checked": ["processes", "temp", "worktrees", "caches"],
      "not_checked": ["files outside the project", "shared stores"],
      "unattributed_processes": 0
    }

- `boundary`: `descendants` (Linux) or `marker`.
- `verdict`: `clean` (nothing found), `cleaned` (found and removed),
  `left` (something stayed), `unknown`.
- `outcome` of an item: `removed`, `left`, `kept` (listed, does not count).
- `reason` of an item: why it was left or kept, when the outcome alone does
  not say (a worktree's rule above); left out when there is none.
- `kind`: `process`, `temp`, `worktree`, `cache`.

## Measured before this design (2026-12-05, Claude Code 2.1.332, macOS)

- A normal headless exit (status 0, 16 s) left both detached processes
  alive; both, started through `nohup` and through `setsid`, carried the
  wrapper's marker. In the same 16 seconds 23 unrelated processes appeared
  on the machine, so a before/after comparison alone attributes nothing.
- With `TMPDIR` and `CLAUDE_CODE_TMPDIR` set by the wrapper, the session's
  temp directory and a Node compile cache landed in the directories given;
  nothing new appeared under Claude Code's usual temp root.
- macOS shows no environment for system binaries (`/bin/sleep`): the
  marker cannot be read from them. Hence the "attributed by place" and
  "could not be attributed" rules above.
- A headless run with a live background task did not exit in four
  minutes. Hence `--timeout`.

Measured on Linux after the approval (2026-12-05, kernel 6.12, plain
Docker containers, as root and as uid 1000):

- The marker is readable from `/proc/<pid>/environ` for every detached
  process, system binaries included. A process started with `env -i` loses
  it.
- A cgroup cannot be made in a plain container (the cgroup file system is
  read-only); it can only in a privileged one. Cgroups are therefore not
  used in this version.
- With `PR_SET_CHILD_SUBREAPER` set by the wrapper, all four detached
  processes (`nohup`, `setsid`, double fork with `setsid`, `env -i`) were
  children of the wrapper after the command exited, without any rights.
  This is the boundary on Linux; it replaces the cgroup of the approved
  draft and is exact where the marker is not.

Not measured: a hosted CI runner, `SIGTERM` to `claude -p`, Codex and
Hermes.

## Calls made by the author (not agreed, check them)

1. Three modes and the default `clean`, as proposed to the owner with
   approach B; the names `clean`, `strict`, `report` are mine.
2. The agent's non-zero status always wins over 90 and 91: a job that
   failed already fails, and the report still says what was left.
3. Statuses 90 and 91, and 124, 126, 127 as `timeout` and `env` use them.
4. Text report on standard error; JSON only to a file.
5. `--timeout` is included, because a run that never ends was observed.
6. The run directory is deleted outright; worktrees go through the
   existing quarantine, so `agent-gc restore` works for them.
7. A build cache in the main checkout is listed and never counted against
   the run, as the session-artifacts rules already treat it.
8. A run started inside another run sets `AGENT_GC_RUN=<outer>/<inner>`;
   the outer run matches by prefix, so both see their own.
9. Ports are reported only for leftover processes; there is no
   before/after record of ports.
10. Where the boundary is the marker (macOS), the report says
    `"boundary": "marker"` and that a process which clears its environment
    is not seen. That alone is not "unknown" and does not fail a run.
11. No summary for GitHub Actions and no events yet: stage 4.
12. The README's first line changes when this ships (strategy, call 6).

## Left to the builder

- The state directory on each system, and removal of run directories that
  a killed wrapper left (found by a marker file and a dead wrapper pid).
- Reading a process's environment: `/proc/<pid>/environ` on Linux; on
  macOS whatever `sysinfo` or `sysctl` gives for the same user. `Proc` in
  `crates/core/src/procs.rs` has no environment today.
- Listening ports of a process on each system.
- Whether watching the process table during the run is worth adding on
  macOS to attribute what hides its environment.
- "Work that exists nowhere else" for a worktree: reuse the rules in
  `crates/core/src/worktrees.rs`.
- Temp-directory variables for Codex and Hermes, if they have them.
- Tests: the wrapper is driven with small real child programs
  (`crates/core/src/testchild.rs` exists for this), not with an agent.

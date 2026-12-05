---
title: "agent-gc run"
description: "Run an agent's command, remove what the run left behind, and report it with an exit status a job can act on."
---

An agent that finishes successfully and a place that is clean afterwards are two different facts. `agent-gc run` checks the second one. Put it in front of the agent's command: it runs the command, finds what the run left behind (processes still running, temp files, new worktrees, new build caches), removes what is the run's according to the mode, prints a report on standard error and exits with a status a job can act on. It works for any agent and does not read transcripts. Nothing is added to standard output, so `agent-gc run -- claude -p … | jq` keeps working.

## In CI

One line in a job:

```sh
agent-gc run --report agent-gc.json -- claude -p "fix the failing test"
```

When the `CI` environment variable is set, a check that could not be made fails a run whose agent exited 0 (status 91), unless the mode is `report`; see `--unknown` below.

## On your machine

```sh
agent-gc run -- claude -p "fix the failing test"
agent-gc run --mode strict -- codex exec "update the changelog"
```

## Options

```
agent-gc run [options] -- <command> [arguments]

  --mode clean|strict|report   what to do with what the run left (default: clean)
  --unknown fail|warn          when something could not be checked (default: fail in CI)
  --timeout <duration>         end the command after this long: 90s, 15m, 2h
  --report <file>              write the report as JSON
  --quiet                      print nothing when the place is clean
```

Options are read only before `--`; everything after it is the command, untouched. `mode` and `unknown` can also be set for a repository in its `.agent-gc.toml`; the command line wins:

```toml
[run]
mode = "strict"
unknown = "warn"
```

## How a run goes

1. The wrapper makes a run directory with `tmp/` and `agent-tmp/`, and notes what is there before: the running processes, the project's worktrees, the tagged build caches under the project. The project is the git repository that contains the current directory. Outside a repository there is no project: worktrees and build caches are not checked (the report lists them under "not checked"), and only the run directory counts as a place for attributing a process by where it works.
2. It starts the command with standard input, output and error passed through, and adds to its environment `AGENT_GC_RUN` (a marker every process the command starts inherits), `TMPDIR=<run dir>/tmp` and `CLAUDE_CODE_TMPDIR=<run dir>/agent-tmp`. On Linux the wrapper also becomes the reaper of its orphaned descendants, so a process that detaches stays its descendant. If the system refuses that, the wrapper falls back to the marker, and the report says so (`processes (by marker)`, `"boundary": "marker"`).
3. It waits. `SIGINT`, `SIGTERM` and `SIGHUP` are passed to the command. With `--timeout` the wrapper sends `SIGTERM` when the time is up and `SIGKILL` ten seconds later.
4. After the command has exited it finds what is left, acts according to the mode, reports and exits.

## What is found and what happens to it

| Found | Whose it is | In `clean` and `strict` |
|---|---|---|
| A descendant of the wrapper (Linux), or a process carrying the run's marker | the run's, exactly | `SIGTERM`, then `SIGKILL` after five seconds |
| The run directory (`tmp/`, `agent-tmp/`) | the run's, exactly | deleted outright, after the processes are gone |
| A new worktree with no work in it that exists nowhere else | the run's (it was not there before) | removed by the usual worktree rules, into quarantine (`agent-gc restore` puts it back) |
| A new worktree with uncommitted or unpushed work | the run's, and a result | kept; counted as left |
| A new tagged build cache in a worktree the run made | the run's | goes with its worktree |
| A new tagged build cache in the main checkout | the run's, but the project may want it | listed; not removed, not counted as left |

The result of the work is never removed: commits, branches, files in the project's working tree, a worktree holding work. A process is ended only when it is a descendant of the wrapper (Linux) or carries the run's marker, never because it only looks like the run's.

## Modes

- **`clean`** (default): remove what is the run's, report, exit with the agent's status. The run fails only when something could not be removed.
- **`strict`**: as `clean`, and the run fails when the agent left anything at all, removed or not.
- **`report`**: change nothing, report, exit with the agent's status. The run directory is kept and its path printed.

`--unknown fail|warn` says what happens when something could not be checked: today that is a project whose worktree list could not be read. The default is `fail` when `CI` is set and `warn` otherwise. With `fail` the run exits 91, but only when the agent exited 0 and the mode is not `report`.

## Exit status

| Situation | Status |
|---|---|
| The place is clean by the mode's rule | the agent's own |
| The agent exited non-zero | the agent's own, whatever was left |
| The agent was ended by a signal | 128 + the signal's number |
| The agent exited 0, the mode is not `report`; something was left (`strict`), or could not be removed | 90 |
| The agent exited 0, the mode is not `report`; something could not be checked, and `unknown = fail` | 91 |
| `--timeout` was reached | 124 |
| A bad option, a missing command, a bad `[run]` table: the wrapper's own error | 125 |
| The command could not be run / was not found | 126 / 127 |

In `report` mode the status is always the agent's own (or 124, 126, 127 or 128 + a signal, as above): nothing it finds fails the run.

## What it does not see

- **Files outside the project.** What the run wrote to `~/Downloads` or to another repository is not looked at. The report says so.
- **Shared stores.** Docker images and containers, the uv, npm and pnpm caches are not looked at. The report says so.
- **On macOS, what an agent starts through the system's own programs.** macOS hides the environment of the programs in its system folders (`/bin/zsh`, `/bin/sleep`, …), so the marker cannot be read from them. Such a process, if its working directory is inside the project or the run directory (only the run directory outside a repository), is found by that place and reported, but not ended. It counts as left: in `strict` it fails the run with 90, in `clean` it does not. Programs installed by the user (node, python, anything outside the system folders) carry the marker and are ended. A process that clears its environment is not seen at all.
- **Processes that could not be attributed.** New processes of the same user whose environment cannot be read and that do not work in one of those places are only counted (`could not be attributed: N processes`). They are information, never a reason for `unknown`, and never fail a run.

On Linux everything the run started is found and ended, whatever program it is. If the system refuses to make the wrapper the reaper of orphaned processes, the wrapper falls back to the marker and the report says so (`"boundary": "marker"`).

`agent-gc run` is not a sandbox: it does not stop an agent from doing anything, it cleans up after it. For cleaning the rest of a Mac, use a general cleaner such as Mole.

## The report

On standard error, after the agent's own output. A clean run is one line (`agent-gc run 7f3a01bc: clean`), and `--quiet` prints nothing for it. A run that left something (the commands and sizes are an example):

```
agent-gc run 7f3a01bc: left 2 processes, 1 directory — removed
  process  48211  python3 -m http.server 8000   listening on :8000  ended
  process  48230  node watch.js                          ended
  temp     411 MB in 3 entries                           deleted
checked: processes (by marker), temp files, worktrees, build caches
not checked: files outside the project, shared stores (Docker, uv, npm)
processes are found by a marker in their environment;
a process that clears its environment is not seen
```

With `--report <file>`, the same as JSON:

```json
{
  "schema": 1,
  "run": "7f3a01bc",
  "command": ["claude", "-p", "…"],
  "started": "2026-12-05T18:20:01Z",
  "seconds": 16.2,
  "agent_status": 0,
  "status": 0,
  "mode": "clean",
  "boundary": "marker",
  "verdict": "cleaned",
  "items": [
    {"kind": "process", "outcome": "removed", "pid": 48211,
     "command": "python3 -m http.server 8000", "ports": [8000], "attributed_by": "marker"},
    {"kind": "process", "outcome": "removed", "pid": 48230,
     "command": "node watch.js", "attributed_by": "marker"},
    {"kind": "temp", "outcome": "removed", "path": "/tmp/agent-gc-501/7f3a01bc",
     "bytes": 431000000, "entries": 3}
  ],
  "checked": ["processes", "temp files", "worktrees", "build caches"],
  "not_checked": ["files outside the project", "shared stores (Docker, uv, npm)"],
  "unattributed_processes": 0,
  "unknown": []
}
```

- `boundary`: `descendants` (Linux) or `marker`.
- `verdict`: `clean` (nothing found), `cleaned` (found and removed), `left` (something stayed), `unknown` (something could not be checked).
- `outcome` of an item: `removed`, `left`, `kept` (listed, does not count).
- `kind`: `process`, `temp`, `worktree`, `cache`. `attributed_by` of a process: `descendants`, `marker` or `place`.
- `unattributed_processes`: new processes of the same user whose owner could not be told (macOS); information only, also printed as `could not be attributed: N processes` when not zero.
- `unknown`: the reasons something could not be checked.

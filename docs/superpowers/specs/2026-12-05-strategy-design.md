# Strategy: the guarantee that an agent left the place clean

Date: 2026-12-05. Status: approved by the owner on 2026-12-05.

## Intent

In the owner's words: Agent GC should become the tool that runs in the
background, that every developer of agents and every vibe coder installs
next to the agent for hygiene, and that companies install in their own
environments to optimise and to **guarantee that what is left after agents
is clean**. Almost a monitoring tool.

Where it runs, in order of importance: servers and CI, where agents work
with nobody watching; and a local install as a backstop, like a linter.

The core was already named on 2026-12-03: Agent GC works with what exists
**before and after** a session. This document makes that the product, and
turns "cleans what it recognises" into "can show that nothing was left".

## What success looks like

- A team adds one line to the job that runs an agent and gets, for every
  run, a report of what the agent left and a failing exit status when
  something stayed.
- A long-lived host that runs agents all day stays in the state it started
  in, and its operators can see that on the dashboards they already have.
- A developer installs it once and forgets it, as with a linter.

## Non-goals

- A general cleaner for the machine. Shared stores (Docker, uv, pnpm, npx,
  browser downloads, simulators) are shown with the sessions that fed them
  and handed to the tool that owns them or to a cleaner such as Mole. No
  catalogue of cache paths is built here.
- Shrinking a session's context. Claude Code compacts by itself.
- A sandbox. Agent GC does not stop an agent from doing something; it
  reports and removes what was left. Claude Code's optional sandbox and
  containers do the stopping.
- Features for one person at a laptop (`top`, `heap`, limits, the tray app)
  as the thing that decides what is built next. They stay and are kept
  working.

## Anti-goals

- A report that says "clean" when something it could not see was left.
  What could not be inspected is reported as unknown, never as clean.
- Removing the result of the work: commits, branches, files inside the
  project, anything declared as output.
- A run that fails because of leftovers that were there before it started.
- Being compared with a disk cleaner on the size of a catalogue.

## Approaches

1. **The guarantee for one run first (chosen).** A wrapper around the
   agent's command records the state before, runs the agent, compares
   after, reports, and exits non-zero when something stayed. The same
   command works locally. Monitoring grows out of the reports.
2. **Fleet monitoring first.** A daemon on servers exports metrics. Familiar
   to companies, but without the comparison the metrics claim nothing:
   "removed this much" is not "clean".
3. **Reach among individuals first.** Polish the local experience and grow
   an audience. This is what the first four days did; promotion has stalled
   and here the comparison with Mole is unfavourable.

Chosen by the owner: 1.

## Position

- One sentence: **Mole cleans the Mac; Agent GC cleans up after agents and
  shows that it did.**
- What only Agent GC can know is provenance: which session made what. Mole's
  own rules call the staleness of a git worktree "not decidable"; with the
  session's record it is decidable.
- The start-cost promise leaves the first line of the README. Measured
  savings are a few thousand tokens per start; it stays as a feature.

## What was learned about Claude Code (2026-12-05)

From Anthropic's documentation and published analyses of Claude Code's
architecture. The leaked source itself was not read; nothing here depends
on it.

- **Hooks cannot carry the guarantee.** `SessionEnd` hooks share a budget of
  1.5 seconds, and nothing documented says the hook runs when the process
  is killed or crashes. The boundary of a run has to be owned from outside:
  the wrapper starts the agent and holds its whole process tree.
- **A session is not one process.** Subagents run in-process, in a worktree,
  or remotely; teammates may run in tmux panes or as separate processes.
  Published analyses describe signal handlers for a graceful shutdown and
  no cleanup of children when the process is killed.
- **Worktrees announce themselves.** `WorktreeCreate` and `WorktreeRemove`
  hooks fire when Claude Code makes or removes a worktree: exact provenance
  where today it is reconstructed from transcripts.
- **`Setup` runs with `--init` and `--maintenance` in headless mode**: the
  documented place for one-time preparation in CI.
- **The agent's own state is not a leftover**: transcripts under
  `~/.claude/projects/`, checkpoints under `~/.claude/file-history/<session>/`,
  prompt history. The comparison needs a list of the agent's own places,
  with their own retention.
- **Self-hosted runners** snapshot `~/.claude/` at start and delete the
  environment per run; a long-lived host keeps everything else. The
  guarantee matters most on long-lived hosts and shared runners.
- Unconfirmed: analyses of unreleased code describe a persistent background
  mode. If agents stop having a clear end, "after" has to mean the end of a
  task, not of a process. The design below keeps the boundary a parameter.

## Stages

Each stage is useful on its own and is built only after the one before it
is used.

### 1. The guarantee for one run

`agent-gc run -- <agent command>`:

- **Before**: a record of processes, listening ports, mounted worktrees and
  repository copies, the agent's temp roots, and sizes of the places agents
  write to.
- **During**: the agent runs as a child in its own process group (and a
  cgroup where the host allows), so everything it starts is attributable
  without transcripts and for any agent, not only Claude Code.
- **After**: the same record, compared. Each difference is one of: result
  (inside the project or declared), the agent's own state, removed by
  Agent GC, **left**, or unknown.
- **Report**: text for a person and JSON for a machine.
- **Exit status**: the agent's own when the place is clean; a distinct
  non-zero status when something was left and could not be removed, or
  could not be inspected. Whether leftovers are removed, only reported, or
  fail the run is a policy in the repository's `.agent-gc.toml`.

### 2. The guarantee all the time

The daemon applies the same comparison to sessions that were not started
through the wrapper, on servers and locally: the linter-like backstop. The
existing collector becomes the "remove" step of this comparison; build
caches, temp directories of ended sessions and finished worktrees are its
first inhabitants.

### 3. Told before it starts

A session is told the state of the place it starts in: copies of the
repository, a main checkout behind its remote, leftovers of merged work.
Agents stop tripping over what earlier agents left. A published skill
teaches an agent to read first, preview, and ask.

### 4. Visible to the company

Each run's report is also an event. Metrics and events go out in the
formats existing monitoring reads; shared stores are shown with the
sessions that fed them.

## Calls made by the author of this document (not agreed, check them)

1. **The wrapper is the first thing built**, before any new heap, and
   before temp directories and worktrees that were discussed on 2026-12-04.
   Those become stage 2.
2. **The boundary is the process tree**, not hooks or transcripts. Hooks
   and transcripts add detail where they exist.
3. **"Unknown" fails the run by default** in CI and only warns locally.
4. **Linux servers and CI are the first target**; macOS keeps working but
   does not drive the design.
5. **No new work on `top`, `heap`, limits, `sched` or the tray app** beyond
   fixes until stage 2 is in use. The unapproved self-compaction design is
   dropped.
6. **The README's first line changes with stage 1**, not before: the
   promise is made when the command exists.
7. Mole is named as the complement in the docs.
8. The language-server memory limit from the original request stays
   parked; it does not serve the guarantee.

## Left to the builder (per stage, in its own design)

- What exactly the record holds, and how it stays cheap on a large host.
- Process groups, sessions and cgroups on Linux; what macOS allows; what
  happens to processes that detach on purpose.
- How a project declares its outputs, and the list of each agent's own
  places.
- The JSON shape of the report and the exit statuses.
- **To verify by experiment before stage 1 is designed**: what Claude Code
  leaves when `claude -p` exits normally, on SIGTERM and on SIGKILL
  (children, MCP servers, background shells, temp directories); whether a
  process group catches all of it; the same for Codex.

## Experiment: what a headless run leaves (2026-12-05)

Claude Code 2.1.332 on macOS, `claude -p` started in its own session, three
runs. The agent was asked to start a background task (`sleep`, with
`run_in_background`), a `nohup … &` process, a process that calls `setsid`,
and to write a file under `$TMPDIR`. All three runs were still alive four
minutes later, after the agent had answered, and were ended with SIGKILL;
the behaviour on a normal exit and on SIGTERM is therefore still not
measured.

Observed in every run:

- **Processes the agent detached survive and leave the process group.** The
  `nohup` and `setsid` processes were alive ten minutes later with parent 1,
  each in a process group of its own. Every Bash tool call gets its own
  process group, different from Claude Code's.
- **Killing Claude Code does not end its background task**: the task's shell
  and its child were re-parented to 1 and kept running.
- **Following parent links by polling misses them**: a tracker that walked
  from Claude Code's pid every half second never saw the detached processes.
- **The environment carries the session.** A surviving process still had
  `CLAUDE_CODE_SESSION_ID=<session id>`, `CLAUDECODE=1` and
  `CLAUDE_CONFIG_DIR` in its environment, readable by the same user (`ps -E`;
  `/proc/<pid>/environ` on Linux). macOS showed no environment for a system
  binary (`/bin/sleep`).
- **Files stay**: the session's temp directory under the agent's temp root,
  and what the agent wrote under `$TMPDIR`.
- The headless run did not exit while its background task was alive (seen,
  not explained).

What this changes:

- Call 2 above is **wrong as written**: a process group does not hold the
  run. The boundary has to be a cgroup where the host has them (Linux
  servers and CI), and elsewhere a marker in the environment that the
  wrapper sets and every descendant inherits, read back from the process
  table after the run, together with a before/after comparison of the
  process table for what hides its environment.
- Stage 2 gets exact provenance for leftover processes without a wrapper:
  Claude Code's own session id is already in their environment.
